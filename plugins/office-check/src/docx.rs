//! A document's structure (what Word calls corrupt) and its length.

use std::collections::{BTreeMap, BTreeSet};

use crate::pkg::{rel_kind, Package};
use crate::xml::Node;
use crate::{Pages, Problem, Report, Severity};

pub fn check(bytes: &[u8]) -> Report {
    let mut problems = Vec::new();
    let mut report = Report {
        kind: "docx",
        opens: "yes",
        problems: Vec::new(),
        formulas: None,
        pages: None,
        values: Vec::new(),
        more_problems: 0,
    };
    let pkg = match Package::open(bytes, &mut problems) {
        Ok(p) => p,
        Err(p) => {
            problems.push(p);
            report.opens = "no";
            report.problems = problems;
            return report;
        }
    };
    let mut parsed = BTreeSet::new();
    let root_rels = pkg.rels("", &mut problems);
    crate::props::check(&pkg, &root_rels, &mut parsed, &mut problems);
    let Some(doc_name) = root_rels
        .iter()
        .find(|r| rel_kind(&r.kind) == "officeDocument")
        .map(|r| r.target.clone())
    else {
        problems.push(Problem::new(
            Severity::Breaks,
            "_rels/.rels",
            "the package does not say which part is the document",
        ));
        report.opens = "no";
        report.problems = problems;
        return report;
    };
    parsed.insert(doc_name.to_ascii_lowercase());
    let Some(doc) = pkg.xml(&doc_name, &mut problems) else {
        report.opens = "no";
        report.problems = problems;
        return report;
    };
    let rels = pkg.rels(&doc_name, &mut problems);
    let rel_ids: BTreeSet<&str> = rels.iter().map(|r| r.id.as_str()).collect();

    let Some(body) = doc.child("body") else {
        problems.push(Problem::new(
            Severity::Breaks,
            doc_name,
            "the document has no <w:body>",
        ));
        report.opens = "no";
        report.problems = problems;
        return report;
    };
    check_tree(&doc_name, &doc, &rel_ids, &mut problems);
    // Headers and footers hold paragraphs and tables too.
    for r in &rels {
        let k = rel_kind(&r.kind);
        if (k == "header" || k == "footer" || k == "footnotes" || k == "endnotes") && !r.external {
            parsed.insert(r.target.to_ascii_lowercase());
            if let Some(n) = pkg.xml(&r.target, &mut problems) {
                let ids: BTreeSet<String> = pkg
                    .rels(&r.target, &mut problems)
                    .into_iter()
                    .map(|r| r.id)
                    .collect();
                let ids: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
                check_tree(&r.target, &n, &ids, &mut problems);
            }
        }
    }
    pkg.check_all_xml(&parsed, &mut problems);

    let styles = rels
        .iter()
        .find(|r| rel_kind(&r.kind) == "styles")
        .and_then(|r| crate::xml::parse(pkg.part(&r.target)?).ok())
        .map(|n| Styles::read(&n))
        .unwrap_or_default();
    report.pages = Some(estimate_pages(body, &styles));
    report.problems = problems;
    report
}

/// The order and nesting checks, over every element of a part.
fn check_tree(part: &str, root: &Node, rel_ids: &BTreeSet<&str>, problems: &mut Vec<Problem>) {
    let mut reported: BTreeSet<String> = BTreeSet::new();
    let mut push = |key: String, p: Problem, problems: &mut Vec<Problem>| {
        // One report per kind of mistake: a generator repeats it everywhere.
        if reported.insert(key) {
            problems.push(p);
        }
    };
    for n in std::iter::once(root).chain(root.descendants()) {
        match n.local() {
            "tc" => {
                let last = n
                    .elems()
                    .filter(|c| {
                        !matches!(
                            c.local(),
                            "tcPr"
                                | "bookmarkStart"
                                | "bookmarkEnd"
                                | "commentRangeStart"
                                | "commentRangeEnd"
                                | "permStart"
                                | "permEnd"
                                | "proofErr"
                        )
                    })
                    .last();
                if !matches!(last.map(|c| c.local()), Some("p") | Some("sdt")) {
                    push(
                        "tc".into(),
                        Problem::new(
                            Severity::Breaks,
                            part.to_string(),
                            "a table cell does not end with a paragraph (an empty cell still needs <w:p/>)",
                        )
                        .fix("end every <w:tc> with a <w:p>"),
                        problems,
                    );
                }
            }
            "tr" if n.child("tc").is_none() && n.child("sdt").is_none() => {
                push(
                    "tr".into(),
                    Problem::new(
                        Severity::Breaks,
                        part.to_string(),
                        "a table row has no cells",
                    ),
                    problems,
                );
            }
            _ => {}
        }
        for (k, v) in &n.attrs {
            let key = crate::xml::local(k);
            let is_rel = k.starts_with("r:") && matches!(key, "id" | "embed" | "link");
            if is_rel && !v.is_empty() && !rel_ids.contains(v.as_str()) {
                push(
                    format!("rel:{v}"),
                    Problem::new(
                        Severity::Breaks,
                        part.to_string(),
                        format!(
                            "<{}> refers to relationship {v}, which does not exist",
                            n.name
                        ),
                    )
                    .fix("add the relationship (and its part), or remove the reference"),
                    problems,
                );
            }
        }
    }
}

// ---------------------------------------------------------------- length --

#[derive(Default, Clone)]
struct ParaStyle {
    based_on: Option<String>,
    size: Option<f64>,
    font: Option<String>,
    before: Option<f64>,
    after: Option<f64>,
    line: Option<(f64, bool)>,
    page_break_before: bool,
}

#[derive(Default)]
struct Styles {
    defaults: ParaStyle,
    by_id: BTreeMap<String, ParaStyle>,
    default_para: Option<String>,
}

fn twips(n: &Node, attr: &str) -> Option<f64> {
    n.attr(attr).and_then(|v| v.parse::<f64>().ok())
}

fn read_ppr(ppr: Option<&Node>, rpr: Option<&Node>, s: &mut ParaStyle) {
    if let Some(sp) = ppr.and_then(|p| p.child("spacing")) {
        if let Some(v) = twips(sp, "before") {
            s.before = Some(v);
        }
        if let Some(v) = twips(sp, "after") {
            s.after = Some(v);
        }
        if let Some(v) = twips(sp, "line") {
            let auto = sp.attr("lineRule").is_none_or(|r| r == "auto");
            s.line = Some((v, auto));
        }
    }
    if ppr
        .and_then(|p| p.child("pageBreakBefore"))
        .is_some_and(|n| n.attr("val") != Some("0"))
    {
        s.page_break_before = true;
    }
    if let Some(r) = rpr {
        if let Some(sz) = r.child("sz").and_then(|n| twips(n, "val")) {
            s.size = Some(sz / 2.0);
        }
        if let Some(f) = r
            .child("rFonts")
            .and_then(|n| n.attr("ascii").or(n.attr("hAnsi")))
        {
            s.font = Some(f.to_string());
        }
    }
}

impl Styles {
    fn read(root: &Node) -> Styles {
        let mut out = Styles::default();
        if let Some(d) = root.child("docDefaults") {
            let ppr = d.child("pPrDefault").and_then(|n| n.child("pPr"));
            let rpr = d.child("rPrDefault").and_then(|n| n.child("rPr"));
            read_ppr(ppr, rpr, &mut out.defaults);
        }
        for st in root.elems().filter(|n| n.local() == "style") {
            if st.attr("type") != Some("paragraph") && st.attr("type") != Some("character") {
                continue;
            }
            let Some(id) = st.attr("styleId") else {
                continue;
            };
            let mut s = ParaStyle {
                based_on: st
                    .child("basedOn")
                    .and_then(|n| n.attr("val"))
                    .map(String::from),
                ..Default::default()
            };
            read_ppr(st.child("pPr"), st.child("rPr"), &mut s);
            if st.attr("default") == Some("1") && st.attr("type") == Some("paragraph") {
                out.default_para = Some(id.to_string());
            }
            out.by_id.insert(id.to_string(), s);
        }
        out
    }

    /// A style with its `basedOn` chain and the document defaults filled in.
    fn resolve(&self, id: Option<&str>) -> ParaStyle {
        let mut chain = Vec::new();
        let mut cur = id.map(String::from).or_else(|| self.default_para.clone());
        while let Some(c) = cur {
            if chain.len() > 12 {
                break;
            }
            let Some(s) = self.by_id.get(&c) else { break };
            chain.push(s.clone());
            cur = s.based_on.clone();
        }
        let mut out = self.defaults.clone();
        for s in chain.into_iter().rev() {
            out.size = s.size.or(out.size);
            out.font = s.font.or(out.font);
            out.before = s.before.or(out.before);
            out.after = s.after.or(out.after);
            out.line = s.line.or(out.line);
            out.page_break_before |= s.page_break_before;
        }
        out
    }
}

/// What the layout above leaves out (keep-with-next, widow control, a
/// heading pushed to the next page), as one factor: fitted to Word's own
/// page counts for 41 generated documents, where it puts the median at 0.95
/// of Word's count, 38 of the 41 within a page, and 80% of those of three
/// pages or more within 16%.
const SCALE: f64 = 1.1;

/// A single line's height as a share of the font size (Calibri's is 1.22).
const LINE: f64 = 1.22;
/// The share of a line's width that word wrapping fills, on average.
const WRAP: f64 = 0.92;
/// A table row's borders and padding beyond its paragraphs, in twips.
const ROW_PAD: f64 = 60.0;

/// Average character width as a share of the font size.
fn char_width(font: Option<&str>) -> f64 {
    let f = font.unwrap_or("").to_ascii_lowercase();
    if f.contains("courier") || f.contains("consol") || f.contains("mono") {
        0.60
    } else if f.contains("times") || f.contains("garamond") || f.contains("book antiqua") {
        0.45
    } else if f.contains("arial")
        || f.contains("helvetica")
        || f.contains("verdana")
        || f.contains("tahoma")
    {
        0.52
    } else if f.contains("georgia") || f.contains("cambria") {
        0.50
    } else {
        // Calibri, Aptos and most sans faces Word defaults to.
        0.48
    }
}

struct Layout<'a> {
    styles: &'a Styles,
    page_h: f64,
    used: f64,
    pages: f64,
    breaks: usize,
    words: usize,
}

impl Layout<'_> {
    fn add(&mut self, h: f64) {
        self.used += h;
        while self.used > self.page_h {
            self.pages += 1.0;
            self.used -= self.page_h;
        }
    }

    /// A unit that cannot split (a table row, a picture).
    fn add_whole(&mut self, h: f64) {
        if self.used + h > self.page_h && self.used > 0.0 {
            self.new_page();
        }
        self.add(h);
    }

    fn new_page(&mut self) {
        self.pages += 1.0;
        self.used = 0.0;
    }

    /// The height of a paragraph laid out `width` twips wide; page breaks
    /// inside it are taken as they come.
    fn paragraph(&mut self, p: &Node, width: f64, measure_only: bool) -> f64 {
        let ppr = p.child("pPr");
        let style = self.styles.resolve(
            ppr.and_then(|n| n.child("pStyle"))
                .and_then(|n| n.attr("val")),
        );
        let mut own = style.clone();
        read_ppr(ppr, None, &mut own);
        // Collect descendants once per paragraph instead of walking the subtree 3 times.
        let desc = p.descendants();
        // The first run's size and font speak for the paragraph.
        let first_rpr = desc
            .iter()
            .find(|n| n.local() == "rPr" && n.child("sz").is_some());
        let mut size = own.size.unwrap_or(10.0);
        let mut font = own.font.clone();
        if let Some(r) = first_rpr {
            if let Some(sz) = r.child("sz").and_then(|n| twips(n, "val")) {
                size = sz / 2.0;
            }
        }
        if let Some(f) = desc.iter().find_map(|n| {
            (n.local() == "rFonts")
                .then(|| n.attr("ascii").or(n.attr("hAnsi")))
                .flatten()
        }) {
            font = Some(f.to_string());
        }
        let indent = ppr
            .and_then(|n| n.child("ind"))
            .map(|i| {
                twips(i, "left").or(twips(i, "start")).unwrap_or(0.0)
                    + twips(i, "right").or(twips(i, "end")).unwrap_or(0.0)
            })
            .unwrap_or(0.0);
        // A list item without its own indent sits at the list's (about
        // half an inch).
        let listed = ppr.and_then(|n| n.child("numPr")).is_some();
        let indent = if listed && ppr.and_then(|n| n.child("ind")).is_none() {
            720.0
        } else {
            indent
        };
        let width = (width - indent).max(width * 0.3);
        let line_h = match own.line {
            Some((v, true)) => size * 20.0 * LINE * (v / 240.0),
            Some((v, false)) => v.max(size * 20.0),
            None => size * 20.0 * LINE,
        };
        // Lines break between words, so a line holds somewhat fewer
        // characters than fit.
        let per_line = (WRAP * width / (size * 20.0 * char_width(font.as_deref()))).max(1.0);

        let mut chars = 0.0f64;
        let mut lines = 0.0f64;
        let mut height = 0.0f64;
        if own.page_break_before && !measure_only {
            self.new_page();
        }
        height += own.before.unwrap_or(0.0);
        let flush = |chars: &mut f64, lines: &mut f64| {
            *lines += (*chars / per_line).ceil().max(1.0);
            *chars = 0.0;
        };
        let mut pictures = 0.0;
        for n in desc {
            match n.local() {
                "t" | "delText" => {
                    let t = n.text();
                    if !measure_only {
                        self.words += t.split_whitespace().count();
                    }
                    chars += t.chars().count() as f64;
                }
                "tab" => chars += 4.0,
                "br" => {
                    if n.attr("type") == Some("page") && !measure_only {
                        flush(&mut chars, &mut lines);
                        let h = lines * line_h + height;
                        self.add(h);
                        self.new_page();
                        self.breaks += 1;
                        height = 0.0;
                        lines = 0.0;
                    } else if n.attr("type") != Some("page") {
                        flush(&mut chars, &mut lines);
                    }
                }
                "extent" if n.attr("cy").is_some() => {
                    // EMU: 635 to a twip. Inline pictures only; floating
                    // ones are approximated the same way.
                    pictures += twips(n, "cy").unwrap_or(0.0) / 635.0;
                }
                _ => {}
            }
        }
        flush(&mut chars, &mut lines);
        height += lines * line_h + own.after.unwrap_or(0.0) + pictures;
        if !measure_only {
            if pictures > 0.0 {
                self.add_whole(height);
            } else {
                self.add(height);
            }
            if ppr.and_then(|n| n.child("sectPr")).is_some() {
                let kind = ppr
                    .and_then(|n| n.child("sectPr"))
                    .and_then(|s| s.child("type"))
                    .and_then(|t| t.attr("val"))
                    .unwrap_or("nextPage");
                if kind != "continuous" {
                    self.new_page();
                    self.breaks += 1;
                }
            }
        }
        height
    }

    fn table(&mut self, tbl: &Node, width: f64) {
        let grid: Vec<f64> = tbl
            .child("tblGrid")
            .map(|g| g.elems().filter_map(|c| twips(c, "w")).collect())
            .unwrap_or_default();
        let grid_total: f64 = grid.iter().sum();
        for tr in tbl.elems().filter(|n| n.local() == "tr") {
            let cells: Vec<&Node> = tr.elems().filter(|n| n.local() == "tc").collect();
            if cells.is_empty() {
                continue;
            }
            let mut row_h: f64 = 0.0;
            let mut col = 0usize;
            for tc in &cells {
                let span = tc
                    .child("tcPr")
                    .and_then(|p| p.child("gridSpan"))
                    .and_then(|g| g.attr("val"))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1);
                let end = col.saturating_add(span);
                let w = if grid.len() >= end && col <= end && grid_total > 0.0 {
                    grid[col..end].iter().sum::<f64>() * (width / grid_total).min(1.0)
                } else {
                    width / cells.len() as f64
                };
                col = end;
                let inner = (w - 216.0).max(300.0);
                let mut h = 0.0;
                for c in tc.elems() {
                    match c.local() {
                        "p" => h += self.paragraph(c, inner, true),
                        "tbl" => {
                            h += 400.0 * c.elems().filter(|n| n.local() == "tr").count() as f64
                        }
                        _ => {}
                    }
                }
                row_h = row_h.max(h);
                self.words += tc
                    .descendants()
                    .into_iter()
                    .filter(|n| n.local() == "t")
                    .map(|n| n.text().split_whitespace().count())
                    .sum::<usize>();
            }
            if let Some(min) = tr
                .child("trPr")
                .and_then(|p| p.child("trHeight"))
                .and_then(|h| twips(h, "val"))
            {
                row_h = row_h.max(min);
            }
            self.add_whole(row_h + ROW_PAD);
        }
    }
}

fn estimate_pages(body: &Node, styles: &Styles) -> Pages {
    let sect = body.child("sectPr");
    let size = sect.and_then(|s| s.child("pgSz"));
    let (w, h) = (
        size.and_then(|n| twips(n, "w")).unwrap_or(12240.0),
        size.and_then(|n| twips(n, "h")).unwrap_or(15840.0),
    );
    let mar = sect.and_then(|s| s.child("pgMar"));
    let m = |a: &str| mar.and_then(|n| twips(n, a)).unwrap_or(1440.0).abs();
    let text_w = (w - m("left") - m("right")).max(2000.0);
    let text_h = (h - m("top") - m("bottom")).max(2000.0);
    let mut layout = Layout {
        styles,
        page_h: text_h,
        used: 0.0,
        pages: 0.0,
        breaks: 0,
        words: 0,
    };
    for n in body.elems() {
        match n.local() {
            "p" => {
                layout.paragraph(n, text_w, false);
            }
            "tbl" => layout.table(n, text_w),
            "sdt" => {
                for p in n.descendants().into_iter().filter(|c| c.local() == "p") {
                    layout.paragraph(p, text_w, false);
                }
            }
            _ => {}
        }
    }
    let raw =
        layout.pages + (layout.used / text_h).max(if layout.pages == 0.0 { 0.1 } else { 0.0 });
    let estimate = raw * SCALE;
    let name = match (w.round() as i64, h.round() as i64) {
        (12240, 15840) => "Letter".to_string(),
        (11906, 16838) | (11907, 16839) => "A4".to_string(),
        (12240, 20160) => "Legal".to_string(),
        (15840, 12240) => "Letter landscape".to_string(),
        (16838, 11906) => "A4 landscape".to_string(),
        _ => format!("{:.1} x {:.1} in", w / 1440.0, h / 1440.0),
    };
    Pages {
        estimate: (estimate * 10.0).round() / 10.0,
        words: layout.words,
        breaks: layout.breaks,
        page_size: name,
    }
}

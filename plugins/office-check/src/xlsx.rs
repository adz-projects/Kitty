//! A workbook's structure: what Excel refuses or repairs.

use std::collections::{BTreeMap, BTreeSet};

use quick_xml::events::Event;
use quick_xml::Reader;

use crate::order;
use crate::pkg::{rel_kind, Package};
use crate::xml::Node;
use crate::{calc, Options, Problem, Report, Severity};

/// A sheet as the workbook names it, with what the checks found in it.
pub struct Sheet {
    pub name: String,
    pub part: String,
    /// Cells holding text that reads like a formula or a cell reference.
    pub text_formulas: Vec<(String, String)>,
    /// Formulas Excel cannot parse: cell, formula, why.
    pub bad_formulas: Vec<(String, String, String)>,
    pub bad_formula_count: usize,
    pub cells: usize,
}

struct Styles {
    xfs: usize,
    dxfs: usize,
}

pub fn check(bytes: &[u8], options: &Options) -> Report {
    let mut problems = Vec::new();
    let mut report = Report {
        kind: "xlsx",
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
    let mut parsed: BTreeSet<String> = BTreeSet::new();

    // The package points at the workbook.
    let root_rels = pkg.rels("", &mut problems);
    crate::props::check(&pkg, &root_rels, &mut parsed, &mut problems);
    let Some(wb_name) = root_rels
        .iter()
        .find(|r| rel_kind(&r.kind) == "officeDocument")
        .map(|r| r.target.clone())
    else {
        problems.push(Problem::new(
            Severity::Breaks,
            "_rels/.rels",
            "the package does not say which part is the workbook",
        ));
        report.opens = "no";
        report.problems = problems;
        return report;
    };
    parsed.insert(wb_name.to_ascii_lowercase());
    let Some(wb) = pkg.xml(&wb_name, &mut problems) else {
        report.opens = "no";
        report.problems = problems;
        return report;
    };
    let wb_rels = pkg.rels(&wb_name, &mut problems);
    if let Some((c, before)) = order::first_misordered(&wb, order::WORKBOOK) {
        problems.push(out_of_order(&wb_name, c, before));
    }

    // Styles first: sheets are checked against their counts.
    let mut styles = Styles {
        xfs: usize::MAX,
        dxfs: usize::MAX,
    };
    if let Some(rel) = wb_rels.iter().find(|r| rel_kind(&r.kind) == "styles") {
        parsed.insert(rel.target.to_ascii_lowercase());
        if let Some(s) = pkg.xml(&rel.target, &mut problems) {
            styles = check_styles(&rel.target, &s, &mut problems);
        }
    }
    let shared = wb_rels
        .iter()
        .find(|r| rel_kind(&r.kind) == "sharedStrings")
        .and_then(|rel| {
            parsed.insert(rel.target.to_ascii_lowercase());
            pkg.xml(&rel.target, &mut problems)
        })
        .map(|n| {
            n.elems()
                .filter(|e| e.local() == "si")
                .map(shared_string_text)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    // Defined names: Excel drops one whose formula starts with "=" (and
    // repairs the file), and one it cannot read.
    for dn in wb
        .child("definedNames")
        .map(|n| {
            n.elems()
                .filter(|e| e.local() == "definedName")
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    {
        let name = dn.attr("name").unwrap_or_default();
        let text = dn.text();
        let text = text.trim();
        let why = if text.is_empty() {
            Some("has no formula".to_string())
        } else if text.starts_with('=') {
            Some(format!(
                "is written \"{}\" with a leading =",
                clip(text, 60)
            ))
        } else {
            // Wrap in parentheses so multi-area defined names like
            // `Print_Titles` (`Sheet1!$1:$2,Sheet1!$A:$B`) validate cleanly.
            crate::formula::check(&format!("=({text})"))
                .err()
                .map(|e| format!("has a formula Excel cannot read ({e}): {}", clip(text, 60)))
        };
        if let Some(why) = why {
            problems.push(
                Problem::new(
                    Severity::Breaks,
                    wb_name.clone(),
                    format!("defined name \"{name}\" {why}"),
                )
                .fix("a defined name's formula has no leading =, e.g. SUM(Sheet1!$B$2:$B$9)"),
            );
        }
    }

    // Sheets: names, then each sheet's part.
    let mut sheets: Vec<Sheet> = Vec::new();
    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    let mut table_names: BTreeSet<String> = BTreeSet::new();
    for s in wb
        .child("sheets")
        .map(|n| n.elems().collect::<Vec<_>>())
        .unwrap_or_default()
    {
        let name = s.attr("name").unwrap_or_default().to_string();
        if let Some(why) = bad_sheet_name(&name) {
            problems.push(
                Problem::new(
                    Severity::Breaks,
                    wb_name.clone(),
                    format!("sheet name \"{name}\" {why}"),
                )
                .fix("sheet names are 1-31 characters, without : \\ / ? * [ ]"),
            );
        }
        if !seen_names.insert(name.to_lowercase()) {
            problems.push(Problem::new(
                Severity::Breaks,
                wb_name.clone(),
                format!("two sheets are named \"{name}\""),
            ));
        }
        let rid = s.attr("id").unwrap_or_default();
        let Some(rel) = wb_rels.iter().find(|r| r.id == rid) else {
            problems.push(Problem::new(
                Severity::Breaks,
                wb_name.clone(),
                format!("sheet \"{name}\" points to relationship {rid}, which does not exist"),
            ));
            continue;
        };
        if rel_kind(&rel.kind) != "worksheet" {
            // Chart sheets and dialog sheets are not checked.
            continue;
        }
        parsed.insert(rel.target.to_ascii_lowercase());
        let Some(xml) = pkg.part(&rel.target) else {
            continue;
        };
        let mut sheet = Sheet {
            name: name.clone(),
            part: rel.target.clone(),
            text_formulas: Vec::new(),
            bad_formulas: Vec::new(),
            bad_formula_count: 0,
            cells: 0,
        };
        let scan = scan_sheet(xml, &name, &styles, &shared, &mut sheet, &mut problems);
        let sheet_rels = pkg.rels(&rel.target, &mut problems);
        if let Some(scan) = scan {
            check_sheet_tables(
                &pkg,
                &name,
                &scan,
                &sheet_rels,
                &mut table_names,
                &mut parsed,
                &mut problems,
            );
        }
        sheets.push(sheet);
    }
    if sheets.is_empty() {
        problems.push(Problem::new(
            Severity::Breaks,
            wb_name,
            "the workbook lists no sheets",
        ));
    }
    pkg.check_all_xml(&parsed, &mut problems);

    for s in &sheets {
        for (cell, f, why) in &s.bad_formulas {
            problems.push(
                Problem::new(
                    Severity::Breaks,
                    format!("{}!{cell}", quote_sheet(&s.name)),
                    format!("Excel cannot read this formula ({why}): ={}", clip(f, 90)),
                )
                .fix("fix the syntax, or write notes as text, not as formulas"),
            );
        }
        if s.bad_formula_count > s.bad_formulas.len() {
            problems.push(Problem::new(
                Severity::Breaks,
                format!("sheet {}", s.name),
                format!(
                    "{} more formulas on this sheet that Excel cannot read",
                    s.bad_formula_count - s.bad_formulas.len()
                ),
            ));
        }
        for (cell, text) in s.text_formulas.iter().take(10) {
            problems.push(
                Problem::new(
                    Severity::Wrong,
                    format!("{}!{cell}", quote_sheet(&s.name)),
                    format!(
                        "text that looks like a formula or reference: \"{}\"",
                        clip(text, 60)
                    ),
                )
                .fix("write it as a formula (with =) if it should calculate"),
            );
        }
    }

    let breaks = problems.iter().any(|p| p.severity == Severity::Breaks);
    let cells: usize = sheets.iter().map(|s| s.cells).sum();
    let (formulas, values, calc_problems) = calc::recalculate(bytes, &pkg, cells, breaks, options);
    problems.extend(calc_problems);
    report.formulas = Some(formulas);
    report.values = values;
    report.problems = problems;
    report
}

fn out_of_order(part: &str, child: &str, before: &str) -> Problem {
    Problem::new(
        Severity::Breaks,
        part.to_string(),
        format!("<{child}> comes after <{before}>, but the format puts it before"),
    )
    .fix(format!("move <{child}> ahead of <{before}>"))
}

pub(crate) fn bad_sheet_name(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("is empty");
    }
    if name.chars().count() > 31 {
        return Some("is longer than 31 characters");
    }
    if name
        .chars()
        .any(|c| matches!(c, ':' | '\\' | '/' | '?' | '*' | '[' | ']'))
    {
        return Some("contains a character Excel does not allow");
    }
    if name.starts_with('\'') || name.ends_with('\'') {
        return Some("starts or ends with an apostrophe");
    }
    None
}

pub fn quote_sheet(name: &str) -> String {
    if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', "''"))
    }
}

pub fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

fn shared_string_text(si: &Node) -> String {
    // Phonetic runs (`rPh`) are not part of the text.
    let mut s = String::new();
    for c in si.elems() {
        match c.local() {
            "t" => s.push_str(&c.text()),
            "r" => {
                if let Some(t) = c.child("t") {
                    s.push_str(&t.text());
                }
            }
            _ => {}
        }
    }
    s
}

fn check_styles(part: &str, s: &Node, problems: &mut Vec<Problem>) -> Styles {
    if let Some((c, before)) = order::first_misordered(s, order::STYLESHEET) {
        problems.push(out_of_order(part, c, before));
    }
    check_style_entry_order(part, s, problems);
    // Each list holds its own element: a <fills> of bare <patternFill>s
    // (no <fill> around each) makes Excel repair the stylesheet.
    for (list, item) in [
        ("numFmts", "numFmt"),
        ("fonts", "font"),
        ("fills", "fill"),
        ("borders", "border"),
        ("cellStyleXfs", "xf"),
        ("cellXfs", "xf"),
        ("cellStyles", "cellStyle"),
        ("dxfs", "dxf"),
    ] {
        if let Some(stray) = s.child(list).and_then(|n| {
            n.elems()
                .find(|c| c.local() != item && c.local() != "extLst")
        }) {
            problems.push(
                Problem::new(
                    Severity::Breaks,
                    part.to_string(),
                    format!(
                        "<{list}> holds a <{}> where each entry must be a <{item}>",
                        stray.local()
                    ),
                )
                .fix(format!("wrap each entry of <{list}> in its own <{item}>")),
            );
        }
    }
    let count = |name: &str| s.child(name).map(|n| n.elems().count()).unwrap_or(0);
    let fonts = count("fonts");
    let fills = count("fills");
    let borders = count("borders");
    let cell_style_xfs = count("cellStyleXfs");
    if let Some(n) = s.child("fills") {
        for (i, fill) in n.elems().enumerate() {
            if let Some(g) = fill.child("gradientFill") {
                check_gradient(part, i, g, problems);
            }
        }
    }
    for color in s
        .descendants()
        .into_iter()
        .filter(|n| n.local() == "color" || n.local().ends_with("Color"))
    {
        if let Some(rgb) = color.attr("rgb") {
            if !(rgb.len() == 8 || rgb.len() == 6) || !rgb.chars().all(|c| c.is_ascii_hexdigit()) {
                problems.push(
                    Problem::new(
                        Severity::Breaks,
                        part.to_string(),
                        format!("color rgb=\"{}\" is not a hex ARGB value", clip(rgb, 20)),
                    )
                    .fix("write colors as 8 hex digits, alpha first: FF1F4E79"),
                );
                break;
            }
        }
    }
    let check_xfs = |name: &str, problems: &mut Vec<Problem>| -> usize {
        let Some(list) = s.child(name) else { return 0 };
        let mut n = 0;
        for xf in list.elems() {
            n += 1;
            let idx = |a: &str| {
                xf.attr(a)
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0)
            };
            for (attr, limit, what) in [
                ("fontId", fonts, "font"),
                ("fillId", fills, "fill"),
                ("borderId", borders, "border"),
            ] {
                if idx(attr) >= limit.max(1) && xf.attr(attr).is_some() {
                    problems.push(Problem::new(
                        Severity::Breaks,
                        part.to_string(),
                        format!(
                            "{name} style {} uses {what} {}, but only {limit} are defined",
                            n - 1,
                            idx(attr)
                        ),
                    ));
                }
            }
            if name == "cellXfs"
                && xf.attr("xfId").is_some()
                && idx("xfId") >= cell_style_xfs.max(1)
            {
                problems.push(Problem::new(
                    Severity::Breaks,
                    part.to_string(),
                    format!(
                        "cell style {} uses cellStyleXf {}, which is not defined",
                        n - 1,
                        idx("xfId")
                    ),
                ));
            }
        }
        n
    };
    check_xfs("cellStyleXfs", problems);
    let xfs = check_xfs("cellXfs", problems);
    if fonts == 0 || s.child("cellXfs").is_none() {
        problems.push(Problem::new(
            Severity::Breaks,
            part.to_string(),
            "the stylesheet has no fonts or no cell styles",
        ));
    }
    Styles {
        xfs: xfs.max(1),
        dxfs: count("dxfs"),
    }
}

/// The order of children inside each border, fill, cell format and
/// differential format: the first misordering of each kind is reported,
/// since one is enough for Excel to refuse the file (`order::BORDER`).
fn check_style_entry_order(part: &str, s: &Node, problems: &mut Vec<Problem>) {
    let mut report = |what: &str, i: usize, entry: &Node, rule: &[&str]| -> bool {
        match order::first_misordered(entry, rule) {
            Some((c, before)) => {
                problems.push(
                    Problem::new(
                        Severity::Breaks,
                        part.to_string(),
                        format!(
                            "{what} {i}: <{c}> comes after <{before}>, but the format puts it \
                             before; {REFUSED_STYLE}"
                        ),
                    )
                    .fix(format!("write <{c}> ahead of <{before}> in every {what}")),
                );
                true
            }
            None => false,
        }
    };
    if let Some(borders) = s.child("borders") {
        for (i, b) in borders.elems().enumerate() {
            if report("border", i, b, order::BORDER) {
                break;
            }
        }
    }
    if let Some(fills) = s.child("fills") {
        for (i, f) in fills.elems().enumerate() {
            if let Some(p) = f.child("patternFill") {
                if report("fill", i, p, order::PATTERN_FILL) {
                    break;
                }
            }
        }
    }
    'xfs: for list in ["cellStyleXfs", "cellXfs"] {
        if let Some(xfs) = s.child(list) {
            for (i, xf) in xfs.elems().enumerate() {
                if report("cell format", i, xf, order::XF) {
                    break 'xfs;
                }
            }
        }
    }
    if let Some(dxfs) = s.child("dxfs") {
        for (i, d) in dxfs.elems().enumerate() {
            let inner = d
                .child("border")
                .is_some_and(|b| report("border", i, b, order::BORDER))
                || d.child("fill")
                    .and_then(|f| f.child("patternFill"))
                    .is_some_and(|p| report("fill", i, p, order::PATTERN_FILL));
            if inner || report("differential format", i, d, order::DXF) {
                break;
            }
        }
    }
}

/// Ends the message of a misordered style entry; the verdict reads it.
pub(crate) const REFUSED_STYLE: &str = "Excel refuses the whole file";

fn check_gradient(part: &str, i: usize, g: &Node, problems: &mut Vec<Problem>) {
    let stops: Vec<&Node> = g.elems().collect();
    let bad = stops.is_empty()
        || stops.iter().any(|st| {
            st.local() != "stop"
                || st
                    .attr("position")
                    .and_then(|p| p.parse::<f64>().ok())
                    .is_none()
                || st.child("color").is_none()
        });
    if bad {
        problems.push(
            Problem::new(
                Severity::Breaks,
                part.to_string(),
                format!("fill {i} is a gradient whose stops are not <stop position=\"…\"><color …/></stop>"),
            )
            .fix("use a solid fill (patternFill solid), or give each stop a position and a color"),
        );
    }
    if let Some(t) = g.attr("type") {
        if t != "linear" && t != "path" {
            problems.push(Problem::new(
                Severity::Breaks,
                part.to_string(),
                format!("fill {i} has gradient type \"{t}\"; only linear and path exist"),
            ));
        }
    }
}

/// A rectangle of cells: (column, row) of its top-left and bottom-right.
type Range = ((u32, u32), (u32, u32));
/// A sheet view's pane: xSplit, ySplit, topLeftCell, activePane, state.
type Pane = (f64, f64, Option<String>, Option<String>, Option<String>);

/// What a sheet scan keeps for the table checks.
pub struct SheetScan {
    auto_filter: Option<String>,
    table_rids: Vec<String>,
    /// Header-row text by (row, col), for the rows tables start on.
    pub cell_text: BTreeMap<(u32, u32), String>,
}

/// Streams a worksheet part: element order, rows and cells in order, cell
/// types and style indexes, merges, and text that looks like a formula.
fn scan_sheet(
    xml: &[u8],
    name: &str,
    styles: &Styles,
    shared: &[String],
    sheet: &mut Sheet,
    problems: &mut Vec<Problem>,
) -> Option<SheetScan> {
    let part = sheet.part.clone();
    let place = |cell: &str| format!("{}!{cell}", quote_sheet(name));
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().check_end_names = true;
    let mut buf = Vec::new();
    let mut depth = 0usize;
    let mut top_children: Vec<String> = Vec::new();
    let mut scan = SheetScan {
        auto_filter: None,
        table_rids: Vec::new(),
        cell_text: BTreeMap::new(),
    };
    let mut merges: Vec<(Range, String)> = Vec::new();
    let mut last_row = 0u32;
    let mut row_now = 0u32;
    let mut last_col = 0u32;
    let mut reported_order = false;
    let mut reported_style = false;
    // The cell being read.
    let mut cell: Option<(String, u32, u32, String)> = None; // ref, row, col, type
    let mut in_v = false;
    let mut in_f = false;
    let mut in_is_t = false;
    let mut v_text = String::new();
    let mut f_text = String::new();
    let mut is_text = String::new();
    let mut has_is = false;
    let mut cf_dxf_reported = false;
    // The frozen or split pane and the panes selections name.
    let mut pane: Option<Pane> = None;
    let mut selection_panes: Vec<String> = Vec::new();
    loop {
        let ev = reader.read_event_into(&mut buf);
        let (is_start, e) = match &ev {
            Ok(Event::Start(e)) => (true, Some(e)),
            Ok(Event::Empty(e)) => (false, Some(e)),
            _ => (false, None),
        };
        if let Some(e) = e {
            if let Some(why) = crate::xml::bad_attributes(e) {
                problems.push(
                    Problem::new(
                        Severity::Breaks,
                        part.clone(),
                        format!(
                            "not well-formed XML: {why} (near byte {})",
                            reader.buffer_position()
                        ),
                    )
                    .fix("the XML must be rebuilt; write workbooks with lean_excel_write"),
                );
                return None;
            }
            let qname = e.name();
            let local = crate::xml::local(std::str::from_utf8(qname.as_ref()).unwrap_or(""));
            let attr = |k: &str| -> Option<String> {
                e.attributes().flatten().find_map(|a| {
                    let key = std::str::from_utf8(a.key.as_ref()).unwrap_or("");
                    (crate::xml::local(key) == k)
                        .then(|| String::from_utf8_lossy(&a.value).into_owned())
                })
            };
            if depth == 1 {
                top_children.push(local.to_string());
                if local == "autoFilter" {
                    scan.auto_filter = attr("ref")
                }
            }
            match local {
                "row" if depth == 2 => {
                    let r = attr("r").and_then(|v| v.parse::<u32>().ok());
                    if let Some(r) = r {
                        if r <= last_row && !reported_order {
                            reported_order = true;
                            problems.push(
                                Problem::new(
                                    Severity::Breaks,
                                    part.clone(),
                                    format!("row {r} comes after row {last_row}; rows must be in order, each once"),
                                )
                                .fix("write each row once, top to bottom"),
                            );
                        }
                        row_now = r;
                    } else {
                        row_now = last_row + 1;
                    }
                    last_row = row_now;
                    last_col = 0;
                }
                "c" if depth == 3 => {
                    sheet.cells += 1;
                    let r = attr("r");
                    let (row, col) = match r.as_deref().and_then(parse_cell) {
                        Some((c, r)) => (r, c),
                        None => (row_now, last_col + 1),
                    };
                    let reference = r.clone().unwrap_or_else(|| cell_name(col, row));
                    if (row != row_now || col <= last_col) && !reported_order {
                        reported_order = true;
                        problems.push(
                            Problem::new(
                                Severity::Breaks,
                                place(&reference),
                                "this cell is out of order or repeated within its row",
                            )
                            .fix("write each cell once, left to right, inside its own row"),
                        );
                    }
                    last_col = col;
                    if let Some(s) = attr("s").and_then(|v| v.parse::<usize>().ok()) {
                        if s >= styles.xfs && !reported_style {
                            reported_style = true;
                            problems.push(Problem::new(
                                Severity::Breaks,
                                place(&reference),
                                format!(
                                    "uses cell style {s}, but the stylesheet defines {}",
                                    styles.xfs
                                ),
                            ));
                        }
                    }
                    let t = attr("t").unwrap_or_else(|| "n".into());
                    if !matches!(
                        t.as_str(),
                        "b" | "d" | "e" | "inlineStr" | "n" | "s" | "str"
                    ) {
                        problems.push(Problem::new(
                            Severity::Breaks,
                            place(&reference),
                            format!("cell type t=\"{t}\" does not exist"),
                        ));
                    }
                    v_text.clear();
                    f_text.clear();
                    is_text.clear();
                    has_is = false;
                    cell = Some((reference, row, col, t));
                }
                "v" if depth == 4 && is_start => in_v = true,
                "f" if depth == 4 => {
                    in_f = is_start;
                }
                "is" if depth == 4 => has_is = true,
                "t" if depth >= 5 && has_is && is_start => in_is_t = true,
                "mergeCell" if depth == 2 => {
                    if let Some(r) = attr("ref") {
                        match parse_range(&r) {
                            Some(range) => merges.push((range, r)),
                            None => problems.push(Problem::new(
                                Severity::Breaks,
                                part.clone(),
                                format!("merged range \"{r}\" is not a range"),
                            )),
                        }
                    }
                }
                "pane" if depth == 3 => {
                    let num = |k: &str| attr(k).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
                    pane = Some((
                        num("xSplit"),
                        num("ySplit"),
                        attr("topLeftCell"),
                        attr("activePane"),
                        attr("state"),
                    ));
                }
                "selection" if depth == 3 => {
                    if let Some(p) = attr("pane") {
                        selection_panes.push(p);
                    }
                }
                "tablePart" if depth == 2 => {
                    if let Some(id) = attr("id") {
                        scan.table_rids.push(id);
                    }
                }
                "cfRule" if depth == 2 && !cf_dxf_reported => {
                    if let Some(d) = attr("dxfId").and_then(|v| v.parse::<usize>().ok()) {
                        if d >= styles.dxfs {
                            cf_dxf_reported = true;
                            problems.push(Problem::new(
                                Severity::Breaks,
                                part.clone(),
                                format!(
                                    "a conditional format uses differential style {d}, but {} are defined",
                                    styles.dxfs
                                ),
                            ));
                        }
                    }
                }
                _ => {}
            }
            if is_start {
                depth += 1;
            }
        } else {
            match ev {
                Ok(Event::End(e)) => {
                    depth = depth.saturating_sub(1);
                    let qname = e.name();
                    let local =
                        crate::xml::local(std::str::from_utf8(qname.as_ref()).unwrap_or(""));
                    match local {
                        "v" => in_v = false,
                        "f" => in_f = false,
                        "t" => in_is_t = false,
                        "sheetView" if depth == 2 => {
                            check_pane(&part, pane.take(), &selection_panes, problems);
                            selection_panes.clear();
                        }
                        "c" if depth == 3 => {
                            if let Some((reference, row, col, t)) = cell.take() {
                                finish_cell(
                                    &reference, row, col, &t, &v_text, &f_text, &is_text, shared,
                                    &place, sheet, &mut scan, problems,
                                );
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Event::Text(t)) => {
                    let s = t.decode().map(|c| c.into_owned()).unwrap_or_default();
                    if in_v {
                        v_text.push_str(&s);
                    } else if in_f {
                        f_text.push_str(&s);
                    } else if in_is_t {
                        is_text.push_str(&s);
                    }
                }
                Ok(Event::GeneralRef(r)) => {
                    let s = r
                        .resolve_char_ref()
                        .ok()
                        .flatten()
                        .map(String::from)
                        .unwrap_or_else(|| match r.decode().as_deref() {
                            Ok("amp") => "&".into(),
                            Ok("lt") => "<".into(),
                            Ok("gt") => ">".into(),
                            Ok("quot") => "\"".into(),
                            Ok("apos") => "'".into(),
                            _ => String::new(),
                        });
                    if in_v {
                        v_text.push_str(&s);
                    } else if in_f {
                        f_text.push_str(&s);
                    } else if in_is_t {
                        is_text.push_str(&s);
                    }
                }
                Ok(Event::Eof) => break,
                Err(e) => {
                    problems.push(
                        Problem::new(
                            Severity::Breaks,
                            part.clone(),
                            format!("not well-formed XML: {e}"),
                        )
                        .fix("the XML must be rebuilt; escape &, < and > in text"),
                    );
                    return None;
                }
                _ => {}
            }
        }
        buf.clear();
    }

    // Worksheet children in schema order.
    let node = Node {
        name: "worksheet".into(),
        attrs: Vec::new(),
        children: top_children
            .iter()
            .map(|n| {
                crate::xml::Child::Elem(Node {
                    name: n.clone(),
                    ..Default::default()
                })
            })
            .collect(),
    };
    if let Some((c, before)) = order::first_misordered(&node, order::WORKSHEET) {
        problems.push(out_of_order(&part, c, before));
    }
    for name in [
        "sheetData",
        "autoFilter",
        "mergeCells",
        "dataValidations",
        "hyperlinks",
        "pageSetup",
    ] {
        if top_children.iter().filter(|n| *n == name).count() > 1 {
            problems.push(Problem::new(
                Severity::Breaks,
                part.clone(),
                format!("<{name}> appears more than once"),
            ));
        }
    }
    if !top_children.iter().any(|n| n == "sheetData") {
        problems.push(Problem::new(
            Severity::Breaks,
            part.clone(),
            "the sheet has no <sheetData>",
        ));
    }

    // `pane` / `selection_panes` are checked when each `<sheetView>` closes
    // (or at EOF if unclosed).
    if pane.is_some() || !selection_panes.is_empty() {
        check_pane(&part, pane, &selection_panes, problems);
    }

    // Merged ranges may not overlap.
    'outer: for (i, a) in merges.iter().enumerate().take(2000) {
        for b in merges.iter().skip(i + 1).take(2000) {
            if overlaps(a.0, b.0) {
                problems.push(
                    Problem::new(
                        Severity::Breaks,
                        part.clone(),
                        format!("merged ranges {} and {} overlap", a.1, b.1),
                    )
                    .fix("merge each cell into at most one range"),
                );
                break 'outer;
            }
        }
    }
    Some(scan)
}

/// A frozen pane needs a top-left cell past the split, and every selection
/// must be in a pane the split makes. Excel refuses the sheet otherwise
/// (tested: a missing or too-early `topLeftCell`, a selection in a pane
/// that is not there; `activePane` itself it forgives).
fn check_pane(part: &str, pane: Option<Pane>, selections: &[String], problems: &mut Vec<Problem>) {
    let Some((x, y, top_left, _active, state)) = pane else {
        return;
    };
    let frozen = matches!(state.as_deref(), Some("frozen") | Some("frozenSplit"));
    let exists: &[&str] = match (x > 0.0, y > 0.0) {
        (true, true) => &["topLeft", "topRight", "bottomLeft", "bottomRight"],
        (true, false) => &["topLeft", "topRight"],
        (false, true) => &["topLeft", "bottomLeft"],
        (false, false) => &["topLeft"],
    };
    let split = match (x > 0.0, y > 0.0) {
        (true, true) => "a split both ways",
        (true, false) => "a column split (xSplit) only",
        _ => "a row split (ySplit) only",
    };
    let pane_fix =
        "with ySplit only use bottomLeft, with xSplit only topRight, with both bottomRight";
    if let Some(s) = selections.iter().find(|s| !exists.contains(&s.as_str())) {
        problems.push(
            Problem::new(
                Severity::Breaks,
                part.to_string(),
                format!("a selection is in pane {s}, which {split} does not make"),
            )
            .fix(pane_fix),
        );
        return;
    }
    if frozen {
        let past = top_left
            .as_deref()
            .and_then(parse_cell)
            .is_some_and(|(c, r)| (c as f64) > x && (r as f64) > y);
        if !past {
            let want = cell_name(x as u32 + 1, y as u32 + 1);
            problems.push(
                Problem::new(
                    Severity::Breaks,
                    part.to_string(),
                    match &top_left {
                        Some(t) => {
                            format!("the frozen pane's topLeftCell {t} is not past the split")
                        }
                        None => "the frozen pane has no topLeftCell".to_string(),
                    },
                )
                .fix(format!(
                    "set topLeftCell=\"{want}\" (the first cell below and right of the split)"
                )),
            );
        }
    }
}

/// The error values Excel reads back from a file's cells. Newer errors
/// (`#CIRC!`, `#SPILL!`, `#CALC!`, ...) exist only while Excel computes:
/// stored in a file, each one makes Excel repair it (tested in Excel 365).
pub const EXCEL_ERRORS: [&str; 9] = [
    "#NULL!",
    "#DIV/0!",
    "#VALUE!",
    "#REF!",
    "#NAME?",
    "#NUM!",
    "#N/A",
    "#GETTING_DATA",
    "#BUSY!",
];

#[allow(clippy::too_many_arguments)]
fn finish_cell(
    reference: &str,
    row: u32,
    col: u32,
    t: &str,
    v: &str,
    f: &str,
    is_text: &str,
    shared: &[String],
    place: &dyn Fn(&str) -> String,
    sheet: &mut Sheet,
    scan: &mut SheetScan,
    problems: &mut Vec<Problem>,
) {
    let text: Option<String> = match t {
        "s" => match v.trim().parse::<usize>() {
            Ok(i) if i < shared.len() => Some(shared[i].clone()),
            Ok(i) => {
                problems.push(Problem::new(
                    Severity::Breaks,
                    place(reference),
                    format!(
                        "points to shared string {i}, but the workbook has {}",
                        shared.len()
                    ),
                ));
                None
            }
            Err(_) => {
                problems.push(Problem::new(
                    Severity::Breaks,
                    place(reference),
                    "a shared-string cell without a string index",
                ));
                None
            }
        },
        "inlineStr" => Some(is_text.to_string()),
        "str" if f.is_empty() => Some(v.to_string()),
        "n" if !v.trim().is_empty() && !v.trim().parse::<f64>().is_ok_and(f64::is_finite) => {
            problems.push(
                Problem::new(
                    Severity::Breaks,
                    place(reference),
                    format!("a number cell holds \"{}\"", clip(v, 30)),
                )
                .fix("write text as a string cell (t=\"s\" or t=\"inlineStr\")"),
            );
            None
        }
        "e" if !EXCEL_ERRORS.contains(&v.trim()) => {
            problems.push(
                Problem::new(
                    Severity::Breaks,
                    place(reference),
                    format!(
                        "the cell stores the error \"{}\", which Excel cannot read (it opens the file only by repairing it)",
                        clip(v.trim(), 30)
                    ),
                )
                .fix("store no value for the formula (Excel computes it), or fix what makes it fail"),
            );
            None
        }
        "b" if !matches!(v.trim(), "" | "0" | "1") => {
            problems.push(Problem::new(
                Severity::Breaks,
                place(reference),
                format!("a true/false cell holds \"{}\"", clip(v, 30)),
            ));
            None
        }
        _ => None,
    };
    if !f.trim().is_empty() {
        if let Err(why) = crate::formula::check(f) {
            sheet.bad_formula_count += 1;
            // One example of each kind of mistake: a generator repeats it.
            let kind = why.split(':').next().unwrap_or("").to_string();
            if sheet.bad_formulas.len() < 6
                && !sheet
                    .bad_formulas
                    .iter()
                    .any(|(_, _, w)| w.split(':').next() == Some(kind.as_str()))
            {
                sheet
                    .bad_formulas
                    .push((reference.to_string(), f.to_string(), why));
            }
        }
    }
    if let Some(text) = text {
        if looks_like_formula(&text) {
            sheet
                .text_formulas
                .push((reference.to_string(), text.clone()));
        }
        if scan.cell_text.len() < 20_000 {
            scan.cell_text.insert((row, col), text);
        }
    } else if !v.is_empty() && scan.cell_text.len() < 20_000 {
        scan.cell_text.insert((row, col), v.to_string());
    }
}

/// Text that a user would expect to calculate: `=SUM(B2:B9)`, or a bare
/// reference such as `Inputs!$D$6`.
pub fn looks_like_formula(text: &str) -> bool {
    let t = text.trim();
    if t.len() < 2 || t.len() > 400 {
        return false;
    }
    if let Some(rest) = t.strip_prefix('=') {
        // "=" followed by something formula-like, not "==== heading ====".
        let first = rest.chars().next().unwrap_or(' ');
        return first.is_ascii_alphanumeric() || matches!(first, '(' | '$' | '\'' | '-' | '+');
    }
    // A bare cross-sheet reference: Sheet!$A$1 or 'My Sheet'!B2.
    if let Some(i) = t.rfind('!') {
        let (sheet, cell) = (&t[..i], &t[i + 1..]);
        let sheet_ok = !sheet.is_empty()
            && (!sheet.contains(' ') || (sheet.starts_with('\'') && sheet.ends_with('\'')));
        let cell = cell.replace('$', "");
        return sheet_ok && parse_cell(&cell).is_some() && t.len() < 60;
    }
    false
}

fn check_sheet_tables(
    pkg: &Package,
    sheet_name: &str,
    scan: &SheetScan,
    rels: &[crate::pkg::Rel],
    table_names: &mut BTreeSet<String>,
    parsed: &mut BTreeSet<String>,
    problems: &mut Vec<Problem>,
) {
    for rid in &scan.table_rids {
        let Some(rel) = rels.iter().find(|r| &r.id == rid) else {
            problems.push(Problem::new(
                Severity::Breaks,
                format!("sheet {sheet_name}"),
                format!("a table points to relationship {rid}, which does not exist"),
            ));
            continue;
        };
        parsed.insert(rel.target.to_ascii_lowercase());
        let Some(t) = pkg.xml(&rel.target, problems) else {
            continue;
        };
        let part = rel.target.clone();
        let tname = t
            .attr("displayName")
            .or(t.attr("name"))
            .unwrap_or_default()
            .to_string();
        if !valid_table_name(&tname) {
            problems.push(
                Problem::new(
                    Severity::Breaks,
                    part.clone(),
                    format!("table name \"{tname}\" is not allowed"),
                )
                .fix("table names start with a letter or _, and have no spaces or punctuation"),
            );
        }
        if !table_names.insert(tname.to_lowercase()) {
            problems.push(Problem::new(
                Severity::Breaks,
                part.clone(),
                format!("two tables are named \"{tname}\""),
            ));
        }
        let Some(range) = t.attr("ref").and_then(parse_range) else {
            problems.push(Problem::new(
                Severity::Breaks,
                part.clone(),
                "the table has no valid ref",
            ));
            continue;
        };
        let width = (range.1 .0 - range.0 .0 + 1) as usize;
        let columns: Vec<&Node> = t
            .child("tableColumns")
            .map(|c| c.elems().filter(|n| n.local() == "tableColumn").collect())
            .unwrap_or_default();
        if columns.len() != width {
            problems.push(Problem::new(
                Severity::Breaks,
                part.clone(),
                format!(
                    "the table spans {width} columns but lists {}",
                    columns.len()
                ),
            ));
        }
        let mut seen = BTreeSet::new();
        for c in &columns {
            let n = c.attr("name").unwrap_or_default();
            if n.is_empty() || !seen.insert(n.to_lowercase()) {
                problems.push(
                    Problem::new(
                        Severity::Breaks,
                        part.clone(),
                        format!("table column name \"{n}\" is empty or repeated"),
                    )
                    .fix("give every table column a distinct, non-empty header"),
                );
                break;
            }
        }
        let header_rows = t
            .attr("headerRowCount")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(1);
        if header_rows > 0 {
            for (i, c) in columns.iter().enumerate() {
                let cell = scan.cell_text.get(&(range.0 .1, range.0 .0 + i as u32));
                if cell.is_none() && scan.cell_text.len() >= 20_000 {
                    // Past what the scan kept: not judged.
                    break;
                }
                let name = c.attr("name").unwrap_or_default();
                let header_matches = match cell.map(|s| s.as_str()) {
                    Some(actual) if actual.eq_ignore_ascii_case(name) => true,
                    Some(actual) => match (actual.parse::<f64>(), name.parse::<f64>()) {
                        (Ok(a), Ok(b)) if a.is_finite() && b.is_finite() => (a - b).abs() < 1e-12,
                        _ => false,
                    },
                    None => false,
                };
                if !header_matches {
                    problems.push(
                        Problem::new(
                            Severity::Breaks,
                            format!("{}!{}", quote_sheet(sheet_name), cell_name(range.0 .0 + i as u32, range.0 .1)),
                            format!(
                                "table header cell holds \"{}\" but the table calls the column \"{name}\"",
                                clip(cell.map(|s| s.as_str()).unwrap_or(""), 30)
                            ),
                        )
                        .fix("the header row's text must match the table's column names"),
                    );
                    break;
                }
            }
        }
        if let Some(af) = &scan.auto_filter {
            if let Some(f) = parse_range(af) {
                if overlaps(f, range) {
                    problems.push(
                        Problem::new(
                            Severity::Breaks,
                            format!("sheet {sheet_name}"),
                            format!(
                                "the sheet has its own filter ({af}) on top of table {tname}, which already filters"
                            ),
                        )
                        .fix("remove the sheet's autoFilter; a table brings its own"),
                    );
                }
            }
        }
    }
}

fn valid_table_name(n: &str) -> bool {
    let mut chars = n.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' || c == '\\' => {}
        _ => return false,
    }
    n.chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
        && n.len() <= 255
        && parse_cell(n).is_none()
        && !matches!(n.to_ascii_uppercase().as_str(), "R" | "C")
}

/// `B12` → (column 2, row 12), both from 1.
pub fn parse_cell(s: &str) -> Option<(u32, u32)> {
    let s = s.trim().replace('$', "");
    let split = s.find(|c: char| c.is_ascii_digit())?;
    let (letters, digits) = s.split_at(split);
    if letters.is_empty() || letters.len() > 3 || !letters.chars().all(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    let row: u32 = digits.parse().ok()?;
    let mut col = 0u32;
    for c in letters.chars() {
        col = col * 26 + (c.to_ascii_uppercase() as u32 - 'A' as u32 + 1);
    }
    ((1..=1_048_576).contains(&row) && col <= 16_384).then_some((col, row))
}

pub fn parse_range(s: &str) -> Option<Range> {
    let s = s.split_whitespace().next()?;
    match s.split_once(':') {
        Some((a, b)) => {
            let a = parse_cell(a)?;
            let b = parse_cell(b)?;
            Some(((a.0.min(b.0), a.1.min(b.1)), (a.0.max(b.0), a.1.max(b.1))))
        }
        None => {
            let a = parse_cell(s)?;
            Some((a, a))
        }
    }
}

fn overlaps(a: Range, b: Range) -> bool {
    a.0 .0 <= b.1 .0 && b.0 .0 <= a.1 .0 && a.0 .1 <= b.1 .1 && b.0 .1 <= a.1 .1
}

pub fn cell_name(col: u32, row: u32) -> String {
    let mut letters = String::new();
    let mut c = col;
    while c > 0 {
        let rem = (c - 1) % 26;
        letters.insert(0, (b'A' + rem as u8) as char);
        c = (c - 1) / 26;
    }
    format!("{letters}{row}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_names_round_trip() {
        assert_eq!(parse_cell("$AB$12"), Some((28, 12)));
        assert_eq!(cell_name(28, 12), "AB12");
        assert_eq!(parse_range("A2:K434"), Some(((1, 2), (11, 434))));
    }

    #[test]
    fn formula_shaped_text() {
        assert!(looks_like_formula("=SUM(B2:B9)"));
        assert!(looks_like_formula("Inputs!$D$6"));
        assert!(looks_like_formula("'Calc 2026'!B4"));
        assert!(!looks_like_formula("===="));
        assert!(!looks_like_formula("Note: totals include tax!"));
        assert!(!looks_like_formula("Hello!"));
    }
}

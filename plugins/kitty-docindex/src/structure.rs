//! Which blocks are headings, and at what level, from the document's own
//! evidence. Adapted from the PDF remediator's heading model
//! (`remediator/stages/heading_model.py`, `repair_headings.py`,
//! `front_matter.py`), minus everything that needs a model, a page image or
//! font weight:
//!
//! 1. **Not headings**: a line with a URL or an e-mail address; a field or
//!    caption label ("Figure 3", "Definition:"); a full sentence of prose; a
//!    figure's own labels (no real words, the same text three times or more,
//!    or a run of three headings with almost nothing between them).
//! 2. **A printed table of contents**: a dense run of numbered entries with
//!    almost no text between them is kept as text, out of the tree.
//! 3. **The numbering scheme**: "2.3", "IV.", "Appendix B", "A.1", "Part 2",
//!    "Chapter 3", "Section 4". A numbered line, or a numbered lead-in at the
//!    head of a paragraph, becomes a heading only when its number *continues*
//!    the numbers the document's headings already carry: the parent ("2" for
//!    "2.3") or an adjacent sibling ("2.2" or "2.4"). A numbered list item
//!    begins the same way, and the sequence is what tells them apart.
//! 4. **Levels** from the numbering depth; in a numbered document an
//!    unnumbered heading survives only as a standard section name (Abstract,
//!    References) or the title.
//! 5. **Split headings**: two heading lines in a row on one page are one
//!    heading; "CHAPTER 12" over its title is one heading.
//!
//! The remediator's strongest evidence for a run-in heading is bold type,
//! which `kitty-doc`'s layout does not record (pdf-extract does not pass the
//! font to its output device). Without it, a lead-in is split only when its
//! number continues the sequence.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use crate::blocks::{Block, Kind};
use crate::text::{self, plain};

fn re(p: &str) -> Regex {
    Regex::new(p).expect("static regex")
}

/// Standard section names, headings whether or not they are numbered.
pub const SECTION_NAMES: &[&str] = &[
    "abstract",
    "summary",
    "executive summary",
    "introduction",
    "background",
    "methods",
    "methodology",
    "materials and methods",
    "results",
    "findings",
    "discussion",
    "conclusion",
    "conclusions",
    "recommendations",
    "acknowledgements",
    "acknowledgments",
    "references",
    "bibliography",
    "works cited",
    "literature cited",
    "notes",
    "endnotes",
    "appendix",
    "appendices",
    "glossary",
    "definitions",
    "limitations",
    "related work",
    "future work",
    "contents",
    "table of contents",
];

fn is_section_name(t: &str) -> bool {
    let words = t
        .trim()
        .trim_end_matches([':', '.'])
        .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ' ')
        .trim()
        .to_lowercase();
    SECTION_NAMES
        .iter()
        .any(|n| words == *n || (*n == "appendix" && words.starts_with(n) && words.len() <= 40))
}

/// A number's scheme and its components.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Num {
    pub scheme: &'static str,
    pub parts: Vec<u32>,
}

impl Num {
    fn depth(&self) -> usize {
        self.parts.len()
    }
}

fn roman_value(s: &str) -> Option<u32> {
    let vals = |c: char| match c {
        'I' => Some(1),
        'V' => Some(5),
        'X' => Some(10),
        'L' => Some(50),
        'C' => Some(100),
        _ => None,
    };
    let mut total = 0i64;
    let mut prev = 0i64;
    for c in s.to_uppercase().chars().rev() {
        let v = vals(c)? as i64;
        if v < prev {
            total -= v;
        } else {
            total += v;
            prev = v;
        }
    }
    (total > 0).then_some(total as u32)
}

/// The number a heading line opens with, and the text after it.
pub fn number_of(line: &str) -> Option<(Num, String)> {
    static KEYWORD: OnceLock<Regex> = OnceLock::new();
    static ARABIC: OnceLock<Regex> = OnceLock::new();
    static ROMAN: OnceLock<Regex> = OnceLock::new();
    static LETTER: OnceLock<Regex> = OnceLock::new();
    let t = line.trim();
    let keyword = KEYWORD.get_or_init(|| {
        re(r"(?i)^(part|chapter|book|schedule|section|article|clause)\s+([0-9]+(?:\.[0-9]+)*|[ivxlc]+|[a-z])\b\.?\s*[:.–—-]*\s*(.*)$")
    });
    if let Some(c) = keyword.captures(t) {
        let word = c[1].to_lowercase();
        let n = &c[2];
        let parts: Vec<u32> = if let Ok(v) = n
            .split('.')
            .map(str::parse)
            .collect::<Result<Vec<u32>, _>>()
        {
            v
        } else if let Some(v) = roman_value(n) {
            vec![v]
        } else if n.len() == 1 {
            vec![(n.to_ascii_uppercase().as_bytes()[0] - b'A') as u32 + 1]
        } else {
            return None;
        };
        let scheme: &'static str = match word.as_str() {
            "part" | "book" => "part",
            "chapter" => "chapter",
            "schedule" => "schedule",
            // "Section 4", "Article 7", "Clause 2": a scheme of their own, so
            // the numbered items inside them ("2.", "a.") are not siblings.
            _ => "section",
        };
        return Some((Num { scheme, parts }, c[3].trim().to_string()));
    }
    let arabic = ARABIC.get_or_init(|| re(r"^(\d{1,3}(?:\.\d{1,3}){0,3})\.?\s+(\S.*)$"));
    if let Some(c) = arabic.captures(t) {
        let parts: Vec<u32> = c[1].split('.').filter_map(|p| p.parse().ok()).collect();
        if parts.first().is_some_and(|p| *p >= 1 && *p <= 400) {
            return Some((
                Num {
                    scheme: "arabic",
                    parts,
                },
                c[2].trim().to_string(),
            ));
        }
    }
    // A Roman numeral needs its full stop: "I went home." is not section I.
    let roman = ROMAN.get_or_init(|| re(r"^([IVXL]{1,5})\.\s+(\S.*)$"));
    if let Some(c) = roman.captures(t) {
        if let Some(v) = roman_value(&c[1]) {
            return Some((
                Num {
                    scheme: "roman",
                    parts: vec![v],
                },
                c[2].trim().to_string(),
            ));
        }
    }
    let letter = LETTER.get_or_init(|| {
        re(r"^(?i:appendix\s+)?([A-H])(?:\.(\d{1,2}(?:\.\d{1,2})*))?\.?\s+(\S.*)$")
    });
    if let Some(c) = letter.captures(t) {
        let rest = c[3].trim().to_string();
        let appendix = t.to_lowercase().starts_with("appendix");
        // "A Proofs" (capital after), "A.1 …", or "Appendix B".
        if appendix || c.get(2).is_some() || rest.chars().next().is_some_and(|ch| ch.is_uppercase())
        {
            let mut parts = vec![(c[1].as_bytes()[0] - b'A') as u32 + 1];
            if let Some(sub) = c.get(2) {
                parts.extend(
                    sub.as_str()
                        .split('.')
                        .filter_map(|p| p.parse::<u32>().ok()),
                );
            }
            return Some((
                Num {
                    scheme: "letter",
                    parts,
                },
                rest,
            ));
        }
    }
    None
}

/// Does `n` continue a number the document's headings carry: its parent, or
/// an adjacent sibling? (The remediator's `_continues_a_heading_sequence`.)
fn continues(n: &Num, known: &HashSet<Num>) -> bool {
    known.iter().any(|k| {
        if k.scheme != n.scheme {
            // The first appendix may follow any numbered body.
            return n.scheme == "letter" && n.parts == [1] && k.scheme == "arabic";
        }
        if n.depth() > 1 && k.parts == n.parts[..n.depth() - 1] {
            return true;
        }
        k.depth() == n.depth()
            && k.parts[..k.depth() - 1] == n.parts[..n.depth() - 1]
            && k.parts[k.depth() - 1].abs_diff(n.parts[n.depth() - 1]) == 1
    })
}

fn label_lead(t: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| {
        re(r"(?i)^(?:fig(?:ure)?|table|tab|listing|algorithm|assumption|theorem|lemma|corollary|proposition|definition|remark|proof|example|note|notes|exercise|problem|equation|eq|exhibit|chart|box|source|sources)\b\.?\s*[\w.]*[.:]?$")
    });
    let t = t.trim();
    t.ends_with(':') && !is_section_name(t) || r.is_match(t)
}

/// Words of three letters or more.
fn real_words(t: &str) -> usize {
    t.split_whitespace()
        .filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 3)
        .count()
}

fn heading_text(b: &Block) -> String {
    plain(b.md.trim_start_matches('#'))
}

fn demote(b: &mut Block) {
    if let Kind::Heading(_) = b.kind {
        b.md = b.md.trim_start_matches('#').trim().to_string();
        b.kind = Kind::Paragraph;
    }
}

fn make_heading(b: &mut Block, level: u8) {
    let t = heading_text(b);
    b.md = format!("{} {}", "#".repeat(level as usize), t);
    b.kind = Kind::Heading(level);
}

fn tokens_between(blocks: &[Block], from: usize) -> usize {
    blocks[from + 1..]
        .iter()
        .take_while(|b| !matches!(b.kind, Kind::Heading(_)))
        .map(|b| b.md.chars().count() / 4)
        .sum()
}

/// A line that reads as a sentence of prose rather than a title.
fn is_sentence(t: &str) -> bool {
    let words = t.split_whitespace().count();
    let t = t.trim();
    (words > 14 && t.ends_with(['.', '?', '!']))
        || (words > 6 && t.ends_with('.') && t.contains(", "))
        || words > 25
}

pub fn apply(blocks: &mut Vec<Block>, format: &str) {
    let pdf = format == "pdf";
    let paged_text = pdf || format == "text";

    // 1. Lines that cannot be headings.
    for b in blocks.iter_mut() {
        if let Kind::Heading(_) = b.kind {
            let t = heading_text(b);
            let url = t.contains("http://")
                || t.contains("https://")
                || t.contains("www.")
                || (t.contains('@') && t.contains('.'));
            if url || t.chars().count() > 150 || (pdf && (label_lead(&t) || is_sentence(&t))) {
                demote(b);
            }
        }
    }
    if pdf {
        // A figure's own labels: no real words, or the same text again and again.
        let mut seen: HashMap<String, usize> = HashMap::new();
        for b in blocks.iter() {
            if let Kind::Heading(_) = b.kind {
                *seen.entry(heading_text(b).to_lowercase()).or_default() += 1;
            }
        }
        for b in blocks.iter_mut() {
            if let Kind::Heading(_) = b.kind {
                let t = heading_text(b);
                let n = t.split_whitespace().count();
                let numbered = number_of(&t).is_some();
                if !numbered
                    && (real_words(&t) == 0
                        || (n >= 3 && real_words(&t) * 2 < n)
                        || seen.get(&t.to_lowercase()).copied().unwrap_or(0) >= 3)
                {
                    demote(b);
                }
            }
        }
        // A run of three or more headings with almost nothing between them is
        // a diagram's labels (numbered ones stay; they are checked below).
        let heads: Vec<usize> = (0..blocks.len())
            .filter(|&i| matches!(blocks[i].kind, Kind::Heading(_)))
            .collect();
        let mut run: Vec<usize> = Vec::new();
        let mut runs: Vec<Vec<usize>> = Vec::new();
        for &h in &heads {
            let short = tokens_between(blocks, h) < 15;
            let adjacent = run.last().is_some_and(|&p| {
                blocks[p].page == blocks[h].page && tokens_between(blocks, p) < 15
            });
            if !run.is_empty() && !adjacent {
                runs.push(std::mem::take(&mut run));
            }
            if short || !run.is_empty() {
                run.push(h);
            }
            if !short {
                runs.push(std::mem::take(&mut run));
            }
        }
        runs.push(run);
        // A stack of real headings (a part's title over its first section
        // and subsection) has titles of several words; a diagram's labels
        // are mostly one or two.
        let labels = |r: &Vec<usize>| {
            let short = r
                .iter()
                .filter(|&&i| heading_text(&blocks[i]).split_whitespace().count() <= 2)
                .count();
            short * 3 >= r.len() * 2
        };
        let runs: Vec<Vec<usize>> = runs
            .into_iter()
            .filter(|r| r.len() >= 3 && labels(r))
            .collect();
        for r in runs {
            for i in r {
                let t = heading_text(&blocks[i]);
                if number_of(&t).is_none() && !is_section_name(&t) {
                    demote(&mut blocks[i]);
                }
            }
        }
    }

    // 2. A printed table of contents: five or more numbered entries in a row
    //    with almost nothing between them.
    let mut toc: HashSet<usize> = HashSet::new();
    {
        let numbered: Vec<usize> = (0..blocks.len())
            .filter(|&i| {
                let b = &blocks[i];
                let t = match b.kind {
                    Kind::Heading(_) => heading_text(b),
                    // Up to two or three entries the converter ran together.
                    Kind::Paragraph | Kind::List
                        if b.md.chars().count() < 300 && !b.md.trim_end().ends_with('.') =>
                    {
                        plain(&b.md)
                    }
                    _ => return false,
                };
                number_of(&t).is_some()
            })
            .collect();
        let mut run: Vec<usize> = Vec::new();
        let flush = |run: &mut Vec<usize>, toc: &mut HashSet<usize>| {
            if run.len() >= 5 {
                toc.extend(run.iter().copied());
            }
            run.clear();
        };
        for (k, &i) in numbered.iter().enumerate() {
            let gap: usize = match numbered.get(k + 1) {
                Some(&j) => blocks[i + 1..j]
                    .iter()
                    .map(|b| b.md.chars().count() / 4)
                    .sum(),
                None => usize::MAX,
            };
            run.push(i);
            if gap >= 20 {
                flush(&mut run, &mut toc);
            }
        }
        flush(&mut run, &mut toc);
        // Everything under a "Contents" heading, up to the first paragraph
        // of running prose, is the contents too.
    // Only run the aggressive "Contents" TOC demotion on PDFs (clean
    // Markdown/DOCX documents rarely have un-nested PDF TOC lines).
    let is_pdf = blocks.iter().any(|b| b.page.is_some());
    if is_pdf {
        let mut i = 0;
        while i < blocks.len() {
            let is_contents = matches!(blocks[i].kind, Kind::Heading(_) | Kind::Paragraph)
                && matches!(
                    heading_text(&blocks[i])
                        .to_lowercase()
                        .trim()
                        .trim_end_matches([':', '.']),
                    "contents" | "table of contents"
                );
            if is_contents {
                let mut j = i + 1;
                while j < blocks.len() {
                    let t = plain(&blocks[j].md);
                    let prose = blocks[j].kind == Kind::Paragraph
                        && t.chars().count() >= 150
                        && (t.trim_end().ends_with('.') || t.contains(". "));
                    if prose {
                        break;
                    }
                    toc.insert(j);
                    j += 1;
                }
                i = j;
            }
            i += 1;
        }
    }
        for &i in &toc {
            demote(&mut blocks[i]);
            blocks[i].aside = true;
        }
    }

    // Running heads: the first or last line of a page that, digits aside,
    // opens or closes another page too ("Chapter 2 — The GDPR").
    if pdf {
        let key = |b: &Block| -> String {
            plain(&b.md)
                .to_lowercase()
                .chars()
                .filter(|c| !c.is_ascii_digit())
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut edges: Vec<usize> = Vec::new();
        for i in 0..blocks.len() {
            let first = i == 0 || blocks[i - 1].page != blocks[i].page;
            let last = i + 1 == blocks.len() || blocks[i + 1].page != blocks[i].page;
            if (first || last) && blocks[i].md.chars().count() <= 90 && !blocks[i].md.contains('\n')
            {
                edges.push(i);
            }
        }
        let mut pages: HashMap<String, HashSet<Option<u32>>> = HashMap::new();
        for &i in &edges {
            pages
                .entry(key(&blocks[i]))
                .or_default()
                .insert(blocks[i].page);
        }
        for &i in &edges {
            let k = key(&blocks[i]);
            if k.chars().filter(|c| c.is_alphabetic()).count() >= 3 && pages[&k].len() >= 2 {
                demote(&mut blocks[i]);
                blocks[i].aside = true;
            }
        }
    }

    // 3. The numbering scheme. Numbers the headings carry…
    let mut known: HashSet<Num> = blocks
        .iter()
        .filter(|b| matches!(b.kind, Kind::Heading(_)))
        .filter_map(|b| number_of(&heading_text(b)).map(|(n, _)| n))
        .collect();
    // …or, for a scheme no heading carries (plain text, a licence, an Act
    // whose section titles are set as body lines), a run of numbered lines
    // counting 1, 2, 3 from the start.
    if paged_text {
        let mut per_scheme: HashMap<&'static str, usize> = HashMap::new();
        for n in &known {
            *per_scheme.entry(n.scheme).or_default() += 1;
        }
        // A scheme one stray heading carries ("CHAPTER 12" on an Act's
        // cover) is still counted from the lines.
        let carried: HashSet<&'static str> = per_scheme
            .into_iter()
            .filter(|(_, c)| *c >= 2)
            .map(|(s, _)| s)
            .collect();
        // Per scheme, the longest run; a "1" starts a new one.
        let mut seqs: HashMap<&'static str, (Vec<Num>, Vec<Num>)> = HashMap::new();
        for b in blocks.iter().filter(|b| !b.aside) {
            if let Some((n, _)) = candidate(b) {
                if carried.contains(n.scheme) || n.depth() != 1 {
                    continue;
                }
                let (best, seq) = seqs.entry(n.scheme).or_default();
                if n.parts[0] == 1 {
                    if seq.len() > best.len() {
                        *best = std::mem::take(seq);
                    }
                    seq.clear();
                }
                if n.parts[0] == seq.len() as u32 + 1 {
                    seq.push(n);
                }
            }
        }
        for (best, seq) in seqs.into_values() {
            let longest = if seq.len() > best.len() { seq } else { best };
            if longest.len() >= 3 {
                known.extend(longest);
            }
        }
    }
    if paged_text && !known.is_empty() {
        // Promote, repeating while new numbers extend the sequence. A number
        // is used once (chapters once in each part); when the same number
        // comes twice on one page, the later line is the heading (a running
        // head or a contents line sits above it).
        for _ in 0..4 {
            let mut changed = false;
            let mut used: HashSet<Num> = HashSet::new();
                let mut i = 0;
            while i < blocks.len() {
                if let Kind::Heading(_) = blocks[i].kind {
                    if let Some((n, _)) = number_of(&heading_text(&blocks[i])) {
                        if n.scheme == "part" {
                            used.retain(|u| u.scheme != "chapter");
                        }
                        used.insert(n);
                    }
                    i += 1;
                    continue;
                }
                if blocks[i].aside {
                    i += 1;
                    continue;
                }
                if let Some((n, split)) = candidate(&blocks[i]) {
                    let again_on_page = blocks[i + 1..]
                        .iter()
                        .take_while(|b| b.page == blocks[i].page)
                        .any(|b| candidate(b).is_some_and(|(m, _)| m == n));
                    if continues(&n, &known) && !used.contains(&n) && !again_on_page {
                        if n.scheme == "part" {
                            used.retain(|u| u.scheme != "chapter");
                        }
                        match split {
                            None => make_heading(&mut blocks[i], 2),
                            Some(at) => {
                                let mut head = blocks[i].clone();
                                let body = blocks[i].md[at..].trim().to_string();
                                head.md = blocks[i].md[..at].trim().to_string();
                                // Split the source range too when it is exact.
                                if let (true, Some(r)) = (blocks[i].exact, blocks[i].src.clone()) {
                                    head.src = Some(r.start..r.start + at);
                                    blocks[i].src = Some(r.start + at..r.end);
                                } else {
                                    head.exact = false;
                                    blocks[i].exact = false;
                                }
                                make_heading(&mut head, 2);
                                blocks[i].md = body;
                                blocks.insert(i, head);
                                i += 1;
                            }
                        }
                        used.insert(n.clone());
                        known.insert(n);
                        changed = true;
                    }
                }
                i += 1;
            }
            if !changed {
                break;
            }
        }
    }

    // A number already used by an earlier heading is not a new section (a
    // figure's label, a list in an appendix).
    {
        let mut used: HashSet<Num> = HashSet::new();
        for b in blocks.iter_mut() {
            if let Kind::Heading(_) = b.kind {
                if let Some((n, _)) = number_of(&heading_text(b)) {
                    if n.scheme == "part" {
                        used.retain(|u| u.scheme != "chapter");
                    }
                    if !used.insert(n) && pdf {
                        demote(b);
                    }
                }
            }
        }
    }

    // 4. Levels from the numbering.
    let numbered_doc = blocks
        .iter()
        .filter(|b| matches!(b.kind, Kind::Heading(_)))
        .filter(|b| number_of(&heading_text(b)).is_some())
        .count()
        >= 4;
    if numbered_doc {
        let has = |s: &str| {
            blocks.iter().any(|b| {
                matches!(b.kind, Kind::Heading(_))
                    && number_of(&heading_text(b)).is_some_and(|(n, _)| n.scheme == s)
            })
        };
        let (has_part, has_chapter) = (has("part") || has("schedule"), has("chapter"));
        let base = 1 + u8::from(has_part) + u8::from(has_chapter);
        let first_numbered = blocks
            .iter()
            .position(|b| {
                matches!(b.kind, Kind::Heading(_)) && number_of(&heading_text(b)).is_some()
            })
            .unwrap_or(0);
        let mut title_seen = false;
        for (i, b) in blocks.iter_mut().enumerate() {
            let Kind::Heading(_) = b.kind else { continue };
            let t = heading_text(b);
            match number_of(&t) {
                Some((n, _)) => {
                    let level = match n.scheme {
                        "part" | "schedule" => 2,
                        "chapter" => 1 + 1 + u8::from(has_part),
                        _ => base + n.depth().min(4) as u8,
                    };
                    make_heading(b, level.min(6));
                }
                None if is_section_name(&t) => make_heading(b, base + 1),
                None if i < first_numbered && !title_seen => {
                    title_seen = true;
                    make_heading(b, 1);
                }
                None if pdf => demote(b),
                None => {}
            }
        }
    }

    // 5. Standard section names set as plain lines ("Bibliography:").
    let level = if numbered_doc {
        let has_part = blocks.iter().any(|b| {
            matches!(b.kind, Kind::Heading(2))
                && number_of(&heading_text(b)).is_some_and(|(n, _)| n.scheme == "part")
        });
        2 + u8::from(has_part)
    } else {
        let levels: Vec<u8> = blocks
            .iter()
            .filter_map(|b| match b.kind {
                Kind::Heading(l) => Some(l),
                _ => None,
            })
            .collect();
        match levels.as_slice() {
            [] => 1,
            [only] => (only + 1).min(6),
            [_, rest @ ..] => *rest.iter().min().expect("non-empty"),
        }
    };
    let mut times: HashMap<String, usize> = HashMap::new();
    for b in blocks.iter() {
        *times.entry(plain(&b.md).to_lowercase()).or_default() += 1;
    }
    for b in blocks.iter_mut() {
        if b.kind == Kind::Paragraph
            && !b.aside
            && times
                .get(&plain(&b.md).to_lowercase())
                .copied()
                .unwrap_or(0)
                < 3
            && !b.md.trim_start().starts_with(|c: char| c.is_ascii_digit())
            && b.md.chars().count() <= 45
            && !b.md.contains('\n')
            && is_section_name(&b.md)
        {
            let t = b.md.trim().trim_end_matches(':').trim().to_string();
            b.md = format!("{} {}", "#".repeat(level as usize), t);
            b.kind = Kind::Heading(level);
        }
    }

    // 6. Split headings: "CHAPTER 12" over its title, or one heading set on
    //    two lines.
    if paged_text {
        let mut i = 0;
        while i + 1 < blocks.len() {
            let (a, b) = (&blocks[i], &blocks[i + 1]);
            // "PART 2" over its title set as a plain line ("GENERAL PROCESSING").
            if let (Kind::Heading(la), Kind::Paragraph) = (a.kind, b.kind) {
                let ta = heading_text(a);
                let tb = plain(&b.md);
                let bare = number_of(&ta).is_some_and(|(n, rest)| {
                    matches!(n.scheme, "part" | "chapter" | "schedule") && rest.is_empty()
                });
                if bare
                    && !b.aside
                    && tb.chars().count() <= 80
                    && !tb.contains('\n')
                    && number_of(&tb).is_none()
                    && !tb.trim_end().ends_with('.')
                {
                    blocks[i].md = format!("{} {}: {}", "#".repeat(la as usize), ta, tb.trim());
                    let gone = blocks.remove(i + 1);
                    crate::blocks::join_src(&mut blocks[i], &gone);
                    continue;
                }
            }
            let (Kind::Heading(la), Kind::Heading(lb)) = (a.kind, b.kind) else {
                i += 1;
                continue;
            };
            let (ta, tb) = (heading_text(a), heading_text(b));
            let bare_keyword = number_of(&ta).is_some_and(|(n, rest)| {
                matches!(n.scheme, "part" | "chapter" | "schedule") && rest.is_empty()
            });
            let one_heading = la == lb
                && a.page == b.page
                && number_of(&tb).is_none()
                && !is_section_name(&tb)
                && !ta.ends_with(['.', ':', '?', '!'])
                && ta.chars().count() + tb.chars().count() <= 140
                // Without the type to compare, only a line that cannot stand
                // alone: the first ends on a function word or a comma, or the
                // second carries on in lower case or is a word or two.
                && (ta.ends_with([',', '-', '–', '&'])
                    || ta
                        .split_whitespace()
                        .last()
                        .is_some_and(|w| TITLE_SMALL.contains(&w.to_lowercase().as_str()))
                    || tb.chars().next().is_some_and(|c| c.is_lowercase())
                    || tb.split_whitespace().count() <= 2);
            if bare_keyword && number_of(&tb).is_none() || one_heading {
                let joined = if bare_keyword {
                    format!("{ta}: {tb}")
                } else {
                    format!("{ta} {tb}")
                };
                blocks[i].md = format!("{} {}", "#".repeat(la as usize), joined);
                let gone = blocks.remove(i + 1);
                crate::blocks::join_src(&mut blocks[i], &gone);
                // One merge per heading: a third line is the next heading.
            }
            i += 1;
        }
    }
}

/// Every word capitalised but the function words.
fn title_like(t: &str) -> bool {
    t.split_whitespace().all(|w| {
        w.chars().next().is_some_and(|c| !c.is_lowercase())
            || TITLE_SMALL.contains(&w.to_lowercase().as_str())
    })
}

/// Function words a title may hold in lower case.
const TITLE_SMALL: &[&str] = &[
    "a", "an", "and", "as", "at", "by", "for", "from", "in", "into", "of", "on", "or", "the", "to",
    "vs", "via", "with", "without",
];

/// A paragraph or list block that opens with a section number: its number and,
/// for a lead-in at the head of a longer paragraph, the byte offset where the
/// heading ends (`None`: the whole block is the heading).
fn candidate(b: &Block) -> Option<(Num, Option<usize>)> {
    if !matches!(b.kind, Kind::Paragraph | Kind::List) {
        return None;
    }
    let md = b.md.trim_start();
    let first_line = md.lines().next().unwrap_or("");
    let line = plain(first_line);
    let (n, rest) = number_of(&line)?;
    // A standalone line: short, a title rather than a sentence.
    let words = rest.split_whitespace().count();
    let whole = md.lines().count() == 1 && md.chars().count() <= 110;
    if rest.chars().next().is_some_and(|c| c.is_lowercase()) {
        // "Schedule 11 provides for…": a sentence that names a section.
        return None;
    }
    if whole {
        let rest_t = rest.trim_end_matches(['.', ':']);
        if (1..=12).contains(&words)
            && (!rest.ends_with('.') || words <= 6 || title_like(rest_t))
            && !label_lead(&line)
            && real_words(rest_t) >= 1
            && !is_sentence(&rest)
        {
            return Some((n, None));
        }
        if words == 0 && matches!(n.scheme, "part" | "chapter" | "schedule") {
            return Some((n, None));
        }
        return None;
    }
    // A lead-in: number, a short title, then the paragraph. Include the
    // trimmed leading byte offset so `apply()` slices `blocks[i].md` at the
    // right UTF-8 char boundary (prevents panic on indented lead-in blocks).
    let lead = b.md.len() - md.len();
    let title_end = lead_in_end(md)?;
    Some((n, Some(lead + title_end)))
}

/// Where a numbered lead-in's title ends in `md`: after a title closed by a
/// full stop ("2.3. Kinship terms. The Nuer…"), or after a run of capitalised
/// words, dropping the last one when it opens the sentence that follows
/// ("2.1 Unsupervised Feature-based Approaches Learning widely…").
fn lead_in_end(md: &str) -> Option<usize> {
    let words = text::words(md);
    // Skip the number (and a keyword before it).
    let mut k = 0;
    while k < words.len() {
        let w = &words[k].surface;
        let lw = w.to_lowercase();
        let numberish = w.chars().all(|c| c.is_ascii_digit() || c == '.')
            || roman_value(w).is_some() && w.chars().all(|c| c.is_ascii_uppercase())
            || (w.len() == 1 && w.chars().all(|c| c.is_ascii_uppercase()))
            || [
                "part", "chapter", "section", "article", "clause", "schedule", "appendix",
            ]
            .contains(&lw.as_str());
        if !numberish {
            break;
        }
        k += 1;
    }
    let start = k;
    let mut last_cap: Option<usize> = None;
    let mut end_word: Option<usize> = None;
    while k < words.len() && k - start < 12 {
        let w = &words[k];
        let after = &md[w.start + w.surface.len()..];
        let cap = w.surface.chars().next().is_some_and(|c| c.is_uppercase());
        let small = TITLE_SMALL.contains(&w.surface.to_lowercase().as_str());
        if after.starts_with([':', '?']) {
            // A label or a question ("1. Question: Does…"), not a title.
            return None;
        }
        if cap || (small && k > start) {
            if cap {
                last_cap = Some(k);
            }
            // A full stop closes a run-in title.
            if after.starts_with('.') && !after.starts_with("..") {
                end_word = Some(k);
                break;
            }
            k += 1;
            continue;
        }
        // A lower-case content word: the capitalised word before it opened
        // the sentence.
        if let Some(c) = last_cap {
            if c > start {
                let mut e = c - 1;
                while e > start && TITLE_SMALL.contains(&words[e].surface.to_lowercase().as_str()) {
                    e -= 1;
                }
                end_word = Some(e);
            }
        }
        break;
    }
    let e = end_word?;
    if e < start || e - start + 1 > 10 {
        return None;
    }
    let w = &words[e];
    let mut end = w.start + w.surface.len();
    if md[end..].starts_with('.') {
        end += 1;
    }
    // The rest must carry on as a sentence.
    let rest = md[end..].trim_start();
    if rest.chars().count() < 20 || !rest.chars().next().is_some_and(|c| c.is_uppercase()) {
        return None;
    }
    Some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> Option<(&'static str, Vec<u32>)> {
        number_of(s).map(|(n, _)| (n.scheme, n.parts))
    }

    #[test]
    fn numbering_schemes() {
        assert_eq!(n("2.3 Kinship terms"), Some(("arabic", vec![2, 3])));
        assert_eq!(n("IV. RESULTS"), Some(("roman", vec![4])));
        assert_eq!(
            n("A.1 Illustration of the tasks"),
            Some(("letter", vec![1, 1]))
        );
        assert_eq!(n("Appendix B Proofs"), Some(("letter", vec![2])));
        assert_eq!(n("PART 2"), Some(("part", vec![2])));
        assert_eq!(
            n("Section 3 – License Conditions."),
            Some(("section", vec![3]))
        );
        assert_eq!(n("Section 1 -- Definitions."), Some(("section", vec![1])));
        assert_eq!(n("2018 CHAPTER 12"), None);
        assert_eq!(n("I went home."), None);
    }

    #[test]
    fn continuation() {
        let known: HashSet<Num> = [Num {
            scheme: "arabic",
            parts: vec![2, 2],
        }]
        .into_iter()
        .collect();
        let c = |p: Vec<u32>| {
            continues(
                &Num {
                    scheme: "arabic",
                    parts: p,
                },
                &known,
            )
        };
        assert!(c(vec![2, 3]));
        assert!(c(vec![2, 1]));
        assert!(c(vec![2, 2, 1]));
        assert!(!c(vec![5]));
    }

    #[test]
    fn lead_ins() {
        let cut = |s: &str| lead_in_end(s).map(|e| s[..e].to_string());
        assert_eq!(
            cut("2.1 Unsupervised Feature-based Approaches Learning widely applicable representations of words has been studied.").as_deref(),
            Some("2.1 Unsupervised Feature-based Approaches")
        );
        assert_eq!(
            cut("2. Grant of Copyright License. Subject to the terms and conditions of this License, each Contributor grants…").as_deref(),
            Some("2. Grant of Copyright License.")
        );
        assert_eq!(
            cut("1. We show that the method works on every benchmark we tried, and more.")
                .as_deref(),
            None
        );
    }
}

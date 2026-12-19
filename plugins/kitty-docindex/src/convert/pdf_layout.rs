//! PDF → markdown from where the text sits, not only what it says.
//!
//! kitty-doc's `pdf_layout` gives every line of the text layer with its box
//! and type size. That turns the guesses the plain-text path makes into
//! measurements, adapted from the PDF remediator's text-layer stages:
//!
//! * **Paragraphs** break where the line spacing opens up, where a line is
//!   indented past the column's edge, where the type size changes, or after a
//!   short line that ends a sentence.
//! * **Headings** are blocks set clearly larger than the body (levels by size,
//!   largest first), the PDF's bookmarks when they are verified to be on their
//!   pages, and short all-capital lines standing alone.
//! * **Running heads, footers and page numbers** are text that repeats at the
//!   same place on at least three pages no more than two apart (books alternate
//!   their heads between facing pages), or a bare number at a page's edge. The
//!   printed page numbers are kept, so a citation can say the page as printed.
//! * **Reading order** changes only where it is a fact: a page with no two
//!   lines side by side is read top to bottom; a page with a clear gutter and
//!   enough text on both sides is read down the left column, then the right,
//!   with full-width lines closing a section; anything else keeps the order the
//!   PDF draws it in. Reordering text that was right is worse than leaving it.
//!
//! A page the layout cannot read (or reads much less of than the plain text)
//! falls back to the plain-text path, page by page.
//!
//! Copied unchanged from Bacon (`src-tauri/src/import/pdf_layout.rs`) for the
//! document-index prototype. See docs/DOCUMENT_INDEX.md.

use std::collections::{HashMap, HashSet};

use kitty_doc::tools::pdf_layout::{LayoutLine, PageLayout};

use super::pdf::{
    bullet_text, caps_heading, clear_vocabulary, ends_sentence, is_page_number, join_line,
    normalize, page_note, paragraphs, render, set_vocabulary, shape, starts_numbered, starts_upper,
    strip_marker, verified_outline, PdfText, Piece,
};

/// How far into the page (as a fraction of its height) running heads and
/// footers can sit.
const EDGE_BAND: f64 = 0.11;
/// A heading is set at least this much larger than the body.
const HEADING_RATIO: f64 = 1.18;
/// Text repeated at one place on this many pages is furniture…
const REPEAT_N: usize = 3;
/// …counting pages no more than this far apart.
const REPEAT_STRIDE: u32 = 2;

fn round_half(x: f64) -> f64 {
    (x * 2.0).round() / 2.0
}

/// The size most of the document's text is set in.
fn body_size(pages: &[&PageLayout]) -> f64 {
    let mut by: HashMap<i64, usize> = HashMap::new();
    for p in pages {
        for l in &p.lines {
            *by.entry((round_half(l.size) * 2.0) as i64).or_default() += l.text.chars().count();
        }
    }
    by.into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
        .map(|(k, _)| k as f64 / 2.0)
        .unwrap_or(10.0)
        .max(4.0)
}

fn in_edge_band(l: &LayoutLine, height: f64) -> bool {
    height > 0.0 && (l.top() < height * EDGE_BAND || l.bottom() > height * (1.0 - EDGE_BAND))
}

/// The longest run of pages, each within `REPEAT_STRIDE` of the last.
fn longest_chain(pages: &mut [u32]) -> usize {
    pages.sort_unstable();
    let (mut best, mut run) = (0usize, 0usize);
    for (i, p) in pages.iter().enumerate() {
        run = if i > 0 && p - pages[i - 1] <= REPEAT_STRIDE && *p != pages[i - 1] {
            run + 1
        } else if i > 0 && *p == pages[i - 1] {
            run
        } else {
            1
        };
        best = best.max(run);
    }
    best
}

/// A number set at the start or end of a running head (`4 Vol. 78 …`,
/// `… Folklore 403`), or a folio standing alone.
fn edge_number(text: &str) -> Option<u32> {
    let t = text.trim();
    if is_page_number(t) {
        let digits: String = t.chars().filter(char::is_ascii_digit).collect();
        // "3 of 12": the first number.
        let first: String = t
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        return first.parse().ok().or_else(|| digits.parse().ok());
    }
    let toks: Vec<&str> = t.split_whitespace().collect();
    // OCR reads a page number's 1 as I or l and its 0 as o or O ("I8",
    // "Io"); at a page's edge, and checked against the page sequence, that
    // reading is safe.
    let num = |s: &str| -> Option<u32> {
        let s = s.trim_matches(|c: char| matches!(c, '.' | ',' | '[' | ']' | '(' | ')'));
        if s.is_empty() || s.chars().count() > 4 {
            return None;
        }
        let mapped: Option<String> = s
            .chars()
            .map(|c| match c {
                '0'..='9' => Some(c),
                'I' | 'l' | '|' => Some('1'),
                'o' | 'O' => Some('0'),
                _ => None,
            })
            .collect();
        let mapped = mapped?;
        // At least one real digit, or a two-character I/o pair like "Io".
        if !s.chars().any(|c| c.is_ascii_digit()) && s.chars().count() < 2 {
            return None;
        }
        mapped.parse().ok()
    };
    toks.first()
        .and_then(|s| num(s))
        .or_else(|| toks.last().and_then(|s| num(s)))
}

/// A line's shape for matching running heads: letters and digit positions
/// only, so OCR's stray spaces ("M ASCULINITY") and punctuation do not
/// make the same head look different.
fn head_key(text: &str) -> String {
    shape(text)
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '#')
        .collect()
}

/// Which lines of which pages are furniture, and the printed page numbers.
struct Furniture {
    drop: HashSet<(u32, usize)>,
    labels: Vec<(i64, String)>,
}

fn find_furniture(pages: &[&PageLayout]) -> Furniture {
    let mut by_place: HashMap<(String, i64), Vec<u32>> = HashMap::new();
    let mut by_text: HashMap<String, Vec<u32>> = HashMap::new();
    for p in pages {
        for l in &p.lines {
            if !in_edge_band(l, p.height) {
                continue;
            }
            let s = head_key(&l.text);
            if s.chars().count() < 3 {
                continue;
            }
            let bucket = ((l.baseline / p.height.max(1.0)) * 30.0).round() as i64;
            by_place
                .entry((s.clone(), bucket))
                .or_default()
                .push(p.page);
            by_text.entry(s).or_default().push(p.page);
        }
    }
    let text_pages = pages.len();
    let repeated_place: HashSet<(String, i64)> = by_place
        .into_iter()
        .filter_map(|(k, mut v)| (longest_chain(&mut v) >= REPEAT_N).then_some(k))
        .collect();
    let repeated_text: HashSet<String> = by_text
        .into_iter()
        .filter_map(|(k, mut v)| {
            v.dedup();
            (text_pages >= REPEAT_N && v.len() >= (text_pages / 3).max(REPEAT_N)).then_some(k)
        })
        .collect();

    let mut drop = HashSet::new();
    for p in pages {
        for (i, l) in p.lines.iter().enumerate() {
            if !in_edge_band(l, p.height) {
                continue;
            }
            let s = head_key(&l.text);
            let bucket = ((l.baseline / p.height.max(1.0)) * 30.0).round() as i64;
            if is_page_number(&l.text)
                || repeated_place.contains(&(s.clone(), bucket))
                || repeated_text.contains(&s)
            {
                drop.insert((p.page, i));
            }
        }
    }

    // Page numbers by position, not by text: a number at the start or end of
    // a line at a page's edge, following the pages at one offset. Once the
    // offset is clear, a running head whose wording varies from page to page
    // (a scan's OCR) is still known by the number it carries.
    let mut offsets: HashMap<i64, HashSet<u32>> = HashMap::new();
    for p in pages {
        for l in p.lines.iter().filter(|l| in_edge_band(l, p.height)) {
            if let Some(n) = edge_number(&l.text) {
                offsets
                    .entry(n as i64 - p.page as i64)
                    .or_default()
                    .insert(p.page);
            }
        }
    }
    let need = REPEAT_N.max(pages.len() * 3 / 10);
    let mut labels = Vec::new();
    if let Some((k, seen)) = offsets
        .into_iter()
        .filter(|(k, _)| *k != 0)
        .max_by(|a, b| a.1.len().cmp(&b.1.len()).then(b.0.cmp(&a.0)))
    {
        if seen.len() >= need {
            for p in pages {
                for (i, l) in p.lines.iter().enumerate() {
                    if in_edge_band(l, p.height)
                        && edge_number(&l.text) == u32::try_from(p.page as i64 + k).ok()
                    {
                        drop.insert((p.page, i));
                    }
                }
            }
            let lo = *seen.iter().min().unwrap_or(&0);
            let hi = *seen.iter().max().unwrap_or(&0);
            for p in pages {
                if p.page >= lo && p.page <= hi && p.page as i64 + k > 0 {
                    labels.push((p.page as i64, (p.page as i64 + k).to_string()));
                }
            }
        }
    }
    Furniture { drop, labels }
}

/// Lines `a` and `b` sit side by side: they overlap vertically by more than
/// half the shorter one and not at all horizontally.
fn side_by_side(a: &LayoutLine, b: &LayoutLine) -> bool {
    let overlap = a.bottom().min(b.bottom()) - a.top().max(b.top());
    let shorter = (a.bottom() - a.top()).min(b.bottom() - b.top());
    overlap > shorter * 0.5 && (a.x1 <= b.x0 || b.x1 <= a.x0)
}

/// The column a line spanning more than one column is given.
const SPAN: u8 = u8::MAX;

/// A gutter between `lo` and `hi`: an x that almost no line crosses, with
/// enough full lines on both sides set beside each other.
fn find_gutter(lines: &[&LayoutLine], lo: f64, hi: f64) -> Option<f64> {
    let span = hi - lo;
    if !span.is_finite() || span <= 0.0 {
        return None;
    }
    let body: Vec<&&LayoutLine> = lines
        .iter()
        .filter(|l| l.text.chars().count() >= 12 && l.x0 >= lo - 1.0 && l.x1 <= hi + 1.0)
        .collect();
    if body.len() < 12 {
        return None;
    }
    // Bound iteration count regardless of page coordinate scale (prevents
    // infinite loops when a malformed PDF reports a huge MediaBox width).
    let step = (span / 250.0).max(2.0);
    let mut best: Option<(f64, usize, usize)> = None;
    let mut x = lo + span * 0.25;
    while x <= lo + span * 0.75 {
        let crossing = body
            .iter()
            .filter(|l| l.x0 < x - 2.0 && l.x1 > x + 2.0)
            .count();
        let left = body.iter().filter(|l| l.x1 <= x).count();
        let right = body.iter().filter(|l| l.x0 >= x).count();
        let score = left.min(right);
        let better = match best {
            None => true,
            Some((_, c, s)) => crossing < c || (crossing == c && score > s),
        };
        if better {
            best = Some((x, crossing, score));
        }
        x += step;
    }
    let (x, crossing, _) = best?;
    let left: Vec<&&&LayoutLine> = body.iter().filter(|l| l.x1 <= x).collect();
    let right: Vec<&&&LayoutLine> = body.iter().filter(|l| l.x0 >= x).collect();
    let median_width = |v: &[&&&LayoutLine]| {
        let mut w: Vec<f64> = v.iter().map(|l| l.x1 - l.x0).collect();
        w.sort_by(f64::total_cmp);
        w.get(w.len() / 2).copied().unwrap_or(0.0)
    };
    let pairs = right
        .iter()
        .filter(|r| left.iter().any(|l| side_by_side(l, r)))
        .count();
    (left.len() >= 6
        && right.len() >= 6
        && crossing * 100 <= body.len() * 8
        && pairs >= 3
        && median_width(&left) >= span * 0.2
        && median_width(&right) >= span * 0.2)
        .then_some(x)
}

/// Every gutter on the page, left to right: found across the page, then
/// again within each side (three columns have two gutters).
fn find_gutters(lines: &[&LayoutLine], lo: f64, hi: f64, depth: u8) -> Vec<f64> {
    if depth == 0 {
        return Vec::new();
    }
    let Some(g) = find_gutter(lines, lo, hi) else {
        return Vec::new();
    };
    let left: Vec<&LayoutLine> = lines.iter().filter(|l| l.x1 <= g + 1.0).copied().collect();
    let right: Vec<&LayoutLine> = lines.iter().filter(|l| l.x0 >= g - 1.0).copied().collect();
    let mut out = find_gutters(&left, lo, g, depth - 1);
    out.push(g);
    out.extend(find_gutters(&right, g, hi, depth - 1));
    out
}

/// The column a line sits in, or `SPAN` when it crosses a gutter.
fn column_of(l: &LayoutLine, gutters: &[f64]) -> u8 {
    if gutters.iter().any(|g| l.x0 < g - 1.0 && l.x1 > g + 1.0) {
        return SPAN;
    }
    gutters.iter().filter(|g| l.x0 >= **g - 1.0).count() as u8
}

/// A bullet drawn on its own (its glyph a little off the text's baseline, or
/// set apart by a tab) joins the text just to its right: `•` + `Propp, …` is
/// one line `• Propp, …`.
fn attach_bullets(mut lines: Vec<LayoutLine>) -> Vec<LayoutLine> {
    let is_bullet = |t: &str| {
        let t = t.trim();
        t.chars().count() == 1 && bullet_text(&format!("{t} x")).is_some()
    };
    let mut used = vec![false; lines.len()];
    for i in 0..lines.len() {
        if used[i] || !is_bullet(&lines[i].text) {
            continue;
        }
        let b = lines[i].clone();
        let target = lines
            .iter()
            .enumerate()
            .filter(|(j, l)| {
                *j != i
                    && !used[*j]
                    && !is_bullet(&l.text)
                    && l.x0 >= b.x0
                    && l.x0 - b.x1 < l.size * 3.0
                    && (l.baseline - b.baseline).abs() < l.size * 0.6
            })
            .min_by(|a, c| (a.1.x0 - b.x1).total_cmp(&(c.1.x0 - b.x1)))
            .map(|(j, _)| j);
        if let Some(j) = target {
            let text = format!("{} {}", b.text.trim(), lines[j].text);
            lines[j].text = text;
            lines[j].x0 = b.x0;
            used[i] = true;
        }
    }
    lines
        .into_iter()
        .zip(used)
        .filter_map(|(l, u)| (!u).then_some(l))
        .collect()
}

/// The page's lines in reading order, each with its column.
fn reading_order<'a>(lines: &[&'a LayoutLine], width: f64) -> Vec<(&'a LayoutLine, u8)> {
    let by_position = |v: &mut Vec<(&'a LayoutLine, u8)>| {
        v.sort_by(|a, b| {
            a.0.baseline
                .total_cmp(&b.0.baseline)
                .then(a.0.x0.total_cmp(&b.0.x0))
        });
    };
    let gutters = if width > 0.0 {
        find_gutters(lines, 0.0, width, 3)
    } else {
        Vec::new()
    };
    if !gutters.is_empty() {
        let mut all: Vec<(&LayoutLine, u8)> =
            lines.iter().map(|l| (*l, column_of(l, &gutters))).collect();
        by_position(&mut all);
        let columns = gutters.len() as u8 + 1;
        let mut out = Vec::with_capacity(all.len());
        let mut register: Vec<(&LayoutLine, u8)> = Vec::new();
        // A section: each column top to bottom, left to right.
        let flush = |out: &mut Vec<(&'a LayoutLine, u8)>, reg: &mut Vec<(&'a LayoutLine, u8)>| {
            for c in 0..columns {
                out.extend(reg.iter().filter(|(_, col)| *col == c).copied());
            }
            reg.clear();
        };
        for item in all {
            if item.1 == SPAN {
                flush(&mut out, &mut register);
                out.push(item);
            } else {
                register.push(item);
            }
        }
        flush(&mut out, &mut register);
        return out;
    }
    let ambiguous = lines.iter().enumerate().any(|(i, a)| {
        lines[i + 1..]
            .iter()
            .any(|b| side_by_side(a, b) && (a.baseline - b.baseline).abs() > a.size * 0.3)
    });
    let mut v: Vec<(&LayoutLine, u8)> = lines.iter().map(|l| (*l, 0)).collect();
    if !ambiguous {
        // Nothing side by side (cells of one row aside): top to bottom is
        // the only order there is.
        by_position(&mut v);
    }
    v
}

fn percentile(mut v: Vec<f64>, pct: usize) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    Some(v[(v.len() * pct / 100).min(v.len() - 1)])
}

/// A run of lines that belong together before it is classified.
struct Block {
    lines: Vec<String>,
    size: f64,
    bullet: bool,
    chars: usize,
}

impl Block {
    fn new(line: &LayoutLine, bullet: bool) -> Self {
        Block {
            lines: vec![line.text.clone()],
            size: line.size,
            bullet,
            chars: line.text.chars().count(),
        }
    }
}

/// Group ordered lines into blocks.
fn blocks(ordered: &[(&LayoutLine, u8)], spacing: f64, body: f64) -> Vec<Block> {
    // Each column's edges, from its fuller lines.
    let mut edges: HashMap<u8, (f64, f64)> = HashMap::new();
    let mut cols: Vec<u8> = ordered.iter().map(|(_, c)| *c).collect();
    cols.sort_unstable();
    cols.dedup();
    for col in cols {
        let full: Vec<&LayoutLine> = ordered
            .iter()
            .filter(|(l, c)| *c == col && l.text.chars().count() >= 20)
            .map(|(l, _)| *l)
            .collect();
        if let (Some(left), Some(right)) = (
            percentile(full.iter().map(|l| l.x0).collect(), 20),
            percentile(full.iter().map(|l| l.x1).collect(), 80),
        ) {
            edges.insert(col, (left, right));
        }
    }
    let mut out: Vec<Block> = Vec::new();
    let mut prev: Option<(&LayoutLine, u8)> = None;
    for &(line, col) in ordered {
        let bullet = bullet_text(&line.text).is_some();
        let Some((p, pcol)) = prev else {
            out.push(Block::new(line, bullet));
            prev = Some((line, col));
            continue;
        };
        let size = line.size.max(p.size).max(1.0);
        let delta = line.baseline - p.baseline;
        let current = out.last_mut().expect("a block exists after the first line");
        // A cell beside the last one (a table row): same line, same block.
        if col == pcol && delta.abs() < size * 0.3 && line.x0 >= p.x1 {
            current
                .lines
                .last_mut()
                .expect("block has a line")
                .push(' ');
            current
                .lines
                .last_mut()
                .expect("block has a line")
                .push_str(&line.text);
            current.chars += line.text.chars().count();
            prev = Some((line, col));
            continue;
        }
        let (left, right) = edges.get(&col).copied().unwrap_or((line.x0, line.x1));
        let new_block = if col != pcol || delta <= 0.0 {
            // A new column (or a jump back up): join only in this rare branch
            // (avoids O(L^2) allocation on every line).
            let joined_so_far = current.lines.join(" ");
            ends_sentence(&joined_so_far)
                || !line.text.chars().next().is_some_and(char::is_lowercase)
        } else {
            // Larger type is set with wider spacing (a two-line heading).
            let scaled = spacing * (line.size.max(p.size) / body).max(1.0);
            let gap = delta > scaled * 1.45;
            let size_change = (line.size - p.size).abs() > (p.size * 0.12).max(1.0);
            let indented = line.x0 > left + line.size * 0.7 && p.x0 < left + p.size * 0.5;
            let short_prev =
                p.x1 < right - p.size * 3.0 && (ends_sentence(&p.text) || starts_upper(&line.text));
            let item = bullet || starts_numbered(&line.text);
            // A bullet's wrapped lines are indented to its text.
            let bullet_wrap = current.bullet && line.x0 > p.x0 - 1.0 && !item && !gap;
            !bullet_wrap && (gap || size_change || indented || short_prev || item)
        };
        if new_block {
            out.push(Block::new(line, bullet));
        } else {
            current.lines.push(line.text.clone());
            current.chars += line.text.chars().count();
        }
        prev = Some((line, col));
    }
    out
}

/// Does this block read like a heading, whatever its size? Short, starting
/// with a capital or a number, not ending like prose, and not a
/// `Label: value` line (a cover page's "Published by: …").
fn heading_shaped(b: &Block) -> bool {
    let text = b.lines.join(" ");
    let t = text.trim();
    let words = t.split_whitespace().count();
    let letters = t.chars().filter(|c| c.is_alphabetic()).count();
    let starts_well = t
        .chars()
        .next()
        .is_some_and(|c| c.is_uppercase() || c.is_ascii_digit() || "\"“'‘(".contains(c));
    let label_value = t.split_once(": ").is_some_and(|(label, value)| {
        let numbered = ["section", "chapter", "part", "unit", "week", "appendix"]
            .iter()
            .any(|w| label.to_lowercase().starts_with(w));
        !numbered && label.split_whitespace().count() <= 3 && value.len() > label.len()
    });
    b.lines.len() <= 3
        && b.chars <= 160
        && words <= 20
        && letters >= 3
        && starts_well
        && !t.ends_with(['.', ',', ';', '-'])
        && !label_value
}

/// The heading level for each size that heading-shaped blocks are set in,
/// clearly larger than the body: the largest is 1, at most three levels.
fn heading_levels(blocks: &[&Block], body: f64) -> Vec<(f64, u8)> {
    let mut sizes: Vec<f64> = blocks
        .iter()
        .filter(|b| b.size >= body * HEADING_RATIO && heading_shaped(b))
        .map(|b| round_half(b.size))
        .collect();
    sizes.sort_by(|a, b| b.total_cmp(a));
    sizes.dedup_by(|a, b| (*a - *b).abs() < 1.0);
    sizes
        .into_iter()
        .enumerate()
        .map(|(i, s)| (s, (i + 1).min(3) as u8))
        .collect()
}

fn level_for(size: f64, levels: &[(f64, u8)]) -> Option<u8> {
    levels
        .iter()
        .filter(|(s, _)| size >= *s - 1.0)
        .map(|(_, l)| *l)
        .min()
}

/// A drop cap (a large first letter set apart) belongs to the paragraph after
/// it: `S` + `ummer's end returned` is "Summer's end returned".
fn fold_drop_caps(blocks: Vec<Block>, body: f64) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::with_capacity(blocks.len());
    let mut carry: Option<String> = None;
    for mut b in blocks {
        let one = b.lines.join("");
        let is_cap = b.chars <= 2
            && b.size >= body * 1.6
            && one.chars().all(char::is_alphabetic)
            && !one.is_empty();
        if is_cap {
            carry = Some(one);
            continue;
        }
        if let Some(cap) = carry.take() {
            if let Some(first) = b.lines.first_mut() {
                if first.chars().next().is_some_and(char::is_lowercase) {
                    *first = format!("{cap}{first}");
                } else {
                    *first = format!("{cap} {first}");
                }
            }
        }
        out.push(b);
    }
    out
}

/// Turn a page's blocks into the pieces `render` writes.
fn pieces(
    blocks: Vec<Block>,
    body: f64,
    levels: &[(f64, u8)],
    outline: &[(u8, String)],
) -> Vec<Piece> {
    let caps_level = levels
        .iter()
        .map(|(_, l)| *l)
        .max()
        .map_or(3, |m| (m + 1).min(3));
    let mut out = Vec::new();
    for b in blocks {
        let one_line = b.lines.join(" ");
        let norm = normalize(&one_line);
        if let Some((level, title)) = outline
            .iter()
            .find(|(_, t)| !t.trim().is_empty() && normalize(t) == norm)
        {
            out.push(Piece::Heading(*level, title.trim().to_string()));
            continue;
        }
        if b.size >= body * HEADING_RATIO && heading_shaped(&b) {
            if let Some(level) = level_for(b.size, levels) {
                out.push(Piece::Heading(level, one_line.trim().to_string()));
                continue;
            }
        }
        // All capitals at body size or larger (captions are set smaller).
        let caption = ["fig", "figure", "table", "photo", "plate", "source"]
            .iter()
            .any(|w| one_line.to_lowercase().starts_with(w));
        if b.lines.len() <= 2
            && caps_heading(&one_line)
            && heading_shaped(&b)
            && b.size >= body * 0.95
            && !caption
            && outline.is_empty()
        {
            out.push(Piece::Heading(caps_level, one_line.trim().to_string()));
            continue;
        }
        let mut text = String::new();
        for (i, l) in b.lines.iter().enumerate() {
            let l = if i == 0 && b.bullet {
                bullet_text(l).unwrap_or(l)
            } else {
                l.as_str()
            };
            if text.is_empty() {
                text.push_str(l.trim());
            } else {
                join_line(&mut text, l.trim());
            }
        }
        if !text.trim().is_empty() {
            out.push(if b.bullet {
                Piece::Bullet(text)
            } else {
                Piece::Para(text)
            });
        }
    }
    out
}

/// Typical distance between consecutive body lines.
fn line_spacing(pages: &[&PageLayout], body: f64) -> f64 {
    let mut deltas = Vec::new();
    for p in pages {
        for w in p.lines.windows(2) {
            let d = w[1].baseline - w[0].baseline;
            let body_lines = (w[0].size - body).abs() < 1.0 && (w[1].size - body).abs() < 1.0;
            if body_lines && d > body * 0.8 && d < body * 2.5 {
                deltas.push(d);
            }
        }
    }
    percentile(deltas, 50).unwrap_or(body * 1.25)
}

/// Convert a PDF from its per-page plain text (kitty-doc's, which carries
/// the scanned-page notes) and its line layout.
pub fn convert(
    texts: Vec<(u32, String)>,
    layout: Vec<PageLayout>,
    outline: &[(u32, String, u32)],
) -> PdfText {
    let by_page: HashMap<u32, &PageLayout> = layout.iter().map(|p| (p.page, p)).collect();
    let mut image_only = Vec::new();
    let mut failed = Vec::new();
    // Per page: a note, the layout, or plain-text lines to fall back on.
    enum Source<'a> {
        Note(&'static str),
        Layout(&'a PageLayout),
        Text(Vec<String>),
    }
    let mut sources: Vec<(u32, Source)> = Vec::new();
    for (page, text) in &texts {
        let body = strip_marker(*page, text);
        if let Some((note, scanned)) = page_note(body) {
            if scanned {
                image_only.push(*page);
            } else {
                failed.push(*page);
            }
            sources.push((*page, Source::Note(note)));
            continue;
        }
        let plain_chars = body.chars().filter(|c| !c.is_whitespace()).count();
        match by_page.get(page) {
            Some(l)
                if !l.lines.is_empty()
                    && l.lines
                        .iter()
                        .map(|x| x.text.chars().filter(|c| !c.is_whitespace()).count())
                        .sum::<usize>()
                        * 2
                        >= plain_chars =>
            {
                sources.push((*page, Source::Layout(l)));
            }
            _ => sources.push((
                *page,
                Source::Text(body.lines().map(|l| l.replace('\t', " ")).collect()),
            )),
        }
    }

    let layout_pages: Vec<&PageLayout> = sources
        .iter()
        .filter_map(|(_, s)| match s {
            Source::Layout(l) => Some(*l),
            _ => None,
        })
        .collect();
    let page_text = |p: u32| -> Option<String> {
        sources
            .iter()
            .find(|(n, _)| *n == p)
            .and_then(|(_, s)| match s {
                Source::Layout(l) => Some(
                    l.lines
                        .iter()
                        .map(|x| x.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                Source::Text(t) => Some(t.join(" ")),
                Source::Note(_) => None,
            })
    };
    let all_text: Vec<String> = sources
        .iter()
        .filter_map(|(_, s)| match s {
            Source::Layout(l) => Some(
                l.lines
                    .iter()
                    .map(|x| x.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            Source::Text(t) => Some(t.join("\n")),
            Source::Note(_) => None,
        })
        .collect();
    set_vocabulary(all_text.iter().map(String::as_str));
    let outline = verified_outline(outline, page_text);

    let body = body_size(&layout_pages);
    let spacing = line_spacing(&layout_pages, body);
    let furniture = find_furniture(&layout_pages);

    // Every layout page's blocks first: heading levels are read from the
    // whole document's heading-shaped blocks.
    let mut page_blocks: HashMap<u32, Vec<Block>> = HashMap::new();
    for (page, source) in &sources {
        if let Source::Layout(l) = source {
            let kept: Vec<LayoutLine> = attach_bullets(
                l.lines
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !furniture.drop.contains(&(*page, *i)))
                    .map(|(_, x)| x.clone())
                    .collect(),
            );
            let kept: Vec<&LayoutLine> = kept.iter().collect();
            let ordered = reading_order(&kept, l.width);
            page_blocks.insert(*page, fold_drop_caps(blocks(&ordered, spacing, body), body));
        }
    }
    let all_blocks: Vec<&Block> = page_blocks.values().flatten().collect();
    let levels = heading_levels(&all_blocks, body);

    let mut out = Vec::new();
    for (page, source) in &sources {
        let page_outline: Vec<(u8, String)> = outline
            .iter()
            .filter(|(_, _, p)| p == page)
            .map(|(level, title, _)| ((*level).clamp(1, 6) as u8, title.clone()))
            .collect();
        let md = match source {
            Source::Note(note) => note.to_string(),
            Source::Text(lines) => render(paragraphs(lines, 80, &page_outline)),
            Source::Layout(_) => render(pieces(
                page_blocks.remove(page).unwrap_or_default(),
                body,
                &levels,
                &page_outline,
            )),
        };
        out.push((Some(*page as i64), md));
    }
    clear_vocabulary();
    PdfText {
        pages: out,
        image_only,
        failed,
        labels: furniture.labels,
    }
}

/// Diagnostic for the import probe: the pages read as two columns.
#[cfg(test)]
pub(crate) fn two_column_pages(path: &std::path::Path) -> Vec<u32> {
    let Ok(layout) = kitty_doc::tools::pdf_layout::extract_pdf_layout(path) else {
        return Vec::new();
    };
    layout
        .iter()
        .filter(|p| {
            let refs: Vec<&LayoutLine> = p.lines.iter().collect();
            !find_gutters(&refs, 0.0, p.width, 3).is_empty()
        })
        .map(|p| p.page)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(x0: f64, x1: f64, baseline: f64, size: f64, text: &str) -> LayoutLine {
        LayoutLine {
            x0,
            x1,
            baseline,
            size,
            text: text.to_string(),
        }
    }

    /// A page of body text lines at 12pt spacing, `n` lines from `y`.
    fn prose(x0: f64, x1: f64, y: f64, n: usize, words: &str) -> Vec<LayoutLine> {
        (0..n)
            .map(|i| {
                line(
                    x0,
                    x1,
                    y + i as f64 * 12.0,
                    10.0,
                    &format!("{words} line {i} goes on and on"),
                )
            })
            .collect()
    }

    fn page(n: u32, lines: Vec<LayoutLine>) -> PageLayout {
        PageLayout {
            page: n,
            width: 600.0,
            height: 800.0,
            lines,
        }
    }

    fn texts(layout: &[PageLayout]) -> Vec<(u32, String)> {
        layout
            .iter()
            .map(|p| {
                let body: Vec<&str> = p.lines.iter().map(|l| l.text.as_str()).collect();
                (
                    p.page,
                    format!("--- Page {} ---\n{}", p.page, body.join("\n")),
                )
            })
            .collect()
    }

    #[test]
    fn paragraphs_break_at_indents_and_gaps_and_headings_come_from_size() {
        let mut lines = vec![line(60.0, 300.0, 100.0, 16.0, "Myth and Legend")];
        lines.push(line(
            74.0,
            540.0,
            130.0,
            10.0,
            "Folktales are prose narratives which are",
        ));
        lines.push(line(
            60.0,
            540.0,
            142.0,
            10.0,
            "regarded as fiction and told for amuse-",
        ));
        lines.push(line(60.0, 300.0, 154.0, 10.0, "ment by many."));
        lines.push(line(
            74.0,
            540.0,
            166.0,
            10.0,
            "Myths are prose narratives which are held",
        ));
        lines.push(line(
            60.0,
            400.0,
            178.0,
            10.0,
            "to be true accounts of the remote past.",
        ));
        let layout = vec![page(1, lines)];
        let out = convert(texts(&layout), layout, &[]);
        assert_eq!(
            out.pages[0].1,
            "# Myth and Legend\n\nFolktales are prose narratives which are regarded as fiction and told for amusement by many.\n\nMyths are prose narratives which are held to be true accounts of the remote past."
        );
    }

    #[test]
    fn two_columns_are_read_left_then_right() {
        let mut lines = vec![line(
            60.0,
            540.0,
            60.0,
            10.0,
            "A Title Across Both Columns Of The Page",
        )];
        let left = prose(60.0, 290.0, 100.0, 8, "left");
        let right = prose(310.0, 540.0, 100.0, 8, "right");
        // Drawn interleaved, row by row.
        for (l, r) in left.into_iter().zip(right) {
            lines.push(l);
            lines.push(r);
        }
        let refs: Vec<&LayoutLine> = lines.iter().collect();
        let order = reading_order(&refs, 600.0);
        let texts: Vec<&str> = order.iter().map(|(l, _)| l.text.as_str()).collect();
        assert!(texts[0].starts_with("A Title"));
        assert!(texts[1].starts_with("left line 0"));
        assert!(texts[8].starts_with("left line 7"));
        assert!(texts[9].starts_with("right line 0"));
    }

    #[test]
    fn three_columns_are_read_in_order() {
        let mut lines = Vec::new();
        let cols = [
            prose(40.0, 200.0, 100.0, 8, "first"),
            prose(215.0, 375.0, 100.0, 8, "second"),
            prose(390.0, 560.0, 100.0, 8, "third"),
        ];
        for i in 0..8 {
            for c in &cols {
                lines.push(c[i].clone());
            }
        }
        let refs: Vec<&LayoutLine> = lines.iter().collect();
        let order = reading_order(&refs, 600.0);
        let texts: Vec<&str> = order.iter().map(|(l, _)| l.text.as_str()).collect();
        assert!(texts[7].starts_with("first line 7"), "{texts:?}");
        assert!(texts[8].starts_with("second line 0"), "{texts:?}");
        assert!(texts[16].starts_with("third line 0"), "{texts:?}");
    }

    #[test]
    fn a_page_with_something_beside_the_text_keeps_its_order() {
        // A short note in the margin, not a column: left alone.
        let mut lines = prose(60.0, 450.0, 100.0, 6, "body");
        lines.insert(0, line(480.0, 560.0, 127.0, 8.0, "margin"));
        let refs: Vec<&LayoutLine> = lines.iter().collect();
        let order = reading_order(&refs, 600.0);
        assert_eq!(order[0].0.text, "margin");
    }

    #[test]
    fn running_heads_and_folios_go_and_printed_numbers_are_kept() {
        let layout: Vec<PageLayout> = (1..=5u32)
            .map(|n| {
                let mut lines = vec![line(
                    60.0,
                    400.0,
                    40.0,
                    9.0,
                    &format!("{} Journal of American Folklore", 400 + n),
                )];
                lines.extend(prose(60.0, 540.0, 100.0, 5, &format!("page {n} text")));
                lines.push(line(290.0, 300.0, 780.0, 9.0, &format!("{}", 400 + n)));
                page(n, lines)
            })
            .collect();
        let out = convert(texts(&layout), layout, &[]);
        for (_, text) in &out.pages {
            assert!(!text.contains("Journal of American Folklore"), "{text}");
            assert!(!text.contains("\n40"), "{text}");
        }
        assert_eq!(out.labels.first(), Some(&(1, "401".to_string())));
        assert_eq!(out.labels.len(), 5);
    }

    #[test]
    fn bullets_keep_their_wrapped_lines() {
        let lines = vec![
            line(60.0, 540.0, 100.0, 10.0, "Readings for the week:"),
            line(
                60.0,
                540.0,
                114.0,
                10.0,
                "\u{2022} Propp, Morphology of the Folktale, which runs",
            ),
            line(72.0, 300.0, 126.0, 10.0, "to two lines"),
            line(
                60.0,
                540.0,
                138.0,
                10.0,
                "\u{2022} Dundes, Interpreting Folklore",
            ),
        ];
        let layout = vec![page(1, lines)];
        let out = convert(texts(&layout), layout, &[]);
        assert_eq!(
            out.pages[0].1,
            "Readings for the week:\n\n- Propp, Morphology of the Folktale, which runs to two lines\n- Dundes, Interpreting Folklore"
        );
    }
}

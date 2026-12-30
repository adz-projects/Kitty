//! The built document: sections (author or generated), passages, labels and
//! indexes. See docs/DOCUMENT_INDEX.md for the design.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::blocks::{self, Block, Kind};
use crate::convert;
use crate::index::Index;
use crate::text::{self, clip, content_words, plain, sentences, tokens};
use crate::tiling::{self, Params, Unit};

/// A readable section is at most this many tokens; longer ones get
/// generated subsections, so one read always takes a whole leaf.
pub const SECTION_MAX: usize = 2500;
/// A generated section is at least this many tokens.
pub const SECTION_MIN: usize = 400;
/// A body longer than this is first divided into parts with a wide window.
const PART_TRIGGER: usize = 4 * SECTION_MAX;
const PART_MIN: usize = 3000;
const PART_MAX: usize = 12_000;

/// Passages are packed to about this many characters…
const PASSAGE_TARGET: usize = 1200;
/// …and a block that would take one past this starts the next.
const PASSAGE_MAX: usize = 2000;

#[derive(Debug, Clone)]
pub struct Passage {
    pub md: String,
    /// Plain text, for search and snippets.
    pub plain: String,
    /// The innermost section the passage belongs to.
    pub section: usize,
    pub pages: Option<(u32, u32)>,
    pub labels: Option<(String, String)>,
    pub tokens: usize,
}

#[derive(Debug, Clone)]
pub struct Section {
    /// `s2.1`
    pub id: String,
    pub title: String,
    /// True when the title is generated (the section's distinctive terms),
    /// not the author's heading.
    pub generated: bool,
    pub depth: usize,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    /// Every passage in the section and its subsections, in order.
    pub passages: Range<usize>,
    pub tokens: usize,
    pub terms: Vec<String>,
    pub central: Option<String>,
    /// For a flowing document: the bytes of the source the section and its
    /// subsections came from, heading included.
    pub span: Option<Range<usize>>,
}

pub struct Document {
    pub id: String,
    pub path: PathBuf,
    pub title: String,
    /// The web address the file was saved from, when the caller knows it.
    pub url: Option<String>,
    pub format: &'static str,
    pub paged: bool,
    pub page_count: usize,
    pub scanned: Vec<u32>,
    pub failed: Vec<u32>,
    pub has_labels: bool,
    pub passages: Vec<Passage>,
    pub sections: Vec<Section>,
    pub roots: Vec<usize>,
    pub index: Index,
    pub tokens: usize,
}

impl Document {
    pub fn section_by_id(&self, id: &str) -> Option<usize> {
        let id = id.trim().trim_start_matches('§');
        let id = if id.starts_with('s') {
            id.to_string()
        } else {
            format!("s{id}")
        };
        self.sections.iter().position(|s| s.id == id)
    }

    /// The section path of a passage: `§2.1 Market overview`.
    pub fn place(&self, passage: usize) -> String {
        let s = &self.sections[self.passages[passage].section];
        format!("§{} {}", &s.id[1..], self.display_title(s))
    }

    pub fn display_title(&self, s: &Section) -> String {
        if s.generated {
            format!("[{}]", s.title)
        } else {
            s.title.clone()
        }
    }

    /// "page 34", "pages 34–36", "slide 4", or "" for a flowing document.
    /// Spelled out, so a page is never read as a passage id ("p34").
    pub fn page_ref(&self, pages: Option<(u32, u32)>, labels: Option<&(String, String)>) -> String {
        let Some((a, b)) = pages else {
            return String::new();
        };
        if self.format == "slides" {
            return if a == b {
                format!("slide {a}")
            } else {
                format!("slides {a}–{b}")
            };
        }
        let (la, lb) = match labels {
            Some((x, y)) => (x.clone(), y.clone()),
            None => (a.to_string(), b.to_string()),
        };
        if la == lb {
            format!("page {la}")
        } else {
            format!("pages {la}–{lb}")
        }
    }

    pub fn passage_ref(&self, i: usize) -> String {
        let p = &self.passages[i];
        self.page_ref(p.pages, p.labels.as_ref())
    }

    pub fn section_pages(&self, s: &Section) -> String {
        if s.passages.is_empty() {
            return String::new();
        }
        let first = &self.passages[s.passages.start];
        let last = &self.passages[s.passages.end - 1];
        let pages = match (first.pages, last.pages) {
            (Some((a, _)), Some((_, b))) => Some((a, b)),
            _ => None,
        };
        let labels = match (&first.labels, &last.labels) {
            (Some((a, _)), Some((_, b))) => Some((a.clone(), b.clone())),
            _ => None,
        };
        self.page_ref(pages, labels.as_ref())
    }

    /// Leaf sections in reading order.
    pub fn leaves(&self) -> Vec<usize> {
        (0..self.sections.len())
            .filter(|&i| self.sections[i].children.is_empty())
            .collect()
    }
}

/// A stable id from the file's path, size and modification time.
pub fn document_id(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let key = format!(
        "{}|{}|{}",
        path.to_string_lossy().to_lowercase(),
        meta.len(),
        mtime
    );
    let mut h: u64 = 0xcbf29ce484222325;
    for b in key.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    Ok(format!("d{:06x}", h & 0xff_ffff))
}

// ---------------------------------------------------------------- the tree

struct Node {
    title: String,
    generated: bool,
    /// The blocks before the first child (the heading block first, if any).
    body: Vec<Block>,
    children: Vec<Node>,
}

fn block_tokens(b: &Block) -> usize {
    tokens(b.md.chars().count())
}

fn body_tokens(body: &[Block]) -> usize {
    body.iter().map(block_tokens).sum()
}

/// Headings → a tree. The root's own body is the text before any heading.
fn tree(blocks: Vec<Block>) -> Node {
    let mut root = Node {
        title: String::new(),
        generated: false,
        body: Vec::new(),
        children: Vec::new(),
    };
    // Path of (level, index path) to the open nodes.
    let mut stack: Vec<(u8, Vec<usize>)> = Vec::new();
    fn at<'a>(root: &'a mut Node, path: &[usize]) -> &'a mut Node {
        let mut n = root;
        for &i in path {
            n = &mut n.children[i];
        }
        n
    }
    for b in blocks {
        if let Kind::Heading(level) = b.kind {
            while stack.last().is_some_and(|(l, _)| *l >= level) {
                stack.pop();
            }
            let parent_path = stack.last().map(|(_, p)| p.clone()).unwrap_or_default();
            let parent = at(&mut root, &parent_path);
            parent.children.push(Node {
                title: plain(&b.md),
                generated: false,
                body: vec![b],
                children: Vec::new(),
            });
            let mut path = parent_path;
            path.push(parent.children.len() - 1);
            stack.push((level, path));
            continue;
        }
        let path = stack.last().map(|(_, p)| p.clone()).unwrap_or_default();
        at(&mut root, &path).body.push(b);
    }
    root
}

fn units(body: &[Block]) -> Vec<Unit> {
    body.iter()
        .map(|b| Unit {
            stems: content_words(&b.md).into_iter().map(|w| w.stem).collect(),
            tokens: block_tokens(b),
        })
        .collect()
}

fn split_at(body: Vec<Block>, cuts: &[usize]) -> Vec<Vec<Block>> {
    let mut out = Vec::new();
    let mut rest = body;
    for (k, &c) in cuts.iter().enumerate().rev() {
        let _ = k;
        let tail = rest.split_off(c);
        out.push(tail);
    }
    out.push(rest);
    out.reverse();
    out
}

/// Divide a too-long body into generated sections (two levels when it is
/// very long).
fn tile(body: Vec<Block>) -> Vec<Node> {
    let total = body_tokens(&body);
    if total <= SECTION_MAX || body.len() < 2 {
        return Vec::new();
    }
    if total > PART_TRIGGER {
        let cuts: Vec<usize> = tiling::segment(
            &units(&body),
            Params {
                window: 200,
                min: PART_MIN,
                max: PART_MAX,
                cutoff_sd: 0.0,
            },
        )
        .into_iter()
        .map(|c| c.0)
        .collect();
        if !cuts.is_empty() {
            return split_at(body, &cuts)
                .into_iter()
                .map(|part| {
                    let children = tile(part.clone());
                    if children.is_empty() {
                        generated(part)
                    } else {
                        Node {
                            title: String::new(),
                            generated: true,
                            body: Vec::new(),
                            children,
                        }
                    }
                })
                .collect();
        }
    }
    let cuts: Vec<usize> = tiling::segment(
        &units(&body),
        Params {
            window: 60,
            min: SECTION_MIN,
            max: SECTION_MAX,
            cutoff_sd: -0.5,
        },
    )
    .into_iter()
    .map(|c| c.0)
    .collect();
    if cuts.is_empty() {
        return Vec::new();
    }
    split_at(body, &cuts).into_iter().map(generated).collect()
}

fn generated(body: Vec<Block>) -> Node {
    Node {
        title: String::new(),
        generated: true,
        body,
        children: Vec::new(),
    }
}

/// Give every over-long body generated sections, bottom up.
fn size(node: &mut Node) {
    for c in &mut node.children {
        size(c);
    }
    let own = body_tokens(&node.body);
    if own <= SECTION_MAX {
        return;
    }
    let body = std::mem::take(&mut node.body);
    let new = tile(body.clone());
    if new.is_empty() {
        node.body = body;
        return;
    }
    let mut new = new;
    new.append(&mut node.children);
    node.children = new;
}

// ---------------------------------------------------------------- build

pub fn build(path: &Path) -> Result<Document, String> {
    build_as(path, None, None)
}

/// `build`, with the title to show when the text itself has none (else the
/// file's name) and the address it came from.
pub fn build_as(path: &Path, title: Option<&str>, url: Option<&str>) -> Result<Document, String> {
    let id = document_id(path)?;
    let conv = convert::convert(path)?;
    let page_count = conv.pages.len();
    let has_labels = conv.pages.iter().any(|p| p.label.is_some());
    let blocks = blocks::blocks(&conv);
    if blocks.is_empty() {
        return Err(format!("{} has no readable text", path.display()));
    }
    let stem_title = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "Untitled".to_string());

    let mut root = tree(blocks);
    // One heading over everything is the document's title.
    let mut title = stem_title;
    if root.children.len() == 1
        && root.children[0]
            .body
            .first()
            .is_some_and(|b| matches!(b.kind, Kind::Heading(1)))
        && body_tokens(&root.body) < 100
        && (!root.children[0].children.is_empty() || root.children[0].body.len() > 1)
    {
        let only = root.children.pop().expect("one child");
        title = only.title.clone();
        let mut body = std::mem::take(&mut root.body);
        // The title line itself is the card's title, not text of a section.
        body.extend(only.body.into_iter().skip(1));
        root.body = body;
        root.children = only.children;
    }
    // Text before the first heading becomes a section of its own.
    if !root.body.is_empty() {
        let pre = std::mem::take(&mut root.body);
        let mut node = generated(pre);
        if root.children.is_empty() {
            // No headings at all: the whole document is one body.
            size(&mut node);
            if node.children.is_empty() {
                node.generated = false;
                node.title = title.clone();
                root.children.push(node);
            } else {
                root.children = node.children;
            }
        } else {
            size(&mut node);
            if node.children.is_empty() {
                root.children.insert(0, node);
            } else {
                // A long untitled opening: its generated sections stand at the
                // top level beside the author's.
                let mut rest = std::mem::take(&mut root.children);
                root.children = node.children;
                root.children.append(&mut rest);
            }
        }
    }
    for c in &mut root.children {
        size(c);
    }

    // Flatten: sections in pre-order and passages.
    let mut sections: Vec<Section> = Vec::new();
    let mut passages: Vec<Passage> = Vec::new();
    let mut carry: Vec<Block> = Vec::new();
    let mut roots = Vec::new();
    for (i, child) in root.children.into_iter().enumerate() {
        let idx = flatten(
            child,
            format!("s{}", i + 1),
            1,
            None,
            &mut sections,
            &mut passages,
            &mut carry,
        );
        roots.push(idx);
    }
    if !carry.is_empty() {
        let last = sections.len() - 1;
        push_passage(&mut passages, &carry, last);
        extend_ranges(&mut sections, last, passages.len());
    }

    label(&mut sections, &passages);
    let index = Index::build(&passages, &sections);
    let tokens_total = passages.iter().map(|p| p.tokens).sum();
    Ok(Document {
        id,
        path: path.to_path_buf(),
        title,
        url: url.map(str::to_string),
        format: conv.format,
        paged: conv.paged,
        page_count,
        scanned: conv.scanned,
        failed: conv.failed,
        has_labels,
        passages,
        sections,
        roots,
        index,
        tokens: tokens_total,
    })
}

fn extend_ranges(sections: &mut [Section], mut s: usize, end: usize) {
    loop {
        sections[s].passages.end = end;
        match sections[s].parent {
            Some(p) => s = p,
            None => break,
        }
    }
}

fn flatten(
    node: Node,
    id: String,
    depth: usize,
    parent: Option<usize>,
    sections: &mut Vec<Section>,
    passages: &mut Vec<Passage>,
    carry: &mut Vec<Block>,
) -> usize {
    let idx = sections.len();
    // The section's source: its own blocks and, below, its subsections'.
    let mut parts: Vec<Option<Range<usize>>> = node.body.iter().map(|b| b.src.clone()).collect();
    sections.push(Section {
        id: id.clone(),
        title: node.title,
        generated: node.generated,
        depth,
        parent,
        children: Vec::new(),
        passages: passages.len()..passages.len(),
        tokens: 0,
        terms: Vec::new(),
        central: None,
        span: None,
    });
    // Own body: pack blocks; headings never end a passage on their own.
    let mut current: Vec<Block> = std::mem::take(carry);
    let mut chars: usize = current.iter().map(|b| b.md.chars().count()).sum();
    let only_headings = |v: &[Block]| v.iter().all(|b| matches!(b.kind, Kind::Heading(_)));
    for b in node.body {
        let n = b.md.chars().count();
        let starts_new = matches!(b.kind, Kind::Heading(_)) || b.kind == Kind::Note;
        if !current.is_empty()
            && !only_headings(&current)
            && (starts_new || chars + n > PASSAGE_MAX || chars >= PASSAGE_TARGET)
        {
            push_passage(passages, &current, idx);
            current.clear();
            chars = 0;
        }
        chars += n;
        current.push(b);
    }
    if !current.is_empty() {
        if only_headings(&current) && !node.children.is_empty() {
            // A heading with no text of its own leads into its first child.
            *carry = current;
        } else {
            push_passage(passages, &current, idx);
        }
    }
    for (i, child) in node.children.into_iter().enumerate() {
        let c = flatten(
            child,
            format!("{id}.{}", i + 1),
            depth + 1,
            Some(idx),
            sections,
            passages,
            carry,
        );
        sections[idx].children.push(c);
        parts.push(sections[c].span.clone());
    }
    sections[idx].span = parts.into_iter().reduce(union).flatten();
    sections[idx].passages.end = passages.len();
    sections[idx].tokens = passages[sections[idx].passages.clone()]
        .iter()
        .map(|p| p.tokens)
        .sum();
    idx
}

fn union(a: Option<Range<usize>>, b: Option<Range<usize>>) -> Option<Range<usize>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.start.min(b.start)..a.end.max(b.end)),
        _ => None,
    }
}

fn push_passage(passages: &mut Vec<Passage>, blocks: &[Block], section: usize) {
    let md = blocks
        .iter()
        .map(|b| b.md.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let pages = {
        let ps: Vec<u32> = blocks.iter().filter_map(|b| b.page).collect();
        match (ps.first(), ps.last()) {
            (Some(a), Some(b)) => Some((*a, *b)),
            _ => None,
        }
    };
    let labels = {
        let ls: Vec<&String> = blocks.iter().filter_map(|b| b.label.as_ref()).collect();
        match (ls.first(), ls.last()) {
            (Some(a), Some(b)) => Some(((*a).clone(), (*b).clone())),
            _ => None,
        }
    };
    passages.push(Passage {
        plain: plain(&md),
        tokens: tokens(md.chars().count()),
        md,
        section,
        pages,
        labels,
    });
}

// ---------------------------------------------------------------- labels

/// Term counts of a stretch of text: content-word stems and adjacent pairs,
/// with the forms they were written in.
#[derive(Default)]
struct Terms {
    count: HashMap<String, f64>,
    forms: HashMap<String, HashMap<String, usize>>,
}

impl Terms {
    fn add_text(&mut self, text: &str) {
        let all = text::words(text);
        let mut prev: Option<(usize, String, String)> = None; // (index in all, stem, surface)
        for (i, w) in all.iter().enumerate() {
            let surface = strip_possessive(&w.surface);
            let lower = surface.to_lowercase();
            let content = lower.chars().count() > 2
                && !text::is_stop(&lower)
                && lower.chars().any(|c| c.is_alphabetic())
                && !lower.contains(['\'', '’'])
                && !is_roman(&lower);
            if !content {
                prev = None;
                continue;
            }
            let w = text::Word {
                stem: text::stem(&lower),
                surface: surface.to_string(),
                start: w.start,
            };
            self.add(&w.stem, &w.surface);
            if let Some((pi, ps, psurf)) = &prev {
                if *pi + 1 == i {
                    let key = format!("{ps} {}", w.stem);
                    self.add(&key, &format!("{psurf} {}", w.surface));
                }
            }
            prev = Some((i, w.stem.clone(), w.surface.clone()));
        }
    }

    fn add(&mut self, key: &str, surface: &str) {
        *self.count.entry(key.to_string()).or_default() += 1.0;
        *self
            .forms
            .entry(key.to_string())
            .or_default()
            .entry(surface.to_string())
            .or_default() += 1;
    }

    fn merge(&mut self, other: &Terms) {
        for (k, v) in &other.count {
            *self.count.entry(k.clone()).or_default() += v;
        }
        for (k, m) in &other.forms {
            let e = self.forms.entry(k.clone()).or_default();
            for (f, n) in m {
                *e.entry(f.clone()).or_default() += n;
            }
        }
    }

    /// The commonest written form; lower-cased unless it is mostly capitalised
    /// mid-sentence (a name).
    fn form(&self, key: &str) -> String {
        let Some(m) = self.forms.get(key) else {
            return key.to_string();
        };
        let lower_total: usize = m
            .iter()
            .filter(|(f, _)| f.chars().next().is_some_and(|c| c.is_lowercase()))
            .map(|(_, n)| n)
            .sum();
        let best = m
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
            .map(|(f, _)| f.clone())
            .unwrap_or_else(|| key.to_string());
        if lower_total > 0 || best.chars().all(|c| !c.is_lowercase()) && best.len() > 5 {
            best.to_lowercase()
        } else {
            best
        }
    }
}

fn strip_possessive(w: &str) -> &str {
    w.strip_suffix("'s")
        .or_else(|| w.strip_suffix("’s"))
        .unwrap_or(w)
}

fn is_roman(w: &str) -> bool {
    w.len() <= 6
        && w.chars()
            .all(|c| matches!(c, 'i' | 'v' | 'x' | 'l' | 'c' | 'm'))
}

fn label(sections: &mut [Section], passages: &[Passage]) {
    // Own terms per section (its own passages only).
    let n = sections.len();
    let mut own: Vec<Terms> = (0..n).map(|_| Terms::default()).collect();
    for p in passages {
        own[p.section].add_text(&p.plain);
    }
    // Subtree terms, children first (sections are in pre-order).
    let mut sub: Vec<Terms> = (0..n).map(|_| Terms::default()).collect();
    for i in (0..n).rev() {
        let mut t = Terms::default();
        t.merge(&own[i]);
        for &c in &sections[i].children {
            let child = std::mem::take(&mut sub[c]);
            t.merge(&child);
            sub[c] = child;
        }
        sub[i] = t;
    }
    // Document frequency over the sections that hold text, or over passages
    // when there are too few sections to compare.
    let units: Vec<&Terms> = own.iter().filter(|t| !t.count.is_empty()).collect();
    let passage_terms: Vec<Terms>;
    let units: Vec<&Terms> = if units.len() >= 4 {
        units
    } else {
        passage_terms = passages
            .iter()
            .map(|p| {
                let mut t = Terms::default();
                t.add_text(&p.plain);
                t
            })
            .collect();
        passage_terms.iter().collect()
    };
    let mut df: HashMap<&str, f64> = HashMap::new();
    for u in &units {
        for k in u.count.keys() {
            *df.entry(k.as_str()).or_default() += 1.0;
        }
    }
    let total = units.len().max(1) as f64;
    let idf = |k: &str| (1.0 + total / df.get(k).copied().unwrap_or(1.0)).ln();

    for i in 0..n {
        let t = &sub[i];
        let mut scored: Vec<(f64, &String)> = t
            .count
            .iter()
            .filter(|(k, v)| **v >= 2.0 || (k.contains(' ') && **v >= 2.0))
            .map(|(k, v)| {
                let pair = if k.contains(' ') { 1.6 } else { 1.0 };
                (v * idf(k) * pair, k)
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
        let mut chosen: Vec<&String> = Vec::new();
        for (_, k) in scored {
            if chosen.len() >= 4 {
                break;
            }
            let parts: Vec<&str> = k.split(' ').collect();
            let clash = chosen.iter().any(|c| {
                let cp: Vec<&str> = c.split(' ').collect();
                parts.iter().any(|p| cp.contains(p))
            });
            if !clash {
                chosen.push(k);
            }
        }
        let terms: Vec<String> = chosen.iter().map(|k| t.form(k)).collect();

        // The central sentence: the one whose words best carry the section.
        let weight = |k: &str| t.count.get(k).copied().unwrap_or(0.0).ln_1p() * idf(k);
        let mut best: Option<(f64, String)> = None;
        let range = sections[i].passages.clone();
        let mut seen = 0;
        'outer: for p in &passages[range] {
            for (a, b) in sentences(&p.plain) {
                seen += 1;
                if seen > 400 {
                    break 'outer;
                }
                let s = &p.plain[a..b];
                let ws = content_words(s);
                let len = text::words(s).len();
                if !(8..=45).contains(&len) {
                    continue;
                }
                let mut stems: Vec<&str> = ws.iter().map(|w| w.stem.as_str()).collect();
                stems.sort_unstable();
                stems.dedup();
                let score: f64 =
                    stems.iter().map(|k| weight(k)).sum::<f64>() / (ws.len().max(1) as f64).sqrt();
                if best.as_ref().is_none_or(|(b, _)| score > *b) {
                    best = Some((score, s.to_string()));
                }
            }
        }
        let central = best.map(|(_, s)| clip(&s, 160));
        let sec = &mut sections[i];
        if sec.generated {
            sec.title = if !terms.is_empty() {
                terms.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
            } else if let Some(c) = &central {
                clip(c, 50)
            } else {
                // Too short to have terms: its opening words.
                let first = sec
                    .passages
                    .clone()
                    .next()
                    .map(|p| passages[p].plain.clone());
                format!("“{}”", clip(&first.unwrap_or_default(), 40))
            };
        }
        sec.terms = terms;
        sec.central = central;
    }
}

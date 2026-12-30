//! The indexes over a document's passages: full text (BM25 over stems, with
//! quoted phrases), and what knowledge workers hunt for — defined terms and
//! acronyms, figures with units, dates, names, tables, figures, footnotes, the
//! reference list and cross-references. All pattern-built; no model.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use crate::document::{Passage, Section};
use crate::text::{self, clip, content_words, sentences};

/// One entry of a pattern index.
#[derive(Debug, Clone)]
pub struct Entry {
    /// The term, value, caption or name.
    pub key: String,
    /// Its definition, expansion or surrounding words.
    pub detail: String,
    /// Where it occurs; the first is where it is defined or shown.
    pub passages: Vec<usize>,
    /// For a cross-reference: the passage it points at, when found.
    pub target: Option<usize>,
}

#[derive(Default)]
pub struct Index {
    pub search: Search,
    pub glossary: Vec<Entry>,
    pub numbers: Vec<Entry>,
    pub dates: Vec<Entry>,
    pub names: Vec<Entry>,
    pub tables: Vec<Entry>,
    pub figures: Vec<Entry>,
    pub footnotes: Vec<Entry>,
    pub references: Vec<Entry>,
    pub xrefs: Vec<Entry>,
}

/// The kinds `doc_find` accepts, with what each lists.
pub const KINDS: &[(&str, &str)] = &[
    ("text", "passages that use the words (the default)"),
    ("terms", "defined terms and acronyms with their meanings"),
    ("numbers", "money, percentages and quantities with units"),
    ("dates", "dates, months, quarters and fiscal years"),
    (
        "names",
        "people, organisations and places named more than once",
    ),
    ("tables", "tables and their captions"),
    ("figures", "figures, charts and exhibits by caption"),
    ("footnotes", "footnotes"),
    ("references", "entries in the reference list"),
    (
        "xrefs",
        "cross-references such as \"see Section 4.2\" and what they point at",
    ),
];

impl Index {
    pub fn build(passages: &[Passage], sections: &[Section]) -> Index {
        let bodies: Vec<String> = passages.iter().map(|p| body_plain(&p.md)).collect();
        let mut idx = Index {
            search: Search::build(passages),
            ..Default::default()
        };
        idx.glossary = glossary(&bodies);
        idx.numbers = pattern_entries(&bodies, numbers_re());
        idx.dates = pattern_entries(&bodies, dates_re());
        idx.names = names(&bodies);
        let (tables, figures) = captions(passages);
        idx.tables = tables;
        idx.figures = figures;
        idx.footnotes = footnotes(passages);
        idx.references = references(passages, sections);
        idx.xrefs = xrefs(&bodies, sections, passages, &idx.tables, &idx.figures);
        idx
    }

    pub fn entries(&self, kind: &str) -> Option<&[Entry]> {
        Some(match kind.trim().to_ascii_lowercase().as_str() {
            "terms" | "term" | "glossary" | "acronym" | "acronyms" | "definitions" => &self.glossary,
            "numbers" | "number" | "figures_num" | "metrics" => &self.numbers,
            "dates" | "date" => &self.dates,
            "names" | "name" | "people" | "orgs" | "entities" => &self.names,
            "tables" | "table" => &self.tables,
            "figures" | "figure" | "fig" | "figs" => &self.figures,
            "footnotes" | "footnote" | "notes" => &self.footnotes,
            "references" | "reference" | "ref" | "refs" | "citations" | "citation" | "bibliography" => {
                &self.references
            }
            "xrefs" | "xref" | "crossrefs" | "cross-refs" => &self.xrefs,
            _ => return None,
        })
    }
}

/// A passage's text without its heading lines, for the pattern indexes.
fn body_plain(md: &str) -> String {
    let body: Vec<&str> = md
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    text::plain(&body.join("\n"))
}

// ---------------------------------------------------------------- search

#[derive(Default)]
pub struct Search {
    postings: HashMap<String, Vec<(usize, u32)>>,
    lens: Vec<usize>,
    avg: f64,
    lower: Vec<String>,
    forms: HashMap<String, HashMap<String, usize>>,
    /// How much of each passage reads as words rather than figures (a
    /// chart's axis labels, a table of numbers), 0.5 to 1.
    prose: Vec<f64>,
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub passage: usize,
    pub score: f64,
    /// How many of the query's words the passage uses.
    pub matched: usize,
    pub of: usize,
}

impl Search {
    fn build(passages: &[Passage]) -> Search {
        let mut s = Search::default();
        for (i, p) in passages.iter().enumerate() {
            let ws = content_words(&p.plain);
            s.lens.push(ws.len());
            let mut tf: HashMap<&str, u32> = HashMap::new();
            for w in &ws {
                *tf.entry(w.stem.as_str()).or_default() += 1;
                *s.forms
                    .entry(w.stem.clone())
                    .or_default()
                    .entry(w.surface.to_lowercase())
                    .or_default() += 1;
            }
            for (k, n) in tf {
                s.postings.entry(k.to_string()).or_default().push((i, n));
            }
            s.lower.push(normalize(&p.plain));
            let tokens: Vec<&str> = p.plain.split_whitespace().collect();
            let wordy = tokens
                .iter()
                .filter(|t| t.chars().filter(|c| c.is_alphabetic()).count() >= 3)
                .count();
            let share = wordy as f64 / tokens.len().max(1) as f64;
            s.prose.push(0.5 + 0.5 * (share / 0.7).min(1.0));
        }
        s.avg = s.lens.iter().sum::<usize>() as f64 / s.lens.len().max(1) as f64;
        s
    }

    /// BM25 over the query's words; quoted phrases must appear as written
    /// (case and spacing aside).
    pub fn query(&self, q: &str) -> Vec<Hit> {
        let (phrases, rest) = split_phrases(q);
        let mut stems: Vec<String> = content_words(&rest).into_iter().map(|w| w.stem).collect();
        // Words inside phrases still score.
        for ph in &phrases {
            stems.extend(content_words(ph).into_iter().map(|w| w.stem));
        }
        stems.sort();
        stems.dedup();
        let n = self.lens.len() as f64;
        let (k1, b) = (1.2, 0.75);
        let mut scores: HashMap<usize, (f64, usize)> = HashMap::new();
        for st in &stems {
            let Some(post) = self.postings.get(st) else {
                continue;
            };
            let df = post.len() as f64;
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
            for &(p, tf) in post {
                let tf = tf as f64;
                let len = self.lens[p] as f64;
                let s = idf * tf * (k1 + 1.0) / (tf + k1 * (1.0 - b + b * len / self.avg.max(1.0)));
                let e = scores.entry(p).or_default();
                e.0 += s;
                e.1 += 1;
            }
        }
        let phrase_norm: Vec<String> = phrases.iter().map(|p| normalize(p)).collect();
        if !phrase_norm.is_empty() {
            // Phrases filter; a passage with every phrase but no scored word
            // (all stop words) still counts.
            for (i, text) in self.lower.iter().enumerate() {
                if phrase_norm.iter().all(|ph| text.contains(ph.as_str())) {
                    let e = scores.entry(i).or_insert((0.0, 0));
                    e.0 += 5.0 * phrase_norm.len() as f64;
                } else {
                    scores.remove(&i);
                }
            }
        }
        let of = stems.len();
        let mut hits: Vec<Hit> = scores
            .into_iter()
            .map(|(passage, (score, matched))| Hit {
                passage,
                // Passages using more of the query's words rank first.
                score: score
                    * (1.0 + matched as f64 / of.max(1) as f64)
                    * self.prose.get(passage).copied().unwrap_or(1.0),
                matched,
                of,
            })
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.passage.cmp(&b.passage)));
        hits
    }

    /// Words the document does use that look like a query word that it does
    /// not: the same first letters. Shown when a search finds nothing.
    pub fn near(&self, word: &str) -> Vec<String> {
        let w = word.to_lowercase();
        let prefix: String = w.chars().take(4).collect();
        if prefix.chars().count() < 3 {
            return Vec::new();
        }
        let mut out: Vec<(usize, String)> = self
            .forms
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(_, m)| {
                let (f, n) = m.iter().max_by_key(|(_, n)| **n).expect("non-empty");
                (self.postings.len().min(*n), f.clone())
            })
            .collect();
        out.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        out.into_iter().take(6).map(|(_, f)| f).collect()
    }

    pub fn knows(&self, stem: &str) -> bool {
        self.postings.contains_key(stem)
    }
}

fn split_phrases(q: &str) -> (Vec<String>, String) {
    let mut phrases = Vec::new();
    let mut rest = String::new();
    let mut inside = false;
    let mut cur = String::new();
    for c in q.chars() {
        if matches!(c, '"' | '“' | '”') {
            if inside {
                if !cur.trim().is_empty() {
                    phrases.push(cur.trim().to_string());
                }
                cur.clear();
            }
            inside = !inside;
            continue;
        }
        if inside {
            cur.push(c);
        } else {
            rest.push(c);
        }
    }
    if inside {
        rest.push_str(&cur);
    }
    (phrases, rest)
}

fn normalize(s: &str) -> String {
    s.to_lowercase()
        .replace(['’', '‘'], "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The sentence of a passage that best matches the query, clipped around the
/// first match.
pub fn snippet(p: &Passage, query: &str, max: usize) -> String {
    let (phrases, rest) = split_phrases(query);
    let mut stems: HashSet<String> = content_words(&rest).into_iter().map(|w| w.stem).collect();
    for ph in &phrases {
        stems.extend(content_words(ph).into_iter().map(|w| w.stem));
    }
    let text = body_plain(&p.md);
    let text = if text.trim().is_empty() {
        p.plain.clone()
    } else {
        text
    };
    let mut best: Option<(usize, (usize, usize))> = None;
    for (a, b) in sentences(&text) {
        let s = &text[a..b];
        let mut hit: usize = content_words(s)
            .iter()
            .filter(|w| stems.contains(&w.stem))
            .map(|w| w.stem.clone())
            .collect::<HashSet<_>>()
            .len();
        let lower = normalize(s);
        hit += phrases
            .iter()
            .filter(|ph| lower.contains(&normalize(ph)))
            .count()
            * 3;
        if best.is_none_or(|(h, _)| hit > h) {
            best = Some((hit, (a, b)));
        }
    }
    let Some((_, (a, b))) = best else {
        return clip(&text, max);
    };
    let s = &text[a..b];
    if s.chars().count() <= max {
        return s.to_string();
    }
    // Centre on the first matching word.
    let first = text::words(s)
        .into_iter()
        .find(|w| stems.contains(&w.stem))
        .map(|w| w.start)
        .unwrap_or(0);
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let at = chars.iter().position(|(i, _)| *i >= first).unwrap_or(0);
    let start = at.saturating_sub(max / 3);
    let mut start = start;
    while start > 0 && !chars[start - 1].1.is_whitespace() {
        start -= 1;
    }
    let tail: String = chars[start..].iter().map(|(_, c)| c).collect();
    let body = clip(&tail, max);
    if start > 0 {
        format!("…{body}")
    } else {
        body
    }
}

// ---------------------------------------------------------------- glossary

fn re(p: &str) -> Regex {
    Regex::new(p).expect("static regex")
}

fn glossary(bodies: &[String]) -> Vec<Entry> {
    static MEANS: OnceLock<Regex> = OnceLock::new();
    static PAREN: OnceLock<Regex> = OnceLock::new();
    static ACRO: OnceLock<Regex> = OnceLock::new();
    let means = MEANS.get_or_init(|| {
        re(r#"["“]([^"“”]{2,60})["”]\s*(?:,\s*)?(?:shall\s+)?(?:means?|refers?\s+to|is\s+defined\s+as|has\s+the\s+meaning|shall\s+have\s+the\s+meaning)\b"#)
    });
    let paren = PAREN.get_or_init(|| {
        re(r#"\((?:together,\s+|collectively,\s+)?(?:the\s+|each\s+a\s+|each,\s+a\s+|a\s+|an\s+)?(?:hereinafter\s+(?:referred\s+to\s+as\s+)?(?:the\s+)?)?["“]([^"“”]{2,60})["”]\)"#)
    });
    let acro = ACRO.get_or_init(|| re(r"\(([A-Z][A-Za-z0-9&]{1,9})\)"));
    // A definition without quotation marks, as a clause opens one:
    // "a. Adapted Material means material…".
    static BARE: OnceLock<Regex> = OnceLock::new();
    let bare = BARE.get_or_init(|| {
        re(r"(?:^|\s\(?[a-z0-9]{1,3}[.)]\s+)(?:\(?[a-z0-9]{1,3}[.)]\s+)?([A-Z][\w’'-]*(?:\s+(?:[A-Z][\w’'-]*|of|and|or|the|for|to|in|on)){0,5})\s+(?:means|shall\s+mean|refers\s+to|is\s+defined\s+as)\b")
    });
    let mut out: Vec<Entry> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut add = |key: String, detail: String, p: usize, out: &mut Vec<Entry>| {
        let k = key.to_lowercase();
        if let Some(&i) = seen.get(&k) {
            if !out[i].passages.contains(&p) {
                out[i].passages.push(p);
            }
            return;
        }
        seen.insert(k, out.len());
        out.push(Entry {
            key,
            detail,
            passages: vec![p],
            target: None,
        });
    };
    for (p, body) in bodies.iter().enumerate() {
        // Unquoted definitions open a line (a lettered clause) or a sentence.
        for (a, b) in sentences(body) {
            let s = body[a..b].trim_start();
            // At the start, or after a clause letter inside the text (the
            // plain text runs a list's items together).
            for c in bare.captures_iter(s) {
                let term = c[1].trim().to_string();
                let ws: Vec<&str> = term.split_whitespace().collect();
                if ws.iter().any(|w| !text::is_stop(&w.to_lowercase()))
                    && !matches!(ws[0], "This" | "That" | "It" | "Which" | "What" | "There")
                {
                    let rest = s[c.get(0).expect("match").end()..].trim();
                    let end = rest.find('\n').unwrap_or(rest.len());
                    add(term, clip(&rest[..end], 220), p, &mut out);
                }
            }
        }
        for (a, b) in sentences(body) {
            let s = &body[a..b];
            for c in means.captures_iter(s) {
                let term = c[1].trim().to_string();
                let rest = s[c.get(0).expect("match").end()..].trim();
                add(term, clip(rest, 220), p, &mut out);
            }
            for c in paren.captures_iter(s) {
                let term = c[1].trim().to_string();
                // A defined term is a capitalised name of a few words; a
                // quotation in brackets is not one.
                let ws: Vec<&str> = term.split_whitespace().collect();
                if ws.len() > 5
                    || ws.iter().all(|w| text::is_stop(&w.to_lowercase()))
                    || !ws
                        .iter()
                        .filter(|w| !text::is_stop(&w.to_lowercase()))
                        .all(|w| w.chars().next().is_some_and(|c| c.is_uppercase()))
                {
                    continue;
                }
                let before = s[..c.get(0).expect("match").start()].trim();
                add(
                    term,
                    format!("defined as: {}", tail_clip(before, 200)),
                    p,
                    &mut out,
                );
            }
            for c in acro.captures_iter(s) {
                let short = &c[1];
                if short.chars().filter(|ch| ch.is_uppercase()).count() < 2 {
                    continue;
                }
                let before = &s[..c.get(0).expect("match").start()];
                if let Some(long) = long_form(short, before) {
                    add(short.to_string(), long, p, &mut out);
                }
            }
        }
    }
    out
}

/// The last `max` characters of `s`, cut at a word.
fn tail_clip(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let tail: String = s.chars().skip(n - max).collect();
    match tail.find(' ') {
        Some(i) => format!("…{}", &tail[i + 1..]),
        None => format!("…{tail}"),
    }
}

/// The long form of an acronym from the words before it (Schwartz & Hearst
/// 2003): the shortest run of words ending just before the parenthesis in
/// which the acronym's letters occur in order, the first at a word's start.
pub fn long_form(short: &str, before: &str) -> Option<String> {
    let s: Vec<char> = short
        .trim_end_matches('s')
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();
    if s.len() < 2 {
        return None;
    }
    let words: Vec<&str> = before.split_whitespace().collect();
    let max_words = (s.len() + 5).min(s.len() * 2);
    let take = words.len().min(max_words);
    let cand = words[words.len() - take..].join(" ");
    let l: Vec<char> = cand.chars().collect();
    let lower: Vec<char> = l.iter().flat_map(|c| c.to_lowercase().next()).collect();
    let mut si = s.len() as isize - 1;
    let mut li = lower.len() as isize - 1;
    while si >= 0 {
        let c = s[si as usize];
        while li >= 0
            && (lower[li as usize] != c
                || (si == 0 && li > 0 && lower[li as usize - 1].is_alphanumeric()))
        {
            li -= 1;
        }
        if li < 0 {
            return None;
        }
        li -= 1;
        si -= 1;
    }
    let start = (li + 1) as usize;
    let start = l[..start]
        .iter()
        .rposition(|c| *c == ' ')
        .map(|i| i + 1)
        .unwrap_or(0);
    let long: String = l[start..].iter().collect();
    let long = long
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_string();
    let n_words = long.split_whitespace().count();
    if n_words < 2 && s.len() > 2 || long.len() <= short.len() || n_words > max_words {
        return None;
    }
    if long.to_lowercase().contains(&short.to_lowercase()) {
        return None;
    }
    Some(long)
}

// ---------------------------------------------------------------- numbers and dates

const SCALE: &str = r"(?:\s?(?:million|billion|trillion|thousand|bn|mn|m|k|tn)\b)?";

fn numbers_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        let num = r"\d{1,3}(?:,\d{3})+(?:\.\d+)?|\d+(?:\.\d+)?";
        re(&format!(
            r"(?ix)
            (?:US\$|A\$|C\$|\$|€|£|¥|₹|\b(?:USD|EUR|GBP|JPY|CHF|CNY)\s?)(?:{num}){SCALE}
            | \b(?:{num})\s?(?:%|percent\b|per\s?cent\b|percentage\s+points?\b|basis\s+points?\b|bps\b)
            | \b(?:{num})\s?(?:million|billion|trillion)\s+(?:dollars|euros|pounds|yen|people|tonnes|tons|barrels|users|customers|units|households)\b
            | \b(?:{num})\s?(?:kg|mg|tonnes?|tons?|km|(?:kilo)?met(?:re|er)s?|mi|miles|feet|MB|GB|TB|tokens|parameters|kWh|MWh|GWh|TWh|kW|MW|GW|°C|°F|litres?|liters?|barrels|bbl|hectares?|acres?|sq\s?ft|employees|patients|participants|respondents|households|students|people)\b
            "
        ))
    })
}

fn dates_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        let month = r"(?:January|February|March|April|May|June|July|August|September|October|November|December|Jan\.|Feb\.|Mar\.|Apr\.|Jun\.|Jul\.|Aug\.|Sept?\.|Oct\.|Nov\.|Dec\.)";
        re(&format!(
            r"(?x)
            \b{month}\s+\d{{1,2}}(?:st|nd|rd|th)?,?\s+\d{{4}}\b
            | \b\d{{1,2}}(?:st|nd|rd|th)?\s+{month}\s+\d{{4}}\b
            | \b{month}\s+\d{{4}}\b
            | \b\d{{4}}-\d{{2}}-\d{{2}}\b
            | \bQ[1-4]\s?(?:FY\s?)?(?:\d{{4}}|'?\d{{2}})\b
            | \b(?:first|second|third|fourth)\s+quarter\s+of\s+\d{{4}}\b
            | \b(?:FY|fiscal\s+year)\s?(?:\d{{4}}|'?\d{{2}})\b
            "
        ))
    })
}

/// Each match with a few words either side, grouped by value.
fn pattern_entries(bodies: &[String], r: &Regex) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for (p, body) in bodies.iter().enumerate() {
        for m in r.find_iter(body) {
            let key = m.as_str().trim().to_string();
            out.push(Entry {
                key,
                detail: context(body, m.start(), m.end(), 70),
                passages: vec![p],
                target: None,
            });
        }
    }
    out
}

/// Up to `width` characters either side of a span, cut at words.
fn context(text: &str, start: usize, end: usize, width: usize) -> String {
    let before = &text[..start];
    let after = &text[end..];
    // Stay inside the sentence where possible.
    let before = before.rsplit_once(". ").map(|(_, b)| b).unwrap_or(before);
    let b = tail_clip(before, width);
    let a = clip(after.split(". ").next().unwrap_or(after), width);
    format!("{}{}{}", b, &text[start..end], a)
}

// ---------------------------------------------------------------- names

fn names(bodies: &[String]) -> Vec<Entry> {
    static MULTI: OnceLock<Regex> = OnceLock::new();
    static SINGLE: OnceLock<Regex> = OnceLock::new();
    let multi = MULTI.get_or_init(|| {
        re(r"\b[A-Z][\p{L}&.-]*[\p{L}](?:\s+(?:of|for|and|the|de|du|del|van|von|der|la|le|&)?\s*(?:[A-Z]\.\s+)?[A-Z][\p{L}&.-]*[\p{L}]){1,4}\b")
    });
    let single = SINGLE.get_or_init(|| re(r"\b[A-Z][\p{Ll}][\p{L}-]{2,}\b"));
    // Words the document writes in lower case are not names on their own.
    let mut lower: HashSet<String> = HashSet::new();
    for b in bodies {
        for w in text::words(b) {
            if w.surface.chars().next().is_some_and(|c| c.is_lowercase()) {
                lower.insert(w.surface.to_lowercase());
            }
        }
    }
    let mut found: HashMap<String, Vec<usize>> = HashMap::new();
    for (p, body) in bodies.iter().enumerate() {
        for (a, b) in sentences(body) {
            let s = &body[a..b];
            for m in multi.find_iter(s) {
                let mut name = m.as_str().to_string();
                // A sentence's first word is capitalised anyway.
                let first_word = name.split_whitespace().next().unwrap_or("").to_lowercase();
                if text::is_stop(&first_word) || (m.start() == 0 && lower.contains(&first_word)) {
                    match name.split_once(' ') {
                        Some((_, rest)) => name = rest.to_string(),
                        None => continue,
                    }
                }
                if name.split_whitespace().count() < 2 {
                    continue;
                }
                let words: Vec<String> =
                    name.split_whitespace().map(|w| w.to_lowercase()).collect();
                if words.iter().all(|w| text::is_stop(w) || lower.contains(w)) {
                    continue;
                }
                found.entry(name).or_default().push(p);
            }
            for m in single.find_iter(s) {
                if m.start() == 0 {
                    continue;
                }
                let w = m.as_str();
                let lw = w.to_lowercase();
                if lower.contains(&lw) || text::is_stop(&lw) {
                    continue;
                }
                found.entry(w.to_string()).or_default().push(p);
            }
        }
    }
    // A single word that is part of a known longer name is not listed apart.
    let multi_words: HashSet<String> = found
        .iter()
        .filter(|(k, v)| k.contains(' ') && v.len() >= 2)
        .flat_map(|(k, _)| k.split_whitespace().map(str::to_string).collect::<Vec<_>>())
        .collect();
    let mut out: Vec<Entry> = found
        .into_iter()
        .filter(|(k, v)| {
            if k.contains(' ') {
                v.len() >= 2
            } else {
                v.len() >= 3 && !multi_words.contains(k)
            }
        })
        .map(|(k, mut v)| {
            let count = v.len();
            v.dedup();
            Entry {
                key: k,
                detail: format!("{count} mentions"),
                passages: v,
                target: None,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.passages
            .len()
            .cmp(&a.passages.len())
            .then(a.key.cmp(&b.key))
    });
    out
}

// ---------------------------------------------------------------- objects

fn caption_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        re(r"^(?:\*\*|_)?(Table|TABLE|Tab\.|Figure|FIGURE|Fig\.|Chart|CHART|Exhibit|EXHIBIT|Graph|Map|Plate|Box)\s+([0-9]+[A-Za-z]?(?:[.-][0-9]+)?|[IVX]+)(?:\*\*|_)?\s*([.:—–-])?")
    })
}

fn captions(passages: &[Passage]) -> (Vec<Entry>, Vec<Entry>) {
    let mut tables: Vec<Entry> = Vec::new();
    let mut figures: Vec<Entry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (p, passage) in passages.iter().enumerate() {
        let mut in_table = false;
        let mut table_has_caption = false;
        for para in passage.md.split("\n\n") {
            let para = para.trim();
            if para.starts_with('|') {
                if !in_table && !table_has_caption {
                    // An uncaptioned table: name it by its header row.
                    let head = para.lines().next().unwrap_or("");
                    let cells: Vec<&str> = head
                        .split('|')
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .collect();
                    tables.push(Entry {
                        key: format!("Table (untitled) {}", tables.len() + 1),
                        detail: format!("columns: {}", clip(&cells.join(", "), 160)),
                        passages: vec![p],
                        target: None,
                    });
                }
                in_table = true;
                continue;
            }
            in_table = false;
            table_has_caption = false;
            let plain = text::plain(para);
            let Some(c) = caption_re().captures(&plain) else {
                continue;
            };
            let punct = c.get(3).is_some();
            if !punct && plain.chars().count() > 250 {
                continue; // running text that happens to begin "Figure 3 shows…"
            }
            let word = c[1].to_lowercase();
            let is_table = word.starts_with("tab");
            let name = if is_table {
                "Table".to_string()
            } else if word.starts_with("fig") {
                "Figure".to_string()
            } else {
                title_case(&c[1])
            };
            let label = format!("{name} {}", &c[2]);
            if !seen.insert(label.to_lowercase()) {
                continue;
            }
            let entry = Entry {
                key: label,
                detail: clip(&plain, 200),
                passages: vec![p],
                target: None,
            };
            if is_table {
                table_has_caption = true;
                tables.push(entry);
            } else {
                figures.push(entry);
            }
        }
    }
    (tables, figures)
}

fn title_case(w: &str) -> String {
    let lower = w.to_lowercase();
    let mut cs = lower.chars();
    match cs.next() {
        Some(f) => f.to_uppercase().chain(cs).collect(),
        None => String::new(),
    }
}

fn footnotes(passages: &[Passage]) -> Vec<Entry> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| re(r"(?m)^\[\^([^\]]+)\]:\s*(.+)$"));
    let mut out = Vec::new();
    for (p, passage) in passages.iter().enumerate() {
        for c in r.captures_iter(&passage.md) {
            out.push(Entry {
                key: format!("note {}", &c[1]),
                detail: clip(&text::plain(&c[2]), 200),
                passages: vec![p],
                target: None,
            });
        }
    }
    out
}

fn references(passages: &[Passage], sections: &[Section]) -> Vec<Entry> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| {
        re(r"(?i)^(?:[0-9.]+\s*|[ivx]+\.\s*)?(references|bibliography|works cited|literature cited|literature|sources|citations|notes and references|reference list)$")
    });
    let mut out = Vec::new();
    for s in sections {
        if s.generated || !r.is_match(s.title.trim()) {
            continue;
        }
        for p in s.passages.clone() {
            for item in passages[p].md.split('\n') {
                let t = text::plain(item);
                if t.chars().count() < 25 || item.trim_start().starts_with('#') {
                    continue;
                }
                out.push(Entry {
                    key: clip(&t, 140),
                    detail: String::new(),
                    passages: vec![p],
                    target: None,
                });
            }
        }
    }
    out
}

fn xrefs(
    bodies: &[String],
    sections: &[Section],
    passages: &[Passage],
    tables: &[Entry],
    figures: &[Entry],
) -> Vec<Entry> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| {
        re(r"\b((?i:sections?|chapters?|tables?|figures?|figs?\.|appendix|appendices|annex|exhibit|schedule|article|clause|part)|§§?)\s*([0-9]+(?:\.[0-9]+)*[A-Za-z]?|[A-Z](?:\.[0-9]+)?\b|[IVX]+\b)")
    });
    let mut by_key: HashMap<String, Entry> = HashMap::new();
    for (p, body) in bodies.iter().enumerate() {
        for c in r.captures_iter(body) {
            let m = c.get(0).expect("match");
            // A caption is not a reference to itself.
            if m.start() == 0 && caption_re().is_match(body) {
                continue;
            }
            let word = c[1].to_lowercase();
            let kind = if word.starts_with('§') || word.starts_with("section") {
                "Section"
            } else if word.starts_with("chapter") {
                "Chapter"
            } else if word.starts_with("tab") {
                "Table"
            } else if word.starts_with("fig") {
                "Figure"
            } else if word.starts_with("append") {
                "Appendix"
            } else {
                match word.as_str() {
                    "annex" => "Annex",
                    "exhibit" => "Exhibit",
                    "schedule" => "Schedule",
                    "article" => "Article",
                    "clause" => "Clause",
                    _ => "Part",
                }
            };
            let num = c[2].to_string();
            let key = format!("{kind} {num}");
            let e = by_key.entry(key.clone()).or_insert_with(|| Entry {
                key: key.clone(),
                detail: String::new(),
                passages: Vec::new(),
                target: resolve(kind, &num, sections, passages, tables, figures),
            });
            if !e.passages.contains(&p) {
                e.passages.push(p);
                if e.detail.is_empty() {
                    e.detail = context(body, m.start(), m.end(), 60);
                }
            }
        }
    }
    let mut out: Vec<Entry> = by_key.into_values().collect();
    out.sort_by(|a, b| a.passages[0].cmp(&b.passages[0]).then(a.key.cmp(&b.key)));
    out
}

fn resolve(
    kind: &str,
    num: &str,
    sections: &[Section],
    passages: &[Passage],
    tables: &[Entry],
    figures: &[Entry],
) -> Option<usize> {
    let _ = passages;
    match kind {
        "Table" => tables
            .iter()
            .find(|e| e.key.eq_ignore_ascii_case(&format!("Table {num}")))
            .map(|e| e.passages[0]),
        "Figure" => figures
            .iter()
            .find(|e| e.key.eq_ignore_ascii_case(&format!("Figure {num}")))
            .map(|e| e.passages[0]),
        _ => {
            let num_l = num.to_lowercase();
            let kind_l = kind.to_lowercase();
            sections
                .iter()
                .find(|s| {
                    if s.generated {
                        return false;
                    }
                    let t = s.title.to_lowercase();
                    let t = t.trim_start_matches(|c: char| c == '§' || c.is_whitespace());
                    let after_kind = t.strip_prefix(&kind_l).map(str::trim_start).unwrap_or(t);
                    after_kind.starts_with(&num_l)
                        && after_kind[num_l.len()..]
                            .chars()
                            .next()
                            .is_none_or(|c| !c.is_alphanumeric() || c == '.' && kind != "Section")
                })
                .filter(|s| !s.passages.is_empty())
                .map(|s| s.passages.start)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acronyms_by_initials() {
        assert_eq!(
            long_form("GDP", "growth in gross domestic product").as_deref(),
            Some("gross domestic product")
        );
        assert_eq!(
            long_form("WHO", "according to the World Health Organization").as_deref(),
            Some("World Health Organization")
        );
        assert_eq!(long_form("ABC", "nothing that matches here"), None);
    }

    #[test]
    fn numbers_and_dates() {
        let t = "Revenue rose 12.5% to $4.2 billion in Q3 2024, and 1,200 employees joined by March 15, 2025.";
        let nums: Vec<&str> = numbers_re().find_iter(t).map(|m| m.as_str()).collect();
        assert_eq!(nums, ["12.5%", "$4.2 billion", "1,200 employees"]);
        let dates: Vec<&str> = dates_re().find_iter(t).map(|m| m.as_str()).collect();
        assert_eq!(dates, ["Q3 2024", "March 15, 2025"]);
    }

    #[test]
    fn phrases_split_out() {
        let (p, r) = split_phrases(r#"fee "termination fee" cap"#);
        assert_eq!(p, ["termination fee"]);
        assert_eq!(r.split_whitespace().collect::<Vec<_>>(), ["fee", "cap"]);
    }
}

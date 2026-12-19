//! PDF page text → readable markdown. kitty-doc returns each page as the
//! lines the PDF draws: every visual line ends in a hard break, words are
//! hyphenated across lines, and running headers, footers and page numbers
//! repeat on every page. This rebuilds paragraphs, rejoins hyphenated words,
//! drops the repeated furniture, turns bookmarks into headings and typed
//! bullets into list items, and escapes the rest so it reads as written.
//! Deterministic — no model in the path.
//!
//! Copied from Bacon (`src-tauri/src/import/pdf.rs`) for the document-index
//! prototype; the only change is the dictionary, which Bacon reads through its
//! own spellchecker. See docs/DOCUMENT_INDEX.md.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use kitty_doc::markdown::{escape_inline, escape_line_start};

/// The page body kitty-doc gives a page with no text layer starts with this.
const KD_IMAGE_ONLY: &str = "[No text layer:";
/// …and a page whose font has no character mapping with this.
const KD_FAILED: &str = "[This page has text that could not be extracted";

/// What a scanned page shows until it is read with vision. Vision reading
/// looks for these two prefixes on pages still read from the text layer.
pub const SCAN_NOTE: &str =
    "_\\[No text layer: this page is a picture, most likely a scan. Read it with vision to add its text.\\]_";
pub const FAILED_NOTE: &str =
    "_\\[This page's text could not be extracted (its font has no character map). Read it with vision to add its text.\\]_";

/// Does a stored page still wait for vision reading?
pub fn needs_vision(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with(SCAN_NOTE) || t.starts_with(FAILED_NOTE)
}

/// The converted document: pages, plus which pages came back without text
/// and the page numbers printed on the pages (`(page, "402")`), when the
/// document's folios could be read.
pub struct PdfText {
    pub pages: Vec<(Option<i64>, String)>,
    pub image_only: Vec<u32>,
    pub failed: Vec<u32>,
    pub labels: Vec<(i64, String)>,
}

/// Why a page has no usable text: `Some((note, scanned))`, else `None`.
pub(super) fn page_note(body: &str) -> Option<(&'static str, bool)> {
    let t = body.trim_start();
    if t.starts_with(KD_IMAGE_ONLY) {
        Some((SCAN_NOTE, true))
    } else if t.starts_with(KD_FAILED) || garbled(body) {
        // No character map: either nothing came out, or shifted glyphs.
        Some((FAILED_NOTE, false))
    } else {
        None
    }
}

/// The document's own words, the first evidence for rejoining a split word:
/// a word broken at a line end in one place is usually set whole in another,
/// and names and jargon are never in a general dictionary. Built once per
/// document (`set_vocabulary`) for the thread doing the conversion.
#[derive(Default)]
struct Vocab {
    words: HashSet<String>,
    hyphenated: HashSet<String>,
}

thread_local! {
    static VOCAB: RefCell<Vocab> = RefCell::new(Vocab::default());
}

fn letters_only(w: &str) -> String {
    w.chars()
        .filter(|c| c.is_alphabetic())
        .collect::<String>()
        .to_lowercase()
}

/// Build the vocabulary from a document's text (lines as laid out). The two
/// halves of a word broken at a line end are left out, so a broken word
/// cannot vouch for itself.
pub(super) fn set_vocabulary<'a>(texts: impl Iterator<Item = &'a str>) {
    static COMPOUND: OnceLock<Regex> = OnceLock::new();
    let compound = COMPOUND.get_or_init(|| {
        Regex::new(r"([A-Za-z\p{L}]{2,})-([A-Za-z\p{L}]{2,})").expect("static regex")
    });
    let mut v = Vocab::default();
    for text in texts {
        let mut skip_first = false;
        for line in text.lines() {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            let broken = line.trim_end().ends_with('-');
            for (i, tok) in tokens.iter().enumerate() {
                if (i == 0 && skip_first) || (broken && i + 1 == tokens.len()) {
                    continue;
                }
                for part in tok.split(|c: char| !c.is_alphabetic()) {
                    if part.chars().count() >= 2 {
                        v.words.insert(part.to_lowercase());
                    }
                }
            }
            for m in compound.captures_iter(line) {
                let whole = m.get(0).map_or("", |x| x.as_str());
                // A hyphen at the line's end is the break, not a compound.
                if !line.trim_end().ends_with(whole) || !broken {
                    v.hyphenated
                        .insert(format!("{}-{}", m[1].to_lowercase(), m[2].to_lowercase()));
                }
            }
            skip_first = broken;
        }
    }
    VOCAB.with(|cell| *cell.borrow_mut() = v);
}

/// Forget the vocabulary (the next document builds its own).
pub(super) fn clear_vocabulary() {
    VOCAB.with(|cell| *cell.borrow_mut() = Vocab::default());
}

fn in_vocab(w: &str) -> bool {
    let w = letters_only(w);
    !w.is_empty() && VOCAB.with(|cell| cell.borrow().words.contains(&w))
}

fn vocab_hyphenated(left: &str, right: &str) -> bool {
    let key = format!("{}-{}", letters_only(left), letters_only(right));
    VOCAB.with(|cell| cell.borrow().hyphenated.contains(&key))
}

/// The PDF's bookmarks, if they can be trusted: most of their titles appear on
/// the pages they point at. A JSTOR file can carry dozens of bookmarks that
/// are not this article's headings; those are dropped whole.
pub(super) fn verified_outline(
    outline: &[(u32, String, u32)],
    page_text: impl Fn(u32) -> Option<String>,
) -> Vec<(u32, String, u32)> {
    static WORD: OnceLock<Regex> = OnceLock::new();
    let word = WORD.get_or_init(|| Regex::new(r"[a-z]{3,}").expect("static regex"));
    let (mut checked, mut found) = (0usize, 0usize);
    for (_, title, page) in outline.iter().take(60) {
        let lower = title.to_lowercase();
        let words: Vec<&str> = word.find_iter(&lower).map(|m| m.as_str()).take(8).collect();
        let Some(text) = page_text(*page) else {
            continue;
        };
        if words.is_empty() {
            continue;
        }
        checked += 1;
        let text = normalize(&text);
        let hits = words.iter().filter(|w| text.contains(*w)).count();
        if hits * 10 >= (words.len() * 6).max(10) {
            found += 1;
        }
    }
    if checked >= 2 && found * 10 >= checked * 8 {
        outline.to_vec()
    } else {
        Vec::new()
    }
}

pub(super) fn strip_marker(page: u32, text: &str) -> &str {
    let marker = format!("--- Page {page} ---");
    text.strip_prefix(&marker)
        .map(|r| r.trim_start_matches(['\r', '\n']))
        .unwrap_or(text)
}

/// A line reduced to its shape, so "Page 3" and "Page 4" or a header with a
/// changing date compare equal.
pub(super) fn shape(line: &str) -> String {
    line.chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(super) fn is_page_number(line: &str) -> bool {
    let t = line.trim().to_lowercase();
    if t.is_empty() || t.len() > 24 {
        return false;
    }
    let t = t
        .trim_start_matches("page")
        .trim_start_matches("p.")
        .trim()
        .trim_matches(['-', '–', '—', ' ', '|']);
    if t.is_empty() {
        return false;
    }
    let numeric = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let roman = |s: &str| !s.is_empty() && s.len() <= 6 && s.chars().all(|c| "ivxlc".contains(c));
    if numeric(t) || roman(t) {
        return true;
    }
    // "3 of 12", "3/12"
    for sep in [" of ", "/"] {
        if let Some((a, b)) = t.split_once(sep) {
            if numeric(a.trim()) && numeric(b.trim()) {
                return true;
            }
        }
    }
    false
}

/// How many lines at a page's top and bottom can be running furniture (a
/// JSTOR footer is three lines).
const EDGE: usize = 3;

/// Lines repeated at the top or bottom of many pages (running headers and
/// footers), by shape. A third of the pages is enough: journals alternate
/// their headers between odd and even pages.
fn furniture(pages: &[Vec<String>]) -> HashSet<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let text_pages = pages.iter().filter(|p| !p.is_empty()).count();
    for lines in pages {
        let mut seen = HashSet::new();
        let n = lines.len();
        for (i, l) in lines.iter().enumerate() {
            if i < EDGE || i + EDGE >= n {
                let s = shape(l);
                if s.len() >= 3 && seen.insert(s.clone()) {
                    *counts.entry(s).or_default() += 1;
                }
            }
        }
    }
    let need = (text_pages / 3).max(3);
    counts
        .into_iter()
        .filter(|(_, c)| text_pages >= 3 && *c >= need)
        .map(|(s, _)| s)
        .collect()
}

/// Typed bullets, including the Symbol/Wingdings private-use code points Word
/// writes into PDFs.
const BULLETS: &[char] = &[
    '•', '◦', '▪', '●', '○', '■', '‣', '∙', '·', '–', '\u{F0B7}', '\u{F0A7}', '\u{F076}',
    '\u{F0D8}',
];

/// A line that starts a list item with a typed bullet; the item's text.
pub(super) fn bullet_text(line: &str) -> Option<&str> {
    let t = line.trim_start();
    let mut chars = t.chars();
    let first = chars.next()?;
    if !BULLETS.contains(&first) {
        return None;
    }
    let after = chars.as_str();
    // A dash or middle dot glued to a word is punctuation, not a bullet.
    let spaced = after.starts_with(char::is_whitespace);
    if !spaced && matches!(first, '–' | '·') {
        return None;
    }
    let rest = after.trim_start();
    (!rest.is_empty()).then_some(rest)
}

pub(super) fn starts_numbered(line: &str) -> bool {
    let t = line.trim_start();
    let t = t.strip_prefix('(').unwrap_or(t);
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    let letter = digits == 0
        && t.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && t.chars().nth(1).is_some_and(|c| c == '.' || c == ')');
    let n = if letter { 1 } else { digits };
    (digits > 0 && digits <= 3 || letter)
        && t[n..].starts_with(['.', ')'])
        && t[n + 1..].starts_with(' ')
}

pub(super) fn ends_sentence(line: &str) -> bool {
    line.trim_end()
        .ends_with(['.', '?', '!', ':', '"', '”', '’', ')', ';'])
}

pub(super) fn starts_upper(line: &str) -> bool {
    line.trim_start()
        .chars()
        .next()
        .is_some_and(|c| c.is_uppercase() || c.is_ascii_digit() || "\"“‘(".contains(c))
}

/// A short line in capitals standing on its own reads as a heading.
pub(super) fn caps_heading(line: &str) -> bool {
    let t = line.trim();
    let letters: Vec<char> = t.chars().filter(|c| c.is_alphabetic()).collect();
    letters.len() >= 4
        && t.chars().count() <= 70
        && letters.iter().all(|c| c.is_uppercase())
        && !t.ends_with([',', ';'])
}

pub(super) fn normalize(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The bundled en-US dictionary, loaded once, for deciding how to rejoin
/// words the text layer split.
fn is_word(w: &str) -> bool {
    static DICT: OnceLock<Option<spellbook::Dictionary>> = OnceLock::new();
    DICT.get_or_init(|| {
        spellbook::Dictionary::new(
            include_str!("../../dictionaries/en_US.aff"),
            include_str!("../../dictionaries/en_US.dic"),
        )
        .ok()
    })
    .as_ref()
    .is_some_and(|d| d.check(w))
}

/// Is this half of a split word a word on its own? The dictionary lists
/// abbreviations like `fl` and single letters, so short pieces count only
/// when they are common short words.
const SHORT: &[&str] = &[
    "a", "i", "an", "as", "at", "be", "by", "do", "go", "he", "if", "in", "is", "it", "me", "my",
    "no", "of", "on", "or", "so", "to", "up", "us", "we",
];

fn is_part(w: &str) -> bool {
    if w.chars().count() <= 2 {
        return SHORT.contains(&w.to_lowercase().as_str());
    }
    is_word(w)
}

/// Should `left-` at a line's end and `right` on the next line be one word
/// without its hyphen (`infor-` `mation`)? Keep the hyphen when both halves
/// are words and the joined form is not (`well-` `known`).
fn drop_hyphen(left: &str, right: &str) -> bool {
    let joined = format!("{left}{right}");
    // The document's own usage first.
    if in_vocab(&joined) {
        return true;
    }
    if vocab_hyphenated(left, right) {
        return false;
    }
    if in_vocab(left) && in_vocab(right) && left.chars().count() > 2 {
        return false;
    }
    if is_word(&joined) {
        return true;
    }
    !(is_part(left) && is_part(right))
}

/// Repair words the text layer split with a space: a ligature expanded with
/// a gap after it (`fl u`, `diff erence`) and a hyphenated word whose line
/// break became a space (`wedge- driving`, `infor- mation`).
pub(super) fn repair_words(text: &str) -> String {
    static LIGATURE: OnceLock<Regex> = OnceLock::new();
    static HYPHEN: OnceLock<Regex> = OnceLock::new();
    let lig = LIGATURE.get_or_init(|| {
        Regex::new(r"\b([A-Za-z]*(?:ffi|ffl|ff|fi|fl)) ([a-z]+)\b").expect("static regex")
    });
    let hyph =
        HYPHEN.get_or_init(|| Regex::new(r"\b([A-Za-z]+)- ([a-z]+)\b").expect("static regex"));
    let text = lig.replace_all(text, |c: &regex::Captures| {
        let (l, r) = (&c[1], &c[2]);
        let joined = format!("{l}{r}");
        // A ligature gap splits inside a word, so the halves often look like
        // words themselves (`diff use`); only a common word that ends in a
        // ligature keeps its space (`off end`, `staff room`).
        const STANDALONE: &[&str] = &[
            "off", "staff", "stuff", "cliff", "stiff", "sniff", "buff", "puff", "cuff", "gruff",
            "bluff", "scoff", "tariff", "sheriff", "if", "self", "half", "shelf", "golf", "wolf",
        ];
        let keep = STANDALONE.contains(&l.to_lowercase().as_str()) && is_part(r);
        if (in_vocab(&joined) && !keep) || (is_word(&joined) && !keep) || !is_part(r) {
            joined
        } else {
            c[0].to_string()
        }
    });
    let text = hyph.replace_all(&text, |c: &regex::Captures| {
        let (l, r) = (&c[1], &c[2]);
        let joined = format!("{l}{r}");
        if vocab_hyphenated(l, r) {
            format!("{l}-{r}")
        } else if in_vocab(&joined) || (is_word(&joined) && (!is_part(l) || !is_part(r))) {
            joined
        } else if is_part(l)
            && is_part(r)
            && !matches!(
                r,
                "and" | "or" | "nor" | "to" | "but" | "as" | "vs" | "versus"
            )
        {
            format!("{l}-{r}")
        } else {
            c[0].to_string()
        }
    });
    merge_fragments(&text)
}

/// Book typesetting can leave a word's syllables apart (`in e qual ity`,
/// `po liti cal`). Two to four short pieces in a row merge when together
/// they make a word and at least one of them is not a word on its own.
fn merge_fragments(text: &str) -> String {
    let tokens: Vec<&str> = text.split(' ').collect();
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    'tokens: while i < tokens.len() {
        for k in (2..=4).rev() {
            if i + k > tokens.len() {
                continue;
            }
            let window = &tokens[i..i + k];
            let lead_len = window[0].len()
                - window[0]
                    .trim_start_matches(|c: char| !c.is_alphabetic())
                    .len();
            let last = window[k - 1];
            let trail_len = last.len() - last.trim_end_matches(|c: char| !c.is_alphabetic()).len();
            let mut parts: Vec<&str> = window.to_vec();
            parts[0] = &parts[0][lead_len..];
            let end = parts[k - 1].len().saturating_sub(trail_len);
            parts[k - 1] = &parts[k - 1][..end];
            let fits = parts.iter().enumerate().all(|(j, p)| {
                !p.is_empty()
                    && p.chars().count() <= 7
                    && p.chars().all(char::is_alphabetic)
                    && (j == 0 || p.chars().next().is_some_and(char::is_lowercase))
            });
            if !fits || parts.iter().all(|p| is_part(p)) {
                continue;
            }
            // A leading short word stays apart when the rest is a word
            // without it: `a po liti cal` is "a political", not "apolitical".
            if SHORT.contains(&parts[0].to_lowercase().as_str()) && is_word(&parts[1..].concat()) {
                continue;
            }
            let joined: String = parts.concat();
            if is_word(&joined) || in_vocab(&joined) {
                out.push(format!(
                    "{}{joined}{}",
                    &window[0][..lead_len],
                    &last[last.len() - trail_len..]
                ));
                i += k;
                continue 'tokens;
            }
        }
        out.push(tokens[i].to_string());
        i += 1;
    }
    out.join(" ")
}

/// Text from a font with no character map often comes out as shifted
/// glyph codes (`7KHVH` for `These`): letters with almost no vowels, or
/// (with its spaces lost) page-long "words" that are not words.
fn garbled(text: &str) -> bool {
    let letters: Vec<char> = text.chars().filter(char::is_ascii_alphabetic).collect();
    if letters.len() < 200 {
        return false;
    }
    let vowels = letters
        .iter()
        .filter(|c| "aeiouyAEIOUY".contains(**c))
        .count();
    if vowels * 100 < letters.len() * 20 {
        return true;
    }
    // Run-together "words": long tokens that are mostly letters (a form's
    // `__________` blanks and long addresses are not).
    let run_together: Vec<usize> = text
        .split_whitespace()
        .filter(|t| t.chars().count() > 20)
        .map(|t| t.chars().filter(char::is_ascii_alphabetic).count())
        .filter(|&n| n > 16)
        .collect();
    // Most of the page's letters sit in them.
    run_together.len() >= 5 && run_together.iter().sum::<usize>() * 2 > letters.len()
}

pub(super) enum Piece {
    Heading(u8, String),
    Bullet(String),
    Para(String),
}

/// Join a run of lines into paragraphs.
pub(super) fn paragraphs(
    lines: &[String],
    typical: usize,
    headings: &[(u8, String)],
) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    let mut current = String::new();
    let mut current_bullet = false;
    let mut prev_len = 0usize;
    let flush = |out: &mut Vec<Piece>, current: &mut String, bullet: &mut bool| {
        let t = current.trim().to_string();
        if !t.is_empty() {
            out.push(if *bullet {
                Piece::Bullet(t)
            } else {
                Piece::Para(t)
            });
        }
        current.clear();
        *bullet = false;
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim_end();
        if line.trim().is_empty() {
            flush(&mut out, &mut current, &mut current_bullet);
            prev_len = 0;
            i += 1;
            continue;
        }
        let norm = normalize(line);
        // A bookmark title on this page, possibly over two lines.
        if let Some((level, title)) = headings.iter().find(|(_, t)| {
            let nt = normalize(t);
            !nt.is_empty() && (norm == nt || (nt.starts_with(&norm) && norm.len() * 2 >= nt.len()))
        }) {
            flush(&mut out, &mut current, &mut current_bullet);
            let mut consumed = 1;
            if normalize(title) != norm {
                if let Some(next) = lines.get(i + 1) {
                    if normalize(&format!("{line} {next}")) == normalize(title) {
                        consumed = 2;
                    }
                }
            }
            out.push(Piece::Heading(*level, title.trim().to_string()));
            prev_len = 0;
            i += consumed;
            continue;
        }
        let standalone = current.is_empty()
            && lines
                .get(i + 1)
                .map_or(true, |n| n.trim().is_empty() || starts_upper(n));
        if caps_heading(line) && standalone && headings.is_empty() {
            flush(&mut out, &mut current, &mut current_bullet);
            // A heading set over two lines is one heading.
            let mut text = line.trim().to_string();
            let mut consumed = 1;
            while let Some(next) = lines.get(i + consumed) {
                if next.trim().is_empty() || !caps_heading(next) || consumed >= 3 {
                    break;
                }
                text.push(' ');
                text.push_str(next.trim());
                consumed += 1;
            }
            out.push(Piece::Heading(3, text));
            prev_len = 0;
            i += consumed;
            continue;
        }
        if let Some(rest) = bullet_text(line) {
            flush(&mut out, &mut current, &mut current_bullet);
            current.push_str(rest);
            current_bullet = true;
            prev_len = line.chars().count();
            i += 1;
            continue;
        }
        if starts_numbered(line) {
            flush(&mut out, &mut current, &mut current_bullet);
            current.push_str(line.trim());
            prev_len = line.chars().count();
            i += 1;
            continue;
        }
        if current.is_empty() {
            current.push_str(line.trim());
        } else {
            // A short line that ends a sentence ends its paragraph.
            let short = prev_len * 100 < typical * 75;
            let breaks = short && (ends_sentence(&current) || starts_upper(line));
            if breaks {
                flush(&mut out, &mut current, &mut current_bullet);
                current.push_str(line.trim());
            } else {
                join_line(&mut current, line.trim());
            }
        }
        prev_len = line.chars().count();
        i += 1;
    }
    flush(&mut out, &mut current, &mut current_bullet);
    out
}

/// Append a wrapped line, rejoining a word hyphenated across the break.
pub(super) fn join_line(current: &mut String, next: &str) {
    let next_lower = next.chars().next().is_some_and(|c| c.is_lowercase());
    if current.ends_with('\u{AD}') {
        current.pop();
        current.push_str(next);
        return;
    }
    if next_lower && current.ends_with('-') {
        let stem = &current[..current.len() - 1];
        let left: String = stem
            .chars()
            .rev()
            .take_while(|c| c.is_alphabetic())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let right: String = next.chars().take_while(|c| c.is_alphabetic()).collect();
        if !left.is_empty() && drop_hyphen(&left, &right) {
            current.pop();
            current.push_str(next);
            return;
        }
    }
    if current.ends_with('-') || current.ends_with('/') {
        current.push_str(next);
    } else {
        current.push(' ');
        current.push_str(next);
    }
}

pub(super) fn render(pieces: Vec<Piece>) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut list: Vec<String> = Vec::new();
    for p in pieces {
        match p {
            Piece::Bullet(t) => list.push(format!(
                "- {}",
                escape_line_start(&escape_inline(&repair_words(&t)))
            )),
            other => {
                if !list.is_empty() {
                    blocks.push(std::mem::take(&mut list).join("\n"));
                }
                match other {
                    Piece::Heading(level, t) => blocks.push(format!(
                        "{} {}",
                        "#".repeat(level.clamp(1, 6) as usize),
                        escape_inline(&t)
                    )),
                    Piece::Para(t) => {
                        blocks.push(escape_line_start(&escape_inline(&repair_words(&t))))
                    }
                    Piece::Bullet(_) => {}
                }
            }
        }
    }
    if !list.is_empty() {
        blocks.push(list.join("\n"));
    }
    blocks.join("\n\n")
}

/// Convert kitty-doc's per-page text (and the PDF's bookmarks) to markdown.
pub fn convert(pages: Vec<(u32, String)>, outline: &[(u32, String, u32)]) -> PdfText {
    let mut image_only = Vec::new();
    let mut failed = Vec::new();
    let mut bodies: Vec<(u32, Option<&'static str>, Vec<String>)> = Vec::new();
    for (page, text) in &pages {
        let body = strip_marker(*page, text);
        if let Some((note, scanned)) = page_note(body) {
            if scanned {
                image_only.push(*page);
            } else {
                failed.push(*page);
            }
            bodies.push((*page, Some(note), Vec::new()));
        } else {
            bodies.push((
                *page,
                None,
                body.lines().map(|l| l.replace('\t', " ")).collect(),
            ));
        }
    }

    // Running headers and footers, and bare page numbers at a page's edge.
    let line_sets: Vec<Vec<String>> = bodies
        .iter()
        .map(|(_, _, l)| l.iter().filter(|x| !x.trim().is_empty()).cloned().collect())
        .collect();
    let repeated = furniture(&line_sets);
    for (_, _, lines) in &mut bodies {
        let keep: Vec<bool> = {
            let nonblank: Vec<usize> = lines
                .iter()
                .enumerate()
                .filter(|(_, l)| !l.trim().is_empty())
                .map(|(i, _)| i)
                .collect();
            let edge = |i: usize| {
                let pos = nonblank.iter().position(|&j| j == i).unwrap_or(usize::MAX);
                pos < EDGE || pos + EDGE >= nonblank.len()
            };
            lines
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    if l.trim().is_empty() || !edge(i) {
                        return true;
                    }
                    !(repeated.contains(&shape(l)) || is_page_number(l))
                })
                .collect()
        };
        let mut i = 0;
        lines.retain(|_| {
            let k = keep[i];
            i += 1;
            k
        });
    }

    // The typical full line width, to tell a paragraph's last line.
    let mut lens: Vec<usize> = bodies
        .iter()
        .flat_map(|(_, _, l)| l.iter().map(|x| x.trim().chars().count()))
        .filter(|&n| n >= 20)
        .collect();
    lens.sort_unstable();
    let typical = lens.get(lens.len() * 4 / 5).copied().unwrap_or(80).max(30);

    set_vocabulary(
        bodies
            .iter()
            .map(|(_, _, l)| l.join("\n"))
            .collect::<Vec<_>>()
            .iter()
            .map(String::as_str),
    );
    let outline = verified_outline(outline, |p| {
        bodies
            .iter()
            .find(|(n, _, _)| *n == p)
            .map(|(_, _, l)| l.join(" "))
    });
    struct VocabGuard;
    impl Drop for VocabGuard {
        fn drop(&mut self) {
            clear_vocabulary();
        }
    }
    let _vocab_guard = VocabGuard;
    let mut out = Vec::new();
    for (page, note, lines) in bodies {
        if let Some(note) = note {
            out.push((Some(page as i64), note.to_string()));
            continue;
        }
        let headings: Vec<(u8, String)> = outline
            .iter()
            .filter(|(_, _, p)| *p == page)
            .map(|(level, title, _)| ((*level).clamp(1, 6) as u8, title.clone()))
            .collect();
        let md = render(paragraphs(&lines, typical, &headings));
        out.push((Some(page as i64), md));
    }
    drop(_vocab_guard);
    PdfText {
        pages: out,
        image_only,
        failed,
        labels: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(n: u32, body: &str) -> (u32, String) {
        (n, format!("--- Page {n} ---\n{body}"))
    }

    #[test]
    fn wrapped_lines_join_into_paragraphs_and_hyphens_rejoin() {
        let body = "The folktale is a traditional narrative that is passed down from one\n\
                    generation to the next, often changing in the telling as it travels be-\n\
                    tween communities, and its well-\n\
                    known forms are studied by folklorists.\n\
                    A second paragraph starts here after that short line, and it runs on\n\
                    to a second line of its own.";
        let out = convert(vec![page(1, body)], &[]);
        assert_eq!(
            out.pages[0].1,
            "The folktale is a traditional narrative that is passed down from one generation to the next, often changing in the telling as it travels between communities, and its well-known forms are studied by folklorists.\n\nA second paragraph starts here after that short line, and it runs on to a second line of its own."
        );
    }

    #[test]
    fn split_ligatures_and_hyphens_are_repaired() {
        assert_eq!(
            repair_words("the fl u shot made the diff erence, a wedge- driving claim"),
            "the flu shot made the difference, a wedge-driving claim"
        );
        assert_eq!(
            repair_words("turn it off the lights"),
            "turn it off the lights"
        );
        assert_eq!(repair_words("to diff use it"), "to diffuse it");
        assert_eq!(
            repair_words("accelerating in e qual ity and a po liti cal economy, to day."),
            "accelerating in equality and a political economy, to day."
        );
        assert_eq!(repair_words("pre- and post-war"), "pre- and post-war");
    }

    #[test]
    fn shifted_glyph_text_is_treated_as_unreadable() {
        let gibberish = "7KHVH FRPSDQLHV ZRXOG JURZ XS WR EH D UHVSHFWDEOH \n".repeat(10);
        let out = convert(vec![page(1, &gibberish)], &[]);
        assert_eq!(out.failed, vec![1]);
        assert!(needs_vision(&out.pages[0].1));
        // A form's blanks are not gibberish.
        let form =
            "Date: ______________________ Penn ID: ________________________ Name of employee\n"
                .repeat(12);
        assert!(convert(vec![page(1, &form)], &[]).failed.is_empty());
    }

    #[test]
    fn running_headers_and_page_numbers_are_dropped() {
        let bodies = [
            "Folk groups form wherever people share a common factor of any kind at all.",
            "Legends are told as true, set in the recent past, in a world like ours.",
            "Proverbs compress shared wisdom into a short and memorable saying form.",
            "Material culture includes foodways, crafts, and the built environment.",
        ];
        let pages: Vec<(u32, String)> = bodies
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let n = i as u32 + 1;
                page(
                    n,
                    &format!("Intro to Folklore \u{2014} Fall 2023\n{b}\n{n}"),
                )
            })
            .collect();
        let out = convert(pages, &[]);
        for ((_, text), body) in out.pages.iter().zip(bodies) {
            assert_eq!(text, body);
        }
    }

    #[test]
    fn bookmarks_become_headings_and_bullets_become_items() {
        let body = "Readings\n\
                    \u{2022} Propp, Morphology of the Folktale\n\
                    \u{2022} Dundes, Interpreting Folklore\n\
                    \n\
                    That is all.";
        // One bookmark cannot be verified; two that are found on their pages can.
        let outline = [
            (1, "Readings".to_string(), 2),
            (1, "Readings".to_string(), 2),
        ];
        let out = convert(vec![page(2, body)], &outline);
        assert_eq!(
            out.pages[0].1,
            "# Readings\n\n- Propp, Morphology of the Folktale\n- Dundes, Interpreting Folklore\n\nThat is all."
        );
    }

    #[test]
    fn bookmarks_not_found_on_their_pages_are_ignored() {
        let outline = [
            (1, "Front Matter".to_string(), 1),
            (1, "Table of Contents".to_string(), 1),
            (1, "Readings".to_string(), 1),
        ];
        let checked =
            verified_outline(&outline, |_| Some("Readings and more readings".to_string()));
        assert!(checked.is_empty());
    }

    #[test]
    fn the_document_decides_hyphens_before_the_dictionary() {
        set_vocabulary(
            ["The Mu-Igala people.\nNordenski-\nold wrote of Nordenskiold.\nthe Mu-\nIgala"]
                .into_iter(),
        );
        assert!(drop_hyphen("Nordenski", "old"));
        assert!(!drop_hyphen("Mu", "Igala"));
        clear_vocabulary();
    }

    #[test]
    fn scanned_pages_get_the_vision_note() {
        let out = convert(
            vec![page(
                1,
                "[No text layer: this page is an image, most likely a scan.]",
            )],
            &[],
        );
        assert_eq!(out.image_only, vec![1]);
        assert!(needs_vision(&out.pages[0].1));
    }

    #[test]
    fn literal_markup_in_pdf_text_is_escaped() {
        let out = convert(vec![page(1, "# 1 priority is *this*")], &[]);
        assert_eq!(out.pages[0].1, "\\# 1 priority is \\*this\\*");
    }
}

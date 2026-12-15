//! Markdown pages → blocks: a heading, a paragraph, a list, a table, a code
//! block, or a note standing in for a page with no text. Everything after
//! this is built from blocks, and nothing splits one except a block far over
//! the passage size, which is cut at sentence, item or row boundaries.

use std::ops::Range;

use crate::convert::{pdf, Converted};
use crate::text::sentences;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Heading(u8),
    Paragraph,
    List,
    Table,
    Code,
    /// A scanned page or one whose text could not be extracted.
    Note,
}

#[derive(Debug, Clone)]
pub struct Block {
    pub kind: Kind,
    /// The block's Markdown, as it will be read.
    pub md: String,
    /// The physical page, for a paged document.
    pub page: Option<u32>,
    /// The page as printed, when known.
    pub label: Option<String>,
    /// Kept as text, never a heading: an entry of a printed table of
    /// contents, or a running head.
    pub aside: bool,
    /// For a flowing document (Markdown, text): the bytes of the source it
    /// came from, so a section can be rewritten in the file. Exact when `md`
    /// is that text unchanged (`exact`).
    pub src: Option<Range<usize>>,
    pub exact: bool,
}

/// Widen `a` to cover `b` too, for two blocks merged into one.
pub fn join_src(a: &mut Block, b: &Block) {
    a.exact = false;
    a.src = match (a.src.take(), &b.src) {
        (Some(x), Some(y)) => Some(x.start.min(y.start)..x.end.max(y.end)),
        _ => None,
    };
}

/// Byte offset of `part` (a slice of `base`) within `base`.
fn offset(base: &str, part: &str) -> usize {
    part.as_ptr() as usize - base.as_ptr() as usize
}

/// A block over this many characters is cut.
pub const BLOCK_MAX: usize = 2000;
/// …into pieces of about this size.
const PIECE: usize = 1200;

pub fn blocks(doc: &Converted) -> Vec<Block> {
    let mut out = Vec::new();
    let flowing = !doc.paged && doc.pages.len() == 1;
    for page in &doc.pages {
        let mut parsed = if doc.format == "text" {
            parse_text_spanned(&page.markdown)
        } else {
            parse_spanned(&page.markdown)
        };
        if doc.format == "pdf" {
            let mut plain: Vec<(Kind, String)> = parsed.drain(..).map(|(k, m, _)| (k, m)).collect();
            cover_page(&mut plain);
            parsed = plain.into_iter().map(|(k, m)| (k, m, 0..0)).collect();
        }
        for (kind, md, span) in parsed {
            let exact = flowing && page.markdown.get(span.clone()) == Some(md.as_str());
            let pieces = cut(kind, md);
            let whole = pieces.len() == 1;
            for piece in pieces {
                out.push(Block {
                    kind,
                    md: piece,
                    page: page.number,
                    label: page.label.clone(),
                    aside: false,
                    src: flowing.then(|| span.clone()),
                    exact: exact && whole,
                });
            }
        }
    }
    crate::structure::apply(&mut out, doc.format);
    out
}

/// Plain text: paragraphs are separated by blank lines, and hard-wrapped
/// lines inside one are joined. Nothing is Markdown, so indentation and
/// leading numbers are kept as written.
pub fn parse_text(text: &str) -> Vec<(Kind, String)> {
    parse_text_spanned(text)
        .into_iter()
        .map(|(k, m, _)| (k, m))
        .collect()
}

fn parse_text_spanned(text: &str) -> Vec<(Kind, String, Range<usize>)> {
    let mut out = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in text.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if let (Some(first), Some(last)) = (current.first(), current.last()) {
                let span = offset(text, first)..offset(text, last) + last.len();
                let joined = current
                    .iter()
                    .map(|l| l.trim())
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push((Kind::Paragraph, crate::text::escape_plain(&joined), span));
                current.clear();
            }
            continue;
        }
        current.push(line);
    }
    out
}

/// A PDF page that is nearly all headings is a cover sheet (a repository's,
/// a report's): every heading after the first is just a line on it.
fn cover_page(page: &mut [(Kind, String)]) {
    let headings = page
        .iter()
        .filter(|(k, _)| matches!(k, Kind::Heading(_)))
        .count();
    let text: usize = page
        .iter()
        .filter(|(k, _)| !matches!(k, Kind::Heading(_)))
        .map(|(_, md)| md.chars().count())
        .sum();
    if headings < 4 || text > 600 {
        return;
    }
    let mut first = true;
    for (k, md) in page.iter_mut() {
        if let Kind::Heading(_) = k {
            if first {
                first = false;
                continue;
            }
            *k = Kind::Paragraph;
            *md = md.trim_start_matches('#').trim().to_string();
        }
    }
}

fn heading_level(line: &str) -> Option<u8> {
    let t = line.trim_start();
    let hashes = t.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') && !t[hashes..].trim().is_empty() {
        Some(hashes as u8)
    } else {
        None
    }
}

fn is_list_item(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with("- ") || t.starts_with("* ") || t.starts_with("+ ") {
        return true;
    }
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && digits < 4 && (t[digits..].starts_with(". ") || t[digits..].starts_with(") "))
}

fn is_table_row(line: &str) -> bool {
    line.trim_start().starts_with('|')
}

/// Split one page's Markdown into typed blocks.
pub fn parse(md: &str) -> Vec<(Kind, String)> {
    parse_spanned(md)
        .into_iter()
        .map(|(k, m, _)| (k, m))
        .collect()
}

/// [`parse`], with each block's byte range in `md`.
fn parse_spanned(md: &str) -> Vec<(Kind, String, Range<usize>)> {
    let mut out: Vec<(Kind, String, Range<usize>)> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut current_kind = Kind::Paragraph;
    let span_of = |lines: &[&str]| -> Range<usize> {
        let mut kept = lines.iter().filter(|l| !l.trim().is_empty());
        match (
            kept.next(),
            lines.iter().rev().find(|l| !l.trim().is_empty()),
        ) {
            (Some(a), Some(b)) => offset(md, a)..offset(md, b) + b.len(),
            _ => 0..0,
        }
    };
    let flush =
        |current: &mut Vec<&str>, kind: Kind, out: &mut Vec<(Kind, String, Range<usize>)>| {
            if current.iter().any(|l| !l.trim().is_empty()) {
                let text = current.join("\n").trim_matches('\n').to_string();
                let kind = if kind == Kind::Paragraph && pdf::needs_vision(&text) {
                    Kind::Note
                } else {
                    kind
                };
                out.push((kind, text, span_of(current)));
            }
            current.clear();
        };
    let mut lines = md.lines().peekable();
    while let Some(line) = lines.next() {
        // Fenced code stays whole.
        if line.trim_start().starts_with("```") {
            flush(&mut current, current_kind, &mut out);
            let mut code = vec![line];
            for l in lines.by_ref() {
                code.push(l);
                if l.trim_start().starts_with("```") {
                    break;
                }
            }
            let span = span_of(&code);
            out.push((Kind::Code, code.join("\n"), span));
            current_kind = Kind::Paragraph;
            continue;
        }
        if let Some(level) = heading_level(line) {
            flush(&mut current, current_kind, &mut out);
            let t = line.trim();
            out.push((
                Kind::Heading(level),
                t.to_string(),
                offset(md, t)..offset(md, t) + t.len(),
            ));
            current_kind = Kind::Paragraph;
            continue;
        }
        if line.trim().is_empty() {
            // A list or table survives a blank line only if it carries on.
            let carries_on = lines.peek().is_some_and(|next| match current_kind {
                Kind::List => is_list_item(next) || next.starts_with("  "),
                _ => false,
            });
            if !carries_on {
                flush(&mut current, current_kind, &mut out);
                current_kind = Kind::Paragraph;
            } else {
                current.push(line);
            }
            continue;
        }
        let kind = if is_table_row(line) {
            Kind::Table
        } else if is_list_item(line) || (current_kind == Kind::List && line.starts_with(' ')) {
            Kind::List
        } else {
            Kind::Paragraph
        };
        if !current.is_empty() && kind != current_kind {
            flush(&mut current, current_kind, &mut out);
        }
        current_kind = kind;
        current.push(line);
    }
    flush(&mut current, current_kind, &mut out);
    out
}

/// Cut an oversized block at its natural joints.
fn cut(kind: Kind, md: String) -> Vec<String> {
    if md.chars().count() <= BLOCK_MAX {
        return vec![md];
    }
    let pieces = cut_once(kind, md);
    // A piece still oversized (one list item, one huge row) is cut at sentences.
    pieces
        .into_iter()
        .flat_map(|p| {
            if p.chars().count() <= BLOCK_MAX || kind == Kind::Paragraph {
                vec![p]
            } else {
                cut_once(Kind::Paragraph, p)
            }
        })
        .collect()
}

fn cut_once(kind: Kind, md: String) -> Vec<String> {
    match kind {
        Kind::Paragraph => pack(
            sentences(&md)
                .into_iter()
                .map(|(a, b)| md[a..b].to_string())
                .collect(),
            " ",
            None,
        ),
        Kind::List => pack(items(&md), "\n", None),
        Kind::Table => {
            let rows: Vec<String> = md.lines().map(str::to_string).collect();
            // The header and its rule repeat at the head of every piece.
            let head = if rows.len() > 2 && rows[1].contains("---") {
                Some(format!("{}\n{}", rows[0], rows[1]))
            } else {
                None
            };
            let body = if head.is_some() {
                rows[2..].to_vec()
            } else {
                rows
            };
            pack(body, "\n", head)
        }
        _ => vec![md],
    }
}

/// A list's items, each with its continuation lines.
fn items(md: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in md.lines() {
        if is_list_item(line) && !line.starts_with(' ') || out.is_empty() {
            out.push(line.to_string());
        } else if let Some(last) = out.last_mut() {
            last.push('\n');
            last.push_str(line);
        }
    }
    out
}

fn pack(parts: Vec<String>, sep: &str, head: Option<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for p in parts {
        if !current.is_empty() && current.chars().count() + p.chars().count() > PIECE {
            out.push(std::mem::take(&mut current));
        }
        if current.is_empty() {
            if let Some(h) = &head {
                current.push_str(h);
                current.push_str(sep);
            }
        } else {
            current.push_str(sep);
        }
        current.push_str(&p);
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_typed_blocks() {
        let md = "# Title\n\nFirst para\ncontinues.\n\n- one\n- two\n\n| a | b |\n| --- | --- |\n| 1 | 2 |\n\n## Sub\nText.";
        let kinds: Vec<Kind> = parse(md).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            kinds,
            [
                Kind::Heading(1),
                Kind::Paragraph,
                Kind::List,
                Kind::Table,
                Kind::Heading(2),
                Kind::Paragraph
            ]
        );
    }

    #[test]
    fn long_paragraph_is_cut_at_sentences() {
        let s = "This is a sentence of moderate length for testing. ".repeat(80);
        let pieces = cut(Kind::Paragraph, s.trim().to_string());
        assert!(pieces.len() > 2);
        assert!(pieces.iter().all(|p| p.chars().count() <= BLOCK_MAX));
        assert!(pieces.iter().all(|p| p.ends_with('.')));
    }
}

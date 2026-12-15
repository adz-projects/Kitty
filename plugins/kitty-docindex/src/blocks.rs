//! Markdown pages → blocks: a heading, a paragraph, a list, a table, a code
//! block, or a note standing in for a page with no text. Everything after
//! this is built from blocks, and nothing splits one except a block far over
//! the passage size, which is cut at sentence, item or row boundaries.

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
}

/// A block over this many characters is cut.
pub const BLOCK_MAX: usize = 2000;
/// …into pieces of about this size.
const PIECE: usize = 1200;

pub fn blocks(doc: &Converted) -> Vec<Block> {
    let mut out = Vec::new();
    for page in &doc.pages {
        let mut parsed = parse(&page.markdown);
        if doc.format == "pdf" {
            cover_page(&mut parsed);
        }
        for (kind, md) in parsed {
            for piece in cut(kind, md) {
                out.push(Block {
                    kind,
                    md: piece,
                    page: page.number,
                    label: page.label.clone(),
                });
            }
        }
    }
    pseudo_headings(&mut out);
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

/// Section names a converter can miss when they are set as plain lines
/// ("Bibliography:", "4. Results").
const SECTION_NAMES: &[&str] = &[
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
];

fn heading_text_ok(text: &str) -> bool {
    let t = text.trim();
    !(t.contains("http://")
        || t.contains("https://")
        || t.contains("www.")
        || (t.contains('@') && t.contains('.'))
        || t.chars().count() > 150)
}

fn pseudo_headings(blocks: &mut [Block]) {
    // Headings that cannot be headings are lines of text.
    for b in blocks.iter_mut() {
        if let Kind::Heading(_) = b.kind {
            let text = b.md.trim_start_matches('#').trim();
            if !heading_text_ok(text) {
                b.md = text.to_string();
                b.kind = Kind::Paragraph;
            }
        }
    }
    // The level a promoted line gets: the shallowest level used below a
    // leading title, else 1.
    let levels: Vec<u8> = blocks
        .iter()
        .filter_map(|b| match b.kind {
            Kind::Heading(l) => Some(l),
            _ => None,
        })
        .collect();
    let level = match levels.as_slice() {
        [] => 1,
        [only] => only + 1,
        [_, rest @ ..] => *rest.iter().min().expect("non-empty"),
    };
    for b in blocks.iter_mut() {
        if b.kind != Kind::Paragraph || b.md.chars().count() > 45 || b.md.contains('\n') {
            continue;
        }
        let t = b.md.trim().trim_end_matches(':').trim();
        let words = t
            .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ' ')
            .trim()
            .to_lowercase();
        let named = SECTION_NAMES.iter().any(|n| {
            words == *n || (words.starts_with(n) && *n == "appendix" && words.len() <= 12)
        });
        if named {
            b.md = format!("{} {}", "#".repeat(level as usize), t);
            b.kind = Kind::Heading(level);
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
    let mut out: Vec<(Kind, String)> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut current_kind = Kind::Paragraph;
    let flush = |current: &mut Vec<&str>, kind: Kind, out: &mut Vec<(Kind, String)>| {
        if current.iter().any(|l| !l.trim().is_empty()) {
            let text = current.join("\n").trim_matches('\n').to_string();
            let kind = if kind == Kind::Paragraph && pdf::needs_vision(&text) {
                Kind::Note
            } else {
                kind
            };
            out.push((kind, text));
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
            out.push((Kind::Code, code.join("\n")));
            current_kind = Kind::Paragraph;
            continue;
        }
        if let Some(level) = heading_level(line) {
            flush(&mut current, current_kind, &mut out);
            out.push((Kind::Heading(level), line.trim().to_string()));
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

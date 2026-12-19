//! Writing a draft by section: `doc_write` replaces, inserts or deletes one
//! section of a Markdown or text file by the ids the map shows, and leaves
//! every other byte as it was. See docs/DOCUMENT_WRITING.md.

use std::ops::Range;

use crate::document::Document;

/// Where a write goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// Replace a section: all of it when the text starts with a heading, else
    /// its own text under the heading (its subsections stay). Empty text
    /// deletes it.
    Replace(usize),
    Before(usize),
    After(usize),
    /// Add to a section's own text: at its end (before any subsection), or
    /// just under its heading.
    EndOf(usize),
    StartOf(usize),
    Start,
    End,
}

pub fn parse_place(doc: Option<&Document>, target: &str) -> Result<Place, String> {
    let t = target.trim().to_lowercase();
    let t = t.strip_prefix("replace ").unwrap_or(&t).trim();
    match t {
        "" | "end" => return Ok(Place::End),
        "start" => return Ok(Place::Start),
        _ => {}
    }
    let Some(doc) = doc else {
        return Err("The file is new or empty: write it with target \"end\".".into());
    };
    let (kind, id) = if let Some(id) = t.strip_prefix("end of ") {
        ("end of", id.trim())
    } else if let Some(id) = t.strip_prefix("start of ") {
        ("start of", id.trim())
    } else {
        match t.split_once(' ') {
            Some(("after", id)) => ("after", id.trim()),
            Some(("before", id)) => ("before", id.trim()),
            _ => ("replace", t),
        }
    };
    let s = doc.section_by_id(id).ok_or_else(|| {
        format!(
            "There is no section \"{id}\". Give a section id from the outline (\"s3\"), \"end of s3\", \"start of s3\", \"after s3\", \"before s3\", \"start\" or \"end\"."
        )
    })?;
    Ok(match kind {
        "after" => Place::After(s),
        "before" => Place::Before(s),
        "end of" => Place::EndOf(s),
        "start of" => Place::StartOf(s),
        _ => Place::Replace(s),
    })
}

/// The section's range in the source, refused when the structure pass made
/// it overlap a section that is neither inside nor around it.
fn span(doc: &Document, i: usize) -> Result<Range<usize>, String> {
    let s = &doc.sections[i];
    let r = s.span.clone().ok_or_else(|| {
        format!(
            "Section {} cannot be located in the file; rewrite a section around it.",
            s.id
        )
    })?;
    let related = |j: usize| {
        let (a, b) = (&doc.sections[i].id, &doc.sections[j].id);
        a == b || a.starts_with(&format!("{b}.")) || b.starts_with(&format!("{a}."))
    };
    for (j, o) in doc.sections.iter().enumerate() {
        if related(j) {
            continue;
        }
        if let Some(q) = &o.span {
            if q.start < r.end && r.start < q.end {
                return Err(format!(
                    "Section {} shares text with {} in the file, so it cannot be written alone; write their parent or both.",
                    s.id, o.id
                ));
            }
        }
    }
    Ok(r)
}

fn starts_with_heading(text: &str) -> bool {
    let t = text.trim_start();
    let hashes = t.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&hashes) && t[hashes..].starts_with(' ')
}

/// Join `before`, `text` and `after` with one blank line at each seam.
fn splice(before: &str, text: &str, after: &str) -> String {
    let before = before.trim_end_matches(['\n', ' ', '\t']);
    let after = after.trim_start_matches('\n');
    let text = text.trim_matches('\n');
    let mut out = String::with_capacity(before.len() + text.len() + after.len() + 4);
    out.push_str(before);
    for part in [text, after] {
        if part.trim().is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(part);
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Where a section's heading line ends and where its own text ends (its
/// first subsection, or the section's end).
fn own_text(d: &Document, i: usize, r: &Range<usize>, source: &str) -> (usize, usize) {
    let s = &d.sections[i];
    // Only skip a heading line when the section actually starts with one
    // (fixes heading-less/single-section drafts where `generated == false`
    // would otherwise keep the first prose paragraph forever on `doc_write`).
    let slice = source.get(r.start..r.end).unwrap_or("");
    let starts_with_md_heading = slice.trim_start().starts_with('#')
        && {
            let trimmed = slice.trim_start();
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ')
        };
    let head_end = if s.generated || !starts_with_md_heading {
        r.start
    } else {
        source[r.start..]
            .find('\n')
            .map(|n| r.start + n)
            .unwrap_or(r.end)
            .min(r.end)
    };
    let body_end = s
        .children
        .first()
        .and_then(|&c| d.sections[c].span.clone())
        .map(|c| c.start)
        .unwrap_or(r.end)
        .max(head_end);
    (head_end, body_end)
}

/// Apply a write to `source` (the file's text with `\n` line ends). Returns
/// the new text and what was done, for the reply.
pub fn apply(
    doc: Option<&Document>,
    source: &str,
    place: Place,
    text: &str,
) -> Result<(String, String), String> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim_matches('\n');
    let words = |t: &str| t.split_whitespace().count();
    let title = |i: usize| {
        let d = doc.expect("a section implies a document");
        let s = &d.sections[i];
        format!("§{} {}", &s.id[1..], d.display_title(s))
    };
    match place {
        Place::End => Ok((
            splice(source, text, ""),
            format!("Added {} words at the end", words(text)),
        )),
        Place::Start => {
            // Before the first section, after the title line.
            let at = doc
                .and_then(|d| d.sections.first())
                .and_then(|s| s.span.clone())
                .map(|r| r.start)
                .unwrap_or(source.len());
            Ok((
                splice(&source[..at], text, &source[at..]),
                format!("Added {} words at the start", words(text)),
            ))
        }
        Place::Before(i) | Place::After(i) => {
            if text.is_empty() {
                return Err("Give the text to insert.".into());
            }
            let r = span(doc.expect("doc"), i)?;
            let at = if matches!(place, Place::After(_)) {
                r.end
            } else {
                r.start
            };
            let side = if matches!(place, Place::After(_)) {
                "after"
            } else {
                "before"
            };
            Ok((
                splice(&source[..at], text, &source[at..]),
                format!("Inserted {} words {side} {}", words(text), title(i)),
            ))
        }
        Place::EndOf(i) | Place::StartOf(i) => {
            if text.is_empty() {
                return Err("Give the text to add.".into());
            }
            let d = doc.expect("doc");
            let r = span(d, i)?;
            let (head_end, body_end) = own_text(d, i, &r, source);
            let (at, side) = if matches!(place, Place::EndOf(_)) {
                // The end of the section's own text, before trailing blank lines.
                let end = head_end + source[head_end..body_end].trim_end().len();
                (end.max(head_end), "the end of")
            } else {
                (head_end, "the start of")
            };
            Ok((
                splice(&source[..at], text, &source[at..]),
                format!("Added {} words at {side} {}", words(text), title(i)),
            ))
        }
        Place::Replace(i) => {
            let d = doc.expect("doc");
            let r = span(d, i)?;
            if text.is_empty() {
                return Ok((
                    splice(&source[..r.start], "", &source[r.end..]),
                    format!("Deleted {}", title(i)),
                ));
            }
            let s = &d.sections[i];
            if starts_with_heading(text) || s.generated {
                return Ok((
                    splice(&source[..r.start], text, &source[r.end..]),
                    format!("Replaced {} ({} words)", title(i), words(text)),
                ));
            }
            // Keep the heading line; replace the text under it, up to the
            // first subsection.
            let (head_end, body_end) = own_text(d, i, &r, source);
            Ok((
                splice(&source[..head_end], text, &source[body_end..]),
                format!("Rewrote the text of {} ({} words)", title(i), words(text)),
            ))
        }
    }
}

/// The outline after a write: ids, titles and sizes, two levels deep when
/// long.
pub fn outline(doc: &Document) -> String {
    let deep = doc.sections.len() <= 40;
    let mut out = String::new();
    for s in &doc.sections {
        if !deep && s.depth > 2 {
            continue;
        }
        out.push_str(&format!(
            "{}{}  {}  ~{}\n",
            "  ".repeat(s.depth - 1),
            s.id,
            doc.display_title(s),
            s.tokens
        ));
    }
    out
}

/// A draft's Markdown for export: the title line taken off (the writer sets
/// the title) and headings raised so the first level used is 1.
pub fn for_export(doc: &Document, source: &str) -> String {
    let mut lines: Vec<&str> = source.lines().collect();
    if let Some(first) = lines.iter().position(|l| !l.trim().is_empty()) {
        let l = lines[first].trim();
        if l.starts_with("# ")
            && crate::text::plain(l[2..].trim()).trim() == doc.title.trim()
        {
            lines.remove(first);
        }
    }
    let toggle_fence = |line: &str, fence: &mut Option<char>| -> bool {
        let t = line.trim_start();
        let ch = if t.starts_with("```") {
            Some('`')
        } else if t.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        if let Some(c) = ch {
            match *fence {
                None => *fence = Some(c),
                Some(open) if open == c => *fence = None,
                Some(_) => {}
            }
            return true;
        }
        false
    };
    let mut fence: Option<char> = None;
    let mut min = 6;
    for l in &lines {
        if toggle_fence(l, &mut fence) {
            continue;
        }
        if fence.is_none() {
            let t = l.trim_start();
            let n = t.chars().take_while(|c| *c == '#').count();
            if (1..=6).contains(&n) && t[n..].starts_with(' ') {
                min = min.min(n);
            }
        }
    }
    let shift = min.saturating_sub(1);
    let mut fence: Option<char> = None;
    let mut out = String::with_capacity(source.len());
    for l in lines {
        let is_fence = toggle_fence(l, &mut fence);
        let t = l.trim_start();
        let n = t.chars().take_while(|c| *c == '#').count();
        if !is_fence && fence.is_none() && shift > 0 && (1..=6).contains(&n) && t[n..].starts_with(' ') {
            out.push_str(&t[shift..]);
        } else {
            out.push_str(l);
        }
        out.push('\n');
    }
    out.trim_start_matches('\n').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRAFT: &str = "# Briefing\n\n## Summary\n\nShort summary.\n\n## Risks\n\nRisk text.\n\n### Data\n\nData risk.\n\n## Next steps\n\nSteps.\n";

    fn doc(source: &str) -> (Document, tempdir::Dir) {
        let dir = tempdir::Dir::new();
        let p = dir.path.join("draft.md");
        std::fs::write(&p, source).unwrap();
        (crate::document::build(&p).unwrap(), dir)
    }

    mod tempdir {
        pub struct Dir {
            pub path: std::path::PathBuf,
        }
        impl Dir {
            pub fn new() -> Self {
                use std::sync::atomic::{AtomicUsize, Ordering};
                static N: AtomicUsize = AtomicUsize::new(0);
                let path = std::env::temp_dir().join(format!(
                    "docindex-write-{}-{}",
                    std::process::id(),
                    N.fetch_add(1, Ordering::SeqCst)
                ));
                std::fs::create_dir_all(&path).unwrap();
                Self { path }
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }
    }

    fn run(target: &str, text: &str) -> String {
        let (d, _dir) = doc(DRAFT);
        let place = parse_place(Some(&d), target).unwrap();
        apply(Some(&d), DRAFT, place, text).unwrap().0
    }

    #[test]
    fn the_title_line_is_not_a_section() {
        let (d, _dir) = doc(DRAFT);
        assert_eq!(d.title, "Briefing");
        let ids: Vec<&str> = d.sections.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["s1", "s2", "s2.1", "s3"]);
        assert_eq!(d.sections[0].title, "Summary");
    }

    #[test]
    fn replacing_text_keeps_the_heading_and_subsections() {
        let out = run("s2", "New risk text.");
        assert_eq!(
            out,
            "# Briefing\n\n## Summary\n\nShort summary.\n\n## Risks\n\nNew risk text.\n\n### Data\n\nData risk.\n\n## Next steps\n\nSteps.\n"
        );
    }

    #[test]
    fn replacing_with_a_heading_replaces_the_whole_section() {
        let out = run("s2", "## Risks and issues\n\nAll of it.");
        assert_eq!(
            out,
            "# Briefing\n\n## Summary\n\nShort summary.\n\n## Risks and issues\n\nAll of it.\n\n## Next steps\n\nSteps.\n"
        );
    }

    #[test]
    fn insert_delete_and_append() {
        let out = run("after s1", "## Background\n\nWhy.");
        assert!(out.contains("Short summary.\n\n## Background\n\nWhy.\n\n## Risks"));
        let out = run("s2.1", "");
        assert!(out.contains("Risk text.\n\n## Next steps"));
        let out = run("end", "## Appendix\n\nMore.");
        assert!(out.ends_with("Steps.\n\n## Appendix\n\nMore.\n"));
        let out = run("start", "Opening line.");
        assert!(out.starts_with("# Briefing\n\nOpening line.\n\n## Summary"));
    }

    #[test]
    fn adding_to_a_section_keeps_its_text_and_subsections() {
        let out = run("end of s2", "| a | b |\n| --- | --- |\n| 1 | 2 |");
        assert!(out.contains("Risk text.\n\n| a | b |\n| --- | --- |\n| 1 | 2 |\n\n### Data"));
        let out = run("start of s3", "First.");
        assert!(out.contains("## Next steps\n\nFirst.\n\nSteps.\n"));
        let out = run("end of s3", "Last.");
        assert!(out.ends_with("Steps.\n\nLast.\n"));
    }

    #[test]
    fn untouched_sections_stay_byte_identical() {
        let src =
            "# T\n\n## A\n\nAlpha  with   spacing.\r\n\n## B\n\nBeta.\n".replace("\r\n", "\n");
        let (d, _dir) = doc(&src);
        let place = parse_place(Some(&d), "s2").unwrap();
        let out = apply(Some(&d), &src, place, "Gamma.").unwrap().0;
        assert!(out.starts_with("# T\n\n## A\n\nAlpha  with   spacing.\n\n## B\n\nGamma.\n"));
    }

    #[test]
    fn export_drops_the_title_and_raises_headings() {
        let (d, _dir) = doc(DRAFT);
        let md = for_export(&d, DRAFT);
        assert!(md.starts_with("# Summary\n"));
        assert!(md.contains("\n## Data\n"));
    }
}

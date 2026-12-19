//! `lean_file_read`/`write`/`append`/`replace_str`/`replace_lines` — Rust
//! port of `lean_mcp.py`'s file tools.
//!
//! Every change to a file holds `file_lock::lock` from read to write, and is
//! written back in the file's own encoding and line ending.

use crate::doc_store::{self, Extraction};
use crate::envelope::{error_response, success_response};
use crate::paths::path_within_allowed;
use crate::paths::resolve;
use crate::query_filter::filter_by_query;
use crate::text::py_splitlines;
use serde_json::json;

const FILE_PAGE_SIZE: usize = 200;
/// `decode_text`'s name for a file that is neither UTF-8 nor marked.
const WINDOWS_1252: &str = "windows-1252";
/// Hard cap on full-file reads (`file_read`/`file_replace_str`/
/// `file_replace_lines` all materialize the whole file). Text files larger
/// than this are rejected up front rather than read into memory — defense
/// against OOM on a multi-gigabyte file, not a size judgment.
const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;

fn outside_home(resolved: &std::path::Path) -> bool {
    !path_within_allowed(resolved)
}

/// Single-stat existence + size probe: one `metadata()` answers "does it
/// exist" and "is it over the cap" together. Callers previously paid for
/// `exists()` and `metadata()` as two separate stats on every operation.
fn stat_len(resolved: &std::path::Path) -> Option<u64> {
    std::fs::metadata(resolved).map(|m| m.len()).ok()
}

fn too_large_response(resolved: &std::path::Path) -> String {
    error_response(
        "FILE_TOO_LARGE",
        &format!("File is larger than the {} byte read limit", MAX_FILE_BYTES),
        Some(&resolved.to_string_lossy()),
        Some("Use lean_file_read on a smaller file, or search for it with lean_analyze_workspace first."),
    )
}

/// A text file's contents as a `String`, whatever it was saved as, plus the
/// encoding it was read as and whether any bytes had to be replaced.
///
/// `read_to_string` refused anything that is not UTF-8, and two very common
/// Windows text files are not: PowerShell 5.1's `>` and `Out-File` write
/// UTF-16LE with a BOM, and older tools and Excel's "CSV" export write
/// Windows-1252. Both came back as `FILE_READ_ERROR` — a readable text file
/// the model could not read. BOMs are honoured; otherwise UTF-8 is tried
/// first and anything that fails it is decoded lossily and flagged, so the
/// model knows a character may have been replaced rather than trusting it.
fn decode_text(bytes: &[u8]) -> (String, &'static str, bool) {
    fn utf16(bytes: &[u8], le: bool) -> (String, bool) {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        let odd = !bytes.len().is_multiple_of(2);
        match String::from_utf16(&units) {
            Ok(s) => (s, odd),
            Err(_) => (String::from_utf16_lossy(&units), true),
        }
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return match String::from_utf8(rest.to_vec()) {
            Ok(s) => (s, "utf-8-bom", false),
            Err(_) => (
                String::from_utf8_lossy(rest).into_owned(),
                "utf-8-bom",
                true,
            ),
        };
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (s, lossy) = utf16(rest, true);
        return (s, "utf-16le", lossy);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (s, lossy) = utf16(rest, false);
        return (s, "utf-16be", lossy);
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => (s.to_string(), "utf-8", false),
        // Not UTF-8 and no BOM: overwhelmingly Windows-1252 on this platform.
        // Every byte decodes to a character (its own in 0x80-0x9F: curly
        // quotes, dashes, the euro sign) and encodes back to the same byte,
        // so the edit tools can write such a file back unchanged. Flagged as
        // lossy all the same: it is a guess that the bytes meant this.
        Err(_) => (
            bytes.iter().map(|&b| cp1252_decode(b)).collect(),
            WINDOWS_1252,
            true,
        ),
    }
}

/// Envelope-free plain-text read for the memorabilia ingest path
/// (`kitty_tools::extract`). Reads a text file directly by absolute path —
/// deliberately **without** `resolve`/`path_within_allowed` gating, because the
/// daemon ingests files the user themselves attached, not paths the model
/// chose. Honors the same `MAX_FILE_BYTES` cap as `file_read`.
pub fn extract_text_file(resolved: &std::path::Path) -> Result<String, String> {
    let bytes = std::fs::read(resolved).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!("file exceeds the {MAX_FILE_BYTES} byte read limit"));
    }
    let (text, _encoding, _lossy) = decode_text(&bytes);
    Ok(text)
}

pub fn file_read(
    path: &str,
    start_line: Option<i64>,
    end_line: Option<i64>,
    query: Option<&str>,
) -> String {
    let resolved = resolve(path);
    if outside_home(&resolved) {
        return error_response(
            "PATH_OUTSIDE_HOME",
            "Path is outside the directories this session may access",
            Some(&resolved.to_string_lossy()),
            Some(&crate::paths::allowed_roots_hint()),
        );
    }
    let len = match stat_len(&resolved) {
        Some(len) => len,
        None => {
            return error_response(
                "FILE_NOT_FOUND",
                "Path does not exist",
                Some(&resolved.to_string_lossy()),
                None,
            );
        }
    };
    if len > MAX_FILE_BYTES as u64 {
        return too_large_response(&resolved);
    }

    // Read and split once, cached by (path, len, mtime) — see `doc_store`.
    // A plain text file is cheap to re-read, so the win here is not the I/O:
    // it is that a text file gets a `document_id` on the same terms as a PDF
    // or a .docx, so one read loop (`lean_doc_read_chunk`/`lean_doc_search`)
    // works across every document kind instead of three per-kind paginations.
    let doc = match doc_store::ensure(&resolved, doc_store::UNIT_LINE, "", || {
        let bytes = std::fs::read(&resolved).map_err(|e| e.to_string())?;
        let (text, encoding, lossy) = decode_text(&bytes);
        // Stored raw and numbered on serve (`display_*` in `doc_store`): the
        // cache holds no `"N: "` prefixes, so it is smaller on disk and in
        // memory, and extraction skips a `format!` per line.
        let mut extraction = Extraction::new(py_splitlines(&text), Vec::new());
        // Plain UTF-8 is the unremarkable case and says nothing.
        if encoding != "utf-8" || lossy {
            extraction
                .diagnostics
                .insert("encoding".into(), json!(encoding));
        }
        if lossy {
            extraction.diagnostics.insert("lossy".into(), json!(true));
        }
        Ok::<_, String>(extraction)
    }) {
        Ok((doc, _persisted)) => doc,
        Err(e) => {
            return error_response(
                "FILE_READ_ERROR",
                &format!("Cannot read file: {e}"),
                Some(&resolved.to_string_lossy()),
                None,
            )
        }
    };
    let total_lines = doc.total_units;

    if let Some(q) = query.filter(|q| !q.trim().is_empty()) {
        // Score the numbered display forms — the same text pre-numbered
        // records carried, so ranking (including its tie order) is unchanged.
        let numbered = doc_store::display_all(&doc);
        let result = filter_by_query(&numbered, Some(q), 50, 0)
            .fit_to_budget(0, doc_store::RESPONSE_BUDGET_BYTES);
        let message = result
            .no_match
            .then(|| format!("No direct matches for query '{q}'. Showing top section."));
        // The query searches the *whole* file, so any `start_line`/`end_line`
        // the caller also passed does not apply. That has always been the
        // behaviour; what it never did was say so, leaving a caller who sent
        // both to conclude the range was honoured and the file simply had no
        // matches outside it.
        let mut meta = serde_json::Map::new();
        meta.insert("document_id".into(), json!(doc.document_id));
        meta.insert("total_lines".into(), json!(total_lines));
        meta.insert("filtered_by_query".into(), json!(q));
        meta.insert("total_matches".into(), json!(result.total_matches));
        // This tool takes no offset, so later matches are reached through the
        // cached document instead: `lean_doc_search` runs the same ranking
        // and does paginate. Without this, matches past the first page were
        // simply unreachable from here.
        let message = match result.next_offset {
            Some(next) => {
                meta.insert("next_offset".into(), json!(next));
                Some(format!(
                    "{}Showing {} of {} matching lines. For the rest, call lean_doc_search \
                     (document_id, the same query, offset {next}).",
                    message.map(|m| format!("{m} ")).unwrap_or_default(),
                    result.items.len(),
                    result.total_matches,
                ))
            }
            None => message,
        };
        meta.extend(doc.diagnostics.clone());
        if start_line.is_some() || end_line.is_some() {
            meta.insert("line_range_ignored".into(), json!(true));
            meta.insert(
                "line_range_ignored_reason".into(),
                json!("query searches the whole file; start_line/end_line apply only to an unfiltered read"),
            );
        }
        return success_response(
            json!(result.items.join("\n")),
            message.as_deref(),
            result.truncated,
            Some(serde_json::Value::Object(meta)),
        );
    }

    // Line numbers are 1-based; anything below 1 is not a line number.
    // `end_line < 1` used to wrap through `as usize` into ~2^64 (silently
    // reading to EOF), and `start_line = i64::MAX` overflowed the window add
    // (audit #123) — both are clamped/saturated here instead.
    let start_line = start_line.unwrap_or(1).max(1) as usize;
    let window_end = end_line
        .filter(|e| *e >= 1)
        .and_then(|e| usize::try_from(e).ok())
        .unwrap_or_else(|| start_line.saturating_add(FILE_PAGE_SIZE - 1));
    let actual_end = window_end.min(total_lines);

    // Numbered on serve: only the served slice pays for its `"N: "` prefixes.
    let window: Vec<String> = if start_line <= actual_end && start_line <= total_lines {
        doc_store::display_range(&doc, start_line - 1, actual_end)
    } else {
        Vec::new()
    };
    // An explicit `end_line` is not capped by count, and one minified line can
    // be megabytes, so the byte budget applies here as everywhere else.
    let fitted = doc_store::fit_to_budget(&window, doc_store::RESPONSE_BUDGET_BYTES);
    let page = fitted.items;
    let served_end = if window.is_empty() {
        actual_end
    } else {
        start_line - 1 + page.len()
    };
    let has_more = served_end < total_lines;

    let message = if fitted.stopped_early || fitted.item_capped {
        Some(format!(
            "Showing lines {start_line}-{served_end} of {total_lines} — stopped there to stay \
             within the response size limit{}. Continue with lean_doc_read_chunk (document_id, \
             offset {served_end}) or search it with lean_doc_search.",
            if fitted.item_capped {
                format!(", and line {start_line} itself was cut short")
            } else {
                String::new()
            }
        ))
    } else {
        has_more.then(|| {
            format!(
                "Showing lines {start_line}-{served_end} of {total_lines}. The whole file is \
                 already read and cached — continue with lean_doc_read_chunk (document_id, \
                 offset {served_end}) or search it with lean_doc_search."
            )
        })
    };
    let mut meta = serde_json::Map::new();
    meta.insert("document_id".into(), json!(doc.document_id));
    meta.insert("unit".into(), json!(doc.unit));
    meta.insert("start_line".into(), json!(start_line));
    meta.insert("end_line".into(), json!(served_end));
    meta.insert("total_lines".into(), json!(total_lines));
    meta.insert("has_more".into(), json!(has_more));
    meta.extend(doc.diagnostics.clone());
    success_response(
        json!(page.join("\n")),
        message.as_deref(),
        has_more || fitted.item_capped,
        Some(serde_json::Value::Object(meta)),
    )
}

/// Windows-1252's characters in 0x80-0x9F, where it differs from Latin-1
/// (the five bytes it leaves undefined decode to their Latin-1 controls).
const CP1252_HIGH: [(u8, char); 27] = [
    (0x80, '\u{20AC}'),
    (0x82, '\u{201A}'),
    (0x83, '\u{0192}'),
    (0x84, '\u{201E}'),
    (0x85, '\u{2026}'),
    (0x86, '\u{2020}'),
    (0x87, '\u{2021}'),
    (0x88, '\u{02C6}'),
    (0x89, '\u{2030}'),
    (0x8A, '\u{0160}'),
    (0x8B, '\u{2039}'),
    (0x8C, '\u{0152}'),
    (0x8E, '\u{017D}'),
    (0x91, '\u{2018}'),
    (0x92, '\u{2019}'),
    (0x93, '\u{201C}'),
    (0x94, '\u{201D}'),
    (0x95, '\u{2022}'),
    (0x96, '\u{2013}'),
    (0x97, '\u{2014}'),
    (0x98, '\u{02DC}'),
    (0x99, '\u{2122}'),
    (0x9A, '\u{0161}'),
    (0x9B, '\u{203A}'),
    (0x9C, '\u{0153}'),
    (0x9E, '\u{017E}'),
    (0x9F, '\u{0178}'),
];

fn cp1252_decode(b: u8) -> char {
    CP1252_HIGH
        .iter()
        .find(|(byte, _)| *byte == b)
        .map_or(b as char, |(_, c)| *c)
}

fn cp1252_encode(c: char) -> Option<u8> {
    if (c as u32) <= 0xFF {
        let b = c as u8;
        // A byte Windows-1252 defines differently stands for its own
        // character, not the Latin-1 control, so U+0080 itself has no byte.
        if CP1252_HIGH.iter().any(|(byte, _)| *byte == b) {
            return None;
        }
        return Some(b);
    }
    CP1252_HIGH
        .iter()
        .find(|(_, ch)| *ch == c)
        .map(|(byte, _)| *byte)
}

/// `text` in the encoding `decode_text` reported, or the first character
/// that encoding cannot hold.
fn encode_text(text: &str, encoding: &str) -> Result<Vec<u8>, char> {
    fn utf16(text: &str, le: bool) -> Vec<u8> {
        let mut out = if le {
            vec![0xFF, 0xFE]
        } else {
            vec![0xFE, 0xFF]
        };
        for unit in text.encode_utf16() {
            out.extend(if le {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        out
    }
    Ok(match encoding {
        "utf-8-bom" => [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat(),
        "utf-16le" => utf16(text, true),
        "utf-16be" => utf16(text, false),
        WINDOWS_1252 => text
            .chars()
            .map(|c| cp1252_encode(c).ok_or(c))
            .collect::<Result<Vec<u8>, char>>()?,
        _ => text.as_bytes().to_vec(),
    })
}

fn encoding_name(encoding: &str) -> &'static str {
    match encoding {
        "utf-8-bom" => "UTF-8 with a byte-order mark",
        "utf-16le" | "utf-16be" => "UTF-16",
        WINDOWS_1252 => "Windows-1252",
        _ => "UTF-8",
    }
}

/// A text file as read for editing: its text, the encoding to write it back
/// in, and its line ending.
struct EditText {
    text: String,
    encoding: &'static str,
    crlf: bool,
}

/// Read `resolved` to change it, in whatever encoding it was saved in. The
/// edit tools used `read_to_string`, so a UTF-16 or Windows-1252 file that
/// `lean_file_read` shows could not be edited at all.
fn read_for_edit(resolved: &std::path::Path) -> Result<EditText, String> {
    let shown = resolved.to_string_lossy();
    let bytes = std::fs::read(resolved).map_err(|e| {
        error_response(
            "FILE_READ_ERROR",
            &format!("Cannot read file: {e}"),
            Some(&shown),
            None,
        )
    })?;
    let (text, encoding, lossy) = decode_text(&bytes);
    let utf16 = encoding.starts_with("utf-16");
    if !utf16 && bytes.contains(&0) {
        return Err(error_response(
            "FILE_NOT_TEXT",
            "This is not a text file, so it cannot be edited as text.",
            Some(&shown),
            Some("Word, Excel and PDF files have their own tools (lean_word_*, lean_excel_*, lean_pdf_*)."),
        ));
    }
    // Windows-1252 decodes every byte to a character and back, so its
    // "lossy" flag only means "not UTF-8". Anything else that needed
    // replacing would be damaged by writing it back.
    if lossy && encoding != WINDOWS_1252 {
        return Err(error_response(
            "FILE_ENCODING_ERROR",
            &format!(
                "The file is saved as {} but has bytes that are not valid in it; editing it \
                 would damage them.",
                encoding_name(encoding)
            ),
            Some(&shown),
            Some("Read it with lean_file_read, then rewrite it whole with lean_file_write."),
        ));
    }
    let crlf = text.contains("\r\n");
    Ok(EditText {
        text,
        encoding,
        crlf,
    })
}

/// Write `text` back in the file's own encoding, or say which character it
/// cannot hold.
fn write_back(resolved: &std::path::Path, text: &str, encoding: &str) -> Option<String> {
    let bytes = match encode_text(text, encoding) {
        Ok(b) => b,
        Err(c) => {
            return Some(error_response(
                "FILE_ENCODING_ERROR",
                &format!(
                    "The file is saved as {}, which cannot hold the character '{c}' (U+{:04X}). \
                     Nothing was changed.",
                    encoding_name(encoding),
                    c as u32
                ),
                Some(&resolved.to_string_lossy()),
                Some("Use a character the file can hold, or rewrite the whole file with lean_file_write, which saves it as UTF-8 when it has to."),
            ))
        }
    };
    doc_store::write_atomic(resolved, &bytes).err().map(|e| {
        error_response(
            "FILE_WRITE_ERROR",
            &format!("Cannot write file: {e}"),
            Some(&resolved.to_string_lossy()),
            None,
        )
    })
}

/// `s` with its line breaks made CRLF, for a file that uses them, when the
/// model wrote plain `\n` (it nearly always does): otherwise text copied
/// from `lean_file_read` never matches a CRLF file, and new lines would mix
/// the two endings.
fn with_file_eol(s: &str, crlf: bool) -> std::borrow::Cow<'_, str> {
    if crlf && s.contains('\n') && !s.contains('\r') {
        std::borrow::Cow::Owned(s.replace('\n', "\r\n"))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// The 1-based line `offset` falls on in `text`.
fn line_of(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].matches('\n').count() + 1
}

/// Most lines an edit result shows.
const CHANGED_LINES_CAP: usize = 30;
/// Unchanged lines shown on each side of an edit.
const CONTEXT_LINES: usize = 2;

/// The lines in `ranges` (1-based, inclusive) with a little context, numbered
/// as `lean_file_read` numbers them, so the model sees the result of an
/// edit, and the new numbering, without reading the file again.
fn changed_lines(lines: &[String], ranges: &[(usize, usize)]) -> String {
    let total = lines.len();
    if total == 0 {
        return String::new();
    }
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for &(a, b) in ranges {
        let start = a.saturating_sub(CONTEXT_LINES).max(1);
        let end = (b.max(a) + CONTEXT_LINES).min(total);
        match windows.last_mut() {
            Some(last) if start <= last.1 + 1 => last.1 = last.1.max(end),
            _ => windows.push((start, end)),
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut shown = 0;
    for (i, (start, end)) in windows.iter().enumerate() {
        if i > 0 {
            out.push("...".into());
        }
        for n in *start..=*end {
            if shown == CHANGED_LINES_CAP {
                out.push(format!("... (to line {end})"));
                return out.join("\n");
            }
            out.push(format!("{n}: {}", lines[n - 1]));
            shown += 1;
        }
    }
    out.join("\n")
}

/// Where `needle` would match if spacing and line breaks were ignored: the
/// byte range in `haystack`. What a model most often gets wrong in `old_str`
/// is indentation or wrapping it retyped instead of copying.
fn loose_match(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    let want: String = needle.split_whitespace().collect::<Vec<_>>().join(" ");
    if want.is_empty() {
        return None;
    }
    // The haystack with each run of whitespace made one space, and for each
    // byte of that, where it came from.
    let mut norm = String::with_capacity(haystack.len());
    let mut from: Vec<usize> = Vec::with_capacity(haystack.len());
    let mut in_space = false;
    for (i, c) in haystack.char_indices() {
        if c.is_whitespace() {
            if !in_space {
                norm.push(' ');
                from.push(i);
                in_space = true;
            }
        } else {
            let start = norm.len();
            norm.push(c);
            from.extend(std::iter::repeat_n(i, norm.len() - start));
            in_space = false;
        }
    }
    let pos = norm.find(&want)?;
    let last = pos + want.len() - 1;
    let start = from[pos];
    let end_char = from[last];
    let end = end_char
        + haystack[end_char..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
    Some((start, end))
}

/// What to tell a model whose `old_str` matched nothing.
fn target_not_found_hint(text: &str, old_str: &str) -> String {
    if let Some((start, end)) = loose_match(text, old_str) {
        let (first, last) = (line_of(text, start), line_of(text, end.saturating_sub(1)));
        let exact = &text[start..end];
        return if exact.len() <= 1500 {
            format!(
                "The text is at lines {first}-{last}, with different spacing or line breaks. \
                 The file has it exactly as: {exact:?}. Use that as old_str."
            )
        } else {
            format!(
                "The text is at lines {first}-{last}, with different spacing or line breaks. \
                 Read those lines with lean_file_read and copy them exactly, or edit them with \
                 lean_file_replace_lines."
            )
        };
    }
    let first_line = old_str.lines().map(str::trim).find(|l| !l.is_empty());
    if let Some(at) = first_line.and_then(|l| text.find(l)) {
        let line = line_of(text, at);
        return format!(
            "Its first line appears at line {line}, but what follows differs from the file. \
             Read from line {line} with lean_file_read and copy the text exactly."
        );
    }
    "Read the file with lean_file_read (a distinctive word as query finds the place) and copy \
     the text exactly, including indentation."
        .to_string()
}

/// A missing file's error, with similar names when there are any.
fn not_found(resolved: &std::path::Path, extra_hint: Option<&str>) -> String {
    let similar = crate::envelope::similar_names_hint(resolved);
    let hint = match (similar, extra_hint) {
        (Some(s), Some(e)) => Some(format!("{s} {e}")),
        (s, e) => s.or_else(|| e.map(str::to_string)),
    };
    error_response(
        "FILE_NOT_FOUND",
        "Path does not exist",
        Some(&resolved.to_string_lossy()),
        hint.as_deref(),
    )
}

/// The encoding an existing file is written back in by `lean_file_write`:
/// its own when that is unambiguous and can hold `content` (a byte-order
/// mark, or Windows-1252 text), otherwise UTF-8.
fn encoding_for_rewrite(resolved: &std::path::Path, content: &str) -> &'static str {
    let Ok(bytes) = std::fs::read(resolved) else {
        return "utf-8";
    };
    if bytes.len() > MAX_FILE_BYTES || bytes.is_empty() {
        return "utf-8";
    }
    let (_, encoding, lossy) = decode_text(&bytes);
    let usable = match encoding {
        WINDOWS_1252 => !bytes.contains(&0) && encode_text(content, WINDOWS_1252).is_ok(),
        "utf-8-bom" | "utf-16le" | "utf-16be" => !lossy,
        _ => false,
    };
    if usable {
        encoding
    } else {
        "utf-8"
    }
}

pub fn file_write(path: &str, content: &str, dry_run: bool) -> String {
    let resolved = resolve(path);
    if outside_home(&resolved) {
        return error_response(
            "PATH_OUTSIDE_HOME",
            "Path is outside the directories this session may access",
            Some(&resolved.to_string_lossy()),
            Some(&crate::paths::allowed_roots_hint()),
        );
    }
    if dry_run {
        return success_response(
            json!({"path": resolved.to_string_lossy()}),
            Some("[DRY RUN] Would write file."),
            false,
            None,
        );
    }
    if let Some(parent) = resolved.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return error_response(
                "FILE_WRITE_ERROR",
                &format!("Cannot create parent directory: {e}"),
                None,
                None,
            );
        }
    }
    let _guard = crate::file_lock::lock(&resolved);
    let encoding = encoding_for_rewrite(&resolved, content);
    // Same-dir temp + rename (no fsync): a reader never sees a torn file,
    // without paying the scratchpad's durability cost on every save.
    if let Some(err) = write_back(&resolved, content, encoding) {
        return err;
    }
    let mut data = json!({"path": resolved.to_string_lossy(), "bytes": content.len()});
    if encoding != "utf-8" {
        data["encoding"] = json!(encoding);
    }
    // `content.len()` is O(1); the previous `split_whitespace().count()` paid
    // a full extra scan over the just-written bytes for a cosmetic field.
    success_response(
        data,
        // The read path already tells the model what to do next
        // (`lean_doc_read_chunk` to continue); the write path said nothing at
        // all, which left "save as you go" with no reinforcement anywhere the
        // model actually looks. A long revision task that batches its writes
        // to the end loses everything if it is interrupted.
        Some("File saved. Save each piece of work as you finish it — don't batch writes to the end of a long task."),
        false,
        None,
    )
}

pub fn file_append(path: &str, content: &str, dry_run: bool) -> String {
    let resolved = resolve(path);
    if outside_home(&resolved) {
        return error_response(
            "PATH_OUTSIDE_HOME",
            "Path is outside the directories this session may access",
            Some(&resolved.to_string_lossy()),
            Some(&crate::paths::allowed_roots_hint()),
        );
    }
    let Some(len) = stat_len(&resolved) else {
        // Append cannot create the file, and nothing said so — which the
        // natural "keep a running log" idiom hits on its very first call.
        return not_found(
            &resolved,
            Some("Append only works on a file that already exists. Call lean_file_write once to create it, then append."),
        );
    };
    if dry_run {
        return success_response(
            json!({"path": resolved.to_string_lossy()}),
            Some("[DRY RUN] Would append to file."),
            false,
            None,
        );
    }
    let _guard = crate::file_lock::lock(&resolved);
    // Added in the file's own encoding and line ending. A file past the read
    // cap is not decoded to find out: it is taken as UTF-8, as before.
    let (encoding, crlf) = if len as usize <= MAX_FILE_BYTES {
        match read_for_edit(&resolved) {
            Ok(t) => (t.encoding, t.crlf),
            Err(e) => return e,
        }
    } else {
        ("utf-8", false)
    };
    let content = with_file_eol(content, crlf);
    let bytes = match encode_text(&content, encoding) {
        // A byte-order mark belongs at the start of the file only.
        Ok(b) => match encoding {
            "utf-8-bom" => b[3..].to_vec(),
            "utf-16le" | "utf-16be" => b[2..].to_vec(),
            _ => b,
        },
        Err(c) => {
            return error_response(
                "FILE_ENCODING_ERROR",
                &format!(
                    "The file is saved as {}, which cannot hold the character '{c}' (U+{:04X}). \
                     Nothing was appended.",
                    encoding_name(encoding),
                    c as u32
                ),
                Some(&resolved.to_string_lossy()),
                Some("Use a character the file can hold, or rewrite the whole file with lean_file_write, which saves it as UTF-8 when it has to."),
            )
        }
    };
    // Append stays an O(append-size) write (no temp-file copy of the whole
    // file): buffered so small log-style appends cost one syscall.
    use std::io::Write;
    let file = std::fs::OpenOptions::new().append(true).open(&resolved);
    match file {
        Ok(f) => {
            let mut f = std::io::BufWriter::new(f);
            if let Err(e) = f.write_all(&bytes).and_then(|_| f.flush()) {
                return error_response(
                    "FILE_WRITE_ERROR",
                    &format!("Cannot append to file: {e}"),
                    None,
                    None,
                );
            }
        }
        Err(e) => {
            return error_response(
                "FILE_WRITE_ERROR",
                &format!("Cannot open file: {e}"),
                None,
                None,
            )
        }
    }
    success_response(
        json!({"path": resolved.to_string_lossy(), "appended_bytes": bytes.len()}),
        Some("Appended and saved. Keep appending as you go so an interrupted task still leaves a record of what was done."),
        false,
        None,
    )
}

/// The checks every edit makes before reading: inside the allowed folders,
/// present, and small enough to read whole.
fn edit_preflight(resolved: &std::path::Path, tool: &str) -> Option<String> {
    if outside_home(resolved) {
        return Some(error_response(
            "PATH_OUTSIDE_HOME",
            "Path is outside the directories this session may access",
            Some(&resolved.to_string_lossy()),
            Some(&crate::paths::allowed_roots_hint()),
        ));
    }
    let len = match stat_len(resolved) {
        Some(len) => len,
        None => return Some(not_found(resolved, None)),
    };
    if len > MAX_FILE_BYTES as u64 {
        return Some(error_response(
            "FILE_TOO_LARGE",
            &format!("File is larger than the {} byte read limit", MAX_FILE_BYTES),
            Some(&resolved.to_string_lossy()),
            Some(&format!("Use {tool} on a smaller file instead.")),
        ));
    }
    None
}

/// Most match locations an ambiguous `old_str` error lists.
const MATCH_LINES_LISTED: usize = 10;

pub fn file_replace_str(
    path: &str,
    old_str: &str,
    new_str: &str,
    replace_all: bool,
    dry_run: bool,
) -> String {
    let resolved = resolve(path);
    // An empty `old_str` is not "zero occurrences" — `str::matches("")` counts
    // every character boundary and `str::replace("", x)` inserts `x` between
    // every character, which would corrupt the file. Reject before any I/O.
    if !outside_home(&resolved) && old_str.is_empty() {
        return error_response(
            "INVALID_ARGUMENT",
            "old_str must not be empty.",
            None,
            Some("Provide a non-empty string to search for."),
        );
    }
    if let Some(err) = edit_preflight(&resolved, "lean_file_replace_str") {
        return err;
    }
    let _guard = crate::file_lock::lock(&resolved);
    let file = match read_for_edit(&resolved) {
        Ok(f) => f,
        Err(e) => return e,
    };
    let old = with_file_eol(old_str, file.crlf);
    let new = with_file_eol(new_str, file.crlf);
    let text = file.text.as_str();
    let starts: Vec<usize> = text.match_indices(old.as_ref()).map(|(i, _)| i).collect();
    if starts.is_empty() {
        return error_response(
            "TARGET_NOT_FOUND",
            "Target string 'old_str' was not found in the file.",
            Some(&resolved.to_string_lossy()),
            Some(&target_not_found_hint(text, &old)),
        );
    }
    // Every occurrence used to be replaced, silently: an `old_str` that also
    // matched somewhere the model never looked changed that place too.
    if starts.len() > 1 && !replace_all {
        let lines: Vec<String> = starts
            .iter()
            .take(MATCH_LINES_LISTED)
            .map(|&s| line_of(text, s).to_string())
            .collect();
        let more = starts.len().saturating_sub(MATCH_LINES_LISTED);
        return error_response(
            "MULTIPLE_MATCHES",
            &format!(
                "old_str matches {} places (lines {}{}). Nothing was changed.",
                starts.len(),
                lines.join(", "),
                if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                }
            ),
            Some(&resolved.to_string_lossy()),
            Some("Include a line or two around the text so it matches one place, or pass replace_all: true to change every one."),
        );
    }
    let occurrences = starts.len();
    if dry_run {
        return success_response(
            json!({"occurrences": occurrences, "path": resolved.to_string_lossy()}),
            Some(&format!(
                "[DRY RUN] Would replace {occurrences} occurrence(s)."
            )),
            false,
            None,
        );
    }
    // Rebuilt in one pass, noting where each replacement lands in the new
    // text, for the result.
    let mut updated = String::with_capacity(text.len() + new.len() * occurrences);
    let mut landed: Vec<usize> = Vec::with_capacity(occurrences);
    let mut rest = 0;
    for &s in &starts {
        updated.push_str(&text[rest..s]);
        landed.push(updated.len());
        updated.push_str(&new);
        rest = s + old.len();
    }
    updated.push_str(&text[rest..]);
    if let Some(err) = write_back(&resolved, &updated, file.encoding) {
        return err;
    }
    // Lines the replacement covers; a trailing line break ends its last line
    // rather than starting another.
    let span = new.trim_end_matches(['\r', '\n']).matches('\n').count();
    let ranges: Vec<(usize, usize)> = landed
        .iter()
        .map(|&at| {
            let first = line_of(&updated, at);
            (first, first + span)
        })
        .collect();
    let lines = py_splitlines(&updated);
    success_response(
        json!({
            "path": resolved.to_string_lossy(),
            "replacements_made": occurrences,
            "new_total_lines": lines.len(),
            "changed_lines": changed_lines(&lines, &ranges),
        }),
        Some(&format!(
            "Replaced {occurrences} occurrence(s). changed_lines shows the edited lines as they now read."
        )),
        false,
        None,
    )
}

pub fn file_replace_lines(
    path: &str,
    start_line: i64,
    end_line: i64,
    new_content: &str,
    dry_run: bool,
) -> String {
    let resolved = resolve(path);
    if let Some(err) = edit_preflight(&resolved, "lean_file_replace_lines") {
        return err;
    }
    let _guard = crate::file_lock::lock(&resolved);
    let file = match read_for_edit(&resolved) {
        Ok(f) => f,
        Err(e) => return e,
    };
    let text = file.text.as_str();
    let mut lines = py_splitlines(text);
    let total_lines = lines.len() as i64;

    if start_line < 1 || start_line > total_lines || end_line < start_line {
        return error_response(
            "OUT_OF_BOUNDS",
            &format!(
                "Invalid line range {start_line}-{end_line} for file with {total_lines} lines."
            ),
            Some(&resolved.to_string_lossy()),
            Some("Line numbers are as lean_file_read shows them; an earlier edit may have moved them."),
        );
    }

    let actual_end = end_line.min(total_lines) as usize;
    let start_idx = start_line as usize;

    if dry_run {
        return success_response(
            json!({"start_line": start_line, "end_line": actual_end, "total_lines": total_lines}),
            Some("[DRY RUN] Would replace specified line range."),
            false,
            None,
        );
    }

    let new_lines: Vec<String> = if new_content.is_empty() {
        Vec::new()
    } else {
        py_splitlines(new_content)
    };
    let removed = actual_end - start_idx + 1;
    lines.splice(start_idx - 1..actual_end, new_lines.iter().cloned());

    // Preserve the file's own EOL style and trailing-newline state (audit
    // #128): joining with "\n" used to convert CRLF files to LF and force a
    // trailing newline onto files that didn't have one — a whole-file
    // mangling for a two-line edit.
    let eol = if file.crlf { "\r\n" } else { "\n" };
    let had_trailing_newline = text.ends_with('\n') || text.ends_with('\r');
    let mut out = lines.join(eol);
    if had_trailing_newline && !lines.is_empty() {
        out.push_str(eol);
    }
    if let Some(err) = write_back(&resolved, &out, file.encoding) {
        return err;
    }

    let shown_end = (start_idx + new_lines.len())
        .saturating_sub(1)
        .max(start_idx);
    success_response(
        json!({
            "path": resolved.to_string_lossy(),
            "replaced_range": format!("{start_line}-{actual_end}"),
            "lines_removed": removed,
            "lines_added": new_lines.len(),
            "new_total_lines": lines.len(),
            "changed_lines": changed_lines(&lines, &[(start_idx, shown_end)]),
        }),
        Some("Line range replaced. changed_lines shows those lines as they now read, with their new numbers."),
        false,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("kt-fs-{}-{}", std::process::id(), name));
        fs::create_dir_all(&dir).unwrap();
        dir.join("f.txt")
    }

    fn v(s: &str) -> serde_json::Value {
        serde_json::from_str(s).unwrap()
    }

    /// Seven edits to one file sent together, as a model does in one
    /// message: the engine runs them at once, and every one must land.
    #[test]
    fn parallel_edits_to_one_file_all_land() {
        let f = tmp("parallel");
        for _ in 0..20 {
            let text: String = (0..7).map(|i| format!("line {i} OLD\n")).collect();
            fs::write(&f, &text).unwrap();
            let p = f.to_string_lossy().into_owned();
            let threads: Vec<_> = (0..7)
                .map(|i| {
                    let p = p.clone();
                    std::thread::spawn(move || {
                        file_replace_str(
                            &p,
                            &format!("line {i} OLD"),
                            &format!("line {i} NEW"),
                            false,
                            false,
                        )
                    })
                })
                .collect();
            for t in threads {
                assert_eq!(v(&t.join().unwrap())["status"], "success");
            }
            assert_eq!(fs::read_to_string(&f).unwrap().matches("NEW").count(), 7);
        }
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn several_matches_are_refused_unless_replace_all() {
        let f = tmp("multi");
        fs::write(&f, "a = 1\nb = 2\na = 1\n").unwrap();
        let p = f.to_str().unwrap();
        let out = v(&file_replace_str(p, "a = 1", "a = 3", false, false));
        assert_eq!(out["error_code"], "MULTIPLE_MATCHES");
        assert!(
            out["message"].as_str().unwrap().contains("lines 1, 3"),
            "{out}"
        );
        assert_eq!(fs::read_to_string(&f).unwrap(), "a = 1\nb = 2\na = 1\n");
        let out = v(&file_replace_str(p, "a = 1", "a = 3", true, false));
        assert_eq!(out["data"]["replacements_made"], 2);
        assert_eq!(fs::read_to_string(&f).unwrap(), "a = 3\nb = 2\na = 3\n");
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn an_edit_shows_the_changed_lines_with_their_new_numbers() {
        let f = tmp("changed");
        let text: String = (1..=10).map(|i| format!("l{i}\n")).collect();
        fs::write(&f, &text).unwrap();
        let p = f.to_str().unwrap();
        let out = v(&file_replace_str(p, "l5\n", "l5a\nl5b\n", false, false));
        assert_eq!(out["data"]["new_total_lines"], 11);
        assert_eq!(
            out["data"]["changed_lines"],
            "3: l3\n4: l4\n5: l5a\n6: l5b\n7: l6\n8: l7"
        );
        let out = v(&file_replace_lines(p, 2, 3, "two", false));
        assert_eq!(out["data"]["changed_lines"], "1: l1\n2: two\n3: l4\n4: l5a");
        assert_eq!(out["data"]["new_total_lines"], 10);
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn a_miss_points_at_the_text_with_other_spacing() {
        let f = tmp("loose");
        fs::write(&f, "fn main() {\n    let x =   1;\n    run(x);\n}\n").unwrap();
        let out = v(&file_replace_str(
            f.to_str().unwrap(),
            "let x = 1;\nrun(x);",
            "y",
            false,
            false,
        ));
        assert_eq!(out["error_code"], "TARGET_NOT_FOUND");
        let hint = out["hint"].as_str().unwrap();
        assert!(
            hint.contains("lines 2-3") && hint.contains("let x =   1;"),
            "{hint}"
        );
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn plain_newlines_match_a_crlf_file_and_stay_crlf() {
        let f = tmp("crlf-edit");
        fs::write(&f, "@echo off\r\nset A=1\r\necho %A%\r\n").unwrap();
        let out = v(&file_replace_str(
            f.to_str().unwrap(),
            "set A=1\necho %A%",
            "set A=2\nset B=3\necho %A%",
            false,
            false,
        ));
        assert_eq!(out["status"], "success", "{out}");
        assert_eq!(
            fs::read_to_string(&f).unwrap(),
            "@echo off\r\nset A=2\r\nset B=3\r\necho %A%\r\n"
        );
        file_append(f.to_str().unwrap(), "pause\n", false);
        assert!(fs::read_to_string(&f)
            .unwrap()
            .ends_with("echo %A%\r\npause\r\n"));
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn utf16_and_windows_1252_files_are_edited_in_their_own_encoding() {
        let f = tmp("utf16");
        let mut bytes = vec![0xFF, 0xFE];
        for u in "name: café\r\n".encode_utf16() {
            bytes.extend(u.to_le_bytes());
        }
        fs::write(&f, &bytes).unwrap();
        let p = f.to_str().unwrap();
        assert_eq!(
            v(&file_replace_str(p, "café", "thé", false, false))["status"],
            "success"
        );
        file_append(p, "more\n", false);
        let back = fs::read(&f).unwrap();
        assert_eq!(&back[..2], &[0xFF, 0xFE]);
        let units: Vec<u16> = back[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "name: thé\r\nmore\r\n");

        // Windows-1252: an "é" and a curly quote stay single bytes, and a
        // character the encoding lacks is refused, leaving the file as it was.
        fs::write(&f, b"caf\xe9 \x93quoted\x94\n").unwrap();
        assert_eq!(
            v(&file_replace_str(
                p,
                "caf\u{e9}",
                "bar \u{20ac}",
                false,
                false
            ))["status"],
            "success"
        );
        assert_eq!(fs::read(&f).unwrap(), b"bar \x80 \x93quoted\x94\n");
        let out = v(&file_replace_str(p, "bar", "\u{1F600}", false, false));
        assert_eq!(out["error_code"], "FILE_ENCODING_ERROR");
        assert_eq!(fs::read(&f).unwrap(), b"bar \x80 \x93quoted\x94\n");
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn a_binary_file_is_not_edited_as_text() {
        let f = tmp("binary");
        fs::write(&f, b"PK\x03\x04\x00\x00data").unwrap();
        let out = v(&file_replace_str(
            f.to_str().unwrap(),
            "data",
            "x",
            false,
            false,
        ));
        assert_eq!(out["error_code"], "FILE_NOT_TEXT");
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn a_rewrite_keeps_a_byte_order_mark() {
        let f = tmp("bom");
        fs::write(&f, b"\xef\xbb\xbfWrite-Host 'old'\r\n").unwrap();
        let out = v(&file_write(
            f.to_str().unwrap(),
            "Write-Host 'n\u{e9}w'\r\n",
            false,
        ));
        assert_eq!(out["data"]["encoding"], "utf-8-bom");
        assert_eq!(
            fs::read(&f).unwrap(),
            "\u{feff}Write-Host 'n\u{e9}w'\r\n".as_bytes()
        );
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn write_then_read_round_trips() {
        let f = tmp("rw");
        file_write(f.to_str().unwrap(), "line1\nline2\nline3", false);
        let s = file_read(f.to_str().unwrap(), None, None, None);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert!(v["data"].as_str().unwrap().contains("1: line1"));
        assert_eq!(v["metadata"]["total_lines"], 3);
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn replace_str_reports_target_not_found() {
        let f = tmp("rs");
        file_write(f.to_str().unwrap(), "hello world", false);
        let s = file_replace_str(f.to_str().unwrap(), "nonexistent", "x", false, false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "TARGET_NOT_FOUND");
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn replace_lines_out_of_bounds() {
        let f = tmp("rl");
        file_write(f.to_str().unwrap(), "a\nb\nc", false);
        let s = file_replace_lines(f.to_str().unwrap(), 10, 12, "x", false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "OUT_OF_BOUNDS");
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn replace_lines_replaces_range() {
        let f = tmp("rl2");
        file_write(f.to_str().unwrap(), "a\nb\nc\nd", false);
        file_replace_lines(f.to_str().unwrap(), 2, 3, "X\nY\nZ", false);
        let text = fs::read_to_string(&f).unwrap();
        // The source file had no trailing newline, so the rewrite must not
        // grow one (audit #128).
        assert_eq!(text, "a\nX\nY\nZ\nd");
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn replace_lines_preserves_crlf_and_trailing_newline_state() {
        // CRLF + trailing newline: both preserved (audit #128 — the old
        // join("\n") converted the whole file to LF).
        let f = tmp("crlf");
        fs::write(&f, "a\r\nb\r\nc\r\n").unwrap();
        file_replace_lines(f.to_str().unwrap(), 2, 2, "X", false);
        assert_eq!(fs::read_to_string(&f).unwrap(), "a\r\nX\r\nc\r\n");
        fs::remove_dir_all(f.parent().unwrap()).ok();

        // LF with trailing newline: preserved too.
        let f = tmp("lf-trail");
        fs::write(&f, "a\nb\n").unwrap();
        file_replace_lines(f.to_str().unwrap(), 1, 1, "X", false);
        assert_eq!(fs::read_to_string(&f).unwrap(), "X\nb\n");
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn read_with_extreme_line_numbers_does_not_wrap_or_panic() {
        // Audit #123: `end_line = -1` wrapped through `as usize` to ~2^64
        // (silently reading to EOF); `start_line = i64::MAX` overflowed the
        // window add. Both must behave sanely now.
        let f = tmp("extreme");
        file_write(f.to_str().unwrap(), "one\ntwo\nthree", false);

        // end_line < 1 is not a line number: treated as "no end given",
        // i.e. the default window from start_line.
        let s = file_read(f.to_str().unwrap(), Some(2), Some(-1), None);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["status"], "success");
        assert_eq!(v["metadata"]["start_line"], 2);
        assert_eq!(v["metadata"]["end_line"], 3);
        assert!(v["data"].as_str().unwrap().contains("2: two"));

        // A start past EOF yields an empty page, not an overflow.
        let s = file_read(f.to_str().unwrap(), Some(i64::MAX), None, None);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["status"], "success");
        assert_eq!(v["data"].as_str().unwrap(), "");
        assert_eq!(v["metadata"]["total_lines"], 3);

        let s = file_read(f.to_str().unwrap(), Some(1), Some(i64::MAX), None);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["metadata"]["end_line"], 3);

        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn append_requires_existing_file() {
        let f = tmp("ap");
        let s = file_append(f.to_str().unwrap(), "x", false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "FILE_NOT_FOUND");
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn absolute_paths_outside_home_are_rejected() {
        #[cfg(windows)]
        let p = "C:\\Windows\\System32\\drivers\\etc\\hosts";
        #[cfg(not(windows))]
        let p = "/etc/passwd";

        let s = file_read(p, None, None, None);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "PATH_OUTSIDE_HOME");
        assert_eq!(v["status"], "error");

        let s = file_write(p, "x", false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "PATH_OUTSIDE_HOME");

        let s = file_append(p, "x", false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "PATH_OUTSIDE_HOME");

        let s = file_replace_str(p, "a", "b", false, false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "PATH_OUTSIDE_HOME");

        let s = file_replace_lines(p, 1, 2, "x", false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "PATH_OUTSIDE_HOME");

        // Dry-run must reject too — authorization happens before any write.
        let s = file_write(p, "x", true);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "PATH_OUTSIDE_HOME");
    }

    #[test]
    fn empty_old_str_is_rejected_before_any_write() {
        let f = tmp("empty");
        file_write(f.to_str().unwrap(), "hello world", false);
        let s = file_replace_str(f.to_str().unwrap(), "", "X", false, false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "INVALID_ARGUMENT");
        // File must be untouched.
        assert_eq!(fs::read_to_string(&f).unwrap(), "hello world");
        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    #[test]
    fn oversized_file_is_rejected_without_reading() {
        let f = tmp("big");
        let big = "x".repeat(MAX_FILE_BYTES + 1);
        fs::write(&f, big).unwrap();

        let s = file_read(f.to_str().unwrap(), None, None, None);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "FILE_TOO_LARGE");

        let s = file_replace_str(f.to_str().unwrap(), "x", "y", false, false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "FILE_TOO_LARGE");

        let s = file_replace_lines(f.to_str().unwrap(), 1, 2, "z", false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "FILE_TOO_LARGE");

        fs::remove_dir_all(f.parent().unwrap()).ok();
    }

    /// A query searches the whole file, so a `start_line`/`end_line` sent
    /// alongside it does not apply. That was always true; it was never said,
    /// so a caller who passed both had no way to tell the range had been
    /// dropped rather than simply matching nothing.
    #[test]
    fn a_query_declares_that_it_ignored_the_line_range() {
        let dir = std::env::temp_dir().join(format!("kt-fs-range-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.txt");
        fs::write(
            &f,
            "alpha
beta
gamma
delta
",
        )
        .unwrap();

        let out = file_read(f.to_str().unwrap(), Some(1), Some(2), Some("delta"));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["status"], "success");
        assert_eq!(v["metadata"]["line_range_ignored"], serde_json::json!(true));
        // And it really did search past the range it was given.
        assert!(v["data"].as_str().unwrap().contains("delta"));

        // No range passed, no note.
        let out = file_read(f.to_str().unwrap(), None, None, Some("delta"));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["metadata"].get("line_range_ignored").is_none());

        fs::remove_dir_all(&dir).ok();
    }
}

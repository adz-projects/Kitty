//! `lean_file_read`/`write`/`append`/`replace_str`/`replace_lines` — Rust
//! port of `lean_mcp.py`'s file tools.
//!
//! Every change to a file holds `file_lock::lock` from read to write, and is
//! written back in the file's own encoding and line ending.

use crate::doc_store::{self, Extraction};
use crate::envelope::{error_response, success_response};
use crate::paths::path_within_allowed;
use crate::paths::resolve;
use serde_json::json;

const FILE_PAGE_SIZE: usize = 200;
/// The most lines one `lean_file_read` range serves, however wide the range
/// asked: a code review read `1-380` and `1727-1970` slices of 30-40 KB each,
/// 188 times, and ran out of context twice.
const FILE_RANGE_MAX: usize = 300;
/// The most bytes one `lean_file_read` range serves (the shared response
/// budget is 80 KB, which is a quarter of a small model's window).
const FILE_READ_BUDGET_BYTES: usize = 24 * 1024;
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
    // Check UTF-32LE (`FF FE 00 00`) BEFORE UTF-16LE (`FF FE`) so UTF-32 files
    // are not misidentified as UTF-16LE and corrupted on edit.
    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
    {
        return (String::from_utf8_lossy(bytes).into_owned(), "utf-32", true);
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
        Err(_) => {
            // If nearly all bytes are valid UTF-8 (< 1 bad sequence per 1000
            // bytes), treat it as lossy UTF-8 rather than silently decoding
            // the whole file as Windows-1252 mojibake (Bug #12).
            if looks_mostly_utf8(bytes) {
                (String::from_utf8_lossy(bytes).into_owned(), "utf-8", true)
            } else {
                (
                    bytes.iter().map(|&b| cp1252_decode(b)).collect(),
                    WINDOWS_1252,
                    true,
                )
            }
        }
    }
}

fn looks_mostly_utf8(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut bad = 0usize;
    let mut i = 0usize;
    let mut saw_non_ascii_valid = false;
    while i < bytes.len() {
        match std::str::from_utf8(&bytes[i..]) {
            Ok(s) => {
                if s.bytes().any(|b| b >= 0x80) {
                    saw_non_ascii_valid = true;
                }
                break;
            }
            Err(e) => {
                let ok_len = e.valid_up_to();
                if ok_len > 0 && bytes[i..i + ok_len].iter().any(|&b| b >= 0x80) {
                    saw_non_ascii_valid = true;
                }
                bad += 1;
                i += ok_len + e.error_len().unwrap_or(1);
            }
        }
    }
    saw_non_ascii_valid && bad * 1000 <= bytes.len()
}

/// Split lines strictly on `\r\n`, `\n`, or `\r` (preserving `\x0c`, U+2028,
/// U+2029, etc. inside lines — Bug #11 & #18).
fn split_text_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                out.push(text[start..i].to_string());
                i += 1;
                start = i;
            }
            b'\r' => {
                out.push(text[start..i].to_string());
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        out.push(text[start..].to_string());
    }
    out
}

/// Sniff the first few bytes of a file to detect BOM, CRLF, and NUL bytes
/// without loading the whole file into memory (fixes Bug #20 & OOM).
fn sniff_file_prefix(path: &std::path::Path) -> std::io::Result<(Vec<u8>, u64)> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let cap = (len as usize).min(8192);
    let mut buf = vec![0u8; cap];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok((buf, len))
}

/// Envelope-free plain-text read for the memorabilia ingest path
/// (`kitty_tools::extract`). Reads a text file directly by absolute path —
/// deliberately **without** `resolve`/`path_within_allowed` gating, because the
/// daemon ingests files the user themselves attached, not paths the model
/// chose. Honors the same `MAX_FILE_BYTES` cap as `file_read`.
pub fn extract_text_file(resolved: &std::path::Path) -> Result<String, String> {
    let len = std::fs::metadata(resolved)
        .map_err(|e| e.to_string())?
        .len();
    if len > MAX_FILE_BYTES as u64 {
        return Err(format!("file exceeds the {MAX_FILE_BYTES} byte read limit"));
    }
    let bytes = std::fs::read(resolved).map_err(|e| e.to_string())?;
    let (text, _encoding, _lossy) = decode_text(&bytes);
    Ok(text)
}

/// Said when a read or a search leaves part of a data file unseen: models
/// counted its records from search hits, and took a field's name for its meaning.
const DATA_FILE_HINT: &str = "This is a data file. To count, total, rank, compare or filter its \
records, load the whole file with code (execute_math_python) instead of reading or searching it \
line by line, and look at a few records first to see what each field means.";

/// JSON and delimited files, by extension: the ones Python's standard library loads.
fn is_data_file(path: &std::path::Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["json", "jsonl", "ndjson", "csv", "tsv"].contains(&&*e.to_ascii_lowercase())
    })
}

/// `message` with the data-file hint after it, when the file calls for one.
fn with_data_hint(path: &std::path::Path, message: Option<String>) -> Option<String> {
    if !is_data_file(path) {
        return message;
    }
    Some(match message {
        Some(m) if !m.is_empty() => format!("{m} {DATA_FILE_HINT}"),
        _ => DATA_FILE_HINT.to_string(),
    })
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
    let (doc, persisted) = match doc_store::ensure(&resolved, doc_store::UNIT_LINE, "", || {
        let bytes = std::fs::read(&resolved).map_err(|e| e.to_string())?;
        let (text, encoding, lossy) = decode_text(&bytes);
        let utf16 = encoding.starts_with("utf-16");
        if !utf16 && bytes.contains(&0) {
            return Err("NOT_TEXT:This is not a text file, so it cannot be read as text.".into());
        }
        // Stored raw and numbered on serve (`display_*` in `doc_store`).
        let mut extraction = Extraction::new(split_text_lines(&text), Vec::new());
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
        Ok(pair) => pair,
        Err(e) if e.starts_with("NOT_TEXT:") => {
            return error_response(
                "FILE_NOT_TEXT",
                e.trim_start_matches("NOT_TEXT:"),
                Some(&resolved.to_string_lossy()),
                Some("Word, Excel and PDF files have their own tools (lean_word_*, lean_excel_*, lean_pdf_*)."),
            )
        }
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
        let found = doc_store::search(&doc, 0..doc.units.len(), q, 0);
        let mut meta = serde_json::Map::new();
        if persisted {
            meta.insert("document_id".into(), json!(doc.document_id));
        }
        meta.insert("total_lines".into(), json!(total_lines));
        meta.insert("total_matches".into(), json!(found.total_matches));
        if let Some(next) = found.next_offset {
            meta.insert("next_offset".into(), json!(next));
        }
        meta.extend(doc.diagnostics.clone());
        if start_line.is_some() || end_line.is_some() {
            meta.insert("line_range_ignored".into(), json!(true));
            meta.insert(
                "line_range_ignored_reason".into(),
                json!("query searches the whole file; start_line/end_line apply only to an unfiltered read"),
            );
        }
        // Without a stored copy there is no document_id to read on by.
        let message = (persisted || found.items.is_empty()).then(|| found.message.clone());
        let message = with_data_hint(&resolved, message);
        return success_response(
            json!(found.items.join("\n")),
            message.as_deref(),
            found.next_offset.is_some(),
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
    let actual_end = window_end
        .min(total_lines)
        .min(start_line.saturating_add(FILE_RANGE_MAX - 1));
    if start_line > window_end {
        return error_response(
            "OUT_OF_BOUNDS",
            &format!(
                "Invalid line range {start_line}-{window_end} for file with {total_lines} lines."
            ),
            Some(&resolved.to_string_lossy()),
            Some("Ensure 1 <= start_line <= end_line."),
        );
    }

    // Numbered on serve: only the served slice pays for its `"N: "` prefixes.
    let window: Vec<String> = if start_line <= actual_end && start_line <= total_lines {
        doc_store::display_range(&doc, start_line - 1, actual_end)
    } else {
        Vec::new()
    };
    // An explicit `end_line` is not capped by count, and one minified line can
    // be megabytes, so the byte budget applies here as everywhere else.
    let fitted = doc_store::fit_to_budget(&window, FILE_READ_BUDGET_BYTES);
    let page = fitted.items;
    let served_end = if window.is_empty() {
        actual_end
    } else {
        start_line - 1 + page.len()
    };
    let has_more = served_end < total_lines;

    let range_capped = served_end < window_end.min(total_lines) && !fitted.stopped_early;
    let message = if range_capped {
        Some(format!(
            "Showing lines {start_line}-{served_end} of {total_lines}: one read serves at most \
             {FILE_RANGE_MAX} lines. To find something, search first (`query`, or \
             lean_file_search across a folder) and read the lines around the match; continue \
             with start_line {} only if you need what follows.",
            served_end + 1
        ))
    } else if fitted.stopped_early || fitted.item_capped {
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
    let message = if has_more || fitted.item_capped {
        with_data_hint(&resolved, message)
    } else {
        message
    };
    let mut meta = serde_json::Map::new();
    meta.insert("document_id".into(), json!(doc.document_id));
    meta.insert("unit".into(), json!(doc.unit));
    meta.insert("start_line".into(), json!(start_line));
    meta.insert("end_line".into(), json!(served_end));
    meta.insert("total_lines".into(), json!(total_lines));
    if has_more {
        meta.insert("has_more".into(), json!(true));
    }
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
/// that encoding cannot hold. When `with_bom` is false, omits the BOM (for
/// appending to an existing file).
fn encode_text_bom(text: &str, encoding: &str, with_bom: bool) -> Result<Vec<u8>, char> {
    let text = if with_bom {
        text.strip_prefix('\u{FEFF}').unwrap_or(text)
    } else {
        text
    };
    fn utf16(text: &str, le: bool, with_bom: bool) -> Vec<u8> {
        let mut out = if !with_bom {
            Vec::new()
        } else if le {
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
        "utf-8-bom" if with_bom => [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat(),
        "utf-16le" => utf16(text, true, with_bom),
        "utf-16be" => utf16(text, false, with_bom),
        WINDOWS_1252 => text
            .chars()
            .map(|c| cp1252_encode(c).ok_or(c))
            .collect::<Result<Vec<u8>, char>>()?,
        _ => text.as_bytes().to_vec(),
    })
}

fn encode_text(text: &str, encoding: &str) -> Result<Vec<u8>, char> {
    encode_text_bom(text, encoding, true)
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

/// Write `text` back in the file's own encoding, returning the byte count
/// written or an error envelope.
fn write_back(resolved: &std::path::Path, text: &str, encoding: &str) -> Result<usize, String> {
    let bytes = match encode_text(text, encoding) {
        Ok(b) => b,
        Err(c) => {
            return Err(error_response(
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
    doc_store::write_atomic(resolved, &bytes).map_err(|e| {
        error_response(
            "FILE_WRITE_ERROR",
            &format!("Cannot write file: {e}"),
            Some(&resolved.to_string_lossy()),
            None,
        )
    })?;
    Ok(bytes.len())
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

/// The 1-based line `offset` falls on in `text`, agreeing with
/// [`split_text_lines`] (counts `\r\n`, `\n`, and lone `\r`).
fn line_of(text: &str, offset: usize) -> usize {
    let bytes = &text.as_bytes()[..offset.min(text.len())];
    let mut lines = 1usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines += 1;
                i += 1;
            }
            b'\r' => {
                lines += 1;
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    lines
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
    // File reads are capped at MAX_FILE_BYTES (4 MB), so byte offsets fit in u32
    // and halve allocation size compared to Vec<usize>.
    let mut from: Vec<u32> = Vec::with_capacity(haystack.len());
    let mut in_space = false;
    for (i, c) in haystack.char_indices() {
        let idx = i as u32;
        if c.is_whitespace() {
            if !in_space {
                norm.push(' ');
                from.push(idx);
                in_space = true;
            }
        } else {
            let start = norm.len();
            norm.push(c);
            from.extend(std::iter::repeat_n(idx, norm.len() - start));
            in_space = false;
        }
    }
    let pos = norm.find(&want)?;
    let last = pos + want.len() - 1;
    let start = from[pos] as usize;
    let end_char = from[last] as usize;
    let end = end_char
        + haystack[end_char..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
    Some((start, end))
}

/// Detect when a model accidentally copied the `"N: "` line-number prefix from
/// `lean_file_read` output into `old_str`.
fn has_line_number_prefixes(old_str: &str) -> bool {
    let lines: Vec<&str> = old_str.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return false;
    }
    let prefixed = lines
        .iter()
        .filter(|l| {
            let t = l.trim_start();
            let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
            digits > 0 && t[digits..].starts_with(": ")
        })
        .count();
    prefixed == lines.len() && (lines.len() >= 2 || lines[0].trim_start().contains(": "))
}

/// What to tell a model whose `old_str` matched nothing.
fn target_not_found_hint(text: &str, old_str: &str) -> String {
    if has_line_number_prefixes(old_str) {
        let stripped: String = old_str
            .lines()
            .map(|l| {
                let t = l.trim_start();
                let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
                if digits > 0 && t[digits..].starts_with(": ") {
                    &t[digits + 2..]
                } else {
                    l
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        if text.contains(&*with_file_eol(&stripped, text.contains("\r\n"))) {
            return "Remove the 'N: ' line-number prefixes copied from lean_file_read — \
                    old_str must contain only the raw file lines."
                .to_string();
        }
    }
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
    let hint = match extra_hint {
        Some(e) => match crate::envelope::similar_names_hint(resolved) {
            Some(s) => Some(format!("{s} {e}")),
            None => Some(e.to_string()),
        },
        None => None,
    };
    error_response(
        "FILE_NOT_FOUND",
        "Path does not exist",
        Some(&resolved.to_string_lossy()),
        hint.as_deref(),
    )
}

/// The encoding an existing file is written back in by `lean_file_write`:
/// stats size BEFORE reading (fixes OOM on huge files), sniffs the prefix
/// first for BOM/ASCII, and only reads/decodes the full file for non-ASCII
/// BOM-less files.
fn encoding_and_rewrite_note(
    resolved: &std::path::Path,
    content: &str,
) -> (&'static str, Option<String>) {
    let Ok((prefix, len)) = sniff_file_prefix(resolved) else {
        return ("utf-8", None);
    };
    if len == 0 || len > MAX_FILE_BYTES as u64 {
        return ("utf-8", None);
    }
    if prefix.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let note = (len <= 2 * 1024 * 1024)
            .then(|| std::fs::read(resolved).ok())
            .flatten()
            .and_then(|raw| rewrite_note_from_bytes(&raw, content));
        return ("utf-8-bom", note);
    }
    if prefix.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
        || prefix.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
    {
        return ("utf-8", None);
    }
    if prefix.starts_with(&[0xFF, 0xFE]) {
        return ("utf-16le", None);
    }
    if prefix.starts_with(&[0xFE, 0xFF]) {
        return ("utf-16be", None);
    }
    if prefix.len() as u64 == len && prefix.is_ascii() {
        return ("utf-8", rewrite_note_from_bytes(&prefix, content));
    }
    let Ok(bytes) = std::fs::read(resolved) else {
        return ("utf-8", None);
    };
    let note = (bytes.len() <= 2 * 1024 * 1024)
        .then(|| rewrite_note_from_bytes(&bytes, content))
        .flatten();
    let (_, encoding, lossy) = decode_text(&bytes);
    let usable = match encoding {
        WINDOWS_1252 => !bytes.contains(&0) && encode_text(content, WINDOWS_1252).is_ok(),
        "utf-8-bom" | "utf-16le" | "utf-16be" => !lossy,
        _ => false,
    };
    (if usable { encoding } else { "utf-8" }, note)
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
    let (encoding, rewrite) = encoding_and_rewrite_note(&resolved, content);
    // Same-dir temp + rename (no fsync): a reader never sees a torn file,
    // without paying the scratchpad's durability cost on every save.
    let bytes_written = match write_back(&resolved, content, encoding) {
        Ok(n) => n,
        Err(err) => return err,
    };
    let mut data = json!({"path": resolved.to_string_lossy(), "bytes": bytes_written});
    if encoding != "utf-8" {
        data["encoding"] = json!(encoding);
    }
    // `content.len()` is O(1); the previous `split_whitespace().count()` paid
    // a full extra scan over the just-written bytes for a cosmetic field.
    // A message only when there is something to act on: a working file in
    // outputs/, or a rewrite the replace tools would have done cheaply. The
    // "save as you go" line every save used to carry reached a model that was
    // already saving; the checkpoint states what is saved instead.
    let note = working_file_in_outputs(&resolved)
        .map(str::to_string)
        .or(rewrite)
        .map(|note| format!("File saved. {note}"));
    success_response(data, note.as_deref(), false, None)
}

/// A note when a write resends a file that was mostly there already: the
/// whole text costs output tokens, the slowest part of a turn, and in the
/// A/B benchmark 38-50% of everything models wrote went to rewriting a file
/// they had written before — usually a script resent whole to fix one line.
fn rewrite_note_from_bytes(raw: &[u8], content: &str) -> Option<String> {
    const MIN_LINES: usize = 30;
    // Skip binary/UTF-16 files here rather than miscounting UTF-8-lossy bytes.
    if raw.starts_with(&[0xFF, 0xFE]) || raw.starts_with(&[0xFE, 0xFF]) || raw.contains(&0) {
        return None;
    }
    let old = std::str::from_utf8(raw).ok()?;
    let old = old.strip_prefix('\u{FEFF}').unwrap_or(old);
    let mut old_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut old_total = 0usize;
    for l in old
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
    {
        *old_counts.entry(l).or_insert(0) += 1;
        old_total += 1;
    }
    let new_lines: Vec<&str> = content
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if new_lines.len() < MIN_LINES || old_total < MIN_LINES {
        return None;
    }
    let mut kept = 0usize;
    for l in &new_lines {
        if let Some(c) = old_counts.get_mut(l) {
            if *c > 0 {
                *c -= 1;
                kept += 1;
            }
        }
    }
    let changed = new_lines.len() - kept;
    (kept * 10 >= new_lines.len() * 7).then(|| {
        format!(
            "This rewrote all {} lines to change about {changed}. To fix part of a file, \
             use lean_file_replace_str or lean_file_replace_lines: they send only the \
             change, which is much faster.",
            new_lines.len()
        )
    })
}

#[cfg(test)]
fn rewrite_note(path: &std::path::Path, content: &str) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    rewrite_note_from_bytes(&raw, content)
}

/// A note when a working file — a script, a probe or test file — was saved
/// in an `outputs/` folder, which Kitty shows the user as the chat's
/// deliverables. In the A/B benchmark models put their build scripts there
/// although the system prompt said not to; the tool result is where they look.
fn working_file_in_outputs(path: &std::path::Path) -> Option<&'static str> {
    let in_outputs = path
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n.eq_ignore_ascii_case("outputs"));
    if !in_outputs {
        return None;
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    let script = matches!(
        ext.as_str(),
        "ps1" | "psm1" | "py" | "bat" | "cmd" | "sh" | "vbs" | "js" | "log" | "tmp"
    );
    let scratch = ["_", "test_", "tmp", "temp_", "debug"]
        .iter()
        .any(|w| stem.starts_with(w))
        || ["probe", "scratch"].iter().any(|w| stem.contains(w));
    (script || scratch).then_some(
        "This is in outputs/, which the user sees as the finished deliverables. Unless the user \
         asked for this file, save working files like it in work/ instead, and remove this copy \
         when you are done with it.",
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
    let Some(_len) = stat_len(&resolved) else {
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
    // Sniff the prefix first so appends stay O(append size), handle >4 MB
    // UTF-16/UTF-8-BOM files (Bug #20), detect CRLF, and refuse binary files.
    let (encoding, crlf) = match sniff_file_prefix(&resolved) {
        Ok((prefix, file_len)) => {
            if prefix.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
                || prefix.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
            {
                return error_response(
                    "FILE_ENCODING_ERROR",
                    "UTF-32 files cannot be appended to safely.",
                    Some(&resolved.to_string_lossy()),
                    None,
                );
            }
            if prefix.starts_with(&[0xFF, 0xFE]) {
                let crlf = prefix[2..]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect::<Vec<_>>()
                    .windows(2)
                    .any(|w| w == [b'\r' as u16, b'\n' as u16]);
                ("utf-16le", crlf)
            } else if prefix.starts_with(&[0xFE, 0xFF]) {
                let crlf = prefix[2..]
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect::<Vec<_>>()
                    .windows(2)
                    .any(|w| w == [b'\r' as u16, b'\n' as u16]);
                ("utf-16be", crlf)
            } else if prefix.contains(&0) {
                return error_response(
                    "FILE_NOT_TEXT",
                    "This is not a text file, so text cannot be appended to it.",
                    Some(&resolved.to_string_lossy()),
                    Some("Word, Excel and PDF files have their own tools (lean_word_*, lean_excel_*, lean_pdf_*)."),
                );
            } else if prefix.starts_with(&[0xEF, 0xBB, 0xBF]) {
                ("utf-8-bom", prefix.windows(2).any(|w| w == b"\r\n"))
            } else if file_len <= MAX_FILE_BYTES as u64
                && (!prefix.is_ascii() || file_len > prefix.len() as u64)
            {
                match read_for_edit(&resolved) {
                    Ok(t) => (t.encoding, t.crlf),
                    Err(e) => return e,
                }
            } else {
                ("utf-8", prefix.windows(2).any(|w| w == b"\r\n"))
            }
        }
        Err(e) => {
            return error_response(
                "FILE_READ_ERROR",
                &format!("Cannot read file: {e}"),
                Some(&resolved.to_string_lossy()),
                None,
            )
        }
    };
    let content = with_file_eol(content, crlf);
    let bytes = match encode_text_bom(&content, encoding, false) {
        Ok(b) => b,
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
        None,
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
    let text = file.text.as_str();
    // Try exact `old_str` first before adapting LF -> CRLF, so LF lines inside
    // a mixed-EOL file match cleanly instead of causing an infinite retry loop
    // (Bug #19).
    let exact_starts: Vec<usize> = text.match_indices(old_str).map(|(i, _)| i).collect();
    let (old, use_crlf_new, starts) = if !exact_starts.is_empty() {
        let matched_crlf = if old_str.contains('\n') {
            old_str.contains("\r\n")
        } else {
            file.crlf
        };
        (
            std::borrow::Cow::Borrowed(old_str),
            matched_crlf,
            exact_starts,
        )
    } else {
        let adapted = with_file_eol(old_str, file.crlf);
        let adapted_starts: Vec<usize> = text
            .match_indices(adapted.as_ref())
            .map(|(i, _)| i)
            .collect();
        (adapted, file.crlf, adapted_starts)
    };
    let new = with_file_eol(new_str, use_crlf_new);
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
    if old.as_ref() == new.as_ref() {
        return success_response(
            json!({
                "path": resolved.to_string_lossy(),
                "replacements_made": 0,
                "new_total_lines": split_text_lines(text).len(),
                "changed_lines": "",
            }),
            Some("No change needed: old_str and new_str are identical."),
            false,
            None,
        );
    }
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
    // Overflow-checked output size cap so `replace_all: true` cannot OOM the
    // server (or crash Android in-process).
    let removed_total = old.len().saturating_mul(occurrences);
    let added_total = new.len().checked_mul(occurrences);
    let out_cap = added_total
        .and_then(|a| (text.len().saturating_sub(removed_total)).checked_add(a))
        .unwrap_or(usize::MAX);
    if out_cap > MAX_FILE_BYTES.saturating_mul(2) {
        return error_response(
            "FILE_TOO_LARGE",
            &format!(
                "Replacement would grow the file past the {} byte limit ({occurrences} matches).",
                MAX_FILE_BYTES * 2
            ),
            Some(&resolved.to_string_lossy()),
            Some("Narrow old_str or replace a smaller section."),
        );
    }
    let mut updated = String::with_capacity(out_cap);
    let mut landed: Vec<usize> = Vec::with_capacity(occurrences);
    let mut rest = 0;
    for &s in &starts {
        updated.push_str(&text[rest..s]);
        landed.push(updated.len());
        updated.push_str(&new);
        rest = s + old.len();
    }
    updated.push_str(&text[rest..]);
    if let Err(err) = write_back(&resolved, &updated, file.encoding) {
        return err;
    }
    // Lines the replacement covers; a trailing line break ends its last line
    // rather than starting another.
    let span = split_text_lines(new.trim_end_matches(['\r', '\n']))
        .len()
        .saturating_sub(1);
    let ranges: Vec<(usize, usize)> = landed
        .iter()
        .map(|&at| {
            let first = line_of(&updated, at);
            (first, first + span)
        })
        .collect();
    let lines = split_text_lines(&updated);
    success_response(
        json!({
            "path": resolved.to_string_lossy(),
            "replacements_made": occurrences,
            "new_total_lines": lines.len(),
            "changed_lines": changed_lines(&lines, &ranges),
        }),
        // `replacements_made` and `changed_lines` say it all; the message
        // that repeated them on every edit is gone.
        None,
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
    let mut lines = split_text_lines(text);
    let total_lines = lines.len() as i64;

    if total_lines == 0 {
        return error_response(
            "OUT_OF_BOUNDS",
            "The file is empty (0 lines).",
            Some(&resolved.to_string_lossy()),
            Some("Use lean_file_write to write into an empty file."),
        );
    }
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
        split_text_lines(new_content)
    };
    let removed = actual_end - start_idx + 1;
    lines.splice(start_idx - 1..actual_end, new_lines.iter().cloned());

    // Preserve the file's own EOL style and trailing-newline state (including
    // lone `\r` files).
    let eol = if file.crlf {
        "\r\n"
    } else if text.contains('\r') && !text.contains('\n') {
        "\r"
    } else {
        "\n"
    };
    let had_trailing_newline = text.ends_with('\n') || text.ends_with('\r');
    let mut out = lines.join(eol);
    if had_trailing_newline && !lines.is_empty() {
        out.push_str(eol);
    }
    if let Err(err) = write_back(&resolved, &out, file.encoding) {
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
        // Said only when the edit moved the lines after it, which is when a
        // following line edit needs the new numbers.
        (removed != new_lines.len())
            .then_some("The lines after this edit have moved: use the numbers in changed_lines."),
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

    /// A data file read or searched in part says to load it with code; one
    /// shown whole, and any other kind of file, does not.
    #[test]
    fn a_partly_seen_data_file_says_to_use_code() {
        let hinted = |r: &str| {
            let r = v(r);
            assert_eq!(r["status"], "success", "{r}");
            r["message"]
                .as_str()
                .unwrap_or("")
                .contains("execute_math_python")
        };
        let dir = tmp("data-hint").parent().unwrap().to_path_buf();
        let rows: String = (0..2_000).map(|i| format!("{i},winner_{i}\n")).collect();
        for (name, expected) in [("log.csv", true), ("log.JSON", true), ("log.txt", false)] {
            let f = dir.join(name);
            fs::write(&f, &rows).unwrap();
            let p = f.to_string_lossy();
            assert_eq!(hinted(&file_read(&p, None, None, None)), expected, "{name}");
            assert_eq!(
                hinted(&file_read(&p, None, None, Some("winner_7"))),
                expected,
                "{name}"
            );
        }
        let small = dir.join("small.json");
        fs::write(&small, "{\"a\": 1}\n").unwrap();
        assert!(!hinted(&file_read(
            &small.to_string_lossy(),
            None,
            None,
            None
        )));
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

#[cfg(test)]
mod working_file_tests {
    use super::{rewrite_note, working_file_in_outputs};

    #[test]
    fn a_mostly_unchanged_rewrite_gets_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build.py");
        let old: String = (0..60).map(|i| format!("line_{i} = {i}\n")).collect();
        std::fs::write(&path, &old).unwrap();
        let fixed = old.replace("line_7 = 7", "line_7 = 8");
        let note = rewrite_note(&path, &fixed).expect("a note");
        assert!(
            note.contains("all 60 lines") && note.contains("about 1"),
            "{note}"
        );
        let fresh: String = (0..60).map(|i| format!("other_{i}\n")).collect();
        assert!(rewrite_note(&path, &fresh).is_none());
        assert!(rewrite_note(&dir.path().join("new.py"), &fixed).is_none());
        std::fs::write(&path, "short\n").unwrap();
        assert!(rewrite_note(&path, "short\nlonger\n").is_none());
    }
    use std::path::Path;

    #[test]
    fn scripts_and_probes_in_outputs_get_a_note() {
        for p in [
            "C:/chat/outputs/build_report.ps1",
            "C:/chat/outputs/_probe.docx",
            "C:/chat/outputs/test_probe2.docx",
            "/chat/outputs/make.py",
        ] {
            assert!(working_file_in_outputs(Path::new(p)).is_some(), "{p}");
        }
        for p in [
            "C:/chat/outputs/Quarterly Report.docx",
            "C:/chat/outputs/summary.md",
            "C:/chat/outputs/latest_figures.xlsx",
            "C:/chat/work/build_report.ps1",
            "C:/chat/build.py",
        ] {
            assert!(working_file_in_outputs(Path::new(p)).is_none(), "{p}");
        }
    }
}

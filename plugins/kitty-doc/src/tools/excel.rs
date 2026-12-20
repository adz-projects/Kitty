//! Excel read tools — Rust port of `kitty_docs_web.py`'s `lean_excel_inspect`
//! and `lean_excel_read_rows`.
//!
//! The write tool (`lean_excel_write_rows`) is deliberately NOT ported: per
//! the plan, spreadsheet *writing* goes through the existing `lean_file_*`
//! CSV tools instead of reintroducing a lossy xlsx writer into this small
//! frozen binary. Everything a caller could do with the write tool — create
//! or extend a spreadsheet the model can hand off — it can do by writing a
//! `.csv` and opening it in Excel.
//!
//! Reading is `calamine` (read-only, pure Rust), replacing openpyxl. Tool
//! names, JSON envelope, error codes and the row-cap pagination contract are
//! kept byte-identical to the Python original. One broader-than-openpyxl
//! behavior: calamine also reads `.xls`/`.ods`, which openpyxl couldn't — the
//! envelope is unchanged regardless of format.

use std::path::Path;

use calamine::{open_workbook_auto, Data, Range, Reader};
use serde_json::{json, Value};

use crate::envelope::{error_response, success_response};
use crate::paths::{path_within_allowed, resolve};
use crate::query_filter::filter_indices;

/// Same default as the Python plugin's `EXCEL_MAX_ROWS_DEFAULT` — rows beyond
/// this per page are exposed via `next_offset`, never dumped unbounded.
pub const EXCEL_MAX_ROWS_DEFAULT: usize = 500;

/// Hard cap on the workbook file size, checked before calamine parses it
/// (audit #119): calamine materializes the used range in memory, so a giant
/// (or zip-bombed) workbook must be rejected at the door rather than
/// discovered by the OOM killer. Same pattern as `fs.rs`'s `MAX_FILE_BYTES`.
const EXCEL_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Cap on rows scanned by the query path (audit #119): that path serializes
/// every surviving row to a JSON string for the keyword filter, so an
/// unbounded scan accumulates the whole sheet as strings. Past the cap the
/// scan stops and the response is marked truncated.
const EXCEL_MAX_QUERY_SCAN_ROWS: usize = 100_000;

/// Single-stat existence + size probe: one `metadata()` answers "does it
/// exist" and "is it over the cap" together instead of `exists()` plus a
/// second stat.
fn stat_len(resolved: &Path) -> Option<u64> {
    std::fs::metadata(resolved).map(|m| m.len()).ok()
}

fn too_large(resolved: &Path) -> String {
    error_response(
        "XLSX_TOO_LARGE",
        &format!(
            "File is larger than the {} byte read limit",
            EXCEL_MAX_FILE_BYTES
        ),
        Some(&resolved.to_string_lossy()),
        Some("Split the workbook, or export the needed sheet/range to CSV and use lean_file_read."),
    )
}

/// Home boundary shared by both Excel tools — defense-in-depth before any
/// filesystem access (the daemon is the primary gate).
fn outside_home(resolved: &Path) -> Option<String> {
    if path_within_allowed(resolved) {
        None
    } else {
        Some(error_response(
            "PATH_OUTSIDE_HOME",
            "Path is outside the directories this session may access",
            Some(&resolved.to_string_lossy()),
            Some(&crate::paths::allowed_roots_hint()),
        ))
    }
}

fn open(path: &Path) -> Result<calamine::Sheets<std::io::BufReader<std::fs::File>>, String> {
    open_workbook_auto(path).map_err(|e| e.to_string())
}

/// An integer-valued float is emitted as a JSON integer — openpyxl returns
/// Python `int` for an integral cell, so `1` must serialize as `1`, not `1.0`.
fn float_to_value(f: f64) -> Value {
    if f.fract() == 0.0 && f.is_finite() && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
        json!(f as i64)
    } else {
        json!(f)
    }
}

fn float_to_display(f: f64) -> String {
    if f.fract() == 0.0 && f.is_finite() && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
        (f as i64).to_string()
    } else {
        f.to_string()
    }
}

/// Renders a cell as the JSON value openpyxl's raw value would serialize to.
fn data_to_value(d: &Data) -> Value {
    match d {
        Data::Int(i) => json!(i),
        Data::Float(f) => float_to_value(*f),
        Data::String(s) => json!(s),
        Data::Bool(b) => json!(b),
        Data::DateTime(dt) => dt
            .as_datetime()
            .map(|ndt| json!(ndt.format("%Y-%m-%d %H:%M:%S").to_string()))
            .unwrap_or(Value::Null),
        Data::DateTimeIso(s) => json!(s),
        Data::DurationIso(s) => json!(s),
        Data::Error(_) => Value::Null,
        Data::Empty => Value::Null,
    }
}

/// Renders a cell the way Python's `str(cell)` would for a header row — None
/// for an empty cell (so the caller substitutes `col_{n}`), otherwise the
/// display string. Bool matches Python's `True`/`False` capitalization.
fn display_data(d: &Data) -> Option<String> {
    match d {
        Data::Empty => None,
        Data::String(s) => Some(s.clone()),
        Data::Int(i) => Some(i.to_string()),
        Data::Float(f) => Some(float_to_display(*f)),
        Data::Bool(b) => Some(if *b {
            "True".to_string()
        } else {
            "False".to_string()
        }),
        Data::DateTime(dt) => dt
            .as_datetime()
            .map(|ndt| ndt.format("%Y-%m-%d %H:%M:%S").to_string()),
        Data::DateTimeIso(s) => Some(s.clone()),
        Data::DurationIso(s) => Some(s.clone()),
        Data::Error(_) => Some(String::new()),
    }
}

fn col_letter(n: u32) -> String {
    let mut s = String::new();
    let mut n = n;
    while n > 0 {
        let rem = (n - 1) % 26;
        s.insert(0, (b'A' + rem as u8) as char);
        n = (n - 1) / 26;
    }
    s
}

fn col_letter_to_num(s: &str) -> Option<u32> {
    let mut col: u64 = 0;
    for c in s.chars() {
        let c = c.to_ascii_uppercase();
        if !c.is_ascii_alphabetic() {
            return None;
        }
        // Checked arithmetic, bailing as soon as the value can no longer fit
        // the `u32` this returns (audit #129): a long letter run (~14+
        // letters) used to overflow the `u64` accumulator mid-loop and
        // silently wrap to a wrong column.
        col = col
            .checked_mul(26)?
            .checked_add(((c as u8) - b'A' + 1) as u64)?;
        if col > u32::MAX as u64 {
            return None;
        }
    }
    Some(col as u32)
}

/// Parses `openpyxl.utils.cell.range_boundaries`-style input ("A1:C3", or a
/// single "B2") into 1-based inclusive `(min_col, min_row, max_col, max_row)`.
fn parse_range_boundaries(s: &str) -> Option<(u32, u32, u32, u32)> {
    let (a, b) = match s.split_once(':') {
        Some((l, r)) => (l.trim(), r.trim()),
        None => (s.trim(), s.trim()),
    };
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let ca = parse_cell(a)?;
    let cb = parse_cell(b)?;
    Some((
        ca.1.min(cb.1),
        ca.0.min(cb.0),
        ca.1.max(cb.1),
        ca.0.max(cb.0),
    ))
}

/// Parses "A1" into `(row, col)` (1-based).
fn parse_cell(s: &str) -> Option<(u32, u32)> {
    let letters: String = s.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    if letters.is_empty() {
        return None;
    }
    let digits: &str = &s[letters.len()..];
    if digits.is_empty() {
        return None;
    }
    let row: u32 = digits.parse().ok()?;
    let col = col_letter_to_num(&letters)?;
    Some((row, col))
}

pub fn excel_inspect(path: &str) -> String {
    let resolved = resolve(path);
    if let Some(err) = outside_home(&resolved) {
        return err;
    }
    let len = match stat_len(&resolved) {
        Some(len) => len,
        None => {
            return error_response(
                "XLSX_NOT_FOUND",
                "Spreadsheet does not exist",
                Some(&resolved.to_string_lossy()),
                None,
            );
        }
    };
    if len > EXCEL_MAX_FILE_BYTES {
        return too_large(&resolved);
    }

    let mut wb = match open(&resolved) {
        Ok(wb) => wb,
        Err(e) => {
            return error_response(
                "XLSX_CORRUPT",
                &format!("Cannot open workbook: {e}"),
                Some(&resolved.to_string_lossy()),
                None,
            );
        }
    };

    let sheet_names = wb.sheet_names();
    if sheet_names.is_empty() {
        return success_response(
            json!({
                "sheet_names": [],
                "active_sheet": Value::Null,
                "headers": [],
                "dimensions": Value::Null,
                "max_rows": 0,
                "max_cols": 0,
            }),
            None,
            false,
            None,
        );
    }

    let active = sheet_names[0].clone();
    let headers: Value = match wb.worksheet_range_at(0) {
        Some(Ok(range)) => {
            let first_row = range.rows().next();
            json!(first_row
                .map(|r| {
                    let mut v: Vec<String> = Vec::new();
                    for (i, c) in r.iter().enumerate() {
                        v.push(display_data(c).unwrap_or_else(|| format!("col_{}", i + 1)));
                    }
                    v
                })
                .unwrap_or_default())
        }
        _ => json!([]),
    };

    let (dimensions, max_rows, max_cols) = match wb.worksheet_range_at(0) {
        Some(Ok(range)) => {
            if range.is_empty() {
                ("A1:A1".to_string(), 0, 0)
            } else {
                // calamine coordinates are 0-based (row, col); openpyxl's
                // `ws.dimensions`/`max_row`/`max_column` are 1-based letters.
                let start = range.start().unwrap_or((0, 0));
                let end = range.end().unwrap_or((0, 0));
                let start_cell = format!("{}{}", col_letter(start.1 + 1), start.0 + 1);
                let end_cell = format!("{}{}", col_letter(end.1 + 1), end.0 + 1);
                let dim = format!("{start_cell}:{end_cell}");
                (dim, end.0 as u64 + 1, end.1 as u64 + 1)
            }
        }
        _ => ("A1:A1".to_string(), 0, 0),
    };

    // Which sheet `headers` and the sizes describe: needed only when there
    // is more than one, since with one it is `sheet_names[0]` again.
    let active = (sheet_names.len() > 1).then_some(active);
    let mut data = json!({
        "sheet_names": sheet_names,
        "headers": headers,
        "dimensions": dimensions,
        "max_rows": max_rows,
        "max_cols": max_cols,
    });
    if let Some(active) = active {
        data["active_sheet"] = json!(active);
    }
    success_response(data, None, false, None)
}

/// Cell → plain text for the envelope-free extractor. Empty cells become the
/// empty string; strings pass through verbatim; everything else renders via the
/// same `data_to_value` used by the JSON path, so numbers/bools/dates match.
fn cell_text(d: &Data) -> String {
    match d {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        other => data_to_value(other).to_string(),
    }
}

/// Envelope-free plain-text extraction for the memorabilia ingest path
/// (`kitty_tools::extract`): every sheet, every used row, cells tab-joined,
/// each sheet prefixed by a header line. Takes an absolute path directly (no
/// path-allow gating). Honors the same `EXCEL_MAX_FILE_BYTES` cap.
pub fn extract_excel_text(resolved: &Path) -> Result<String, String> {
    if let Some(len) = stat_len(resolved) {
        if len > EXCEL_MAX_FILE_BYTES {
            return Err(format!(
                "spreadsheet exceeds the {EXCEL_MAX_FILE_BYTES} byte read limit"
            ));
        }
    }
    let mut wb = open(resolved)?;
    let names = wb.sheet_names().to_vec();
    let mut out = String::new();
    for (idx, name) in names.iter().enumerate() {
        let range: Range<Data> = match wb.worksheet_range_at(idx) {
            Some(Ok(r)) => r,
            _ => continue,
        };
        if range.is_empty() {
            continue;
        }
        out.push_str(&format!("--- Sheet: {name} ---\n"));
        for row in range.rows() {
            let cells: Vec<String> = row.iter().map(cell_text).collect();
            out.push_str(&cells.join("\t"));
            out.push('\n');
        }
        out.push('\n');
    }
    Ok(out)
}

/// A cell as a reader sees it: integral numbers without `.0`, dates without a
/// midnight time, booleans as TRUE/FALSE, errors as `#ERROR`.
fn cell_display(d: &Data) -> String {
    match d {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => float_to_display(*f),
        Data::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Data::DateTime(dt) => dt
            .as_datetime()
            .map(|ndt| {
                if ndt.format("%H:%M:%S").to_string() == "00:00:00" {
                    ndt.format("%Y-%m-%d").to_string()
                } else {
                    ndt.format("%Y-%m-%d %H:%M").to_string()
                }
            })
            .unwrap_or_default(),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(_) => "#ERROR".to_string(),
    }
}

/// A sheet's name and its rows of cell text.
pub type SheetRows = (String, Vec<Vec<String>>);

/// Every non-empty sheet as `(name, rows of cell text)`, with empty trailing
/// rows and columns trimmed. Additive, for Bacon's importer (sheets as
/// tables). Honors the same file-size cap as the tools.
pub fn extract_excel_sheets(resolved: &Path) -> Result<Vec<SheetRows>, String> {
    if let Some(len) = stat_len(resolved) {
        if len > EXCEL_MAX_FILE_BYTES {
            return Err(format!(
                "spreadsheet exceeds the {EXCEL_MAX_FILE_BYTES} byte read limit"
            ));
        }
    }
    let mut wb = open(resolved)?;
    let names = wb.sheet_names().to_vec();
    let mut out = Vec::new();
    for (idx, name) in names.iter().enumerate() {
        let range: Range<Data> = match wb.worksheet_range_at(idx) {
            Some(Ok(r)) => r,
            _ => continue,
        };
        let mut rows: Vec<Vec<String>> = range
            .rows()
            .map(|row| {
                let mut cells: Vec<String> = row.iter().map(cell_display).collect();
                while cells.last().is_some_and(|c| c.trim().is_empty()) {
                    cells.pop();
                }
                cells
            })
            .collect();
        while rows.last().is_some_and(|r| r.is_empty()) {
            rows.pop();
        }
        while rows.first().is_some_and(|r| r.is_empty()) {
            rows.remove(0);
        }
        if !rows.is_empty() {
            out.push((name.clone(), rows));
        }
    }
    Ok(out)
}

/// `output_format` is `"json"` (default) or `"csv"`.
pub fn excel_read_rows(
    path: &str,
    sheet: Option<&str>,
    range_box: Option<&str>,
    output_format: &str,
    query: Option<&str>,
    offset: usize,
) -> String {
    let resolved = resolve(path);
    if let Some(err) = outside_home(&resolved) {
        return err;
    }
    let len = match stat_len(&resolved) {
        Some(len) => len,
        None => {
            return error_response(
                "XLSX_NOT_FOUND",
                "Spreadsheet does not exist",
                Some(&resolved.to_string_lossy()),
                None,
            );
        }
    };
    if len > EXCEL_MAX_FILE_BYTES {
        return too_large(&resolved);
    }

    let mut wb = match open(&resolved) {
        Ok(wb) => wb,
        Err(e) => {
            return error_response(
                "XLSX_CORRUPT",
                &format!("Cannot open workbook: {e}"),
                Some(&resolved.to_string_lossy()),
                None,
            );
        }
    };

    let sheet_names = wb.sheet_names();
    let ws_name = sheet.unwrap_or("").to_string();
    let idx = if ws_name.is_empty() {
        if sheet_names.is_empty() {
            return success_response(json!([]), None, false, None);
        }
        0
    } else {
        match sheet_names.iter().position(|n| n == &ws_name) {
            Some(i) => i,
            None => {
                return error_response(
                    "XLSX_BAD_SHEET",
                    &format!("Sheet '{ws_name}' not found"),
                    Some(&resolved.to_string_lossy()),
                    None,
                );
            }
        }
    };

    // The range-box column/row window (1-based inclusive), optional.
    let window: Option<(u32, u32, u32, u32)> = match range_box {
        Some(rb) if !rb.trim().is_empty() => match parse_range_boundaries(rb) {
            Some(w) => Some(w),
            None => {
                return error_response(
                    "XLSX_BAD_RANGE",
                    &format!("Invalid range '{rb}'"),
                    Some(&resolved.to_string_lossy()),
                    None,
                );
            }
        },
        _ => None,
    };

    let range: Range<Data> = match wb.worksheet_range_at(idx) {
        Some(Ok(r)) => r,
        _ => {
            return error_response(
                "XLSX_CORRUPT",
                "Cannot read worksheet cells",
                Some(&resolved.to_string_lossy()),
                None,
            );
        }
    };
    // calamine trims to the used box; each `rows()` row is padded to the box
    // width (matching openpyxl's `iter_rows(values_only=True)` reaching
    // `ws.max_column`). Coordinates below are translated from calamine's
    // 0-based (row,col) to 1-based sheet rows/cols via the range start.
    let range_start = range.start().unwrap_or((0, 0));
    let range_end = range.end().unwrap_or(range_start);
    let surviving_rows = surviving_row_count(range_start, range_end, window);

    if surviving_rows == 0 {
        return success_response(json!([]), None, false, None);
    }

    // Query path: keyword-search every surviving data row, but only
    // JSON-build the matched page — a million-row sheet is scanned as
    // strings without ever holding the whole sheet as Value objects. The
    // scan itself is capped at EXCEL_MAX_QUERY_SCAN_ROWS (audit #119):
    // beyond that the accumulated strings are the memory problem, and the
    // response says so via the truncated flag + metadata note.
    if let Some(q) = query.filter(|q| !q.trim().is_empty()) {
        // Score plain-text haystacks, output JSON objects: the previous code
        // serialized every scanned row to a JSON string for the keyword
        // filter and then parsed the matched page back into `Value`s — two
        // serde passes over rows that are never returned. Only the matched
        // page is cloned into `Value`s now.
        let mut headers: Vec<String> = Vec::new();
        let mut haystacks: Vec<String> = Vec::new();
        let mut objects: Vec<Value> = Vec::new();
        let mut survivor = 0usize;
        let mut scan_capped = false;
        for (row_idx, row) in range.rows().enumerate() {
            if survivor >= EXCEL_MAX_QUERY_SCAN_ROWS {
                scan_capped = true;
                break;
            }
            if let Some(clipped) = clip_row(row, range_start, row_idx, window) {
                if survivor == 0 {
                    headers = build_headers(&clipped);
                } else {
                    haystacks.push(row_haystack(&clipped, &headers));
                    objects.push(row_to_obj(&clipped, &headers));
                }
                survivor += 1;
            }
        }
        let (idx, truncated, total_matches, next_offset, no_match) =
            filter_indices(&haystacks, q, 50, offset);
        let page: Vec<Value> = idx
            .into_iter()
            .filter_map(|i| objects.get(i).cloned())
            .collect();
        let message =
            no_match.then(|| format!("No direct matches for query '{q}'. Showing top section."));
        let mut meta = serde_json::Map::new();
        meta.insert("filtered_by_query".into(), json!(q));
        meta.insert("total_matches".into(), json!(total_matches));
        meta.insert("offset".into(), json!(offset));
        if let Some(next) = next_offset {
            meta.insert("next_offset".into(), json!(next));
        }
        if scan_capped {
            meta.insert(
                "scan_capped_at_row".into(),
                json!(EXCEL_MAX_QUERY_SCAN_ROWS),
            );
        }
        let data = if output_format == "csv" {
            json!(page_csv(&headers, &page))
        } else {
            json!(page)
        };
        return success_response(
            data,
            message.as_deref(),
            truncated || scan_capped,
            Some(Value::Object(meta)),
        );
    }

    // No-query path: materialize only the header row and the page window,
    // not the whole sheet — reading row 1 of a million-row sheet no longer
    // clones every row before slicing.
    let limit = EXCEL_MAX_ROWS_DEFAULT;
    let mut header_row: Option<Vec<Data>> = None;
    let mut page_raw: Vec<Vec<Data>> = Vec::new();
    let page_start = 1 + offset; // survivor position of the first page row
    let page_end = 1 + offset + limit; // (exclusive)
    let mut survivor = 0usize;
    'rows: for (row_idx, row) in range.rows().enumerate() {
        if let Some(clipped) = clip_row(row, range_start, row_idx, window) {
            if survivor == 0 {
                header_row = Some(clipped);
            } else if survivor >= page_start && survivor < page_end {
                page_raw.push(clipped);
                if page_raw.len() == limit {
                    break 'rows;
                }
            }
            survivor += 1;
        }
    }

    // Headers from the first row; empty header cells become `col_{n}`.
    let headers = build_headers(header_row.as_deref().unwrap_or_default());

    let page: Vec<Value> = page_raw
        .iter()
        .map(|row| row_to_obj(row, &headers))
        .collect();
    let total_rows = surviving_rows.saturating_sub(1);
    let has_more = offset + page.len() < total_rows;
    let mut meta = serde_json::Map::new();
    meta.insert("total_rows".into(), json!(total_rows));
    meta.insert("offset".into(), json!(offset));
    if has_more {
        meta.insert("next_offset".into(), json!(offset + page.len()));
    }

    if output_format == "csv" {
        return success_response(
            json!(page_csv(&headers, &page)),
            None,
            has_more,
            Some(Value::Object(meta)),
        );
    }

    success_response(json!(page), None, has_more, Some(Value::Object(meta)))
}

/// A page of row objects as CSV text, header line first.
fn page_csv(headers: &[String], page: &[Value]) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(page.len() + 1);
    lines.push(csv_line(headers));
    for r in page {
        let fields: Vec<String> = headers
            .iter()
            .map(|h| cell_to_csv(r.get(h).unwrap_or(&Value::Null)))
            .collect();
        lines.push(csv_line(&fields));
    }
    lines.join("\r\n")
}

/// Applies the range-box window to one calamine row slice, returning the
/// surviving (column-clipped) cells, or `None` when the row is outside the
/// row window. Identical slicing to the former full-sheet `rows` pass.
fn clip_row(
    row: &[Data],
    range_start: (u32, u32),
    row_idx: usize,
    window: Option<(u32, u32, u32, u32)>,
) -> Option<Vec<Data>> {
    match window {
        None => Some(row.to_vec()),
        Some((min_col, min_row, max_col, max_row)) => {
            let sheet_row = range_start.0 + row_idx as u32 + 1;
            if sheet_row < min_row || sheet_row > max_row {
                return None;
            }
            let mut clipped = Vec::new();
            for (col_idx, cell) in row.iter().enumerate() {
                let sheet_col = range_start.1 + col_idx as u32 + 1;
                if sheet_col >= min_col && sheet_col <= max_col {
                    clipped.push(cell.clone());
                }
            }
            Some(clipped)
        }
    }
}

/// Number of rows that survive the row-window, computed arithmetically from
/// the used-range coverage and the 1-based range box — no iteration, so a
/// page request never has to walk the whole sheet just to report `total_rows`.
fn surviving_row_count(
    range_start: (u32, u32),
    range_end: (u32, u32),
    window: Option<(u32, u32, u32, u32)>,
) -> usize {
    let cover_start = range_start.0 + 1; // 1-based first covered row
    let cover_end = range_end.0 + 1; // 1-based last covered row
    let (min_row, max_row) = match window {
        Some((_, min_row, _, max_row)) => (min_row, max_row),
        None => (1, u32::MAX),
    };
    let lo = min_row.max(cover_start);
    let hi = max_row.min(cover_end);
    if hi >= lo {
        (hi - lo + 1) as usize
    } else {
        0
    }
}

/// Builds header strings from the first (surviving) row; empty cells become
/// `col_{n}` — identical to the former `rows[0]` handling.
fn build_headers(header_row: &[Data]) -> Vec<String> {
    header_row
        .iter()
        .enumerate()
        .map(|(i, c)| display_data(c).unwrap_or_else(|| format!("col_{}", i + 1)))
        .collect()
}

/// Plain-text scoring haystack for one data row: headers plus display values.
///
/// The previous haystack was the row's JSON serialization, so header names
/// were matchable tokens — they stay matchable here. Empty cells contribute
/// a `null` token, matching JSON's `Null`; every other token (numbers,
/// booleans lowercased by the scorer, dates, strings) coincides with what
/// the JSON text produced.
fn row_haystack(row: &[Data], headers: &[String]) -> String {
    let mut s = String::with_capacity(128);
    s.push_str(&headers.join(" "));
    for cell in row.iter() {
        s.push(' ');
        match display_data(cell) {
            Some(d) if !d.is_empty() => s.push_str(&d),
            _ => s.push_str("null"),
        }
    }
    s
}

/// Builds a JSON object for one data row keyed by the headers.
fn row_to_obj(row: &[Data], headers: &[String]) -> Value {
    let mut obj = serde_json::Map::new();
    for (i, h) in headers.iter().enumerate() {
        obj.insert(
            h.clone(),
            row.get(i).map(data_to_value).unwrap_or(Value::Null),
        );
    }
    Value::Object(obj)
}

fn cell_to_csv(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        // Match Python's `csv.writer` + `str(bool)` -> "True"/"False", which
        // Excel understands as booleans when importing a CSV.
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        other => other.to_string(),
    }
}

/// Minimal RFC-4180-ish CSV field quoting, close to Python's `csv.writer`.
///
/// Formula-injection guard (audit #124): a field beginning with `=`, `+`,
/// `-` or `@` is a live formula when the CSV is opened in Excel — and this
/// tool's documented workflow is exactly that (write/read spreadsheets the
/// model hands off). Prefixing with `'` neutralizes it the way Excel's own
/// cell entry does.
fn csv_line(fields: &[String]) -> String {
    fields
        .iter()
        .map(|f| {
            let guarded = if f.starts_with(['=', '+', '-', '@']) {
                format!("'{f}")
            } else {
                f.clone()
            };
            if guarded.contains(',')
                || guarded.contains('"')
                || guarded.contains('\n')
                || guarded.contains('\r')
            {
                format!("\"{}\"", guarded.replace('"', "\"\""))
            } else {
                guarded
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn col_letters_round_trip() {
        assert_eq!(col_letter(1), "A");
        assert_eq!(col_letter(26), "Z");
        assert_eq!(col_letter(27), "AA");
        assert_eq!(col_letter_to_num("A"), Some(1));
        assert_eq!(col_letter_to_num("AA"), Some(27));
        assert_eq!(col_letter_to_num("ZZ"), Some(702));
    }

    #[test]
    fn col_letter_to_num_rejects_overflowing_letter_runs() {
        // Audit #129: ~14+ letters overflowed the u64 accumulator mid-loop
        // and wrapped to a wrong column instead of failing.
        assert_eq!(col_letter_to_num("XFD"), Some(16384)); // real max column
        assert_eq!(col_letter_to_num("FXSHRXW"), Some(2147483647)); // still fits u32
        assert_eq!(col_letter_to_num("FXSHRXWX"), None); // 5.5e10 > u32::MAX
        assert_eq!(col_letter_to_num("ZZZZZZZ"), None); // ~8.3e9 > u32::MAX
                                                        // Very long runs bail before the arithmetic can wrap.
        assert_eq!(col_letter_to_num("ZZZZZZZZZZZZZZ"), None);
    }

    #[test]
    fn csv_line_neutralizes_formula_injection() {
        // Audit #124: cells starting with =, +, -, @ are live formulas when
        // the CSV is opened in Excel; they must be quote-prefixed.
        assert_eq!(csv_line(&["=1+1".to_string()]), "'=1+1");
        assert_eq!(csv_line(&["+SUM(A1:A2)".to_string()]), "'+SUM(A1:A2)");
        assert_eq!(csv_line(&["-5".to_string()]), "'-5");
        assert_eq!(csv_line(&["@mention".to_string()]), "'@mention");
        // Ordinary text and interior operators are untouched.
        assert_eq!(csv_line(&["a=b".to_string()]), "a=b");
        assert_eq!(csv_line(&["plain".to_string(), "x".to_string()]), "plain,x");
        // The guard composes with quoting.
        assert_eq!(csv_line(&["=x,y".to_string()]), "\"'=x,y\"");
    }

    #[test]
    fn oversized_workbook_is_rejected_before_parsing() {
        let dir = std::env::temp_dir().join(format!("kt-xlsx-big-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("big.xlsx");
        // Sparse in name only: the gate reads metadata size, not contents.
        std::fs::write(&f, vec![b'x'; (EXCEL_MAX_FILE_BYTES + 1) as usize]).unwrap();

        let s = excel_inspect(f.to_str().unwrap());
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "XLSX_TOO_LARGE");

        let s = excel_read_rows(f.to_str().unwrap(), None, None, "json", None, 0);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "XLSX_TOO_LARGE");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn range_boundaries_parse_boxes() {
        assert_eq!(parse_range_boundaries("A1:C3"), Some((1, 1, 3, 3)));
        assert_eq!(parse_range_boundaries("B2"), Some((2, 2, 2, 2)));
        assert_eq!(parse_range_boundaries("B2:A1"), Some((1, 1, 2, 2)));
        assert!(parse_range_boundaries("garbage").is_none());
    }

    #[test]
    fn data_to_value_maps_cell_types() {
        assert_eq!(data_to_value(&Data::Int(42)), json!(42));
        assert_eq!(data_to_value(&Data::String("x".into())), json!("x"));
        assert_eq!(data_to_value(&Data::Bool(true)), json!(true));
        assert_eq!(data_to_value(&Data::Empty), Value::Null);
    }

    #[test]
    fn outside_home_path_is_rejected() {
        #[cfg(windows)]
        let p = "C:\\Windows\\System32\\drivers\\etc\\hosts";
        #[cfg(not(windows))]
        let p = "/etc/passwd";
        let s = excel_inspect(p);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "PATH_OUTSIDE_HOME");

        let s = excel_read_rows(p, None, None, "json", None, 0);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "PATH_OUTSIDE_HOME");
    }
}

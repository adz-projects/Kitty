//! Writes an `.xlsx` workbook from rows of cells, through IronCalc, so a model
//! needs no generator script (in the A/B benchmark, openpyxl scripts were the
//! largest single part of the model's output, and the run-fail-rewrite loop
//! around them the largest waste).
//!
//! Every formula is checked against Excel's syntax before anything is
//! written; a workbook with one Excel would refuse is not saved at all. The
//! saved file is then checked like any other ([`crate::check`]), so the
//! caller learns at once which formulas end in an error. IronCalc writes the
//! computed values next to the formulas, so a reader that does not
//! recalculate still sees them.
//!
//! What IronCalc cannot write is left out on purpose: charts, Excel tables,
//! data validation, merged cells, borders.

use std::collections::BTreeMap;
use std::path::Path;

use ironcalc::base::expressions::types::Area;
use ironcalc::base::{Model, UserModel};
use serde::Deserialize;
use serde_json::Value;

use crate::xlsx::{bad_sheet_name, cell_name, parse_cell, parse_range};
use crate::{Options, Report};

/// What IronCalc writes as the application; how `update` knows a workbook
/// is one this writer made (IronCalc's importer drops what it does not
/// understand, so it must not rewrite anyone else's file).
const APPLICATION: &str = "IronCalc Sheets";

/// The most cells one call may write.
pub const MAX_CELLS: usize = 200_000;

#[derive(Debug, Clone, Deserialize)]
pub struct SheetSpec {
    pub name: String,
    #[serde(default)]
    pub rows: Vec<Vec<Value>>,
    /// Where `rows` starts; `A1` by default.
    #[serde(default)]
    pub start: Option<String>,
    /// Column letter (or `A:C`) → width in characters.
    #[serde(default)]
    pub widths: BTreeMap<String, f64>,
    /// The first cell that scrolls (`A2` freezes row 1, `B2` row 1 and
    /// column A), or `none`.
    #[serde(default)]
    pub freeze: Option<String>,
    /// Bold the first row of `rows` and freeze below it (the default when
    /// the first row is all text and more rows follow).
    #[serde(default)]
    pub header: Option<bool>,
    #[serde(default)]
    pub styles: Vec<StyleSpec>,
    /// Bulk formula fills applied after `rows`: write one Excel formula for
    /// the top-left cell of `range` and shift relative references across the
    /// whole range automatically (`$A$1`, `$A1`, `A$1` stay anchored).
    #[serde(default)]
    pub fills: Vec<FormulaFillSpec>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FormulaFillSpec {
    /// Target range, e.g. `"E12:E59"` or `"B2:M10"`.
    pub range: String,
    /// Formula written for the top-left cell of `range`, starting with `=`.
    pub formula: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct StyleSpec {
    pub range: String,
    #[serde(default)]
    pub bold: Option<bool>,
    #[serde(default)]
    pub italic: Option<bool>,
    #[serde(default)]
    pub underline: Option<bool>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub fill: Option<String>,
    #[serde(default)]
    pub number_format: Option<String>,
    #[serde(default)]
    pub align: Option<String>,
    #[serde(default)]
    pub font_size: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Create,
    Update,
}

#[derive(Debug, serde::Serialize)]
pub struct SheetSummary {
    pub name: String,
    pub cells: usize,
    pub formulas: usize,
    /// The range `rows` covered, e.g. `A1:D12`.
    pub range: String,
    /// Cells given as text with a leading `'`: kept as text on purpose, so
    /// "text that looks like a formula" is not a problem there.
    #[serde(skip)]
    pub quoted: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct Written {
    pub sheets: Vec<SheetSummary>,
    pub check: Report,
}

/// A sheet's rows from CSV text, for a caller that finds CSV easier to
/// write than nested JSON (a small model does: in the A/B benchmark one
/// 30 KB `sheets` argument arrived as JSON text that did not parse, and the
/// run never saved its workbook). Commas separate values; a value holding a
/// comma, quote or line break is wrapped in double quotes, a quote inside
/// written twice. A value that reads as a number becomes one (not one with
/// a leading zero, like an ID "007"); everything else is text, so `=`
/// formulas, ISO dates and a leading `'` follow the usual rules.
pub fn csv_rows(text: &str) -> Result<Vec<Vec<Value>>, String> {
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut row: Vec<Value> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut was_quoted = false;
    let mut after_quote = false;
    let mut chars = text.chars().peekable();
    let mut line = 1;
    let push_field = |row: &mut Vec<Value>, field: &mut String, was_quoted: bool| {
        let f = std::mem::take(field);
        row.push(if was_quoted {
            Value::String(f)
        } else {
            csv_value(&f)
        });
    };
    while let Some(ch) = chars.next() {
        if quoted {
            match ch {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => {
                    quoted = false;
                    after_quote = true;
                }
                '\n' => {
                    line += 1;
                    field.push(ch);
                }
                _ => field.push(ch),
            }
            continue;
        }
        if after_quote {
            match ch {
                ',' => {
                    push_field(&mut row, &mut field, was_quoted);
                    was_quoted = false;
                    after_quote = false;
                }
                '\r' => {}
                '\n' => {
                    push_field(&mut row, &mut field, was_quoted);
                    was_quoted = false;
                    after_quote = false;
                    rows.push(std::mem::take(&mut row));
                    line += 1;
                }
                c if c.is_whitespace() => {}
                _ => {
                    let snippet = line_snippet(text, line);
                    return Err(format!(
                        "csv: unexpected character '{ch}' after closing quote on line {line} ({snippet})"
                    ));
                }
            }
            continue;
        }
        match ch {
            '"' if field.trim().is_empty() => {
                field.clear();
                quoted = true;
                was_quoted = true;
            }
            ',' => {
                push_field(&mut row, &mut field, was_quoted);
                was_quoted = false;
            }
            '\r' => {}
            '\n' => {
                push_field(&mut row, &mut field, was_quoted);
                was_quoted = false;
                rows.push(std::mem::take(&mut row));
                line += 1;
            }
            _ => field.push(ch),
        }
    }
    if quoted {
        let snippet = line_snippet(text, line);
        return Err(format!(
            "csv: a quoted value opened on or before line {line} is never closed ({snippet})"
        ));
    }
    if !field.is_empty() || was_quoted || !row.is_empty() {
        push_field(&mut row, &mut field, was_quoted);
        rows.push(row);
    }
    // An empty field is an empty cell.
    for r in &mut rows {
        for v in r.iter_mut() {
            if v.as_str() == Some("") {
                *v = Value::Null;
            }
        }
    }
    Ok(rows)
}

fn csv_value(raw: &str) -> Value {
    let t = raw.trim();
    if t.starts_with('+') {
        return Value::String(t.to_string());
    }
    let digits = t.trim_start_matches('-');
    let leading_zero = digits.len() > 1 && digits.starts_with('0') && !digits.starts_with("0.");
    let numeric = !t.is_empty()
        && !leading_zero
        && t.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E'))
        && t.chars().any(|c| c.is_ascii_digit());
    if numeric {
        if let Ok(i) = t.parse::<i64>() {
            return Value::from(i);
        }
        if let Some(n) = t.parse::<f64>().ok().and_then(serde_json::Number::from_f64) {
            return Value::Number(n);
        }
    }
    Value::String(raw.to_string())
}

/// Writes `sheets` to `path` and checks the result. `Err` carries every
/// reason nothing was written, one per line.
pub fn write(
    path: &Path,
    sheets: &[SheetSpec],
    mode: Mode,
    read_back: &[String],
) -> Result<Written, String> {
    validate(sheets)?;
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Book".into());
    let mut model = match mode {
        Mode::Create => {
            let mut m = UserModel::new_empty(&name, "en", "UTC", "en")?;
            // The empty workbook's own sheet becomes the first one asked for.
            m.rename_sheet(0, &sheets[0].name)?;
            m
        }
        Mode::Update => open_own(path)?,
    };
    // IronCalc's user model recalculates the whole workbook after every
    // input unless paused: quadratic, and minutes for a few thousand rows.
    model.pause_evaluation();
    let mut summaries = Vec::new();
    let mut problems = Vec::new();
    for spec in sheets {
        match fill_sheet(&mut model, spec) {
            Ok(s) => summaries.push(s),
            Err(e) => problems.push(format!("{}: {e}", spec.name)),
        }
    }
    if !problems.is_empty() {
        return Err(problems.join("\n"));
    }
    model.resume_evaluation();
    model.evaluate();
    model.pause_evaluation();
    for (spec, summary) in sheets.iter().zip(&summaries) {
        auto_widths(&mut model, spec, summary)?;
    }
    save(model.get_model(), path)?;
    let mut check = crate::check(
        path,
        &Options {
            cells: read_back.to_vec(),
        },
    )?;
    let quoted: Vec<&String> = summaries.iter().flat_map(|s| &s.quoted).collect();
    check.problems.retain(|p| {
        !(p.what.starts_with("text that looks like a formula") && quoted.contains(&&p.place))
    });
    Ok(Written {
        sheets: summaries,
        check,
    })
}

/// Short preview of a 1-based line inside CSV text, for actionable errors.
fn line_snippet(text: &str, line: usize) -> String {
    let raw = text.lines().nth(line.saturating_sub(1)).unwrap_or("").trim();
    if raw.chars().count() <= 100 {
        raw.to_string()
    } else {
        let mut s: String = raw.chars().take(100).collect();
        s.push('…');
        s
    }
}

/// Shift relative A1-style cell references inside an Excel formula by `(dc, dr)`.
/// Preserves string literals (`"..."`), sheet qualifiers (`'Sheet 1'!`, `Sheet1!`),
/// function names (`SUM(`), and `$`-anchored coordinates (`$A$1`, `$A1`, `A$1`).
pub fn shift_formula(formula: &str, dc: i32, dr: i32) -> String {
    if dc == 0 && dr == 0 {
        return formula.to_string();
    }
    let bytes = formula.as_bytes();
    let mut out = String::with_capacity(formula.len() + 8);
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_quoted_sheet = false;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if in_str {
            out.push(ch);
            if ch == '"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    out.push('"');
                    i += 1;
                } else {
                    in_str = false;
                }
            }
            i += 1;
            continue;
        }
        if in_quoted_sheet {
            out.push(ch);
            if ch == '\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    out.push('\'');
                    i += 1;
                } else {
                    in_quoted_sheet = false;
                }
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '\'' {
            in_quoted_sheet = true;
            out.push(ch);
            i += 1;
            continue;
        }
        // Only start a cell ref token at a non-identifier boundary.
        let prev_ok = i == 0
            || !matches!(
                bytes[i - 1],
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'$'
            );
        if prev_ok && (ch == '$' || ch.is_ascii_alphabetic()) {
            let start = i;
            let abs_col = if bytes[i] == b'$' {
                i += 1;
                true
            } else {
                false
            };
            let col_start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let col_len = i - col_start;
            let abs_row = if col_len > 0 && i < bytes.len() && bytes[i] == b'$' {
                i += 1;
                true
            } else {
                false
            };
            let row_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let row_len = i - row_start;
            let next_ok = i == bytes.len()
                || !matches!(
                    bytes[i],
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'(' | b'!'
                );
            if col_len >= 1 && col_len <= 3 && row_len >= 1 && row_len <= 7 && next_ok {
                let col_str = &formula[col_start..col_start + col_len];
                let row_str = &formula[row_start..row_start + row_len];
                let mut col_num: i32 = 0;
                for b in col_str.bytes() {
                    col_num = col_num * 26 + (b.to_ascii_uppercase() - b'A' + 1) as i32;
                }
                let row_num = row_str.parse::<i32>().unwrap_or(0);
                // Excel max column XFD = 16384, max row = 1048576.
                if (1..=16_384).contains(&col_num) && (1..=1_048_576).contains(&row_num) {
                    let new_col = if abs_col { col_num } else { (col_num + dc).clamp(1, 16_384) };
                    let new_row = if abs_row { row_num } else { (row_num + dr).clamp(1, 1_048_576) };
                    if abs_col {
                        out.push('$');
                    }
                    out.push_str(&col_label(new_col as u32));
                    if abs_row {
                        out.push('$');
                    }
                    out.push_str(&new_row.to_string());
                    continue;
                }
            }
            out.push_str(&formula[start..i]);
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn col_label(mut col: u32) -> String {
    let mut chars = Vec::new();
    while col > 0 {
        let rem = (col - 1) % 26;
        chars.push((b'A' + rem as u8) as char);
        col = (col - 1) / 26;
    }
    chars.into_iter().rev().collect()
}

/// Everything that would make the workbook wrong, found before writing.
fn validate(sheets: &[SheetSpec]) -> Result<(), String> {
    let mut errors = Vec::new();
    if sheets.is_empty() {
        errors.push("give at least one sheet".to_string());
    }
    let mut names = std::collections::BTreeSet::new();
    let mut total = 0usize;
    for s in sheets {
        if let Some(why) = bad_sheet_name(&s.name) {
            errors.push(format!("sheet name \"{}\" {why}", s.name));
        }
        if !names.insert(s.name.to_lowercase()) {
            errors.push(format!("sheet \"{}\" is listed twice", s.name));
        }
        let start = s.start.as_deref().unwrap_or("A1");
        let Some((c0, r0)) = parse_cell(start) else {
            errors.push(format!("{}: start \"{start}\" is not a cell like A1", s.name));
            continue;
        };
        for (i, row) in s.rows.iter().enumerate() {
            for (j, v) in row.iter().enumerate() {
                total += 1;
                if let Value::String(text) = v {
                    if text.starts_with('=') && text.len() > 1 {
                        if let Err(why) = crate::formula::check(text) {
                            errors.push(format!(
                                "{}!{}: Excel cannot read {} ({why})",
                                s.name,
                                cell_name(c0 + j as u32, r0 + i as u32),
                                crate::xlsx::clip(text, 80)
                            ));
                        }
                    }
                }
                if let Value::Array(_) | Value::Object(_) = v {
                    errors.push(format!(
                        "{}!{}: a cell holds text, a number, true/false or null, not a list or object",
                        s.name,
                        cell_name(c0 + j as u32, r0 + i as u32)
                    ));
                }
            }
        }
        for st in &s.styles {
            if parse_range(&st.range).is_none() {
                errors.push(format!("{}: style range \"{}\" is not like A1:D1", s.name, st.range));
            }
            if let Some(a) = st.align.as_deref() {
                if !matches!(a, "left" | "center" | "right") {
                    errors.push(format!("{}: align is left, center or right, not \"{a}\"", s.name));
                }
            }
            for c in [st.color.as_deref(), st.fill.as_deref()].into_iter().flatten() {
                if hex_color(c).is_none() {
                    errors.push(format!("{}: colour \"{c}\" is not like #DDEBF7", s.name));
                }
            }
        }
        for f in &s.fills {
            let Some(((c1, r1), (c2, r2))) = parse_range(&f.range) else {
                errors.push(format!(
                    "{}: fill range \"{}\" is not like E12:E59",
                    s.name, f.range
                ));
                continue;
            };
            if !f.formula.starts_with('=') || f.formula.len() < 2 {
                errors.push(format!(
                    "{}: fill formula for \"{}\" must start with '='",
                    s.name, f.range
                ));
                continue;
            }
            let span = (c2 - c1 + 1) as usize * (r2 - r1 + 1) as usize;
            total += span;
            if let Err(why) = crate::formula::check(&f.formula) {
                errors.push(format!(
                    "{}!{}: Excel cannot read fill formula {} ({why})",
                    s.name,
                    cell_name(c1, r1),
                    crate::xlsx::clip(&f.formula, 80)
                ));
            }
        }
        for col in s.widths.keys() {
            if columns(col).is_none() {
                errors.push(format!("{}: width key \"{col}\" is not a column like B or B:D", s.name));
            }
        }
        if let Some(f) = s.freeze.as_deref() {
            if f != "none" && parse_cell(f).is_none() {
                errors.push(format!("{}: freeze \"{f}\" is not a cell like A2, or none", s.name));
            }
        }
    }
    if total > MAX_CELLS {
        errors.push(format!("{total} cells is more than one call writes ({MAX_CELLS}); write the rest with mode update"));
    }
    // Say every formula problem, but not hundreds of them.
    if errors.len() > 20 {
        let more = errors.len() - 20;
        errors.truncate(20);
        errors.push(format!("…and {more} more"));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

fn open_own(path: &Path) -> Result<UserModel<'static>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read the workbook: {e}"))?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes))
        .map_err(|_| "the file is not a workbook".to_string())?;
    let mut app = String::new();
    if let Ok(mut f) = archive.by_name("docProps/app.xml") {
        use std::io::Read;
        let _ = f.read_to_string(&mut app);
    }
    if !app.contains(APPLICATION) {
        return Err("update only changes workbooks this tool wrote (it would lose anything else's charts, tables and formatting); write a new workbook instead".into());
    }
    let name = path.to_string_lossy().into_owned();
    let model = std::panic::catch_unwind(|| ironcalc::import::load_from_xlsx(&name, "en", "UTC", "en"))
        .map_err(|_| "cannot read the workbook back".to_string())?
        .map_err(|e| format!("cannot read the workbook back: {e}"))?;
    Ok(UserModel::from_model(model))
}

fn sheet_index(model: &UserModel, name: &str) -> Option<u32> {
    model
        .get_worksheets_properties()
        .iter()
        .position(|p| p.name.eq_ignore_ascii_case(name))
        .map(|i| i as u32)
}

fn fill_sheet(model: &mut UserModel, spec: &SheetSpec) -> Result<SheetSummary, String> {
    let sheet = match sheet_index(model, &spec.name) {
        Some(i) => i,
        None => {
            model.new_sheet()?;
            let i = model.get_worksheets_properties().len() as u32 - 1;
            model.rename_sheet(i, &spec.name)?;
            i
        }
    };
    let (c0, r0) = parse_cell(spec.start.as_deref().unwrap_or("A1")).unwrap_or((1, 1));
    let mut cells = 0;
    let mut formulas = 0;
    let mut dates = Vec::new();
    let mut quoted = Vec::new();
    let mut width = 0;
    for (i, row) in spec.rows.iter().enumerate() {
        width = width.max(row.len());
        for (j, v) in row.iter().enumerate() {
            let (r, c) = ((r0 + i as u32) as i32, (c0 + j as u32) as i32);
            let input = match v {
                Value::Null => continue,
                Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
                Value::Number(n) => n.to_string(),
                Value::String(s) => {
                    if s.starts_with('=') && s.len() > 1 {
                        formulas += 1;
                        s.clone()
                    } else if s.starts_with('\'') {
                        quoted.push(format!(
                            "{}!{}",
                            crate::xlsx::quote_sheet(&spec.name),
                            cell_name(c as u32, r as u32)
                        ));
                        s.clone()
                    } else if let Some(serial) = iso_date(s) {
                        dates.push((r, c, s.contains('T')));
                        serial.to_string()
                    } else {
                        s.clone()
                    }
                }
                _ => continue,
            };
            model.set_user_input(sheet, r, c, &input)?;
            cells += 1;
        }
    }
    for (r, c, time) in dates {
        let area = Area { sheet, row: r, column: c, width: 1, height: 1 };
        let fmt = if time { "yyyy-mm-dd hh:mm" } else { "yyyy-mm-dd" };
        model.update_range_style(&area, "num_fmt", fmt)?;
    }
    let header = spec.header.unwrap_or_else(|| {
        spec.rows.len() > 1
            && !spec.rows[0].is_empty()
            && spec.rows[0]
                .iter()
                .all(|v| matches!(v, Value::String(s) if !s.starts_with('=')))
    });
    if header && width > 0 {
        let area = Area { sheet, row: r0 as i32, column: c0 as i32, width: width as i32, height: 1 };
        model.update_range_style(&area, "font.b", "true")?;
    }
    for f in &spec.fills {
        let Some(((c1, r1), (c2, r2))) = parse_range(&f.range) else {
            continue;
        };
        for r in r1..=r2 {
            for c in c1..=c2 {
                let shifted = shift_formula(&f.formula, (c - c1) as i32, (r - r1) as i32);
                model.set_user_input(sheet, r as i32, c as i32, &shifted)?;
                cells += 1;
                formulas += 1;
            }
        }
    }
    for st in &spec.styles {
        apply_style(model, sheet, st)?;
    }
    for (cols, w) in &spec.widths {
        if !w.is_finite() {
            return Err(format!("column width for \"{cols}\" must be a finite number"));
        }
        if let Some((a, b)) = columns(cols) {
            model.set_columns_width(sheet, a, b, w.clamp(0.5, 255.0) * 9.0)?;
        }
    }
    match spec.freeze.as_deref() {
        Some("none") => {
            model.set_frozen_rows_count(sheet, 0)?;
            model.set_frozen_columns_count(sheet, 0)?;
        }
        Some(cell) => {
            let (c, r) = parse_cell(cell).unwrap_or((1, 1));
            model.set_frozen_rows_count(sheet, r as i32 - 1)?;
            model.set_frozen_columns_count(sheet, c as i32 - 1)?;
        }
        None if header && r0 == 1 => model.set_frozen_rows_count(sheet, 1)?,
        None => {}
    }
    let height = spec.rows.len() as u32;
    let range = if height == 0 || width == 0 {
        String::new()
    } else {
        format!(
            "{}:{}",
            cell_name(c0, r0),
            cell_name(c0 + width as u32 - 1, r0 + height - 1)
        )
    };
    Ok(SheetSummary { name: spec.name.clone(), cells, formulas, range, quoted })
}

fn apply_style(model: &mut UserModel, sheet: u32, st: &StyleSpec) -> Result<(), String> {
    let Some(((c1, r1), (c2, r2))) = parse_range(&st.range) else {
        return Ok(());
    };
    let area = Area {
        sheet,
        row: r1 as i32,
        column: c1 as i32,
        width: (c2 - c1 + 1) as i32,
        height: (r2 - r1 + 1) as i32,
    };
    let flag = |b: bool| if b { "true" } else { "false" };
    if let Some(b) = st.bold {
        model.update_range_style(&area, "font.b", flag(b))?;
    }
    if let Some(b) = st.italic {
        model.update_range_style(&area, "font.i", flag(b))?;
    }
    if let Some(b) = st.underline {
        model.update_range_style(&area, "font.u", flag(b))?;
    }
    if let Some(c) = st.color.as_deref().and_then(hex_color) {
        model.update_range_style(&area, "font.color", &c)?;
    }
    if let Some(c) = st.fill.as_deref().and_then(hex_color) {
        model.update_range_style(&area, "fill.fg_color", &c)?;
    }
    if let Some(f) = &st.number_format {
        model.update_range_style(&area, "num_fmt", f)?;
    }
    if let Some(a) = &st.align {
        model.update_range_style(&area, "alignment.horizontal", a)?;
    }
    if let Some(s) = st.font_size {
        if !s.is_finite() {
            return Err(format!("font_size for \"{}\" must be a finite number", st.range));
        }
        model.update_range_style(&area, "font.size", &s.clamp(6.0, 72.0).to_string())?;
    }
    Ok(())
}

/// Widens each column `rows` wrote, and that no width was given for, to fit
/// what it shows (8 to 60 characters), so nothing reads `####`.
fn auto_widths(model: &mut UserModel, spec: &SheetSpec, summary: &SheetSummary) -> Result<(), String> {
    let Some(((c1, r1), (c2, r2))) = parse_range(&summary.range) else {
        return Ok(());
    };
    let Some(sheet) = sheet_index(model, &spec.name) else {
        return Ok(());
    };
    let given: Vec<(i32, i32)> = spec.widths.keys().filter_map(|k| columns(k)).collect();
    for c in c1..=c2 {
        let c = c as i32;
        if given.iter().any(|&(a, b)| a <= c && c <= b) {
            continue;
        }
        let mut longest = 0usize;
        for r in r1..=r2.min(r1 + 500) {
            if let Ok(text) = model.get_formatted_cell_value(sheet, r as i32, c) {
                longest = longest.max(text.chars().count());
            }
        }
        let chars = (longest as f64 + 2.0).clamp(8.0, 60.0);
        if chars > 10.0 {
            model.set_columns_width(sheet, c, c, chars * 9.0)?;
        }
    }
    Ok(())
}

fn save(model: &Model, path: &Path) -> Result<(), String> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create the folder: {e}"))?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ironcalc::export::save_xlsx_to_writer(model, std::io::Cursor::new(Vec::new()))
    }));
    let bytes = match result {
        Ok(Ok(c)) => c.into_inner(),
        Ok(Err(e)) => return Err(format!("cannot write the workbook: {e}")),
        Err(_) => return Err("cannot write the workbook (internal error)".into()),
    };
    let bytes = drop_unreadable_errors(bytes)?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
        std::process::id()
    ));
    std::fs::write(&tmp, &bytes).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot write the workbook: {e}")
    })?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot replace {}: {e} (is it open in Excel?)", path.display())
    })
}

/// IronCalc stores every computed error next to its formula, including the
/// ones Excel cannot read from a file (`#CIRC!`, `#SPILL!`, ...), and Excel
/// then opens the workbook only by repairing it. Those cells keep their
/// formula and lose the stored value, and the workbook asks Excel to
/// compute everything on opening.
fn drop_unreadable_errors(bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    use std::io::{Read, Write};
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes))
        .map_err(|e| format!("cannot read the written workbook: {e}"))?;
    let mut parts: Vec<(String, Vec<u8>)> = Vec::new();
    let mut changed = false;
    for i in 0..archive.len() {
        let mut f = archive.by_index(i).map_err(|e| format!("cannot read the written workbook: {e}"))?;
        let name = f.name().to_string();
        let mut data = Vec::new();
        f.read_to_end(&mut data).map_err(|e| format!("cannot read the written workbook: {e}"))?;
        if name.starts_with("xl/worksheets/") && name.ends_with(".xml") {
            if let Ok(text) = std::str::from_utf8(&data) {
                if let Some(fixed) = strip_error_values(text) {
                    data = fixed.into_bytes();
                    changed = true;
                }
            }
        }
        parts.push((name, data));
    }
    if !changed {
        return Ok(bytes);
    }
    for (name, data) in parts.iter_mut() {
        if name == "xl/workbook.xml" {
            if let Ok(text) = std::str::from_utf8(data) {
                let t = if text.contains("fullCalcOnLoad") {
                    text.to_string()
                } else if text.contains("<calcPr/>") {
                    text.replacen("<calcPr/>", "<calcPr fullCalcOnLoad=\"1\"/>", 1)
                } else {
                    text.replacen("<calcPr ", "<calcPr fullCalcOnLoad=\"1\" ", 1)
                };
                *data = t.into_bytes();
            }
        }
    }
    let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in &parts {
        if name.ends_with('/') {
            out.add_directory(name.as_str(), options)
        } else {
            out.start_file(name.as_str(), options)
        }
        .map_err(|e| format!("cannot write the workbook: {e}"))?;
        out.write_all(data).map_err(|e| format!("cannot write the workbook: {e}"))?;
    }
    out.finish()
        .map(|c| c.into_inner())
        .map_err(|e| format!("cannot write the workbook: {e}"))
}

/// The sheet with each `<c t="e">…<v>#CIRC!</v></c>` whose error Excel
/// cannot read turned into a formula cell with no stored value; `None`
/// when there is none.
fn strip_error_values(xml: &str) -> Option<String> {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    let mut changed = false;
    while let Some(i) = rest.find("<c ") {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(tag_end) = rest.find('>') else { break };
        let tag = &rest[..=tag_end];
        if tag.ends_with("/>") || !tag.contains(" t=\"e\"") {
            out.push_str(tag);
            rest = &rest[tag_end + 1..];
            continue;
        }
        let Some(close) = rest.find("</c>") else { break };
        let body = &rest[tag_end + 1..close];
        let value = body
            .find("<v>")
            .and_then(|a| body[a + 3..].find("</v>").map(|b| (a, a + 3 + b)));
        match value {
            Some((a, b))
                if body.contains("<f")
                    && !crate::xlsx::EXCEL_ERRORS.contains(&body[a + 3..b].trim()) =>
            {
                out.push_str(&tag.replacen(" t=\"e\"", " t=\"n\"", 1));
                out.push_str(&body[..a]);
                out.push_str(&body[b + 4..]);
                out.push_str("</c>");
                changed = true;
            }
            _ => out.push_str(&rest[..close + 4]),
        }
        rest = &rest[close + 4..];
    }
    out.push_str(rest);
    changed.then_some(out)
}

/// `B` or `B:D` → (2, 4).
fn columns(s: &str) -> Option<(i32, i32)> {
    let one = |t: &str| parse_cell(&format!("{}1", t.trim())).map(|(c, _)| c as i32);
    match s.split_once(':') {
        Some((a, b)) => {
            let (a, b) = (one(a)?, one(b)?);
            Some((a.min(b), a.max(b)))
        }
        None => one(s).map(|c| (c, c)),
    }
}

/// `#DDEBF7` or `DDEBF7` → `#DDEBF7`.
fn hex_color(s: &str) -> Option<String> {
    let h = s.trim().trim_start_matches('#');
    (h.len() == 6 && h.chars().all(|c| c.is_ascii_hexdigit())).then(|| format!("#{}", h.to_ascii_uppercase()))
}

/// `2025-06-27` or `2025-06-27T10:30[:00]` as an Excel serial; nothing else.
fn iso_date(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let shaped = b.len() >= 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().chain(&b[5..7]).chain(&b[8..10]).all(u8::is_ascii_digit)
        && (b.len() == 10 || b[10] == b'T');
    if !shaped {
        return None;
    }
    // To the second: the fraction of a day is otherwise a hair under the
    // minute it names, and 14:30 shows as 14:29.
    crate::calc_input::date_serial(s).map(|d| (d * 86_400.0).round() / 86_400.0)
}

#[cfg(test)]
mod csv_tests {
    use super::csv_rows;
    use serde_json::json;

    #[test]
    fn reads_numbers_text_quotes_and_blanks() {
        let rows = csv_rows(
            "Item,Qty,Price\r\n\"Steak, ribeye\",2,14.99\n007,,=B2*C2\n\"say \"\"hi\"\"\",-3,1e3\n",
        )
        .unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0], vec![json!("Item"), json!("Qty"), json!("Price")]);
        assert_eq!(
            rows[1],
            vec![json!("Steak, ribeye"), json!(2), json!(14.99)]
        );
        assert_eq!(rows[2], vec![json!("007"), json!(null), json!("=B2*C2")]);
        assert_eq!(rows[3], vec![json!("say \"hi\""), json!(-3), json!(1000.0)]);
    }

    #[test]
    fn a_quoted_value_keeps_its_line_breaks_and_an_unclosed_one_is_refused() {
        let rows = csv_rows("a,\"two\nlines\"\nb,c").unwrap();
        assert_eq!(rows[0][1], json!("two\nlines"));
        assert_eq!(rows[1], vec![json!("b"), json!("c")]);
        assert!(csv_rows("a,\"open\nb")
            .unwrap_err()
            .contains("never closed"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sheet(v: Value) -> SheetSpec {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn writes_a_workbook_whose_formulas_compute() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.xlsx");
        let sheets = vec![
            sheet(json!({"name": "Inputs", "rows": [
                ["Item", "Qty", "Price", "Total", "Ordered"],
                ["Widget", 3, 4.5, "=B2*C2", "2025-06-27"],
                ["Gadget", 2, 10, "=B3*C3", null],
                ["Sum", null, null, "=SUM(D2:D3)"]
            ], "styles": [{"range": "C2:D4", "number_format": "$#,##0.00"}]})),
            sheet(json!({"name": "Summary", "rows": [["Grand total", "=Inputs!D4*1.2"], ["Bad", "=1/0"]]})),
        ];
        let cells = vec!["Summary!B1".to_string(), "Inputs!D4".to_string(), "Inputs!E2".to_string()];
        let w = write(&path, &sheets, Mode::Create, &cells).unwrap();
        assert_eq!(w.check.opens, "yes", "{:?}", w.check.problems);
        assert_eq!(w.sheets[0].formulas, 3);
        assert_eq!(w.sheets[0].range, "A1:E4");
        let values: Vec<_> = w.check.values.iter().map(|v| v.value.as_str()).collect();
        assert_eq!(values, ["$40.20", "$33.50", "2025-06-27"], "{:?}", w.check.values);
        let errors: usize = w.check.formulas.as_ref().unwrap().error_cells.values().sum();
        assert_eq!(errors, 1, "the =1/0 cell");

        // Update adds to the same workbook and keeps what was there.
        let more = vec![sheet(json!({"name": "Summary", "start": "A3", "rows": [["Tax", "=B1*0.1"]]}))];
        let w = write(&path, &more, Mode::Update, &["Summary!B3".into()]).unwrap();
        assert!(w.check.values[0].value.ends_with("4.02"), "{:?}", w.check.values);
    }

    #[test]
    fn nothing_is_written_when_a_formula_is_one_excel_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.xlsx");
        let sheets = vec![sheet(json!({"name": "S", "rows": [["=SUM(A1", "=TEXT(=A1)"]]}))];
        let err = write(&path, &sheets, Mode::Create, &[]).unwrap_err();
        assert!(err.contains("S!A1") && err.contains("S!B1"), "{err}");
        assert!(!path.exists());
        let bad = vec![sheet(json!({"name": "a/b", "rows": [], "styles": [{"range": "x"}]}))];
        assert_eq!(write(&path, &bad, Mode::Create, &[]).unwrap_err().lines().count(), 2);
    }

    #[test]
    fn a_circular_reference_is_stored_so_excel_can_open_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("circ.xlsx");
        let sheets = vec![sheet(json!({"name": "S", "rows": [["=A2+1", "=1/0"], ["=A1*2"]]}))];
        let w = write(&path, &sheets, Mode::Create, &[]).unwrap();
        assert_eq!(w.check.opens, "yes", "{:?}", w.check.problems);
        assert!(
            w.check.problems.iter().any(|p| p.what.contains("#CIRC!")),
            "the circle is still reported: {:?}",
            w.check.problems
        );
        let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let mut xml = String::new();
        std::io::Read::read_to_string(&mut z.by_name("xl/worksheets/sheet1.xml").unwrap(), &mut xml).unwrap();
        assert!(!xml.contains("#CIRC!"), "{xml}");
        assert!(xml.contains("#DIV/0!"), "Excel reads #DIV/0! back: {xml}");
    }

    #[test]
    fn strips_only_errors_excel_cannot_read() {
        let x = r#"<sheetData><row r="1"><c r="A1" t="e" s="2"><f>B1</f><v>#CIRC!</v></c><c r="B1" t="e"><f>1/0</f><v>#DIV/0!</v></c><c r="C1"/></row></sheetData>"#;
        let y = strip_error_values(x).unwrap();
        assert_eq!(
            y,
            r#"<sheetData><row r="1"><c r="A1" t="n" s="2"><f>B1</f></c><c r="B1" t="e"><f>1/0</f><v>#DIV/0!</v></c><c r="C1"/></row></sheetData>"#
        );
        assert!(strip_error_values(r#"<c r="A1" t="e"><f>1/0</f><v>#N/A</v></c>"#).is_none());
    }

    #[test]
    fn update_refuses_a_workbook_it_did_not_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("theirs.xlsx");
        std::fs::write(&path, crate::tests::package_bytes("xlsx")).unwrap();
        let sheets = vec![sheet(json!({"name": "S", "rows": [[1]]}))];
        let err = write(&path, &sheets, Mode::Update, &[]).unwrap_err();
        assert!(err.contains("only changes workbooks this tool wrote"), "{err}");
    }

    #[test]
    fn helpers() {
        assert_eq!(columns("B:D"), Some((2, 4)));
        assert_eq!(columns("AA"), Some((27, 27)));
        assert_eq!(hex_color("ddebf7").as_deref(), Some("#DDEBF7"));
        assert!(hex_color("blue").is_none());
        assert_eq!(iso_date("2025-06-27"), Some(45835.0));
        assert!(iso_date("2025-6-27").is_none() && iso_date("Q3 2025").is_none());
    }

    #[test]
    fn shift_formula_preserves_anchors_strings_and_sheets() {
        assert_eq!(shift_formula("=A2*$B$1+$A2+B$1", 2, 3), "=C5*$B$1+$A5+D$1");
        assert_eq!(
            shift_formula(r#"=IF(A1="B2",'Sheet 1'!C3,SUM(D4:E4))"#, 1, 2),
            r#"=IF(B3="B2",'Sheet 1'!D5,SUM(E6:F6))"#
        );
        assert_eq!(shift_formula("=Sheet2!B2+A2", 0, 5), "=Sheet2!B7+A7");
    }

    #[test]
    fn csv_error_includes_offending_line_snippet() {
        let err = csv_rows("a,b\n\"oops\"junk,c\n").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("oops"), "{err}");
    }

    #[test]
    fn fills_shift_formulas_and_evaluate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fills.xlsx");
        let sheets = vec![sheet(json!({
            "name": "Data",
            "rows": [["x", "y", "sum"], [1, 10], [2, 20], [3, 30]],
            "fills": [{"range": "C2:C4", "formula": "=A2+B2"}]
        }))];
        let written = write(&path, &sheets, Mode::Create, &["Data!C2:C4".into()]).unwrap();
        assert!(written.check.summary("fills.xlsx").is_none(), "{:?}", written.check);
        assert_eq!(written.sheets[0].formulas, 3);
    }
}

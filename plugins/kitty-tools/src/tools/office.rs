//! `lean_office_check`: whether a Word or Excel file the model made will
//! open, which of its formulas end in errors, and how many pages it runs to
//! (`office-check`). A PDF gets its page and word count.

use std::path::Path;

use serde_json::json;

use crate::envelope::{error_response, success_response};
use crate::paths::{allowed_roots_hint, path_within_allowed, resolve};

pub fn office_check(path: &str, cells: &[String]) -> String {
    let resolved = resolve(path);
    if !path_within_allowed(&resolved) {
        return error_response(
            "PATH_OUTSIDE_HOME",
            "Path is outside the directories this session may access",
            Some(&resolved.to_string_lossy()),
            Some(&allowed_roots_hint()),
        );
    }
    if !resolved.is_file() {
        return error_response(
            "FILE_NOT_FOUND",
            "File does not exist",
            Some(&resolved.to_string_lossy()),
            crate::envelope::similar_names_hint(&resolved).as_deref(),
        );
    }
    let is_pdf = resolved
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
    if is_pdf {
        return pdf(&resolved);
    }
    if !office_check::is_checkable(&resolved) {
        return error_response(
            "UNSUPPORTED_TYPE",
            "Only .docx, .xlsx, .xlsm and .pdf files can be checked",
            Some(&resolved.to_string_lossy()),
            Some("Save the document as .docx or the workbook as .xlsx, then check it."),
        );
    }
    let options = office_check::Options {
        cells: cells.to_vec(),
    };
    match office_check::check(&resolved, &options) {
        Ok(report) => {
            let name = resolved
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let message = report.summary(&name).unwrap_or_else(|| {
                let mut m = format!("{name} opens cleanly");
                if let Some(f) = &report.formulas {
                    if let Some(why) = &f.skipped {
                        m.push_str(&format!("; formulas not recalculated: {why}"));
                    } else {
                        m.push_str(&format!(
                            "; {} formulas recalculated, none in error",
                            f.formulas
                        ));
                    }
                }
                if let Some(p) = &report.pages {
                    m.push_str(&format!("; {}", p.describe()));
                }
                m.push('.');
                m
            });
            let data = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
            success_response(data, Some(&message), report.more_problems > 0, None)
        }
        Err(e) => error_response("CHECK_FAILED", &e, Some(&resolved.to_string_lossy()), None),
    }
}

fn pdf(resolved: &Path) -> String {
    match kitty_doc::tools::pdf::extract_pdf_pages(resolved) {
        Ok(pages) => {
            let words: usize = pages
                .iter()
                .map(|(_, t)| t.split_whitespace().count())
                .sum();
            success_response(
                json!({ "kind": "pdf", "pages": pages.len(), "words": words }),
                Some(&format!("{} pages, {words} words.", pages.len())),
                false,
                None,
            )
        }
        Err(e) => error_response(
            "PDF_CORRUPT",
            &format!("Cannot read the PDF: {e}"),
            Some(&resolved.to_string_lossy()),
            None,
        ),
    }
}

/// `lean_excel_write`: a workbook from rows of cells (`office_check::write`).
pub fn excel_write(req: crate::server::ExcelWriteRequest) -> String {
    use office_check::write::{Mode, SheetSpec, StyleSpec};
    let resolved = resolve(&req.path);
    if !path_within_allowed(&resolved) {
        return error_response(
            "PATH_OUTSIDE_HOME",
            "Path is outside the directories this session may access",
            Some(&resolved.to_string_lossy()),
            Some(&allowed_roots_hint()),
        );
    }
    let ext_ok = resolved
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xlsx"));
    if !ext_ok {
        return error_response(
            "UNSUPPORTED_TYPE",
            "lean_excel_write writes .xlsx workbooks",
            Some(&resolved.to_string_lossy()),
            Some("Give the path a .xlsx extension."),
        );
    }
    let mode = match req.mode.as_deref().map(str::trim) {
        None | Some("") | Some("create") => Mode::Create,
        Some("update") => {
            if !resolved.is_file() {
                return error_response(
                    "FILE_NOT_FOUND",
                    "There is no workbook to update",
                    Some(&resolved.to_string_lossy()),
                    Some("Write it with mode \"create\" first."),
                );
            }
            Mode::Update
        }
        Some(other) => {
            return error_response(
                "INVALID_MODE",
                &format!("mode is \"create\" or \"update\", not \"{other}\""),
                None,
                None,
            )
        }
    };
    let mut sheet_params = req.sheets;
    for s in &mut sheet_params {
        let has_inline_rows = !s.rows.is_empty();
        let sources = usize::from(has_inline_rows)
            + usize::from(s.csv.is_some())
            + usize::from(s.csv_path.is_some())
            + usize::from(s.rows_path.is_some());
        if sources > 1 {
            return error_response(
                "INVALID_ARGUMENT",
                &format!(
                    "sheet \"{}\" gives more than one of rows, csv, csv_path, rows_path",
                    s.name
                ),
                None,
                Some("Pass only one data source per sheet."),
            );
        }
        if let Some(csv_path) = s.csv_path.take() {
            let p = resolve(&csv_path);
            if !path_within_allowed(&p) {
                return error_response(
                    "PATH_OUTSIDE_HOME",
                    "csv_path is outside the directories this session may access",
                    Some(&p.to_string_lossy()),
                    Some(&allowed_roots_hint()),
                );
            }
            let text = match std::fs::read_to_string(&p) {
                Ok(t) => t,
                Err(e) => {
                    return error_response(
                        "FILE_NOT_FOUND",
                        &format!("sheet \"{}\": cannot read csv_path: {e}", s.name),
                        Some(&p.to_string_lossy()),
                        None,
                    )
                }
            };
            match office_check::write::csv_rows(&text) {
                Ok(rows) => s.rows = rows,
                Err(e) => {
                    return error_response(
                        "INVALID_ARGUMENT",
                        &format!("sheet \"{}\" ({csv_path}): {e}", s.name),
                        None,
                        Some("Fix the quoted value on the named line in the CSV file."),
                    )
                }
            }
        } else if let Some(rows_path) = s.rows_path.take() {
            let p = resolve(&rows_path);
            if !path_within_allowed(&p) {
                return error_response(
                    "PATH_OUTSIDE_HOME",
                    "rows_path is outside the directories this session may access",
                    Some(&p.to_string_lossy()),
                    Some(&allowed_roots_hint()),
                );
            }
            let text = match std::fs::read_to_string(&p) {
                Ok(t) => t,
                Err(e) => {
                    return error_response(
                        "FILE_NOT_FOUND",
                        &format!("sheet \"{}\": cannot read rows_path: {e}", s.name),
                        Some(&p.to_string_lossy()),
                        None,
                    )
                }
            };
            match serde_json::from_str::<Vec<Vec<serde_json::Value>>>(&text) {
                Ok(rows) => s.rows = rows,
                Err(e) => {
                    return error_response(
                        "INVALID_ARGUMENT",
                        &format!(
                            "sheet \"{}\" ({rows_path}): invalid JSON rows array at line {}, col {}: {e}",
                            s.name,
                            e.line(),
                            e.column()
                        ),
                        None,
                        Some("Save a JSON array of row arrays, e.g. [[\"A\",1],[\"=A2+1\"]]."),
                    )
                }
            }
        } else if let Some(text) = s.csv.take() {
            match office_check::write::csv_rows(&text) {
                Ok(rows) => s.rows = rows,
                Err(e) => {
                    return error_response(
                        "INVALID_ARGUMENT",
                        &format!("sheet \"{}\": {e}", s.name),
                        None,
                        Some(
                            "Close or double the quote on the named line, write the CSV to work/ and pass csv_path, or use `rows`.",
                        ),
                    )
                }
            }
        }
    }
    let sheets: Vec<SheetSpec> = sheet_params
        .into_iter()
        .map(|s| SheetSpec {
            name: s.name,
            rows: s.rows,
            start: s.start,
            widths: s.widths.unwrap_or_default(),
            freeze: s.freeze,
            header: s.header,
            styles: s
                .styles
                .unwrap_or_default()
                .into_iter()
                .map(|st| StyleSpec {
                    range: st.range,
                    bold: st.bold,
                    italic: st.italic,
                    underline: st.underline,
                    color: st.color,
                    fill: st.fill,
                    number_format: st.number_format,
                    align: st.align,
                    font_size: st.font_size,
                })
                .collect(),
            fills: s
                .fills
                .unwrap_or_default()
                .into_iter()
                .map(|f| office_check::write::FormulaFillSpec {
                    range: f.range,
                    formula: f.formula,
                })
                .collect(),
        })
        .collect();
    let _guard = kitty_doc::file_lock::lock(&resolved);
    let read_back = req.read_back.unwrap_or_default();
    match office_check::write::write(&resolved, &sheets, mode, &read_back) {
        Ok(written) => {
            let name = resolved
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let formulas: usize = written.sheets.iter().map(|s| s.formulas).sum();
            let cells: usize = written.sheets.iter().map(|s| s.cells).sum();
            let mut message = format!(
                "Saved {name}: {} sheet{}, {cells} cells, {formulas} formulas.",
                written.sheets.len(),
                if written.sheets.len() == 1 { "" } else { "s" }
            );
            match written.check.summary(&name) {
                Some(problems) => message.push_str(&format!(
                    " It has problems to fix — {problems} Fix the cells named and write them again with mode \"update\"."
                )),
                None => message.push_str(" Excel opens it, and no formula ends in an error."),
            }
            let data = json!({
                "path": resolved.to_string_lossy(),
                "sheets": written.sheets,
                "check": written.check,
            });
            success_response(data, Some(&message), false, None)
        }
        Err(e) => error_response(
            "XLSX_NOT_WRITTEN",
            "Nothing was written",
            Some(&resolved.to_string_lossy()),
            Some(&format!("Fix these and call again:\n{e}")),
        ),
    }
}

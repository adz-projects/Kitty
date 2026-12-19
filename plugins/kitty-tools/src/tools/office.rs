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
                    m.push_str(&format!(
                        "; about {} pages ({} words, {})",
                        p.estimate, p.words, p.page_size
                    ));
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

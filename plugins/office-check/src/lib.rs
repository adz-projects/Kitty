//! Checks a Word (`.docx`) or Excel (`.xlsx`, `.xlsm`) file the way the user
//! will meet it, so a model that made one can fix it before handing it over:
//!
//! - **Will it open?** The package and its XML are checked for what Excel
//!   and Word refuse or "repair" (dropping content as they do): malformed
//!   parts, missing parts, elements out of schema order, style and string
//!   indexes that point nowhere, a sheet filter on top of a table's own,
//!   built-in number formats redefined, formulas Excel cannot parse.
//! - **Do the formulas work?** A workbook is recalculated (IronCalc) and
//!   every formula that ends in an error is listed by its root cause, with
//!   text that was meant to be a formula and was written as text.
//! - **How long is it?** A document's page count is estimated from its
//!   page size, margins, fonts and content.
//!
//! Pure Rust, no Office needed. Everything here reads; nothing writes.

mod calc;
mod calc_input;
mod docx;
mod formula;
mod order;
mod pkg;
mod props;
pub mod write;
mod xlsx;
mod xml;

use std::path::Path;

use serde::Serialize;

/// How bad one problem is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Excel or Word will refuse the file, or repair it and drop content.
    Breaks,
    /// The file opens, but something in it is wrong (a formula error, a
    /// formula stored as text).
    Wrong,
    /// Worth a look; may be intended.
    Check,
}

#[derive(Debug, Clone, Serialize)]
pub struct Problem {
    pub severity: Severity,
    /// Where: a part and element, or a sheet and cell.
    #[serde(rename = "where")]
    pub place: String,
    pub what: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

impl Problem {
    pub(crate) fn new(
        severity: Severity,
        place: impl Into<String>,
        what: impl Into<String>,
    ) -> Self {
        Problem {
            severity,
            place: place.into(),
            what: what.into(),
            fix: None,
        }
    }

    pub(crate) fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

/// What a workbook's recalculation found.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Formulas {
    /// Formula cells in the workbook.
    pub formulas: usize,
    /// Formula cells whose value is an error, by error (`#DIV/0!`: 4).
    pub error_cells: std::collections::BTreeMap<String, usize>,
    /// Functions the calculator does not know: cells using them (and what
    /// depends on them) were not checked.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_checked: Vec<String>,
    /// Set when the workbook could not be recalculated at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

/// A document's estimated length.
#[derive(Debug, Clone, Serialize)]
pub struct Pages {
    /// Estimated pages, to one decimal. Measured against Word on generated
    /// documents: within a page for most, within about 20% for longer ones;
    /// leave that margin when writing to a page limit.
    pub estimate: f64,
    pub words: usize,
    /// Explicit page and section breaks.
    pub breaks: usize,
    pub page_size: String,
}

impl Pages {
    /// The estimate as a model should read it: a range, and that the count
    /// is not worth reworking a document for. In the A/B benchmark a run
    /// rewrote its document 11 times chasing a fraction of a page.
    pub fn describe(&self) -> String {
        let margin = (self.estimate * 0.15).max(0.5);
        let lo = (self.estimate - margin).round().max(1.0) as u64;
        let hi = (self.estimate + margin).round().max(1.0) as u64;
        let range = if lo == hi {
            format!("Word will likely show {lo}")
        } else {
            format!("Word will likely show {lo} to {hi}")
        };
        format!(
            "about {} pages, an estimate ({range}; {} words, {}). Change the document for its length only when it is clearly outside a limit you were given, not to move the estimate by a fraction of a page",
            self.estimate, self.words, self.page_size
        )
    }
}

/// One cell's computed value, as asked for with `Options::cells`.
#[derive(Debug, Clone, Serialize)]
pub struct CellValue {
    pub cell: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// `xlsx` or `docx`.
    pub kind: &'static str,
    /// `yes`, `repairs` (opens only after Excel or Word repairs it, losing
    /// content) or `no`.
    pub opens: &'static str,
    pub problems: Vec<Problem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formulas: Option<Formulas>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<Pages>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<CellValue>,
    /// Problems found beyond those listed.
    #[serde(skip_serializing_if = "is_zero")]
    pub more_problems: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Cells or small ranges to report the computed value of
    /// (`Summary!B5`, `Calc!A1:C4`); workbooks only.
    pub cells: Vec<String>,
}

/// The kinds of file this crate checks, by extension.
pub fn is_checkable(path: &Path) -> bool {
    kind_of(path).is_some()
}

fn kind_of(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "xlsx" | "xlsm" => Some("xlsx"),
        "docx" | "docm" => Some("docx"),
        _ => None,
    }
}

/// The most problems a report lists; the rest are counted.
pub const MAX_LISTED: usize = 25;

/// Largest file checked; past this the check says so rather than reading it.
pub const MAX_FILE_BYTES: u64 = 40 * 1024 * 1024;

/// Checks the file at `path`. An `Err` means it could not be checked at
/// all (not an Office file, unreadable); a broken file is an `Ok` report.
pub fn check(path: &Path, options: &Options) -> Result<Report, String> {
    let kind = kind_of(path).ok_or("only .xlsx, .xlsm, .docx and .docm files can be checked")?;
    let len = std::fs::metadata(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .len();
    if len > MAX_FILE_BYTES {
        return Err(format!(
            "the file is {} MB; files over {} MB are not checked",
            len / (1024 * 1024),
            MAX_FILE_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    // A malformed file must come back as a report, never take the caller
    // down with it.
    let run = std::panic::catch_unwind(|| match kind {
        "xlsx" => xlsx::check(&bytes, options),
        _ => docx::check(&bytes),
    });
    let mut report = run.unwrap_or_else(|_| Report {
        kind,
        opens: "no",
        problems: vec![Problem::new(
            Severity::Breaks,
            "file",
            "the checker could not read this file at all",
        )],
        formulas: None,
        pages: None,
        values: Vec::new(),
        more_problems: 0,
    });
    finish(&mut report);
    Ok(report)
}

/// Orders problems worst first, caps the list and sets `opens`.
fn finish(report: &mut Report) {
    report.problems.sort_by_key(|p| p.severity);
    if report.problems.len() > MAX_LISTED {
        report.more_problems += report.problems.len() - MAX_LISTED;
        report.problems.truncate(MAX_LISTED);
    }
    // A workbook part that is not well-formed XML is past repair: both
    // seen in the A/B benchmark (a stray quote in styles.xml, two row
    // attributes run together) were refused outright.
    if report.kind == "xlsx"
        && report.opens == "yes"
        && report
            .problems
            .iter()
            .any(|p| {
                p.severity == Severity::Breaks
                    && (p.what.starts_with("not well-formed XML")
                        || p.what.ends_with(xlsx::REFUSED_STYLE))
            })
    {
        report.opens = "no";
    }
    if report.opens == "yes"
        && report
            .problems
            .iter()
            .any(|p| p.severity == Severity::Breaks)
    {
        report.opens = "repairs";
    }
}

impl Report {
    /// True when nothing is wrong enough to mention unasked: the file opens
    /// and no formula ends in an error.
    pub fn is_clean(&self) -> bool {
        self.opens == "yes"
            && !self
                .problems
                .iter()
                .any(|p| matches!(p.severity, Severity::Breaks | Severity::Wrong))
    }

    /// One or two lines saying what is wrong, e.g. `report.xlsx: Excel will
    /// have to repair it (2 problems); 7 formula cells end in an error.
    /// First: …`. `None` when the file is clean.
    pub fn summary(&self, name: &str) -> Option<String> {
        if self.is_clean() {
            return None;
        }
        let app = if self.kind == "xlsx" { "Excel" } else { "Word" };
        let breaks = self
            .problems
            .iter()
            .filter(|p| p.severity == Severity::Breaks)
            .count();
        let mut parts = Vec::new();
        match self.opens {
            "no" => parts.push(format!("{app} will not open it")),
            "repairs" => parts.push(format!(
                "{app} will have to repair it ({breaks} problem{})",
                if breaks == 1 { "" } else { "s" }
            )),
            _ => {}
        }
        if let Some(f) = &self.formulas {
            let n: usize = f.error_cells.values().sum();
            if n > 0 {
                parts.push(format!(
                    "{n} formula cell{} end{} in an error",
                    if n == 1 { "" } else { "s" },
                    if n == 1 { "s" } else { "" }
                ));
            }
        }
        let text_formulas = self
            .problems
            .iter()
            .filter(|p| p.severity == Severity::Wrong && p.what.starts_with("text that looks like"))
            .count();
        if text_formulas > 0 {
            parts.push(format!(
                "{text_formulas} cell{} hold{} a formula written as text",
                if text_formulas == 1 { "" } else { "s" },
                if text_formulas == 1 { "s" } else { "" }
            ));
        }
        let other_wrong = self
            .problems
            .iter()
            .filter(|p| {
                p.severity == Severity::Wrong && !p.what.starts_with("text that looks like")
            })
            .count();
        if other_wrong > 0 {
            parts.push(format!(
                "{other_wrong} formula warning{}",
                if other_wrong == 1 { "" } else { "s" }
            ));
        }
        if parts.is_empty() {
            return None;
        }
        let first = self
            .problems
            .first()
            .map(|p| format!(" First: {} — {}.", p.place, p.what))
            .unwrap_or_default();
        Some(format!(
            "{name}: {}.{first}",
            parts.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests;

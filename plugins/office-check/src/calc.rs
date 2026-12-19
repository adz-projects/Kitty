//! Recalculating a workbook with IronCalc and reporting the formulas that
//! end in errors, by root cause.

use std::collections::{BTreeMap, BTreeSet};

use ironcalc::base::expressions::token::Error;
use ironcalc::base::types::{Cell, FormulaValue};
use ironcalc::base::Model;
use ironcalc::import::load_from_xlsx_bytes;

use crate::pkg::Package;
use crate::xlsx::{cell_name, clip, parse_range, quote_sheet};
use crate::{CellValue, Formulas, Options, Problem, Severity};

/// Past this many cells a workbook is not recalculated: the check must stay
/// well inside a tool call's time.
const MAX_CELLS: usize = 400_000;
/// Root causes listed; the rest are counted in `error_cells`.
const MAX_ROOTS: usize = 12;
/// Values reported for `Options::cells`.
const MAX_VALUES: usize = 60;

struct ErrorCell {
    sheet: u32,
    row: i32,
    col: i32,
    error: Error,
    origin: String,
    message: String,
}

pub fn recalculate(
    bytes: &[u8],
    pkg: &Package,
    cells: usize,
    structure_breaks: bool,
    options: &Options,
) -> (Formulas, Vec<CellValue>, Vec<Problem>) {
    let mut formulas = Formulas::default();
    let mut problems = Vec::new();
    if cells > MAX_CELLS {
        formulas.skipped = Some(format!(
            "the workbook has {cells} cells; only workbooks up to {MAX_CELLS} are recalculated"
        ));
        return (formulas, Vec::new(), problems);
    }
    // Never the file itself: IronCalc's importer prints to stdout on
    // input it does not expect (see calc_input).
    let _ = bytes;
    let Some(sanitized) = crate::calc_input::build(pkg) else {
        formulas.skipped = Some("the workbook could not be prepared for recalculation".into());
        return (formulas, Vec::new(), problems);
    };
    let bytes = sanitized.as_slice();
    let loaded = std::panic::catch_unwind(|| load_from_xlsx_bytes(bytes, "check", "en", "UTC"));
    let workbook = match loaded {
        Ok(Ok(w)) => w,
        Err(_) => {
            formulas.skipped = Some("the calculator could not load this workbook".into());
            return (formulas, Vec::new(), problems);
        }
        Ok(Err(e)) => {
            formulas.skipped = Some(if structure_breaks {
                "it could not be recalculated until the problems above are fixed".into()
            } else {
                format!(
                    "the calculator could not load it: {}",
                    clip(&e.to_string(), 160)
                )
            });
            return (formulas, Vec::new(), problems);
        }
    };
    let model = match Model::from_workbook(workbook, "en") {
        Ok(m) => m,
        Err(e) => {
            formulas.skipped = Some(format!(
                "the calculator could not load it: {}",
                clip(&e, 160)
            ));
            return (formulas, Vec::new(), problems);
        }
    };
    // IronCalc panics on some malformed files: that is a workbook it cannot
    // recalculate, not a failed check.
    let evaluated = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let mut model = model;
        model.evaluate();
        model
    }));
    let model = match evaluated {
        Ok(m) => m,
        Err(_) => {
            formulas.skipped = Some("the calculator could not recalculate this workbook".into());
            return (formulas, Vec::new(), problems);
        }
    };

    let names = model.workbook.get_worksheet_names();
    let mut errors: Vec<ErrorCell> = Vec::new();
    for c in model.get_all_cells() {
        let Ok(ws) = model.workbook.worksheet(c.index) else {
            continue;
        };
        let Some(cell) = ws.cell(c.row, c.column) else {
            continue;
        };
        let v = match cell.as_ref() {
            Cell::CellFormula { v, .. } | Cell::ArrayFormula { v, .. } => v,
            _ => continue,
        };
        formulas.formulas += 1;
        if let FormulaValue::Error { ei, d } = v {
            errors.push(ErrorCell {
                sheet: c.index,
                row: c.row,
                col: c.column,
                error: ei.clone(),
                origin: d.o.clone(),
                message: d.m.clone(),
            });
        }
    }

    let place = |e: &ErrorCell| {
        format!(
            "{}!{}",
            quote_sheet(
                names
                    .get(e.sheet as usize)
                    .map(String::as_str)
                    .unwrap_or("?")
            ),
            cell_name(e.col as u32, e.row as u32)
        )
    };
    let formula = |e: &ErrorCell| model.get_cell_formula(e.sheet, e.row, e.col).ok().flatten();

    // A formula the calculator cannot evaluate (a function it lacks) is not
    // the model's mistake: those cells, and every error that starts in one,
    // are left unjudged.
    let mut unchecked_origins: BTreeSet<String> = BTreeSet::new();
    let mut unknown_functions: BTreeSet<String> = BTreeSet::new();
    for e in &errors {
        let m = e.message.as_str();
        // A formula IronCalc cannot parse was either reported by the syntax
        // check already or is valid Excel it does not know: neither is
        // judged here, nor what depends on it.
        if m.starts_with("Error parsing") && is_self(e, &names) {
            unchecked_origins.insert(normalize_origin(&place(e)));
            continue;
        }
        let unknown = matches!(e.error, Error::NIMPL)
            || m.starts_with("Invalid function")
            || m.contains("Not implemented");
        if unknown && is_self(e, &names) {
            unchecked_origins.insert(normalize_origin(&place(e)));
            let name = m.rsplit([':', ' ']).next().unwrap_or("").trim().to_string();
            if !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
            {
                unknown_functions.insert(name.to_ascii_uppercase());
            } else if let Some(f) = formula(e) {
                unknown_functions.insert(clip(&f, 40));
            }
        }
    }

    let mut roots: BTreeMap<String, (&ErrorCell, usize)> = BTreeMap::new();
    for e in &errors {
        let origin = normalize_origin(&e.origin);
        if unchecked_origins.contains(&origin) {
            continue;
        }
        *formulas.error_cells.entry(e.error.to_string()).or_insert(0) += 1;
        let entry = roots.entry(origin).or_insert((e, 0));
        entry.1 += 1;
        // Keep the cell that is its own origin, when one is in the list.
        if is_self(e, &names) {
            entry.0 = e;
        }
    }
    formulas.not_checked = unknown_functions.into_iter().take(10).collect();

    let mut roots: Vec<(&ErrorCell, usize)> = roots.into_values().collect();
    roots.sort_by_key(|r| std::cmp::Reverse(r.1));
    for (e, affected) in roots.into_iter().take(MAX_ROOTS) {
        let f = formula(e).unwrap_or_default();
        let parse = false;
        let mut what = if parse {
            format!("Excel cannot read this formula: {}", clip(&f, 90))
        } else {
            format!("{} from {}", e.error, clip(&f, 90))
        };
        if !parse && !e.message.is_empty() && e.message != e.error.to_string() {
            what.push_str(&format!(" ({})", clip(&e.message, 80)));
        }
        if affected > 1 {
            what.push_str(&format!("; {} formula cells show this error", affected));
        }
        let fix = match e.error {
            _ if parse => "fix the formula's syntax; Excel drops formulas it cannot parse",
            Error::DIV => "guard the divisor (IF(x=0,…)) or check the cells it divides by",
            Error::VALUE => "a cell it uses holds text where a number is expected",
            Error::REF => "the formula refers to a cell or sheet that does not exist",
            Error::NAME => {
                "a name or function in it is not defined; check spelling and sheet names"
            }
            Error::NA => "a lookup found no match; check the lookup value and range",
            Error::CIRC => "the formula depends on its own result; break the loop",
            Error::NUM => "a number out of range, or a calculation that does not converge",
            _ => "check the formula and the cells it uses",
        };
        problems.push(
            Problem::new(
                if parse {
                    Severity::Breaks
                } else {
                    Severity::Wrong
                },
                place(e),
                what,
            )
            .fix(fix),
        );
    }

    let values = read_values(&model, &names, &options.cells);
    (formulas, values, problems)
}

fn is_self(e: &ErrorCell, names: &[String]) -> bool {
    let here = format!(
        "{}!{}",
        names
            .get(e.sheet as usize)
            .map(String::as_str)
            .unwrap_or("?"),
        cell_name(e.col as u32, e.row as u32)
    );
    normalize_origin(&here) == normalize_origin(&e.origin)
}

/// `'My Sheet'!$B$4` and `My Sheet!B4` compare equal.
fn normalize_origin(o: &str) -> String {
    o.replace(['$', '\''], "").to_lowercase()
}

/// The computed values of the cells and small ranges asked for.
fn read_values(model: &Model, names: &[String], asked: &[String]) -> Vec<CellValue> {
    let mut out = Vec::new();
    for spec in asked {
        let (sheet_name, range) = match spec.rsplit_once('!') {
            Some((s, r)) => (s.trim_matches('\'').to_string(), r.to_string()),
            None => (names.first().cloned().unwrap_or_default(), spec.clone()),
        };
        let Some(sheet) = names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(&sheet_name))
        else {
            out.push(CellValue {
                cell: spec.clone(),
                value: format!(
                    "no sheet named \"{sheet_name}\" (sheets: {})",
                    names.join(", ")
                ),
                formula: None,
            });
            continue;
        };
        let Some(((c0, r0), (c1, r1))) = parse_range(&range) else {
            out.push(CellValue {
                cell: spec.clone(),
                value: "not a cell or range".into(),
                formula: None,
            });
            continue;
        };
        for row in r0..=r1 {
            for col in c0..=c1 {
                if out.len() >= MAX_VALUES {
                    return out;
                }
                let (r, c) = (row as i32, col as i32);
                let value = model
                    .get_formatted_cell_value(sheet as u32, r, c)
                    .unwrap_or_default();
                let formula = model.get_cell_formula(sheet as u32, r, c).ok().flatten();
                out.push(CellValue {
                    cell: format!("{}!{}", quote_sheet(&names[sheet]), cell_name(col, row)),
                    value,
                    formula,
                });
            }
        }
    }
    out
}

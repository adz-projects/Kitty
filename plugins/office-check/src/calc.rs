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
            let extracted = m
                .strip_prefix("Invalid function:")
                .or_else(|| m.strip_prefix("Unknown function:"))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if !extracted.is_empty()
                && extracted
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
            {
                unknown_functions.insert(extracted.to_ascii_uppercase());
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

    problems.extend(text_only_ranges(&model, &names));
    problems.extend(unmatched_criteria(&model, &names));
    let values = read_values(&model, &names, &options.cells);
    (formulas, values, problems)
}

/// Formulas that add up (or average, or take the largest of) a range with
/// text in it and no numbers: almost always a formula pointing at the
/// wrong rows, columns or sheet, e.g. a total over the header row. They
/// compute 0 and pass every other check (the A/B benchmark had two such
/// workbooks, each graded wrong throughout).
fn text_only_ranges(model: &Model, names: &[String]) -> Vec<Problem> {
    // (sheet, function) -> (first cell, its formula, the range, count)
    let mut found: BTreeMap<(u32, String), (String, String, String, usize)> = BTreeMap::new();
    for c in model.get_all_cells() {
        let Ok(ws) = model.workbook.worksheet(c.index) else {
            continue;
        };
        let cell = ws.cell(c.row, c.column);
        if !matches!(
            cell.as_ref().map(|x| x.as_ref()),
            Some(Cell::CellFormula { .. } | Cell::ArrayFormula { .. })
        ) {
            continue;
        }
        let Some(f) = model
            .get_cell_formula(c.index, c.row, c.column)
            .ok()
            .flatten()
        else {
            continue;
        };
        for (func, range) in aggregated_ranges(&f) {
            let (sheet_name, area) = match range.rsplit_once('!') {
                Some((s, a)) => (s.trim_matches('\'').replace("''", "'"), a.replace('$', "")),
                None => (
                    names.get(c.index as usize).cloned().unwrap_or_default(),
                    range.replace('$', ""),
                ),
            };
            let Some(sheet) = names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(&sheet_name))
            else {
                continue;
            };
            let Some(((c0, r0), (c1, r1))) = parse_range(&area) else {
                continue;
            };
            let cells = (c1.saturating_sub(c0) + 1) as u64 * (r1.saturating_sub(r0) + 1) as u64;
            if !(2..=5_000).contains(&cells) {
                continue;
            }
            if range_holds(model, sheet as u32, (c0, r0), (c1, r1)) == Holds::TextOnly {
                let place = format!(
                    "{}!{}",
                    quote_sheet(&names[c.index as usize]),
                    cell_name(c.column as u32, c.row as u32)
                );
                let e = found.entry((c.index, func.clone())).or_insert((
                    place,
                    f.clone(),
                    range.clone(),
                    0,
                ));
                e.3 += 1;
            }
        }
    }
    let mut out: Vec<(String, String, String, String, usize)> = found
        .into_iter()
        .map(|((_, func), (place, f, range, n))| (place, func, f, range, n))
        .collect();
    out.sort_by_key(|x| std::cmp::Reverse(x.4));
    out.into_iter()
        .take(4)
        .map(|(place, func, f, range, n)| {
            let mut what = format!(
                "{func} reads {range}, which holds text and no numbers: {}",
                clip(&f, 80)
            );
            if n > 1 {
                what.push_str(&format!("; {n} {func} formulas on this sheet do the same"));
            }
            Problem::new(Severity::Wrong, place, what)
                .fix("check that it points at the right rows, columns and sheet (a header row or label column is a usual slip)")
        })
        .collect()
}

#[derive(PartialEq)]
enum Holds {
    TextOnly,
    Other,
}

fn range_holds(model: &Model, sheet: u32, (c0, r0): (u32, u32), (c1, r1): (u32, u32)) -> Holds {
    let Ok(ws) = model.workbook.worksheet(sheet) else {
        return Holds::Other;
    };
    let mut text = false;
    for r in r0..=r1 {
        for c in c0..=c1 {
            let cell = ws.cell(r as i32, c as i32);
            match cell.as_ref().map(|x| x.as_ref()) {
                None | Some(Cell::EmptyCell { .. }) => {}
                Some(Cell::SharedString { .. }) => text = true,
                Some(Cell::CellFormula { v, .. } | Cell::ArrayFormula { v, .. }) => match v {
                    FormulaValue::Text(t) if t.is_empty() => {}
                    FormulaValue::Text(_) => text = true,
                    _ => return Holds::Other,
                },
                Some(_) => return Holds::Other,
            }
        }
    }
    if text {
        Holds::TextOnly
    } else {
        Holds::Other
    }
}

/// The ranges a formula aggregates as numbers: every range argument of
/// SUM, AVERAGE, MIN, MAX, PRODUCT, MEDIAN and SUMPRODUCT; the summed
/// range of SUMIF/AVERAGEIF (the third argument, else the first) and of
/// SUMIFS/AVERAGEIFS/MAXIFS/MINIFS (the first). As (FUNCTION, range text).
pub(crate) fn aggregated_ranges(formula: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, args) in calls(formula) {
        let picked: Vec<&String> = match name.as_str() {
            "SUM" | "AVERAGE" | "MIN" | "MAX" | "PRODUCT" | "MEDIAN" | "SUMPRODUCT" => {
                args.iter().collect()
            }
            "SUMIF" | "AVERAGEIF" => args.get(2).or(args.first()).into_iter().collect(),
            "SUMIFS" | "AVERAGEIFS" | "MAXIFS" | "MINIFS" => args.first().into_iter().collect(),
            _ => Vec::new(),
        };
        for a in picked {
            if is_range(a) {
                out.push((name.clone(), a.clone()));
            }
        }
    }
    out
}

/// The arguments of a call whose text starts just after its `(`.
fn top_level_args(f: &[char]) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut depth = 0;
    let mut i = 0;
    while i < f.len() {
        let ch = f[i];
        match ch {
            '"' | '\'' => {
                cur.push(ch);
                i += 1;
                while i < f.len() && f[i] != ch {
                    cur.push(f[i]);
                    i += 1;
                }
                if i < f.len() {
                    cur.push(f[i]);
                }
            }
            '(' | '{' => {
                depth += 1;
                cur.push(ch);
            }
            ')' | '}' if depth == 0 => break,
            ')' | '}' => {
                depth -= 1;
                cur.push(ch);
            }
            ',' if depth == 0 => args.push(std::mem::take(&mut cur).trim().to_string()),
            _ => cur.push(ch),
        }
        i += 1;
    }
    args.push(cur.trim().to_string());
    args
}

/// Groups of COUNTIF/SUMIF-style formulas (3 or more searching the same
/// range from one sheet, for 2 or more different values) none of whose
/// text criteria appear in that range:
/// the formulas read the wrong sheet or column and all compute 0 (in the
/// A/B benchmark, a report whose every summary read another summary
/// instead of the data).
/// Decode a single balanced Excel string literal (`"foo""bar"` -> `foo"bar`).
/// Returns `None` for expressions like `"Q"&"1"`.
fn single_string_literal(s: &str) -> Option<String> {
    let inner = s.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            if chars.peek() == Some(&'"') {
                chars.next();
                out.push('"');
            } else {
                return None;
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

fn unmatched_criteria(model: &Model, names: &[String]) -> Vec<Problem> {
    // (sheet, criteria range) -> (formulas, unmatched, example cell, formula, criterion, distinct criteria)
    #[allow(clippy::type_complexity)]
    let mut groups: BTreeMap<
        (u32, String),
        (usize, usize, String, String, String, BTreeSet<String>),
    > = BTreeMap::new();
    let mut range_cache: std::collections::HashMap<(u32, String), std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    let resolve = |range: &str, here: u32| -> Option<(u32, String)> {
        let (sheet_name, area) = match range.rsplit_once('!') {
            Some((s, a)) => (s.trim_matches('\'').replace("''", "'"), a.replace('$', "")),
            None => (
                names.get(here as usize).cloned().unwrap_or_default(),
                range.replace('$', ""),
            ),
        };
        let sheet = names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(&sheet_name))? as u32;
        Some((sheet, area))
    };
    for c in model.get_all_cells() {
        let Ok(ws) = model.workbook.worksheet(c.index) else {
            continue;
        };
        let cell = ws.cell(c.row, c.column);
        if !matches!(
            cell.as_ref().map(|x| x.as_ref()),
            Some(Cell::CellFormula { .. })
        ) {
            continue;
        }
        let Some(f) = model
            .get_cell_formula(c.index, c.row, c.column)
            .ok()
            .flatten()
        else {
            continue;
        };
        for (_func, range, criterion) in criteria_lookups(&f) {
            let wanted = if let Some(lit) = single_string_literal(&criterion) {
                lit
            } else if parse_range(&criterion.replace('$', "")).is_some_and(|(a, b)| a == b)
                || criterion
                    .rsplit_once('!')
                    .is_some_and(|(_, a)| !a.contains(':'))
            {
                let Some((sheet, area)) = resolve(&criterion, c.index) else {
                    continue;
                };
                let Some(((col, row), _)) = parse_range(&area) else {
                    continue;
                };
                model
                    .get_formatted_cell_value(sheet, row as i32, col as i32)
                    .unwrap_or_default()
            } else {
                continue;
            };
            let w = wanted.trim();
            // Only plain text: numbers, comparisons and wildcards match in
            // ways a string comparison cannot judge.
            if w.is_empty()
                || w.parse::<f64>().is_ok()
                || w.starts_with(['<', '>', '='])
                || w.contains(['*', '?', '~'])
            {
                continue;
            }
            let Some((sheet, area)) = resolve(&range, c.index) else {
                continue;
            };
            let Some(((c0, r0), (c1, r1))) = parse_range(&area) else {
                continue;
            };
            let cells = (c1.saturating_sub(c0) + 1) as u64 * (r1.saturating_sub(r0) + 1) as u64;
            if cells > 20_000 {
                continue;
            }
            let cache_key = (sheet, area.clone());
            let values = range_cache.entry(cache_key).or_insert_with(|| {
                let mut set = std::collections::HashSet::new();
                for r in r0..=r1 {
                    for col in c0..=c1 {
                        let v = model
                            .get_formatted_cell_value(sheet, r as i32, col as i32)
                            .unwrap_or_default();
                        let t = v.trim();
                        if !t.is_empty() {
                            set.insert(t.to_lowercase());
                        }
                    }
                }
                set
            });
            // Skip completely empty criteria ranges (e.g. template workbooks).
            if values.is_empty() {
                continue;
            }
            let found = values.contains(&w.to_lowercase());
            let key = (
                c.index,
                format!("{}!{}", quote_sheet(&names[sheet as usize]), area),
            );
            let place = format!(
                "{}!{}",
                quote_sheet(&names[c.index as usize]),
                cell_name(c.column as u32, c.row as u32)
            );
            let g = groups.entry(key).or_insert((
                0,
                0,
                place,
                f.clone(),
                w.to_string(),
                BTreeSet::new(),
            ));
            g.0 += 1;
            g.5.insert(w.to_lowercase());
            if !found {
                g.1 += 1;
            }
        }
    }
    let mut out: Vec<_> = groups
        .into_iter()
        // Two different criteria at least: one fixed word that is absent
        // ("Yes" in a column of flags) is often tested for on purpose.
        .filter(|(_, g)| g.0 >= 3 && g.1 == g.0 && g.5.len() >= 2)
        .collect();
    out.sort_by_key(|(_, g)| std::cmp::Reverse(g.0));
    out.into_iter()
        .take(4)
        .map(|((_, range), (n, _, place, f, w, _))| {
            Problem::new(
                Severity::Wrong,
                place,
                format!(
                    "none of the {n} formulas that search {range} find what they look for (\"{}\" is not there): {}",
                    clip(&w, 30),
                    clip(&f, 80)
                ),
            )
            .fix("they probably read the wrong sheet or column; point them at the data")
        })
        .collect()
}

/// The (FUNCTION, criteria range, criterion) of each COUNTIF, SUMIF,
/// AVERAGEIF call, and the first pair of each COUNTIFS, SUMIFS,
/// AVERAGEIFS, MAXIFS and MINIFS call.
pub(crate) fn criteria_lookups(formula: &str) -> Vec<(String, String, String)> {
    calls(formula)
        .into_iter()
        .filter_map(|(name, args)| {
            let (r, c) = match name.as_str() {
                "COUNTIF" | "SUMIF" | "AVERAGEIF" | "COUNTIFS" => (args.first()?, args.get(1)?),
                "SUMIFS" | "AVERAGEIFS" | "MAXIFS" | "MINIFS" => (args.get(1)?, args.get(2)?),
                _ => return None,
            };
            is_range(r).then(|| (name, r.clone(), c.clone()))
        })
        .collect()
}

/// Every function call in a formula with its top-level arguments, in order.
fn calls(formula: &str) -> Vec<(String, Vec<String>)> {
    let f: Vec<char> = formula
        .strip_prefix('=')
        .unwrap_or(formula)
        .chars()
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < f.len() {
        match f[i] {
            q @ ('"' | '\'') => {
                i += 1;
                while i < f.len() && f[i] != q {
                    i += 1;
                }
                i += 1;
            }
            ch if ch.is_ascii_alphabetic() || ch == '_' => {
                let start = i;
                while i < f.len() && (f[i].is_ascii_alphanumeric() || f[i] == '.' || f[i] == '_') {
                    i += 1;
                }
                if i < f.len() && f[i] == '(' && (start == 0 || !matches!(f[start - 1], '!' | ':'))
                {
                    let name: String = f[start..i].iter().collect::<String>().to_ascii_uppercase();
                    let name = name.trim_start_matches("_XLFN.").to_string();
                    out.push((name, top_level_args(&f[i + 1..])));
                }
            }
            _ => i += 1,
        }
    }
    out
}

/// `B2:B9`, `$B$2:$B$9`, `Sheet1!B2:B9`, `'My Sheet'!B2:B9`.
fn is_range(a: &str) -> bool {
    let area = match a.rsplit_once('!') {
        Some((s, area)) => {
            let ok = (s.starts_with('\'') && s.ends_with('\'') && s.len() > 2)
                || (!s.is_empty()
                    && s.chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '.'));
            if !ok {
                return false;
            }
            area
        }
        None => a,
    };
    parse_range(&area.replace('$', "")).is_some() && area.contains(':')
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
            Some((s, r)) => (s.trim_matches('\'').replace("''", "'"), r.to_string()),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_ranges_a_formula_adds_up() {
        let r = aggregated_ranges("=SUM(B2:B9)+ROUND(SUMIF('Data Sheet'!$D$2:$D$26,A5,'Data Sheet'!E2:E26)/MAX(C1:C3,4),2)");
        let r: Vec<String> = r.into_iter().map(|(f, a)| format!("{f} {a}")).collect();
        assert_eq!(
            r,
            ["SUM B2:B9", "SUMIF 'Data Sheet'!E2:E26", "MAX C1:C3"],
            "{r:?}"
        );
        assert!(aggregated_ranges("=COUNTIF(A1:A9,\"x\")&\"SUM(A1:A2)\"").is_empty());
        assert!(aggregated_ranges("=SUM(A1)").is_empty());
        let c = criteria_lookups("=SUMIF('B S'!$D$2:$D$26,$A5,'B S'!$C$2:$C$26)+COUNTIFS(A:A,\"x\")+SUMIFS(C1:C9,B1:B9,\"y\",A1:A9,1)");
        let c: Vec<String> = c
            .into_iter()
            .map(|(f, r, k)| format!("{f} {r} {k}"))
            .collect();
        assert_eq!(
            c,
            ["SUMIF 'B S'!$D$2:$D$26 $A5", "SUMIFS B1:B9 \"y\""],
            "{c:?}"
        );
    }
}

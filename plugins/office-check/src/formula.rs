//! Whether Excel can parse a stored formula. Excel refuses a workbook (or
//! repairs it by deleting the formula) when one cannot be read, and models
//! write such formulas: a note stored as a formula (`Base Rent × 12`), an
//! operand with no operator before it (`"<="$E$6`, `)))$E$6*1`), an `=`
//! inside a formula (`TEXT(=SUMIF(…`), a quote left unescaped inside a
//! string. IronCalc's parser lets several of these through, so this is a
//! separate, strict check of the syntax alone: no function is looked up and
//! no reference is resolved.

/// Longest formula Excel accepts, in characters.
const MAX_LEN: usize = 8192;
/// Deepest nesting of parentheses Excel accepts.
const MAX_DEPTH: usize = 64;

#[derive(Clone, Copy, PartialEq)]
enum Paren {
    Call,
    Group,
}

#[derive(Clone, Copy, PartialEq)]
enum Operand {
    /// A reference, name, call or parenthesized expression: something a
    /// space can intersect.
    Ref,
    /// A number, string, boolean, error or array constant.
    Literal,
}

/// `Err` with a short reason when Excel cannot parse `formula` (as stored
/// in the file, with or without its leading `=`).
pub fn check(formula: &str) -> Result<(), String> {
    let f = formula.strip_prefix('=').unwrap_or(formula);
    if f.trim().is_empty() {
        return Err("the formula is empty".into());
    }
    if f.chars().count() > MAX_LEN {
        return Err(format!(
            "the formula is longer than Excel's {MAX_LEN} characters"
        ));
    }
    let chars: Vec<char> = f.chars().collect();
    let mut i = 0usize;
    let mut stack: Vec<Paren> = Vec::new();
    let mut expect_operand = true;
    let mut after_operator = false;
    let mut last_close_paren = false;
    let mut prev: Option<Operand> = None;
    let mut spaced = false;

    // An operand where an operator was expected is two values side by
    // side; only two references with a space between them are allowed (the
    // intersection operator).
    let adjacent =
        |kind: Operand, prev: Option<Operand>, spaced: bool, at: &str| -> Result<(), String> {
            if spaced && kind == Operand::Ref && prev == Some(Operand::Ref) {
                Ok(())
            } else {
                Err(format!(
                    "two values with no operator between them, at \"{at}\""
                ))
            }
        };
    let context = |i: usize| -> String { chars[i..].iter().take(16).collect() };

    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            spaced = true;
            i += 1;
            continue;
        }
        let was_spaced = spaced;
        spaced = false;
        match c {
            '"' => {
                let start = i;
                i += 1;
                loop {
                    match chars.get(i) {
                        None => return Err(format!("a string is not closed: {}", context(start))),
                        Some('"') if chars.get(i + 1) == Some(&'"') => i += 2,
                        Some('"') => {
                            i += 1;
                            break;
                        }
                        Some(_) => i += 1,
                    }
                }
                if !expect_operand {
                    adjacent(Operand::Literal, prev, was_spaced, &context(start))?;
                }
                expect_operand = false;
                after_operator = false;
                last_close_paren = false;
                prev = Some(Operand::Literal);
            }
            '\'' => {
                // A quoted sheet name, which must be followed by `!`.
                let start = i;
                i += 1;
                loop {
                    match chars.get(i) {
                        None => {
                            return Err(format!(
                                "a quoted sheet name is not closed: {}",
                                context(start)
                            ))
                        }
                        Some('\'') if chars.get(i + 1) == Some(&'\'') => i += 2,
                        Some('\'') => {
                            i += 1;
                            break;
                        }
                        Some(_) => i += 1,
                    }
                }
                if chars.get(i) != Some(&'!') {
                    return Err(format!(
                        "a quoted name not followed by \"!\": {}",
                        context(start)
                    ));
                }
                i += 1;
                let (len, kind) = word_after_sheet(&chars[i..])
                    .ok_or_else(|| format!("nothing after the sheet name: {}", context(start)))?;
                i += len;
                if !expect_operand {
                    adjacent(kind, prev, was_spaced, &context(start))?;
                }
                expect_operand = false;
                after_operator = false;
                last_close_paren = false;
                prev = Some(kind);
            }
            '[' => {
                // A structured reference ([@Col]) or an external book ([1]Sheet!A1).
                let start = i;
                i += bracket_group(&chars[i..])
                    .ok_or_else(|| format!("a [ is not closed: {}", context(start)))?;
                if let Some(next) = chars.get(i) {
                    if is_word_char(*next) || *next == '\'' {
                        // [1]Sheet!A1: the book index then a sheet-qualified reference.
                        let (len, _) = word(&chars[i..]);
                        i += len;
                        if chars.get(i) == Some(&'!') {
                            i += 1;
                            let (len, _) =
                                word_after_sheet(&chars[i..]).unwrap_or((0, Operand::Ref));
                            i += len;
                        }
                    }
                }
                if !expect_operand {
                    adjacent(Operand::Ref, prev, was_spaced, &context(start))?;
                }
                expect_operand = false;
                after_operator = false;
                last_close_paren = false;
                prev = Some(Operand::Ref);
            }
            '{' => {
                let start = i;
                i += 1;
                let mut in_str = false;
                loop {
                    match chars.get(i) {
                        None => {
                            return Err(format!(
                                "an array constant is not closed: {}",
                                context(start)
                            ))
                        }
                        Some('"') => in_str = !in_str,
                        Some('}') if !in_str => {
                            i += 1;
                            break;
                        }
                        _ => {}
                    }
                    i += 1;
                }
                if !expect_operand {
                    adjacent(Operand::Literal, prev, was_spaced, &context(start))?;
                }
                expect_operand = false;
                prev = Some(Operand::Literal);
            }
            '#' => {
                if !expect_operand && prev == Some(Operand::Ref) && !was_spaced {
                    // The spill operator: A1#.
                    i += 1;
                    continue;
                }
                let start = i;
                let len = error_literal(&chars[i..]).ok_or_else(|| {
                    format!("\"#\" that is not an error value: {}", context(start))
                })?;
                i += len;
                if !expect_operand {
                    adjacent(Operand::Literal, prev, was_spaced, &context(start))?;
                }
                expect_operand = false;
                after_operator = false;
                last_close_paren = false;
                prev = Some(Operand::Literal);
            }
            '(' => {
                // Allow `LAMBDA(...)(arg)` call chaining immediately after `)`.
                if !expect_operand && !last_close_paren {
                    adjacent(Operand::Ref, prev, was_spaced, &context(i))?;
                }
                stack.push(Paren::Group);
                if stack.len() > MAX_DEPTH {
                    return Err(format!("nested deeper than Excel's {MAX_DEPTH} levels"));
                }
                expect_operand = true;
                after_operator = false;
                last_close_paren = false;
                i += 1;
            }
            ')' => {
                if after_operator {
                    return Err(format!("nothing after the operator before \")\": {}", context(i)));
                }
                match stack.pop() {
                    None => return Err(format!("a \")\" with no \"(\" before it: {}", context(i))),
                    Some(Paren::Group) if expect_operand => {
                        return Err(format!("nothing before \")\": {}", context(i)))
                    }
                    _ => {}
                }
                expect_operand = false;
                after_operator = false;
                last_close_paren = true;
                prev = Some(Operand::Ref);
                i += 1;
            }
            ',' => {
                if after_operator {
                    return Err(format!("nothing after the operator before \",\": {}", context(i)));
                }
                match stack.last() {
                    Some(Paren::Call) => {}
                    Some(Paren::Group) if !expect_operand => {}
                    Some(Paren::Group) => {
                        return Err(format!("nothing before \",\": {}", context(i)))
                    }
                    None => {
                        return Err(format!(
                            "a \",\" outside any function's parentheses: {}",
                            context(i)
                        ))
                    }
                }
                expect_operand = true;
                after_operator = false;
                last_close_paren = false;
                i += 1;
            }
            '+' | '-' => {
                // Binary, or a unary sign (Excel allows e.g. `=A1*-1` and `=1--2`).
                expect_operand = true;
                after_operator = true;
                last_close_paren = false;
                i += 1;
            }
            '@' => {
                if !expect_operand {
                    return Err(format!("\"@\" after a value: {}", context(i)));
                }
                after_operator = false;
                last_close_paren = false;
                i += 1;
            }
            '*' | '/' | '^' | '&' | '=' | '<' | '>' | ':' => {
                if expect_operand {
                    return Err(format!("\"{c}\" with nothing before it: {}", context(i)));
                }
                // Two-character comparisons.
                if (c == '<' && matches!(chars.get(i + 1), Some('=') | Some('>')))
                    || (c == '>' && chars.get(i + 1) == Some(&'='))
                {
                    i += 1;
                }
                expect_operand = true;
                after_operator = true;
                last_close_paren = false;
                i += 1;
            }
            '%' => {
                if expect_operand {
                    return Err(format!("\"%\" with nothing before it: {}", context(i)));
                }
                after_operator = false;
                last_close_paren = false;
                i += 1;
            }
            c if is_word_char(c) || c.is_ascii_digit() => {
                let start = i;
                let (len, kind) = word(&chars[i..]);
                if len == 0 {
                    return Err(format!("unexpected \"{c}\": {}", context(i)));
                }
                let text: String = chars[i..i + len].iter().collect();
                i += len;
                let is_bool_fn = text.eq_ignore_ascii_case("TRUE") || text.eq_ignore_ascii_case("FALSE");
                if chars.get(i) == Some(&'(') && (kind == Operand::Ref || is_bool_fn) && !text.contains('$') {
                    // A function call.
                    if !expect_operand {
                        adjacent(Operand::Ref, prev, was_spaced, &context(start))?;
                    }
                    stack.push(Paren::Call);
                    if stack.len() > MAX_DEPTH {
                        return Err(format!("nested deeper than Excel's {MAX_DEPTH} levels"));
                    }
                    i += 1;
                    expect_operand = true;
                    after_operator = false;
                    last_close_paren = false;
                    // f() and f(a,,b): an argument may be empty.
                    continue;
                }
                after_operator = false;
                last_close_paren = false;
                let kind = if chars.get(i) == Some(&'!') {
                    // Sheet!A1
                    i += 1;
                    let (len, k) = word_after_sheet(&chars[i..]).ok_or_else(|| {
                        format!("nothing after the sheet name: {}", context(start))
                    })?;
                    i += len;
                    k
                } else {
                    if kind == Operand::Ref {
                        check_name(&text)?;
                    }
                    // A table's structured reference: Table1[Col].
                    if kind == Operand::Ref && chars.get(i) == Some(&'[') {
                        i += bracket_group(&chars[i..])
                            .ok_or_else(|| format!("a [ is not closed: {}", context(start)))?;
                    }
                    kind
                };
                if !expect_operand {
                    adjacent(kind, prev, was_spaced, &context(start))?;
                }
                expect_operand = false;
                prev = Some(kind);
            }
            c => {
                return Err(format!(
                    "\"{c}\" cannot appear in a formula outside quotes: {}",
                    context(i)
                ))
            }
        }
    }
    if !stack.is_empty() {
        return Err("a \"(\" is not closed".into());
    }
    if expect_operand {
        return Err("the formula ends with an operator".into());
    }
    Ok(())
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '\\' | '$' | '?')
}

/// A run of word characters: a number (with its exponent), a reference, a
/// name, `TRUE` or `FALSE`. Returns its length and kind.
fn word(chars: &[char]) -> (usize, Operand) {
    if chars
        .first()
        .is_some_and(|c| c.is_ascii_digit() || *c == '.')
    {
        // A number, or a row reference like 1:3 (which reads the same).
        let mut i = 0;
        while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
            i += 1;
        }
        if i < chars.len() && (chars[i] == 'E' || chars[i] == 'e') {
            let mut j = i + 1;
            if j < chars.len() && (chars[j] == '+' || chars[j] == '-') {
                j += 1;
            }
            if j < chars.len() && chars[j].is_ascii_digit() {
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                i = j;
            }
        }
        // 1:1 is a row range; let a digit run continue into letters (a
        // name such as 2ndQuarter is not valid, which check_name reports).
        if i < chars.len() && is_word_char(chars[i]) && !chars[i].is_ascii_digit() {
            let mut j = i;
            while j < chars.len() && is_word_char(chars[j]) {
                j += 1;
            }
            return (j, Operand::Ref);
        }
        return (i, Operand::Literal);
    }
    let mut i = 0;
    while i < chars.len() && is_word_char(chars[i]) {
        i += 1;
    }
    let text: String = chars[..i].iter().collect();
    let kind = if text.eq_ignore_ascii_case("TRUE") || text.eq_ignore_ascii_case("FALSE") {
        Operand::Literal
    } else {
        Operand::Ref
    };
    (i, kind)
}

/// What follows `Sheet!`: a reference, a name, or `#REF!`.
fn word_after_sheet(chars: &[char]) -> Option<(usize, Operand)> {
    if chars.first() == Some(&'#') {
        return error_literal(chars).map(|n| (n, Operand::Ref));
    }
    let (len, _) = word(chars);
    if len == 0 {
        return None;
    }
    let text: String = chars[..len].iter().collect();
    check_name(&text).ok()?;
    Some((len, Operand::Ref))
}

/// A name or reference: `$` only in a reference, and a name starts with a
/// letter, `_` or `\`.
fn check_name(text: &str) -> Result<(), String> {
    if text.contains('$') {
        if is_reference(text) {
            return Ok(());
        }
        return Err(format!("\"{text}\" is not a valid reference"));
    }
    if is_reference(text) || text.chars().all(|c| c.is_ascii_digit()) {
        return Ok(());
    }
    let first = text.chars().next().unwrap_or(' ');
    if !(first.is_alphabetic() || first == '_' || first == '\\') {
        return Err(format!("\"{text}\" is not a valid name or reference"));
    }
    Ok(())
}

/// `A1`, `$A$1`, a column `$A` or a row `$12`, as one side of a range.
fn is_reference(text: &str) -> bool {
    let t = text.as_bytes();
    let mut i = 0;
    if t.get(i) == Some(&b'$') {
        i += 1;
    }
    let letters = i;
    while i < t.len() && t[i].is_ascii_alphabetic() {
        i += 1;
    }
    let n_letters = i - letters;
    if t.get(i) == Some(&b'$') {
        i += 1;
    }
    let digits = i;
    while i < t.len() && t[i].is_ascii_digit() {
        i += 1;
    }
    let n_digits = i - digits;
    i == t.len() && n_letters <= 3 && (n_letters > 0 || n_digits > 0)
}

/// Length of a balanced `[...]` group, honoring `'` as the escape inside
/// structured references.
fn bracket_group(chars: &[char]) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\'' => i += 1,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

const ERRORS: &[&str] = &[
    "#NULL!",
    "#DIV/0!",
    "#VALUE!",
    "#REF!",
    "#NAME?",
    "#NUM!",
    "#N/A",
    "#GETTING_DATA",
    "#SPILL!",
    "#CALC!",
    "#FIELD!",
    "#BLOCKED!",
    "#UNKNOWN!",
    "#CONNECT!",
    "#BUSY!",
];

fn error_literal(chars: &[char]) -> Option<usize> {
    let rest: String = chars
        .iter()
        .take(16)
        .collect::<String>()
        .to_ascii_uppercase();
    ERRORS
        .iter()
        .find(|e| rest.starts_with(*e))
        .map(|e| e.chars().count())
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn excel_formulas_parse() {
        for f in [
            "SUM(A1:B2)",
            "=A1*2",
            "IF(A1>=10,\"big\",\"small\")",
            "'My Sheet'!$B$4+Sheet2!A1",
            "SUMIFS(Data!$K$2:$K$433,Data!$A$2:$A$433,\">=\"&1,Data!$A$2:$A$433,\"<=\"&$E$6)",
            "Table1[[#This Row],[Amount]]*2",
            "SUM(Table1[Amount])",
            "_xlfn.XLOOKUP(A2,B:B,C:C,\"\")",
            "SUM(1:1)",
            "A1:B2 B1:C3",
            "-A1%",
            "{1,2;3,4}",
            "IFERROR(1/0,#N/A)",
            "TODAY()",
            "IF(A1,,1)",
            "\"He said \"\"hi\"\"\"",
            "A1#",
            "1.5E+3*2",
            "[1]Sheet1!A1",
            "SUM((A1,B1))",
            "@A1:A3",
            "Inputs!Rate*12",
        ] {
            assert!(check(f).is_ok(), "{f}: {:?}", check(f));
        }
    }

    #[test]
    fn what_excel_refused_is_refused() {
        for f in [
            " Base Rent × 12  (calculated)",
            " quoted tooling ÷ 100,000 sets",
            "IF(Inputs!$D$48=\"yes\",IF(D141=\"Principal\",$E$9,0)$E$6*1,0)",
            "TEXT(=SUMIF($C$17:$C$112,6)/12,\"0.00\")&\" ft\"",
            "IFERROR(=SUMIF($C$17:$C$112,6)/288,0)",
            "IF(SUM(C1:C9)>288,\"swap an 8\" pan for a 6\" pan.\",1)",
            "SUMIFS(D!$K$2:$K$433,D!$A$2:$A$433,\"<=\"$E$6)",
            "IF(1<=103-Inputs!SUM($C$39:C$39),1,0)",
            "SUM(A1",
            "A1+",
            "A1)",
            "A1,B1",
        ] {
            assert!(check(f).is_err(), "{f} should not parse");
        }
    }
}

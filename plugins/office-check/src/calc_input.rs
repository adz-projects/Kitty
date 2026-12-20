//! The copy of a workbook IronCalc is given to recalculate.
//!
//! IronCalc's importer prints to stdout (`println!`) when it meets a cell
//! type, font feature, fill or colour it does not expect, and a formula
//! cell written without a type (as openpyxl writes them) is one. kitty-tools
//! speaks MCP over stdout, so a stray line there breaks the protocol. The
//! copy therefore holds only what evaluation needs, in the forms IronCalc
//! reads quietly:
//!
//! - a stylesheet with the number formats and one plain font, fill and
//!   border (and the `<cellStyles>` IronCalc requires and Excel does not);
//! - sheets with their `<sheetData>` and `<tableParts>` alone, every cell's
//!   type one IronCalc handles (a formula's cached type is dropped, a date
//!   becomes its serial number, a plain `str` becomes an inline string).

use std::io::Cursor;

use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer};

use crate::pkg::Package;
use crate::xml::{self, Node};

/// The sanitized workbook, or `None` when it cannot be built (the caller
/// then skips recalculation rather than risk the importer's output).
pub fn build(pkg: &Package) -> Option<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut out);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, bytes) in &pkg.parts {
            let lower = name.to_ascii_lowercase();
            let body: Vec<u8> = if lower.starts_with("xl/") && lower.ends_with("styles.xml") {
                styles(bytes)?
            } else if lower.starts_with("xl/worksheets/") && lower.ends_with(".xml") {
                sheet(bytes)?
            } else {
                bytes.clone()
            };
            zip.start_file(name.as_str(), opts).ok()?;
            std::io::Write::write_all(&mut zip, &body).ok()?;
        }
        zip.finish().ok()?;
    }
    Some(out.into_inner())
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn styles(bytes: &[u8]) -> Option<Vec<u8>> {
    let root: Node = xml::parse(bytes).ok()?;
    let mut s = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
    );
    let fmts: Vec<(String, String)> = root
        .child("numFmts")
        .map(|n| {
            n.elems()
                .filter(|f| f.local() == "numFmt")
                .filter_map(|f| {
                    let id = f.attr("numFmtId")?.parse::<u32>().ok()?;
                    Some((id.to_string(), f.attr("formatCode")?.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    if !fmts.is_empty() {
        s.push_str(&format!(r#"<numFmts count="{}">"#, fmts.len()));
        for (id, code) in &fmts {
            s.push_str(&format!(
                r#"<numFmt numFmtId="{id}" formatCode="{}"/>"#,
                esc(code)
            ));
        }
        s.push_str("</numFmts>");
    }
    s.push_str(r#"<fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>"#);
    s.push_str(r#"<fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>"#);
    s.push_str(r#"<borders count="1"><border/></borders>"#);
    s.push_str(r#"<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>"#);
    let xfs: Vec<String> = root
        .child("cellXfs")
        .map(|n| {
            n.elems()
                .filter(|x| x.local() == "xf")
                .map(|x| {
                    x.attr("numFmtId")
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(0)
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default();
    let xfs = if xfs.is_empty() {
        vec!["0".to_string()]
    } else {
        xfs
    };
    s.push_str(&format!(r#"<cellXfs count="{}">"#, xfs.len()));
    for id in &xfs {
        s.push_str(&format!(
            r#"<xf numFmtId="{id}" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>"#
        ));
    }
    s.push_str("</cellXfs>");
    s.push_str(r#"<cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles><dxfs count="0"/></styleSheet>"#);
    Some(s.into_bytes())
}

/// The sheet with its data and tables only, each cell typed for IronCalc.
fn sheet(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut reader = Reader::from_reader(bytes);
    let mut writer = Writer::new(Vec::new());
    let mut buf = Vec::new();
    let mut depth = 0usize;
    // Inside a kept top-level element (sheetData, tableParts).
    let mut keeping = false;
    // The cell being collected: its events until it closes.
    let mut cell: Option<Vec<Event<'static>>> = None;
    loop {
        let ev = reader.read_event_into(&mut buf).ok()?;
        match ev {
            Event::Eof => break,
            Event::Decl(_) => {
                writer.write_event(ev).ok()?;
            }
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_start = matches!(ev, Event::Start(_));
                let local_is_kept_root = depth == 1 && {
                    let name = e.name();
                    let local = xml::local(std::str::from_utf8(name.as_ref()).unwrap_or(""));
                    matches!(local, "sheetData" | "tableParts")
                };
                let is_cell = depth == 3 && {
                    let name = e.name();
                    let local = xml::local(std::str::from_utf8(name.as_ref()).unwrap_or(""));
                    local == "c"
                };
                if depth == 0 {
                    writer.write_event(ev).ok()?;
                } else if depth == 1 {
                    keeping = local_is_kept_root;
                    if keeping {
                        writer.write_event(ev).ok()?;
                    }
                } else if keeping {
                    if let Some(c) = cell.as_mut() {
                        c.push(ev.into_owned());
                    } else if is_cell {
                        if is_start {
                            cell = Some(vec![ev.into_owned()]);
                        } else {
                            write_cell(&mut writer, vec![ev.into_owned()])?;
                        }
                    } else {
                        writer.write_event(ev).ok()?;
                    }
                }
                if is_start {
                    depth += 1;
                }
                if depth == 1 && !is_start {
                    keeping = false;
                }
            }
            Event::End(ref e) => {
                depth = depth.saturating_sub(1);
                let is_cell = depth == 3 && {
                    let name = e.name();
                    let local = xml::local(std::str::from_utf8(name.as_ref()).unwrap_or(""));
                    local == "c"
                };
                if depth == 0 {
                    writer.write_event(ev).ok()?;
                } else if keeping {
                    if let Some(mut c) = cell.take() {
                        c.push(ev.into_owned());
                        if is_cell {
                            write_cell(&mut writer, c)?;
                        } else {
                            cell = Some(c);
                        }
                    } else {
                        writer.write_event(ev).ok()?;
                    }
                }
                if depth == 1 {
                    keeping = false;
                }
            }
            _ => {
                if keeping {
                    if let Some(c) = cell.as_mut() {
                        c.push(ev.into_owned());
                    } else {
                        writer.write_event(ev).ok()?;
                    }
                }
            }
        }
        buf.clear();
    }
    Some(writer.into_inner())
}

/// Writes one cell with a type IronCalc reads without printing.
fn write_cell(writer: &mut Writer<Vec<u8>>, events: Vec<Event<'static>>) -> Option<()> {
    let Some(Event::Start(start) | Event::Empty(start)) = events.first() else {
        return None;
    };
    let empty = matches!(events.first(), Some(Event::Empty(_)));
    let t = start
        .attributes()
        .flatten()
        .find(|a| a.key.as_ref() == b"t")
        .map(|a| String::from_utf8_lossy(&a.value).into_owned());
    let is_local_name = |raw: &[u8], wanted: &str| {
        xml::local(std::str::from_utf8(raw).unwrap_or("")) == wanted
    };
    let has_formula = events.iter().any(|e| match e {
        Event::Start(s) | Event::Empty(s) => is_local_name(s.name().as_ref(), "f"),
        _ => false,
    });
    // The text of <v>.
    let mut v = String::new();
    let mut in_v = false;
    for e in &events {
        match e {
            Event::Start(s) if is_local_name(s.name().as_ref(), "v") => in_v = true,
            Event::End(s) if is_local_name(s.name().as_ref(), "v") => in_v = false,
            Event::Text(x) if in_v => {
                v.push_str(&x.decode().map(|c| c.into_owned()).unwrap_or_default())
            }
            Event::GeneralRef(r) if in_v => {
                if let Ok(Some(c)) = r.resolve_char_ref() {
                    v.push(c);
                } else {
                    v.push_str(match r.decode().as_deref() {
                        Ok("amp") => "&",
                        Ok("lt") => "<",
                        Ok("gt") => ">",
                        Ok("quot") => "\"",
                        Ok("apos") => "'",
                        _ => "",
                    });
                }
            }
            _ => {}
        }
    }
    enum Plan {
        Keep,
        Retype(&'static str),
        Number(String),
        Inline(String),
        Blank,
    }
    let plan = match (has_formula, t.as_deref()) {
        (true, None | Some("b" | "n" | "e" | "str" | "inlineStr")) => {
            if t.is_none() {
                Plan::Retype("n")
            } else {
                Plan::Keep
            }
        }
        (true, _) => Plan::Retype("n"),
        (false, None | Some("b" | "n" | "e" | "s" | "inlineStr")) => Plan::Keep,
        (false, Some("d")) => match date_serial(&v) {
            Some(n) => Plan::Number(n.to_string()),
            None => Plan::Inline(v.clone()),
        },
        (false, Some("str")) => Plan::Inline(v.clone()),
        (false, Some(_)) => Plan::Blank,
    };
    let retyped = |ty: Option<&str>| -> BytesStart<'static> {
        let mut s = BytesStart::new("c");
        for a in start.attributes().flatten() {
            if a.key.as_ref() != b"t" {
                s.push_attribute((a.key.as_ref(), a.value.as_ref()));
            }
        }
        if let Some(ty) = ty {
            s.push_attribute(("t", ty));
        }
        s
    };
    match plan {
        Plan::Keep => {
            for e in events {
                writer.write_event(e).ok()?;
            }
        }
        Plan::Retype(ty) => {
            let s = retyped(Some(ty));
            if empty {
                writer.write_event(Event::Empty(s)).ok()?;
            } else {
                writer.write_event(Event::Start(s)).ok()?;
                // Everything but the cached value, which no longer fits the type.
                let mut skip = 0usize;
                for e in events.into_iter().skip(1) {
                    match &e {
                        Event::Start(x) if is_local_name(x.name().as_ref(), "v") => {
                            skip += 1;
                            continue;
                        }
                        Event::End(x) if is_local_name(x.name().as_ref(), "v") => {
                            skip = skip.saturating_sub(1);
                            continue;
                        }
                        Event::Empty(x) if is_local_name(x.name().as_ref(), "v") => continue,
                        _ if skip > 0 => continue,
                        _ => {}
                    }
                    writer.write_event(e).ok()?;
                }
            }
        }
        Plan::Number(n) => {
            writer.write_event(Event::Start(retyped(Some("n")))).ok()?;
            writer
                .write_event(Event::Start(BytesStart::new("v")))
                .ok()?;
            writer.write_event(Event::Text(BytesText::new(&n))).ok()?;
            writer.write_event(Event::End(BytesEnd::new("v"))).ok()?;
            writer.write_event(Event::End(BytesEnd::new("c"))).ok()?;
        }
        Plan::Inline(text) => {
            writer
                .write_event(Event::Start(retyped(Some("inlineStr"))))
                .ok()?;
            writer
                .write_event(Event::Start(BytesStart::new("is")))
                .ok()?;
            writer
                .write_event(Event::Start(BytesStart::new("t")))
                .ok()?;
            writer
                .write_event(Event::Text(BytesText::new(&text)))
                .ok()?;
            writer.write_event(Event::End(BytesEnd::new("t"))).ok()?;
            writer.write_event(Event::End(BytesEnd::new("is"))).ok()?;
            writer.write_event(Event::End(BytesEnd::new("c"))).ok()?;
        }
        Plan::Blank => {
            writer.write_event(Event::Empty(retyped(None))).ok()?;
        }
    }
    Some(())
}

/// An ISO date (`2025-06-27`, optionally with `T10:30:00`) as an Excel
/// serial number.
pub(crate) fn date_serial(s: &str) -> Option<f64> {
    let s = s.trim();
    let (date, time) = s.split_once('T').unwrap_or((s, ""));
    let mut parts_d = date.split('-');
    let y: i64 = parts_d.next()?.parse().ok()?;
    let m: i64 = parts_d.next()?.parse().ok()?;
    let day: i64 = parts_d.next()?.parse().ok()?;
    if parts_d.next().is_some() || !(1..=12).contains(&m) {
        return None;
    }
    let is_leap = (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0);
    let max_day = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=max_day).contains(&day) || y < 1900 {
        return None;
    }
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let unix_days = era * 146_097 + doe - 719_468;
    // 1899-12-30 is 25569 days before 1970-01-01.
    let mut serial = (unix_days + 25_569) as f64;
    // Excel's 1900 leap-year bug: dates before 1900-03-01 are numbered 1..=59.
    if serial < 61.0 {
        serial -= 1.0;
    }
    if serial < 1.0 {
        return None;
    }
    if !time.is_empty() {
        let t = time.trim_end_matches('Z');
        let mut parts = t.split(':');
        let h: f64 = parts.next()?.parse().ok()?;
        let mi: f64 = parts.next().unwrap_or("0").parse().ok()?;
        let sec: f64 = parts.next().unwrap_or("0").parse().ok()?;
        if parts.next().is_some()
            || !(0.0..24.0).contains(&h)
            || !(0.0..60.0).contains(&mi)
            || !(0.0..60.0).contains(&sec)
        {
            return None;
        }
        serial += (h * 3600.0 + mi * 60.0 + sec) / 86_400.0;
    }
    Some(serial)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_become_serials() {
        assert_eq!(date_serial("2025-06-27"), Some(45835.0));
        assert_eq!(date_serial("1900-03-01"), Some(61.0));
        assert_eq!(date_serial("2025-06-27T12:00:00"), Some(45835.5));
        assert_eq!(date_serial("June"), None);
    }

    #[test]
    fn a_sheet_keeps_data_and_tables_and_retypes_cells() {
        let src = br#"<?xml version="1.0"?><worksheet xmlns="m"><sheetPr><tabColor rgb="FF0000"/></sheetPr><sheetData><row r="1"><c r="A1"><f>1+1</f></c><c r="B1" t="d"><v>2025-06-27</v></c><c r="C1" t="str"><v>a&amp;b</v></c><c r="D1" t="s"><f>X</f><v>3</v></c><c r="E1" s="2"/></row></sheetData><conditionalFormatting sqref="A1"><cfRule type="colorScale"/></conditionalFormatting><tableParts count="1"><tablePart r:id="rId1"/></tableParts></worksheet>"#;
        let out = String::from_utf8(sheet(src).unwrap()).unwrap();
        assert!(
            !out.contains("tabColor") && !out.contains("conditionalFormatting"),
            "{out}"
        );
        assert!(out.contains(r#"<c r="A1" t="n"><f>1+1</f></c>"#), "{out}");
        assert!(out.contains(r#"<c r="B1" t="n"><v>45835</v></c>"#), "{out}");
        assert!(
            out.contains(r#"<c r="C1" t="inlineStr"><is><t>a&amp;b</t></is></c>"#),
            "{out}"
        );
        assert!(out.contains(r#"<c r="D1" t="n"><f>X</f></c>"#), "{out}");
        assert!(out.contains(r#"<c r="E1" s="2"/>"#), "{out}");
        assert!(out.contains("<tableParts"), "{out}");
    }
}

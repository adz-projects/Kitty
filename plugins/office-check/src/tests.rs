//! Whole-file tests over small packages built here.

use std::io::Write;

use super::*;

/// Writes a zip of `parts` to a temporary file with `ext`.
fn package(ext: &str, parts: &[(&str, &str)]) -> tempfile::TempPath {
    let file = tempfile::Builder::new().suffix(ext).tempfile().unwrap();
    {
        let mut zip = zip::ZipWriter::new(file.as_file());
        let opts = zip::write::SimpleFileOptions::default();
        for (name, body) in parts {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }
    file.into_temp_path()
}

const CT_XLSX: &str = r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/></Types>"#;
const ROOT_RELS_XLSX: &str = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
const WB: &str = r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
const WB_RELS: &str = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/></Relationships>"#;
const STYLES: &str = r#"<?xml version="1.0"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border/></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs></styleSheet>"#;

fn workbook(sheet_data: &str, styles: &str) -> tempfile::TempPath {
    let sheet = format!(
        r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">{sheet_data}</worksheet>"#
    );
    package(
        ".xlsx",
        &[
            ("[Content_Types].xml", CT_XLSX),
            ("_rels/.rels", ROOT_RELS_XLSX),
            ("xl/workbook.xml", WB),
            ("xl/_rels/workbook.xml.rels", WB_RELS),
            ("xl/styles.xml", styles),
            ("xl/worksheets/sheet1.xml", &sheet),
        ],
    )
}

/// A sound workbook's bytes, not written by IronCalc.
pub(crate) fn package_bytes(_ext: &str) -> Vec<u8> {
    let p = workbook(r#"<sheetData><row r="1"><c r="A1"><v>2</v></c></row></sheetData>"#, STYLES);
    std::fs::read(&p).unwrap()
}

#[test]
fn a_sound_workbook_is_clean_and_recalculated() {
    let p = workbook(
        r#"<sheetData><row r="1"><c r="A1"><v>2</v></c><c r="B1"><f>A1*3</f></c></row></sheetData>"#,
        STYLES,
    );
    let r = check(
        &p,
        &Options {
            cells: vec!["Data!B1".into()],
        },
    )
    .unwrap();
    assert!(r.is_clean(), "{:?}", r.problems);
    assert_eq!(r.formulas.as_ref().unwrap().formulas, 1);
    assert_eq!(r.values[0].value, "6");
    assert!(r.summary("a.xlsx").is_none());
}

#[test]
fn formula_errors_are_listed_by_root() {
    let p = workbook(
        r#"<sheetData><row r="1"><c r="A1"><v>0</v></c><c r="B1"><f>1/A1</f></c><c r="C1"><f>B1+1</f></c></row></sheetData>"#,
        STYLES,
    );
    let r = check(&p, &Options::default()).unwrap();
    let f = r.formulas.as_ref().unwrap();
    assert_eq!(f.error_cells.get("#DIV/0!"), Some(&2));
    assert_eq!(r.problems.len(), 1, "{:?}", r.problems);
    assert_eq!(r.problems[0].place, "Data!B1");
    assert!(r
        .summary("a.xlsx")
        .unwrap()
        .contains("2 formula cells end in an error"));
}

#[test]
fn a_formula_excel_cannot_parse_breaks_the_file() {
    let p = workbook(
        r#"<sheetData><row r="1"><c r="A1"><f>TEXT(=SUM(B1:B2),"0")</f></c></row></sheetData>"#,
        STYLES,
    );
    let r = check(&p, &Options::default()).unwrap();
    assert_eq!(r.opens, "repairs", "{:?}", r.problems);
}

#[test]
fn text_that_should_be_a_formula_is_flagged() {
    let p = workbook(
        r#"<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Inputs!$D$6</t></is></c><c r="B1" t="inlineStr"><is><t>=SUM(A1:A3)</t></is></c></row></sheetData>"#,
        STYLES,
    );
    let r = check(&p, &Options::default()).unwrap();
    let n = r
        .problems
        .iter()
        .filter(|p| p.what.starts_with("text that looks like"))
        .count();
    assert_eq!(n, 2, "{:?}", r.problems);
    assert!(!r.is_clean());
}

#[test]
fn a_style_index_past_the_stylesheet_breaks_the_file() {
    let p = workbook(
        r#"<sheetData><row r="1"><c r="A1" s="7"><v>1</v></c></row></sheetData>"#,
        STYLES,
    );
    let r = check(&p, &Options::default()).unwrap();
    assert_eq!(r.opens, "repairs");
    assert!(r.problems.iter().any(|p| p.what.contains("cell style 7")));
}

#[test]
fn rows_out_of_order_and_misplaced_elements_break_the_file() {
    let p = workbook(
        r#"<sheetData><row r="2"><c r="A2"><v>1</v></c></row><row r="1"><c r="A1"><v>1</v></c></row></sheetData><cols><col min="1" max="1" width="9"/></cols>"#,
        STYLES,
    );
    let r = check(&p, &Options::default()).unwrap();
    assert!(
        r.problems
            .iter()
            .any(|p| p.what.contains("row 1 comes after row 2")),
        "{:?}",
        r.problems
    );
    assert!(r
        .problems
        .iter()
        .any(|p| p.what.contains("<cols> comes after <sheetData>")));
}

#[test]
fn not_a_zip_is_reported_not_an_error() {
    let file = tempfile::Builder::new().suffix(".xlsx").tempfile().unwrap();
    std::fs::write(file.path(), b"hello").unwrap();
    let r = check(file.path(), &Options::default()).unwrap();
    assert_eq!(r.opens, "no");
}

const CT_DOCX: &str = r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
const ROOT_RELS_DOCX: &str = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;

fn document(body: &str) -> tempfile::TempPath {
    let doc = format!(
        r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body>{body}</w:body></w:document>"#
    );
    package(
        ".docx",
        &[
            ("[Content_Types].xml", CT_DOCX),
            ("_rels/.rels", ROOT_RELS_DOCX),
            ("word/document.xml", &doc),
        ],
    )
}

#[test]
fn a_part_in_another_encoding_and_a_missing_relationship_break_the_file() {
    let p = document(
        r#"<w:p><w:r><w:t>Hi</w:t></w:r></w:p><w:sectPr><w:footerReference w:type="default" r:id="rId9"/><w:pgSz w:w="12240" w:h="15840"/></w:sectPr>"#,
    );
    let r = check(&p, &Options::default()).unwrap();
    assert_eq!(r.opens, "repairs");
    assert!(
        r.problems.iter().any(|p| p.what.contains("rId9")),
        "{:?}",
        r.problems
    );

    // "Page · 1" with the middle dot in Windows-1252, as PowerShell 5.1 writes it.
    let mut doc = br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Page "#.to_vec();
    doc.push(0xB7);
    doc.extend_from_slice(b" 1</w:t></w:r></w:p></w:body></w:document>");
    let file = tempfile::Builder::new().suffix(".docx").tempfile().unwrap();
    {
        let mut zip = zip::ZipWriter::new(file.as_file());
        let opts = zip::write::SimpleFileOptions::default();
        for (name, body) in [
            ("[Content_Types].xml", CT_DOCX.as_bytes()),
            ("_rels/.rels", ROOT_RELS_DOCX.as_bytes()),
            ("word/document.xml", doc.as_slice()),
        ] {
            zip.start_file(name, opts).unwrap();
            zip.write_all(body).unwrap();
        }
        zip.finish().unwrap();
    }
    let r = check(file.path(), &Options::default()).unwrap();
    assert_eq!(r.opens, "no", "{:?}", r.problems);
    assert!(
        r.problems[0].what.contains("not valid UTF-8"),
        "{:?}",
        r.problems
    );
}

#[test]
fn an_empty_table_cell_needs_a_paragraph() {
    let p = document(
        r#"<w:tbl><w:tblGrid><w:gridCol w:w="2000"/></w:tblGrid><w:tr><w:tc><w:tcPr/></w:tc></w:tr></w:tbl><w:p/>"#,
    );
    let r = check(&p, &Options::default()).unwrap();
    assert!(r
        .problems
        .iter()
        .any(|p| p.what.contains("does not end with a paragraph")));
}

#[test]
fn page_estimate_grows_with_text_and_breaks() {
    let para = "<w:p><w:r><w:t>".to_string() + &"word ".repeat(120) + "</w:t></w:r></w:p>";
    let one = document(&para);
    let r1 = check(&one, &Options::default()).unwrap();
    let p1 = r1.pages.clone().unwrap();
    assert!(r1.is_clean(), "{:?}", r1.problems);
    assert!(p1.estimate > 0.0 && p1.estimate < 1.0, "{}", p1.estimate);
    assert_eq!(p1.words, 120);
    let many =
        document(&(para.repeat(12) + r#"<w:p><w:r><w:br w:type="page"/></w:r></w:p><w:p/>"#));
    let p2 = check(&many, &Options::default()).unwrap().pages.unwrap();
    assert!(p2.estimate >= 2.0, "{}", p2.estimate);
    assert_eq!(p2.breaks, 1);
}

#[test]
fn a_workbook_with_malformed_xml_will_not_open() {
    let p = workbook(
        r#"<sheetData><row r="1"spans="1:1"><c r="A1"><v>1</v></c></row></sheetData>"#,
        STYLES,
    );
    let r = check(&p, &Options::default()).unwrap();
    assert_eq!(r.opens, "no", "{:?}", r.problems);
}

#[test]
fn stored_errors_and_defined_names_excel_refuses_are_found() {
    let p = workbook(
        r#"<sheetData><row r="1"><c r="A1" t="e"><f>A1</f><v>#CIRC!</v></c><c r="B1" t="e"><f>1/0</f><v>#DIV/0!</v></c></row></sheetData>"#,
        STYLES,
    );
    let r = check(&p, &Options::default()).unwrap();
    let stored: Vec<_> = r.problems.iter().filter(|p| p.what.contains("stores the error")).collect();
    assert_eq!(stored.len(), 1, "{:?}", r.problems);
    assert_eq!(r.opens, "repairs");
}

#[test]
fn a_defined_name_with_a_leading_equals_breaks_the_file() {
    let wb = WB.replace(
        "</sheets>",
        r#"</sheets><definedNames><definedName name="Used">=SUM(Sheet1!$A$1:$A$2)</definedName><definedName name="Fine">SUM(Sheet1!$A$1:$A$2)</definedName><definedName name="_xlnm.Print_Titles" localSheetId="0">Sheet1!$1:$2</definedName></definedNames>"#,
    );
    let sheet = r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData></worksheet>"#;
    let p = package(
        ".xlsx",
        &[
            ("[Content_Types].xml", CT_XLSX),
            ("_rels/.rels", ROOT_RELS_XLSX),
            ("xl/workbook.xml", &wb),
            ("xl/_rels/workbook.xml.rels", WB_RELS),
            ("xl/styles.xml", STYLES),
            ("xl/worksheets/sheet1.xml", sheet),
        ],
    );
    let r = check(&p, &Options::default()).unwrap();
    let names: Vec<_> = r.problems.iter().filter(|p| p.what.starts_with("defined name")).collect();
    assert_eq!(names.len(), 1, "{:?}", r.problems);
    assert!(names[0].what.contains("\"Used\""));
}

#[test]
fn formulas_that_read_labels_or_miss_every_criterion_are_flagged() {
    let p = workbook(
        r#"<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Name</t></is></c><c r="B1"><f>SUM(A1:A2)</f></c><c r="C1"><f>COUNTIF(A1:A2,"x")</f></c><c r="D1"><v>5</v></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Kind</t></is></c><c r="B2"><f>SUM(D1:D2)</f></c><c r="C2"><f>COUNTIF(A1:A2,"y")</f></c></row><row r="3"><c r="C3"><f>COUNTIF(A1:A2,"z")</f></c><c r="C4"><f>COUNTIF(A1:A2,"Name")</f></c></row></sheetData>"#,
        STYLES,
    );
    let r = check(&p, &Options::default()).unwrap();
    let text: Vec<_> = r.problems.iter().filter(|p| p.what.contains("holds text and no numbers")).collect();
    assert_eq!(text.len(), 1, "{:?}", r.problems);
    assert_eq!(text[0].place, "Data!B1");
    // "Name" is found, so the group of four is not all misses.
    assert!(!r.problems.iter().any(|p| p.what.contains("find what they look for")), "{:?}", r.problems);

    let p = workbook(
        r#"<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Name</t></is></c><c r="C1"><f>COUNTIF(A1:A2,"x")</f></c></row><row r="2"><c r="C2"><f>COUNTIF(A1:A2,"y")</f></c></row><row r="3"><c r="C3"><f>COUNTIF(A1:A2,"z")</f></c></row></sheetData>"#,
        STYLES,
    );
    let r = check(&p, &Options::default()).unwrap();
    assert!(r.problems.iter().any(|p| p.what.contains("none of the 3 formulas")), "{:?}", r.problems);
}

#[test]
fn a_page_estimate_reads_as_a_range() {
    let p = crate::Pages { estimate: 4.5, words: 1406, breaks: 0, page_size: "Letter".into() };
    let d = p.describe();
    assert!(d.contains("4 to 5") && d.contains("not to move the estimate"), "{d}");
    let p = crate::Pages { estimate: 1.0, ..p };
    assert!(p.describe().contains("show 1 to 2") || p.describe().contains("show 1;"), "{}", p.describe());
}

#[test]
fn misordered_style_entries_make_excel_refuse_the_file() {
    // Each of these was refused outright by Excel (no repair offered).
    for (from, to, what) in [
        (
            "<borders count=\"1\"><border/></borders>",
            "<borders count=\"1\"><border><bottom style=\"thin\"/><top style=\"thin\"/></border></borders>",
            "border 0: <top> comes after <bottom>",
        ),
        (
            "<fill><patternFill patternType=\"gray125\"/></fill>",
            "<fill><patternFill patternType=\"solid\"><bgColor indexed=\"64\"/><fgColor rgb=\"FF1F3864\"/></patternFill></fill>",
            "fill 1: <fgColor> comes after <bgColor>",
        ),
        (
            "<xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/>",
            "<xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"><protection locked=\"1\"/><alignment horizontal=\"left\"/></xf>",
            "cell format 0: <alignment> comes after <protection>",
        ),
        (
            "</cellXfs>",
            "</cellXfs><dxfs count=\"1\"><dxf><fill><patternFill><bgColor rgb=\"FFFFC7CE\"/></patternFill></fill><font><color rgb=\"FF9C0006\"/></font></dxf></dxfs>",
            "differential format 0: <font> comes after <fill>",
        ),
    ] {
        let styles = STYLES.replacen(from, to, 1);
        assert_ne!(styles, STYLES, "{from}");
        let p = workbook(r#"<sheetData><row r="1"><c r="A1"><v>2</v></c></row></sheetData>"#, &styles);
        let r = check(&p, &Options::default()).unwrap();
        assert_eq!(r.opens, "no", "{what}: {:?}", r.problems);
        assert!(r.problems.iter().any(|p| p.what.starts_with(what)), "{what}: {:?}", r.problems);
    }
}

#[test]
fn a_font_may_list_its_children_in_any_order() {
    let styles = STYLES.replacen(
        "<font><sz val=\"11\"/><name val=\"Calibri\"/></font>",
        "<font><name val=\"Calibri\"/><color rgb=\"FF000000\"/><sz val=\"11\"/><b/></font>",
        1,
    );
    let p = workbook(
        r#"<sheetData><row r="1"><c r="A1"><v>2</v></c></row></sheetData>"#,
        &styles,
    );
    let r = check(&p, &Options::default()).unwrap();
    assert!(r.is_clean(), "{:?}", r.problems);
}

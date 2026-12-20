//! Child-element order, from the ECMA-376 schemas, for the spreadsheet
//! parts whose order Excel enforces: a child out of order makes it refuse
//! or "repair" the file. (Word, tested the same way, opened every
//! misordering, so documents are not judged on order.) Names not in a list
//! (extensions, markup compatibility) are not judged.

use crate::xml::Node;

pub const WORKSHEET: &[&str] = &[
    "sheetPr",
    "dimension",
    "sheetViews",
    "sheetFormatPr",
    "cols",
    "sheetData",
    "sheetCalcPr",
    "sheetProtection",
    "protectedRanges",
    "scenarios",
    "autoFilter",
    "sortState",
    "dataConsolidate",
    "customSheetViews",
    "mergeCells",
    "phoneticPr",
    "conditionalFormatting",
    "dataValidations",
    "hyperlinks",
    "printOptions",
    "pageMargins",
    "pageSetup",
    "headerFooter",
    "rowBreaks",
    "colBreaks",
    "customProperties",
    "cellWatches",
    "ignoredErrors",
    "smartTags",
    "drawing",
    "legacyDrawing",
    "legacyDrawingHF",
    "drawingHF",
    "picture",
    "oleObjects",
    "controls",
    "webPublishItems",
    "tableParts",
    "extLst",
];

pub const STYLESHEET: &[&str] = &[
    "numFmts",
    "fonts",
    "fills",
    "borders",
    "cellStyleXfs",
    "cellXfs",
    "cellStyles",
    "dxfs",
    "tableStyles",
    "colors",
    "extLst",
];

pub const WORKBOOK: &[&str] = &[
    "fileVersion",
    "fileSharing",
    "workbookPr",
    "workbookProtection",
    "bookViews",
    "sheets",
    "functionGroups",
    "externalReferences",
    "definedNames",
    "calcPr",
    "oleSize",
    "customWorkbookViews",
    "pivotCaches",
    "smartTagPr",
    "smartTagTypes",
    "webPublishing",
    "fileRecoveryPr",
    "webPublishObjects",
    "extLst",
];

// Inside the stylesheet. Each was checked against Excel, which refuses the
// whole file (not even a repair) for a border with <bottom> before <top>, a
// patternFill with <bgColor> before <fgColor>, an xf with <protection>
// before <alignment>, or a dxf with <fill> before <font>. A font's children
// may come in any order (the schema makes them a choice), and Excel agrees.

pub const BORDER: &[&str] = &[
    "start",
    "end",
    "left",
    "right",
    "top",
    "bottom",
    "diagonal",
    "vertical",
    "horizontal",
];

pub const PATTERN_FILL: &[&str] = &["fgColor", "bgColor"];

pub const XF: &[&str] = &["alignment", "protection", "extLst"];

pub const DXF: &[&str] = &[
    "font",
    "numFmt",
    "fill",
    "alignment",
    "protection",
    "border",
    "extLst",
];

/// The first child of `node` that comes after one it should precede:
/// `(child, the one it should come before)`.
pub fn first_misordered<'a>(node: &'a Node, order: &[&str]) -> Option<(&'a str, &'a str)> {
    let ranks: Vec<(usize, &str)> = node
        .elems()
        .filter_map(|c| {
            order
                .iter()
                .position(|o| *o == c.local())
                .map(|r| (r, c.local()))
        })
        .collect();
    misordered(&ranks)
}

fn misordered<'a>(ranks: &[(usize, &'a str)]) -> Option<(&'a str, &'a str)> {
    let mut best: Option<(usize, &str)> = None;
    for &(rank, name) in ranks {
        if let Some((top, top_name)) = best {
            if rank < top {
                return Some((name, top_name));
            }
        }
        if best.is_none_or(|(top, _)| rank >= top) {
            best = Some((rank, name));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xml::parse;

    #[test]
    fn finds_cols_after_sheet_data() {
        let n = parse(b"<worksheet><sheetData/><cols/></worksheet>").unwrap();
        assert_eq!(first_misordered(&n, WORKSHEET), Some(("cols", "sheetData")));
        let ok =
            parse(b"<worksheet><cols/><sheetData/><x:ext/><pageMargins/></worksheet>").unwrap();
        assert_eq!(first_misordered(&ok, WORKSHEET), None);
    }
}

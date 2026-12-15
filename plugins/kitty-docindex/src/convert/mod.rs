//! Any supported file → Markdown in pages, each with its location.
//!
//! A PDF page is a page; a slide is a page; a flowing document (Word,
//! OpenDocument, Markdown, text) is one page with no number, and its passages
//! are located by their section instead.

// Bacon's converter, kept as copied (see each file's header).
#[allow(clippy::unnecessary_map_or)]
pub mod pdf;
#[allow(dead_code)]
pub mod pdf_layout;

use std::path::Path;

/// One page of converted Markdown.
pub struct Page {
    /// The physical page or slide number, from 1; `None` for a flowing document.
    pub number: Option<u32>,
    /// The page number as printed on the page, when the PDF's folios could be
    /// read (`"402"`, `"xii"`).
    pub label: Option<String>,
    pub markdown: String,
}

pub struct Converted {
    /// `pdf`, `word`, `opendocument`, `slides`, `markdown`, `text`.
    pub format: &'static str,
    pub pages: Vec<Page>,
    /// Pages that are pictures with no text layer (scans).
    pub scanned: Vec<u32>,
    /// Pages whose text could not be extracted (a font with no character map).
    pub failed: Vec<u32>,
    /// Whether location is by page (PDF, slides) or only by section.
    pub paged: bool,
}

/// The extensions this prototype reads.
pub const SUPPORTED: &[&str] = &[
    "pdf", "docx", "odt", "pptx", "md", "markdown", "txt", "text",
];

pub fn convert(path: &Path) -> Result<Converted, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => convert_pdf(path),
        "docx" => {
            let doc = kitty_doc::docx::markdown::docx_to_markdown(path)
                .map_err(|e| format!("could not read the Word document: {e:?}"))?;
            Ok(flowing("word", doc.markdown))
        }
        "odt" => {
            let doc = kitty_doc::office::odt::odt_to_markdown(path)?;
            Ok(flowing("opendocument", doc.markdown))
        }
        "pptx" => {
            let deck = kitty_doc::office::pptx::pptx_to_markdown(path)?;
            Ok(Converted {
                format: "slides",
                pages: deck
                    .slides
                    .into_iter()
                    .map(|(n, md)| Page {
                        number: Some(n),
                        label: None,
                        markdown: md,
                    })
                    .collect(),
                scanned: Vec::new(),
                failed: Vec::new(),
                paged: true,
            })
        }
        "md" | "markdown" => Ok(flowing("markdown", read_text(path)?)),
        "txt" | "text" => Ok(flowing("text", read_text(path)?)),
        "" => Err(format!("{} has no file extension", path.display())),
        other => Err(format!(
            "unsupported document type .{other}; this reads {}",
            SUPPORTED.join(", ")
        )),
    }
}

fn flowing(format: &'static str, markdown: String) -> Converted {
    Converted {
        format,
        pages: vec![Page {
            number: None,
            label: None,
            markdown,
        }],
        scanned: Vec::new(),
        failed: Vec::new(),
        paged: false,
    }
}

fn read_text(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).replace("\r\n", "\n"))
}

fn convert_pdf(path: &Path) -> Result<Converted, String> {
    let texts = kitty_doc::tools::pdf::extract_pdf_pages(path)?;
    let outline = kitty_doc::tools::pdf::extract_pdf_outline(path).unwrap_or_default();
    let converted = match kitty_doc::tools::pdf_layout::extract_pdf_layout(path) {
        Ok(layout) => pdf_layout::convert(texts, layout, &outline),
        Err(_) => pdf::convert(texts, &outline),
    };
    let labels: std::collections::HashMap<i64, String> = converted.labels.into_iter().collect();
    let pages = converted
        .pages
        .into_iter()
        .map(|(n, md)| Page {
            number: n.map(|n| n as u32),
            label: n.and_then(|n| labels.get(&n).cloned()),
            markdown: md,
        })
        .collect();
    Ok(Converted {
        format: "pdf",
        pages,
        scanned: converted.image_only,
        failed: converted.failed,
        paged: true,
    })
}

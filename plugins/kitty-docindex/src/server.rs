//! The MCP server: `doc_open`, `doc_find`, `doc_read`, and for drafts
//! `doc_write` and `doc_export`.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::{tool, tool_handler, tool_router, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;

use kitty_doc::paths::{allowed_roots_hint, path_within_allowed, resolve};

use crate::document::Document;
use crate::render;
use crate::store::Store;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OpenRequest {
    /// Path to the document: PDF, Word (.docx), OpenDocument (.odt), PowerPoint (.pptx), Markdown or text.
    pub path: String,
    /// A section id from the map (such as "s3") to see its subsections in detail. Omit for the whole map.
    pub section: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindRequest {
    /// The document_id doc_open returned (or the file's path).
    pub document: String,
    /// Words to find. Put an exact phrase in double quotes. Optional when kind lists an index.
    pub query: Option<String>,
    /// Which index: text (default), terms, numbers, dates, names, tables, figures, footnotes, references, xrefs.
    pub kind: Option<String>,
    /// Most results to list (default 8 for text, 15 otherwise; at most 40).
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadRequest {
    /// The document_id doc_open returned (or the file's path).
    pub document: String,
    /// A section ("s2.1"), passages ("p12,p40" or "p12-p15"), or "next" to continue after the last read.
    pub target: String,
    /// Passages to add either side of each passage asked for (default 1; 0 for none). Not applied to sections.
    pub context: Option<u32>,
    /// Most tokens to return (default 3000, at most 8000).
    pub max_tokens: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteRequest {
    /// The draft: its full path (.md or .txt) or its document_id. A full path to a file that does not exist yet creates it.
    pub document: String,
    /// Where: "end of s3" adds to the end of a section's own text (before its subsections); "start of s3" just under its heading; a section id ("s3") replaces it; "after s3" / "before s3" insert a new section; "start" or "end" of the document (default "end").
    pub target: Option<String>,
    /// Markdown. Replacing a section: text starting with a heading replaces the whole section; text without one replaces only the section's own text under its heading (subsections stay). Empty text deletes the section.
    pub text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExportRequest {
    /// The draft to export: its document_id or path (.md or .txt).
    pub document: String,
    /// Where to write the Word file: a full path, or a name to put beside the draft (default: the draft's name, .docx).
    pub path: Option<String>,
    /// Overwrite a file there that doc_export did not write, or that was changed since (default false).
    pub replace: Option<bool>,
}

#[derive(Clone)]
pub struct DocIndexServer {
    tool_router: ToolRouter<Self>,
    store: Arc<Store>,
}

impl Default for DocIndexServer {
    fn default() -> Self {
        Self::new()
    }
}

fn guarded(f: impl FnOnce() -> String) -> String {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(s) => s,
        Err(_) => "Error: the document could not be processed (an internal error). Try another file or target.".to_string(),
    }
}

async fn offload(f: impl FnOnce() -> String + Send + 'static) -> String {
    match kitty_doc::config::spawn_blocking(move || guarded(f)).await {
        Ok(s) => s,
        Err(_) => "Error: the background task failed. Try again.".to_string(),
    }
}

impl DocIndexServer {
    pub fn new() -> Self {
        Self {
            tool_router: Self::tool_router() + Self::write_router(),
            store: Arc::new(Store::default()),
        }
    }

    pub fn tool_names(&self) -> Vec<String> {
        let mut n: Vec<String> = self
            .tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        n.sort();
        n
    }
}

/// Open by path, inside the allowed folders.
fn open_path(store: &Store, path: &str) -> Result<Arc<Document>, String> {
    let resolved = locate(path);
    if !path_within_allowed(&resolved) {
        return Err(format!(
            "Error: {} is outside the folders this session may read. {}",
            resolved.display(),
            allowed_roots_hint()
        ));
    }
    if !resolved.is_file() {
        return Err(format!("Error: no file at {}.", resolved.display()));
    }
    store.open(&resolved).map_err(|e| format!("Error: {e}"))
}

/// A path as given; a relative one ("report.pdf", "docs/report.pdf") is
/// looked for in the folders the session may read, where the model saw it,
/// rather than in the server's own working folder.
fn locate(path: &str) -> std::path::PathBuf {
    let given = std::path::Path::new(path.trim());
    if given.is_absolute() {
        return resolve(path.trim());
    }
    let roots = kitty_doc::paths::allowed_roots();
    let direct: Vec<std::path::PathBuf> = roots
        .iter()
        .map(|r| r.join(given))
        .filter(|p| p.is_file())
        .collect();
    if let [one] = direct.as_slice() {
        return resolve(&one.to_string_lossy());
    }
    // A bare name: one file of that name a level or two down.
    if given.components().count() == 1 && direct.is_empty() {
        let mut found = Vec::new();
        for r in &roots {
            find_named(r, given.as_os_str(), 2, &mut found);
        }
        found.sort();
        found.dedup();
        if let [one] = found.as_slice() {
            return resolve(&one.to_string_lossy());
        }
    }
    resolve(path.trim())
}

fn find_named(
    dir: &std::path::Path,
    name: &std::ffi::OsStr,
    depth: usize,
    out: &mut Vec<std::path::PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten().take(500) {
        let p = e.path();
        if p.is_file() && p.file_name().is_some_and(|f| f.eq_ignore_ascii_case(name)) {
            out.push(p);
        } else if depth > 0 && p.is_dir() {
            find_named(&p, name, depth - 1, out);
        }
    }
}

/// The file a write goes to: an open document by its id or (when only one
/// open document has it) its file name, or a full path. Never a name looked
/// up across the readable folders: one server serves every chat, a call does
/// not say which chat it comes from, and such a lookup can match another
/// chat's file or a stale one in a cache.
fn write_target(store: &Store, which: &str) -> Result<std::path::PathBuf, String> {
    let w = which.trim();
    if let Some(d) = store.get(w).or_else(|| store.by_file_name(w)) {
        return Ok(d.path.clone());
    }
    if std::path::Path::new(w).is_absolute() {
        return Ok(resolve(w));
    }
    Err(format!(
        "Error: give the draft's full path (in the folder you were given) or its document_id, not \"{w}\"."
    ))
}

/// A draft's text, with `\n` line ends, and whether the file used `\r\n`.
fn read_draft(path: &std::path::Path) -> Result<(String, bool), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("Error: {}: {e}", path.display()))?;
    let text = String::from_utf8(bytes).map_err(|_| {
        format!(
            "Error: {} is not UTF-8 text, so it cannot be edited safely.",
            path.display()
        )
    })?;
    let crlf = text.contains("\r\n");
    Ok((text.replace("\r\n", "\n"), crlf))
}

fn is_draft(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "markdown" | "txt"))
}

/// Writes go one at a time: a model often sends several edits together, and
/// each must read the file as the one before left it.
static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn write_section(store: &Store, which: &str, target: &str, text: &str) -> String {
    let _turn = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let path = match write_target(store, which) {
        Ok(p) => p,
        Err(e) => return e,
    };
    if !is_draft(&path) {
        return format!(
            "Error: doc_write edits Markdown or text drafts (.md, .txt); {} is not one. Draft in Markdown and use doc_export for Word.",
            path.display()
        );
    }
    if !path_within_allowed(&path) {
        return format!(
            "Error: {} is outside the folders this session may write. {}",
            path.display(),
            allowed_roots_hint()
        );
    }
    let exists = path.is_file();
    let (source, crlf) = if exists {
        match read_draft(&path) {
            Ok(x) => x,
            Err(e) => return e,
        }
    } else {
        (String::new(), false)
    };
    let doc = if source.trim().is_empty() {
        None
    } else {
        match store.open(&path) {
            Ok(d) => Some(d),
            Err(e) => return format!("Error: {e}"),
        }
    };
    let place = match crate::write::parse_place(doc.as_deref(), target) {
        Ok(p) => p,
        Err(e) => return format!("Error: {e}"),
    };
    let (new, what) = match crate::write::apply(doc.as_deref(), &source, place, text) {
        Ok(x) => x,
        Err(e) => {
            let map = doc
                .as_deref()
                .map(crate::write::outline)
                .unwrap_or_default();
            return format!("Error: {e}\n\nOutline:\n{map}");
        }
    };
    let bytes = if crlf { new.replace('\n', "\r\n") } else { new };
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return format!("Error: cannot create {}: {e}", dir.display());
        }
    }
    if let Err(e) = kitty_doc::doc_store::write_atomic(&path, bytes.as_bytes()) {
        return format!("Error: cannot write {}: {e}", path.display());
    }
    match store.open(&path) {
        Ok(d) => format!(
            "{what} in {} (document {}, ~{} tokens). Outline:\n{}",
            path.display(),
            d.id,
            d.tokens,
            crate::write::outline(&d)
        ),
        Err(_) => format!("{what} in {}.", path.display()),
    }
}

fn export(store: &Store, req: &ExportRequest) -> String {
    let _turn = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let doc = match document(store, &req.document) {
        Ok(d) => d,
        Err(e) => return e,
    };
    if !is_draft(&doc.path) {
        return "Error: doc_export works from a Markdown or text draft (.md, .txt).".to_string();
    }
    // A relative path is beside the draft; always normalize so `missing/../..`
    // cannot escape `path_within_allowed`.
    let out = match req.path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) if std::path::Path::new(p).is_absolute() => resolve(p),
        Some(p) => doc
            .path
            .parent()
            .map(|d| resolve(&d.join(p).to_string_lossy()))
            .unwrap_or_else(|| resolve(p)),
        None => doc.path.with_extension("docx"),
    };
    if !out
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("docx"))
    {
        return "Error: the export path must end in .docx.".to_string();
    }
    if !path_within_allowed(&out) {
        return format!(
            "Error: {} is outside the folders this session may write. {}",
            out.display(),
            allowed_roots_hint()
        );
    }
    if out.exists() && !req.replace.unwrap_or(false) && !store.exported_unchanged(&out) {
        return format!(
            "Error: {} already exists, and doc_export did not write it (or it was changed since). Pass replace: true to overwrite it, or give another path.",
            out.display()
        );
    }
    // Re-open from disk so section metadata and title match `source` if the
    // draft was edited outside `doc_write` since it was first cached.
    let doc = match store.open(&doc.path) {
        Ok(d) => d,
        Err(e) => return format!("Error: {e}"),
    };
    let (source, _) = match read_draft(&doc.path) {
        Ok(x) => x,
        Err(e) => return e,
    };
    let md = crate::write::for_export(&doc, &source);
    let options = kitty_doc::docx::write::WriteOptions {
        image_gate: Some(path_within_allowed),
        base_dir: doc.path.parent().map(|p| p.to_path_buf()),
        ..Default::default()
    };
    match kitty_doc::docx::write::write_document_with_options(
        &out,
        Some(&md),
        kitty_doc::docx::write::WriteMode::Create,
        Some(&doc.title),
        "en-US",
        &options,
    ) {
        Ok(_) => {
            store.record_export(&out);
            format!(
                "Exported {} to {} (\"{}\", {} sections). Give the user that path; there is no need to repeat the document in the reply.",
                doc.path.file_name().unwrap_or_default().to_string_lossy(),
                out.display(),
                doc.title,
                doc.sections.iter().filter(|s| !s.generated).count()
            )
        }
        Err(kitty_doc::docx::DocxError::Corrupt(e)) => {
            format!("Error: the Word file could not be written: {e}")
        }
        Err(kitty_doc::docx::DocxError::NotFound) => {
            format!(
                "Error: the Word file could not be written at {}.",
                out.display()
            )
        }
    }
}

/// A document by id, or by path when that is what was given.
fn document(store: &Store, which: &str) -> Result<Arc<Document>, String> {
    let w = which.trim();
    if let Some(d) = store.get(w) {
        return Ok(d);
    }
    if let Some(d) = store.by_file_name(w) {
        return Ok(d);
    }
    if w.contains(['/', '\\']) || w.contains('.') {
        return open_path(store, w);
    }
    Err(format!(
        "Error: no open document \"{w}\". Open it with doc_open first (ids are kept for the newest 8 documents)."
    ))
}

#[tool_router]
impl DocIndexServer {
    #[tool(
        name = "doc_open",
        description = "Open a long document (PDF, Word, OpenDocument, PowerPoint, Markdown or text) and see its map: numbered sections with their pages, size and key terms, and what is indexed (tables, figures, defined terms, numbers, dates, names). Use it first, before reading any long document. Then doc_find locates something and doc_read reads a section or passage."
    )]
    pub async fn doc_open(&self, Parameters(req): Parameters<OpenRequest>) -> String {
        let store = self.store.clone();
        offload(move || match open_path(&store, &req.path) {
            Ok(doc) => {
                let mut card = render::open(&doc, req.section.as_deref(), render::MAP_BUDGET);
                if matches!(doc.format, "markdown" | "text") {
                    card.push_str(&format!(
                        "\nTo edit it: doc_write with document \"{}\" (this id, not the file name).",
                        doc.id
                    ));
                }
                card
            }
            Err(e) => e,
        })
        .await
    }

    #[tool(
        name = "doc_find",
        description = "Find where something is in an opened document. Returns pointers, not text: passage ids with their page, section and a one-line snippet. Read the useful ones with doc_read. kind picks an index: text (default; words, or an exact \"phrase\"), terms (defined terms and acronyms), numbers, dates, names, tables, figures, footnotes, references, xrefs. With a kind and no query it lists that index."
    )]
    pub async fn doc_find(&self, Parameters(req): Parameters<FindRequest>) -> String {
        let store = self.store.clone();
        offload(move || {
            let doc = match document(&store, &req.document) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let is_text = req.kind.as_deref().is_none_or(|k| k == "text");
            let limit = req
                .limit
                .map(|n| n.clamp(1, 40) as usize)
                .unwrap_or(if is_text { 8 } else { 15 });
            render::find(&doc, req.query.as_deref(), req.kind.as_deref(), limit)
        })
        .await
    }

    #[tool(
        name = "doc_read",
        description = "Read part of an opened document: a section (\"s2.1\") or a run of sections (\"s2-s5\"), passages (\"p12,p40\" or \"p12-p15\", each with the passage either side), or \"next\" to continue after the last read. Every passage is labelled with its id, page and section, for citing. To read a whole document, read \"s1\", then \"next\" until it says the end."
    )]
    pub async fn doc_read(&self, Parameters(req): Parameters<ReadRequest>) -> String {
        let store = self.store.clone();
        offload(move || {
            let doc = match document(&store, &req.document) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let mut cursor = store.cursor(&doc.id);
            let out = render::read(
                &doc,
                &req.target,
                req.context.map(|c| c.min(5) as usize).unwrap_or(1),
                req.max_tokens
                    .map(|n| n as usize)
                    .unwrap_or(render::READ_DEFAULT),
                &mut cursor,
            );
            store.set_cursor(&doc.id, cursor);
            out
        })
        .await
    }
}

#[tool_router(router = write_router)]
impl DocIndexServer {
    #[tool(
        name = "doc_write",
        description = "Write a Markdown draft one section at a time, so each call carries only that section. A new path creates the file: start with the title line (\"# Title\") and the section headings (\"## …\"), then fill one section per call by its id. To add to a section, use target \"end of s3\" (or \"start of s3\") and send only the new text: never resend a section to add to it. A section id (\"s3\") replaces that section; \"after s3\", \"before s3\", \"start\" or \"end\" insert a new one. Returns the outline with section ids, never the text. For Word, write the draft then call doc_export."
    )]
    pub async fn doc_write(&self, Parameters(req): Parameters<WriteRequest>) -> String {
        let store = self.store.clone();
        offload(move || {
            write_section(
                &store,
                &req.document,
                req.target.as_deref().unwrap_or("end"),
                &req.text,
            )
        })
        .await
    }

    #[tool(
        name = "doc_export",
        description = "Turn a Markdown draft into a Word document (.docx), with headings, lists, tables and links styled and accessible. Carries no text: it reads the draft. Beside the draft by default. Will not overwrite a file it did not write unless replace is true."
    )]
    pub async fn doc_export(&self, Parameters(req): Parameters<ExportRequest>) -> String {
        let store = self.store.clone();
        offload(move || export(&store, &req)).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for DocIndexServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_sent_together_both_land() {
        let dir = std::env::temp_dir().join(format!("docindex-server-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("draft.md");
        std::fs::write(
            &path,
            "# T\n\n## A\n\nAlpha.\n\n## B\n\nBeta.\n\n## C\n\nGamma.\n",
        )
        .unwrap();
        let p = path.to_string_lossy().into_owned();
        let store = Arc::new(Store::default());
        store.open(&path).unwrap();
        let jobs: Vec<_> = [("s1", "One."), ("after s3", "Four.")]
            .into_iter()
            .map(|(t, x)| {
                let (store, p) = (store.clone(), p.clone());
                std::thread::spawn(move || write_section(&store, &p, t, x))
            })
            .collect();
        for j in jobs {
            let r = j.join().unwrap();
            assert!(!r.starts_with("Error"), "{r}");
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(text.contains("## A\n\nOne."), "{text}");
        assert!(text.contains("Gamma.\n\nFour."), "{text}");
    }
}

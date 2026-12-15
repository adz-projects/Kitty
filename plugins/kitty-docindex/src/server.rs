//! The MCP server: `doc_open`, `doc_find`, `doc_read`.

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
            tool_router: Self::tool_router(),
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
            Ok(doc) => render::open(&doc, req.section.as_deref(), render::MAP_BUDGET),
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

#[tool_handler(router = self.tool_router)]
impl ServerHandler for DocIndexServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }
}

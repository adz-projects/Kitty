//! `doc_open`, `doc_find` and `doc_read`: a long document as a map and
//! numbered passages. kitty-docindex does the reading and the wording; this
//! file decides which file a call means and whether the session may read it.

use std::path::Path;
use std::sync::{Arc, LazyLock};

use kitty_docindex::document::Document;
use kitty_docindex::library::{Library, Meta, Scope};
use kitty_docindex::render;
use serde_json::Value;

use crate::envelope::{error_response, DOWNLOAD_SOURCES_FILE};
use crate::paths::{allowed_roots_hint, path_within_allowed, resolve};

/// One for the process: a desktop server answers every chat, and the memory
/// its documents take is bounded over all of them.
static LIBRARY: LazyLock<Library> = LazyLock::new(Library::default);

fn scope() -> Scope {
    Scope::new(crate::config::current().chat_dir())
}

/// The title and address kitty-web logged for a file in this chat's
/// downloads (the newest line for that name).
fn download_meta(path: &Path) -> Meta {
    let downloads = super::downloads_dir();
    if path.parent() != Some(downloads.as_path()) {
        return Meta::default();
    }
    let (Some(chat), Some(name)) = (
        downloads.parent(),
        path.file_name().and_then(|n| n.to_str()),
    ) else {
        return Meta::default();
    };
    let Ok(log) = std::fs::read_to_string(chat.join(DOWNLOAD_SOURCES_FILE)) else {
        return Meta::default();
    };
    log.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["file"] == name)
        .map(|v| Meta {
            title: v["title"].as_str().map(str::to_string),
            url: v["url"].as_str().map(str::to_string),
        })
        .unwrap_or_default()
}

/// The document in the file at `path`, if the session may read it. Checked on
/// every call: a grant can be withdrawn, and a path can come from a log.
fn open_checked(path: &Path, meta: Option<Meta>) -> Result<Arc<Document>, String> {
    let shown = path.to_string_lossy();
    if !path_within_allowed(path) {
        return Err(error_response(
            "PATH_OUTSIDE_HOME",
            "Path is outside the directories this session may access",
            Some(&shown),
            Some(&allowed_roots_hint()),
        ));
    }
    if !path.is_file() {
        // The model often gives a bare name, which the engine takes to be in
        // the chat's folder; the file may be among its downloads.
        let download = path
            .file_name()
            .map(|n| super::downloads_dir().join(n))
            .filter(|p| p != path && path_within_allowed(p) && p.is_file());
        let hint = download.map(|p| format!("A file of that name is at {}.", p.display()));
        return Err(error_response(
            "DOCUMENT_NOT_FOUND",
            "No file at that path.",
            Some(&shown),
            hint.as_deref(),
        ));
    }
    let meta = meta.unwrap_or_else(|| download_meta(path));
    LIBRARY.open(&scope(), path, meta).map_err(|e| {
        error_response(
            "DOCUMENT_UNREADABLE",
            &e,
            Some(&shown),
            Some(
                "For code, JSON or CSV use lean_file_read; for a spreadsheet, lean_excel_inspect.",
            ),
        )
    })
}

/// The document `which` names (an id, the file's name, or its path), and a
/// line to put first when the file has changed since that id was given.
fn document(which: &str) -> Result<(Arc<Document>, String), String> {
    let which = which.trim();
    if let Some(r) = LIBRARY.find(&scope(), which) {
        let doc = open_checked(&r.path, Some(r.meta))?;
        let note = if doc.id != r.id && which == r.id {
            format!(
                "The file has changed since {} was opened. It is now document {}, and its section and passage ids may have moved.\n\n",
                r.id, doc.id
            )
        } else {
            String::new()
        };
        return Ok((doc, note));
    }
    if which.contains(['/', '\\']) {
        return open_checked(&resolve(which), None).map(|d| (d, String::new()));
    }
    Err(error_response(
        "DOCUMENT_ID_NOT_FOUND",
        &format!("No document \"{which}\" has been opened in this chat."),
        None,
        Some("Open it with doc_open and its full path, and use the id that returns. An id from lean_file_read, lean_pdf_read_text or lean_word_read_text goes to lean_doc_search and lean_doc_read_chunk instead."),
    ))
}

pub fn open(path: &str, section: Option<&str>) -> String {
    match open_checked(&resolve(path.trim()), None) {
        Ok(doc) => render::open(&doc, section, render::MAP_BUDGET),
        Err(e) => e,
    }
}

pub fn find(which: &str, query: Option<&str>, kind: Option<&str>, limit: Option<u32>) -> String {
    let (doc, note) = match document(which) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let is_text = kind.is_none_or(|k| k.trim().is_empty() || k.trim() == "text");
    let limit = limit
        .map(|n| n.clamp(1, 40) as usize)
        .unwrap_or(if is_text { 8 } else { 15 });
    note + &render::find(&doc, query, kind, limit)
}

pub fn read(which: &str, target: &str, context: Option<u32>, max_tokens: Option<u32>) -> String {
    let (doc, note) = match document(which) {
        Ok(d) => d,
        Err(e) => return e,
    };
    match LIBRARY.read(
        &scope(),
        &doc,
        target,
        context.unwrap_or(1).min(5) as usize,
        max_tokens.map_or(render::READ_DEFAULT, |n| n as usize),
    ) {
        Ok(text) => note + &text,
        Err(e) => error_response("DOCUMENT_TARGET_NOT_FOUND", &e, None, None),
    }
}

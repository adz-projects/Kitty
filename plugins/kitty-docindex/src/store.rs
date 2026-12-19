//! Built documents, kept in memory for the server's life (the newest few),
//! and each document's reading cursor for `doc_read next`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::document::{self, Document};

const KEEP: usize = 8;

#[derive(Default)]
pub struct Store {
    docs: Mutex<Vec<Arc<Document>>>,
    /// Maps older `document_id`s for a draft path to the latest id for that
    /// path, so edits neither evict open source PDFs nor serve stale reads.
    aliases: Mutex<HashMap<String, String>>,
    cursors: Mutex<HashMap<String, usize>>,
    /// Files doc_export wrote, with their fingerprint then: one still the
    /// same may be written again; one changed since is someone's edit.
    exported: Mutex<HashMap<std::path::PathBuf, String>>,
}

impl Store {
    fn lock_docs(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Document>>> {
        self.docs.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn lock_aliases(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.aliases.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn lock_cursors(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> {
        self.cursors.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn lock_exported(&self) -> std::sync::MutexGuard<'_, HashMap<std::path::PathBuf, String>> {
        self.exported.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The document at `path`, built if it is new or has changed.
    pub fn open(&self, path: &Path) -> Result<Arc<Document>, String> {
        let id = document::document_id(path)?;
        if let Some(d) = self.get_exact(&id) {
            return Ok(d);
        }
        let doc = Arc::new(document::build(path)?);
        let mut docs = self.lock_docs();
        let mut aliases = self.lock_aliases();
        // Replace any prior cached version of the same path (keeps the cache
        // bounded to `KEEP` distinct files instead of 8 obsolete draft versions).
        let replaced: Vec<String> = docs
            .iter()
            .filter(|d| d.id == id || d.path == doc.path)
            .map(|d| d.id.clone())
            .collect();
        docs.retain(|d| d.id != id && d.path != doc.path);
        for old in replaced {
            if old != id {
                aliases.insert(old, id.clone());
            }
        }
        docs.push(doc.clone());
        if docs.len() > KEEP {
            let gone = docs.remove(0);
            self.lock_cursors().remove(&gone.id);
            aliases.retain(|_, v| v != &gone.id);
        }
        Ok(doc)
    }

    fn get_exact(&self, id: &str) -> Option<Arc<Document>> {
        let mut docs = self.lock_docs();
        let pos = docs.iter().position(|d| d.id == id)?;
        let d = docs.remove(pos);
        docs.push(d.clone());
        Some(d)
    }

    pub fn get(&self, id: &str) -> Option<Arc<Document>> {
        if let Some(d) = self.get_exact(id) {
            return Some(d);
        }
        // Follow aliases from superseded draft revisions (bounded hops).
        let mut cur = id.to_string();
        let aliases = self.lock_aliases();
        for _ in 0..8 {
            let Some(next) = aliases.get(&cur) else {
                break;
            };
            cur = next.clone();
            if let Some(d) = self.get_exact(&cur) {
                return Some(d);
            }
        }
        None
    }

    /// An open document by its file name alone ("report.pdf"), when exactly
    /// one open document has that name.
    pub fn by_file_name(&self, name: &str) -> Option<Arc<Document>> {
        let id = {
            let docs = self.lock_docs();
            let hits: Vec<&Arc<Document>> = docs
                .iter()
                .filter(|d| {
                    d.path
                        .file_name()
                        .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(name))
                })
                .collect();
            let newest = hits.last()?;
            if hits.iter().any(|d| d.path != newest.path) {
                return None;
            }
            newest.id.clone()
        };
        self.get(&id)
    }

    pub fn exported_unchanged(&self, path: &Path) -> bool {
        let Ok(now) = document::document_id(path) else {
            return false;
        };
        self.lock_exported()
            .get(path)
            .is_some_and(|id| *id == now)
    }

    pub fn record_export(&self, path: &Path) {
        if let Ok(id) = document::document_id(path) {
            self.lock_exported().insert(path.to_path_buf(), id);
        }
    }

    pub fn cursor(&self, id: &str) -> Option<usize> {
        self.lock_cursors().get(id).copied()
    }

    pub fn set_cursor(&self, id: &str, at: Option<usize>) {
        if let Some(at) = at {
            self.lock_cursors().insert(id.to_string(), at);
        }
    }
}

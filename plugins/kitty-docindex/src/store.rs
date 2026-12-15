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
    cursors: Mutex<HashMap<String, usize>>,
    /// Files doc_export wrote, with their fingerprint then: one still the
    /// same may be written again; one changed since is someone's edit.
    exported: Mutex<HashMap<std::path::PathBuf, String>>,
}

impl Store {
    /// The document at `path`, built if it is new or has changed.
    pub fn open(&self, path: &Path) -> Result<Arc<Document>, String> {
        let id = document::document_id(path)?;
        if let Some(d) = self.get(&id) {
            return Ok(d);
        }
        let doc = Arc::new(document::build(path)?);
        let mut docs = self.docs.lock().expect("store lock");
        docs.retain(|d| d.id != id);
        docs.push(doc.clone());
        if docs.len() > KEEP {
            let gone = docs.remove(0);
            self.cursors.lock().expect("cursor lock").remove(&gone.id);
        }
        Ok(doc)
    }

    pub fn get(&self, id: &str) -> Option<Arc<Document>> {
        let mut docs = self.docs.lock().expect("store lock");
        let pos = docs.iter().position(|d| d.id == id)?;
        let d = docs.remove(pos);
        docs.push(d.clone());
        Some(d)
    }

    /// An open document by its file name alone ("report.pdf"), when exactly
    /// one open document has that name.
    pub fn by_file_name(&self, name: &str) -> Option<Arc<Document>> {
        let id = {
            let docs = self.docs.lock().expect("store lock");
            let hits: Vec<&Arc<Document>> = docs
                .iter()
                .filter(|d| {
                    d.path
                        .file_name()
                        .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(name))
                })
                .collect();
            // Earlier versions of a file stay open beside its newest; they
            // are one file, and the newest (last) is the one meant.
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
        self.exported
            .lock()
            .expect("export lock")
            .get(path)
            .is_some_and(|id| *id == now)
    }

    pub fn record_export(&self, path: &Path) {
        if let Ok(id) = document::document_id(path) {
            self.exported
                .lock()
                .expect("export lock")
                .insert(path.to_path_buf(), id);
        }
    }

    pub fn cursor(&self, id: &str) -> Option<usize> {
        self.cursors.lock().expect("cursor lock").get(id).copied()
    }

    pub fn set_cursor(&self, id: &str, at: Option<usize>) {
        if let Some(at) = at {
            self.cursors
                .lock()
                .expect("cursor lock")
                .insert(id.to_string(), at);
        }
    }
}

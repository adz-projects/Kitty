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

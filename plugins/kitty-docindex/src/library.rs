//! The documents one process has open, for a host that serves the three
//! reading tools itself (kitty-tools). Everything belongs to a [`Scope`], one
//! chat: an id or a file name is only ever looked up inside it.
//!
//! No path is checked here. [`Library::find`] returns a path and the host
//! decides whether the session may read it before calling
//! [`Library::open`], every time, so a grant that was withdrawn or a line
//! written into the log by hand gets nothing.
//!
//! An index is never written to disk. Each document's id, path, title and
//! address go to a small log in the chat's folder, so an id still works after
//! the index has been dropped from memory or the process has restarted: the
//! file is simply indexed again.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value};

use crate::document::{self, Document};
use crate::render;

/// The log of a chat's opened documents, in the chat's folder.
pub const LOG_FILE: &str = "docindex.jsonl";

/// Most documents held in memory, over all chats.
const MAX_DOCS: usize = 64;
/// Most document text held in memory, over all chats. An index takes a few
/// times its text.
const MAX_TEXT_BYTES: usize = 64 * 1024 * 1024;
/// Reading positions kept (`doc_read` with "next").
const MAX_CURSORS: usize = 256;
/// Opened documents remembered without a log to look them up in.
const MAX_RECORDS: usize = 1024;

/// Whose documents a call sees.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// The chat's folder. `None` for a call no chat was named for, whose
    /// documents are remembered in memory only.
    pub dir: Option<PathBuf>,
}

impl Scope {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self { dir }
    }
    fn key(&self) -> String {
        self.dir
            .as_ref()
            .map(|d| d.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    }
    fn log(&self) -> Option<PathBuf> {
        Some(self.dir.as_ref()?.join(LOG_FILE))
    }
}

/// What the host knows about a file that the file does not say: a saved web
/// page's title and address.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meta {
    pub title: Option<String>,
    pub url: Option<String>,
}

/// A document opened before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: String,
    pub path: PathBuf,
    pub meta: Meta,
}

struct Held {
    scope: String,
    doc: Arc<Document>,
    bytes: usize,
}

/// One lock per scope and document id, held while that document is built.
type BuildLocks = HashMap<(String, String), Arc<Mutex<()>>>;

#[derive(Default)]
pub struct Library {
    /// Least recently used first.
    held: Mutex<Vec<Held>>,
    /// Newest last.
    records: Mutex<Vec<(String, Record)>>,
    /// Newest last: (scope, document id) and the last passage read.
    cursors: Mutex<Vec<((String, String), usize)>>,
    /// One lock a document being indexed, so calls sent together index it
    /// once.
    building: Mutex<BuildLocks>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Library {
    /// The document at `path`, indexed if it is new or has changed. The host
    /// has already decided the session may read it.
    pub fn open(&self, scope: &Scope, path: &Path, meta: Meta) -> Result<Arc<Document>, String> {
        let id = document::document_id(path)?;
        let key = (scope.key(), id.clone());
        if let Some(d) = self.held(&key) {
            self.remember(scope, &d, meta);
            return Ok(d);
        }
        let gate = lock(&self.building).entry(key.clone()).or_default().clone();
        let result = {
            let _turn = lock(&gate);
            match self.held(&key) {
                Some(d) => Ok(d),
                None => document::build_as(path, meta.title.as_deref(), meta.url.as_deref())
                    .map(|d| self.hold(&key.0, Arc::new(d))),
            }
        };
        lock(&self.building).remove(&key);
        let doc = result?;
        self.remember(scope, &doc, meta);
        Ok(doc)
    }

    fn held(&self, key: &(String, String)) -> Option<Arc<Document>> {
        let mut held = lock(&self.held);
        let at = held
            .iter()
            .position(|h| h.scope == key.0 && h.doc.id == key.1)?;
        let h = held.remove(at);
        let doc = h.doc.clone();
        held.push(h);
        Some(doc)
    }

    fn hold(&self, scope: &str, doc: Arc<Document>) -> Arc<Document> {
        let bytes = doc.passages.iter().map(|p| p.md.len()).sum();
        let mut held = lock(&self.held);
        // An earlier version of the same file is of no more use.
        held.retain(|h| !(h.scope == scope && h.doc.path == doc.path));
        held.push(Held {
            scope: scope.to_string(),
            doc: doc.clone(),
            bytes,
        });
        let mut total: usize = held.iter().map(|h| h.bytes).sum();
        while held.len() > 1 && (held.len() > MAX_DOCS || total > MAX_TEXT_BYTES) {
            total -= held.remove(0).bytes;
        }
        doc
    }

    /// Note that this chat opened `doc`, in memory and in the chat's log.
    fn remember(&self, scope: &Scope, doc: &Document, meta: Meta) {
        if self.by_id(scope, &doc.id).is_some() {
            return;
        }
        let record = Record {
            id: doc.id.clone(),
            path: doc.path.clone(),
            meta,
        };
        if let Some(log) = scope.log() {
            let line = json!({
                "id": record.id,
                "path": record.path.to_string_lossy(),
                "title": record.meta.title,
                "url": record.meta.url,
            });
            // Best effort: without the log the id works until the restart.
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .and_then(|mut f| f.write_all(format!("{line}\n").as_bytes()));
        }
        let mut records = lock(&self.records);
        records.push((scope.key(), record));
        if records.len() > MAX_RECORDS {
            records.remove(0);
        }
    }

    /// This chat's opened documents, newest last.
    fn recorded(&self, scope: &Scope) -> Vec<Record> {
        let mut out: Vec<Record> = scope
            .log()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|log| log.lines().filter_map(parse_record).collect())
            .unwrap_or_default();
        let key = scope.key();
        for (s, r) in lock(&self.records).iter() {
            if *s == key && !out.iter().any(|o| o.id == r.id) {
                out.push(r.clone());
            }
        }
        out
    }

    fn by_id(&self, scope: &Scope, id: &str) -> Option<Record> {
        let key = scope.key();
        let known = lock(&self.records)
            .iter()
            .rev()
            .find(|(s, r)| *s == key && r.id == id)
            .map(|(_, r)| r.clone());
        known.or_else(|| self.recorded(scope).into_iter().rev().find(|r| r.id == id))
    }

    /// A document this chat opened before, by its id or by its file name when
    /// only one file it opened has that name.
    pub fn find(&self, scope: &Scope, which: &str) -> Option<Record> {
        if let Some(r) = self.by_id(scope, which) {
            return Some(r);
        }
        let named: Vec<Record> = self
            .recorded(scope)
            .into_iter()
            .filter(|r| {
                r.path
                    .file_name()
                    .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(which))
            })
            .collect();
        let newest = named.last()?;
        named
            .iter()
            .all(|r| r.path == newest.path)
            .then(|| newest.clone())
    }

    /// `doc_read`, from and to this chat's place in the document.
    pub fn read(
        &self,
        scope: &Scope,
        doc: &Document,
        target: &str,
        context: usize,
        max_tokens: usize,
    ) -> Result<String, String> {
        render::parse_target(doc, target)?;
        let key = (scope.key(), doc.id.clone());
        let mut at = lock(&self.cursors)
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, at)| *at);
        let out = render::read(doc, target, context, max_tokens, &mut at);
        if let Some(at) = at {
            let mut cursors = lock(&self.cursors);
            cursors.retain(|(k, _)| *k != key);
            cursors.push((key, at));
            if cursors.len() > MAX_CURSORS {
                cursors.remove(0);
            }
        }
        Ok(out)
    }
}

fn parse_record(line: &str) -> Option<Record> {
    let v: Value = serde_json::from_str(line).ok()?;
    let text = |k: &str| v[k].as_str().map(str::to_string);
    Some(Record {
        id: text("id")?,
        path: PathBuf::from(text("path")?),
        meta: Meta {
            title: text("title"),
            url: text("url"),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("dix-lib-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn chat(&self, name: &str) -> Scope {
            let d = self.0.join(name);
            std::fs::create_dir_all(&d).unwrap();
            Scope::new(Some(d))
        }
        fn file(&self, name: &str, body: &str) -> PathBuf {
            let p = self.0.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
            p
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const TEXT: &str =
        "# Tides\n\n## Causes\n\nThe moon pulls the sea.\n\n## Range\n\nFundy reaches 16 metres.\n";

    #[test]
    fn an_id_outlives_the_memory_and_the_process() {
        let d = Dir::new("ids");
        let chat = d.chat("c1");
        let first = d.file("first.md", TEXT);
        let lib = Library::default();
        let id = lib.open(&chat, &first, Meta::default()).unwrap().id.clone();
        for i in 0..MAX_DOCS + 5 {
            let p = d.file(&format!("n{i}.md"), &format!("# N{i}\n\nText {i}.\n"));
            lib.open(&chat, &p, Meta::default()).unwrap();
        }
        assert!(lock(&lib.held).len() <= MAX_DOCS);
        assert_eq!(lib.find(&chat, &id).unwrap().path, first);
        // Another process, or this one restarted.
        let r = Library::default().find(&chat, &id).unwrap();
        assert_eq!(r.path, first);
        assert_eq!(
            Library::default().open(&chat, &r.path, r.meta).unwrap().id,
            id
        );
    }

    #[test]
    fn chats_do_not_see_each_others_documents() {
        let d = Dir::new("chats");
        let (one, two) = (d.chat("c1"), d.chat("c2"));
        let a = d.file("a/index.md", TEXT);
        let b = d.file("b/index.md", "# Other\n\nSomething else.\n");
        let lib = Library::default();
        let ida = lib.open(&one, &a, Meta::default()).unwrap().id.clone();
        assert!(lib.find(&two, &ida).is_none());
        assert!(lib.find(&two, "index.md").is_none());
        lib.open(&two, &b, Meta::default()).unwrap();
        assert_eq!(lib.find(&one, "index.md").unwrap().path, a);
        assert_eq!(lib.find(&two, "INDEX.md").unwrap().path, b);
        // Two files of one name in one chat: the name says neither.
        lib.open(&one, &b, Meta::default()).unwrap();
        assert!(lib.find(&one, "index.md").is_none());
    }

    #[test]
    fn a_position_is_kept_while_other_documents_are_read() {
        let d = Dir::new("cursor");
        let (chat, other) = (d.chat("c1"), d.chat("c2"));
        let p = d.file("t.md", TEXT);
        let lib = Library::default();
        let doc = lib.open(&chat, &p, Meta::default()).unwrap();
        assert!(lib
            .read(&chat, &doc, "s1", 0, 3000)
            .unwrap()
            .contains("moon"));
        for i in 0..20 {
            let q = d.file(&format!("o{i}.md"), &format!("# O{i}\n\nText.\n"));
            let o = lib.open(&chat, &q, Meta::default()).unwrap();
            lib.read(&chat, &o, "s1", 0, 3000).unwrap();
        }
        let there = lib.open(&other, &p, Meta::default()).unwrap();
        assert!(lib
            .read(&other, &there, "next", 0, 300)
            .unwrap()
            .contains("moon"));
        let next = lib.read(&chat, &doc, "next", 0, 3000).unwrap();
        assert!(next.contains("Fundy") && !next.contains("moon"), "{next}");
        assert!(lib.read(&chat, &doc, "s99", 0, 3000).is_err());
    }

    #[test]
    fn the_text_held_is_bounded_and_the_newest_always_stays() {
        let doc = |n: usize| {
            let d = Dir::new(&format!("size{n}"));
            Arc::new(document::build(&d.file("x.md", TEXT)).unwrap())
        };
        let lib = Library::default();
        lib.hold("a", doc(1));
        lock(&lib.held)[0].bytes = MAX_TEXT_BYTES;
        lib.hold("b", doc(2));
        let held = lock(&lib.held);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].scope, "b");
    }

    #[test]
    fn calls_sent_together_index_a_file_once() {
        let d = Dir::new("together");
        let chat = d.chat("c1");
        let p = d.file("t.md", TEXT);
        let lib = Arc::new(Library::default());
        let jobs: Vec<_> = (0..6)
            .map(|_| {
                let (lib, chat, p) = (lib.clone(), chat.clone(), p.clone());
                std::thread::spawn(move || lib.open(&chat, &p, Meta::default()).unwrap())
            })
            .collect();
        let docs: Vec<_> = jobs.into_iter().map(|j| j.join().unwrap()).collect();
        assert!(docs.iter().all(|x| Arc::ptr_eq(x, &docs[0])));
    }

    #[test]
    fn a_saved_page_shows_its_title_and_address() {
        let d = Dir::new("page");
        let chat = d.chat("c1");
        let p = d.file("page-1a2b.md", "Text with no heading at all.\n");
        let meta = Meta {
            title: Some("Tide tables".into()),
            url: Some("https://example.org/tides".into()),
        };
        let lib = Library::default();
        let doc = lib.open(&chat, &p, meta.clone()).unwrap();
        let card = render::open(&doc, None, render::MAP_BUDGET);
        assert!(card.contains("\"Tide tables\""), "{card}");
        assert!(card.contains("https://example.org/tides"), "{card}");
        assert!(!card.contains("page-1a2b"), "{card}");
        assert!(!card.contains("doc_write"), "{card}");
        assert_eq!(
            Library::default().find(&chat, &doc.id).unwrap().meta,
            meta,
            "the log keeps both"
        );
    }
}

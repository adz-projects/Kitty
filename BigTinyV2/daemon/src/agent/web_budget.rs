//! The web searches and page reads one reply may make, its specialists'
//! included.
//!
//! Most searches come from a few chats that will not stop: in the harness's
//! second baseline one chat made 119 searches and 314 page reads through
//! twelve `researcher` specialists, each with a page limit of its own. So one
//! count covers the whole reply. A specialist joins its parent's.
//!
//! Searches: a nudge at [`NUDGE_AT`], a stop at [`PAUSE_AT`] that is lifted
//! once a file is saved in `outputs/` during the reply, and a stop for the
//! rest of the reply at [`STOP_AT`]. Calls of one step run together, so a
//! step that crosses a line finishes. Page reads keep their own limit
//! (`agent::checkpoint`), over the shared count.
//!
//! A cartridge run is exempt: its stages were tuned with limits of their own.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Weak};

use dashmap::DashMap;

/// Searches after which the reply is asked whether it needs more.
pub const NUDGE_AT: u32 = 6;
/// Searches after which searching closes until a file is saved.
pub const PAUSE_AT: u32 = 10;
/// Searches after which searching closes for the rest of the reply.
pub const STOP_AT: u32 = 20;

/// The budgets of the replies being written, by the session writing them, so
/// a specialist can find its parent's.
static OPEN: LazyLock<DashMap<String, Weak<WebBudget>>> = LazyLock::new(DashMap::new);

#[derive(Debug)]
pub struct WebBudget {
    /// The session whose reply this counts.
    session_id: String,
    exempt: bool,
    searches: AtomicU32,
    pages: AtomicU32,
    saved: AtomicBool,
}

/// Whether a tool searches the web.
pub fn is_search(tool: &str) -> bool {
    matches!(tool, "lean_web_search" | "lean_web_find_document")
}

impl WebBudget {
    /// The budget for a turn of `session_id`: its parent's when it is a
    /// specialist (`parent`) whose parent is still replying, else a new one.
    pub fn begin(session_id: &str, parent: Option<&str>, exempt: bool) -> Arc<Self> {
        let parents = parent.and_then(|p| OPEN.get(p).and_then(|w| w.upgrade()));
        let exempt = exempt || parents.as_ref().is_some_and(|p| p.exempt);
        if let Some(shared) = parents.filter(|_| !exempt) {
            return shared;
        }
        let own = Arc::new(Self {
            session_id: session_id.to_string(),
            exempt,
            searches: AtomicU32::new(0),
            pages: AtomicU32::new(0),
            saved: AtomicBool::new(false),
        });
        OPEN.insert(session_id.to_string(), Arc::downgrade(&own));
        own
    }

    pub fn pages(&self) -> u32 {
        self.pages.load(Ordering::Relaxed)
    }

    /// Counts pages read. Returns the count before and after.
    pub fn add_pages(&self, pages: u32) -> (u32, u32) {
        let before = self.pages.fetch_add(pages, Ordering::Relaxed);
        (before, before + pages)
    }

    /// A file was saved in `outputs/`.
    pub fn note_saved(&self) {
        self.saved.store(true, Ordering::Relaxed);
    }

    fn paused(&self, searches: u32) -> bool {
        searches >= PAUSE_AT && !self.saved.load(Ordering::Relaxed)
    }

    /// The answer to a search made while searching is closed, or `None` to
    /// run it. `can_save`: whether this session could save a file and so
    /// reopen searching.
    pub fn search_refusal(&self, can_save: bool) -> Option<String> {
        let n = self.searches.load(Ordering::Relaxed);
        if self.exempt || !(n >= STOP_AT || self.paused(n)) {
            return None;
        }
        Some(if n >= STOP_AT {
            format!(
                "Not run: searching is closed for the rest of this reply, which has made {n} \
                 searches, any specialists' included. {ANSWER_NOW}"
            )
        } else {
            format!(
                "Not run: searching is closed after {n} searches for this reply, any \
                 specialists' included. {ANSWER_NOW}{}",
                if can_save { REOPENS } else { "" }
            )
        })
    }

    /// Counts a search that ran. Returns the note its result carries when it
    /// reaches one of the lines.
    pub fn note_search(&self, can_save: bool) -> Option<String> {
        let n = self.searches.fetch_add(1, Ordering::Relaxed) + 1;
        if self.exempt {
            return None;
        }
        let note = match n {
            NUDGE_AT => format!(
                "That makes {n} searches for this reply. If what you have answers the question, \
                 answer now and say what you could not confirm. Search again only for something \
                 that would change the answer."
            ),
            PAUSE_AT if self.paused(n) => format!(
                "That makes {n} searches for this reply, and searching is now closed. \
                 {ANSWER_NOW}{}",
                if can_save { REOPENS } else { "" }
            ),
            STOP_AT => {
                format!("That makes {n} searches, the most one reply may make. {ANSWER_NOW}")
            }
            _ => return None,
        };
        Some(format!("\n\n[note] {note}"))
    }
}

const ANSWER_NOW: &str = "Answer now from what you have, and say what you could not confirm.";
/// Only for a reply that is to end in a file, so it does not invite one
/// nobody asked for.
const REOPENS: &str = " If the user asked for a file, save a first version of it in outputs/ and \
                       searching opens again.";

impl Drop for WebBudget {
    fn drop(&mut self) {
        // A later turn of the same session may have opened its own by now.
        OPEN.remove_if(&self.session_id, |_, w| w.strong_count() == 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(b: &WebBudget, times: u32) -> Vec<String> {
        (0..times).filter_map(|_| b.note_search(true)).collect()
    }

    #[test]
    fn nudges_at_6_and_closes_at_10_until_a_file_is_saved() {
        let b = WebBudget::begin("wb-lines", None, false);
        assert!(search(&b, 5).is_empty());
        let nudge = search(&b, 1);
        assert!(nudge[0].contains("6 searches"), "{nudge:?}");
        assert!(b.search_refusal(true).is_none());
        let closing = search(&b, 4);
        assert_eq!(closing.len(), 1);
        assert!(closing[0].contains("now closed"), "{closing:?}");
        assert!(b.search_refusal(true).unwrap().contains("outputs/"));
        assert!(!b.search_refusal(false).unwrap().contains("outputs/"));

        b.note_saved();
        assert!(b.search_refusal(true).is_none());
        assert_eq!(search(&b, 10).len(), 1);
        // Nothing reopens it now, and it does not suggest otherwise.
        let stop = b.search_refusal(true).unwrap();
        assert!(!stop.contains("outputs/"), "{stop}");
    }

    #[test]
    fn a_file_saved_early_skips_the_stop_at_10() {
        let b = WebBudget::begin("wb-early", None, false);
        b.note_saved();
        assert_eq!(search(&b, 10).len(), 1, "the nudge at 6 alone");
        assert!(b.search_refusal(true).is_none());
    }

    #[test]
    fn specialists_share_their_parents_count() {
        let parent = WebBudget::begin("wb-parent", None, false);
        let a = WebBudget::begin("wb-a", Some("wb-parent"), false);
        let b = WebBudget::begin("wb-b", Some("wb-parent"), false);
        search(&a, 5);
        search(&b, 5);
        a.add_pages(7);
        assert!(parent.search_refusal(true).is_some());
        assert_eq!(b.pages(), 7);
        // An unrelated chat has its own.
        assert!(WebBudget::begin("wb-other", None, false)
            .search_refusal(true)
            .is_none());
    }

    #[test]
    fn each_reply_starts_afresh() {
        let first = WebBudget::begin("wb-turns", None, false);
        search(&first, 20);
        let second = WebBudget::begin("wb-turns", None, false);
        assert!(second.search_refusal(true).is_none());
        // The first reply's end leaves the second's in place.
        drop(first);
        let child = WebBudget::begin("wb-turns-child", Some("wb-turns"), false);
        search(&child, 10);
        assert!(second.search_refusal(true).is_some());
        drop((second, child));
        assert!(OPEN.get("wb-turns").is_none());
    }

    #[test]
    fn a_cartridge_run_and_its_specialists_are_exempt() {
        let run = WebBudget::begin("wb-run", None, true);
        let child = WebBudget::begin("wb-run-child", Some("wb-run"), false);
        assert!(search(&run, 30).is_empty());
        assert!(search(&child, 30).is_empty());
        assert!(run.search_refusal(true).is_none());
        assert!(child.search_refusal(true).is_none());
        // As before, each counts its own pages.
        child.add_pages(3);
        assert_eq!(run.pages(), 0);
    }
}

//! The web searches and page reads one reply may make, its specialists'
//! included.
//!
//! Most searches come from a few chats that will not stop: in the harness's
//! second baseline one chat made 119 searches and 314 page reads through
//! twelve `researcher` specialists, each with a page limit of its own. So one
//! count covers the whole reply. A specialist joins its parent's.
//!
//! Searches: up to [`FIRST_STEP_MAX_SEARCHES`] in the first search step and
//! [`NEXT_STEP_MAX_SEARCHES`] per step thereafter, with a nudge after the
//! first search step, a nudge at [`NUDGE_AT`], a stop at [`PAUSE_AT`] that is
//! lifted once a file is saved in `outputs/` during the reply, and a stop for
//! the rest of the reply at [`STOP_AT`]. Admitted calls of one step run
//! together, so a step that crosses a line finishes, and one note follows its
//! last result. Page reads keep their own limit (`agent::checkpoint`), over
//! the shared count.
//!
//! The budget also remembers what the searches found and which of it was read
//! ([`Sources`]), so the notes state facts: how many results there are and how
//! many were read, and, just before the answer ([`WebBudget::answer_note`]),
//! which pages never loaded.
//!
//! A cartridge run is exempt: its stages were tuned with limits of their own.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};

use dashmap::DashMap;
use serde_json::Value;

/// Most parallel searches admitted in the reply's first search step.
pub const FIRST_STEP_MAX_SEARCHES: usize = 3;
/// Most parallel searches admitted in each search step after the first.
pub const NEXT_STEP_MAX_SEARCHES: usize = 2;
/// Searches after which the reply is asked whether it needs more.
pub const NUDGE_AT: u32 = 5;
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
    sources: Mutex<Sources>,
}

/// A page the searches returned.
#[derive(Debug)]
struct Found {
    url: String,
    /// Its place in the order results came.
    order: usize,
}

/// What the reply's searches found, and what became of it. Keyed by
/// [`page_key`].
#[derive(Debug, Default)]
struct Sources {
    found: HashMap<String, Found>,
    read: HashSet<String>,
    failed: HashSet<String>,
}

/// Most pages that did not load that [`WebBudget::answer_note`] names.
const MAX_FAILED_NAMED: usize = 3;

/// An address without what does not change the page: scheme, `www.`, fragment,
/// closing slash.
fn page_key(url: &str) -> String {
    let u = url.trim().to_ascii_lowercase();
    let u = u.split('#').next().unwrap_or_default();
    let u = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))
        .unwrap_or(u);
    u.strip_prefix("www.")
        .unwrap_or(u)
        .trim_end_matches('/')
        .to_string()
}

/// The addresses in a search's reply: every listed object's `url`.
fn collect_results(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Array(list) => {
            for v in list {
                match v.get("url").and_then(Value::as_str) {
                    Some(url) => out.push(url.to_string()),
                    None => collect_results(v, out),
                }
            }
        }
        Value::Object(map) => map.values().for_each(|v| collect_results(v, out)),
        _ => {}
    }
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
            sources: Mutex::default(),
        });
        OPEN.insert(session_id.to_string(), Arc::downgrade(&own));
        own
    }

    pub fn searches(&self) -> u32 {
        self.searches.load(Ordering::Relaxed)
    }

    /// Snapshots whether this is the reply's first search step and the max
    /// parallel searches the step may run (`None` when exempt). One atomic
    /// load keeps both decisions consistent if a specialist shares the budget.
    pub fn begin_search_step(&self) -> (bool, Option<usize>) {
        let first_step = self.searches() == 0;
        let limit = (!self.exempt).then_some(if first_step {
            FIRST_STEP_MAX_SEARCHES
        } else {
            NEXT_STEP_MAX_SEARCHES
        });
        (first_step, limit)
    }

    /// The refusal returned for extra searches in a step that already reached
    /// its per-step limit from [`Self::begin_search_step`].
    pub fn step_limit_refusal(first_step: bool, limit: usize) -> String {
        let when = if first_step {
            ""
        } else {
            " after the first search step"
        };
        format!(
            "Not run: at most {limit} web searches at a time{when}. Read the results that ran, \
             then shape your next queries from what you learned."
        )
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

    fn sources(&self) -> MutexGuard<'_, Sources> {
        self.sources.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts a search that ran and remembers what `result` lists. Returns the
    /// count, for [`Self::search_note`].
    pub fn count_search(&self, result: &str) -> u32 {
        let mut listed = Vec::new();
        if let Ok(v) = serde_json::from_str::<Value>(result) {
            collect_results(&v["data"], &mut listed);
        }
        let mut s = self.sources();
        for url in listed {
            let key = page_key(&url);
            if !key.is_empty() {
                let order = s.found.len();
                s.found.entry(key).or_insert(Found { url, order });
            }
        }
        drop(s);
        self.searches.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Remembers which of `urls`, asked for in one read, loaded.
    pub fn note_read(&self, urls: &[String], result: &str) {
        let Ok(v) = serde_json::from_str::<Value>(result) else {
            return;
        };
        let loaded = |v: &Value| v.get("status").and_then(Value::as_str) == Some("success");
        let pages = [&v["data"]["pages"], &v["data"], &v["pages"]]
            .into_iter()
            .find_map(Value::as_array);
        let outcomes: Vec<(String, bool)> = match pages {
            // Read together, each page has its own status.
            Some(pages) if urls.len() > 1 => pages
                .iter()
                .filter_map(|p| {
                    let one = p.get("result").unwrap_or(p);
                    Some((page_key(p.get("url")?.as_str()?), loaded(one)))
                })
                .collect(),
            _ => urls.iter().map(|u| (page_key(u), loaded(&v))).collect(),
        };
        let mut s = self.sources();
        for (key, ok) in outcomes {
            if ok {
                s.failed.remove(&key);
                s.read.insert(key);
            } else if !s.read.contains(&key) {
                s.failed.insert(key);
            }
        }
    }

    /// `35 results so far and you have read 2`: distinct pages the searches
    /// returned, and how many of those loaded when opened.
    fn results_line(&self) -> Option<(usize, usize)> {
        let s = self.sources();
        let read = s.found.keys().filter(|k| s.read.contains(*k)).count();
        (!s.found.is_empty()).then_some((s.found.len(), read))
    }

    /// The note after a step whose searches brought the counts `counts`, when
    /// one of them reached a line (or on the reply's first search step). The
    /// furthest line speaks for the step.
    pub fn search_note(&self, counts: &[u32], first_step: bool, can_save: bool) -> Option<String> {
        if self.exempt {
            return None;
        }
        let note = if counts.contains(&STOP_AT) {
            format!("That makes {STOP_AT} searches, the most one reply may make. {ANSWER_NOW}")
        } else if counts.contains(&PAUSE_AT) && self.paused(PAUSE_AT) {
            let have = self.results_line().map_or(String::new(), |(n, read)| {
                format!(" Your searches have returned {n} results and you have read {read}.")
            });
            format!(
                "Searching is now closed.{have} If you already have enough information, answer \
                 now. If you need more, read the 3 - 5 most relevant results you have not yet \
                 read, then answer. Skip results that look irrelevant. In your answer, say what \
                 you could not confirm.{}",
                if can_save { REOPENS } else { "" }
            )
        } else if counts.contains(&NUDGE_AT) {
            let have = self.results_line().map_or(String::new(), |(n, read)| {
                format!(" Your searches have returned {n} results so far and you have read {read}.")
            });
            format!(
                "Before you search again, check the results you already have.{have} If you \
                 already have enough information, answer now. If you need more, start by reading \
                 the one or two most relevant of these results. Search again only if absolutely \
                 necessary. Skip results that look irrelevant."
            )
        } else if first_step && !counts.is_empty() {
            FIRST_STEP_NUDGE.to_string()
        } else {
            return None;
        };
        Some(format!("\n\n[note] {note}"))
    }

    /// The note just before the answer, when the plan's last step is done, for
    /// a reply that searched: a check that the answer covers the whole
    /// question, and the results that never loaded.
    pub fn answer_note(&self) -> Option<String> {
        if self.exempt || self.searches.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let s = self.sources();
        let mut failed: Vec<&Found> = s
            .found
            .iter()
            .filter(|(k, _)| s.failed.contains(*k))
            .map(|(_, f)| f)
            .collect();
        failed.sort_by_key(|f| f.order);
        let mut note = format!("\n\n[note] {COVER_ALL}");
        if !failed.is_empty() {
            let urls: Vec<&str> = failed
                .iter()
                .take(MAX_FAILED_NAMED)
                .map(|f| f.url.as_str())
                .collect();
            note.push_str(&format!(
                "\nSeen only as excerpts, because the page did not load: {}. Don't cite these as \
                 pages you read.",
                urls.join(", ")
            ));
        }
        Some(note)
    }
}

const FIRST_STEP_NUDGE: &str = "Read your results (and open the best 3-4 pages if snippets \
                                aren't enough). If they give you enough information to respond to \
                                the prompt, answer now. If not, use what you learned from this \
                                search to shape your next queries — at most 2 searches at a time. \
                                Do not search blindly.";
/// Half the answers in the trial skipped one of two options the user named.
const COVER_ALL: &str = "Before you answer, reread the user's message. Answer every question in \
                         it, for each option the user named. Where you found no figure, give an \
                         estimate and say what it rests on, or say what you could not confirm.";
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
    use serde_json::json;

    fn search(b: &WebBudget, times: u32) -> Vec<String> {
        (0..times)
            .filter_map(|_| {
                let first_step = b.searches() == 0;
                b.search_note(&[b.count_search("{}")], first_step, true)
            })
            .collect()
    }

    fn results(urls: &[&str]) -> String {
        let data: Vec<Value> = urls
            .iter()
            .map(|u| json!({"url": u, "title": "t", "snippet": "s"}))
            .collect();
        json!({"status": "success", "data": data}).to_string()
    }

    #[test]
    fn the_notes_count_distinct_results_and_pages_that_loaded() {
        let b = WebBudget::begin("wb-counts", None, false);
        let page = json!({"status": "success", "data": "text"}).to_string();
        let error = json!({"status": "error", "error_code": "X"}).to_string();
        for i in 0..4 {
            b.count_search(&results(&[
                "https://www.same.org/a/",
                &format!("https://{i}.org"),
            ]));
        }
        b.note_read(&["http://same.org/a#top".into()], &page);
        b.note_read(&["https://1.org".into()], &error);
        // Read, but no search returned it.
        b.note_read(&["https://elsewhere.org".into()], &page);
        let n = b.count_search(&results(&["https://6.org"]));
        let note = b.search_note(&[n], false, true).unwrap();
        assert!(
            note.contains("returned 6 results so far and you have read 1."),
            "{note}"
        );
        assert!(note.contains("one or two most relevant of these"), "{note}");

        // Five at once reach 10: one note, over all of them.
        let counts: Vec<u32> = (0..5)
            .map(|i| b.count_search(&results(&[&format!("https://n{i}.org")])))
            .collect();
        let note = b.search_note(&counts, false, false).unwrap();
        assert!(note.contains("Searching is now closed. Your searches have returned 11 results and you have read 1."), "{note}");
        assert!(!note.contains("outputs/"));
    }

    #[test]
    fn a_step_that_passes_5_and_10_gets_the_closing_note_alone() {
        let b = WebBudget::begin("wb-both", None, false);
        let counts: Vec<u32> = (0..12).map(|_| b.count_search("not json")).collect();
        let note = b.search_note(&counts, true, true).unwrap();
        assert!(note.contains("now closed. If you already have"), "{note}");
        assert!(!note.contains("Before you search again"));
        assert!(!note.contains("best 3-4 pages"));
    }

    #[test]
    fn first_step_crossing_nudge_at_prefers_nudge_at() {
        let b = WebBudget::begin("wb-first-nudge", None, false);
        let note = b.search_note(&[3, 4, 5], true, true).unwrap();
        assert!(note.contains("Before you search again"), "{note}");
        assert!(!note.contains("best 3-4 pages"), "{note}");
    }

    #[test]
    fn before_the_answer_it_asks_for_every_part_and_names_what_did_not_load() {
        let b = WebBudget::begin("wb-answer", None, false);
        assert!(b.answer_note().is_none(), "a reply that never searched");
        b.count_search(&results(&["https://down.org", "https://read.org"]));
        let note = b.answer_note().unwrap();
        assert!(note.contains("each option the user named"), "{note}");
        assert!(!note.contains("did not load"), "{note}");
        let urls = [
            "https://read.org".to_string(),
            "https://down.org".to_string(),
        ];
        // Several pages at once, one of which failed.
        let reply = json!({"status": "success", "data": {"pages": [
            {"url": urls[0], "status": "success", "data": "x"},
            {"url": urls[1], "status": "error"}
        ]}});
        b.note_read(&urls, &reply.to_string());
        let note = b.answer_note().unwrap();
        assert!(note.contains("https://down.org. Don't cite"), "{note}");
        assert!(!note.contains("read.org"), "{note}");
        // A page that loads on a second try is read.
        b.note_read(&urls[1..], r#"{"status": "success", "data": "x"}"#);
        assert!(!b.answer_note().unwrap().contains("did not load"));
    }

    #[test]
    fn nudges_at_first_step_and_5_and_closes_at_10_until_a_file_is_saved() {
        let b = WebBudget::begin("wb-lines", None, false);
        assert_eq!(b.begin_search_step(), (true, Some(FIRST_STEP_MAX_SEARCHES)));
        assert!(b.search_note(&[], true, true).is_none());
        let early = search(&b, 4);
        assert_eq!(early.len(), 1);
        assert!(early[0].contains("best 3-4 pages"), "{early:?}");
        assert_eq!(b.begin_search_step(), (false, Some(NEXT_STEP_MAX_SEARCHES)));
        let first_refusal = WebBudget::step_limit_refusal(true, FIRST_STEP_MAX_SEARCHES);
        assert!(
            first_refusal.contains("at most 3 web searches at a time."),
            "{first_refusal}"
        );
        assert!(
            !first_refusal.contains("after the first"),
            "{first_refusal}"
        );
        let next_refusal = WebBudget::step_limit_refusal(false, NEXT_STEP_MAX_SEARCHES);
        assert!(
            next_refusal.contains("at most 2 web searches at a time after the first search step."),
            "{next_refusal}"
        );
        let nudge = search(&b, 1);
        assert!(nudge[0].contains("Before you search again"), "{nudge:?}");
        assert!(b.search_refusal(true).is_none());
        let closing = search(&b, 5);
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
        assert_eq!(
            search(&b, 10).len(),
            2,
            "the first-step nudge and the nudge at 5"
        );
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
        assert_eq!(run.begin_search_step().1, None);
        assert_eq!(child.begin_search_step().1, None);
        assert!(search(&run, 30).is_empty());
        assert!(search(&child, 30).is_empty());
        assert!(run.search_refusal(true).is_none());
        assert!(child.search_refusal(true).is_none());
        // As before, each counts its own pages.
        child.add_pages(3);
        assert_eq!(run.pages(), 0);
    }
}

//! The 20-step checkpoint and what it tells a model about its turn.
//!
//! In the A/B benchmark the checkpoint was the one message a small model
//! reliably obeyed: it summarized and asked for more steps every time,
//! while a note at the end of a tool result (the old research note) was
//! read past. So the checkpoint carries the turn's facts, worked out here
//! from what the engine can see rather than from what the model remembers:
//! pages read, what is saved in `outputs/`, and how long since that last
//! changed.
//!
//! It also gates web reading. Once a turn has read [`RESEARCH_GATE_PAGES`]
//! pages with nothing saved in `outputs/`, further web reads are refused
//! until something is saved there: draft first, then check. In the benchmark
//! one run read about 240 pages and timed out without writing a word.

use std::path::{Path, PathBuf};

/// Pages read with nothing saved, after which web reading closes until a
/// file is saved in `outputs/` (for small/medium context windows).
pub const RESEARCH_GATE_PAGES: u32 = 30;
/// Higher ceiling for large-context cloud models so legitimate chat-only
/// deep research is not cut off prematurely.
pub const RESEARCH_GATE_PAGES_LARGE: u32 = 80;
/// Context-length threshold above which the larger research gate applies.
pub const LARGE_CONTEXT_TOKENS: i32 = 128_000;

/// Effective page gate for a given context window size.
pub fn gate_pages_for(context_length: i32) -> u32 {
    if context_length >= LARGE_CONTEXT_TOKENS {
        RESEARCH_GATE_PAGES_LARGE
    } else {
        RESEARCH_GATE_PAGES
    }
}

/// Only trim at a checkpoint once projected input reaches this share of the
/// context window, avoiding unnecessary prompt-cache breaks on large windows.
pub const CHECKPOINT_TRIM_TRIGGER_RATIO: f64 = 0.72;

/// At a checkpoint the turn's older tool output is trimmed down to this
/// share of the model's context window (only when it is over it). The
/// model has just summarized its progress, so this is the moment it can
/// least afford to remember the bulk, and every later call resends less.
pub const CHECKPOINT_TRIM_RATIO: f64 = 0.50;

/// Steps without a change in `outputs/` after which the checkpoint says so.
const STALE_STEPS: u32 = 20;

/// Steps after which a turn with nothing saved is told to save a first version.
const NOTHING_SAVED_STEPS: i64 = 40;

/// The tools that read the web, refused while research is closed.
pub fn reads_web(tool: &str) -> bool {
    matches!(
        tool,
        "lean_web_scrape"
            | "lean_web_search"
            | "lean_web_search_read_chunk"
            | "lean_web_find_document"
    )
}

/// Watches the chat's `outputs/` folder from step to step.
#[derive(Debug, Default)]
pub struct OutputsWatch {
    dir: Option<PathBuf>,
    /// (relative name, size, modified) of each file, sorted.
    files: Vec<(String, u64, Option<std::time::SystemTime>)>,
    steps_since_change: u32,
    /// Files or folders under `outputs/` (relative, `/`-separated) that a
    /// `lean_web_scrape` saved: sources, not the deliverable, so they do not
    /// open web reading or count as progress.
    sources: Vec<String>,
}

impl OutputsWatch {
    pub fn new(session_cwd: Option<&str>) -> Self {
        let dir = session_cwd.map(|c| Path::new(c).join("outputs"));
        let mut w = Self {
            dir,
            ..Default::default()
        };
        w.files = w.scan();
        w
    }

    fn scan(&self) -> Vec<(String, u64, Option<std::time::SystemTime>)> {
        let Some(dir) = &self.dir else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut stack = vec![(dir.clone(), 0)];
        while let Some((d, depth)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let Ok(md) = e.metadata() else { continue };
                let p = e.path();
                if md.is_dir() {
                    if depth < 2 {
                        stack.push((p, depth + 1));
                    }
                } else if out.len() < 200 {
                    let name = p
                        .strip_prefix(dir)
                        .unwrap_or(&p)
                        .to_string_lossy()
                        .replace('\\', "/");
                    if !self.is_source(&name) {
                        out.push((name, md.len(), md.modified().ok()));
                    }
                }
            }
        }
        out.sort();
        out
    }

    fn is_source(&self, name: &str) -> bool {
        self.sources.iter().any(|s| {
            name == s
                || (name.len() > s.len()
                    && name.starts_with(s.as_str())
                    && name.as_bytes()[s.len()] == b'/')
        })
    }

    /// Record what a call saved from the web, so it is left out of the
    /// watch: `path` as the call gave it (a file, or a folder for `urls`),
    /// relative to the chat's folder or absolute. Anything outside
    /// `outputs/` is ignored. Call before [`after_step`](Self::after_step).
    pub fn note_scrape_save(&mut self, path: &str) {
        let Some(dir) = &self.dir else {
            return;
        };
        let path = path.trim().replace('\\', "/");
        if path.is_empty() {
            return;
        }
        let given = Path::new(&path);
        let full = if given.is_absolute() {
            given.to_path_buf()
        } else {
            match dir.parent() {
                Some(cwd) => cwd.join(given),
                None => return,
            }
        };
        let full = full.to_string_lossy().replace('\\', "/");
        let dir_s = dir.to_string_lossy().replace('\\', "/");
        let Some(rest) = strip_prefix_ci(&full, &dir_s) else {
            return;
        };
        let rel = rest.trim_matches('/').trim_start_matches("./").to_string();
        if !rel.is_empty() && !self.sources.contains(&rel) {
            self.sources.push(rel);
        }
    }

    /// Account one step. Returns whether `outputs/` changed during it.
    /// Like [`after_step`](Self::after_step), but a step of calls that
    /// cannot write a file skips the folder scan.
    pub fn after_step_of(&mut self, could_write: bool) -> bool {
        if !could_write {
            self.steps_since_change += 1;
            return false;
        }
        self.after_step()
    }

    pub fn after_step(&mut self) -> bool {
        let now = self.scan();
        let changed = now != self.files;
        self.files = now;
        if changed {
            self.steps_since_change = 0;
        } else {
            self.steps_since_change += 1;
        }
        changed
    }

    /// Whether the chat has a folder to save files in.
    pub fn has_folder(&self) -> bool {
        self.dir.is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn steps_since_change(&self) -> u32 {
        self.steps_since_change
    }

    /// Up to five files with their sizes, for the checkpoint.
    fn listing(&self) -> String {
        let mut parts: Vec<String> = self
            .files
            .iter()
            .take(5)
            .map(|(n, size, _)| format!("{n} ({})", human_size(*size)))
            .collect();
        if self.files.len() > 5 {
            parts.push(format!("and {} more", self.files.len() - 5));
        }
        parts.join(", ")
    }
}

/// `s` without `prefix` when it starts with it as a whole path (ASCII case
/// ignored, as Windows paths are).
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    let rest = &s[prefix.len()..];
    (rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

fn human_size(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1} MB", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{} KB", n / 1_000)
    } else {
        format!("{n} bytes")
    }
}

/// Whether a call certainly writes no file: the readers, searches and
/// in-chat tools. Anything else (including tools of other servers, and
/// specialists, which work in the chat's folder) may.
pub fn cannot_write(tool: &str, args: &serde_json::Value) -> bool {
    const READS: &[&str] = &[
        "lean_file_read",
        "lean_file_search",
        "lean_doc_read_chunk",
        "lean_doc_search",
        "doc_open",
        "doc_find",
        "doc_read",
        "lean_word_read_text",
        "lean_word_read_outline",
        "lean_pdf_read_text",
        "lean_pdf_read_outline",
        "lean_excel_inspect",
        "lean_excel_read_rows",
        "lean_analyze_workspace",
        "lean_cache_list",
        "lean_read_image",
        "lean_office_check",
        "lean_web_search",
        "lean_web_search_read_chunk",
        "lean_web_find_document",
        "plan",
        "list_specialists",
        "memorabilia_search",
        "memorabilia_read_item",
        "generate_accessible_table",
        "generate_accessible_chart",
        "generate_accessible_svg",
        "generate_accessible_mermaid",
    ];
    if READS.contains(&tool) {
        return true;
    }
    tool == "lean_web_scrape"
        && args
            .get("path")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|p| p.trim().is_empty())
}

/// Whether web reading is closed for the rest of the turn, for now.
pub fn research_closed_at(pages_read: u32, outputs: &OutputsWatch, gate_pages: u32) -> bool {
    pages_read >= gate_pages && outputs.is_empty() && outputs.dir.is_some()
}

/// Whether web reading is closed for the rest of the turn, for now.
pub fn research_closed(pages_read: u32, outputs: &OutputsWatch) -> bool {
    research_closed_at(pages_read, outputs, RESEARCH_GATE_PAGES)
}

/// The answer to a web read made while research is closed.
pub fn research_closed_refusal(pages_read: u32) -> String {
    format!(
        "Not run: web reading is closed for now. This turn has read {pages_read} web pages \
         and nothing is saved in outputs/ yet. Write the deliverable (or your answer) now \
         from what you have, saying where the sources ran out. Once a file is saved in \
         outputs/ you can read the web again to check facts."
    )
}

/// The note on the web read that closes research.
pub fn research_closing_note_at(
    before: u32,
    after: u32,
    outputs: &OutputsWatch,
    gate_pages: u32,
) -> Option<String> {
    (before < gate_pages && research_closed_at(after, outputs, gate_pages)).then(|| {
        format!(
            "\n\n[note] That makes {after} web pages this turn with nothing saved in outputs/. \
             Web reading is now closed until the deliverable is saved there: write it from \
             what you have. Afterwards you can check facts on the web again."
        )
    })
}

/// The note on the web read that closes research.
pub fn research_closing_note(before: u32, after: u32, outputs: &OutputsWatch) -> Option<String> {
    research_closing_note_at(before, after, outputs, RESEARCH_GATE_PAGES)
}

/// Most pages one `lean_web_scrape` call actually fetches (mirrors kitty-web).
const MAX_PAGES_PER_CALL: usize = 6;

/// Pages a web call reads: the addresses it gives, at most
/// `MAX_PAGES_PER_CALL`.
pub fn pages_in_call(tool: &str, args: &serde_json::Value) -> u32 {
    if tool != "lean_web_scrape" {
        return 0;
    }
    urls_in_call(args).len() as u32
}

/// The addresses a `lean_web_scrape` call fetches: unique and non-empty across
/// `url` and `urls`, capped at `MAX_PAGES_PER_CALL`.
pub fn urls_in_call(args: &serde_json::Value) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let one = args.get("url").into_iter();
    let many = args.get("urls").and_then(serde_json::Value::as_array);
    for u in one
        .chain(many.into_iter().flatten())
        .filter_map(serde_json::Value::as_str)
    {
        let u = u.trim();
        if !u.is_empty() && !seen.iter().any(|s| s == u) {
            seen.push(u.to_string());
        }
    }
    seen.truncate(MAX_PAGES_PER_CALL);
    seen
}

/// The checkpoint message: the turn's facts, advice that follows from them,
/// and the two ways on: answer now, or summarize and ask for more steps.
///
/// `searches` is the turn's searches of any server (`Repeats::searches_line`).
pub fn message_at(
    step: i64,
    pages_read: u32,
    searches: Option<&str>,
    outputs: &OutputsWatch,
    gate_pages: u32,
) -> String {
    let mut lines = vec![format!("[System: Checkpoint after {step} steps.")];
    lines.push(format!("- Web pages read this turn: {pages_read}."));
    if let Some(s) = searches {
        lines.push(format!("- {s}"));
    }
    if outputs.dir.is_some() {
        if outputs.is_empty() {
            lines.push("- Saved in outputs/: nothing yet.".to_string());
        } else {
            lines.push(format!("- Saved in outputs/: {}.", outputs.listing()));
            lines.push(format!(
                "- Steps since a file there last changed: {}.",
                outputs.steps_since_change
            ));
        }
        if research_closed_at(pages_read, outputs, gate_pages) {
            lines.push(
                "Web reading is closed until the deliverable is saved in outputs/. Write it \
                 now from what you have."
                    .to_string(),
            );
        } else if outputs.is_empty() && step >= NOTHING_SAVED_STEPS {
            lines.push(
                "If the task asks for a file, save a first complete version within the next \
                 few steps, then improve it."
                    .to_string(),
            );
        } else if !outputs.is_empty() && outputs.steps_since_change >= STALE_STEPS {
            lines.push(format!(
                "Nothing in outputs/ has changed for {} steps. If the deliverable is finished, \
                 stop checking it and give your final answer; if it is not, change it now.",
                outputs.steps_since_change
            ));
        }
    }
    lines.push(
        "If you have what you need, give your final answer now. If something is missing, \
         summarize your progress in two or three lines, say what remains, and call \
         request_more_steps to continue.]"
            .to_string(),
    );
    lines.join("\n")
}

/// The checkpoint message using the default `RESEARCH_GATE_PAGES` threshold.
pub fn message(step: i64, pages_read: u32, outputs: &OutputsWatch) -> String {
    message_at(step, pages_read, None, outputs, RESEARCH_GATE_PAGES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch(dir: &Path) -> OutputsWatch {
        OutputsWatch::new(Some(dir.to_str().unwrap()))
    }

    #[test]
    fn notices_files_saved_and_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w = watch(tmp.path());
        assert!(w.is_empty());
        assert!(!w.after_step());
        std::fs::create_dir_all(tmp.path().join("outputs")).unwrap();
        std::fs::write(tmp.path().join("outputs/report.docx"), b"abc").unwrap();
        assert!(w.after_step());
        assert!(!w.is_empty());
        assert!(!w.after_step());
        assert_eq!(w.steps_since_change, 1);
        std::fs::write(tmp.path().join("outputs/report.docx"), b"abcdef").unwrap();
        assert!(w.after_step());
        assert_eq!(w.steps_since_change, 0);
    }

    #[test]
    fn a_scraped_source_in_outputs_is_not_the_deliverable() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("outputs");
        std::fs::create_dir_all(out.join("sources")).unwrap();
        let mut w = watch(tmp.path());
        // One file by a relative path, a folder (for `urls`) by an absolute one.
        w.note_scrape_save("outputs/cr_wiley.json");
        w.note_scrape_save(out.join("sources").to_str().unwrap());
        // Outside outputs/: nothing to leave out.
        w.note_scrape_save("work/cr_sage.json");
        std::fs::write(out.join("cr_wiley.json"), b"{}").unwrap();
        std::fs::write(out.join("sources/page-1.md"), b"x").unwrap();
        assert!(!w.after_step(), "sources are not progress");
        assert!(w.is_empty());
        assert!(research_closed(30, &w), "and do not reopen web reading");
        // A name that only starts like a source still counts.
        std::fs::write(out.join("cr_wiley.json.md"), b"draft").unwrap();
        assert!(w.after_step());
        assert!(!research_closed(30, &w));
    }

    #[test]
    fn research_closes_only_with_nothing_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w = watch(tmp.path());
        assert!(!research_closed(29, &w));
        assert!(research_closed(30, &w));
        assert!(research_closing_note(28, 31, &w).is_some());
        assert!(research_closing_note(31, 33, &w).is_none());
        std::fs::create_dir_all(tmp.path().join("outputs")).unwrap();
        std::fs::write(tmp.path().join("outputs/a.xlsx"), b"x").unwrap();
        w.after_step();
        assert!(!research_closed(60, &w));
        // A session with no folder is never gated.
        assert!(!research_closed(99, &OutputsWatch::new(None)));
    }

    #[test]
    fn checkpoint_states_the_facts() {
        let tmp = tempfile::tempdir().unwrap();
        let w = watch(tmp.path());
        let m = message(40, 31, &w);
        assert!(m.contains("Checkpoint after 40 steps"));
        assert!(m.contains("Web pages read this turn: 31"));
        assert!(m.contains("nothing yet"));
        assert!(m.contains("Web reading is closed"));
        assert!(m.contains("request_more_steps"));
        let m = message(40, 3, &w);
        assert!(m.contains("save a first complete version"));
        let none = message(20, 0, &OutputsWatch::new(None));
        assert!(!none.contains("outputs/"));
    }

    #[test]
    fn a_stale_deliverable_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("outputs")).unwrap();
        std::fs::write(tmp.path().join("outputs/plan.xlsx"), vec![0u8; 12_500]).unwrap();
        let mut w = watch(tmp.path());
        for _ in 0..21 {
            w.after_step();
        }
        let m = message(60, 0, &w);
        assert!(m.contains("plan.xlsx (12 KB)"));
        assert!(m.contains("has changed for 21 steps"));
    }

    #[test]
    fn pages_count_scrapes_only() {
        let args = serde_json::json!({"url": "a", "urls": ["b", "c"]});
        assert_eq!(pages_in_call("lean_web_scrape", &args), 3);
        assert_eq!(pages_in_call("lean_web_search", &args), 0);
        assert!(reads_web("lean_web_search"));
        assert!(!reads_web("lean_file_read"));
    }
}

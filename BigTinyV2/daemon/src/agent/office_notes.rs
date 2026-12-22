//! A note on a step's last tool result when a call in that step saved a Word
//! or Excel file that Word or Excel will refuse, or whose formulas end in
//! errors (`office-check`).
//!
//! Models write these files with scripts (PowerShell COM, Python, raw XML)
//! and never open them: in the A/B benchmark a fifth of the workbooks Excel
//! had to repair were handed over as finished, and nothing told the model.
//! The check runs after the step, over the files changed during it, so a
//! script that wrote three workbooks gets one note naming each broken one.
//!
//! Only for an app that has `lean_office_check` (kitty-tools), so the note
//! can point at a tool the model actually has, and other apps sharing the
//! engine see no change.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The tool the note points at, and the gate for the whole feature.
pub const CHECK_TOOL: &str = "lean_office_check";

/// The most files one note names; the rest are counted.
const MAX_FILES: usize = 4;
/// Directory entries visited per step, across all roots.
const MAX_ENTRIES: usize = 4000;
/// Folder depth below each root.
const MAX_DEPTH: usize = 3;
/// The whole check, so a huge workbook cannot hold up the turn.
const TIME_LIMIT: Duration = Duration::from_secs(20);

/// Whether a call to this tool can write a file. Readers, searches and the
/// check itself are left out, so a step of reads costs nothing.
pub fn may_write(tool: &str) -> bool {
    // The workbook writer checks what it writes and says so itself.
    if tool == CHECK_TOOL || tool == "lean_excel_write" {
        return false;
    }
    [
        "write", "append", "replace", "shell", "python", "wasm_run", "execute",
    ]
    .iter()
    .any(|w| tool.contains(w))
}

/// Whether this call, with its arguments, can have written a Word or Excel
/// file. Narrower than [`may_write`]: a file tool aimed at a `.md` or `.py`
/// and a shell read cannot, so a step of those skips the folder walk.
pub fn call_may_write(tool: &str, args: &serde_json::Value) -> bool {
    if !may_write(tool) {
        return false;
    }
    match tool {
        "lean_file_write" | "lean_file_append" | "lean_file_replace_str"
        | "lean_file_replace_lines" => args
            .get("path")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|p| office_check::is_checkable(Path::new(p.trim()))),
        "lean_shell" | "lean_shell_ro" => {
            let Some(cmd) = args.get("command").and_then(serde_json::Value::as_str) else {
                return true;
            };
            let os = shell_policy::Os::current();
            // A read under either `find` is a read under both.
            !(shell_policy::as_read(cmd, os, false).is_ok()
                && shell_policy::as_read(cmd, os, true).is_ok())
        }
        _ => true,
    }
}

/// The note for files under `roots` changed since `since`, or `None` when
/// none was changed or every one is sound.
pub async fn after_step(roots: Vec<PathBuf>, since: SystemTime) -> Option<String> {
    let work = tokio::task::spawn_blocking(move || note(&roots, since));
    match tokio::time::timeout(TIME_LIMIT, work).await {
        Ok(Ok(note)) => note,
        Ok(Err(e)) => {
            tracing::warn!("office check failed: {e}");
            None
        }
        Err(_) => {
            tracing::warn!("office check took over {TIME_LIMIT:?}; skipped");
            None
        }
    }
}

fn note(roots: &[PathBuf], since: SystemTime) -> Option<String> {
    // A second's slack: some file systems keep coarse modification times.
    let since = since.checked_sub(Duration::from_secs(1)).unwrap_or(since);
    let files = changed_files(roots, since);
    let mut lines = Vec::new();
    let mut unchecked = 0;
    for path in &files {
        if lines.len() == MAX_FILES {
            unchecked += 1;
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match office_check::check(path, &office_check::Options::default()) {
            Ok(report) => {
                if let Some(summary) = report.summary(&name) {
                    lines.push(summary);
                }
            }
            Err(e) => tracing::debug!("office check skipped {}: {e}", path.display()),
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut text = String::from("\n\n[Office file check] ");
    text.push_str(&lines.join("\n"));
    if unchecked > 0 {
        text.push_str(&format!("\n({unchecked} more changed files not checked.)"));
    }
    text.push_str(&format!(
        "\nFix these before handing the file over; {CHECK_TOOL} on the file lists every problem and re-checks it."
    ));
    Some(text)
}

/// Word and Excel files under `roots` modified at or after `since`, newest
/// first, skipping Office's own `~$` lock files and hidden folders.
fn changed_files(roots: &[PathBuf], since: SystemTime) -> Vec<PathBuf> {
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
    let mut budget = MAX_ENTRIES;
    let mut seen = std::collections::BTreeSet::new();
    // The chat's folder is usually both the cwd and an allowed folder:
    // walking it twice spent the budget twice.
    let mut walked = std::collections::BTreeSet::new();
    for root in roots {
        if !walked.insert(root.clone()) {
            continue;
        }
        walk(root, 0, since, &mut budget, &mut found, &mut seen);
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.0));
    found.into_iter().map(|(_, p)| p).collect()
}

fn walk(
    dir: &Path,
    depth: usize,
    since: SystemTime,
    budget: &mut usize,
    found: &mut Vec<(SystemTime, PathBuf)>,
    seen: &mut std::collections::BTreeSet<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name.starts_with("~$") || name == "node_modules" {
            continue;
        }
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() {
            if depth < MAX_DEPTH {
                walk(&path, depth + 1, since, budget, found, seen);
            }
        } else if kind.is_file() && office_check::is_checkable(&path) {
            let modified = entry.metadata().and_then(|m| m.modified());
            if let Ok(modified) = modified {
                if modified >= since && seen.insert(path.clone()) {
                    found.push((modified, path));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn which_tools_can_write() {
        for t in [
            "lean_file_write",
            "lean_file_append",
            "lean_file_replace_str",
            "lean_word_write_doc",
            "lean_shell",
            "execute_math_python",
            "wasm_run_module",
        ] {
            assert!(may_write(t), "{t}");
        }
        for t in [
            "lean_file_read",
            "lean_excel_inspect",
            "lean_web_search",
            "lean_excel_write",
            CHECK_TOOL,
        ] {
            assert!(!may_write(t), "{t}");
        }
    }

    #[test]
    fn a_broken_file_saved_in_the_step_gets_a_note_and_an_old_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("outputs");
        std::fs::create_dir(&out).unwrap();
        let since = SystemTime::now();
        // Not a zip at all: the check reports it will not open.
        std::fs::File::create(out.join("report.xlsx"))
            .unwrap()
            .write_all(b"not a workbook")
            .unwrap();
        std::fs::File::create(out.join("~$report.xlsx"))
            .unwrap()
            .write_all(b"lock")
            .unwrap();
        let text = note(&[dir.path().to_path_buf()], since).expect("a note");
        assert!(text.contains("report.xlsx"), "{text}");
        assert!(text.contains(CHECK_TOOL));
        let later = SystemTime::now() + Duration::from_secs(5);
        assert!(note(&[dir.path().to_path_buf()], later).is_none());
    }
}

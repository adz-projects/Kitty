//! `lean_file_search`: find text across the files of a folder, `path:line:
//! text` per match, the same on Windows and Android.
//!
//! A code review in Kitty had no way to do this. It tried `findstr` 15 times
//! (`|` is not "or" to findstr, and `/s` with a bare folder searches nothing),
//! each coming back as an error, and then read whole files to find one
//! function: 188 reads, two turns that ran out of room. One call here answers
//! "where is `resolve_ids` defined, and who calls it".

use std::path::{Path, PathBuf};

use kitty_doc::envelope::{error_response, success_response};
use kitty_doc::paths::{allowed_roots_hint, path_within_allowed, resolve};
use regex::{Regex, RegexBuilder};
use serde_json::json;

/// Matches returned by default, and at most.
const DEFAULT_RESULTS: usize = 80;
const MAX_RESULTS: usize = 400;
/// Files larger than this are skipped: logs and data dumps, not source.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// How many files one search may open, so a search of a home folder ends.
const MAX_FILES: usize = 20_000;
/// A matched line is cut to this many characters.
const LINE_CHARS: usize = 220;

/// Folders no search goes into: tools' and builds' own, never the user's.
const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    ".mypy_cache",
    ".pytest_cache",
    ".tox",
    "dist",
    "build",
    ".next",
    ".idea",
    ".vs",
];

/// A file-name pattern: `*.py`, `*.{py,md}`, `test_*`; matched against the
/// file name only, case-insensitively.
fn glob_regex(glob: &str) -> Option<Regex> {
    let mut re = String::from("^");
    let mut in_brace = false;
    for c in glob.trim().chars() {
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            '{' => {
                in_brace = true;
                re.push('(');
            }
            '}' if in_brace => {
                in_brace = false;
                re.push(')');
            }
            ',' if in_brace => re.push('|'),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    RegexBuilder::new(&re).case_insensitive(true).build().ok()
}

/// Whether the first bytes look like a binary file.
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}

fn collect_files(root: &Path, name_filter: Option<&Regex>, out: &mut Vec<PathBuf>) -> bool {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        // Folders pushed in reverse so they are walked in name order.
        let mut subdirs = Vec::new();
        for e in entries {
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name().to_string_lossy().to_string();
            if ft.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) {
                    subdirs.push(e.path());
                }
            } else if ft.is_file() && name_filter.is_none_or(|re| re.is_match(&name)) {
                if out.len() >= MAX_FILES {
                    return false;
                }
                out.push(e.path());
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }
    true
}

/// The search. `pattern` is literal text unless `regex` is set; matching
/// ignores case unless `case_sensitive`. `path` is a folder or one file
/// (a relative path is the chat's folder's), `glob` limits file names.
pub fn file_search(
    pattern: &str,
    path: Option<&str>,
    glob: Option<&str>,
    regex: bool,
    case_sensitive: bool,
    max_results: Option<i64>,
) -> String {
    if pattern.is_empty() {
        return error_response("INVALID_ARGUMENT", "pattern is empty", None, None);
    }
    let resolved = resolve(path.unwrap_or("."));
    if !path_within_allowed(&resolved) {
        return error_response(
            "PATH_OUTSIDE_HOME",
            "Path is outside the directories this session may access",
            Some(&resolved.to_string_lossy()),
            Some(&allowed_roots_hint()),
        );
    }
    if !resolved.exists() {
        return error_response(
            "FILE_NOT_FOUND",
            "Path does not exist",
            Some(&resolved.to_string_lossy()),
            None,
        );
    }
    let source = if regex {
        pattern.to_string()
    } else {
        regex::escape(pattern)
    };
    let re = match RegexBuilder::new(&source)
        .case_insensitive(!case_sensitive)
        .size_limit(1 << 22)
        .build()
    {
        Ok(re) => re,
        Err(e) => {
            return error_response(
                "INVALID_ARGUMENT",
                "pattern is not a valid regular expression",
                Some(&e.to_string()),
                Some("Use | for alternatives (a|b) and \\ to escape . ( [ { *; or leave regex off to search for the text as written."),
            )
        }
    };
    let name_filter = match glob.filter(|g| !g.trim().is_empty()) {
        Some(g) => match glob_regex(g) {
            Some(r) => Some(r),
            None => {
                return error_response(
                    "INVALID_ARGUMENT",
                    "glob is not a valid file pattern",
                    Some(g),
                    None,
                )
            }
        },
        None => None,
    };
    let limit = max_results
        .map(|n| n.clamp(1, MAX_RESULTS as i64) as usize)
        .unwrap_or(DEFAULT_RESULTS);

    let mut files = Vec::new();
    let complete = if resolved.is_file() {
        files.push(resolved.clone());
        true
    } else {
        collect_files(&resolved, name_filter.as_ref(), &mut files)
    };
    let base = if resolved.is_file() {
        resolved.parent().map(Path::to_path_buf).unwrap_or_default()
    } else {
        resolved.clone()
    };

    let mut matches: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut files_with = 0usize;
    let mut searched = 0usize;
    for f in &files {
        if std::fs::metadata(f)
            .map(|m| m.len() > MAX_FILE_BYTES)
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(f) else {
            continue;
        };
        if looks_binary(&bytes) {
            continue;
        }
        searched += 1;
        let text = String::from_utf8_lossy(&bytes);
        let rel = f
            .strip_prefix(&base)
            .unwrap_or(f)
            .to_string_lossy()
            .replace('\\', "/");
        let mut hit = false;
        for (i, line) in text.lines().enumerate() {
            if !re.is_match(line) {
                continue;
            }
            hit = true;
            total += 1;
            if matches.len() < limit {
                let mut shown: String = line.trim().chars().take(LINE_CHARS).collect();
                if line.trim().chars().count() > LINE_CHARS {
                    shown.push('…');
                }
                matches.push(format!("{rel}:{}: {shown}", i + 1));
            }
        }
        if hit {
            files_with += 1;
        }
    }

    let mut message = if total == 0 {
        format!("No matches in {searched} files.")
    } else if total > matches.len() {
        format!(
            "{total} matches in {files_with} files; the first {} shown. Narrow with glob or a \
             longer pattern, or raise max_results.",
            matches.len()
        )
    } else {
        format!("{total} matches in {files_with} files.")
    };
    if !complete {
        message.push_str(&format!(
            " Stopped after {MAX_FILES} files: search a smaller folder."
        ));
    }
    message.push_str(" Read around a match with lean_file_read start_line/end_line.");
    success_response(
        json!({
            "root": base.to_string_lossy(),
            "matches": matches.join("\n"),
        }),
        Some(&message),
        total > matches.len() || !complete,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kt-search-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("pkg/stages")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/x")).unwrap();
        std::fs::write(
            dir.join("pkg/stages/order.py"),
            "import os\ndef resolve_ids(page):\n    return page\n",
        )
        .unwrap();
        std::fs::write(dir.join("pkg/chain.py"), "x = resolve_ids(p)\n").unwrap();
        std::fs::write(dir.join("pkg/notes.md"), "Resolve_IDS is documented here\n").unwrap();
        std::fs::write(dir.join("node_modules/x/a.py"), "resolve_ids\n").unwrap();
        std::fs::write(dir.join("pkg/blob.bin"), b"resolve_ids\0\0").unwrap();
        dir
    }

    fn data(s: &str) -> serde_json::Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn it_finds_every_use_with_its_line_and_skips_tool_folders_and_binaries() {
        let dir = tree("all");
        let v = data(&file_search(
            "resolve_ids",
            dir.to_str(),
            None,
            false,
            false,
            None,
        ));
        assert_eq!(v["status"], "success", "{v}");
        let m = v["data"]["matches"].as_str().unwrap();
        assert!(
            m.contains("pkg/stages/order.py:2: def resolve_ids(page):"),
            "{m}"
        );
        assert!(m.contains("pkg/chain.py:1: x = resolve_ids(p)"), "{m}");
        assert!(
            m.contains("pkg/notes.md:1:"),
            "case is ignored by default: {m}"
        );
        assert!(
            !m.contains("node_modules") && !m.contains("blob.bin"),
            "{m}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_regex_and_case_narrow_the_search() {
        let dir = tree("glob");
        let v = data(&file_search(
            "def (resolve|apply)_ids",
            dir.to_str(),
            Some("*.{py,txt}"),
            true,
            true,
            None,
        ));
        let m = v["data"]["matches"].as_str().unwrap();
        assert_eq!(m, "pkg/stages/order.py:2: def resolve_ids(page):", "{v}");
        let none = data(&file_search(
            "nowhere_at_all",
            dir.to_str(),
            None,
            false,
            false,
            None,
        ));
        assert_eq!(none["status"], "success");
        assert!(none["message"].as_str().unwrap().starts_with("No matches"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_regex_says_how_to_write_one() {
        let dir = tree("bad");
        let v = data(&file_search(
            "(unclosed",
            dir.to_str(),
            None,
            true,
            false,
            None,
        ));
        assert_eq!(v["status"], "error");
        assert_eq!(v["error_code"], "INVALID_ARGUMENT");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

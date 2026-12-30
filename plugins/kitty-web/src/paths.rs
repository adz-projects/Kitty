//! Where this crate's two on-disk stores live.
//!
//! `scrape` caches downloaded PDFs and `search` offloads large result sets;
//! both were derived straight from `dirs::home_dir()`, with `"."` as the
//! fallback. That works on desktop and fails completely on Android, where the
//! app process has no useful `$HOME` (bionic's `getpwuid` reports `/data`) and
//! a working directory of `/`. Both stores landed under the filesystem root:
//! `create_dir_all` failed, the PDF cache reported the error, and — worse —
//! the search offload swallowed it and still handed the model a `search_id`
//! that `lean_web_search_read_chunk` could never resolve.
//!
//! Deliberately duplicated from `kitty-tools`/`kitty-wasm` rather than shared
//! through a common crate: these ship as separate frozen binaries, and a
//! cross-crate dependency for one resolver would drag the wrong way. Same
//! reasoning as `envelope.rs`'s duplication note.

use std::path::PathBuf;

/// The environment variable a host sets to tell this crate where the user's
/// files actually live. Kitty sets it to its resolved app data directory
/// before the daemon starts (`src-tauri/src/lifecycle/bigtiny_env.rs`), and
/// only on Android; desktop resolution is unchanged.
pub const PLUGIN_HOME_ENV: &str = "KITTY_PLUGIN_HOME";

/// The user's home directory, or `None` when it genuinely cannot be
/// determined. Read from the host's [`crate::config::InProcessConfig`], so
/// two in-process servers for two apps each see their own.
pub fn home_dir() -> Option<PathBuf> {
    crate::config::current().plugin_home.clone()
}

/// The resolution order itself, taking its environment as a parameter so it
/// is testable without mutating the process.
#[cfg(test)]
fn resolve_home(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    crate::config::InProcessConfig::from_lookup(env).plugin_home
}

/// The base both stores hang off. `None` home yields a relative placeholder,
/// which is not a usable location — callers surface the resulting write
/// failure rather than silently carrying on (see `search::write_offload`).
fn base_dir() -> PathBuf {
    home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Same cache directory the Python tools use, so a PDF downloaded by
/// `lean_web_scrape` stays readable by `lean_pdf_read_text` and inspectable
/// via `kitty-tools`' `lean_cache_view` without the two halves having to
/// agree on a second location. Byte-identical to `kitty-tools`'
/// `tools::cache_dir()`; keep them in step.
///
/// For a call the engine filed under a chat, that chat's own `downloads/`
/// (`config::InProcessConfig::chat_dir`), the same folder kitty-tools' cache
/// tools and kitty-wasm's `/cache` use; the shared folder only otherwise.
pub fn cache_dir() -> PathBuf {
    match crate::config::current().chat_dir() {
        Some(chat) => chat.join("downloads"),
        None => base_dir().join(".cache").join("lean-goose-mcp"),
    }
}

/// Sibling to the tool cache dir, not inside it — so a future cache-clear
/// tool can never delete an in-flight search offload. Mirrors the Python
/// constant `SEARCH_STORE_DIR` (`~/.cache/kitty-search-offload`) exactly, so
/// a mixed Python/Rust install shares one store.
///
/// For a call filed under a chat, that chat's own `searches/`: a search is
/// read back only by the chat that ran it.
pub fn search_store_dir() -> PathBuf {
    match crate::config::current().chat_dir() {
        Some(chat) => chat.join("searches"),
        None => base_dir().join(".cache").join("kitty-search-offload"),
    }
}

/// Where a chat's downloads are logged with the URL each came from: one JSON
/// line per download, `{"file", "url", "at"}` and a saved page's `title`, beside `downloads/` rather
/// than in it, so it outlives the engine's sweep of an idle chat's downloads
/// and a reader can say what to fetch again. kitty-doc reads it
/// (`envelope::DOWNLOAD_SOURCES_FILE`); keep the name in step. `None` for a
/// call not filed under a chat.
pub const DOWNLOAD_SOURCES_FILE: &str = "download-sources.jsonl";

pub fn download_sources_file() -> Option<PathBuf> {
    crate::config::current()
        .chat_dir()
        .map(|chat| chat.join(DOWNLOAD_SOURCES_FILE))
}

/// Log a download's source (see [`DOWNLOAD_SOURCES_FILE`]). Best-effort: a
/// download that cannot be logged is still a download.
pub fn log_download_source(
    sources: &std::path::Path,
    file: &std::path::Path,
    url: &str,
    title: Option<&str>,
) {
    use std::io::Write;
    let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut line = serde_json::json!({"file": name, "url": url, "at": at});
    if let Some(title) = title {
        line["title"] = title.into();
    }
    // One `write` of one line, appended: two downloads at once cannot tear
    // each other's lines.
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(sources)
        .and_then(|mut f| f.write_all(format!("{line}\n").as_bytes()));
    // Nothing to report it to: stdout is the protocol, and the download
    // itself succeeded.
    let _ = written;
}

/// Check whether `target` is safe to write for `lean_web_scrape(path=...)`:
/// absolute, no Windows reserved device names or NTFS ADS, and inside an
/// allowed root (`KITTY_ALLOWED_DIRS` / `KITTY_ALLOWED_DIRS_FILE` / home /
/// plugin home) with nearest existing ancestor canonicalized.
pub fn validate_save_target(target: &std::path::Path) -> Result<(), String> {
    if !target.is_absolute() {
        return Err("path must be a full path to save the page to.".into());
    }
    if cfg!(windows) {
        let s = target.to_string_lossy();
        let after_drive = if s.len() >= 2 && s.as_bytes()[1] == b':' {
            &s[2..]
        } else {
            &s[..]
        };
        if after_drive.contains(':') {
            return Err("path contains an unsupported ':' stream separator.".into());
        }
        if let Some(name) = target.file_name().and_then(|n| n.to_str()) {
            let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
            if matches!(
                stem.to_ascii_uppercase().as_str(),
                "CON"
                    | "PRN"
                    | "AUX"
                    | "NUL"
                    | "COM1"
                    | "COM2"
                    | "COM3"
                    | "COM4"
                    | "COM5"
                    | "COM6"
                    | "COM7"
                    | "COM8"
                    | "COM9"
                    | "LPT1"
                    | "LPT2"
                    | "LPT3"
                    | "LPT4"
                    | "LPT5"
                    | "LPT6"
                    | "LPT7"
                    | "LPT8"
                    | "LPT9"
            ) {
                return Err(format!("'{name}' is a reserved Windows device name."));
            }
        }
    }
    let normalized = lexically_normalize(target);
    let candidate = canonicalize_nearest(&normalized);
    let roots = allowed_save_roots();
    if roots.is_empty() {
        return Err("no allowed save directories are configured.".into());
    }
    let ok = roots.iter().any(|r| {
        let r_canon = canonicalize_nearest(&lexically_normalize(r));
        is_within(&r_canon, &candidate)
    });
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{} is outside the folders this session may write.",
            target.display()
        ))
    }
}

fn allowed_save_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(h) = home_dir() {
        roots.push(h);
    }
    let cfg = crate::config::current();
    roots.extend(cfg.allowed_dirs.iter().cloned());
    if let Some(file) = cfg.allowed_dirs_file.as_ref() {
        if let Ok(raw) = std::fs::read_to_string(file) {
            if let Ok(list) = serde_json::from_str::<Vec<String>>(&raw) {
                for s in list {
                    if !s.trim().is_empty() {
                        roots.push(PathBuf::from(s));
                    }
                }
            }
        }
    }
    roots
}

fn lexically_normalize(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_nearest(path: &std::path::Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    let mut tail = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&cur) {
            let mut full = real;
            for seg in tail.into_iter().rev() {
                full.push(seg);
            }
            return full;
        }
        let name = cur.file_name().map(|n| n.to_os_string());
        if !cur.pop() {
            return path.to_path_buf();
        }
        if let Some(n) = name {
            tail.push(n);
        }
    }
}

fn is_within(base: &std::path::Path, candidate: &std::path::Path) -> bool {
    if cfg!(windows) {
        let norm = |p: &std::path::Path| {
            let s = p.to_string_lossy().replace('/', "\\");
            let s = if let Some(rest) = s.strip_prefix("\\\\?\\UNC\\") {
                format!("\\\\{rest}")
            } else {
                s.strip_prefix("\\\\?\\").unwrap_or(&s).to_string()
            };
            let lower = s.to_lowercase();
            if lower.len() > 3 {
                lower.trim_end_matches('\\').to_string()
            } else {
                lower
            }
        };
        let b = norm(base);
        let c = norm(candidate);
        if b.is_empty() {
            return false;
        }
        if b.len() == 3 && b.ends_with(":\\") {
            return c.starts_with(&b);
        }
        c == b || c.starts_with(&format!("{b}\\"))
    } else {
        candidate == base || candidate.starts_with(base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_source_is_logged_one_line_each() {
        let dir = std::env::temp_dir().join(format!("kw-sources-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join(DOWNLOAD_SOURCES_FILE);
        let _ = std::fs::remove_file(&log);
        log_download_source(
            &log,
            &dir.join("downloads").join("a1-report.pdf"),
            "https://x.test/r.pdf",
            None,
        );
        log_download_source(
            &log,
            &dir.join("downloads").join("b2-data.csv"),
            "https://y.test/d.csv",
            None,
        );
        let text = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["file"], "a1-report.pdf");
        assert_eq!(lines[1]["url"], "https://y.test/d.csv");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_plugin_home_override_wins_over_the_usual_sources() {
        let env = |key: &str| match key {
            PLUGIN_HOME_ENV => Some("/data/user/0/com.kitty/files".to_string()),
            "HOME" => Some("/".to_string()),
            _ => None,
        };
        assert_eq!(
            resolve_home(env),
            Some(PathBuf::from("/data/user/0/com.kitty/files"))
        );
    }

    /// An empty or whitespace-only value is not a home directory.
    #[test]
    fn blank_environment_values_are_skipped_not_used() {
        let env = |key: &str| match key {
            PLUGIN_HOME_ENV => Some("".to_string()),
            "USERPROFILE" => Some("   ".to_string()),
            "HOME" => Some("/home/real".to_string()),
            _ => None,
        };
        assert_eq!(resolve_home(env), Some(PathBuf::from("/home/real")));
    }

    /// No working-directory fallback: on an Android app process that is `/`,
    /// and both stores would be created (or fail to be) at the filesystem
    /// root.
    #[test]
    fn resolution_never_falls_back_to_the_working_directory() {
        let resolved = resolve_home(|_| None);
        assert_eq!(resolved, dirs::home_dir());
        if let Ok(cwd) = std::env::current_dir() {
            assert_ne!(resolved, Some(cwd));
        }
    }

    /// The two stores must stay siblings — `search_store_dir` is deliberately
    /// *outside* `cache_dir` so a cache clear cannot take the offloads with
    /// it.
    #[test]
    fn the_offload_store_is_not_inside_the_cache_dir() {
        assert!(!search_store_dir().starts_with(cache_dir()));
        assert_eq!(search_store_dir().parent(), cache_dir().parent());
    }
}

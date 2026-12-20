//! Standardized JSON response envelope — a byte-shape-compatible Rust port
//! of `lean_mcp.py`'s `success_response`/`error_response`.
//!
//! `data`/`metadata` are always present when given, including falsy values
//! (`false`, `null`, empty maps) — Python's `if metadata:`/`if message:`
//! checks are truthiness checks, not `is None` checks, so an empty dict or
//! empty string is treated the same as "omit the field". `skip_if_falsy`
//! below reproduces that, since `serde`'s `skip_serializing_if =
//! "Option::is_none"` would emit e.g. `"message": ""` where Python omits it
//! entirely.

use serde_json::{json, Map, Value};

fn is_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Number(_) => false,
    }
}

/// Mirrors `success_response(data, message=None, truncated=False,
/// metadata=None)`. `truncated` and `data` are always present (matching
/// Python's unconditional `payload["truncated"]`/`payload["data"]`), even
/// when `data` is `false`/`null`/empty.
pub fn success_response(
    data: Value,
    message: Option<&str>,
    truncated: bool,
    metadata: Option<Value>,
) -> String {
    let mut payload = Map::new();
    payload.insert("status".to_string(), json!("success"));
    payload.insert("truncated".to_string(), json!(truncated));
    payload.insert("data".to_string(), data);

    if let Some(m) = message {
        if !m.is_empty() {
            payload.insert("message".to_string(), json!(m));
        }
    }
    if let Some(meta) = metadata {
        if !is_falsy(&meta) {
            payload.insert("metadata".to_string(), meta);
        }
    }

    serde_json::to_string(&Value::Object(payload)).unwrap_or_else(|_| "{}".to_string())
}

/// Mirrors `error_response(code, message, detail=None, hint=None)`,
/// including the auto-hint chain — **port the branch order literally**: the
/// dead `TARGET_NOT_FOUND` arm below is intentionally unreachable (`"NOT_FOUND"
/// in "TARGET_NOT_FOUND"` matches the first arm before it), matching
/// `lean_mcp.py:84-93` exactly. Do not "fix" the ordering — a golden test
/// pins this.
pub fn error_response(
    code: &str,
    message: &str,
    detail: Option<&str>,
    hint: Option<&str>,
) -> String {
    let mut payload = Map::new();
    payload.insert("status".to_string(), json!("error"));
    payload.insert("error_code".to_string(), json!(code));
    payload.insert("message".to_string(), json!(message));

    if let Some(d) = detail {
        if !d.is_empty() {
            payload.insert("detail".to_string(), json!(d));
        }
    }

    // A file the engine cleared from the chat's downloads (it does so once
    // the chat has been idle for a day) is not a mistyped path: say so, and
    // what to fetch again.
    let cleared = (code.contains("NOT_FOUND") || code.contains("MISSING"))
        .then(|| detail.and_then(cleared_download_hint))
        .flatten();
    // A missing file whose folder holds similar names: list them, which
    // saves the folder listing a model would otherwise make next.
    let similar = || {
        (code.contains("NOT_FOUND") && !code.contains("TARGET_NOT_FOUND"))
            .then(|| detail.and_then(|d| similar_names_hint(std::path::Path::new(d))))
            .flatten()
    };
    let resolved_hint: Option<String> = cleared
        .or_else(|| hint.map(|h| h.to_string()))
        .or_else(similar)
        .or_else(|| auto_hint(code));
    if let Some(h) = resolved_hint {
        if !h.is_empty() {
            payload.insert("hint".to_string(), json!(h));
        }
    }

    serde_json::to_string(&Value::Object(payload)).unwrap_or_else(|_| "{}".to_string())
}

/// Where kitty-web logs each download's source URL, beside the chat's
/// `downloads/` (kitty-web's `paths::DOWNLOAD_SOURCES_FILE`; keep the name in
/// step).
pub const DOWNLOAD_SOURCES_FILE: &str = "download-sources.jsonl";

/// For a missing `path` in this call's own chat downloads, a hint naming the
/// URL it was downloaded from (the newest logged for that file name).
fn cleared_download_hint(path: &str) -> Option<String> {
    let path = std::path::Path::new(path);
    let downloads = path.parent()?;
    let chat_dir = downloads.parent()?;
    let config = crate::config::current();
    let chat = config.chat.as_deref()?;
    if downloads.file_name()? != "downloads"
        || chat_dir.file_name()? != chat
        || chat_dir.parent()?.file_name()? != "kitty-chats"
    {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let sources_path = chat_dir.join(DOWNLOAD_SOURCES_FILE);
    let url = std::fs::read_to_string(&sources_path)
        .ok()
        .and_then(|log| {
            log.lines()
                .rev()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find(|v| v["file"] == name)
                .and_then(|v| v["url"].as_str().map(str::to_string))
        });
    if url.is_none() && (downloads.is_dir() || !sources_path.is_file()) {
        return None;
    }
    Some(match url {
        Some(url) => format!(
            "This file was downloaded earlier and has been cleared: a chat's downloads are \
             removed after a day without use. Download it again with lean_web_scrape \
             (url: {url})."
        ),
        None => "This file was downloaded earlier and has been cleared: a chat's downloads \
                 are removed after a day without use. Download it again with lean_web_scrape \
                 from the page it came from."
            .to_string(),
    })
}

/// Most similar names a missing-file hint lists.
const SIMILAR_NAMES: usize = 5;
/// A folder past this many entries is not searched for similar names.
const SIMILAR_SCAN_CAP: usize = 2000;

/// For a path that does not exist, the names in its folder that look like
/// what was meant, as a hint: "Similar names there: …". When the folder
/// itself is missing, the folder above is searched for the missing folder's
/// name instead. `None` when nothing is close, or the path exists.
pub fn similar_names_hint(path: &std::path::Path) -> Option<String> {
    if path.as_os_str().is_empty() || path.exists() {
        return None;
    }
    // The nearest folder that exists, and the name wanted inside it.
    let mut wanted = path.file_name()?.to_string_lossy().into_owned();
    let mut dir = path.parent()?;
    for _ in 0..3 {
        if dir.is_dir() {
            break;
        }
        wanted = dir.file_name()?.to_string_lossy().into_owned();
        dir = dir.parent()?;
    }
    if !crate::paths::path_within_allowed(dir) {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let want = wanted.to_lowercase();
    let mut scored: Vec<(f64, String)> = entries
        .flatten()
        .take(SIMILAR_SCAN_CAP)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let score = name_similarity(&want, &name.to_lowercase());
            (score >= 0.5).then(|| (score, e.path().to_string_lossy().into_owned()))
        })
        .collect();
    if scored.is_empty() {
        return None;
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let names: Vec<String> = scored
        .into_iter()
        .take(SIMILAR_NAMES)
        .map(|(_, p)| p)
        .collect();
    Some(format!(
        "Nothing has that name. Similar names there: {}.",
        names.join(", ")
    ))
}

/// How alike two lower-cased file names are, 0 to 1: edit distance over the
/// longer name, raised when one name contains the other (`report.md` for
/// `final report.md`) or the stems match across extensions.
fn name_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let stem = |s: &str| {
        s.rsplit_once('.')
            .map_or(s.to_string(), |(st, _)| st.to_string())
    };
    if !stem(a).is_empty() && stem(a) == stem(b) {
        return 0.9;
    }
    let (ca, cb): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let longest = ca.len().max(cb.len()).max(1);
    let mut row: Vec<usize> = (0..=cb.len()).collect();
    for (i, x) in ca.iter().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, y) in cb.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = if x == y {
                prev
            } else {
                1 + prev.min(row[j]).min(row[j + 1])
            };
            prev = cur;
        }
    }
    let by_edits = 1.0 - row[cb.len()] as f64 / longest as f64;
    let shorter = ca.len().min(cb.len());
    let contains = shorter >= 4 && (a.contains(b) || b.contains(a));
    if contains {
        by_edits.max(0.7)
    } else {
        by_edits
    }
}

fn auto_hint(code: &str) -> Option<String> {
    if code.contains("NOT_FOUND") || code.contains("MISSING") {
        Some(
            "Verify path spelling or call lean_analyze_workspace to check available files."
                .to_string(),
        )
    } else if code.contains("CORRUPT") || code.contains("PARSE") {
        Some("File may be damaged or password-protected. Verify format.".to_string())
    } else if code.contains("BAD_RANGE") || code.contains("OUT_OF_BOUNDS") {
        Some("Inspect dimensions or line counts before specifying bounds.".to_string())
    } else if code.contains("TARGET_NOT_FOUND") {
        // Dead branch, kept for parity — see doc comment above.
        Some(
            "Use lean_file_read first to confirm exact string formatting or line numbers."
                .to_string(),
        )
    } else if code.contains("SEARCH") || code.contains("SCRAPE") {
        Some("Broaden search keywords or check domain connectivity.".to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_missing_file_names_similar_files_in_its_folder() {
        let dir = std::env::temp_dir().join(format!("kd-similar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        for f in [
            "Quarterly Report.md",
            "quarterly-report.docx",
            "budget.xlsx",
        ] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        let hint = |p: std::path::PathBuf| {
            let out = error_response(
                "FILE_NOT_FOUND",
                "Path does not exist",
                Some(&p.to_string_lossy()),
                None,
            );
            serde_json::from_str::<Value>(&out).unwrap()["hint"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let h = hint(dir.join("quartely report.md"));
        assert!(
            h.contains("Quarterly Report.md") && !h.contains("budget"),
            "{h}"
        );
        // A missing folder: the folder above is searched for its name.
        let h = hint(dir.join("note").join("a.txt"));
        assert!(h.contains("notes"), "{h}");
        // Nothing alike: the usual hint.
        assert!(hint(dir.join("zzz.txt")).contains("Verify path spelling"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_cleared_download_names_the_url_to_fetch_again() {
        let home = std::env::temp_dir().join(format!("kd-cleared-{}", std::process::id()));
        let chat = home.join(".cache").join("kitty-chats").join("c1");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(
            chat.join(DOWNLOAD_SOURCES_FILE),
            "{\"file\":\"a1-r.pdf\",\"url\":\"https://old.test/r.pdf\",\"at\":1}\n\
             {\"file\":\"b2-x.csv\",\"url\":\"https://x.test/x.csv\",\"at\":2}\n\
             {\"file\":\"a1-r.pdf\",\"url\":\"https://new.test/r.pdf\",\"at\":3}\n",
        )
        .unwrap();
        let missing = chat.join("downloads").join("a1-r.pdf");
        let config = std::sync::Arc::new(crate::config::InProcessConfig {
            plugin_home: Some(home.clone()),
            chat: Some("c1".into()),
            ..Default::default()
        });
        let hint = |path: std::path::PathBuf, config| async move {
            let out = crate::config::scope(config, async {
                error_response(
                    "PDF_NOT_FOUND",
                    "PDF does not exist",
                    Some(&path.to_string_lossy()),
                    None,
                )
            })
            .await;
            serde_json::from_str::<Value>(&out).unwrap()["hint"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let h = hint(missing.clone(), config.clone()).await;
        assert!(
            h.contains("cleared") && h.contains("https://new.test/r.pdf"),
            "{h}"
        );
        let h = hint(
            chat.join("downloads").join("z9-unknown.pdf"),
            config.clone(),
        )
        .await;
        assert!(
            h.contains("cleared") && h.contains("the page it came from"),
            "{h}"
        );
        // Another chat's downloads, or a file outside downloads: the usual hint.
        let other = std::sync::Arc::new(crate::config::InProcessConfig {
            chat: Some("c2".into()),
            ..(*config).clone()
        });
        assert!(!hint(missing, other).await.contains("cleared"));
        assert!(!hint(home.join("notes.md"), config)
            .await
            .contains("cleared"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn success_omits_falsy_message_and_metadata() {
        let s = success_response(json!("data"), Some(""), false, Some(json!({})));
        let v: Value = serde_json::from_str(&s).unwrap();
        assert!(v.get("message").is_none());
        assert!(v.get("metadata").is_none());
        assert_eq!(v["truncated"], json!(false));
        assert_eq!(v["data"], json!("data"));
    }

    #[test]
    fn success_includes_falsy_data_and_truncated_always() {
        let s = success_response(json!(false), None, true, None);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["data"], json!(false));
        assert_eq!(v["truncated"], json!(true));
    }

    #[test]
    fn not_found_gets_the_workspace_hint() {
        let s = error_response("DOCX_NOT_FOUND", "missing", None, None);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert!(v["hint"]
            .as_str()
            .unwrap()
            .contains("lean_analyze_workspace"));
    }

    #[test]
    fn target_not_found_dead_branch_still_matches_not_found_first() {
        // Pins the intentional-bug parity with lean_mcp.py: "NOT_FOUND" is a
        // substring of "TARGET_NOT_FOUND", so the first `contains` check
        // wins and the TARGET_NOT_FOUND-specific hint is unreachable.
        let s = error_response("TARGET_NOT_FOUND", "no match", None, None);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert!(v["hint"]
            .as_str()
            .unwrap()
            .contains("lean_analyze_workspace"));
        assert!(!v["hint"].as_str().unwrap().contains("lean_file_read"));
    }

    #[test]
    fn explicit_hint_wins_over_auto_hint() {
        let s = error_response("DOCX_NOT_FOUND", "missing", None, Some("custom hint"));
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["hint"], json!("custom hint"));
    }
}

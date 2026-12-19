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

    serde_json::to_string_pretty(&Value::Object(payload)).unwrap_or_else(|_| "{}".to_string())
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
    let resolved_hint: Option<String> = cleared
        .or_else(|| hint.map(|h| h.to_string()))
        .or_else(|| auto_hint(code));
    if let Some(h) = resolved_hint {
        if !h.is_empty() {
            payload.insert("hint".to_string(), json!(h));
        }
    }

    serde_json::to_string_pretty(&Value::Object(payload)).unwrap_or_else(|_| "{}".to_string())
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
    let url = std::fs::read_to_string(chat_dir.join(DOWNLOAD_SOURCES_FILE))
        .ok()
        .and_then(|log| {
            log.lines()
                .rev()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find(|v| v["file"] == name)
                .and_then(|v| v["url"].as_str().map(str::to_string))
        });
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

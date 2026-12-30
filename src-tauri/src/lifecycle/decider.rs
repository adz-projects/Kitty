//! The decision model, applied live.
//!
//! The engine keeps one decision-model configuration per app
//! (`/api/apps/me/decider`). This module turns Kitty's `DeciderSettings` into
//! that document — adding Kitty's own tool-group catalog, which only Kitty can
//! know — and PUTs it whenever the engine's copy differs. kitty-web gets the
//! same settings through its MCP row (`bigtiny::mcp::ensure_builtin_servers`),
//! since its checks run in the plugin, not the engine.
//!
//! Called after every attach, after a settings change, and from the
//! self-heal, so an engine restarted by another app catches up on its own.

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::config::DeciderSettings;
use crate::state::AppState;

/// Kitty's tools, grouped by what a request needs. Tools in no group (the
/// memory tools, the specialists) are never gated.
///
/// `core` is listed for the record: it is `always`, so it is never gated
/// either, but naming it keeps the catalog an honest map of the tool surface.
pub fn tool_groups() -> Value {
    json!([
        {
            "name": "core",
            "description": "working with files, the workspace, notes or shell commands",
            "tools": ["lean_analyze_workspace", "lean_file_*", "lean_scratchpad_*",
                      "lean_doc_*", "doc_*", "lean_shell*"],
            "always": true,
        },
        {
            "name": "office",
            "description": "reading, creating, editing, or checking Word (.docx), Excel (.xlsx, spreadsheets, workbooks), or PDF documents",
            // `lean_office_check` stays ungated so post-step Office notes always
            // point at a tool the model can call.
            "tools": ["lean_word_*", "lean_excel_*", "lean_pdf_*"],
            // An attached file of these types loads the group outright.
            "file_types": [".docx", ".doc", ".xlsx", ".xls", ".xlsm", ".csv", ".pdf"],
        },
        {
            "name": "image",
            "description": "looking at an image or screenshot file",
            "tools": ["lean_read_image"],
            "file_types": [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"],
        },
        {
            "name": "viz",
            "description": "showing a chart, plot, graph, diagram, flowchart, formatted table, or Mermaid diagram inline in chat",
            "tools": ["generate_accessible_*"],
        },
        {
            "name": "web",
            "description": "searching the web, reading a web page, or downloading a URL or online document",
            // The download list only lists what a scrape downloaded.
            "tools": ["lean_web_*", "lean_cache_*"],
        },
        {
            "name": "code_exec",
            "description": "running Python or other code to compute or test something",
            "tools": ["execute_math_python"],
            // Always on: the chat model reaches for Python to compute things
            // no message asks for in so many words (power and noise estimates,
            // a deploy script) -- four of nine misses in a replay of 17 real
            // chats. Python alone: the misses were all Python.
            "always": true,
        },
        {
            "name": "wasm",
            "description": "running a compiled WebAssembly (.wasm) module, or checking the Python sandbox's status",
            "tools": ["wasm_*"],
            "file_types": [".wasm"],
        },
    ])
}

/// The document the engine should hold, or `None` for "no decision model".
/// Pure, so the mapping is testable. `main_key`/`backup_key` are the bearer
/// tokens from the OS keychain (hosted endpoints); empty for self-hosted.
pub fn desired(
    settings: &DeciderSettings,
    main_key: Option<&str>,
    backup_key: Option<&str>,
) -> Option<Value> {
    if !settings.configured() {
        return None;
    }
    let f = &settings.features;
    let mut doc = json!({
        "dialect": settings.dialect,
        "url": settings.url.trim(),
        "model": settings.model,
        // Only the features Kitty ships; any other is off in the engine.
        // The page check runs in kitty-web, which reads its own copy; it is
        // sent here too so the engine's view of the app is complete.
        "features": {
            "tool_gating": f.tool_gating,
            "ingest_gate": f.ingest_gate,
            "page_classify": f.page_classify,
            "shell_screen": f.shell_screen,
            "cartridge_variant": f.cartridge_variant,
        },
        "thresholds": Value::Object(settings.thresholds.clone()),
        "tool_groups": tool_groups(),
    });
    if let Some(k) = main_key.map(str::trim).filter(|k| !k.is_empty()) {
        doc["api_key"] = Value::String(k.to_string());
    }
    if let Some(set) = &settings.paragraph_screen {
        doc["paragraph_screen"] = set.clone();
    }
    // Optional fallback model: only sent when it has an endpoint (an empty one
    // means "no fallback", same as the primary's empty-url rule).
    if let Some(sec) = &settings.secondary {
        if !sec.url.trim().is_empty() {
            let mut s = json!({
                "dialect": sec.dialect,
                "url": sec.url.trim(),
                "model": sec.model,
            });
            if let Some(k) = backup_key.map(str::trim).filter(|k| !k.is_empty()) {
                s["api_key"] = Value::String(k.to_string());
            }
            doc["secondary"] = s;
        }
    }
    Some(doc)
}

/// The id of the engine's built-in paragraph-screen question set
/// (`decider::paragraph_screen` in the engine). When Kitty sends no set of its
/// own, an engine still holding a different one is sent the document again,
/// which puts the default back.
const ENGINE_DEFAULT_SCREEN_SET: &str = "two-lane-v1";

/// Bring the engine's copy in line with Settings. Best-effort: failures are
/// logged and leave the engine as it was (which fails open by design).
pub async fn apply_decider(app: &AppHandle) {
    if let Err(e) = apply(app).await {
        tracing::warn!("could not apply the decision-model settings: {e}");
    }
}

async fn apply(app: &AppHandle) -> Result<(), String> {
    use crate::commands::{DECIDER_KEY_BACKUP, DECIDER_KEY_MAIN};
    use crate::config::providers::get_secret_async;
    let client = crate::bigtiny::client::ensure_client(app)?;
    // Bearer tokens for hosted endpoints come from the keychain, not config.
    let main_key = get_secret_async(DECIDER_KEY_MAIN).await;
    let backup_key = get_secret_async(DECIDER_KEY_BACKUP).await;
    let want = {
        let state = app.state::<AppState>();
        let cfg = state.config.lock().unwrap();
        desired(&cfg.decider, main_key.as_deref(), backup_key.as_deref())
    };
    let reply = client.get_json("/api/apps/me/decider").await?;
    let have = reply.get("config").cloned().unwrap_or(Value::Null);
    let defaults = reply.get("default_thresholds");
    match want {
        Some(want) if !same_with_defaults(&have, &want, defaults) => {
            client.put_json("/api/apps/me/decider", &want).await?;
        }
        None if !have.is_null() => {
            client.delete("/api/apps/me/decider").await?;
        }
        _ => {}
    }
    Ok(())
}

/// Whether the engine's stored document already says what we want. The
/// engine echoes the thresholds back with every default filled in, so those
/// are compared by the keys we set rather than wholesale.
#[cfg(test)]
fn same(have: &Value, want: &Value) -> bool {
    same_with_defaults(have, want, None)
}

/// The engine's fingerprint of a key (`decider::key_fingerprint`): the first
/// eight bytes of its SHA-256, in hex.
fn key_fingerprint(key: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(key.as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// An endpoint document with its key reduced to what the engine reports:
/// `api_key_set` and the fingerprint. An older engine that still echoes the
/// key itself is reduced the same way, so either compares.
fn endpoint_view(v: Option<&Value>) -> Option<Value> {
    let mut v = v?.clone();
    if let Some(o) = v.as_object_mut() {
        let key = o
            .remove("api_key")
            .and_then(|k| k.as_str().map(str::to_string));
        let fp = key.as_deref().map(key_fingerprint).or_else(|| {
            o.get("api_key_fingerprint")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        o.remove("api_key_fingerprint");
        o.remove("api_key_set");
        if let Some(fp) = fp {
            o.insert("api_key_fingerprint".into(), Value::String(fp));
        }
    }
    Some(v)
}

/// [`same`], with the engine's default thresholds: a threshold Kitty no
/// longer sends (the user cleared an override) must be back at its default
/// in the engine, or the old cutoff stays in force there.
fn same_with_defaults(have: &Value, want: &Value, defaults: Option<&Value>) -> bool {
    if ["dialect", "url", "model"]
        .iter()
        .any(|k| have.get(*k) != want.get(*k))
    {
        return false;
    }
    let key_of =
        |v: &Value| endpoint_view(Some(v)).and_then(|e| e.get("api_key_fingerprint").cloned());
    if key_of(have) != key_of(want) {
        return false;
    }
    // The fallback model, when present, is echoed back verbatim except for
    // its key (the engine skip-serializes a `None`, so an absent one compares
    // equal to absent).
    if endpoint_view(have.get("secondary")) != endpoint_view(want.get("secondary")) {
        return false;
    }
    // The engine echoes every feature it knows, the ones Kitty does not send
    // as `false`; compare the ones sent, and require the rest to be off.
    let empty = serde_json::Map::new();
    let want_f = want["features"].as_object().unwrap_or(&empty);
    let have_f = have["features"].as_object().unwrap_or(&empty);
    if want_f.iter().any(|(k, v)| have_f.get(k) != Some(v))
        || have_f
            .iter()
            .any(|(k, v)| !want_f.contains_key(k) && v.as_bool() == Some(true))
    {
        return false;
    }
    // The engine echoes every group with its defaults filled in (`always:
    // false`, `file_types: []`), which the catalog leaves out; compared raw,
    // the two never matched and every self-heal re-sent the settings.
    if groups_with_defaults(have.get("tool_groups"))
        != groups_with_defaults(want.get("tool_groups"))
    {
        return false;
    }
    let screen_matches = match want.get("paragraph_screen") {
        Some(set) => have.get("paragraph_screen") == Some(set),
        None => have
            .get("paragraph_screen")
            .and_then(|s| s.get("id"))
            .and_then(Value::as_str)
            .map_or(true, |id| id == ENGINE_DEFAULT_SCREEN_SET),
    };
    if !screen_matches {
        return false;
    }
    let empty = serde_json::Map::new();
    let want_t = want["thresholds"].as_object().unwrap_or(&empty);
    if !want_t
        .iter()
        .all(|(k, v)| have["thresholds"].get(k).and_then(Value::as_f64) == v.as_f64())
    {
        return false;
    }
    // Every threshold Kitty does not send must be at the engine's default.
    let Some(defaults) = defaults.and_then(Value::as_object) else {
        return true;
    };
    let have_t = have["thresholds"].as_object().unwrap_or(&empty);
    have_t.iter().all(|(k, v)| {
        want_t.contains_key(k)
            || defaults.get(k).map_or(true, |d| {
                (d.as_f64().unwrap_or(f64::NAN) - v.as_f64().unwrap_or(f64::NAN)).abs() < 1e-9
            })
    })
}

/// Tool groups with the engine's defaults filled in, for comparison.
fn groups_with_defaults(groups: Option<&Value>) -> Vec<Value> {
    groups
        .and_then(Value::as_array)
        .map(|gs| {
            gs.iter()
                .map(|g| {
                    let mut g = g.clone();
                    if let Some(obj) = g.as_object_mut() {
                        obj.entry("always").or_insert(json!(false));
                        obj.entry("file_types").or_insert(json!([]));
                    }
                    g
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine's echo of the catalog, as it serializes `ToolGroup`: every
    /// field present. Kitty must recognise it as what it sent.
    #[test]
    fn a_cleared_threshold_must_be_back_at_its_default() {
        let s = DeciderSettings {
            url: "http://box:8080".into(),
            ..DeciderSettings::default()
        };
        let want = desired(&s, None, None).unwrap();
        let mut have = want.clone();
        have["thresholds"] = json!({"tool_gating_add": 0.9});
        let defaults = json!({"tool_gating_add": 0.75});
        assert!(!same_with_defaults(&have, &want, Some(&defaults)));
        have["thresholds"] = json!({"tool_gating_add": 0.75});
        assert!(same_with_defaults(&have, &want, Some(&defaults)));
    }

    #[test]
    fn the_key_is_compared_by_fingerprint() {
        let s = DeciderSettings {
            url: "http://box:8080".into(),
            ..DeciderSettings::default()
        };
        let want = desired(&s, Some("secret"), None).unwrap();
        let mut have = want.clone();
        have.as_object_mut().unwrap().remove("api_key");
        have["api_key_set"] = json!(true);
        have["api_key_fingerprint"] = json!(key_fingerprint("secret"));
        assert!(same(&have, &want));
        have["api_key_fingerprint"] = json!(key_fingerprint("other"));
        assert!(!same(&have, &want));
    }

    #[test]
    fn the_engines_echo_of_the_catalog_counts_as_the_same() {
        let s = DeciderSettings {
            url: "http://box:8080".into(),
            ..DeciderSettings::default()
        };
        let want = desired(&s, None, None).unwrap();
        let mut have = want.clone();
        for g in have["tool_groups"].as_array_mut().unwrap() {
            let obj = g.as_object_mut().unwrap();
            obj.entry("always").or_insert(json!(false));
            obj.entry("file_types").or_insert(json!([]));
        }
        have["cache_ttl_secs"] = json!(300);
        for f in ["learn_gate", "recall_rerank", "search_rerank", "compaction"] {
            have["features"][f] = json!(false);
        }
        assert!(same(&have, &want));
        // A feature left on by an older Kitty must be switched off.
        have["features"]["compaction"] = json!(true);
        assert!(!same(&have, &want));
        have["features"]["compaction"] = json!(false);
        have["tool_groups"][1]["file_types"] = json!([".pdf"]);
        assert!(!same(&have, &want));
    }

    #[test]
    fn a_custom_question_set_is_sent_and_compared() {
        let mut s = DeciderSettings {
            url: "http://box:8080".into(),
            ..DeciderSettings::default()
        };
        let want = desired(&s, None, None).unwrap();
        assert!(want.get("paragraph_screen").is_none());
        let mut have = want.clone();
        have["paragraph_screen"] = json!({"id": ENGINE_DEFAULT_SCREEN_SET, "questions": []});
        assert!(same(&have, &want), "the engine's default echoed back");
        have["paragraph_screen"]["id"] = json!("old-custom");
        assert!(!same(&have, &want), "a stale custom set is replaced");

        let set = json!({"id": "try-2", "questions": [
            {"name": "durable", "instructions": "Lasting?", "keep_at": 0.5}]});
        s.paragraph_screen = Some(set.clone());
        let want = desired(&s, None, None).unwrap();
        assert_eq!(want["paragraph_screen"], set);
        let mut have = want.clone();
        assert!(same(&have, &want));
        have["paragraph_screen"]["questions"][0]["keep_at"] = json!(0.6);
        assert!(!same(&have, &want));
    }

    #[test]
    fn no_url_means_no_decision_model() {
        assert!(desired(&DeciderSettings::default(), None, None).is_none());
        let s = DeciderSettings {
            url: "  ".into(),
            ..DeciderSettings::default()
        };
        assert!(desired(&s, None, None).is_none());
    }

    #[test]
    fn the_document_carries_every_switch_and_the_catalog() {
        let mut s = DeciderSettings {
            url: "http://box:8080 ".into(),
            ..DeciderSettings::default()
        };
        s.features.ingest_gate = false;
        let d = desired(&s, None, None).unwrap();
        assert_eq!(d["url"], "http://box:8080");
        assert_eq!(d["features"]["ingest_gate"], false);
        assert!(d["features"].get("compaction").is_none());
        assert_eq!(d["features"]["tool_gating"], true);
        assert!(d["tool_groups"].as_array().unwrap().len() >= 5);
        let group = |name: &str| {
            d["tool_groups"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["name"] == name)
                .cloned()
                .unwrap()
        };
        assert_eq!(group("code_exec")["always"], true);
        assert_eq!(group("code_exec")["tools"], json!(["execute_math_python"]));
        assert!(group("wasm").get("always").is_none());
        assert!(group("web")["tools"]
            .as_array()
            .unwrap()
            .contains(&json!("lean_cache_*")));
        assert!(group("office")["file_types"]
            .as_array()
            .unwrap()
            .contains(&json!(".docx")));
    }

    #[test]
    fn an_echo_with_filled_in_defaults_counts_as_the_same() {
        let mut s = DeciderSettings {
            url: "http://box:8080".into(),
            ..DeciderSettings::default()
        };
        s.thresholds.insert("tool_gating_add".into(), json!(0.75));
        let want = desired(&s, None, None).unwrap();
        let mut have = want.clone();
        have["thresholds"] = json!({"tool_gating_add": 0.75, "tool_gating_cold": 0.3});
        assert!(same(&have, &want));
        have["thresholds"]["tool_gating_add"] = json!(0.6);
        assert!(!same(&have, &want));
    }
}

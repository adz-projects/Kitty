//! ChatML export (Phase 11, decision #25): a `.chatml` file anyone can read as
//! plain text, and a `.meta.json` beside it with what ChatML has no room for -
//! the provider and model of every turn, the working folder, timestamps, and
//! every tool call in full.
//!
//! Built from the daemon's stored history rather than whatever a window has
//! on screen, so an export of a live chat and of one resumed later are the
//! same file, and exporting many chats needs none of them loaded.
//!
//! ```text
//! <|im_start|>system
//! <system prompt><|im_end|>
//! <|im_start|>user
//! <message><|im_end|>
//! <|im_start|>assistant
//! <think>
//! <reasoning, when there is any>
//! </think>
//! [tool_call: lean_file_read → see meta.json#tool_calls[0]]
//! <answer><|im_end|>
//! ```

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

/// One exported conversation: the ChatML text and its sidecar.
#[derive(Debug, PartialEq)]
pub(crate) struct Export {
    pub chatml: String,
    pub meta: Value,
}

/// Build the export of `rows` (history, oldest first). `keep` limits it to
/// the first `keep` chat bubbles ("Export from here"), counted the way
/// branching counts them.
pub(crate) fn build(
    session_id: &str,
    title: &str,
    metadata: &Value,
    rows: &[Value],
    keep: Option<i64>,
) -> Result<Export, String> {
    let rows: Vec<&Value> = match keep {
        Some(k) => {
            let cut = crate::bigtiny::sessions::truncate_target(rows, k)?;
            match cut {
                Some(last) => {
                    let end = rows
                        .iter()
                        .position(|r| r.get("id").and_then(|v| v.as_str()) == Some(last.as_str()))
                        .map_or(rows.len(), |i| i + 1);
                    rows[..end].iter().collect()
                }
                None => rows.iter().collect(),
            }
        }
        None => rows.iter().collect(),
    };

    let text = |r: &Value| crate::bigtiny::sessions::extract_text(r);
    let str_of = |r: &Value, k: &str| {
        r.get(k)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    let mut out = String::new();
    let mut turns: Vec<Value> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();

    if let Some(system) = metadata
        .get("persona_override")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        out.push_str(&format!("<|im_start|>system\n{system}<|im_end|>\n"));
        turns.push(json!({ "index": turns.len(), "role": "system" }));
    }

    let mut i = 0;
    while i < rows.len() {
        let row = rows[i];
        match row.get("role").and_then(|r| r.as_str()).unwrap_or("") {
            "user" => {
                out.push_str(&format!("<|im_start|>user\n{}<|im_end|>\n", text(row)));
                // What memory added to this turn (the block the model saw,
                // and the recall trace the Memory card shows), so a
                // transcript can be judged with its memory in view.
                let memory_trace = row
                    .get("memory_trace")
                    .and_then(|t| t.as_str())
                    .and_then(|t| serde_json::from_str::<Value>(t).ok());
                turns.push(json!({
                    "index": turns.len(),
                    "role": "user",
                    "created_at": row.get("created_at"),
                    "memory_block": row.get("memory_block").filter(|b| !b.is_null()),
                    "memory_trace": memory_trace,
                }));
                i += 1;
            }
            "assistant" | "tool" => {
                // One assistant turn: every assistant and tool row until the
                // next user message.
                let turn_index = turns.len();
                let mut reasoning: Vec<String> = Vec::new();
                let mut body: Vec<String> = Vec::new();
                let mut provider = None;
                let mut model = None;
                let created_at = row.get("created_at").cloned();
                while i < rows.len()
                    && matches!(
                        rows[i].get("role").and_then(|r| r.as_str()),
                        Some("assistant" | "tool" | "system")
                    )
                {
                    let r = rows[i];
                    match r.get("role").and_then(|v| v.as_str()) {
                        Some("assistant") => {
                            if let Some(t) = str_of(r, "reasoning") {
                                reasoning.push(t);
                            }
                            provider = str_of(r, "provider_id").or(provider);
                            model = str_of(r, "model").or(model);
                            for call in crate::bigtiny::sessions::parse_tool_calls(r) {
                                let n = tool_calls.len();
                                let name = call
                                    .get("title")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("tool")
                                    .to_string();
                                body.push(format!(
                                    "[tool_call: {name} → see meta.json#tool_calls[{n}]]"
                                ));
                                tool_calls.push(json!({
                                    "index": n,
                                    "turn": turn_index,
                                    "id": call.get("toolCallId"),
                                    "name": name,
                                    "arguments": call.get("rawInput"),
                                    "result": Value::Null,
                                    "is_error": Value::Null,
                                }));
                            }
                            let t = text(r);
                            if !t.trim().is_empty() {
                                body.push(t);
                            }
                        }
                        Some("tool") => {
                            let id = r.get("tool_call_id").and_then(|v| v.as_str());
                            let result = text(r);
                            if let Some(entry) = tool_calls
                                .iter_mut()
                                .rev()
                                .find(|c| c["id"].as_str().is_some() && c["id"].as_str() == id)
                            {
                                entry["is_error"] =
                                    json!(crate::bigtiny::stream::stored_result_failed(r, &result));
                                entry["result"] = Value::String(result);
                            }
                        }
                        _ => {} // system rows are internal
                    }
                    i += 1;
                }
                out.push_str("<|im_start|>assistant\n");
                if !reasoning.is_empty() {
                    out.push_str(&format!("<think>\n{}\n</think>\n", reasoning.join("\n\n")));
                }
                out.push_str(&body.join("\n\n"));
                out.push_str("<|im_end|>\n");
                turns.push(json!({
                    "index": turn_index,
                    "role": "assistant",
                    "provider_id": provider,
                    "model": model,
                    "created_at": created_at,
                }));
            }
            _ => i += 1,
        }
    }

    let meta = json!({
        "format": "kitty-chatml-meta/1",
        "session_id": session_id,
        "title": title,
        "cwd": metadata.get("cwd"),
        "exported_at": chrono::Utc::now().to_rfc3339(),
        "truncated_to_bubbles": keep,
        "turns": turns,
        "tool_calls": tool_calls,
    });
    Ok(Export { chatml: out, meta })
}

/// A title as a file name: path separators and reserved characters out.
pub(crate) fn file_stem(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').to_string();
    if trimmed.is_empty() {
        "kitty-chat".to_string()
    } else {
        trimmed.chars().take(80).collect()
    }
}

/// `chat.chatml` -> `chat.meta.json`.
fn meta_path(chatml: &Path) -> PathBuf {
    chatml.with_extension("meta.json")
}

/// True when `dest` points to a single file (`.chatml` path or non-tree SAF
/// document URI) rather than a folder/tree URI for multi-file export.
fn is_single_file_dest(session_count: usize, dest: &str) -> bool {
    session_count == 1
        && (dest.to_ascii_lowercase().ends_with(".chatml")
            || (dest.starts_with("content://") && !dest.contains("/tree/")))
}

/// Export chats as ChatML. One chat and a single-file destination: written
/// there (with its `.meta.json` beside it on filesystem paths). Otherwise
/// `dest` is a folder (or Android SAF tree URI) and each chat's `.chatml` and
/// `.meta.json` are written into it under its title. `keep` ("Export from
/// here") applies only to a single chat. Returns the `.chatml` paths/URIs
/// written.
#[tauri::command]
pub async fn export_chatml(
    app: AppHandle,
    session_ids: Vec<String>,
    keep: Option<i64>,
    dest: String,
) -> Result<Vec<String>, String> {
    let client = crate::bigtiny::client::ensure_client(&app)?;
    let single_file = is_single_file_dest(session_ids.len(), &dest);
    let mut written = Vec::new();
    let mut used = std::collections::HashSet::new();
    for id in &session_ids {
        let history = client
            .get_json_long(&format!("/api/chat/{id}/history?limit=10000"))
            .await?;
        let rows = history.as_array().cloned().unwrap_or_default();
        let session = client
            .get_json(&format!("/api/chat/{id}"))
            .await
            .unwrap_or(Value::Null);
        let title = session
            .get("name")
            .or_else(|| session.get("session").and_then(|s| s.get("name")))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("New Chat")
            .to_string();
        let metadata = crate::bigtiny::sessions::metadata(&client, id).await;
        let export = build(
            id,
            &title,
            &metadata,
            &rows,
            if single_file { keep } else { None },
        )?;

        let meta = serde_json::to_string_pretty(&export.meta).map_err(|e| e.to_string())?;
        let mut stem = file_stem(&title);
        if !single_file && !used.insert(stem.clone()) {
            stem = format!("{stem}-{}", &id[..id.len().min(8)]);
            used.insert(stem.clone());
        }

        #[cfg(target_os = "android")]
        if crate::android::documents::is_content_uri(&dest) {
            let dest_uri = dest.clone();
            let chatml_bytes = export.chatml.into_bytes();
            let meta_bytes = meta.into_bytes();
            let chatml_name = format!("{stem}.chatml");
            let meta_name = format!("{stem}.meta.json");
            let written_uri = tokio::task::spawn_blocking(move || -> Result<String, String> {
                if single_file {
                    let res = crate::android::documents::write_bytes(
                        &dest_uri,
                        None,
                        Some("text/plain"),
                        &chatml_bytes,
                    )?;
                    Ok(res.uri)
                } else {
                    let res = crate::android::documents::write_bytes(
                        &dest_uri,
                        Some(&chatml_name),
                        Some("text/plain"),
                        &chatml_bytes,
                    )?;
                    crate::android::documents::write_bytes(
                        &dest_uri,
                        Some(&meta_name),
                        Some("application/json"),
                        &meta_bytes,
                    )?;
                    Ok(res.uri)
                }
            })
            .await
            .map_err(|e| format!("chat export task panicked: {e}"))??;
            written.push(written_uri);
            continue;
        }

        let path = if single_file {
            PathBuf::from(&dest)
        } else {
            Path::new(&dest).join(format!("{stem}.chatml"))
        };
        let (p1, p2) = (path.clone(), meta_path(&path));
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            if let Some(parent) = p1.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&p1, export.chatml)?;
            std::fs::write(&p2, meta)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("could not write {}: {e}", path.display()))?;
        written.push(path.to_string_lossy().into_owned());
    }
    Ok(written)
}

/// Export an explicit backup ZIP containing `config.json`, custom `.css`
/// themes, ChatML exports of stored chats, and Adaptive Pathway beliefs (no
/// API keys or secrets). Works on every platform — important on Android where
/// OS Auto Backup is disabled (`allowBackup="false"`).
#[tauri::command]
pub async fn export_data_backup(app: AppHandle) -> Result<bool, String> {
    let mut zip = crate::zip_writer::ZipBuilder::new();

    if let Ok(cfg_dir) = crate::config::config_dir() {
        let cfg_path = cfg_dir.join("config.json");
        if let Ok(bytes) = std::fs::read(&cfg_path) {
            zip.add_bytes("config.json", &bytes)?;
        }
    }

    if let Ok(themes_dir) = crate::config::themes_dir() {
        if themes_dir.is_dir() {
            let _ = zip.add_directory_recursive(&themes_dir, "themes", 16 * 1024 * 1024);
        }
    }

    if let Ok(client) = crate::bigtiny::client::ensure_client(&app) {
        if let Ok(beliefs) = crate::bigtiny::pathway::list_beliefs(&client).await {
            if let Ok(bytes) = serde_json::to_vec_pretty(&beliefs) {
                zip.add_bytes("pathway-beliefs.json", &bytes)?;
            }
        }
        if let Ok((sessions, _total)) = crate::bigtiny::sessions::list_page(&app, 0, 500).await {
            let mut used = std::collections::HashSet::new();
            for s in sessions {
                let Some(id) = s
                    .get("sessionId")
                    .or_else(|| s.get("id"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let title = s
                    .get("title")
                    .or_else(|| s.get("name"))
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .unwrap_or("New Chat");
                let Ok(history) = client
                    .get_json_long(&format!("/api/chat/{id}/history?limit=10000"))
                    .await
                else {
                    continue;
                };
                let rows = history.as_array().cloned().unwrap_or_default();
                let metadata = crate::bigtiny::sessions::metadata(&client, id).await;
                if let Ok(export) = build(id, title, &metadata, &rows, None) {
                    let mut stem = file_stem(title);
                    if !used.insert(stem.clone()) {
                        stem = format!("{stem}-{}", &id[..id.len().min(8)]);
                        used.insert(stem.clone());
                    }
                    zip.add_bytes(&format!("chats/{stem}.chatml"), export.chatml.as_bytes())?;
                    if let Ok(meta_bytes) = serde_json::to_vec_pretty(&export.meta) {
                        zip.add_bytes(&format!("chats/{stem}.meta.json"), &meta_bytes)?;
                    }
                }
            }
        }
    }

    let date = chrono::Local::now().format("%Y-%m-%d");
    let zip_name = format!("kitty-backup-{date}.zip");
    let stage_dir = app
        .path()
        .app_cache_dir()
        .map_err(|e| format!("no cache directory to stage the backup in: {e}"))?
        .join("exports");
    let staged = stage_dir.join(format!("{zip_name}.{}", std::process::id()));

    {
        let staged_clone = staged.clone();
        tokio::task::spawn_blocking(move || zip.write_to_file(&staged_clone))
            .await
            .map_err(|e| format!("backup task panicked: {e}"))??;
    }

    let outcome = crate::commands::file::save_copy_via_dialog(&app, staged.clone(), zip_name).await;
    if let Err(e) = std::fs::remove_file(&staged) {
        tracing::warn!("could not remove staged backup {}: {e}", staged.display());
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<Value> {
        vec![
            json!({"id": "u1", "role": "user", "content": "Read a.txt", "created_at": "t1"}),
            json!({
                "id": "a1", "role": "assistant", "content": "",
                "reasoning": "I should read it.",
                "provider_id": "p1", "model": "m1",
                "tool_calls": "[{\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"lean_file_read\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]",
            }),
            json!({"id": "t1", "role": "tool", "tool_call_id": "c1", "content": "hello"}),
            json!({"id": "a2", "role": "assistant", "content": "It says hello.", "provider_id": "p1", "model": "m1"}),
            json!({"id": "u2", "role": "user", "content": "Thanks",
                   "memory_block": "## Relevant memory
- [p_1] x",
                   "memory_trace": "{\"status\":\"injected\"}"}),
            json!({"id": "a3", "role": "assistant", "content": "You're welcome.", "provider_id": "p2", "model": "m2"}),
        ]
    }

    #[test]
    fn a_chat_with_reasoning_and_tools_exports_both_files() {
        let meta = json!({"persona_override": "Be brief.", "cwd": "C:/chats/c1"});
        let e = build("s1", "Chat", &meta, &rows(), None).unwrap();
        assert!(e
            .chatml
            .starts_with("<|im_start|>system\nBe brief.<|im_end|>\n"));
        assert!(e.chatml.contains("<think>\nI should read it.\n</think>\n"));
        assert!(e
            .chatml
            .contains("[tool_call: lean_file_read → see meta.json#tool_calls[0]]"));
        assert!(e.chatml.contains("It says hello.<|im_end|>"));
        assert_eq!(e.meta["tool_calls"][0]["result"], "hello");
        assert_eq!(e.meta["tool_calls"][0]["arguments"]["path"], "a.txt");
        // Per-turn provider and model: the chat changed model part way.
        let assistants: Vec<&Value> = e.meta["turns"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["role"] == "assistant")
            .collect();
        assert_eq!(assistants[0]["model"], "m1");
        assert_eq!(assistants[1]["model"], "m2");
        assert_eq!(e.meta["cwd"], "C:/chats/c1");
        let users: Vec<&Value> = e.meta["turns"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["role"] == "user")
            .collect();
        assert_eq!(
            users[1]["memory_block"],
            "## Relevant memory
- [p_1] x"
        );
        assert_eq!(users[1]["memory_trace"]["status"], "injected");
        assert!(users[0]["memory_block"].is_null());
    }

    #[test]
    fn no_reasoning_means_no_think_block() {
        let plain = vec![
            json!({"id": "u", "role": "user", "content": "hi"}),
            json!({"id": "a", "role": "assistant", "content": "hello"}),
        ];
        let e = build("s", "t", &Value::Null, &plain, None).unwrap();
        assert!(!e.chatml.contains("<think>"));
        assert!(!e.chatml.contains("<|im_start|>system"));
    }

    #[test]
    fn export_from_here_is_truncated() {
        let e = build("s", "t", &Value::Null, &rows(), Some(2)).unwrap();
        assert!(e.chatml.contains("It says hello."));
        assert!(!e.chatml.contains("Thanks"));
        assert_eq!(e.meta["truncated_to_bubbles"], 2);
    }

    #[test]
    fn titles_become_safe_file_names() {
        assert_eq!(file_stem("a/b: c?"), "a_b_ c_");
        assert_eq!(file_stem("   "), "kitty-chat");
        assert_eq!(
            meta_path(Path::new("x/chat.chatml")),
            PathBuf::from("x/chat.meta.json")
        );
    }

    #[test]
    fn single_file_dest_distinguishes_saf_documents_from_trees() {
        assert!(is_single_file_dest(1, "C:/out/chat.chatml"));
        assert!(is_single_file_dest(
            1,
            "content://com.android.externalstorage.documents/document/123"
        ));
        assert!(!is_single_file_dest(
            1,
            "content://com.android.externalstorage.documents/tree/primary%3ADownload"
        ));
        assert!(!is_single_file_dest(2, "C:/out/folder"));
    }
}

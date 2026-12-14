//! Cartridges: the slash commands the engine runs from a declarative
//! definition (`/critique`, `/deepresearch`, and any an app registers), over
//! `/api/cartridges` and the chat's cartridge routes (`docs/CARTRIDGES.md`).
//!
//! Kitty owns none of a run: the engine picks the variant, runs each stage in
//! a session of its own, adds the deliverable to the chat and reports
//! `cartridge_progress` (forwarded as `cartridge://progress` by
//! `lifecycle::app_events`). Kitty lists the commands for the composer, turns
//! the user's attachments into text, starts, stops and reruns runs, and
//! renders the card.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::bigtiny::client::BigTinyClient;
use crate::bigtiny::turn_text::{self, InlineDocument};

/// The most text one attached file may add. A stage has no tools to page
/// through a long file, so a larger one is refused rather than cut.
const MAX_DOCUMENT_CHARS: usize = 400_000;

/// What the composer sends to start a run.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StartArgs {
    /// Without the slash.
    pub command: String,
    /// The user's words after the command.
    #[serde(default)]
    pub text: String,
    /// Pasted text and inlined documents.
    #[serde(default)]
    pub documents: Vec<InlineDocument>,
    /// Attached files, read to text here: a stage cannot open a file.
    #[serde(default)]
    pub attached_paths: Vec<String>,
    /// Run this variant rather than letting the engine choose.
    #[serde(default)]
    pub variant: Option<String>,
}

/// The cartridges Kitty may run: its own, then the engine's built-ins.
pub async fn list(client: &BigTinyClient) -> Result<Value, String> {
    let resp = client.get_json("/api/cartridges").await?;
    Ok(resp.get("cartridges").cloned().unwrap_or_else(|| json!([])))
}

/// Start a run tied to `session_id`. The engine stores the request in the
/// chat as Kitty lays out any turn (`turn_text::compose`), so a reloaded chat
/// shows the command with its document chips.
pub async fn start(
    client: &BigTinyClient,
    session_id: &str,
    args: StartArgs,
) -> Result<Value, String> {
    let command = args.command.trim().trim_start_matches('/').to_string();
    let mut documents = args.documents;
    let paths = args.attached_paths;
    let read = tokio::task::spawn_blocking(move || read_files(&paths))
        .await
        .map_err(|e| format!("reading the attachments failed: {e}"))??;
    documents.extend(read);

    let line = command_line(&command, &args.text);
    let body = json!({
        "command": command,
        "text": args.text.trim(),
        "documents": documents.iter().map(|d| d.content.as_str()).collect::<Vec<_>>(),
        "variant": args.variant.filter(|v| !v.is_empty()),
        "message": turn_text::compose(&line, &documents, &[]),
    });
    client
        .post_json_long(&format!("/api/chat/{session_id}/cartridge"), &body)
        .await
        .map_err(|e| start_error(&command, &e))
}

/// Run an earlier run's request again, as `variant` or as it ran.
pub async fn rerun(
    client: &BigTinyClient,
    run_id: &str,
    variant: Option<String>,
) -> Result<Value, String> {
    let body = json!({ "variant": variant.filter(|v| !v.is_empty()) });
    client
        .post_json(&format!("/api/cartridge-runs/{run_id}/rerun"), &body)
        .await
        .map_err(|e| start_error("", &e))
}

/// A chat's runs, newest first.
pub async fn runs_for_chat(client: &BigTinyClient, session_id: &str) -> Result<Value, String> {
    let resp = client
        .get_json(&format!("/api/chat/{session_id}/cartridge-runs"))
        .await?;
    Ok(resp.get("runs").cloned().unwrap_or_else(|| json!([])))
}

/// Stop a run. Nothing is added to the chat.
pub async fn cancel(client: &BigTinyClient, run_id: &str) -> Result<Value, String> {
    client
        .post_json(&format!("/api/cartridge-runs/{run_id}/cancel"), &json!({}))
        .await
}

/// `/critique is it ready?`, or `/deepresearch` alone.
pub fn command_line(command: &str, text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        format!("/{command}")
    } else {
        format!("/{command} {text}")
    }
}

/// Each attached file as a document of its text, labelled by its name.
fn read_files(paths: &[String]) -> Result<Vec<InlineDocument>, String> {
    let mut out = Vec::new();
    for raw in paths.iter().map(|p| p.trim()).filter(|p| !p.is_empty()) {
        let path = std::path::Path::new(raw);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| raw.to_string());
        if path.is_dir() {
            return Err(format!(
                "{name} is a folder. Attach the files in it instead."
            ));
        }
        let text = kitty_doc::extract::extract_document_text(path).map_err(|e| {
            tracing::warn!("could not read {raw} for a cartridge: {e}");
            format!("Kitty could not read the text of {name}.")
        })?;
        if text.trim().is_empty() {
            return Err(format!("{name} has no text Kitty can read."));
        }
        if text.chars().count() > MAX_DOCUMENT_CHARS {
            return Err(format!(
                "{name} is too long to send whole. Attach a shorter part of it."
            ));
        }
        out.push(InlineDocument {
            label: name,
            content: text,
            pinned: false,
        });
    }
    Ok(out)
}

/// The engine's JSON error body inside a client error string, if it has one.
fn error_body(e: &str) -> Option<Value> {
    let start = e.find('{')?;
    let end = e.rfind('}')?;
    serde_json::from_str(e.get(start..=end)?).ok()
}

/// What to tell the user when a run would not start.
pub fn start_error(command: &str, e: &str) -> String {
    tracing::warn!("cartridge /{command} did not start: {e}");
    let body = error_body(e);
    let message = body
        .as_ref()
        .and_then(|b| b.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let shown = if command.is_empty() {
        "This command".to_string()
    } else {
        format!("/{command}")
    };
    if let Some(missing) = body
        .as_ref()
        .and_then(|b| b.get("missing_tools"))
        .and_then(Value::as_array)
    {
        let web = missing
            .iter()
            .filter_map(Value::as_str)
            .any(|t| t.starts_with("lean_web_"));
        return if web {
            format!("{shown} searches the web, and Kitty's web tools are off. Turn them on in Settings → MCP servers.")
        } else {
            format!("{shown} needs tools Kitty has switched off. Check Settings → MCP servers.")
        };
    }
    if message.contains("works on a draft") {
        return format!("{shown} works on a draft: attach or paste it, then send again.");
    }
    if message.contains("busy") {
        return "This chat is busy. Wait for it to finish, or stop what is running, then send again."
            .to_string();
    }
    if message.starts_with("no cartridge has the command") {
        return format!("Kitty's engine has no {shown}. It updates when it restarts.");
    }
    if message.starts_with("no such run") || message.starts_with("no such session") {
        return "That run is no longer there.".to_string();
    }
    format!("{shown} could not start.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_leaves_out_an_empty_request() {
        assert_eq!(command_line("critique", "  "), "/critique");
        assert_eq!(
            command_line("critique", " is it ready? "),
            "/critique is it ready?"
        );
    }

    #[test]
    fn a_refusal_is_explained_from_the_engines_own_reason() {
        let tools = r#"Kitty's engine answered 409 Conflict: {"error":"/deepresearch needs tools","missing_tools":["lean_web_search"]}"#;
        assert!(start_error("deepresearch", tools).contains("web tools are off"));
        let busy = r#"That chat is busy finishing a reply; try again in a moment. ({"error":"this chat is busy: a cartridge run is in progress"})"#;
        assert!(start_error("critique", busy).starts_with("This chat is busy"));
        let draft = r#"Kitty's engine answered 400 Bad Request: {"error":"/critique works on a draft: paste or attach the text to work on"}"#;
        assert!(start_error("critique", draft).contains("attach or paste"));
        assert_eq!(
            start_error("critique", "Could not reach Kitty's engine: refused"),
            "/critique could not start."
        );
    }

    #[test]
    fn an_attached_file_becomes_a_document_named_after_it() {
        let dir = std::env::temp_dir().join(format!("kitty-cart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("draft.md");
        std::fs::write(&file, "# Title\n\nThe draft.").unwrap();
        let docs = read_files(&[file.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(docs[0].label, "draft.md");
        assert!(docs[0].content.contains("The draft."));
        assert!(read_files(&[dir.to_string_lossy().into_owned()])
            .unwrap_err()
            .contains("is a folder"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

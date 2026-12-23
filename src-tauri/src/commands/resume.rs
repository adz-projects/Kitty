//! Where the user left off: the chat that was open and the messages typed but
//! not sent, so an app Android closed in the background reopens as it was.
//!
//! The contents are the frontend's (`src/lib/resume.ts`); this only keeps one
//! small file for it. Not `config.json`, which every open window reloads on a
//! save, and not the webview's `localStorage`, which reaches the disk some
//! seconds later, when the app may already be gone. No chat history goes in
//! here: that lives in the engine.

use std::path::Path;

use serde_json::Value;

const FILE: &str = "resume.json";
/// Far above any real set of drafts; a runaway one is refused, not written.
const MAX_BYTES: usize = 2 * 1024 * 1024;

/// What was saved last, or `None` on a first launch. A file that cannot be
/// read is nothing worth reporting: the app opens on a new chat.
#[tauri::command]
pub async fn get_resume_state() -> Result<Option<Value>, String> {
    let dir = crate::config::config_dir().map_err(|e| e.to_string())?;
    Ok(tokio::task::spawn_blocking(move || read(&dir))
        .await
        .unwrap_or_default())
}

#[tauri::command]
pub async fn set_resume_state(state: Value) -> Result<(), String> {
    let dir = crate::config::config_dir().map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || write(&dir, &state))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| {
            tracing::warn!("could not save where the user left off: {e}");
            "Could not save your unsent message.".to_string()
        })
}

fn read(dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(dir.join(FILE)).ok()?;
    serde_json::from_str(&text)
        .map_err(|e| tracing::warn!("{FILE} is not readable: {e}"))
        .ok()
}

/// Replaced whole through a rename, so a kill mid-write leaves the old one.
fn write(dir: &Path, state: &Value) -> std::io::Result<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let text = state.to_string();
    if text.len() > MAX_BYTES {
        return Err(std::io::Error::other(format!("{} bytes", text.len())));
    }
    let tmp = dir.join("resume.json.tmp");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, dir.join(FILE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_is_saved_is_read_back_and_the_last_one_wins() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()), None);
        write(dir.path(), &json!({ "drafts": { "new": "a" } })).unwrap();
        write(dir.path(), &json!({ "drafts": { "new": "ab" } })).unwrap();
        assert_eq!(read(dir.path()), Some(json!({ "drafts": { "new": "ab" } })));
    }

    #[test]
    fn a_broken_file_reads_as_nothing_and_an_oversized_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), "{ half").unwrap();
        assert_eq!(read(dir.path()), None);
        write(dir.path(), &json!("ok")).unwrap();
        assert!(write(dir.path(), &json!("x".repeat(MAX_BYTES + 1))).is_err());
        assert_eq!(read(dir.path()), Some(json!("ok")));
    }
}

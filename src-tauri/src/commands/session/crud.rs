//! Session create/list/resume/fork/delete — the CRUD half of session
//! lifecycle commands.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::config;
use crate::state::AppState;

use super::{
    chats_base_dir, chats_roots, copy_dir_all, fresh_chat_folder, is_default_folder, resolve_cwd,
    ThinkingEffort, CHATS_DIR_NAME,
};

/// Details returned when a session is created, for the chat UI.
#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: String,
    /// `None` when the active model doesn't support effort control at all.
    pub thinking_effort: Option<ThinkingEffort>,
    /// True when `cwd` is a private per-chat folder (no explicit working
    /// directory chosen) — the chat header renders this as "thought partner".
    pub is_default_folder: bool,
    /// The **Kitty profile id** this session was pinned to at birth, and the
    /// model with it.
    ///
    /// The daemon has always been told the pin; the frontend never was. So
    /// `newSession` left `sessionProviderId` null, and `refreshProvider` fell
    /// back to whichever profile currently carries the global `active` flag —
    /// which is why changing the default in Settings re-pointed the model,
    /// badge, vision gate and system prompt of every already-open chat.
    ///
    /// The card's id, which is also its id in the engine's registry.
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    /// A resumed chat's transcript, as the same `{event, payload}` pairs a
    /// live turn emits (`chat://user-message`, `chat://message-delta`, ...).
    /// Returned to the window that asked rather than broadcast: emitted, it
    /// reached every window, and any other window showing the same chat
    /// appended the whole history again. Empty for a new chat.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub replay: Vec<serde_json::Value>,
    /// For a resumed chat: whether Kitty has a turn running in it right now,
    /// so the window need not ask separately.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy: Option<bool>,
}

/// Start a new session. An explicit `cwd` (e.g. a dropped folder) overrides
/// the default per-chat folder. The session is stamped with the currently-active provider/model from birth
/// (per-session provider isolation), so a later global provider change never
/// retroactively flips this session.
#[tauri::command]
pub async fn new_session(app: AppHandle, cwd: Option<String>) -> Result<SessionInfo, String> {
    // Pin the default card onto this session, and give it that card's system
    // prompt now rather than on the first send, so every turn - including a
    // scheduled run's - has it.
    let card = {
        let state = app.state::<AppState>();
        let cfg = state.config.lock().unwrap();
        cfg.active_provider_id
            .as_deref()
            .and_then(|id| cfg.card(id))
            .filter(|p| p.is_usable())
    };
    let (provider, model) = match &card {
        Some(p) => (Some(p.id.clone()), p.models.first().cloned()),
        None => (None, None),
    };
    let cwd = match cwd.filter(|c| !c.trim().is_empty()) {
        Some(c) => {
            let folder = c.replace('\\', "/");
            // Before the folder is made.
            crate::bigtiny::sessions::check_new_chat_folder(&app, card.as_ref(), &folder)?;
            let c_for_blocking = c.clone();
            tokio::task::spawn_blocking(move || std::fs::create_dir_all(&c_for_blocking))
                .await
                .map_err(|e| format!("working-directory creation task panicked: {e}"))?
                .map_err(|e| format!("could not create the working directory {c}: {e}"))?;
            folder
        }
        None => resolve_cwd(&app).await?,
    };
    // A folder the user chose is where the chat works, not its own folder: it
    // falls back to the private one on a provider that keeps chats to theirs.
    let chosen = (!crate::commands::is_default_folder(&app, &cwd)).then(|| cwd.clone());
    let own = match chosen {
        Some(_) => resolve_cwd(&app).await?,
        None => cwd,
    };
    let mut info =
        crate::bigtiny::sessions::create(&app, own, provider.clone(), model, provider).await?;
    if let Some(folder) = chosen {
        crate::bigtiny::sessions::start_in(&app, &info.session_id, &folder).await?;
        info.cwd = folder;
        info.is_default_folder = false;
    }
    if !info.is_default_folder {
        crate::config::record_recent_working_dir(&app, &info.cwd);
    }
    let persona = card
        .as_ref()
        .map(crate::config::providers::system_prompt_for)
        .unwrap_or_else(crate::config::providers::default_system_prompt);
    if let Err(e) =
        crate::bigtiny::sessions::update_persona_override(&app, &info.session_id, &persona).await
    {
        tracing::warn!("could not set the new chat's system prompt: {e}");
    }
    Ok(info)
}

/// One page of past sessions (raw session objects; the frontend parses
/// them), newest first, with the total so the list can load more.
#[tauri::command]
pub async fn list_sessions(
    app: AppHandle,
    offset: Option<u32>,
    limit: Option<u32>,
) -> Result<Value, String> {
    let (sessions, total) = crate::bigtiny::sessions::list_page(
        &app,
        offset.unwrap_or(0),
        limit.unwrap_or(100).min(500),
    )
    .await?;
    Ok(json!({ "sessions": sessions, "total": total }))
}

/// Search every chat's messages: one `{sessionId, title, snippet}` per chat.
#[tauri::command]
pub async fn search_sessions(app: AppHandle, query: String) -> Result<Vec<Value>, String> {
    crate::bigtiny::sessions::search(&app, &query).await
}

/// Whether a chat's memory is paused (incognito).
#[tauri::command]
pub async fn get_session_pause(app: AppHandle, session_id: String) -> Result<bool, String> {
    Ok(crate::bigtiny::sessions::is_paused(&app, &session_id).await)
}

/// Resume a session. The conversation replays as `chat://*` events during the
/// call; returns the session's mode info.
#[tauri::command]
pub async fn load_session(
    app: AppHandle,
    session_id: String,
    cwd: String,
) -> Result<SessionInfo, String> {
    crate::bigtiny::sessions::load(&app, session_id, cwd).await
}

/// Read a session's transcript without resuming it. Backs Settings ->
/// Specialists' delegate-run accordion; see `bigtiny::sessions::transcript` for
/// why this is not `load_session`.
#[tauri::command]
pub async fn fetch_session_transcript(
    app: AppHandle,
    session_id: String,
) -> Result<Vec<serde_json::Value>, String> {
    crate::bigtiny::sessions::transcript(&app, session_id).await
}

/// Branch a chat: a new chat with its history up to `truncate_from` bubbles
/// (all of it when `None`), its own copy of the chat folder (so deleting
/// either never takes the other's files, decision #42), the same card, a
/// record of where it came from, and the title "Branch of …".
#[tauri::command]
pub async fn fork_session(
    app: AppHandle,
    session_id: String,
    cwd: String,
    truncate_from: Option<i64>,
) -> Result<SessionInfo, String> {
    branch(&app, &session_id, &cwd, truncate_from).await
}

async fn branch(
    app: &AppHandle,
    session_id: &str,
    cwd: &str,
    truncate_from: Option<i64>,
) -> Result<SessionInfo, String> {
    let client = crate::bigtiny::client::ensure_client(app)?;
    let meta = crate::bigtiny::sessions::metadata(&client, session_id).await;
    let title = crate::bigtiny::sessions::title(&client, session_id).await;
    let (new_id, at_message_id) =
        crate::bigtiny::sessions::fork_raw(app, session_id, truncate_from).await?;

    // The branch's own folder: a copy of the original's private chat folder.
    // A user's own project folder is shared on purpose and stays shared.
    let chat_dir = meta
        .get("chat_dir")
        .and_then(|v| v.as_str())
        .unwrap_or(cwd)
        .to_string();
    let mut patch = json!({
        "branched_from": { "session_id": session_id, "message_id": at_message_id },
    });
    let mut new_cwd = cwd.to_string();
    if is_default_folder(app, &chat_dir) {
        let folder = fresh_chat_folder(app).await?;
        let (from, to) = (PathBuf::from(&chat_dir), folder.clone());
        tokio::task::spawn_blocking(move || {
            if from.is_dir() {
                copy_dir_all(&from, &to)
            } else {
                Ok(())
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("could not copy the chat folder for the branch: {e}"))?;
        let folder = folder.to_string_lossy().replace('\\', "/");
        patch["chat_dir"] = json!(folder);
        if cwd.replace('\\', "/") == chat_dir.replace('\\', "/") {
            patch["cwd"] = json!(folder);
            new_cwd = folder;
        }
    }
    client
        .patch_json(&format!("/api/chat/{new_id}/config"), &patch)
        .await?;
    let branch_title = format!("Branch of {title}");
    crate::bigtiny::sessions::rename(app, &new_id, &branch_title).await?;
    let _ = app.emit(
        "session://renamed",
        json!({ "sessionId": new_id, "title": branch_title }),
    );

    let text_of = |k: &str| {
        meta.get(k)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    Ok(crate::bigtiny::sessions::info(
        app,
        new_id,
        new_cwd,
        text_of("provider"),
        text_of("model"),
    ))
}

/// Move a chat to another card (decision #24): chats stay on their card, so
/// this makes a new one. With `keep_context` it is a branch of the whole chat
/// on the new card; without, a fresh chat on it. The original is untouched.
#[tauri::command]
pub async fn branch_to_provider(
    app: AppHandle,
    session_id: String,
    cwd: String,
    provider_id: String,
    keep_context: bool,
) -> Result<SessionInfo, String> {
    let card = {
        let state = app.state::<AppState>();
        let cfg = state.config.lock().unwrap();
        cfg.card(&provider_id).filter(|p| p.is_usable())
    }
    .ok_or("That model can't be used; choose another.")?;
    crate::config::providers::test_connection(&card)
        .await
        .map_err(|e| format!("Can't switch to {} — {e}", card.name))?;
    let model = card.models.first().cloned().unwrap_or_default();

    let mut info = if keep_context {
        branch(&app, &session_id, &cwd, None).await?
    } else {
        let folder = fresh_chat_folder(&app).await?;
        let folder = folder.to_string_lossy().replace('\\', "/");
        crate::bigtiny::sessions::create(
            &app,
            folder,
            Some(card.id.clone()),
            Some(model.clone()),
            Some(card.id.clone()),
        )
        .await?
    };
    crate::bigtiny::providers::set_session_provider(&app, &info.session_id, &card.id, &model).await;
    if let Err(e) = crate::bigtiny::sessions::update_persona_override(
        &app,
        &info.session_id,
        &crate::config::providers::system_prompt_for(&card),
    )
    .await
    {
        tracing::warn!("could not set the branch's system prompt: {e}");
    }
    info.provider_id = Some(card.id);
    info.model_id = Some(model);
    Ok(info)
}

/// Move every chat folder under the chats base `from` to the current base,
/// and repoint the chats that used them (decision #51). Returns how many
/// were moved. A folder that cannot be moved stays, and so does its chat's
/// path - still a recognized chat folder, through `chats_roots_history`.
#[tauri::command]
pub async fn move_chat_folders(app: AppHandle, from: String) -> Result<usize, String> {
    let old_root = PathBuf::from(&from).join(CHATS_DIR_NAME);
    let new_root = chats_base_dir(&app).join(CHATS_DIR_NAME);
    if old_root == new_root {
        return Ok(0);
    }
    let client = crate::bigtiny::client::ensure_client(&app)?;
    let mut sessions: Vec<Value> = Vec::new();
    let mut offset = 0u32;
    loop {
        let (page, _) = crate::bigtiny::sessions::list_page(&app, offset, 500).await?;
        if page.is_empty() {
            break;
        }
        offset += page.len() as u32;
        sessions.extend(page);
    }
    let mut moved = 0usize;
    for s in &sessions {
        let (Some(id), Some(cwd)) = (
            s.get("sessionId").and_then(|v| v.as_str()),
            s.get("cwd").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        if !strictly_under(&old_root, cwd) {
            continue;
        }
        let src = PathBuf::from(cwd);
        let Some(name) = src.file_name().map(|n| n.to_owned()) else {
            continue;
        };
        let dst = new_root.join(name);
        let (s2, d2) = (src.clone(), dst.clone());
        let ok = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(d2.parent().unwrap_or(&d2))?;
            // A rename where possible; across drives, copy then remove.
            if std::fs::rename(&s2, &d2).is_err() {
                copy_dir_all(&s2, &d2)?;
                std::fs::remove_dir_all(&s2)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Err(e) = ok {
            tracing::warn!("could not move chat folder {cwd}: {e}");
            continue;
        }
        let dst = dst.to_string_lossy().replace('\\', "/");
        let _ = client
            .patch_json(
                &format!("/api/chat/{id}/config"),
                &json!({ "cwd": dst, "chat_dir": dst }),
            )
            .await;
        moved += 1;
    }
    Ok(moved)
}

fn strictly_under(root: &Path, cwd: &str) -> bool {
    let root = root.to_string_lossy().replace('\\', "/");
    let root = root.trim_end_matches('/').to_ascii_lowercase();
    let cwd = cwd
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    cwd.strip_prefix(&root)
        .is_some_and(|rel| rel.starts_with('/'))
}

/// Record that this window is now displaying `session_id` — used so a
/// notification for that session can later be focused at the *specific*
/// window it lives in (`windows::window_label_for_session`) instead of
/// always opening a generic fallback window, and so the notification gate
/// can check whether that particular window is currently focused rather
/// than a fixed pair of singleton labels. Called by the frontend right
/// after any successful session establish/switch (`newSession`/
/// `loadSession`'s success paths) — deliberately a separate command rather
/// than folded into `new_session`/`load_session` themselves, since those are
/// also called directly with no invoking window at all (the headless
/// scheduled-task runner, `lifecycle/scheduler.rs`).
///
/// A session is shown by at most one window at a time, so before inserting
/// the new binding this clears any *other* label still pointing at the same
/// `session_id` — e.g. the overlay's own entry right after Expand hands the
/// session off to a brand-new `chat-N` window (the overlay resets its own
/// local state to blank but was never told to unbind). Without this, two
/// labels could map to the same session id at once, and
/// `window_label_for_session`'s `HashMap` scan could non-deterministically
/// return the stale one instead of the window actually showing it —
/// confirmed as the cause of "notification fires even though the right
/// window is focused" and "clicking opens the wrong window".
#[tauri::command]
pub fn bind_window_session(
    window: tauri::Window,
    state: tauri::State<'_, AppState>,
    session_id: String,
) -> Result<(), String> {
    let mut map = state.chat_windows.lock().unwrap();
    rebind_session(&mut map, window.label(), session_id);
    Ok(())
}

/// Report whether the app is in the foreground, driven by the webview's
/// `visibilitychange`. On Android this is the only reliable "is the user
/// looking?" signal (no per-window focus model there), and it gates the
/// turn-complete notification — see `AppState::foreground` and
/// `notifications::notify_if_hidden`. On desktop the toast gate uses per-window
/// `is_focused()` and ignores this, but the frontend still reports it uniformly.
#[tauri::command]
pub fn set_app_foreground(state: tauri::State<'_, AppState>, foreground: bool) {
    state
        .foreground
        .store(foreground, std::sync::atomic::Ordering::SeqCst);
}

/// Pure logic behind `bind_window_session` — factored out so the
/// stale-binding cleanup is unit-testable without needing a real
/// `tauri::Window`/`AppHandle`.
pub(crate) fn rebind_session(
    map: &mut std::collections::HashMap<String, Option<String>>,
    keep_label: &str,
    session_id: String,
) {
    for (label, sid) in map.iter_mut() {
        if label != keep_label && sid.as_deref() == Some(session_id.as_str()) {
            *sid = None;
        }
    }
    map.insert(keep_label.to_string(), Some(session_id));
}

/// What a chat's model calls add up to: tokens, the cached share and cost.
#[tauri::command]
pub async fn chat_usage(app: AppHandle, session_id: String) -> Result<Value, String> {
    let stats = crate::bigtiny::sessions::get_stats(&app, &session_id).await?;
    Ok(stats.get("usage").cloned().unwrap_or(Value::Null))
}

/// Manually compact the current session's context (`/compact`). Forwards to
/// the daemon's `POST /api/chat/{id}/compact` and returns the result
/// `{compacted, messages_compacted, tokens_before, tokens_after}` so the UI
/// can show what was folded.
#[tauri::command]
pub async fn compact_session(
    app: AppHandle,
    session_id: String,
) -> Result<serde_json::Value, String> {
    crate::bigtiny::sessions::compact(&app, &session_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn temp_chats_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitty-chats-test-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = dir.join("chats");
        // Anchors the canonical root (creates it if missing, like
        // `chat_folder_is_deletable` itself does).
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn chat_folder_is_deletable_allows_a_real_session_folder() {
        let root = temp_chats_root("real");
        let session = root.join("s1");
        {
            // The per-chat folder is created (as `resolve_cwd` would).
            std::fs::create_dir_all(&session).unwrap();
        }
        assert!(chat_folder_is_deletable(&session.to_string_lossy(), &root));
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn chat_folder_is_deletable_accepts_a_subdirectory_of_a_session() {
        let root = temp_chats_root("sub");
        let sub = root.join("s1").join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(chat_folder_is_deletable(&sub.to_string_lossy(), &root));
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn chat_folder_is_deletable_rejects_dot_dot_escape_only_a_string_check_misses() {
        let root = temp_chats_root("escape");
        let outside = root.parent().unwrap().join("Other");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(root.join("X")).unwrap();

        // "<base>/chats/X/../../Other" starts with "<base>/chats/" so the old
        // string-prefix check passed, but it canonicalizes to a *sibling* of
        // the chats tree — must be refused.
        let crafted = format!(
            "{}/X/../../Other",
            root.to_string_lossy().replace('\\', "/")
        );
        assert!(!chat_folder_is_deletable(&crafted, &root));
        assert!(outside.exists(), "the outside dir must survive untouched");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn chat_folder_is_deletable_distinguishes_a_chats2_sibling() {
        // `C:\chats` vs `C:\chats2` — the component-boundary case.
        let root = temp_chats_root("boundary");
        let sibling = root.parent().unwrap().join("chats2");
        std::fs::create_dir_all(sibling.join("foo")).unwrap();
        assert!(!chat_folder_is_deletable(
            &sibling.join("foo").to_string_lossy(),
            &root
        ));
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn chat_folder_is_deletable_rejects_an_absolute_outside_path() {
        let root = temp_chats_root("outside");
        let elsewhere =
            std::env::temp_dir().join(format!("kitty-chats-elsewhere-{}", std::process::id()));
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert!(!chat_folder_is_deletable(
            &elsewhere.to_string_lossy(),
            &root
        ));
        let _ = std::fs::remove_dir_all(&elsewhere);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn chat_folder_is_deletable_rejects_a_missing_cwd() {
        let root = temp_chats_root("missing");
        let ghost = root.join("never-created");
        assert!(!chat_folder_is_deletable(&ghost.to_string_lossy(), &root));
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn chat_folder_is_deletable_never_deletes_the_chats_root_itself() {
        // "…/chats/X/.." canonicalizes to the chats root — the boundary, not
        // strictly inside. Allowing it would nuke every chat folder at once.
        let root = temp_chats_root("root");
        std::fs::create_dir_all(root.join("X")).unwrap();
        let crafted = format!("{}/X/..", root.to_string_lossy().replace('\\', "/"));
        assert!(!chat_folder_is_deletable(&crafted, &root));
        assert!(
            root.exists(),
            "the chats root itself must never be deletable"
        );
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn rebind_session_clears_stale_other_label() {
        // The exact bug this guards against: Expand hands session "s1" off
        // to a new "chat-1" window, but the overlay's own stale entry (still
        // pointing at "s1" since nothing ever explicitly unbinds it) must be
        // cleared, or the reverse lookup could non-deterministically pick
        // the wrong (hidden) window.
        let mut map = HashMap::new();
        map.insert("overlay".to_string(), Some("s1".to_string()));
        rebind_session(&mut map, "chat-1", "s1".to_string());
        assert_eq!(map.get("overlay"), Some(&None));
        assert_eq!(map.get("chat-1"), Some(&Some("s1".to_string())));
    }

    #[test]
    fn rebind_session_leaves_unrelated_bindings_untouched() {
        let mut map = HashMap::new();
        map.insert("main".to_string(), Some("other-session".to_string()));
        rebind_session(&mut map, "chat-1", "s1".to_string());
        assert_eq!(map.get("main"), Some(&Some("other-session".to_string())));
        assert_eq!(map.get("chat-1"), Some(&Some("s1".to_string())));
    }

    #[test]
    fn rebind_session_same_window_rebinding_same_session_stays_bound() {
        let mut map = HashMap::new();
        map.insert("chat-1".to_string(), Some("s1".to_string()));
        rebind_session(&mut map, "chat-1", "s1".to_string());
        assert_eq!(map.get("chat-1"), Some(&Some("s1".to_string())));
    }

    #[test]
    fn rebind_session_switching_a_window_to_a_different_session_updates_in_place() {
        // Same window, different session (e.g. clicking a different chat in
        // SessionList) — no other label involved, just a plain overwrite.
        let mut map = HashMap::new();
        map.insert("main".to_string(), Some("s1".to_string()));
        rebind_session(&mut map, "main", "s2".to_string());
        assert_eq!(map.get("main"), Some(&Some("s2".to_string())));
    }
}

/// True when `cwd` names a directory *strictly inside* the chats tree
/// (`<base>/chats`). Both sides are canonicalized first, so a `cwd` like
/// `<chats>/X/../../Other` — which passes a raw string-prefix check yet
/// resolves outside the chats tree — is correctly rejected. A `cwd` that
/// can't be canonicalized (doesn't exist on disk) is never deletable.
///
/// The comparison is component-based (`strip_prefix`), so `C:\chats` can
/// never claim `C:\chats2\foo` as a descendant. Windows canonicalization
/// produces the same on-disk casing on both sides, so the component match is
/// reliable there too.
fn chat_folder_is_deletable(cwd: &str, chats_root: &Path) -> bool {
    let Ok(root) = canonicalize_or_create(chats_root) else {
        return false;
    };
    let Ok(cwd) = std::fs::canonicalize(cwd) else {
        return false;
    };
    // `strip_prefix` on canonical paths — a path that resolves to the root
    // itself (e.g. `…/chats/X/..`) has an empty remainder and is NOT strictly
    // inside: deleting it would take out every chat folder at once.
    match cwd.strip_prefix(&root) {
        Ok(rel) => !rel.as_os_str().is_empty(),
        Err(_) => false,
    }
}

/// `chats_root` may not exist yet (a fresh install with no sessions); give the
/// canonicalizer a stable anchor by creating it first.
fn canonicalize_or_create(dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    std::fs::canonicalize(dir)
}

/// Delete a session. If `cwd` sits under the private `Documents/Kitty/chats/`
/// prefix (i.e. it was never an explicit user-chosen working directory — see
/// `resolve_cwd`), also remove that directory. The prefix check is a hard
/// safety gate: a custom/explicit folder is never touched (Round-3 item 25).
#[tauri::command]
pub async fn delete_session(
    app: AppHandle,
    session_id: String,
    cwd: Option<String>,
) -> Result<(), String> {
    crate::bigtiny::sessions::delete(&app, &session_id).await?;
    // Belt-and-suspenders alongside `forActive`'s stale-event guard in
    // chatStore.ts: without this, a deleted session id could linger in
    // `in_flight_sessions` (set by `send_prompt` in prompt.rs) until its
    // in-flight turn's own cleanup runs, however long that takes.
    app.state::<AppState>()
        .in_flight_sessions
        .lock()
        .unwrap()
        .remove(&session_id);
    if let Some(cwd) = cwd {
        // Only remove a folder that sits strictly inside the chats base's
        // `chats/` dir (a Kitty-created per-chat folder) — never a user's own
        // directory. Canonicalized (not a raw string prefix), so a malicious
        // `…/chats/X/../../Other` can't redirect the delete outside the tree.
        if chats_roots(&app)
            .iter()
            .any(|root| chat_folder_is_deletable(&cwd, root))
        {
            let cwd_for_delete = cwd.replace('\\', "/");
            let _ =
                tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&cwd_for_delete)).await;
        } else {
            tracing::warn!("refusing to delete session folder outside the chats tree: {cwd}");
        }
    }
    // Cross-window live-update, mirroring `session://created` (Round-4 item 6)
    // — without this, another window's sidebar/recents keeps showing this
    // session until it happens to refresh for some other reason (confirmed
    // real gap: `regenerate()`'s background cleanup of the superseded session
    // it forked away from has no other way to reach a different window).
    let _ = app.emit("session://deleted", json!({ "sessionId": session_id }));
    Ok(())
}

/// Manual rename from the session list UI. Distinct from the auto-derived
/// title BigTiny writes after the first turn (`chat://session-title`) — this
/// is a direct user overwrite, and BigTiny never re-derives a title once one
/// is set, so a manual rename sticks.
#[tauri::command]
pub async fn rename_session(
    app: AppHandle,
    session_id: String,
    title: String,
) -> Result<(), String> {
    crate::bigtiny::sessions::rename(&app, &session_id, &title).await?;
    // Every window's list and header, not just the one that renamed (#48).
    let _ = app.emit(
        "session://renamed",
        json!({ "sessionId": session_id, "title": title }),
    );
    Ok(())
}

/// Delete every session (Settings → General "Clear all chat history" — a
/// standalone destructive action, unrelated to provider switching). Also
/// clears `session_folders` (app-side organization that can't refer to a
/// now-deleted session) and the active-session pointer.
///
/// "Every session" now means *every session Kitty owns*, and that is enforced
/// by the daemon rather than by this function being careful. `sessions::list`
/// is `GET /api/chat/`, which is filtered by the caller's `app_id`, and each
/// delete is ownership-checked and answers 404 for a session belonging to
/// somebody else. Under V1 this genuinely did clear the whole daemon, which
/// was harmless only because Kitty was the sole client; with a shared daemon
/// it would have wiped another application's history from a Kitty settings
/// toggle. The fix is the daemon's scoping, not a narrower loop here.
#[tauri::command]
pub async fn clear_all_sessions(app: AppHandle) -> Result<usize, String> {
    // Every page, not just the first screenful (#47): read them all first,
    // then delete, so the deletes cannot shift pages still to be read.
    let mut sessions: Vec<Value> = Vec::new();
    let mut offset = 0u32;
    loop {
        let (page, _) = crate::bigtiny::sessions::list_page(&app, offset, 500).await?;
        if page.is_empty() {
            break;
        }
        offset += page.len() as u32;
        sessions.extend(page);
    }

    let roots = chats_roots(&app);

    let mut deleted = 0usize;
    let mut last_err: Option<String> = None;
    for s in &sessions {
        let Some(sid) = s.get("sessionId").and_then(|v| v.as_str()) else {
            continue;
        };
        match crate::bigtiny::sessions::delete(&app, sid).await {
            Ok(_) => {
                deleted += 1;
                if let Some(cwd) = s.get("cwd").and_then(|v| v.as_str()) {
                    // Same canonical, strictly-inside guard as `delete_session`
                    // — never let a crafted cwd redirect the folder cleanup
                    // outside the chats tree.
                    if roots.iter().any(|root| chat_folder_is_deletable(cwd, root)) {
                        let cwd_for_delete = cwd.replace('\\', "/");
                        let _ = tokio::task::spawn_blocking(move || {
                            std::fs::remove_dir_all(&cwd_for_delete)
                        })
                        .await;
                    } else {
                        tracing::warn!(
                            "refusing to delete session folder outside the chats tree: {cwd}"
                        );
                    }
                }
            }
            Err(e) => last_err = Some(e), // keep going; one bad id shouldn't abort the rest
        }
    }

    {
        let state = app.state::<AppState>();
        let mut cfg = state.config.lock().unwrap();
        cfg.session_folders.clear();
        config::save(&cfg).map_err(|e| e.to_string())?;
        *state.active_session.lock().unwrap() = None;
    }
    // Deliberately not re-emitting `session://active` with a null payload here
    // — `onActiveSession`'s only consumer (`main/App.tsx`) assumes a real
    // `SessionInfo` and dereferences `info.session_id` unconditionally, so a
    // null payload would throw there. `session://cleared` below is what
    // already-open windows react to instead (SessionList/chatStore both blank
    // their own state directly, the same pattern `handOffToMain` uses).
    let _ = app.emit("session://cleared", json!({ "deleted": deleted }));

    match last_err {
        Some(e) if deleted == 0 => Err(e),
        _ => Ok(deleted),
    }
}

//! Session CRUD over BigTiny's REST API, translated into the exact shapes the
//! frontend already consumes from the goosed path: `SessionInfo` returns,
//! goosed-style raw session objects for `list_sessions` (`parseSession` in
//! types.ts reads `sessionId`/`title`/`cwd`/`updatedAt`), and `chat://*`
//! replay events during `load`.

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::bigtiny::client::{ensure_client, BigTinyClient};
use crate::commands::SessionInfo;

/// BigTiny has no ACP-style modes handshake — HITL policy lives server-side
/// and the chat/agentic override is client-side either way. The one live field
/// is `thinking_effort`, resolved against the chat's own card so the picker
/// appears only where that card's model takes an effort control (see
/// `bigtiny::effort`); everything else is fixed.
fn session_info(
    app: &AppHandle,
    session_id: String,
    cwd: String,
    provider_id: Option<String>,
    model_id: Option<String>,
) -> SessionInfo {
    if let Some(card) = provider_id.as_deref() {
        crate::bigtiny::effort::remember_session_card(
            app,
            &session_id,
            card,
            model_id.as_deref().unwrap_or(""),
        );
    }
    let thinking_effort = crate::bigtiny::effort::thinking_effort_for(app, &session_id);
    let is_default_folder = crate::commands::is_default_folder(app, &cwd);
    SessionInfo {
        session_id,
        cwd,
        thinking_effort,
        is_default_folder,
        provider_id,
        model_id,
        replay: Vec::new(),
        busy: None,
    }
}

/// Create a session (`POST /api/chat/` with the per-chat folder as `cwd`).
/// `mode` ("chat"|"agentic", matching Kitty's own `modeOverride` vocabulary
/// verbatim) seeds BigTiny's directory-sandboxing scope for this session
/// from the very first tool call, rather than leaving it unset until a
/// later `PATCH /config` — see `update_mode`'s doc comment for why that gap
/// would matter. `provider`/`model` (optional) pin this session to a specific
/// provider from birth — per-session provider isolation: the daemon stores
/// them in session metadata and resolves at send time, so later global
/// provider changes never flip this session.
#[allow(clippy::too_many_arguments)]
pub async fn create(
    app: &AppHandle,
    cwd: String,
    provider: Option<String>,
    model: Option<String>,
    // The Kitty profile id behind `provider`, echoed back so the caller's UI
    // can pin itself without a second lookup — see `SessionInfo::provider_id`.
    profile_id: Option<String>,
) -> Result<SessionInfo, String> {
    let client = ensure_client(app)?;
    // Always "agentic". The daemon's only use of `mode` is whether to add the
    // session's `cwd` to the sandbox's allowed set, and Kitty no longer has a
    // chat/agentic distinction to withhold it for — a session's own working
    // directory is the one place it should always be able to reach.
    let mut body = json!({ "cwd": cwd, "mode": "agentic" });
    if provider.is_some() {
        body["provider"] = json!(provider);
    }
    if model.is_some() {
        body["model"] = json!(model);
    }
    let result = client.post_json("/api/chat/", &body).await?;
    let session_id = result
        .get("session_id")
        .and_then(|v| v.as_str())
        .ok_or("BigTiny did not return a session id")?
        .to_string();
    let _ = app.emit("session://created", json!({ "sessionId": session_id }));
    Ok(session_info(app, session_id, cwd, profile_id, model))
}

/// Repoint a session's *current* working directory ("Set as working
/// directory", agentic mode only) — mutates the session in place rather
/// than forking a new one, since BigTiny's directory sandbox needs to see
/// this session's `cwd` diverge from its original `chat_dir`, not disappear
/// into a brand-new session that never had one.
pub async fn update_cwd(app: &AppHandle, session_id: &str, cwd: &str) -> Result<(), String> {
    let client = ensure_client(app)?;
    client
        .patch_json(
            &format!("/api/chat/{session_id}/config"),
            // `working_dirs` as well as `cwd`, and the daemon unions that key
            // rather than replacing it. `cwd` alone says "this is where I am
            // now", which is what the pill shows; it does not say "I may still
            // read the folder I was working in a minute ago". Sending only
            // `cwd` silently revoked the previous folder mid-task, so a model
            // that had been reading files there started hitting approval
            // prompts for no reason the user could see.
            &json!({ "cwd": cwd, "working_dirs": [cwd] }),
        )
        .await?;
    Ok(())
}

/// The folders this session may reach because the user granted them, for the
/// working-directory pill's hover list.
pub async fn allowed_dirs(app: &AppHandle, session_id: &str) -> Result<Value, String> {
    let client = ensure_client(app)?;
    client
        .get_json(&format!("/api/chat/{session_id}/allowed_dirs"))
        .await
}

/// Drop one granted folder or file path.
pub async fn revoke_dir(app: &AppHandle, session_id: &str, path: &str) -> Result<(), String> {
    let client = ensure_client(app)?;
    client
        .post_json(
            &format!("/api/chat/{session_id}/allowed_dirs/revoke"),
            &json!({ "path": path }),
        )
        .await?;
    Ok(())
}

/// Repoint a session back to a private per-chat folder ("return to thought
/// partner") and return the refreshed `SessionInfo` (so the caller sees the
/// new cwd and `is_default_folder: true`). `cwd` is a fresh per-chat folder
/// from `resolve_cwd`; this only PATCHes the session and rebuilds the info.
pub async fn reset_cwd(
    app: &AppHandle,
    session_id: &str,
    cwd: String,
) -> Result<SessionInfo, String> {
    update_cwd(app, session_id, &cwd).await?;
    Ok(session_info(app, session_id.to_string(), cwd, None, None))
}

/// Set a session's custom/default persona (`PATCH /api/chat/{id}/config`).
/// BigTiny's `ContextBuilder::build_messages` reads this from session
/// metadata and renders it as a real `role: "system"` message — the same
/// mechanism `RecipeEngine::execute` uses for a recipe's instructions. This
/// replaces the old client-side hack (chatStore's `send()` used to prepend a
/// literal `<system>...</system>` block onto the first outgoing *user*
/// message's text, a leftover from the pre-BigTiny Goose/ACP backend, which
/// had no system-prompt field of its own) — embedding fake role markup
/// inside a user turn is exactly the kind of malformed input a model whose
/// chat template expects strict role/tag structure (e.g. Qwen's tool-calling
/// template) can derail on.
pub async fn update_persona_override(
    app: &AppHandle,
    session_id: &str,
    persona: &str,
) -> Result<(), String> {
    let client = ensure_client(app)?;
    client
        .patch_json(
            &format!("/api/chat/{session_id}/config"),
            &json!({ "persona_override": persona }),
        )
        .await?;
    Ok(())
}

/// Hand a session's reasoning-effort choice to the daemon
/// (`PATCH /api/chat/{id}/config`, shallow-merged into metadata). The agent
/// loop reads `thinking_effort` beside `sampling_preset` and translates it per
/// provider dialect at send time — exactly the same transport `sampling_preset`
/// already uses, so no new route is involved.
pub async fn update_thinking_effort(
    app: &AppHandle,
    session_id: &str,
    value: &str,
) -> Result<(), String> {
    let client = ensure_client(app)?;
    client
        .patch_json(
            &format!("/api/chat/{session_id}/config"),
            &json!({ "thinking_effort": value }),
        )
        .await?;
    Ok(())
}

/// Manual context compaction (`/compact`): `POST /api/chat/{id}/compact`
/// forces the daemon to fold the session's oldest un-compacted exchanges
/// into memory, bypassing the automatic token threshold. Returns the
/// daemon's `{compacted, messages_compacted, tokens_before, tokens_after}`
/// so the UI can report what actually happened (or `{compacted: false}` when
/// there was nothing to fold).
///
/// Goes through the long-timeout request variant: the daemon answers this
/// POST only *after* running a full LLM summarization — minutes on a cold
/// local-model load, which used to blow straight through the 10s default
/// (the client gave up while the daemon kept working).
pub async fn compact(app: &AppHandle, session_id: &str) -> Result<Value, String> {
    let client = ensure_client(app)?;
    client
        .post_json_long(&format!("/api/chat/{session_id}/compact"), &json!({}))
        .await
}

/// Fetch `/api/chat/{id}/stats` — includes `compacted_through_rowid` and
/// `memory_slots`, the fields `stream::poll_compaction_status` diffs
/// against to detect a background compaction pass that finished after this
/// turn's own SSE stream closed.
pub async fn get_stats(app: &AppHandle, session_id: &str) -> Result<Value, String> {
    let client = ensure_client(app)?;
    client
        .get_json(&format!("/api/chat/{session_id}/stats"))
        .await
}

/// List sessions, translated to the goosed raw shape the frontend parses.
/// Capped at the 200 most recent — the sidebar's usable window.
pub async fn list(app: &AppHandle) -> Result<Vec<Value>, String> {
    list_with_limit(app, 200).await
}

/// [`list`] with an explicit daemon-side `limit` (the engine caps a page at
/// 500). To find one specific session, use [`session_row`] instead.
pub async fn list_with_limit(app: &AppHandle, limit: u32) -> Result<Vec<Value>, String> {
    let client = ensure_client(app)?;
    let result = client
        .get_json(&format!("/api/chat/?limit={limit}&slim=true"))
        .await?;
    Ok(result
        .get("sessions")
        .and_then(|s| s.as_array())
        .map(|rows| rows.iter().map(translate_session_row).collect())
        .unwrap_or_default())
}

/// One page of the session list, newest first, with the total count so the
/// list can page past the first screenful (#47).
pub async fn list_page(
    app: &AppHandle,
    offset: u32,
    limit: u32,
) -> Result<(Vec<Value>, i64), String> {
    let client = ensure_client(app)?;
    let result = client
        .get_json(&format!(
            "/api/chat/?limit={limit}&offset={offset}&slim=true"
        ))
        .await?;
    let rows = result
        .get("sessions")
        .and_then(|s| s.as_array())
        .map(|rows| rows.iter().map(translate_session_row).collect())
        .unwrap_or_default();
    let total = result.get("total").and_then(|t| t.as_i64()).unwrap_or(0);
    Ok((rows, total))
}

/// Full-text search over every chat's messages (`/api/search`), one result
/// per chat, best match first: `{sessionId, title, snippet}`.
pub async fn search(app: &AppHandle, query: &str) -> Result<Vec<Value>, String> {
    let client = ensure_client(app)?;
    let q = url_encode(query);
    let result = client
        .get_json(&format!("/api/search?q={q}&limit=100"))
        .await?;
    let mut seen = std::collections::HashSet::new();
    Ok(result
        .get("results")
        .and_then(|r| r.as_array())
        .map(|rows| {
            rows.iter()
                .filter(|r| {
                    r.get("session_id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|id| seen.insert(id.to_string()))
                })
                .map(|r| {
                    json!({
                        "sessionId": r.get("session_id"),
                        "title": r.get("session_name").and_then(|v| v.as_str()).filter(|t| !t.is_empty()).unwrap_or("New Chat"),
                        "snippet": r.get("snippet"),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

/// Percent-encode a query-string value.
fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Whether memory is paused (incognito) for a session, read back from the
/// engines so the toggle shows the truth on resume (#46). Either engine
/// being paused counts; an engine that is off answers "not paused".
pub async fn is_paused(app: &AppHandle, session_id: &str) -> bool {
    let Ok(client) = ensure_client(app) else {
        return false;
    };
    for engine in ["pathway", "memorabilia"] {
        if let Ok(v) = client
            .get_json(&format!("/api/{engine}/sessions/{session_id}/pause"))
            .await
        {
            if v.get("paused").and_then(|p| p.as_bool()) == Some(true) {
                return true;
            }
        }
    }
    false
}

/// Pure: whether a session's metadata switches specialists off for it. Only
/// an explicit `true` does — a chat starts with specialists on.
pub(crate) fn specialists_disabled_in(meta: &Value) -> bool {
    meta.get("specialists_disabled").and_then(|v| v.as_bool()) == Some(true)
}

/// Whether this chat has specialists switched off (its ⋯ menu). Read from the
/// engine session, so a resumed chat — and a branch or fork, which copy the
/// metadata — keep the choice.
pub async fn specialists_disabled(app: &AppHandle, session_id: &str) -> bool {
    let Ok(client) = ensure_client(app) else {
        return false;
    };
    specialists_disabled_in(&metadata(&client, session_id).await)
}

/// Switch specialists off (or back on) for one chat. The engine then withholds
/// `call_specialist`, `await_specialists` and `list_specialists` from that
/// session's tool list from its next turn on.
pub async fn set_specialists_disabled(
    app: &AppHandle,
    session_id: &str,
    disabled: bool,
) -> Result<(), String> {
    let client = ensure_client(app)?;
    client
        .patch_json(
            &format!("/api/chat/{session_id}/config"),
            &json!({ "specialists_disabled": disabled }),
        )
        .await?;
    Ok(())
}

/// Pure: whether the user gave this chat full access.
pub(crate) fn full_access_in(meta: &Value) -> bool {
    meta.get("access_full").and_then(Value::as_bool) == Some(true)
}

/// What limits a chat, as its ⋯ menu and composer show it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionAccess {
    /// The user gave this one chat full access.
    pub full: bool,
    /// Whether the chat can be pointed at another folder.
    pub working_folder: bool,
    /// Its provider limits something, so full access would change something.
    pub limited: bool,
}

/// Pure: `meta` and the chat's card, as [`SessionAccess`]. `has_servers`: the
/// user added an MCP server, so what applies to unnamed ones limits something.
pub(crate) fn access_in(
    meta: &Value,
    policy: Option<&bigtiny2_protocol::AccessPolicy>,
    has_servers: bool,
) -> SessionAccess {
    use bigtiny2_protocol::{access::WORKING_FOLDER, Level};
    let full = full_access_in(meta);
    SessionAccess {
        full,
        working_folder: full || !policy.is_some_and(|p| p.is_off(WORKING_FOLDER)),
        limited: policy.is_some_and(|p| {
            p.levels
                .values()
                .chain(p.servers.values())
                .chain(p.servers_default.as_ref().filter(|_| has_servers))
                .any(|l| *l != Level::On)
        }),
    }
}

/// Leave Google's levels out of what limits a chat while they limit nothing:
/// it is off, or the chat's provider may use no account. The accounts'
/// switches always, since full access does not lift one.
fn drop_idle_google(policy: &mut bigtiny2_protocol::AccessPolicy, enabled: bool) {
    use bigtiny2_protocol::access::{GOOGLE, GOOGLE_ACCOUNT};
    use bigtiny2_protocol::Level;
    let used = enabled
        && policy
            .levels
            .iter()
            .any(|(id, l)| id.starts_with(GOOGLE_ACCOUNT) && *l != Level::Off);
    policy
        .levels
        .retain(|id, _| !id.starts_with(GOOGLE_ACCOUNT) && (used || !id.starts_with(GOOGLE)));
}

/// What limits a chat: its own card's permissions (the default card's while
/// it has none), and whether the user lifted them for it. `None` is a chat not
/// started yet, which will be on the default card.
pub async fn access(app: &AppHandle, session_id: Option<&str>) -> SessionAccess {
    let client = ensure_client(app).ok();
    let meta = match (&client, session_id) {
        (Some(client), Some(id)) => metadata(client, id).await,
        _ => Value::Null,
    };
    let mut policy = card_policy(app, meta["provider"].as_str());
    if let Some(policy) = &mut policy {
        let google = app.state::<crate::state::AppState>();
        let google = google.config.lock().unwrap().google_enabled;
        drop_idle_google(policy, google);
    }
    let has_servers = match &client {
        // Asked only when it could change the answer.
        Some(client) if policy.as_ref().is_some_and(|p| p.servers_default.is_some()) => {
            crate::bigtiny::mcp::list_servers(client)
                .await
                .map(|all| all.iter().any(crate::bigtiny::mcp::is_external))
                .unwrap_or(true)
        }
        _ => true,
    };
    access_in(&meta, policy.as_ref(), has_servers)
}

/// Refuse to start a chat in `folder` on a card that keeps chats to their own.
pub(crate) fn check_new_chat_folder(
    app: &AppHandle,
    card: Option<&crate::config::providers::ProviderProfile>,
    folder: &str,
) -> Result<(), String> {
    let own_only = card
        .and_then(|c| c.access.as_ref())
        .is_some_and(|a| a.is_off(bigtiny2_protocol::access::WORKING_FOLDER));
    if own_only && !crate::commands::is_default_folder(app, folder) {
        return Err(
            "This model's provider keeps its chats to their own folder. Turn on \"Work in other \
             folders\" for the provider in Settings to start one here."
                .into(),
        );
    }
    Ok(())
}

/// Point a chat just started at the folder the user chose, removing the chat
/// if that fails: nobody asked for one somewhere else.
pub(crate) async fn start_in(
    app: &AppHandle,
    session_id: &str,
    folder: &str,
) -> Result<(), String> {
    if let Err(e) = update_cwd(app, session_id, folder).await {
        if let Err(e) = delete(app, session_id).await {
            tracing::warn!("could not remove a chat that failed to start: {e}");
        }
        return Err(e);
    }
    Ok(())
}

/// The permissions of a card, or of the default one.
pub(crate) fn card_policy(
    app: &AppHandle,
    card_id: Option<&str>,
) -> Option<bigtiny2_protocol::AccessPolicy> {
    let state = app.state::<crate::state::AppState>();
    let cfg = state.config.lock().unwrap();
    card_id
        .filter(|id| !id.is_empty())
        .or(cfg.active_provider_id.as_deref())
        .and_then(|id| cfg.card(id))
        .and_then(|card| card.access)
}

/// What to tell a user whose chat cannot work in another folder.
pub(crate) const OWN_FOLDER_ONLY: &str = "This chat's provider keeps it to its own folder. Turn \
    on \"Work in other folders\" for the provider in Settings, or give this chat full access in \
    its \u{22ef} menu.";

/// Refuse to point a chat at `cwd` when its provider keeps chats to their own
/// folders. The engine ignores another folder too; this says why.
pub(crate) async fn check_folder(
    app: &AppHandle,
    session_id: &str,
    cwd: &str,
) -> Result<(), String> {
    if crate::commands::is_default_folder(app, cwd)
        || access(app, Some(session_id)).await.working_folder
    {
        return Ok(());
    }
    Err(OWN_FOLDER_ONLY.into())
}

/// Give one chat full access, or take it back. From its next turn on; the
/// engine drops it from a branch.
pub async fn set_full_access(app: &AppHandle, session_id: &str, full: bool) -> Result<(), String> {
    ensure_client(app)?
        .patch_json(
            &format!("/api/chat/{session_id}/config"),
            &json!({ "access_full": full }),
        )
        .await
        .map(|_| ())
}

/// The name a chat goes by, or `None` while it has none.
#[cfg(target_os = "android")]
pub(crate) async fn name_of(app: &AppHandle, session_id: &str) -> Option<String> {
    let client = ensure_client(app).ok()?;
    crate::working::chat_name(&session_row(&client, session_id).await?)
}

/// One session's row, as the engine's session list returns it.
///
/// Read through `GET /api/chat/{id}` (one row, delegates included). Engines
/// older than that route had none — the path took only PATCH (rename) and
/// DELETE — so every read of one session's metadata or name that asked it got
/// an error, and its callers quietly fell back to their defaults. The per-chat Specialists switch therefore always read back as
/// "on", a resumed chat lost its pinned card and model, and the effort
/// resolver's card fallback never found anything. The list route returns the
/// same row, `metadata` included, so the session is found there: newest
/// first, a page at a time, which in practice means the first page.
///
/// Top-level sessions only; the list leaves out delegate (child) sessions,
/// which Kitty never needs to read this way.
pub(crate) async fn session_row(client: &BigTinyClient, session_id: &str) -> Option<Value> {
    const PAGE: usize = 500;
    // 20k sessions — far beyond any real history, and only reached for a
    // session that genuinely isn't there.
    const MAX_PAGES: usize = 40;
    if session_id.is_empty() {
        return None;
    }
    // An engine with the single-session route answers in one small read,
    // delegates included. A 404 there is a real "no such session"; any other
    // failure (an older engine without the route) falls back to paging.
    match client.get_json(&format!("/api/chat/{session_id}")).await {
        Ok(row) if row.get("id").is_some() => return Some(row),
        Err(e) if e.contains("404") => return None,
        _ => {}
    }
    for page in 0..MAX_PAGES {
        let result = client
            .get_json(&format!(
                "/api/chat/?limit={PAGE}&offset={}&slim=true",
                page * PAGE
            ))
            .await
            .ok()?;
        let rows = result.get("sessions")?.as_array()?;
        if let Some(row) = find_row(rows, session_id) {
            return Some(row.clone());
        }
        if rows.len() < PAGE {
            return None;
        }
    }
    None
}

/// Pure: the row for `session_id` among one page of list rows.
pub(crate) fn find_row<'a>(rows: &'a [Value], session_id: &str) -> Option<&'a Value> {
    rows.iter()
        .find(|r| r.get("id").and_then(|v| v.as_str()) == Some(session_id))
}

/// Pure: a session row's `metadata`, which the engine stores (and may return)
/// as a JSON string or as an object. `Null` when absent or unparseable.
pub(crate) fn metadata_of(row: &Value) -> Value {
    match row.get("metadata") {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => Value::Null,
    }
}

/// A session's stored metadata, parsed. `Null` when the session can't be
/// found or the engine can't be reached.
pub(crate) async fn metadata(client: &BigTinyClient, session_id: &str) -> Value {
    session_row(client, session_id)
        .await
        .map(|row| metadata_of(&row))
        .unwrap_or(Value::Null)
}

/// Pure: one BigTiny session row -> a goosed-style `session/list` object
/// (`parseSession` in the frontend reads exactly these keys). `_meta`
/// populates `SessionSummary.providerId`/`modelId` from the session's stored
/// metadata (`provider`/`model` — written by `set_session_provider`/
/// `rebind_session`'s `PATCH /config`), so the frontend's provider-restore
/// path (`chatStore.loadSession` → `findMatchingProvider`) has something to
/// match against; without this those fields were always `undefined` and the
/// whole restore was dead. Backwards compatible: `_meta` is additive.
pub(crate) fn translate_session_row(row: &Value) -> Value {
    let metadata: Value = row
        .get("metadata")
        .and_then(|m| m.as_str())
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let provider_id = metadata.get("provider").and_then(|v| v.as_str());
    let model_id = metadata.get("model").and_then(|v| v.as_str());
    json!({
        "sessionId": row.get("id").and_then(|v| v.as_str()).unwrap_or(""),
        // BigTiny leaves `name` unset until the first turn completes (it
        // derives a title from the first message then — see
        // `bigtiny::agent::loop._derive_title`), so a brand-new session has
        // no name yet; "New Chat" is what the session list shows for it
        // until that auto-title lands.
        "title": row.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("New Chat"),
        "cwd": metadata.get("cwd").and_then(|v| v.as_str()).unwrap_or(""),
        "updatedAt": row.get("updated_at").and_then(|v| v.as_str()).unwrap_or(""),
        "_meta": {
            "providerId": provider_id.unwrap_or(""),
            "modelId": model_id.unwrap_or(""),
        },
    })
}

/// Full message history for a session, oldest-first.
///
/// Long-timeout variant: `limit=10000` can mean a multi-megabyte payload on
/// a long-lived session, and the 10s default used to make resuming one fail
/// client-side while the daemon was still serializing.
async fn fetch_history(client: &BigTinyClient, session_id: &str) -> Result<Vec<Value>, String> {
    let result = client
        .get_json_long(&format!("/api/chat/{session_id}/history?limit=10000"))
        .await?;
    result
        .as_array()
        .cloned()
        .ok_or("BigTiny history was not a list".into())
}

/// Pure: displayable text of a stored message — plain string content, or the
/// concatenated `text` blocks of a `content_format == "blocks"` row.
pub(crate) fn extract_text(row: &Value) -> String {
    let content = row.get("content").and_then(|c| c.as_str()).unwrap_or("");
    if row.get("content_format").and_then(|f| f.as_str()) == Some("blocks") {
        if let Ok(Value::Array(blocks)) = serde_json::from_str::<Value>(content) {
            return blocks
                .iter()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("");
        }
    }
    content.to_string()
}

/// Resume a session: replay its history as the same `chat://*` events
/// goosed's `session/load` produces (the store buffers/renders them during
/// the call), then return the session info.
/// A delegate's transcript, for reading — not for resuming.
///
/// Deliberately separate from [`load`], which *replays* a session into the UI
/// by emitting `chat://user-message` / `chat://message-delta` / tool events.
/// That is right for resuming a conversation and wrong for the specialist-runs
/// accordion in Settings: reading what a delegate did must not inject its
/// transcript into whatever chat happens to be open.
///
/// Returns rows oldest-first as `{role, text, tools}`, where `tools` is the
/// names of any tool calls that turn made — enough to see the shape of the run
/// without shipping every argument blob to the settings pane.
pub async fn transcript(app: &AppHandle, session_id: String) -> Result<Vec<Value>, String> {
    let client = ensure_client(app)?;
    let rows = fetch_history(&client, &session_id).await?;
    Ok(rows
        .iter()
        .map(|row| {
            let role = row.get("role").and_then(|r| r.as_str()).unwrap_or("");
            let tools: Vec<String> = parse_tool_calls(row)
                .iter()
                .filter_map(|tc| {
                    tc.get("title")
                        .or_else(|| tc.get("name"))
                        .and_then(|n| n.as_str())
                        .map(str::to_string)
                })
                .collect();
            json!({ "role": role, "text": extract_text(row), "tools": tools })
        })
        .collect())
}

fn row_memory_recall(row: &Value) -> Option<Value> {
    if let Some(trace) = row
        .get("memory_trace")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(trace) {
            if parsed.is_object() {
                return Some(parsed);
            }
        }
    }
    row.get("memory_block")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|block| {
            json!({
                "status": "injected",
                "combined_block": block,
            })
        })
}

fn build_replay(session_id: &str, rows: &[Value]) -> Vec<Value> {
    let mut replay: Vec<Value> = Vec::with_capacity(rows.len() * 2);
    let mut push = |event: &str, payload: Value| {
        replay.push(json!({ "event": event, "payload": payload }));
    };
    let mut pending_memory_recall: Option<Value> = None;

    for row in rows {
        let role = row.get("role").and_then(|r| r.as_str()).unwrap_or("");
        let text = extract_text(row);
        match role {
            "user" => {
                pending_memory_recall = row_memory_recall(row);
                let turn = crate::bigtiny::turn_text::parse(&text);
                if turn.regenerate {
                    // Not a new question: the answer before it was replaced by
                    // the one after it, exactly as it looked live.
                    push("chat://superseded", json!({ "session_id": session_id }));
                    continue;
                }
                let mut attachments = turn.attachments;
                for _ in 0..image_count(row) {
                    attachments.push(crate::bigtiny::turn_text::AttachmentChip {
                        name: "Image".to_string(),
                        kind: "image",
                        pinned: false,
                    });
                }
                push(
                    "chat://user-message",
                    json!({ "session_id": session_id, "text": turn.text, "attachments": attachments }),
                );
            }
            "assistant" => {
                if let Some(recall) = pending_memory_recall.take() {
                    push(
                        "chat://memory-recall",
                        json!({ "session_id": session_id, "recall": recall }),
                    );
                }
                if let Some(reasoning) = row
                    .get("reasoning")
                    .and_then(|r| r.as_str())
                    .filter(|r| !r.is_empty())
                {
                    push(
                        "chat://reasoning-delta",
                        json!({ "session_id": session_id, "text": reasoning }),
                    );
                }
                if !text.is_empty() {
                    push(
                        "chat://message-delta",
                        json!({ "session_id": session_id, "text": text }),
                    );
                }
                // Replay tool calls the assistant made this turn; their
                // results arrive as the following role="tool" rows.
                for tc in parse_tool_calls(row) {
                    push(
                        "chat://tool-call",
                        json!({
                            "session_id": session_id,
                            "phase": "tool_call",
                            "update": tc,
                        }),
                    );
                }
            }
            "tool" => {
                let Some(tool_call_id) = row.get("tool_call_id").and_then(|v| v.as_str()) else {
                    continue;
                };
                let failed = crate::bigtiny::stream::stored_result_failed(row, &text);
                push(
                    "chat://tool-call",
                    json!({
                        "session_id": session_id,
                        "phase": "tool_call_update",
                        "update": crate::bigtiny::stream::tool_update(
                            tool_call_id,
                            Some(tool_call_id),
                            failed,
                            &text,
                        ),
                    }),
                );
            }
            _ => {} // system rows are internal (persona/budget), never rendered
        }
    }
    replay
}

pub async fn load(app: &AppHandle, session_id: String, cwd: String) -> Result<SessionInfo, String> {
    let client = ensure_client(app)?;
    // History and metadata are independent reads.
    let (rows, meta) = tokio::join!(
        fetch_history(&client, &session_id),
        metadata(&client, &session_id)
    );
    let rows = rows?;
    let replay = build_replay(&session_id, &rows);

    // The chat's own card and model, so the resumed chat shows (and sends
    // on) what it was pinned to rather than today's default.
    let text_of = |k: &str| {
        meta.get(k)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    // A caller that didn't know the folder (a search hit) gets the stored one.
    let cwd = if cwd.trim().is_empty() {
        text_of("cwd").unwrap_or_default()
    } else {
        cwd
    };
    let busy = app
        .state::<crate::state::AppState>()
        .in_flight_sessions
        .lock()
        .unwrap()
        .contains(&session_id);
    let mut info = session_info(app, session_id, cwd, text_of("provider"), text_of("model"));
    info.replay = replay;
    info.busy = Some(busy);
    Ok(info)
}

/// How many images a stored user turn carried.
fn image_count(row: &Value) -> usize {
    if row.get("content_format").and_then(|f| f.as_str()) != Some("blocks") {
        return 0;
    }
    let content = row.get("content").and_then(|c| c.as_str()).unwrap_or("");
    match serde_json::from_str::<Value>(content) {
        Ok(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| {
                matches!(
                    b.get("type").and_then(|t| t.as_str()),
                    Some("image_url" | "image")
                )
            })
            .count(),
        _ => 0,
    }
}

/// The images a stored user turn carried, as data URLs, for "Regenerate" to
/// send again.
pub(crate) fn stored_images(row: &Value) -> Vec<crate::commands::ImageAttachment> {
    if row.get("content_format").and_then(|f| f.as_str()) != Some("blocks") {
        return Vec::new();
    }
    let content = row.get("content").and_then(|c| c.as_str()).unwrap_or("");
    let Ok(Value::Array(blocks)) = serde_json::from_str::<Value>(content) else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|b| b.pointer("/image_url/url").and_then(|u| u.as_str()))
        .filter_map(|url| {
            let mime = url.strip_prefix("data:")?.split(';').next()?.to_string();
            Some(crate::commands::ImageAttachment {
                mime,
                data_url: url.to_string(),
            })
        })
        .collect()
}

/// Ask the last question again: the chat's last user turn, re-sent with the
/// regenerate note and its original images, in the same chat (decision #39,
/// the latest answer only). Refused while the chat is replying.
pub async fn regenerate_last(app: &AppHandle, session_id: &str) -> Result<(), String> {
    let busy = app
        .state::<crate::state::AppState>()
        .in_flight_sessions
        .lock()
        .unwrap()
        .contains(session_id);
    if busy {
        return Err("Kitty is still replying in this chat; wait for it to finish.".to_string());
    }
    let client = ensure_client(app)?;
    let rows = fetch_history(&client, session_id).await?;
    let last_role = rows
        .iter()
        .rev()
        .find(|r| r.get("role").and_then(|v| v.as_str()) != Some("system"))
        .and_then(|r| r.get("role").and_then(|v| v.as_str()));
    if !matches!(last_role, Some("assistant" | "tool")) {
        return Err("There is no answer to regenerate yet.".to_string());
    }
    let mut user_rows = rows
        .iter()
        .rev()
        .filter(|r| r.get("role").and_then(|v| v.as_str()) == Some("user"));
    let question = user_rows
        .next()
        .ok_or("There is no question to ask again.")?;
    let text = extract_text(question);
    let original = text
        .strip_suffix(crate::bigtiny::turn_text::REGENERATE_NOTE)
        .unwrap_or(&text);
    let images = stored_images(question);
    // A `/debate` turn asked again is a debate again, on today's panel. (A
    // cartridge's deliverable is rerun by the webview, not asked again here.)
    let debate_panel =
        crate::bigtiny::debate::panel_for_regenerate(app, session_id, original).await;
    crate::bigtiny::stream::send_prompt(
        app.clone(),
        session_id.to_string(),
        format!("{original}{}", crate::bigtiny::turn_text::REGENERATE_NOTE),
        (!images.is_empty()).then_some(images),
        None,
        debate_panel,
    )
    .await
}

/// Pure: an assistant row's stored `tool_calls` JSON -> replayable
/// `chat://tool-call` update objects.
pub(crate) fn parse_tool_calls(row: &Value) -> Vec<Value> {
    let Some(raw) = row.get("tool_calls").and_then(|v| v.as_str()) else {
        return Vec::new();
    };
    let Ok(Value::Array(calls)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    calls
        .iter()
        .filter_map(|tc| {
            let id = tc.get("id").and_then(|v| v.as_str())?;
            let name = tc
                .pointer("/function/name")
                .and_then(|v| v.as_str())
                .unwrap_or("tool");
            // The daemon persists `arguments` as the parsed object it holds in
            // memory (it only stringifies on the wire to the provider), while
            // the OpenAI shape — and older rows — carry a JSON string. Accept
            // both: reading only the string form replayed every object-shaped
            // call with no input at all.
            let args: Value = match tc.pointer("/function/arguments") {
                Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
                Some(v) => v.clone(),
                None => Value::Null,
            };
            Some(json!({
                "toolCallId": id,
                "title": name,
                "kind": "execute",
                "rawInput": args,
                "_meta": { "goose": { "toolCall": { "toolName": name, "extensionName": "" } } },
            }))
        })
        .collect()
}

/// Fork a session in the daemon, optionally truncated to the frontend's
/// "keep the first N bubbles" (`truncate_from`). Returns the new session's id
/// and the message it was cut at. The command layer gives the branch its own
/// folder and title (`commands::session::fork_session`).
pub async fn fork_raw(
    app: &AppHandle,
    session_id: &str,
    truncate_from: Option<i64>,
) -> Result<(String, Option<String>), String> {
    let client = ensure_client(app)?;
    let at_message_id = match truncate_from {
        Some(keep) => {
            let rows = fetch_history(&client, session_id).await?;
            truncate_target(&rows, keep)?
        }
        None => None,
    };
    let body = match &at_message_id {
        Some(id) => json!({ "at_message_id": id }),
        None => json!({}),
    };
    let result = client
        .post_json(&format!("/api/chat/{session_id}/fork"), &body)
        .await?;
    let new_id = result
        .get("session_id")
        .and_then(|v| v.as_str())
        .ok_or("The engine did not return the branch's id")?
        .to_string();
    let _ = app.emit("session://created", json!({ "sessionId": new_id }));
    Ok((new_id, at_message_id))
}

/// A chat's title, "New Chat" until it has one.
pub(crate) async fn title(client: &BigTinyClient, session_id: &str) -> String {
    session_row(client, session_id)
        .await
        .and_then(|s| {
            s.get("name")
                .and_then(|v| v.as_str())
                .filter(|n| !n.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "New Chat".to_string())
}

/// [`session_info`], for the command layer.
pub(crate) fn info(
    app: &AppHandle,
    session_id: String,
    cwd: String,
    provider_id: Option<String>,
    model_id: Option<String>,
) -> SessionInfo {
    session_info(app, session_id, cwd, provider_id, model_id)
}

/// Pure: map "keep the first `keep` UI bubbles" onto the id of the last
/// history row belonging to bubble `keep`, for BigTiny's inclusive
/// `at_message_id` fork truncation.
///
/// Bubble simulation mirrors how the store renders a replay: each `user` row
/// opens a new user bubble; a contiguous run of `assistant`/`tool` rows after
/// it is ONE assistant bubble (deltas and tool cards append to the open
/// message until the next user turn); `system` rows are invisible and attach
/// to whatever bubble is open. Returns `Ok(None)` when `keep` covers the
/// whole history (fork copies everything).
///
/// `keep <= 0` is an **error**, not "copy everything": the daemon's fork has
/// no empty-copy form (`at_message_id` keeps every row up to and including
/// the cutoff, so any real message id keeps at least that message), and
/// mapping 0 to `None` used to silently duplicate the entire history.
pub(crate) fn truncate_target(rows: &[Value], keep: i64) -> Result<Option<String>, String> {
    if keep <= 0 {
        return Err(
            "branching needs at least one message kept — pick a message to branch from, or fork the whole chat"
                .into(),
        );
    }
    let mut bubble: i64 = 0;
    let mut in_assistant_run = false;
    let mut last_kept_id: Option<String> = None;
    let mut truncated = false;
    for row in rows {
        let role = row.get("role").and_then(|r| r.as_str()).unwrap_or("");
        match role {
            // A regenerate turn is not a user bubble: it opens the bubble of
            // the new answer that follows it - exactly how the chat shows it.
            // Counting it as a user bubble (as this used to) shifted every
            // branch point after a regenerate by one (#40), and keeping it
            // with the superseded answer would leave a fork ending on a
            // dangling "reconsider" question.
            "user" if crate::bigtiny::turn_text::parse(&extract_text(row)).regenerate => {
                bubble += 1;
                in_assistant_run = true;
            }
            "user" => {
                bubble += 1;
                in_assistant_run = false;
            }
            "assistant" | "tool" if !in_assistant_run => {
                bubble += 1;
                in_assistant_run = true;
            }
            "assistant" | "tool" => {}
            _ => {} // system: attaches to the open bubble
        }
        if bubble <= keep {
            if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
                last_kept_id = Some(id.to_string());
            }
        } else {
            truncated = true;
            break;
        }
    }
    if truncated {
        Ok(last_kept_id)
    } else {
        Ok(None) // keep >= total bubbles: copy the whole history
    }
}

/// Delete a session. The command layer owns the chat-folder cleanup and the
/// `session://deleted` event (shared with the goosed path).
pub async fn delete(app: &AppHandle, session_id: &str) -> Result<(), String> {
    let client = ensure_client(app)?;
    client.delete(&format!("/api/chat/{session_id}")).await?;
    Ok(())
}

/// User-initiated manual rename (`PATCH /api/chat/{id}` — the same route
/// BigTiny's own auto-title derivation writes through after the first turn).
/// A manual rename simply overwrites whatever name (auto-derived or not) was
/// there before; BigTiny never re-derives a title once a name is set.
pub async fn rename(app: &AppHandle, session_id: &str, name: &str) -> Result<(), String> {
    let client = ensure_client(app)?;
    client
        .patch_json(&format!("/api/chat/{session_id}"), &json!({ "name": name }))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The per-chat Specialists switch defaults on: only an explicit `true`
    /// in the session's metadata turns it off.
    #[test]
    fn specialists_are_on_unless_the_chat_switched_them_off() {
        assert!(!specialists_disabled_in(&Value::Null));
        assert!(!specialists_disabled_in(&json!({})));
        assert!(!specialists_disabled_in(
            &json!({"specialists_disabled": false})
        ));
        assert!(!specialists_disabled_in(
            &json!({"specialists_disabled": "true"})
        ));
        assert!(specialists_disabled_in(
            &json!({"specialists_disabled": true})
        ));
    }

    #[test]
    fn google_limits_a_chat_only_where_an_account_may_be_used() {
        use bigtiny2_protocol::Level;
        let limited = |enabled: bool, account: Option<Level>| {
            let mut policy = crate::config::providers::access::suggested(true);
            assert!(policy.levels.contains_key("google_gmail_write"));
            if let Some(level) = account {
                policy.levels.insert("google_account:a".into(), level);
            }
            drop_idle_google(&mut policy, enabled);
            assert!(!policy.levels.contains_key("google_account:a"));
            policy.levels.contains_key("google_gmail_write")
        };
        assert!(limited(true, Some(Level::On)));
        assert!(!limited(true, Some(Level::Off)));
        assert!(!limited(true, None));
        assert!(!limited(false, Some(Level::On)));
    }

    #[test]
    fn full_access_lifts_a_chat_s_limits_and_only_an_explicit_true_gives_it() {
        let limits = crate::config::providers::access::suggested(false);
        let a = access_in(&Value::Null, Some(&limits), true);
        assert!(a.limited && !a.full && !a.working_folder);
        assert!(!access_in(&json!({"access_full": "true"}), Some(&limits), true).full);
        let a = access_in(&json!({"access_full": true}), Some(&limits), true);
        assert!(a.limited && a.full && a.working_folder);
        let a = access_in(&Value::Null, None, true);
        assert!(!a.limited && a.working_folder);
        // What applies to servers not named limits nothing without any.
        let only_servers = bigtiny2_protocol::AccessPolicy {
            servers_default: Some(bigtiny2_protocol::Level::Off),
            ..Default::default()
        };
        assert!(access_in(&Value::Null, Some(&only_servers), true).limited);
        assert!(!access_in(&Value::Null, Some(&only_servers), false).limited);
    }

    /// The engine has no single-session GET; a session is read from its list
    /// row, whose `metadata` may come back as a string or an object.
    #[test]
    fn a_session_is_read_from_its_list_row() {
        let rows = vec![
            json!({"id": "a", "name": "First", "metadata": "{\"specialists_disabled\": true}"}),
            json!({"id": "b", "name": "Second", "metadata": {"provider": "prof_1"}}),
            json!({"id": "c", "name": "Third"}),
        ];
        let a = find_row(&rows, "a").unwrap();
        assert!(specialists_disabled_in(&metadata_of(a)));
        let b = find_row(&rows, "b").unwrap();
        assert_eq!(metadata_of(b)["provider"], "prof_1");
        assert_eq!(metadata_of(find_row(&rows, "c").unwrap()), Value::Null);
        assert!(find_row(&rows, "missing").is_none());
        assert_eq!(metadata_of(&json!({"metadata": "not json"})), Value::Null);
    }

    fn row(id: &str, role: &str) -> Value {
        json!({ "id": id, "role": role, "content": "x" })
    }

    #[test]
    fn translate_session_row_reads_metadata_cwd() {
        let raw = json!({
            "id": "s1", "name": "My chat",
            "metadata": "{\"cwd\": \"C:/work\"}",
            "updated_at": "2026-07-23 10:00:00",
        });
        let t = translate_session_row(&raw);
        assert_eq!(t["sessionId"], "s1");
        assert_eq!(t["title"], "My chat");
        assert_eq!(t["cwd"], "C:/work");
        assert_eq!(t["updatedAt"], "2026-07-23 10:00:00");
    }

    #[test]
    fn translate_session_row_defaults_missing_fields() {
        let t = translate_session_row(&json!({ "id": "s2" }));
        assert_eq!(t["title"], "New Chat");
        assert_eq!(t["cwd"], "");
    }

    #[test]
    fn translate_session_row_defaults_empty_name_to_new_chat() {
        let t = translate_session_row(&json!({ "id": "s3", "name": "" }));
        assert_eq!(t["title"], "New Chat");
    }

    #[test]
    fn extract_text_plain_string() {
        assert_eq!(extract_text(&json!({ "content": "hello" })), "hello");
    }

    #[test]
    fn extract_text_blocks_concatenates_text_blocks_only() {
        let row = json!({
            "content": "[{\"type\":\"text\",\"text\":\"look \"},{\"type\":\"image\",\"data\":\"QUJD\"},{\"type\":\"text\",\"text\":\"here\"}]",
            "content_format": "blocks",
        });
        assert_eq!(extract_text(&row), "look here");
    }

    #[test]
    fn parse_tool_calls_maps_openai_shape() {
        let row = json!({
            "tool_calls": "[{\"id\":\"tc1\",\"type\":\"function\",\"function\":{\"name\":\"shell\",\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}}]",
        });
        let calls = parse_tool_calls(&row);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["toolCallId"], "tc1");
        assert_eq!(calls[0]["title"], "shell");
        assert_eq!(calls[0]["rawInput"]["cmd"], "ls");

        // The daemon's own persisted shape: arguments as an object.
        let row = json!({
            "tool_calls": "[{\"id\":\"auto-await-1\",\"type\":\"function\",\"function\":{\"name\":\"await_specialists\",\"arguments\":{\"wait\":\"all\",\"auto\":true}}}]",
        });
        let calls = parse_tool_calls(&row);
        assert_eq!(calls[0]["rawInput"]["auto"], true);
    }

    #[test]
    fn truncate_keeps_first_user_bubble_including_assistant_run() {
        // user(m0) | assistant(m1)+tool(m2)+assistant(m3) | user(m4) | assistant(m5)
        let rows = vec![
            row("m0", "user"),
            row("m1", "assistant"),
            row("m2", "tool"),
            row("m3", "assistant"),
            row("m4", "user"),
            row("m5", "assistant"),
        ];
        // keep 2 bubbles = first user turn + its whole assistant run
        assert_eq!(truncate_target(&rows, 2), Ok(Some("m3".to_string())));
        // keep 1 bubble = just the first user message
        assert_eq!(truncate_target(&rows, 1), Ok(Some("m0".to_string())));
        // keep everything -> no truncation marker
        assert_eq!(truncate_target(&rows, 4), Ok(None));
        assert_eq!(truncate_target(&rows, 99), Ok(None));
    }

    /// #40: a regenerate turn is not a bubble, so branch points after a
    /// regenerate line up with what the chat shows.
    #[test]
    fn a_regenerate_turn_does_not_shift_the_branch_point() {
        let regen = json!({
            "id": "m2", "role": "user",
            "content": format!("q{}", crate::bigtiny::turn_text::REGENERATE_NOTE),
        });
        // UI: user(1) | answer, superseded(2) | new answer(3) | user(4)
        let rows = vec![
            row("m0", "user"),
            row("m1", "assistant"),
            regen,
            row("m3", "assistant"),
            row("m4", "user"),
        ];
        assert_eq!(truncate_target(&rows, 2), Ok(Some("m1".to_string())));
        assert_eq!(truncate_target(&rows, 3), Ok(Some("m3".to_string())));
    }

    #[test]
    fn stored_images_come_back_as_data_urls() {
        let row = json!({
            "content_format": "blocks",
            "content": "[{\"type\":\"text\",\"text\":\"see\"},{\"type\":\"image_url\",\"image_url\":{\"url\":\"data:image/jpeg;base64,QUJD\"}}]",
        });
        let imgs = stored_images(&row);
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].mime, "image/jpeg");
        assert_eq!(image_count(&row), 1);
    }

    #[test]
    fn a_search_query_is_percent_encoded() {
        assert_eq!(url_encode("a b&c"), "a%20b%26c");
    }

    #[test]
    fn truncate_attaches_system_rows_to_open_bubble() {
        let rows = vec![
            row("m0", "user"),
            row("m1", "system"),
            row("m2", "assistant"),
            row("m3", "user"),
        ];
        // keep 2 = user + assistant run; the interleaved system row rides along
        assert_eq!(truncate_target(&rows, 2), Ok(Some("m2".to_string())));
    }

    /// Regression (815bugs #23): `keep <= 0` used to map to `None` — "copy
    /// the entire history" — so forking with a bubble count of 0 silently
    /// duplicated everything. The daemon has no empty-fork form, so this is
    /// an explicit error now.
    #[test]
    fn truncate_rejects_zero_and_negative_instead_of_full_copying() {
        let rows = vec![row("m0", "user"), row("m1", "assistant")];
        assert!(truncate_target(&rows, 0).is_err());
        assert!(truncate_target(&rows, -3).is_err());
    }

    #[test]
    fn build_replay_emits_memory_recall_from_trace_or_legacy_block() {
        let rows = vec![
            json!({
                "id": "u1",
                "role": "user",
                "content": "Hi",
                "memory_trace": "{\"status\":\"injected\",\"duration_ms\":42,\"pathway\":{\"status\":\"injected\",\"text\":\"prefers Rust\"}}"
            }),
            json!({
                "id": "a1",
                "role": "assistant",
                "content": "Hello"
            }),
            json!({
                "id": "u2",
                "role": "user",
                "content": "Next?",
                "memory_block": "[Working assumptions about you]\n- Likes ArXiv"
            }),
            json!({
                "id": "a2",
                "role": "assistant",
                "content": "Sure"
            }),
            // User turn without an assistant reply must NOT emit a dangling recall event.
            json!({
                "id": "u3",
                "role": "user",
                "content": "Errored?",
                "memory_trace": "{\"status\":\"empty\"}"
            }),
        ];
        let replay = build_replay("s1", &rows);
        let events: Vec<&str> = replay
            .iter()
            .filter_map(|e| e.get("event").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(
            events,
            vec![
                "chat://user-message",
                "chat://memory-recall",
                "chat://message-delta",
                "chat://user-message",
                "chat://memory-recall",
                "chat://message-delta",
                "chat://user-message",
            ]
        );
        assert_eq!(replay[1]["payload"]["recall"]["duration_ms"], 42);
        assert_eq!(replay[4]["payload"]["recall"]["status"], "injected");
        assert!(replay[4]["payload"]["recall"]["combined_block"]
            .as_str()
            .unwrap()
            .contains("Likes ArXiv"));
    }
}

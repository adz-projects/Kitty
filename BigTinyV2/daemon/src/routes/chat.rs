//! `/api/chat` routes. Paths, methods, and body/response shapes mirror
//! `plugins/bigtiny/bigtiny/server/routes/chat.py` exactly — Kitty's
//! existing Rust client (`src-tauri/src/bigtiny/{sessions,stream}.rs`)
//! depends on this wire shape (e.g. `POST /api/chat/` with a trailing slash,
//! `GET /api/chat/{id}/history` returning a bare array, `SSEEvent`'s field
//! names on the `/send` stream).

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::agent::context::stats::SessionStats;
use crate::error::StorageError;
use crate::server::events::{serialize_sse, SSEEvent, SSEEventType};
use crate::storage::apps::AppIdentity;
use crate::storage::messages::{self, MessageRow};
use crate::storage::sessions;
use crate::storage::timings;

use super::AppState;

/// Depth of the per-response SSE queue. Deep enough that an ordinary
/// browser hiccup never costs a delta, shallow enough that a client which
/// stops reading can't hold a turn's worth of text in RAM.
const SSE_CLIENT_QUEUE: usize = 1024;

/// Reject the request unless the calling app owns this session.
///
/// Returns `Some(response)` to short-circuit; `None` means "carry on". Every
/// `/api/chat/{id}/*` handler calls this first, and `tests/tenancy.rs` walks
/// them all cross-tenant so a new route that forgets it fails there rather
/// than leaking in production.
///
/// **404, not 403.** "This exists but is not yours" is itself a disclosure --
/// it confirms another app's session id -- and no legitimate caller benefits
/// from telling the two apart.
async fn deny_unless_owned(
    state: &AppState,
    session_id: &str,
    identity: &AppIdentity,
) -> Option<Response> {
    match sessions::is_owned_by(&state.db, session_id, &identity.app_id).await {
        Ok(true) => None,
        Ok(false) => Some(err_response(
            StatusCode::NOT_FOUND,
            format!("no such session: {session_id}"),
        )),
        // Fail closed: a database error must not read as "owned".
        Err(e) => Some(err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            e.to_string(),
        )),
    }
}

fn err_response(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": message.into()}))).into_response()
}

// ---- POST /api/chat/ (create) & GET /api/chat/ (list) --------------------

#[derive(Debug, Deserialize)]
pub struct CreateSessionRequest {
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// Pin the session to a specific provider/model from birth (per-session
    /// provider isolation — the sandbox/loop resolve `metadata.provider` at
    /// send time, so stamping here means the session keeps this provider even
    /// if the global default changes later). Omitted = the session follows
    /// whatever is globally active when it first sends.
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

pub async fn create_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Json(body): Json<CreateSessionRequest>,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let name = body.name.unwrap_or_default();
    // Ownership is assigned at birth, never patched on afterwards: a session
    // with no owner is unreachable through every scoped accessor, i.e. a row
    // nothing can read, list, or delete.
    if let Err(e) = sessions::create_session_for_app(&state.db, &id, &name, &identity.app_id).await
    {
        return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    // Matches the Python original (chat.py::create_session) exactly:
    // `chat_dir` is set once here, alongside `cwd`, and never overwritten
    // again by a later `PATCH /config` that repoints `cwd` — the directory
    // sandbox (`agent/sandbox.rs::allowed_dirs_for_session`) always allows
    // this original directory even after an agentic session's `cwd` moves
    // elsewhere via "Set as working directory". Previously this was never
    // written at all, so that original directory silently fell out of the
    // sandbox's allowed set the moment `cwd` changed. `mode` also defaults
    // to `"chat"` (a real string), not a JSON `null`, matching Python.
    let mut metadata =
        json!({"mode": body.mode.filter(|m| !m.is_empty()).unwrap_or_else(|| "chat".to_string())});
    if let Some(cwd) = body.cwd.filter(|c| !c.is_empty()) {
        metadata["cwd"] = json!(cwd);
        metadata["chat_dir"] = json!(cwd);
    }
    if let Some(provider) = body.provider.filter(|p| !p.is_empty()) {
        metadata["provider"] = json!(provider);
        if let Some(model) = body.model.filter(|m| !m.is_empty()) {
            metadata["model"] = json!(model);
        }
    }
    if let Err(e) = sessions::update_session_config(&state.db, &id, &metadata.to_string()).await {
        tracing::warn!("failed to save initial metadata for session {id}: {e}");
    }

    Json(json!({"session_id": id})).into_response()
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
    /// Leave out each row's `memory_slots` (a chat's whole compaction
    /// memory), which a list view does not show. Opt-in, so a client that
    /// reads them from the list keeps getting them.
    #[serde(default)]
    pub slim: Option<bool>,
}

pub async fn list_sessions(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Query(query): Query<ListQuery>,
) -> Response {
    // Bound the page: SQLite treats a NEGATIVE LIMIT as "no limit", so
    // `?limit=-1` used to read out the entire sessions table. The lower
    // bound stays 0 (not 1) because `?limit=0` meaning "empty page, real
    // `total`" is pinned by the route smoke tests.
    let limit = query.limit.unwrap_or(50).clamp(0, 500);
    let offset = query.offset.unwrap_or(0).max(0);
    match sessions::list_sessions_page_for_app(&state.db, &identity.app_id, limit, offset).await {
        Ok((rows, total)) => {
            let mut sessions = json!(rows);
            if query.slim.unwrap_or(false) {
                if let Some(list) = sessions.as_array_mut() {
                    for row in list {
                        if let Some(o) = row.as_object_mut() {
                            o.remove("memory_slots");
                        }
                    }
                }
            }
            Json(json!({"sessions": sessions, "total": total})).into_response()
        }
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// ---- GET /api/chat/{id} ----------------------------------------------------

/// One session's row: the same shape as an entry of `GET /api/chat/`, for a
/// client that needs one chat's name or metadata without paging the whole
/// list. App-scoped, and unlike the list it also finds delegate (child)
/// sessions.
pub async fn get_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    match sessions::get_session_for_app(&state.db, &id, &identity.app_id).await {
        Ok(Some(mut row)) => {
            row.metadata = Some(with_usage(&state.db, &id, row.metadata.take()).await);
            Json(json!(row)).into_response()
        }
        Ok(None) => err_response(StatusCode::NOT_FOUND, format!("no such session: {id}")),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// A session's metadata with its latest calls under `usage`, where clients
/// have always read them, though they are kept in a table of their own.
async fn with_usage(pool: &sqlx::SqlitePool, id: &str, metadata: Option<String>) -> String {
    let raw = metadata.unwrap_or_else(|| "{}".into());
    let calls = crate::storage::usage::history(pool, id)
        .await
        .unwrap_or_default();
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(mut meta)) if !calls.is_empty() => {
            meta.insert("usage".into(), Value::Array(calls));
            Value::Object(meta).to_string()
        }
        _ => raw,
    }
}

// ---- PATCH /api/chat/{id} (rename) & DELETE ------------------------------

#[derive(Debug, Deserialize)]
pub struct RenameRequest {
    pub name: String,
}

pub async fn rename_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    Json(body): Json<RenameRequest>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    match sessions::update_session_name_for_app(&state.db, &id, &body.name, &identity.app_id).await
    {
        Ok(0) => err_response(StatusCode::NOT_FOUND, format!("no such session: {id}")),
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn delete_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    // Stop any live cartridge run owned by this chat before deleting the row.
    crate::cartridges::server::cancel_for_chat(&state, &identity.app_id, &id).await;
    // `cancel` also drops the session's pending HITL approvals and their
    // parked notifies — a deleted session must not leave action ids behind
    // pointing at a session row that no longer exists.
    state.agent.cancel(&id).await;
    // Daemon-lifetime per-session bookkeeping that nothing else reaps: without
    // this the map keeps one entry per session that ever hit a provider
    // mismatch, for as long as the daemon runs.
    state.agent.forget_session(&id);
    // The turn replay buffer is keyed by session id and reaped by nothing
    // else: without this it outlives the session for the daemon's lifetime,
    // and -- worse -- `GET /api/chat/{id}/stream` with a `Last-Event-ID` could
    // still replay a deleted conversation's events back to a client.
    state.replay.forget(&id);
    // The chat folder this session worked in, read before the row goes.
    let chat_scope = sessions::get_session(&state.db, &id)
        .await
        .ok()
        .flatten()
        .and_then(|r| r.metadata)
        .and_then(|m| serde_json::from_str::<Value>(&m).ok())
        .map(|m| crate::agent::sandbox::tool_scope(&m, &id))
        .unwrap_or_else(|| crate::agent::sandbox::safe_scope(&id));
    match sessions::delete_session_for_app(&state.db, &id, &identity.app_id).await {
        // `delete_session` returns the affected row count, and discarding it
        // meant a DELETE that matched nothing still answered `{"ok": true}` —
        // the client dropped the row from its list and the session reappeared
        // on the next refresh. A miss is a 404, not a success.
        Ok(0) => err_response(StatusCode::NOT_FOUND, format!("no such session: {id}")),
        Ok(_) => {
            // What the memory engines kept for this chat alone goes with it:
            // Pathway's conversation-layer beliefs and per-chat state, and
            // Memorabilia's captures still waiting to be promoted. Memory
            // already shared across chats stays. In the background: the
            // delete itself has succeeded either way.
            let plugins = state.plugins.clone();
            let memorabilia = state.memorabilia.clone();
            let app_id = identity.app_id.clone();
            // Its downloads, saved searches and scratchpad go too, once no
            // session (a branch, a delegate) still works in that chat.
            let db = state.db.clone();
            let mcp = state.mcp.clone();
            tokio::spawn(async move {
                match sessions::tool_scope_in_use(&db, &chat_scope).await {
                    Ok(false) => mcp.remove_chat_store(&chat_scope),
                    Ok(true) => {}
                    Err(e) => tracing::warn!("could not check chat folder {chat_scope}: {e}"),
                }
            });
            tokio::spawn(async move {
                if let Some(p) = plugins.pathway_for(&app_id).await {
                    if let Err(e) = p.db.forget_session(&id).await {
                        tracing::warn!("pathway: could not forget deleted chat {id}: {e}");
                    }
                }
                if let Some(m) = memorabilia.memorabilia_for(&app_id).await {
                    if let Err(e) = m.db.forget_session(&id).await {
                        tracing::warn!("memorabilia: could not forget deleted chat {id}: {e}");
                    }
                }
            });
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// One SSE frame, carrying an `id:` when the event was buffered.
///
/// Only buffered events get an id: an id a client could resume from but which
/// the buffer does not hold would send it back to a position that no longer
/// exists. Text deltas are best-effort and therefore unnumbered.
fn sse_frame(event_id: Option<u64>, event: &SSEEvent) -> String {
    match event_id {
        Some(id) => format!("id: {id}\n{}", serialize_sse(event)),
        None => serialize_sse(event),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct AttachQuery {
    /// `now`: join a running turn where it is, after reading its transcript.
    #[serde(default)]
    pub from: Option<String>,
}

/// `GET /api/chat/{id}/stream` — rejoin a turn already in progress.
///
/// This is the corollary of detached work: once a turn can outlive its
/// submitter, a client needs a way back to one. A second `/send` still 409s --
/// starting a second turn and rejoining an existing one are different things.
///
/// `Last-Event-ID` (the standard SSE resume header) names the last frame the
/// client saw. Anything after it is replayed, then the live stream continues.
///
/// `?from=now` is for a watcher that has just read the transcript, which
/// holds the turn's finished steps: it starts with the step under way's text
/// so far (kept only for a watched turn, `ReplayBuffers::begin_watched`) and
/// then follows, so nothing is shown twice.
pub async fn attach_stream(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    Query(query): Query<AttachQuery>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }

    let mut frames: Vec<String> = Vec::new();
    let last_id = if query.from.as_deref() == Some("now") {
        let Some(join) = state.replay.join_now(&id) else {
            return err_response(
                StatusCode::NOT_FOUND,
                "no turn to attach to for this session",
            );
        };
        if !join.partial.is_empty() {
            let mut so_far = SSEEvent::content(&join.partial);
            so_far.session_id = Some(id.clone());
            frames.push(sse_frame(None, &so_far));
        }
        join.last_id
    } else {
        headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
    };

    let Some(replay) = state.replay.since(&id, last_id) else {
        return err_response(
            StatusCode::NOT_FOUND,
            "no turn to attach to for this session",
        );
    };

    // Tell the client up front if its transcript has a hole, rather than
    // handing it a silently incomplete one. A gap it knows about can be
    // repaired by reading the transcript; one it does not know about cannot.
    if replay.has_gap() {
        frames.push(sse_frame(
            None,
            &SSEEvent {
                event_type: SSEEventType::SessionStatus,
                content: Some("ResumedWithGap".into()),
                session_id: Some(id.clone()),
                error_message: Some(format!(
                    "{} streamed text update(s) were not retained{}",
                    replay.dropped_deltas,
                    if replay.truncated {
                        "; the resume point is older than the buffer"
                    } else {
                        ""
                    }
                )),
                ..Default::default()
            },
        ));
    }

    for recorded in &replay.events {
        frames.push(sse_frame(Some(recorded.id), &recorded.event));
    }

    // A turn that has already finished gets its tail and an immediate close;
    // there is no live stream left to follow.
    if replay.finished {
        return sse_response(Body::from(frames.concat()));
    }

    // Live turn: replay the tail, then follow. Polling the buffer rather than
    // subscribing keeps `/send`'s hot path free of fan-out bookkeeping, at the
    // cost of up to one tick of latency for a rejoining client -- which is the
    // rare path, not the common one.
    let buffers = state.replay.clone();
    let session = id.clone();
    let mut cursor = replay.events.last().map(|r| r.id).or(last_id);
    let stream = async_stream::stream! {
        yield Ok::<Bytes, std::convert::Infallible>(Bytes::from(frames.concat()));
        // Same keepalive as `/send`, for the same reason: a rejoined turn can
        // sit quiet for a long time waiting on an approval.
        let mut last_write = std::time::Instant::now();
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let Some(next) = buffers.since(&session, cursor) else {
                break;
            };
            for recorded in &next.events {
                cursor = Some(recorded.id);
                last_write = std::time::Instant::now();
                yield Ok(Bytes::from(sse_frame(Some(recorded.id), &recorded.event)));
            }
            if next.finished {
                break;
            }
            if last_write.elapsed() >= super::events::KEEPALIVE_INTERVAL {
                last_write = std::time::Instant::now();
                yield Ok(Bytes::from_static(super::events::KEEPALIVE_FRAME));
            }
        }
    };
    sse_response(Body::from_stream(stream))
}

fn sse_response(body: Body) -> Response {
    let mut response = Response::new(body);
    response.headers_mut().insert(
        "Content-Type",
        HeaderValue::from_static("text/event-stream"),
    );
    response
        .headers_mut()
        .insert("Cache-Control", HeaderValue::from_static("no-cache"));
    response
}

// ---- PATCH /api/chat/{id}/config -----------------------------------------

/// Shallow-merges the request body's top-level keys into the session's
/// metadata JSON (`cwd`, `mode`, `provider`, `model`, etc.) — a PATCH, not a
/// replace, matching Python's `update_session_config` route behavior.
/// Metadata keys whose PATCH semantics are union-not-replace.
///
/// Named together because they are the same rule for the same reason, and a
/// third grant list added later must join them rather than quietly getting
/// replace semantics.
const UNION_KEYS: [&str; 2] = ["attached_paths", "working_dirs"];

/// Most entries either grant list may hold before the oldest are forgotten.
///
/// A union with no ceiling is not just untidy. This blob is parsed on every
/// turn, walked
/// linearly by `path_within_any` on every tool call, and — since specialists —
/// copied wholesale into every delegate session. A month-old chat where the user
/// has dropped four hundred files would carry all four hundred into each of
/// thirty-two fan-out children.
///
/// It is also a grant that nobody revisits: a folder opened once in week one
/// stays writable in week six, and the user has no reason to remember it is
/// there. Bounding to the most recent entries makes the list roughly "the places
/// this chat is actually working", which is what it is read as anyway. Deliberate
/// removal still goes through the revoke route, which is exact rather than
/// age-ordered.
const MAX_UNION_ENTRIES: usize = 64;

pub async fn update_config(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    Json(patch): Json<Value>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    let Some(patch_obj) = patch.as_object().cloned() else {
        return err_response(
            StatusCode::BAD_REQUEST,
            "config patch must be a JSON object",
        );
    };

    // Atomic read-modify-write, not a separate get + update — this races
    // against the turn loop's own writes to the same `metadata` column
    // otherwise.
    let result = sessions::update_metadata_with(&state.db, &id, move |mut merged| {
        if let Some(obj) = merged.as_object_mut() {
            for (k, v) in &patch_obj {
                // The engine's own: what the session that started this one
                // could do. A client may read it, not lift it.
                // The same for what marks a chat that read from Google.
                if k == crate::agent::access::META_CEILING || k == crate::google::META_MARK {
                    continue;
                }
                // These accumulate rather than replace: both feed the session's
                // approval-free read set (see `sandbox::allowed_dirs_for_session`),
                // and adding a *new* grant must not silently revoke an earlier
                // one — a later turn attaching a different file, or the user
                // pointing the working-directory pill at a second folder, is
                // adding a place to work, not withdrawing the first. Union +
                // dedup, order-stable. Removal is deliberately not expressible
                // here; it has its own route, so a routine config PATCH can
                // never drop an allowance by omission.
                if UNION_KEYS.contains(&k.as_str()) {
                    let existing = obj
                        .get(k)
                        .and_then(|e| e.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let incoming = v.as_array().cloned().unwrap_or_default();
                    let mut merged_paths: Vec<Value> = existing;
                    for item in incoming {
                        if !merged_paths.contains(&item) {
                            merged_paths.push(item);
                        }
                    }
                    // Oldest first out, so what survives is what the chat has
                    // touched most recently. Trimming the front rather than
                    // refusing the write: a new grant is the one the user just
                    // asked for, and dropping *that* to preserve a stale one
                    // would be the wrong way round.
                    if merged_paths.len() > MAX_UNION_ENTRIES {
                        let excess = merged_paths.len() - MAX_UNION_ENTRIES;
                        merged_paths.drain(..excess);
                    }
                    obj.insert(k.clone(), Value::Array(merged_paths));
                } else {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        merged
    })
    .await;

    match result {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => {
            // `update_metadata_with` reports a missing session as
            // `StorageError::NotFound` — that's a 404 for the client, not a
            // server error (which would hide the real cause from a UI that
            // treats 5xx as "daemon broken"). Match the variant, not the
            // message wording.
            let status = match &e {
                StorageError::NotFound(_) => StatusCode::NOT_FOUND,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            err_response(status, e.to_string())
        }
    }
}

// ---- GET .../history, .../stats, .../timings, .../pending ----------------

#[derive(Debug, Deserialize)]
pub struct HistoryQuery {
    #[serde(default)]
    pub limit: Option<i64>,
    /// Only the tool-result row for this call (zero or one row), for a
    /// client showing one truncated tool output in full.
    #[serde(default)]
    pub tool_call_id: Option<String>,
}

pub async fn get_history(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    // Push the limit into SQL (`get_last_messages_by_session`) instead of
    // fetching the whole session and truncating here — a long session used
    // to re-read every message even for tiny `limit` values.
    let result = match (query.tool_call_id.as_deref(), query.limit) {
        (Some(tcid), _) => messages::get_tool_result(&state.db, &id, tcid).await,
        (None, Some(limit)) => messages::get_last_messages_by_session(&state.db, &id, limit).await,
        (None, None) => messages::get_messages_by_session(&state.db, &id).await,
    };
    match result {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn get_stats(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    let stats = SessionStats::new(state.db.clone());
    match stats.get_stats(&id).await {
        Ok(v) => Json(v).into_response(),
        // A genuinely-missing session is a 404; anything else (SQL error,
        // pool failure) is a real 500 — collapsing both into 404 hid real
        // infrastructure problems as "session not found" (mirror of the
        // fork_session handler's status split below). This stays a substring
        // match (unlike `update_config`'s `StorageError::NotFound` variant)
        // because `SessionStats::get_stats` is agent-side and returns a
        // plain `String` error — there is no variant to match on here.
        Err(e) if e.contains("not found") => err_response(StatusCode::NOT_FOUND, e),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

pub async fn get_timings(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    match timings::get_recent_timings(&state.db, &id, 50).await {
        Ok(rows) => Json(json!({"timings": rows})).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn get_pending(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    let mut hitl = state.agent.hitl().lock().await;
    // Sweep before answering: otherwise the only thing that ever expires a
    // pending action is some *other* tool call creating a new one, so this
    // route could keep advertising an approval whose waiter is long gone.
    hitl.sweep_stale_now();
    let pending: Vec<Value> = hitl
        .get_pending_approvals(&id)
        .iter()
        .map(|p| p.to_dict())
        .collect();
    Json(json!({"pending": pending})).into_response()
}

// ---- POST .../fork ---------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
pub struct ForkRequest {
    #[serde(default)]
    pub at_message_id: Option<String>,
}

pub async fn fork_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    body: Option<Json<ForkRequest>>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    let body = body.map(|Json(b)| b).unwrap_or_default();

    // Distinguish a genuinely-missing source session (404) from a DB error
    // (500) — the old `let Ok(Some(source)) = ... else { 404 }` collapsed a
    // real failure into a misleading "session not found".
    let source = match sessions::get_session(&state.db, &id).await {
        Ok(Some(s)) => s,
        Ok(None) => return err_response(StatusCode::NOT_FOUND, "session not found"),
        Err(e) => return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let rows = match messages::get_messages_by_session(&state.db, &id).await {
        Ok(r) => r,
        Err(e) => return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    // An unknown `at_message_id` used to fork the ENTIRE history (the lookup
    // resolved to `None`, indistinguishable from "no cutoff requested") —
    // silently producing a fork the user didn't intend. Fail loudly instead.
    let cutoff_rowid = match &body.at_message_id {
        Some(msg_id) => match rows.iter().find(|r| &r.id == msg_id) {
            Some(r) => Some(r.rowid),
            None => {
                return err_response(
                    StatusCode::NOT_FOUND,
                    "This chat cannot be forked — the selected message no \
                     longer exists in this session.",
                );
            }
        },
        None => None,
    };
    let kept: Vec<&MessageRow> = rows
        .iter()
        .filter(|r| cutoff_rowid.map(|c| r.rowid <= c).unwrap_or(true))
        .collect();

    let new_id = uuid::Uuid::new_v4().to_string();
    if let Err(e) = sessions::create_session_for_app(
        &state.db,
        &new_id,
        source.name.as_deref().unwrap_or(""),
        &identity.app_id,
    )
    .await
    {
        return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    if let Some(meta) = &source.metadata {
        // The branch's history names the files the chat downloaded, so it
        // works in the same chat folder.
        let meta = match serde_json::from_str::<Value>(meta) {
            Ok(mut parsed) => {
                crate::agent::sandbox::inherit_tool_scope(&parsed.clone(), &id, &mut parsed);
                // Drop rowid-scoped metadata whose rowids belong to the source
                // session and are meaningless after copying rows into a fork.
                if let Some(obj) = parsed.as_object_mut() {
                    obj.remove(crate::plan::META_PLAN);
                    // Full access was given to that chat, not to this one.
                    obj.remove(crate::agent::access::META_FULL);
                    obj.remove(crate::agent::context::builder::META_MASKED_THROUGH_ROWID);
                    obj.remove(crate::agent::context::builder::META_MASKED_THROUGH_BUDGET);
                }
                parsed.to_string()
            }
            Err(_) => meta.clone(),
        };
        if let Err(e) = sessions::update_session_config(&state.db, &new_id, &meta).await {
            tracing::warn!("failed to copy metadata into forked session {new_id}: {e}");
        }
    }
    if let Err(e) = sessions::copy_workspace_snapshot(&state.db, &id, &new_id).await {
        tracing::debug!("could not copy the folder listing into {new_id}: {e}");
    }

    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(e) => return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    // `compacted_through_rowid` is a rowid into the shared `messages` table,
    // meaningless once copied verbatim into the new session's freshly
    // assigned rows — track which *new* rowid corresponds to the source's
    // compaction boundary as we insert, so it can be remapped below instead
    // of just dropped.
    let mut new_compacted_through_rowid: Option<i64> = None;
    for row in kept {
        let new_msg_id = uuid::Uuid::new_v4().to_string();
        let res = sqlx::query(
            r#"INSERT INTO messages (id, session_id, role, content, tool_calls, tool_call_id, token_count, content_format,
                                    reasoning, provider_id, model, memory_block, memory_trace, reasoning_blocks,
                                    tool_failed, no_learn)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&new_msg_id)
        .bind(&new_id)
        .bind(&row.role)
        .bind(&row.content)
        .bind(&row.tool_calls)
        .bind(&row.tool_call_id)
        .bind(row.token_count.unwrap_or(0))
        .bind(&row.content_format)
        .bind(&row.reasoning)
        .bind(&row.provider_id)
        .bind(&row.model)
        // A branch keeps its stored memory blocks, so its prompt prefix is
        // the source's and a regenerated reply sees the same memory.
        .bind(&row.memory_block)
        .bind(&row.memory_trace)
        .bind(&row.reasoning_blocks)
        .bind(row.tool_failed)
        .bind(row.no_learn)
        .execute(&mut *tx)
        .await;
        match res {
            Ok(result) if row.rowid == source.compacted_through_rowid => {
                new_compacted_through_rowid = Some(result.last_insert_rowid());
            }
            Ok(_) => {}
            Err(e) => {
                // Roll back the copy AND remove the session row created
                // above — a mid-loop failure used to return 500 while
                // leaving an orphaned zero-message session behind (the
                // session row and its metadata commit before this loop).
                let _ = tx.rollback().await;
                let _ =
                    sessions::delete_session_for_app(&state.db, &new_id, &identity.app_id).await;
                return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
        }
    }
    if let Err(e) = tx.commit().await {
        // Same orphan cleanup for a failed commit.
        let _ = sessions::delete_session_for_app(&state.db, &new_id, &identity.app_id).await;
        return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    // Only carry the compaction boundary + summary over when the message
    // that boundary points at actually made it into this fork (a truncated
    // fork — `at_message_id` earlier than the compaction point — leaves the
    // new session with no valid boundary to remap to, matching the previous
    // "just drop it" behavior rather than pointing at the wrong message or a
    // stale summary that covers messages the fork no longer has).
    if let (Some(new_rowid), Some(memory_slots)) =
        (new_compacted_through_rowid, &source.memory_slots)
    {
        if let Err(e) =
            sessions::update_compaction_state(&state.db, &new_id, memory_slots, new_rowid).await
        {
            tracing::warn!("failed to copy compaction state into forked session {new_id}: {e}");
        }
    }

    Json(json!({"session_id": new_id})).into_response()
}

// ---- POST .../cancel -------------------------------------------------------

pub async fn cancel_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    state.agent.cancel(&id).await;
    if let Err(e) = sessions::update_session_status(&state.db, &id, "idle").await {
        tracing::warn!("failed to mark session {id} idle after cancel: {e}");
    }
    Json(json!({"ok": true})).into_response()
}

// ---- POST .../approve -------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ApproveRequest {
    pub action_id: String,
    pub decision: String,
    /// With `always_allow`: narrow the recorded rule to calls whose arguments
    /// (as serialized JSON) match this regex -- e.g. one shell command prefix
    /// rather than every future shell command. Omitted, the rule covers every
    /// call to the tool, as before.
    #[serde(default)]
    pub args_pattern: Option<String>,
    /// The user's own words, passed to the model as the call's result: what
    /// to change with `revise` (required), why with `reject` (optional).
    #[serde(default)]
    pub message: Option<String>,
}

pub async fn approve_action(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    Json(body): Json<ApproveRequest>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    // The path session id is part of the approval's scope: pending actions
    // are per-session, and `record_decision` resolves by action id alone —
    // so a POST to `/chat/{A}/approve` used to resolve an action pending on
    // session B. Verify the action is actually pending *for this session*
    // first. The HITL manager exposes no way to distinguish "pending for
    // another session" from "no such action" without iterating its private
    // map, so both are the same 404 here (either way, this session has no
    // such pending action).
    let gone = || {
        err_response(
            StatusCode::NOT_FOUND,
            format!("no pending action {} for session {id}", body.action_id),
        )
    };
    {
        let hitl = state.agent.hitl().lock().await;
        let pending = hitl.get_pending_approvals(&id);
        if !pending.iter().any(|p| p.action_id == body.action_id) {
            return gone();
        }
    }

    if body.decision == "revise"
        && body.message.as_deref().map(str::trim).unwrap_or("").is_empty()
    {
        return err_response(
            StatusCode::BAD_REQUEST,
            "revise needs a message saying what to change",
        );
    }

    // A pattern that doesn't compile would silently fall back to substring
    // matching (`HITLManager::match_rule`), which is not what the caller
    // asked for. Refuse it before recording anything.
    let args_pattern = body
        .args_pattern
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    if let Some(p) = args_pattern {
        if let Err(e) = regex::Regex::new(p) {
            return err_response(
                StatusCode::BAD_REQUEST,
                format!("args_pattern is not a valid regex: {e}"),
            );
        }
    }

    // `record_decision` is synchronous now (the DB rule-upsert was split out
    // of it) — the shared hitl mutex is held only for the in-memory mutation,
    // never across a storage round-trip, so a single approval can't serialize
    // every concurrent tool call's HITL check behind a DB write.
    let (decision, rules_to_persist, scope) = {
        let mut hitl = state.agent.hitl().lock().await;
        // Looked up again: it may have run out since.
        let Some(scope) = hitl
            .get_pending_approvals(&id)
            .into_iter()
            .find(|p| p.action_id == body.action_id)
            .map(|p| p.scope.clone())
        else {
            return gone();
        };
        let (decision, rules) =
            hitl.record_decision(&body.action_id, &body.decision, body.message.as_deref());
        (decision, rules, scope)
    };
    let reply = Json(decision.to_dict()).into_response();
    // Saved before the call wakes, which may look the answer up again at once.
    // In a task of its own: a client that hangs up must not leave the call
    // waiting.
    let args_pattern = args_pattern.map(str::to_string);
    let action_id = body.action_id;
    let saved = tokio::spawn(async move {
        for tool_name in rules_to_persist {
            // Write directly to SQLite without re-acquiring the shared `hitl` mutex.
            if let Err(e) = crate::storage::hitl_rules::upsert_rule(
                &state.db,
                &identity.app_id,
                &tool_name,
                args_pattern.as_deref(),
                "always_allow",
                scope.as_deref(),
            )
            .await
            {
                tracing::warn!("failed to persist always_allow rule for {tool_name}: {e}");
            }
        }
        state.agent.resolve_approval(&action_id);
    });
    if let Err(e) = saved.await {
        tracing::error!("an approval was not passed on: {e}");
    }
    reply
}

// ---- POST .../compact -------------------------------------------------------

/// Manual context compaction (`/compact`): folds the session's oldest
/// un-compacted exchanges into memory, bypassing the automatic token
/// threshold (`run_compaction`'s `force`). Returns the `CompactionResult`
/// so the client can report "compacted N messages / X → Y tokens", or a
/// `{"compacted": false, "reason": "..."}` when nothing was folded (summarizer
/// disabled or failing, no messages past the watermark, or another pass
/// already holds the compaction lock). The reason is the difference between a
/// healthy no-op and a session that cannot recover, which the client has no
/// other way to tell apart.
pub async fn compact_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    let session = match sessions::get_session(&state.db, &id).await {
        Ok(Some(s)) => s,
        Ok(None) => return err_response(StatusCode::NOT_FOUND, "session not found"),
        Err(e) => return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let metadata: Value = session
        .metadata
        .as_ref()
        .and_then(|m| serde_json::from_str(m).ok())
        .unwrap_or(json!({}));
    let effective_provider = metadata.get("provider").and_then(|v| v.as_str());

    // Mirror `run_tool_loop`'s resolution: the session's own provider wins,
    // otherwise the router's global default, then the daemon-wide cap. A
    // failure to resolve a provider is not fatal here — compaction's token
    // budget only *defines* the high/low watermarks; fall back to the
    // configured `max_context_tokens` the way the loop does.
    // Scoped to the calling app, matching `run_tool_loop`'s resolution. An
    // unscoped call here would size compaction's budget against a provider
    // this app cannot even use.
    let app_default = crate::storage::apps::get_app(&state.db, &identity.app_id)
        .await
        .ok()
        .flatten()
        .and_then(|a| a.default_provider_id);
    let resolved_provider_id = state
        .agent
        .router()
        .resolve_provider_for_app(&identity.app_id, effective_provider, app_default.as_deref())
        .ok();
    let context_length = resolved_provider_id
        .as_deref()
        .and_then(|pid| state.agent.router().context_length(pid))
        .unwrap_or(state.config.token_management.max_context_tokens);

    // `provider_id` is `None` when nothing resolved (no session provider, no
    // default registered) — `run_compaction` still attempts the local
    // summarizer in that case, and only needs a provider for the
    // session-model fallback leg.
    let model = resolved_provider_id
        .as_deref()
        .map(|pid| state.agent.router().resolve_model(pid, None));
    let result = crate::agent::compaction::run_compaction(
        &state.db,
        &id,
        state.agent.summarizer(),
        resolved_provider_id.as_deref(),
        model,
        &state.config.token_management,
        &state.config.summarizer,
        &state.config.memory,
        context_length,
        true,
        Some(state.agent.decider()),
    )
    .await;

    match result {
        Ok(r) => Json(json!({
            "compacted": true,
            "messages_compacted": r.messages_compacted,
            "tokens_before": r.tokens_before,
            "tokens_after": r.tokens_after,
        }))
        .into_response(),
        // `reason` accompanies the `false` so the client can say *why* nothing
        // happened. Without it every outcome — summarizer down, nothing old
        // enough, lock held — rendered as the same unhelpful "Compact failed"
        // line, which is what let a permanently stuck session look identical to
        // a healthy no-op.
        Err(skip) => Json(json!({
            "compacted": false,
            "reason": skip.message(),
            "skip": skip.code(),
        }))
        .into_response(),
    }
}

// ---- POST .../send (SSE) ---------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SendMessageRequest {
    pub message: String,
    #[serde(default)]
    pub images: Option<Vec<Value>>,
    /// Arms a debate for this turn only: the provider ids the model may name
    /// as the host of a specialist whose `host_policy` is `"caller"`.
    #[serde(default)]
    pub debate: Option<DebateArm>,
}

#[derive(Debug, Deserialize)]
pub struct DebateArm {
    #[serde(default)]
    pub panel: Vec<String>,
}

/// Session metadata key set the first time a chat arms a debate. From then on
/// the chat is offered `debate_order` and sees caller-hosted specialists in
/// `list_specialists`. Never cleared: the tool list may only grow, or the
/// prompt cache is lost (`prompt_determinism.md`).
pub const DEBATE_USED_KEY: &str = "debate_used";

/// Move a turn's events from its (unbounded) channel to the client's
/// (bounded) queue, recording each for replay.
///
/// The turn side is unbounded, so this loop must never stop *reading* it.
/// It used to `await` a full client queue for each structural event, and
/// while it waited every delta the turn emitted piled up in the unbounded
/// channel behind it -- the one buffer on the streaming path with no limit.
/// Now structural events that do not fit wait in `pending` (they are few),
/// and a delta is dropped at once if it cannot go straight out. Deltas are
/// also dropped while anything is pending, so a delta never overtakes the
/// tool call or status frame emitted before it.
async fn forward_to_client(
    mut rx: mpsc::UnboundedReceiver<SSEEvent>,
    client_tx: mpsc::Sender<(Option<u64>, SSEEvent)>,
    replay: crate::server::replay::SharedReplay,
    session_id: String,
) {
    let mut pending: std::collections::VecDeque<(Option<u64>, SSEEvent)> =
        std::collections::VecDeque::new();
    let mut dropped: u64 = 0;
    let mut turn_done = false;
    loop {
        if turn_done && pending.is_empty() {
            break;
        }
        tokio::select! {
            // Prefer draining what is owed to the client, so `pending` stays
            // short whenever the client is keeping up.
            biased;
            permit = client_tx.reserve(), if !pending.is_empty() => match permit {
                Ok(permit) => {
                    if let Some(item) = pending.pop_front() {
                        permit.send(item);
                    }
                }
                Err(_) => break, // client is gone; dropping `rx` ends the turn's stream
            },
            next = rx.recv(), if !turn_done => {
                let Some(event) = next else {
                    turn_done = true;
                    continue;
                };
                // Record before sending: a client that drops mid-frame must
                // still find the event waiting when it comes back.
                let event_id = replay.record(&session_id, &event);
                let droppable = matches!(
                    event.event_type,
                    SSEEventType::LlmDelta | SSEEventType::ReasoningDelta
                ) && !event.is_last;
                if droppable {
                    if !pending.is_empty() || client_tx.try_send((event_id, event)).is_err() {
                        dropped += 1;
                    }
                    if client_tx.is_closed() {
                        break;
                    }
                    continue;
                }
                if !pending.is_empty() {
                    pending.push_back((event_id, event)); // keep the order
                    continue;
                }
                match client_tx.try_send((event_id, event)) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(item)) => pending.push_back(item),
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        }
    }
    if dropped > 0 {
        tracing::warn!("dropped {dropped} streaming deltas for a client that fell behind");
    }
}

pub async fn send_message(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    Json(body): Json<SendMessageRequest>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    // 404 only when the session genuinely doesn't exist — a DB error is a
    // 500, not another "session not found" (the old `.ok().flatten()` mapped
    // real failures to 404 too).
    match sessions::get_session(&state.db, &id).await {
        Ok(Some(_)) => {}
        Ok(None) => return err_response(StatusCode::NOT_FOUND, "session not found"),
        Err(e) => return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }

    // Refuse concurrent chat turns while a cartridge run owns this chat.
    if crate::cartridges::runner::Runner::is_claimed(&id) {
        return err_response(
            StatusCode::CONFLICT,
            "a cartridge run is currently running in this chat",
        );
    }
    // The app's own allowance of concurrent turns, so one app driving many
    // sessions cannot crowd out the others sharing this engine.
    let Ok(admitted) = state.admission.turns.try_admit(&identity.app_id) else {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": format!(
                    "this app already has {} turns running; try again when one finishes",
                    state.admission.turns.limit()
                ),
                "reason": "app_turn_limit",
            })),
        )
            .into_response();
        resp.headers_mut()
            .insert("Retry-After", HeaderValue::from_static("5"));
        return resp;
    };

    // Armed before the turn starts, so the turn's first read of its metadata
    // already sees `debate_used` and offers the debate tool on step 0.
    let debate_guard = match body.debate.map(|d| d.panel).filter(|p| !p.is_empty()) {
        Some(panel) => {
            if let Err(e) = sessions::update_metadata_with(&state.db, &id, |mut m| {
                if let Some(obj) = m.as_object_mut() {
                    obj.insert(DEBATE_USED_KEY.into(), Value::Bool(true));
                }
                m
            })
            .await
            {
                return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
            Some(state.orchestrator.arm_debate(&id, panel))
        }
        None => None,
    };

    let (tx, rx) = mpsc::unbounded_channel::<SSEEvent>();
    let replay = state.replay.clone();
    let replay_session = id.clone();

    if let Err(e) = state
        .agent
        .run_turn(id.clone(), body.message, body.images, None, tx, admitted)
    {
        return err_response(StatusCode::CONFLICT, e);
    }
    // Start this turn's replay buffer only once the turn is accepted: begun
    // before, a refused `/send` (409) replaced the *running* turn's buffer and
    // restarted its ids, so a client following it lost every later event.
    // Nothing is lost by starting here: events the turn emits meanwhile wait
    // in the unbounded channel until the forwarder below records them. Ids
    // restart per turn, so a stale `Last-Event-ID` from a previous turn
    // cannot skip past this one's events.
    state.replay.begin(&id);

    // The turn side stays unbounded on purpose — the agent loop emits from
    // ~15 call sites, several of them inside `?`-free helper fns, and making
    // every one of them awaitable-and-fallible would be a far larger change
    // than the risk warrants. Backpressure is applied here instead, at the
    // one place that knows how fast the client is actually reading: the
    // response stream is fed through a bounded queue, and once that queue
    // fills, further *content deltas* are dropped rather than buffered in
    // RAM. Anything structural (tool calls, errors, status, the terminal
    // frame) still waits its turn, so a slow reader loses resolution, never
    // correctness — and a client that has stopped reading entirely closes
    // the channel, which the turn already treats as a cancel.
    let (client_tx, client_rx) = mpsc::channel::<(Option<u64>, SSEEvent)>(SSE_CLIENT_QUEUE);
    // The forwarder runs until the turn drops its sender, which is when the
    // turn has ended (including collecting every specialist report), so it is
    // what holds the debate panel.
    tokio::spawn(async move {
        forward_to_client(rx, client_tx, replay, replay_session).await;
        drop(debate_guard);
    });

    // A keepalive comment every `KEEPALIVE_INTERVAL` while the turn is quiet
    // -- most importantly while it waits on an approval, which can take far
    // longer than a client's idle deadline. A failed keepalive write is also
    // how a vanished client gets noticed during that wait.
    let mut client_rx = client_rx;
    let stream = async_stream::stream! {
        let mut keepalive = tokio::time::interval(super::events::KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive.tick().await; // the first tick completes immediately
        loop {
            tokio::select! {
                next = client_rx.recv() => match next {
                    Some((event_id, event)) => {
                        yield Ok::<Bytes, std::convert::Infallible>(
                            Bytes::from(sse_frame(event_id, &event)),
                        );
                    }
                    None => break,
                },
                _ = keepalive.tick() => {
                    yield Ok(Bytes::from_static(super::events::KEEPALIVE_FRAME));
                }
            }
        }
    };

    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(
        "Content-Type",
        HeaderValue::from_static("text/event-stream"),
    );
    response
        .headers_mut()
        .insert("Cache-Control", HeaderValue::from_static("no-cache"));
    response
}

/// `GET /api/chat/{id}/allowed_dirs`
///
/// The folders this session may reach *because the user said so* — its own chat
/// folder, every working folder set during the session, and anything attached.
/// Deliberately not the full `allowed_dirs_for_session` set: that also contains
/// the daemon's data root and its plugins' cache directories, which are
/// machinery rather than choices and would be noise in a folder list.
pub async fn allowed_dirs(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    let metadata = match sessions::get_session(&state.db, &id).await {
        Ok(Some(row)) => row
            .metadata
            .as_deref()
            .and_then(|m| serde_json::from_str::<Value>(m).ok())
            .unwrap_or_else(|| json!({})),
        Ok(None) => return err_response(StatusCode::NOT_FOUND, format!("no such session: {id}")),
        Err(e) => return err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let list = |key: &str| -> Vec<String> {
        metadata
            .get(key)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };

    Json(json!({
        // Not revocable: it is the session's own folder, and revoking it would
        // leave the session unable to write its own artifacts.
        "chat_dir": metadata.get("chat_dir").and_then(|v| v.as_str()),
        "cwd": metadata.get("cwd").and_then(|v| v.as_str()),
        "working_dirs": list("working_dirs"),
        "attached_paths": list("attached_paths"),
        // The chat's own folders under the app's tool servers (downloads,
        // saved searches): readable without asking, so an app judging a
        // shell command itself needs them too.
        "chat_stores": state.mcp.chat_store_dirs(
            &identity.app_id,
            &crate::agent::sandbox::tool_scope(&metadata, &id),
        ),
        "data_root": state.agent.data_root(),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct RevokeDirRequest {
    pub path: String,
}

/// `POST /api/chat/{id}/allowed_dirs/revoke`
///
/// Drop one granted path. Its own route rather than a `config` PATCH because
/// the grant lists are union-only there (see `UNION_KEYS`) — which is what stops
/// an ordinary config write from revoking access by omission, and therefore what
/// makes revocation need to be said explicitly.
///
/// `chat_dir` and `cwd` are not removable here: the first is the session's own
/// folder, and the second is cleared by resetting the working directory, which
/// is a different gesture with different UI.
pub async fn revoke_dir(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    Json(body): Json<RevokeDirRequest>,
) -> Response {
    if let Some(denied) = deny_unless_owned(&state, &id, &identity).await {
        return denied;
    }
    let target = body.path.trim().to_string();
    if target.is_empty() {
        return err_response(StatusCode::BAD_REQUEST, "path must not be empty");
    }
    let norm_path = |p: &str| {
        let mut s = p.replace('\\', "/");
        while s.ends_with('/') && s.len() > 1 {
            s.pop();
        }
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s
        }
    };
    let target_norm = norm_path(&target);

    let result = sessions::update_metadata_with(&state.db, &id, move |mut merged| {
        if let Some(obj) = merged.as_object_mut() {
            for key in UNION_KEYS {
                if let Some(arr) = obj.get(key).and_then(|v| v.as_array()).cloned() {
                    let kept: Vec<Value> = arr
                        .into_iter()
                        .filter(|v| {
                            v.as_str()
                                .is_none_or(|s| norm_path(s) != target_norm)
                        })
                        .collect();
                    obj.insert(key.to_string(), Value::Array(kept));
                }
            }
        }
        merged
    })
    .await;

    match result {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => {
            let status = match &e {
                StorageError::NotFound(_) => StatusCode::NOT_FOUND,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            err_response(status, e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn delta(text: &str) -> SSEEvent {
        SSEEvent::content(text)
    }

    fn tool(name: &str) -> SSEEvent {
        SSEEvent {
            event_type: SSEEventType::ToolStart,
            tool_name: Some(name.into()),
            ..Default::default()
        }
    }

    type Setup = (
        mpsc::UnboundedSender<SSEEvent>,
        mpsc::Receiver<(Option<u64>, SSEEvent)>,
        tokio::task::JoinHandle<()>,
        crate::server::replay::SharedReplay,
    );

    fn setup(client_queue: usize) -> Setup {
        let (tx, rx) = mpsc::unbounded_channel();
        let (client_tx, client_rx) = mpsc::channel(client_queue);
        let replay = Arc::new(crate::server::replay::ReplayBuffers::new());
        replay.begin("s");
        let task = tokio::spawn(forward_to_client(rx, client_tx, replay.clone(), "s".into()));
        (tx, client_rx, task, replay)
    }

    /// Wait until the forwarder has read `n` deltas off the turn's channel.
    /// The replay buffer counts every delta it sees, so this is proof the
    /// unbounded side was drained.
    async fn wait_for_deltas(replay: &crate::server::replay::SharedReplay, n: u64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while replay.since("s", None).map(|r| r.dropped_deltas).unwrap_or(0) < n {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the forwarder must keep reading the turn's channel");
    }

    #[tokio::test]
    async fn a_stalled_client_keeps_structural_order_and_sheds_deltas() {
        let (tx, mut client_rx, task, replay) = setup(1);
        tx.send(tool("first")).unwrap(); // fills the client queue
        tx.send(tool("second")).unwrap(); // waits in `pending`
        for i in 0..1000 {
            tx.send(delta(&format!("d{i}"))).unwrap(); // must be dropped, not queued
        }
        tx.send(tool("third")).unwrap();
        drop(tx);
        wait_for_deltas(&replay, 1000).await;

        let mut seen = Vec::new();
        while let Ok(Some((_, e))) =
            tokio::time::timeout(Duration::from_secs(1), client_rx.recv()).await
        {
            seen.push(e.tool_name.unwrap_or_else(|| "delta".into()));
        }
        assert_eq!(seen, vec!["first", "second", "third"]);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn the_turn_channel_is_drained_while_the_client_is_stalled() {
        let (tx, _client_rx, _task, replay) = setup(1);
        tx.send(tool("fills the queue")).unwrap();
        tx.send(tool("pending")).unwrap();
        for i in 0..10_000 {
            tx.send(delta(&format!("d{i}"))).unwrap();
        }
        // Read off the turn's channel even though the client takes nothing:
        // the backlog does not live on the unbounded side.
        wait_for_deltas(&replay, 10_000).await;
        // The forwarder is still alive, holding the turn's stream open.
        assert!(!tx.is_closed());
    }

    #[tokio::test]
    async fn a_departed_client_ends_the_turn_stream() {
        let (tx, client_rx, task, _replay) = setup(1);
        tx.send(tool("a")).unwrap();
        tx.send(tool("b")).unwrap();
        drop(client_rx);
        tx.send(tool("c")).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the forwarder must notice the client left")
            .unwrap();
        assert!(tx.is_closed(), "the turn sees its stream close, which cancels it");
    }
}

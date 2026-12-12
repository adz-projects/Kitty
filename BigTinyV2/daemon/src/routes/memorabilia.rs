//! `/api/memorabilia/*` — read/mutate the declarative factual-memory engine.
//! Exact parallel to `pathway.rs`: per-app engine resolution, a disabled
//! engine is a soft 200 `{"error": ...}` (never fails the daemon), a real DB
//! failure is a 5xx. The Settings "Memorabilia" pane in Kitty is the sole
//! consumer.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::{json, Value};

use crate::storage::apps::AppIdentity;

use super::AppState;

/// Cap on the fact browser's list. The browser shows the active store; a
/// hard ceiling keeps one poll bounded as the store grows (the pane polls
/// while open). 1000 active propositions is already far more than a human
/// browses; beyond it the model's own `memorabilia_search` is the right tool.
const BROWSE_LIMIT: i64 = 1000;

/// One browsable proposition: node id, claim, confidence, disputed flag,
/// importance, urgency, created-at -- in the `SELECT`'s column order.
type PropositionRow = (String, String, f64, bool, String, String, String);

fn err_response(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": message.into()}))).into_response()
}

/// Resolve the caller's own engine (per app: a fact browser must show the
/// caller its *own* store, never another app's). `None` engine is a soft
/// error, boxed to dodge clippy's `result_large_err`: "memorabilia disabled"
/// when it is genuinely off, or the recorded open failure when it is on but
/// could not start — reporting the latter as "disabled" hid the 0.11.2
/// migration-checksum failure behind a misleading message.
async fn engine(
    state: &AppState,
    identity: &AppIdentity,
) -> Result<Arc<memorabilia::engine::Engine>, Box<Response>> {
    if let Some(engine) = state.memorabilia.memorabilia_for(&identity.app_id).await {
        return Ok(engine);
    }
    let message = match state.memorabilia.open_error(&identity.app_id).await {
        Some(err) => format!("memorabilia failed to open: {err}"),
        None => "memorabilia disabled".to_string(),
    };
    Err(Box::new(Json(json!({ "error": message })).into_response()))
}

/// DELETE /api/memorabilia/items — erase every fact, source and index entry
/// the calling app's memory holds. The live instance is closed afterwards and
/// the `memorabilia` tool server reconnected, so nothing keeps serving from
/// state cached before the erase.
pub async fn erase_all(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    let engine = match engine(&state, &identity).await {
        Ok(e) => e,
        Err(e) => return *e,
    };
    // Under the engine's write lock: no transaction may be open while every
    // table is emptied.
    let result = crate::plugins::erase::erase_all_rows(&*engine.db.write().await).await;
    drop(engine);
    state.memorabilia.close(&identity.app_id).await;
    super::plugins::reconnect_plugin_tools(
        &state,
        crate::storage::app_plugins::MEMORABILIA,
        &identity.app_id,
    )
    .await;
    match result {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// GET /api/memorabilia/items — active memory items (the Settings fact
/// browser). Propositions carry their derived confidence, importance, urgency
/// and disputed flag; the model reaches an item's full supporting evidence
/// through the `memorabilia_read_item` MCP tool, not this route.
pub async fn list_items(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    let engine = match engine(&state, &identity).await {
        Ok(e) => e,
        Err(e) => return *e,
    };
    let pool = engine.db.pool();
    let rows: Result<Vec<PropositionRow>, sqlx::Error> =
        sqlx::query_as(
            "SELECT node_id, claim, confidence, is_disputed, importance, urgency, created_at \
             FROM propositions WHERE status = 'active' \
             ORDER BY confidence DESC, rowid DESC LIMIT ?",
        )
        .bind(BROWSE_LIMIT)
        .fetch_all(pool)
        .await;
    match rows {
        Ok(rows) => {
            let items: Vec<Value> = rows
                .into_iter()
                .map(|(id, claim, confidence, disputed, importance, urgency, created_at)| {
                    json!({
                        "id": id,
                        "claim": claim,
                        "confidence": confidence,
                        "disputed": disputed,
                        "importance": importance,
                        "urgency": urgency,
                        "created_at": created_at,
                    })
                })
                .collect();
            Json(json!({ "items": items, "count": items.len() })).into_response()
        }
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// GET /api/memorabilia/stats — counts for the health readout: active vs.
/// archived propositions, how many are disputed, active evidence chunks, and
/// the active count broken down by importance. Aggregate SQL, not a full
/// table materialization (the pane polls this while open).
pub async fn stats(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    let engine = match engine(&state, &identity).await {
        Ok(e) => e,
        Err(e) => return *e,
    };
    let pool = engine.db.pool();

    let result = async {
        let active: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM propositions WHERE status = 'active'")
                .fetch_one(pool)
                .await?;
        let archived: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM propositions WHERE status != 'active'",
        )
        .fetch_one(pool)
        .await?;
        let disputed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM propositions WHERE status = 'active' AND is_disputed = 1",
        )
        .fetch_one(pool)
        .await?;
        let chunks_active: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM chunks WHERE status = 'active'")
                .fetch_one(pool)
                .await?;
        let importance_rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT importance, COUNT(*) FROM propositions WHERE status = 'active' \
             GROUP BY importance",
        )
        .fetch_all(pool)
        .await?;
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chunks WHERE status = 'active' AND extraction_status = 'pending'",
        )
        .fetch_one(pool)
        .await?;
        let last_extracted_at: Option<String> = sqlx::query_scalar(
            "SELECT MAX(created_at) FROM audit_log WHERE event = 'extracted'",
        )
        .fetch_one(pool)
        .await?;
        let last_failure: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT created_at, detail FROM audit_log WHERE event = 'extract_failed' \
             ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        let extraction = json!({
            "pending": pending,
            "last_extracted_at": last_extracted_at,
            "last_failure_at": last_failure.as_ref().map(|f| f.0.clone()),
            "last_failure": last_failure.and_then(|f| f.1),
        });
        Ok::<_, sqlx::Error>((active, archived, disputed, chunks_active, importance_rows, extraction))
    }
    .await;

    match result {
        Ok((active, archived, disputed, chunks_active, importance_rows, extraction)) => {
            let by_importance: serde_json::Map<String, Value> = importance_rows
                .into_iter()
                .map(|(k, count)| (k, json!(count)))
                .collect();
            Json(json!({
                "active": active,
                "archived": archived,
                "disputed": disputed,
                "chunks_active": chunks_active,
                "by_importance": by_importance,
                "extraction": extraction,
            }))
            .into_response()
        }
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// GET /api/memorabilia/migration — how much of the store sits outside the
/// live embedding space (a store built under an earlier model), and an
/// estimate for moving it now. The first call with rows pending embeds a few
/// of them to measure the rate (about a second); later calls are cheap.
pub async fn migration_status(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    let engine = match engine(&state, &identity).await {
        Ok(e) => e,
        Err(e) => return *e,
    };
    match engine.migration_status(true).await {
        Ok(s) => Json(s).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// POST /api/memorabilia/migration — start moving the store into the live
/// space now, in the background (otherwise the overnight pass does it, a
/// batch at a time). `started` is false when a run is already going.
pub async fn start_migration(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    let engine = match engine(&state, &identity).await {
        Ok(e) => e,
        Err(e) => return *e,
    };
    let started = engine.start_migration();
    match engine.migration_status(false).await {
        Ok(s) => Json(json!({ "started": started, "status": s })).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// DELETE /api/memorabilia/items/{id} — the fact browser's delete action.
/// Goes through `Engine::forget_item` (permanent suppression + tombstone of
/// the item's supporting evidence, so a deleted fact can't be silently
/// relearned) rather than a raw row delete.
pub async fn delete_item(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    let engine = match engine(&state, &identity).await {
        Ok(e) => e,
        Err(e) => return *e,
    };
    let dropped = engine.forget_item(&id).await;
    Json(json!({ "id": id, "dropped": dropped })).into_response()
}

/// POST /api/memorabilia/recover — integrity-check the factual-memory DB and,
/// if corrupt, rebuild it in place (salvaging what still reads, leaving a
/// backup). Handled at the host level so it works even when the engine can't
/// currently open the corrupt file.
pub async fn recover(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    let report = state.memorabilia.recover(&identity.app_id).await;
    Json(report).into_response()
}

/// GET /api/memorabilia/sessions/{id}/pause — whether a session is paused
/// (incognito), so a client showing the toggle can read it back on resume
/// instead of assuming "not paused".
pub async fn get_paused(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    let engine = match engine(&state, &identity).await {
        Ok(e) => e,
        Err(e) => return *e,
    };
    match engine.is_paused(&id).await {
        Ok(paused) => Json(json!({ "session_id": id, "paused": paused })).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// PATCH /api/memorabilia/sessions/{id}/pause — set the incognito/pause flag
/// for one session. Kitty drives this together with the pathway pause from a
/// single chat-header control.
pub async fn set_paused(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    Json(req): Json<Value>,
) -> Response {
    let engine = match engine(&state, &identity).await {
        Ok(e) => e,
        Err(e) => return *e,
    };
    let paused = req.get("paused").and_then(|v| v.as_bool()).unwrap_or(true);
    match engine.set_paused(&id, paused).await {
        Ok(()) => Json(json!({ "session_id": id, "paused": paused })).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

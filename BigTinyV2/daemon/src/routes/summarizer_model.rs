//! `/api/apps/me/summarizer-model` — which model the calling app's chat
//! compaction and titles run on. See `crate::agent::summarizer_model`.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::json;

use crate::agent::summarizer_model::{self, SummarizerModel};
use crate::storage::apps::AppIdentity;

use super::AppState;

/// `GET` → `{summarizer_model | null, local_run | null}`: the choice (`null` =
/// `local`), and what the local summarizer last ran on (`crate::llama::Status`;
/// `null` until it has run).
pub async fn get(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    match summarizer_model::get_stored(&state.db, &identity.app_id).await {
        Ok(choice) => Json(json!({
            "summarizer_model": choice,
            "local_run": crate::llama::status(),
        }))
        .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response(),
    }
}

/// `PUT` `{kind: "local" | "chat" | "provider", provider_id?, model?}`.
pub async fn put(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Json(body): Json<SummarizerModel>,
) -> Response {
    match summarizer_model::set(&state.db, &identity.app_id, Some(&body)).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

/// `DELETE` → back to `local`.
pub async fn clear(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    match summarizer_model::set(&state.db, &identity.app_id, None).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response(),
    }
}

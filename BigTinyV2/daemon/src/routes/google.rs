//! `/api/google/...`: an app's own Google accounts (`crate::google`). No reply
//! carries a client secret or a token.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use kitty_google::scopes;
use serde::Deserialize;
use serde_json::{json, Value};

use super::AppState;
use crate::google::{sign_in, GoogleHub};
use crate::storage::apps::AppIdentity;
use crate::storage::google_accounts::{self, Row};

fn err(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": message.into()}))).into_response()
}

fn no_storage(e: crate::error::StorageError) -> Response {
    tracing::error!("Google accounts: {e}");
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "the Google accounts could not be read or saved",
    )
}

#[allow(clippy::result_large_err)]
fn hub(state: &AppState) -> Result<&Arc<GoogleHub>, Response> {
    state
        .agent
        .google()
        .ok_or_else(|| err(StatusCode::SERVICE_UNAVAILABLE, "Google is not available"))
}

fn view(r: &Row) -> Value {
    let granted = r.scopes();
    let services: Vec<Value> = r
        .services()
        .into_iter()
        .map(|s| {
            json!({
                "id": s.id(),
                "can_read": scopes::can_read(s, &granted),
                "can_write": scopes::can_write(s, &granted),
            })
        })
        .collect();
    json!({
        "id": r.id,
        "name": r.name,
        "email": r.email,
        "services": services,
        "can_write": r.can_write,
        "all_files": r.all_files,
        "needs_sign_in": r.needs_sign_in,
    })
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    match google_accounts::list(&state.db, &identity.app_id).await {
        Ok(rows) => {
            Json(json!({"accounts": rows.iter().map(view).collect::<Vec<_>>()})).into_response()
        }
        Err(e) => no_storage(e),
    }
}

#[derive(Deserialize)]
pub struct Rename {
    name: String,
}

/// `PUT /api/google/accounts/{id}`: the name only. The rest is set by signing
/// in.
pub async fn rename(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    Json(body): Json<Rename>,
) -> Response {
    let name: String = body.name.trim().chars().take(60).collect();
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "an account needs a name");
    }
    let hub = match hub(&state) {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Err(e) = sign_in::name_is_free(hub, &identity.app_id, &id, &name).await {
        return err(StatusCode::CONFLICT, e);
    }
    match google_accounts::rename(&state.db, &identity.app_id, &id, &name).await {
        Ok(true) => Json(json!({"ok": true})).into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, "no such account"),
        Err(e) => no_storage(e),
    }
}

/// Take Kitty's access back at Google, then forget the account. It is
/// forgotten even when Google cannot be reached: `revoked` says which.
pub async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    let hub = match hub(&state) {
        Ok(h) => h,
        Err(r) => return r,
    };
    match hub.remove(&identity.app_id, &id).await {
        Ok(Some(revoked)) => Json(json!({"revoked": revoked})).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "no such account"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// Ask every service of the account for a little, and say what is wrong.
pub async fn check(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    let hub = match hub(&state) {
        Ok(h) => h,
        Err(r) => return r,
    };
    match google_accounts::get(&state.db, &identity.app_id, &id).await {
        Ok(Some(row)) => {
            let problems: Vec<Value> = hub
                .check(&row)
                .await
                .into_iter()
                .filter_map(|(s, e)| e.map(|e| json!({"service": s.id(), "message": e})))
                .collect();
            Json(json!({"problems": problems})).into_response()
        }
        Ok(None) => err(StatusCode::NOT_FOUND, "no such account"),
        Err(e) => no_storage(e),
    }
}

pub async fn sign_in_start(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Json(body): Json<sign_in::Request>,
) -> Response {
    let hub = match hub(&state) {
        Ok(h) => h,
        Err(r) => return r,
    };
    match sign_in::start(hub, &identity.app_id, body).await {
        Ok(s) => Json(json!({"id": s.id, "url": s.url})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
pub struct Wait {
    #[serde(default)]
    wait_secs: u64,
}

pub async fn sign_in_state(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
    Query(q): Query<Wait>,
) -> Response {
    let hub = match hub(&state) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let wait = Duration::from_secs(q.wait_secs.min(25));
    match hub.sign_in_outcome(&identity.app_id, &id, wait).await {
        Some(outcome) => Json(json!(outcome)).into_response(),
        None => err(StatusCode::NOT_FOUND, "that sign-in was cancelled"),
    }
}

/// Stop the sign-in the app has going, if any.
pub async fn sign_in_cancel(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    if let Some(hub) = state.agent.google() {
        hub.cancel_sign_in(&identity.app_id);
    }
    Json(json!({"ok": true})).into_response()
}

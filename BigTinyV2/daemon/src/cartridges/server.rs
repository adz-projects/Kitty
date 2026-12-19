//! The cartridge routes (API 3, `BigTinyV2/API.md`).
//!
//! | Route | |
//! |---|---|
//! | `GET /api/cartridges` | what the app can run |
//! | `POST /api/cartridges` | register one of the app's own |
//! | `DELETE /api/cartridges/{id}` | remove one of the app's own |
//! | `POST /api/chat/{id}/cartridge` | start a run tied to the chat |
//! | `GET /api/chat/{id}/cartridge-runs` | the chat's runs, newest first |
//! | `GET /api/cartridge-runs/{run_id}` | a run's state |
//! | `POST /api/cartridge-runs/{run_id}/cancel` | Stop |

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::{json, Value};

use super::registry::{self, Entry, RegistryError};
use super::runner::{Runner, StartError, StartRequest};
use super::spec::Source;
use crate::routes::AppState;
use crate::storage::apps::AppIdentity;
use crate::storage::sessions;

fn err(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn runner(state: &AppState) -> Runner {
    Runner {
        pool: state.db.clone(),
        agent: state.agent.clone(),
        mcp: state.mcp.clone(),
        replay: state.replay.clone(),
    }
}

/// What a client needs to offer a cartridge: no prompt text.
fn summary(e: &Entry) -> Value {
    let c = &e.cartridge;
    json!({
        "id": c.id,
        "version": c.version,
        "name": c.name,
        "description": c.description,
        "builtin": e.builtin,
        "shadowed": e.shadowed,
        "command": {
            "name": c.command.name,
            "hint": c.command.hint,
            "input": c.command.input,
            "default_request": c.command.default_request,
        },
        "default_variant": c.default_variant,
        "variants": c.variants.iter().map(|v| json!({
            "id": v.id,
            "when": v.when,
            "triggers": v.triggers,
            "stages": v.stages.iter().map(|s| json!({
                "id": s.id,
                "tools": s.tools,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "output_file": c.output_file,
    })
}

/// `GET /api/cartridges`: the app's own, then the built-ins. A built-in an
/// app cartridge replaces is listed with `shadowed: true`.
pub async fn list(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
) -> Response {
    match registry::list_for_app(&state.db, &identity.app_id).await {
        Ok(entries) => Json(json!({
            "cartridges": entries.iter().map(summary).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST /api/cartridges` `{manifest, files}`: register (or replace) one of
/// the app's own. 422 lists every problem.
pub async fn register(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Json(source): Json<Source>,
) -> Response {
    match registry::register(&state.db, &identity.app_id, &source).await {
        Ok(c) => {
            let entry = Entry {
                cartridge: c,
                builtin: false,
                shadowed: false,
            };
            (StatusCode::CREATED, Json(summary(&entry))).into_response()
        }
        Err(RegistryError::Invalid(problems)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "invalid cartridge", "problems": problems})),
        )
            .into_response(),
        Err(e @ RegistryError::CommandTaken { .. }) => err(StatusCode::CONFLICT, e.to_string()),
        Err(RegistryError::Storage(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `DELETE /api/cartridges/{id}`: remove one of the app's own. A built-in is
/// not the app's and reads as absent.
pub async fn unregister(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(id): Path<String>,
) -> Response {
    match registry::unregister(&state.db, &identity.app_id, &id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(
            StatusCode::NOT_FOUND,
            format!("no cartridge {id} of this app"),
        ),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn owned(state: &AppState, chat: &str, identity: &AppIdentity) -> Option<Response> {
    match sessions::is_owned_by(&state.db, chat, &identity.app_id).await {
        Ok(true) => None,
        Ok(false) => Some(err(
            StatusCode::NOT_FOUND,
            format!("no such session: {chat}"),
        )),
        Err(e) => Some(err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

/// `POST /api/chat/{id}/cartridge` `{command, text, documents, variant?,
/// message?}`: start a run. 202 with the run's state; progress follows as
/// `cartridge_progress`.
pub async fn start(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(chat): Path<String>,
    Json(req): Json<StartRequest>,
) -> Response {
    if let Some(denied) = owned(&state, &chat, &identity).await {
        return denied;
    }
    started(runner(&state).start(&identity.app_id, &chat, req).await)
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct RerunRequest {
    #[serde(default)]
    pub variant: Option<String>,
}

/// `POST /api/cartridge-runs/{run_id}/rerun` `{variant?}`: run its request
/// again in its chat, with the same documents. Answers as `start`.
pub async fn rerun(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(run_id): Path<String>,
    body: Option<Json<RerunRequest>>,
) -> Response {
    let variant = body.and_then(|Json(b)| b.variant);
    started(
        runner(&state)
            .rerun(&identity.app_id, &run_id, variant)
            .await,
    )
}

fn started(result: Result<Value, StartError>) -> Response {
    match result {
        Ok(view) => (StatusCode::ACCEPTED, Json(view)).into_response(),
        Err(e) => {
            let status = match &e {
                StartError::UnknownCommand(_) | StartError::UnknownRun(_) => StatusCode::NOT_FOUND,
                StartError::UnknownVariant { .. } | StartError::NeedsDocument(_) => {
                    StatusCode::BAD_REQUEST
                }
                StartError::MissingTools { .. } | StartError::Busy(_) => StatusCode::CONFLICT,
                StartError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            let mut body = json!({"error": e.to_string()});
            if let StartError::MissingTools { missing, .. } = &e {
                body["missing_tools"] = json!(missing);
            }
            (status, Json(body)).into_response()
        }
    }
}

/// `GET /api/chat/{id}/cartridge-runs`: the chat's runs, newest first.
pub async fn list_for_chat(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(chat): Path<String>,
) -> Response {
    if let Some(denied) = owned(&state, &chat, &identity).await {
        return denied;
    }
    let runs = runner(&state).list_for_chat(&identity.app_id, &chat).await;
    Json(json!({ "runs": runs })).into_response()
}

/// `GET /api/cartridge-runs/{run_id}`.
pub async fn get(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(run_id): Path<String>,
) -> Response {
    match runner(&state).view(&identity.app_id, &run_id).await {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, format!("no such run: {run_id}")),
    }
}

/// `POST /api/cartridge-runs/{run_id}/cancel`: stop the running stage and end
/// the run. A run already over is returned as it is.
pub async fn cancel_for_chat(state: &Arc<AppState>, app_id: &str, chat: &str) {
    runner(state).cancel_for_chat(app_id, chat).await;
}

pub async fn cancel(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<AppIdentity>,
    Path(run_id): Path<String>,
) -> Response {
    match runner(&state).cancel(&identity.app_id, &run_id).await {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, format!("no such run: {run_id}")),
    }
}

//! Cartridge commands (`bigtiny::cartridges`): the command list for the
//! composer, and starting, rerunning, reading and stopping a chat's runs.
//! Progress arrives as `cartridge://progress`.

use serde_json::Value;
use tauri::AppHandle;

use crate::bigtiny::cartridges::{self, StartArgs};
use crate::bigtiny::client::ensure_client;

/// The commands the engine offers Kitty, without their prompts.
#[tauri::command]
pub async fn list_cartridges(app: AppHandle) -> Result<Value, String> {
    let client = ensure_client(&app)?;
    cartridges::list(&client).await.map_err(|e| {
        tracing::warn!("list_cartridges: {e}");
        "Could not read the engine's commands.".to_string()
    })
}

/// Start a run in `session_id`. Its attachments are read to text here.
#[tauri::command]
pub async fn start_cartridge(
    app: AppHandle,
    session_id: String,
    args: StartArgs,
) -> Result<Value, String> {
    let client = ensure_client(&app)?;
    cartridges::start(&client, &session_id, args).await
}

/// Run an earlier run again, as `variant` or as it ran.
#[tauri::command]
pub async fn rerun_cartridge(
    app: AppHandle,
    run_id: String,
    variant: Option<String>,
) -> Result<Value, String> {
    let client = ensure_client(&app)?;
    cartridges::rerun(&client, &run_id, variant).await
}

/// A chat's runs, newest first.
#[tauri::command]
pub async fn list_cartridge_runs(app: AppHandle, session_id: String) -> Result<Value, String> {
    let client = ensure_client(&app)?;
    cartridges::runs_for_chat(&client, &session_id)
        .await
        .map_err(|e| {
            tracing::warn!("list_cartridge_runs {session_id}: {e}");
            "Could not read this chat's runs.".to_string()
        })
}

/// Stop a run.
#[tauri::command]
pub async fn cancel_cartridge_run(app: AppHandle, run_id: String) -> Result<Value, String> {
    let client = ensure_client(&app)?;
    cartridges::cancel(&client, &run_id).await.map_err(|e| {
        tracing::warn!("cancel_cartridge_run {run_id}: {e}");
        "Could not stop the run.".to_string()
    })
}

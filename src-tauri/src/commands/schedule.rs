//! `/schedule` commands. Scheduling starts by sending a `/schedule` message
//! (`send_prompt`'s `schedule`); these serve its cards.

use chrono::Local;
use serde_json::Value;
use tauri::AppHandle;

use crate::bigtiny::schedule::{self, ChangeView, PlanView, Saved};

/// A proposed task, checked, as the card shows it.
#[tauri::command]
pub fn preview_schedule(args: Value) -> PlanView {
    schedule::plan_view(&args, Local::now(), |p| std::path::Path::new(p).is_dir())
}

/// Save the proposed task, on `provider_id`'s setup (none: the default when
/// it runs) and in `folder` when the user chose another on the card.
/// `run_now`: start a test run straight away too.
#[tauri::command]
pub async fn schedule_apply(
    app: AppHandle,
    session_id: String,
    action_id: String,
    provider_id: Option<String>,
    folder: Option<String>,
    run_now: Option<bool>,
) -> Result<Saved, String> {
    schedule::apply(
        &app,
        &session_id,
        &action_id,
        provider_id,
        folder,
        run_now.unwrap_or(false),
    )
    .await
}

/// A proposed change to an existing task, checked, as its card shows it.
#[tauri::command]
pub async fn preview_schedule_change(app: AppHandle, args: Value) -> Result<ChangeView, String> {
    schedule::preview_change(&app, &args).await
}

/// Make the proposed change. Returns what was done, in words.
#[tauri::command]
pub async fn schedule_change_apply(
    app: AppHandle,
    session_id: String,
    action_id: String,
) -> Result<String, String> {
    schedule::apply_change(&app, &session_id, &action_id).await
}

//! `/schedule` commands. Scheduling starts by sending a `/schedule` message
//! (`send_prompt`'s `schedule`); these serve its card.

use chrono::Local;
use serde_json::Value;
use tauri::AppHandle;

use crate::bigtiny::schedule::{self, PlanView, Saved};

/// A proposed task, checked, as the card shows it.
#[tauri::command]
pub fn preview_schedule(args: Value) -> PlanView {
    schedule::plan_view(&args, Local::now(), |p| std::path::Path::new(p).is_dir())
}

/// Save the proposed task, on `provider_id`'s setup (none: the default when
/// it runs) and in `folder` when the user chose another on the card.
#[tauri::command]
pub async fn schedule_apply(
    app: AppHandle,
    session_id: String,
    action_id: String,
    provider_id: Option<String>,
    folder: Option<String>,
) -> Result<Saved, String> {
    schedule::apply(&app, &session_id, &action_id, provider_id, folder).await
}

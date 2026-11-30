//! Schedule Android's `WorkManager` wake-up near the earliest enabled
//! scheduled task. Best-effort; failures are logged only.

use serde::Serialize;

use super::handle;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleWakeArgs<'a> {
    next_fire_epoch_ms: i64,
    task_name: Option<&'a str>,
}

/// Schedule (or cancel when `next_fire_epoch_ms` is `None`) the wake worker.
pub fn sync(next_fire_epoch_ms: Option<i64>, task_name: Option<&str>) {
    let Ok(h) = handle() else { return };
    if let Err(e) = h.run_mobile_plugin::<serde_json::Value>(
        "syncScheduleWake",
        ScheduleWakeArgs {
            next_fire_epoch_ms: next_fire_epoch_ms.unwrap_or(0),
            task_name,
        },
    ) {
        tracing::debug!("could not sync Android schedule wake: {e}");
    }
}

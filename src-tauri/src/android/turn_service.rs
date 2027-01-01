//! Bracket an agent turn with a `dataSync` foreground service, so the app
//! process (which on Android hosts the in-process BigTiny daemon, the loopback
//! HTTP hop, and every in-process MCP server) keeps running while Kitty is in
//! the background and the user switches to another app.
//!
//! No work happens here or in the Kotlin service — the turn runs on the daemon
//! future inside this same process. All this does is tell Android the process
//! is doing user-visible work, which is the difference between a turn finishing
//! while the user reads something else and it being frozen a few minutes after
//! they switch away.
//!
//! Modelled exactly on `download_service` — the difference is lifetime scope: a
//! turn's service is started when the SSE stream begins and stopped the moment
//! it ends (see the RAII guard in `bigtiny::stream`), rather than spanning a
//! multi-GB transfer.
//!
//! Its notification names the chat (`crate::working` words it) and has a Stop
//! button, which comes back here through a channel.
//!
//! Everything here is best-effort by design. A refused notification permission,
//! a `ForegroundServiceStartNotAllowedException`, an OEM stricter than the
//! platform — none of those should fail the turn. They only mean the turn is
//! back at the mercy of Doze, which is exactly where it was before this existed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::Serialize;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::AppHandle;

use super::handle;
use crate::working::{notice, Stop, Work};

/// Everything the service is up for, oldest first: turns, cartridge runs and
/// scheduled tasks. The service runs while there is anything in here.
static WORK: Mutex<Vec<Work>> = Mutex::new(Vec::new());

/// Keep the service up for `key` until [`release`]. `stop` is what its Stop
/// button ends; the chat's name arrives later, through [`name`].
pub fn hold(app: &AppHandle, key: &str, stop: Stop, title: Option<&str>) {
    listen_for_stop(app);
    {
        let mut work = lock();
        if work.iter().any(|w| w.key == key) {
            return;
        }
        work.push(Work {
            key: key.to_string(),
            stop,
            title: title.map(str::to_string),
        });
    }
    ask_for_notifications_once();
    show();
}

/// Say which chat `key` is working in. Nothing when it has finished already.
pub fn name(key: &str, title: &str) {
    {
        let mut work = lock();
        let Some(w) = work.iter_mut().find(|w| w.key == key) else {
            return;
        };
        w.title = Some(title.to_string());
    }
    show();
}

pub fn release(key: &str) {
    {
        let mut work = lock();
        let before = work.len();
        work.retain(|w| w.key != key);
        // `reset_all` may have cleared it already.
        if work.len() == before {
            return;
        }
    }
    show();
}

/// Forget everything (the embedded engine restarted, and its work with it).
pub fn reset_all() {
    if std::mem::take(&mut *lock()).is_empty() {
        return;
    }
    show();
}

fn lock() -> std::sync::MutexGuard<'static, Vec<Work>> {
    WORK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bring the service and its notification in line with [`WORK`]. One caller at
/// a time, each reading the list anew, so the last word is always the current
/// state however two turns overlap.
fn show() {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let now = notice(&lock());
    let Ok(h) = handle() else { return };
    let done = match now {
        Some(n) => h.run_mobile_plugin::<serde_json::Value>("startTurnNotice", n),
        None => h.run_mobile_plugin::<serde_json::Value>("stopTurnNotice", ()),
    };
    if let Err(e) = done {
        tracing::debug!("the turn foreground service did not change: {e}");
    }
}

#[derive(Serialize)]
struct StopHandler {
    handler: Channel,
}

/// Hear the notification's Stop button. Once per process: the Kotlin side
/// keeps the channel across activities.
fn listen_for_stop(app: &AppHandle) {
    static LISTENING: AtomicBool = AtomicBool::new(false);
    if LISTENING.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    let handler = Channel::new(move |_: InvokeResponseBody| {
        // Called on Android's main thread, which must not wait for anything.
        let app = app.clone();
        tauri::async_runtime::spawn(async move { stop_everything(&app).await });
        Ok(())
    });
    let sent = handle().and_then(|h| {
        h.run_mobile_plugin::<serde_json::Value>("setStopHandler", StopHandler { handler })
            .map_err(|e| e.to_string())
    });
    if let Err(e) = sent {
        LISTENING.store(false, Ordering::SeqCst);
        tracing::debug!("the notification's Stop button is not connected: {e}");
    }
}

/// Stop what is running, the way the chat's own Stop button does. Each piece
/// of work releases its hold as it ends, which is what takes the notification
/// down.
async fn stop_everything(app: &AppHandle) {
    let work: Vec<Stop> = lock().iter().map(|w| w.stop.clone()).collect();
    for stop in work {
        let stopped = match &stop {
            Stop::Chat(id) => crate::bigtiny::stream::cancel(app, id).await,
            Stop::GoogleSignIn => crate::commands::google_cancel_sign_in(app.clone()).await,
            Stop::Run(id) => match crate::bigtiny::client::ensure_client(app) {
                Ok(client) => crate::bigtiny::cartridges::cancel(&client, id)
                    .await
                    .map(|_| ()),
                Err(e) => Err(e),
            },
        };
        if let Err(e) = stopped {
            tracing::warn!("could not stop from the notification: {e}");
        }
    }
    // Still going: put the notice back as it was. Nothing (left) to stop: the
    // service was only up to wake a scheduled task, so it goes.
    show();
}

/// Ask for POST_NOTIFICATIONS the first time a turn starts. Until now it was
/// only ever asked before a model download, so someone who never downloaded
/// one never saw a notification — including an approval a turn is waiting
/// on. The first turn is the moment it becomes useful (a turn can pause for
/// approval while the user is elsewhere). On its own thread, because the
/// request blocks until the user answers, and the turn must not wait for that.
fn ask_for_notifications_once() {
    static ASKED: AtomicBool = AtomicBool::new(false);
    if ASKED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        super::download_service::request_notification_permission();
    });
}

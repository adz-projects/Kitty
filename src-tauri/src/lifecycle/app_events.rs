//! Kitty's one listener on the daemon's per-app event stream
//! (`GET /api/apps/me/events`).
//!
//! A chat's own send stream only reaches the window that started the turn,
//! and only while it is open. Things that happen outside that - an approval
//! for a chat no window is showing, a scheduled run nobody is watching -
//! arrive here instead, once, for every session Kitty owns. Started after the
//! first attach and kept running for the life of the app: it reconnects with
//! backoff, re-attaching to whichever daemon `bigtiny::client` currently
//! points at, and after every (re)connect it collects any approval that
//! paused while it was not listening.
//!
//! The daemon sends a keepalive comment every 15s, so a stream that goes
//! quiet for [`SILENCE_LIMIT`] is treated as dead and reconnected.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use bigtiny2_client::sse::{drain_complete_frames, parse_frame};
use bigtiny2_protocol::{SSEEvent, SSEEventType};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::approvals::{self, Decision, PendingApproval};
use crate::state::AppState;

/// Three missed keepalives.
const SILENCE_LIMIT: Duration = Duration::from_secs(45);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Start the listener, once per process. Safe to call on every attach.
pub fn ensure_running(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.app_events_started.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            match listen_once(&app).await {
                Ok(()) => backoff = Duration::from_secs(1),
                Err(e) => tracing::debug!("app event stream: {e}"),
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    });
}

/// One connection, until it ends or goes silent. `Ok` when it was connected
/// at all, so the next attempt starts from the short backoff.
async fn listen_once(app: &AppHandle) -> Result<(), String> {
    let client = crate::bigtiny::client::ensure_client(app)?;
    let resp = client
        .request_stream(reqwest::Method::GET, "/api/apps/me/events")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("the engine answered {}", resp.status()));
    }
    // Re-apply approval policy on reconnect (in case the daemon restarted),
    // without blocking the stream loop.
    {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            apply_approval_policy(&app).await;
        });
    }
    // Anything that paused while nobody was listening.
    recover_pending(app).await;

    let mut bytes = resp.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    let mut scan_from = 0usize;
    loop {
        let chunk = match tokio::time::timeout(SILENCE_LIMIT, bytes.next()).await {
            Err(_) => return Err("no keepalive; reconnecting".into()),
            Ok(None) => return Ok(()),
            Ok(Some(Err(e))) => return Err(e.to_string()),
            Ok(Some(Ok(chunk))) => chunk,
        };
        buffer.extend_from_slice(&chunk);
        for frame in drain_complete_frames(&mut buffer, &mut scan_from) {
            // The engine says `: lagged N` when this listener fell behind and
            // events were dropped. Approvals among them would stay invisible,
            // so collect whatever is pending again.
            if frame.trim_start().starts_with(": lagged") {
                tracing::warn!(
                    "app event stream lagged ({}); re-syncing approvals",
                    frame.trim()
                );
                let app = app.clone();
                tauri::async_runtime::spawn(async move { recover_pending(&app).await });
                continue;
            }
            if let Some(frame) = parse_frame(&frame) {
                handle(app, frame.event);
            }
        }
    }
}

fn handle(app: &AppHandle, event: SSEEvent) {
    match event.event_type {
        SSEEventType::HitlPause => {
            let (Some(action_id), Some(session_id)) = (event.action_id, event.session_id) else {
                return;
            };
            // Each pause is answered on its own task: tools a step runs
            // concurrently are approved concurrently, and a slow lookup for
            // one never holds up the stream (which is what lets it lag).
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                on_pause(
                    &app,
                    action_id,
                    session_id,
                    event.tool_name.unwrap_or_default(),
                    event.tool_args.unwrap_or(Value::Null),
                    Asked {
                        escalated: event.escalated,
                        by_level: event.access.is_some(),
                        reason: event.reason.or(event.content),
                        card: event.card,
                    },
                )
                .await;
            });
        }
        SSEEventType::ScheduleRun => schedule_run(app, &event),
        // A cartridge run moved on: its stage, step, tools and live text.
        SSEEventType::CartridgeProgress => {
            track_cartridge_foreground(app, &event);
            let _ = app.emit(
                "cartridge://progress",
                json!({
                    "run_id": event.run_id,
                    "session_id": event.session_id,
                    "status": event.content,
                    "run": event.run,
                }),
            );
        }
        // A chat's derived title, which lands after its turn stream closed.
        SSEEventType::SessionTitle => {
            let (Some(session_id), Some(title)) = (event.session_id, event.content) else {
                return;
            };
            app.state::<AppState>()
                .bigtiny_titled_sessions
                .lock()
                .unwrap()
                .insert(session_id.clone());
            #[cfg(target_os = "android")]
            {
                crate::android::turn_service::name(&format!("turn:{session_id}"), &title);
                crate::notifications::name_reply_notice(&session_id, &title);
            }
            let _ = app.emit(
                "chat://session-title",
                json!({ "session_id": session_id, "title": title }),
            );
        }
        SSEEventType::HitlResolved => {
            let Some(action_id) = event.action_id else {
                return;
            };
            let timed_out = event.error_type.as_deref() == Some("approval_timeout");
            resolved(app, &action_id, event.session_id.as_deref(), timed_out);
        }
        _ => {}
    }
}

/// A scheduled run started or ended. The settings list refreshes either way;
/// a run that failed, or had to skip tools nobody approved in time, is
/// worth a notification (decision: failures only), opening the run's chat.
fn schedule_run(app: &AppHandle, event: &SSEEvent) {
    track_schedule_foreground(app, event);
    let _ = app.emit("scheduled_tasks://changed", ());
    let name = event.tool_name.as_deref().unwrap_or("A scheduled task");
    let (title, body) = match event.content.as_deref() {
        Some("failed") => (
            format!("{name} failed"),
            event
                .error_message
                .clone()
                .unwrap_or_else(|| "The scheduled run did not finish.".to_string()),
        ),
        Some("denied_by_timeout") => (
            format!("{name} skipped some steps"),
            "It needed an approval nobody gave in time, so those tool calls were skipped."
                .to_string(),
        ),
        _ => return,
    };
    crate::notifications::notify_if_hidden(
        app,
        crate::notifications::Event::TaskFailed,
        &title,
        &body,
        event.session_id.as_deref(),
    );
}

/// Hand the engine Kitty's own rule for calls safe to approve unattended
/// (`PUT /api/apps/me/approval-policy`): inside the chat's folders, not a
/// security-sensitive command, not flagged by the decision model's shell
/// screen. The engine then approves those itself, and they never pause or
/// cost a round trip through Kitty. Anything else still pauses and arrives
/// here. Best-effort: an engine without the route keeps pausing every call,
/// which [`on_pause`] handles as before.
pub(crate) async fn apply_approval_policy(app: &AppHandle) {
    let Ok(client) = crate::bigtiny::client::ensure_client(app) else {
        return;
    };
    let body = json!({
        "auto_allow": true,
        "shell_sensitive_pattern": approvals::SECURITY_SENSITIVE_PATTERN,
        // Where reads may look is each provider's to say (`config.access`).
        "shell_read_scope": "chat",
        // The folders nothing reaches without asking (the engine's own are
        // added there).
        "protected_paths": approvals::kitty_protected_paths(),
    });
    if let Err(e) = client.put_json("/api/apps/me/approval-policy", &body).await {
        tracing::warn!("approval policy not applied (engine may be restarting or older): {e}");
    }
}

/// Every approval the daemon holds for Kitty, run through [`on_pause`] as if
/// it had just arrived. Already-known ones are skipped there.
pub(crate) async fn recover_pending(app: &AppHandle) {
    let Ok(client) = crate::bigtiny::client::ensure_client(app) else {
        return;
    };
    let Ok(listing) = client.get_json("/api/apps/me/pending").await else {
        return;
    };
    let items = listing
        .get("pending")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();
    for item in items {
        let text = |key: &str| item.get(key).and_then(|v| v.as_str()).map(str::to_string);
        if let (Some(action_id), Some(session_id)) = (text("action_id"), text("session_id")) {
            let escalated = item
                .get("escalated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reason = text("reason");
            on_pause(
                app,
                action_id,
                session_id,
                text("tool_name").unwrap_or_default(),
                item.get("tool_args").cloned().unwrap_or(Value::Null),
                Asked {
                    escalated,
                    by_level: text("access").is_some(),
                    reason,
                    card: item.get("card").filter(|c| !c.is_null()).cloned(),
                },
            )
            .await;
        }
    }
}

/// Why the engine paused.
struct Asked {
    /// For a containment or safety reason: the answer covers this call only.
    escalated: bool,
    /// Because the provider's permissions say to ask (`config.access`).
    by_level: bool,
    reason: Option<String>,
    /// What to show instead of the arguments.
    card: Option<Value>,
}

/// Answer an approval request if it is safe to, otherwise put it in front of
/// a person.
async fn on_pause(
    app: &AppHandle,
    action_id: String,
    session_id: String,
    tool_name: String,
    tool_args: Value,
    Asked {
        escalated,
        by_level,
        reason,
        card,
    }: Asked,
) {
    if app
        .state::<AppState>()
        .pending_approvals
        .lock()
        .unwrap()
        .contains_key(&action_id)
    {
        return;
    }
    // Pauses are handled concurrently, and a re-sync can deliver one that is
    // already being handled: only one task may answer it.
    let Some(_handling) = Handling::claim(&action_id) else {
        return;
    };
    // Only Kitty's own judgement needs the chat's folders.
    let judged = !(approvals::is_always_ask(&tool_name) || escalated || by_level);
    let session = session_view(app, &session_id, judged).await;
    // A call that is itself a question for the user (a proposed task) is
    // never answered by Kitty, however safe its arguments look.
    let mut shell_needs_person = false;
    let mut decision = if approvals::is_always_ask(&tool_name) {
        Decision::Prompt {
            warning: String::new(),
        }
    } else if escalated || by_level {
        // The engine escalated this pause for a concrete containment, scope, or
        // safety reason, or the user set this provider to ask: never
        // auto-approve it and never re-run the screen.
        shell_needs_person = escalated;
        Decision::Prompt {
            warning: reason.unwrap_or_else(|| {
                format!("The engine asked for your say-so before running {tool_name}.")
            }),
        }
    } else if tool_name == crate::bigtiny::ssh::INSPECT_TOOL {
        // `/ssh`'s look-around: Kitty runs a read-only command itself and
        // answers the call; anything else is the user's to run or deny.
        match crate::bigtiny::ssh::on_inspect_pause(app, &session_id, &action_id, &tool_args)
            .await
        {
            None => return,
            Some(warning) => Decision::Prompt { warning },
        }
    } else if approvals::SHELL_TOOLS.contains(&tool_name.as_str()) {
        let (d, needs_person) = approvals::decide_shell(
            &tool_args,
            session.grants.as_ref(),
            false,
            &approvals::kitty_protected_paths(),
        );
        shell_needs_person = needs_person;
        d
    } else {
        approvals::decide(&tool_args, session.dirs.as_deref())
    };
    let can_always_allow = !escalated
        && !shell_needs_person
        && approvals::can_always_allow_call(&tool_name, &tool_args);
    // A shell command Kitty would allow on its own gets a second opinion from
    // the decision model, when there is one. Escalation only: skip when the
    // engine already paused/escalated it, or when shell-policy already proved
    // it is a single allowlisted read command inside scope.
    if decision == Decision::Allow && !escalated {
        let safe_read = approvals::SHELL_TOOLS.contains(&tool_name.as_str())
            && session.grants.as_ref().is_some_and(|grants| {
                let j = approvals::judge_shell(
                    &tool_args,
                    grants,
                    false,
                    &approvals::kitty_protected_paths(),
                );
                j.kind == shell_policy::Kind::Read && !j.needs_person()
            });
        if !safe_read {
            if let Some(command) = tool_args.get("command").and_then(|c| c.as_str()) {
                if let Some(warning) = screen_shell_command(app, command).await {
                    decision = Decision::Prompt { warning };
                }
            }
        }
    }
    let warning = match decision {
        Decision::Allow => {
            match approve(app, &session_id, &action_id, "allow", None, None).await {
                Ok(()) => return,
                // Could not answer it: a person will have to.
                Err(e) => Some(format!("Kitty could not approve this automatically: {e}")),
            }
        }
        Decision::Prompt { warning } => (!warning.is_empty()).then_some(warning),
    };

    let mut always_scope = approvals::always_scope(&tool_name, &tool_args);
    if tool_name.starts_with("google_") {
        // Saved per service and account (`/approve` in the engine), which the
        // card's reason names.
        let looks = card.is_none();
        always_scope.label = if looks {
            "looking there"
        } else {
            "private changes there"
        }
        .into();
    }
    let pending = PendingApproval {
        always_scope,
        can_always_allow,
        action_id: action_id.clone(),
        session_id: session_id.clone(),
        tool_name: tool_name.clone(),
        tool_args: tool_args.clone(),
        warning,
        scheduled: session.scheduled,
        card,
    };
    app.state::<AppState>()
        .pending_approvals
        .lock()
        .unwrap()
        .insert(action_id.clone(), pending.clone());
    crate::notifications::refresh_tray(app);
    let _ = app.emit("approval://needed", &pending);
    bring_to_attention(app, &pending);
}

/// The decision model's shell screen (`/api/apps/me/decider/screen-command`):
/// the warning to show when it flags `command`, else `None`. Any failure is
/// `None` -- the screen can add a prompt, never remove one.
async fn screen_shell_command(app: &AppHandle, command: &str) -> Option<String> {
    let client = crate::bigtiny::client::ensure_client(app).ok()?;
    let verdict = client
        .post_json(
            "/api/apps/me/decider/screen-command",
            &json!({ "command": command }),
        )
        .await
        .ok()?;
    if verdict.get("flagged").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let risk = verdict.get("risk").and_then(Value::as_f64).unwrap_or(0.0);
    Some(format!(
        "The decision model rates \"{command}\" as possibly risky ({:.0}%): it could delete or \
         overwrite files, change settings, install software, send data out, or expose \
         credentials.",
        risk * 100.0
    ))
}

/// Somebody has to see this: a notification if they are elsewhere, and on
/// desktop, when no Kitty window is showing at all, the overlay (where the
/// approval dialog appears) - decision #7.
fn bring_to_attention(app: &AppHandle, pending: &PendingApproval) {
    #[cfg(desktop)]
    if crate::overlay_runs::reveal_for_hitl(app, pending) {
        return;
    }
    let title = if pending.scheduled {
        "A scheduled task needs your approval"
    } else {
        "Approval needed"
    };
    let body = match &pending.card {
        Some(card) => card_body(card),
        None => format_approval_body(&pending.tool_name, &pending.tool_args),
    };
    crate::notifications::notify_approval_if_hidden(
        app,
        title,
        &body,
        &pending.session_id,
        // What a card holds has to be read before it is answered, and the
        // notification does not say it.
        pending.card.is_none().then_some(pending.action_id.as_str()),
    );
    // Only a notification with buttons can be answered from there.
    #[cfg(target_os = "android")]
    if pending.card.is_none() {
        ensure_approval_action_watcher(app);
    }
    #[cfg(desktop)]
    if !crate::windows::any_kitty_window_visible(app) {
        let app2 = app.clone();
        let sid = pending.session_id.clone();
        tauri::async_runtime::spawn(async move {
            crate::windows::focus_or_open_session(&app2, &sid).await;
        });
    }
}

/// What a question about Google is about, without what is in the email or the
/// file: a notification can be read over a shoulder.
fn card_body(card: &Value) -> String {
    let text = |key: &str| card[key].as_str().unwrap_or_default().trim().to_string();
    format!("A model wants to {}\n{}", text("title"), text("place"))
}

fn format_approval_body(tool_name: &str, tool_args: &Value) -> String {
    let detail = tool_args
        .as_object()
        .and_then(|map| {
            ["command", "path", "url", "query"]
                .iter()
                .find_map(|k| map.get(*k).and_then(Value::as_str).map(str::trim))
                .filter(|s| !s.is_empty())
        })
        .map(|s| {
            let trimmed: String = s.chars().take(140).collect();
            if s.chars().count() > 140 {
                format!("{trimmed}…")
            } else {
                trimmed
            }
        });
    match detail {
        Some(d) => format!("Kitty wants to run {tool_name}\n{d}"),
        None => format!("Kitty wants to run {tool_name}"),
    }
}

fn active_cartridge_set() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn active_schedule_set() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn is_terminal_cartridge_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "done" | "failed" | "cancelled" | "interrupted"
    )
}

fn is_terminal_schedule_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed"
            | "failed"
            | "denied_by_timeout"
            | "completed_with_denied_tools"
            | "cancelled"
            | "canceled"
    )
}

/// Keeps Android's foreground service up while a cartridge run is going: a
/// deep research run outlasts any single turn.
#[cfg_attr(not(target_os = "android"), allow(unused_variables))]
fn track_cartridge_foreground(app: &AppHandle, event: &SSEEvent) {
    let (Some(id), Some(status)) = (event.run_id.as_deref(), event.content.as_deref()) else {
        return;
    };
    if id.is_empty() {
        return;
    }
    let mut set = active_cartridge_set().lock().unwrap();
    if is_terminal_cartridge_status(status) {
        if set.remove(id) {
            #[cfg(target_os = "android")]
            crate::android::turn_service::release(&format!("run:{id}"));
        }
    } else if set.insert(id.to_string()) {
        #[cfg(target_os = "android")]
        {
            use crate::android::turn_service;
            let key = format!("run:{id}");
            turn_service::hold(app, &key, crate::working::Stop::Run(id.to_string()), None);
            if let Some(chat) = event.session_id.clone() {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Some(title) = crate::bigtiny::sessions::name_of(&app, &chat).await {
                        turn_service::name(&key, &title);
                    }
                });
            }
        }
    }
}

#[cfg_attr(not(target_os = "android"), allow(unused_variables))]
fn track_schedule_foreground(app: &AppHandle, event: &SSEEvent) {
    let (Some(key), Some(status)) = (event.session_id.as_deref(), event.content.as_deref()) else {
        return;
    };
    if key.is_empty() {
        return;
    }
    let mut set = active_schedule_set().lock().unwrap();
    if is_terminal_schedule_status(status) {
        if set.remove(key) {
            #[cfg(target_os = "android")]
            crate::android::turn_service::release(&format!("schedule:{key}"));
        }
    } else if matches!(status.trim().to_ascii_lowercase().as_str(), "running" | "started")
        && set.insert(key.to_string())
    {
        #[cfg(target_os = "android")]
        crate::android::turn_service::hold(
            app,
            &format!("schedule:{key}"),
            crate::working::Stop::Chat(key.to_string()),
            event.tool_name.as_deref(),
        );
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn clear_background_guards() {
    active_cartridge_set().lock().unwrap().clear();
    active_schedule_set().lock().unwrap().clear();
    #[cfg(target_os = "android")]
    crate::android::turn_service::reset_all();
}

#[cfg(target_os = "android")]
fn ensure_approval_action_watcher(app: &AppHandle) {
    use std::sync::atomic::AtomicBool;
    static WATCHING: AtomicBool = AtomicBool::new(false);
    if WATCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let decisions = tokio::task::spawn_blocking(
                crate::android::notify::take_pending_approval_decisions,
            )
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
            for d in decisions {
                if let Err(e) =
                    crate::bigtiny::stream::answer_approval(&app, &d.action_id, &d.decision, None)
                        .await
                {
                    tracing::debug!(
                        action_id = %d.action_id,
                        "notification approval action ignored: {e}"
                    );
                }
            }
            // A card is never answered from its notification.
            let none_left = || {
                app.state::<AppState>()
                    .pending_approvals
                    .lock()
                    .unwrap()
                    .values()
                    .all(|p| p.card.is_some())
            };
            if none_left() {
                WATCHING.store(false, Ordering::SeqCst);
                if none_left() || WATCHING.swap(true, Ordering::SeqCst) {
                    break;
                }
            }
        }
    });
}

/// An approval was answered (anywhere) or ran out of time.
fn resolved(app: &AppHandle, action_id: &str, session_id: Option<&str>, timed_out: bool) {
    app.state::<AppState>()
        .pending_approvals
        .lock()
        .unwrap()
        .remove(action_id);
    crate::notifications::refresh_tray(app);
    let _ = app.emit(
        "approval://resolved",
        json!({ "action_id": action_id, "session_id": session_id, "timed_out": timed_out }),
    );
}

/// Action ids some task is answering right now.
fn handling_set() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Holds an action id in [`handling_set`] for as long as it lives.
struct Handling(String);

impl Handling {
    fn claim(action_id: &str) -> Option<Self> {
        handling_set()
            .lock()
            .unwrap()
            .insert(action_id.to_string())
            .then(|| Self(action_id.to_string()))
    }
}

impl Drop for Handling {
    fn drop(&mut self) {
        handling_set().lock().unwrap().remove(&self.0);
    }
}

/// Whether a session belongs to a scheduled run. Fixed when the session is
/// created, so it is looked up once per session and remembered.
fn scheduled_cache() -> &'static Mutex<HashMap<String, bool>> {
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// What the approval policy needs to know about a session.
struct SessionView {
    /// Everything it may touch: its folders and attached files. `None` when
    /// they were not asked for or could not be read, which makes any
    /// path-naming call ask.
    dirs: Option<Vec<String>>,
    /// The same, as the engine sent it (with the chat's own tool folders),
    /// for judging a shell command.
    grants: Option<Value>,
    /// A scheduled run's session.
    scheduled: bool,
}

async fn session_view(app: &AppHandle, session_id: &str, with_folders: bool) -> SessionView {
    // The folders are read fresh every time (a grant can be revoked between
    // two calls); whether the chat is a scheduled run's never changes.
    let known = scheduled_cache().lock().unwrap().get(session_id).copied();
    let scheduled_lookup = async {
        if let Some(s) = known {
            return s;
        }
        let Ok(client) = crate::bigtiny::client::ensure_client(app) else {
            return false;
        };
        let meta = crate::bigtiny::sessions::metadata(&client, session_id).await;
        if meta.is_null() {
            return false;
        }
        let s = meta.get("schedule_id").is_some_and(|v| !v.is_null());
        let mut cache = scheduled_cache().lock().unwrap();
        if cache.len() >= 1024 {
            cache.clear();
        }
        cache.insert(session_id.to_string(), s);
        s
    };
    let folders = async {
        match with_folders {
            true => Some(crate::bigtiny::sessions::allowed_dirs(app, session_id).await),
            false => None,
        }
    };
    let (dirs, scheduled) = tokio::join!(folders, scheduled_lookup);
    let grants = match dirs {
        None => None,
        Some(Ok(v)) => Some(v),
        Some(Err(e)) => {
            tracing::warn!("could not read {session_id}'s folders for an approval: {e}");
            None
        }
    };
    SessionView {
        dirs: grants.as_ref().map(grant_dirs),
        grants,
        scheduled,
    }
}

/// `GET /api/chat/{id}/allowed_dirs` flattened: chat folder, working folder,
/// every folder it has worked in, and every attached file.
fn grant_dirs(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = ["chat_dir", "cwd"]
        .iter()
        .filter_map(|k| v.get(*k).and_then(|d| d.as_str()).map(str::to_string))
        .collect();
    for key in ["working_dirs", "attached_paths"] {
        if let Some(list) = v.get(key).and_then(|l| l.as_array()) {
            out.extend(list.iter().filter_map(|d| d.as_str()).map(str::to_string));
        }
    }
    out
}

/// `POST /api/chat/{id}/approve`.
pub(crate) async fn approve(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
    decision: &str,
    args_pattern: Option<&str>,
    message: Option<&str>,
) -> Result<(), String> {
    let client = crate::bigtiny::client::ensure_client(app)?;
    let mut body = json!({ "action_id": action_id, "decision": decision });
    if let Some(pattern) = args_pattern {
        body["args_pattern"] = Value::String(pattern.to_string());
    }
    if let Some(message) = message.map(str::trim).filter(|m| !m.is_empty()) {
        body["message"] = Value::String(message.to_string());
    }
    client
        .post_json(&format!("/api/chat/{session_id}/approve"), &body)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_are_flattened_in_full() {
        let v = json!({
            "chat_dir": "C:/chats/c1",
            "cwd": "D:/proj",
            "working_dirs": ["D:/old"],
            "attached_paths": ["E:/a.pdf"],
        });
        assert_eq!(
            grant_dirs(&v),
            ["C:/chats/c1", "D:/proj", "D:/old", "E:/a.pdf"]
        );
        assert!(grant_dirs(&json!({})).is_empty());
    }
}

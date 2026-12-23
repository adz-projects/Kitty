//! Managed application state: window-agnostic runtime data shared across commands.
//!
//! Holds the loaded config plus the process/health machinery (the BigTiny
//! daemon handle, generated secret/port, current stack status).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::lifecycle::embedding::EmbeddingModelStatus;

/// A physical-pixel screen rectangle `(x, y, width, height)`, shared by the
/// screenshot preview + selection plumbing — keeps the long tuple out of the
/// `AppState` field and command-signature types.
pub type ScreenshotRegion = (i32, i32, i32, i32);

/// A child process we may or may not own. We only kill processes we spawned.
#[derive(Default)]
pub struct ManagedProcess {
    pub child: Option<std::process::Child>,
    /// True when we spawned it and must clean it up on exit.
    pub owned: bool,
}

impl ManagedProcess {
    /// Kill + reap the child, but only if we own it (never touch pre-existing
    /// user/service processes).
    pub fn kill_if_owned(&mut self) {
        if self.owned {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

/// Machine-readable stack status driving the "Fix this" UI (CLAUDE.md rule 6).
///
/// Only the engine itself. A missing local model is not a stack failure (the
/// memory engines are simply off without one, and chat never needs one), and
/// a provider problem belongs to the chat on that provider, not to the whole
/// app - so neither is a state here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StackStatus {
    /// Startup, before the first health probe resolves.
    #[default]
    Starting,
    Ok,
    BackendDown,
}

/// Transient one-time startup progress, kept separate from `StackStatus`
/// (which is a steady-state health readout re-derived every 5s and can't
/// represent "spawning" — see `lifecycle::start_stack`). Set imperatively
/// during `start_stack` and never touched by the health loop. `Ready` once
/// the app has finished its one-time startup sequence, and thereafter has no
/// further bearing on chat availability (that's `StackStatus`'s job).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StartupPhase {
    #[default]
    SpawningBackend,
    Ready,
}

/// Root managed state, registered via `app.manage(AppState::new(..))`.
pub struct AppState {
    /// App configuration (persisted to `%APPDATA%/Kitty/config.json`).
    pub config: Mutex<Config>,
    /// One-time corrupt-config recovery marker: `Some(backup_path)` when a
    /// `config.json` failed to parse at startup and was backed up to
    /// `config.json.corrupt-<timestamp>` before the app fell back to
    /// defaults. The frontend reads it once via
    /// `get_config_recovery_notice` to show that saved settings were reset.
    pub config_recovered: Mutex<Option<String>>,
    /// Last computed stack status, so the health loop only emits on change.
    pub stack_status: Mutex<StackStatus>,
    /// Asks the health loop to look at the engine now instead of at its next
    /// 5-second tick (`lifecycle::health`): signalled once one is attached.
    pub health_check_now: tokio::sync::Notify,
    /// Why the engine could not be reached the last time Kitty tried to start
    /// or attach to it, for `stack://status`'s `detail`. Cleared on success.
    pub startup_error: Mutex<Option<String>>,
    /// Model downloads in progress, by download id
    /// (`commands::models::download_model`).
    pub downloads: Mutex<HashMap<String, crate::commands::ActiveDownload>>,
    /// Global hotkeys that could not be registered, e.g. Alt+Space already
    /// taken by PowerToys (#58). Cleared on a successful registration.
    pub hotkey_failures: Mutex<Vec<String>>,
    /// Where the memory engines stand (see `lifecycle::memory`).
    pub memory_status: Mutex<crate::lifecycle::memory::MemoryStatus>,
    /// The model-on-disk state `lifecycle::memory` last restarted the engine
    /// for, so a model that will not load is not restarted for forever.
    pub memory_restart_for: Mutex<Option<bool>>,
    /// Set while Kitty is restarting or re-attaching to the engine, so the
    /// health loop does not start a second attach alongside it.
    pub restart_in_progress: AtomicBool,
    /// Whether a load-time engine setting changed since the daemon spawned,
    /// and whether applying it is waiting on an in-flight generation
    /// (docs/ANDROID.md §6.4). See `lifecycle::engine_restart`.
    pub engine_restart: Mutex<crate::lifecycle::engine_restart::EngineRestartState>,
    /// One-time startup progress (see `StartupPhase`); set by `start_stack`,
    /// read by `get_startup_phase` for late-attaching windows.
    pub startup_phase: Mutex<StartupPhase>,
    /// The active session (raw `SessionInfo` JSON) handed from overlay to the
    /// full window on "Expand" so both bind the same session.
    pub active_session: Mutex<Option<Value>>,
    /// Pending `route://goto` target per hub window label — the payload a hub
    /// reads once at mount (`get_route_target`) when it was created by the
    /// same call that routed it, and so wasn't listening for the event yet.
    ///
    /// Keyed by label rather than global because D21 allows several hubs at
    /// once and each has its own route; a single shared target would make
    /// "open Settings" send every open window there. Replaces the old
    /// `settings_target` + `wizard_mode` pair, which were per-*window-kind*
    /// back when Settings and the wizard were windows of their own.
    pub route_targets: Mutex<HashMap<String, Value>>,
    /// Readiness of the embedding GGUF the in-process pathway engine uses —
    /// `Downloading`/`Missing` degrades gracefully to the engine's hashing
    /// fallback, not an outage. See `EmbeddingModelStatus`.
    pub adaptive_pathway_embedding_status: Mutex<EmbeddingModelStatus>,
    /// The BigTiny daemon child we spawn, plus its port + secret (sent as
    /// `X-API-Key`).
    pub bigtiny: Mutex<DaemonHandle>,
    /// Minimal-overlay background runs waiting for first visible output, HITL,
    /// or completion before opening a new full Kitty window (`overlay_runs`).
    pub overlay_runs: Mutex<HashMap<String, crate::overlay_runs::OverlayRunState>>,
    /// Recent overlay submissions kept for rapid-repeat semantic dedup.
    pub recent_overlay_prompts: Mutex<Vec<crate::overlay_runs::RecentOverlayPrompt>>,
    /// Serializes rapid-repeat dedup check + record across async embedding calls.
    pub overlay_dedup_gate: tokio::sync::Mutex<()>,
    /// Interactive logical-pixel rectangles currently visible inside the
    /// fixed-height transparent overlay (`card`, open popovers, context menu).
    /// Regions outside these rects pass cursor events through to windows below.
    pub overlay_hit_rects: Mutex<Vec<crate::windows::OverlayHitRect>>,
    /// Tool approvals waiting on a person, by the daemon's action id, for
    /// every session Kitty owns (`approvals`, `lifecycle::app_events`).
    pub pending_approvals: Mutex<HashMap<String, crate::approvals::PendingApproval>>,
    /// Whether the app event listener (`lifecycle::app_events`) is running.
    pub app_events_started: AtomicBool,
    /// Session ids with a turn currently in flight — lets a window adopting a
    /// session (Expand mid-stream, or just resuming one another window/
    /// process is actively driving) know a turn is still running, since a
    /// resume's replay alone doesn't reliably convey that. Checked fresh at
    /// adoption time rather than trusting a client-captured snapshot, since
    /// the turn can finish in the gap between handoff and adoption.
    pub in_flight_sessions: Mutex<HashSet<String>>,
    /// Every currently-open chat window (the classic singleton `"main"` plus
    /// any number of dynamically-allocated `chat-N` windows), label -> bound
    /// session id (`None` until the window's own session-creation lazily
    /// assigns one on first send, or an Expand handoff assigns it
    /// immediately). Additive bookkeeping for multi-window support — distinct
    /// from `active_session` above, which is older, unrelated state still
    /// used by the provider context-handoff gate (Settings -> Providers).
    pub chat_windows: Mutex<HashMap<String, Option<String>>>,
    /// Monotonic counter for allocating fresh chat window labels (`chat-1`,
    /// `chat-2`, ...). Reset every launch — labels only need to be unique
    /// among currently-open windows, not across restarts.
    pub next_chat_window_id: Mutex<u64>,
    /// One-shot handoff payload for a newly-created chat window (Expand from
    /// the overlay), keyed by that window's own label and consumed (removed)
    /// the first time the window reads it. Targeted by label rather than
    /// broadcast to every window, unlike `active_session`/`session://active`
    /// — with N chat windows possibly open, a broadcast would race every one
    /// of them into adopting the same handoff.
    pub pending_handoffs: Mutex<HashMap<String, Value>>,
    /// Feature 3 (screenshot capture) — the downsampled preview + virtual-
    /// screen rect for the currently-open selection window to read once on
    /// mount (`get_screenshot_preview`), and the channel its selection (or
    /// cancellation) is delivered back through to the awaiting
    /// `capture_screenshot_region` command. A single global slot, not keyed
    /// by window label: only one screenshot capture can be visually in
    /// flight at a time (the user can't interact with two selection
    /// overlays at once), so there's nothing to disambiguate.
    /// Written only by the Win32 GDI capture path (`crate::screenshot`), so
    /// unread on non-Windows targets — the field stays so `AppState` has one
    /// shape everywhere.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub screenshot_preview: Mutex<Option<(String, ScreenshotRegion)>>,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub screenshot_selection: Mutex<Option<tokio::sync::oneshot::Sender<Option<ScreenshotRegion>>>>,
    /// Last-seen `compacted_through_rowid` per session, from BigTiny's
    /// `/api/chat/{id}/stats`. BigTiny's own background compaction pass
    /// runs fire-and-forget from the *end* of a turn (see
    /// `bigtiny/agent/loop.py`'s `finally` block) and typically finishes
    /// after this turn's own SSE stream has already closed, so its
    /// `compaction` SSE event usually has no open connection left to
    /// deliver on. `stream::send_prompt` instead polls stats once, shortly
    /// after emitting `chat://complete`, and diffs against the value
    /// stored here to decide whether to emit `chat://compaction` — this
    /// map is what makes that diff possible across polls.
    pub bigtiny_compaction_watermarks: Mutex<HashMap<String, i64>>,
    /// Sessions whose auto-derived title we have already delivered to the
    /// frontend, so `poll_session_title` stops polling for them.
    ///
    /// BigTiny derives a session's title once, in a detached task that runs
    /// *after* the turn's terminal SSE frame — which is the frame the stream
    /// reader stops at, so the `session_title` event it emits has no reader
    /// left (the same shape of problem `bigtiny_compaction_watermarks` above
    /// exists for). Polling covers the gap; this set keeps it to the one
    /// turn per session that can actually produce a title.
    pub bigtiny_titled_sessions: Mutex<HashSet<String>>,
    /// Window labels whose frontend has confirmed it mounted (dev-only
    /// load watchdog, see `windows::spawn_load_watchdog`). A window's first
    /// navigation in dev goes over HTTP to the Vite server; if that ever
    /// errors or times out, nothing else in `windows.rs` would retry it, so
    /// this is what lets the watchdog tell "still loading" apart from
    /// "never going to load".
    pub booted_windows: Mutex<HashSet<String>>,
    /// Which card (and model) each chat is on, as far as this run has
    /// learned — filled when a chat is created, loaded, branched or moved
    /// (`bigtiny::effort::remember_session_card`). Effort resolves against
    /// this, not the global default card; a miss is read from the engine's
    /// session metadata.
    pub session_cards: Mutex<HashMap<String, (String, String)>>,
    /// Cards whose reasoning ladder is being detected right now — dedupes
    /// concurrent detections and drives the "Re-detect" busy state.
    pub effort_detecting: Mutex<HashSet<String>>,
    /// Sessions whose reasoning effort has already been confirmed against the
    /// per-model memory this run (see `bigtiny::effort::confirm_model_effort`).
    /// The confirmation is a first-turn job, so this is what makes it happen
    /// once per chat rather than on every send. Deliberately transient: a
    /// session resumed in a later run confirms again on its next turn, which
    /// re-pushes its effort to a daemon that has since restarted.
    pub effort_confirmed_sessions: Mutex<HashSet<String>>,
    /// Cached OpenRouter model catalog (provider-add redesign) — the
    /// universal cost/capability/age ranking source the model picker uses
    /// for every provider type, not just OpenRouter. Loaded from disk
    /// synchronously at startup for a warm cold-start, refreshed lazily by
    /// `openrouter::catalog::ensure_catalog_fresh` whenever it's actually
    /// consulted (opening Add/Edit Provider) and more than 6h old — no
    /// background timer. `None` only until the very first disk-cache load
    /// or fetch completes.
    pub openrouter_catalog: crate::openrouter::catalog::CatalogSlot,
    /// Whether the app is currently in the foreground, driven by the webview's
    /// `visibilitychange` (via `set_app_foreground`). On Windows the toast
    /// gate uses per-window `is_focused()` and ignores this; on Android there
    /// is no per-window focus model (a single always-on window, `set_focus`
    /// unimplemented), so this flag is the only reliable "is the user looking?"
    /// signal there. Defaults to `true` — before the first `visibilitychange`
    /// the app has just launched into the foreground.
    pub foreground: AtomicBool,
}

impl AppState {
    /// `config_recovered`: `Some(backup_path)` when the loaded config had to
    /// be recovered from a corrupt `config.json` (see
    /// `config::load_with_recovery`) — surfaced once to the frontend as a
    /// recovery notice.
    pub fn new(config: Config, config_recovered: Option<String>) -> Self {
        Self {
            config: Mutex::new(config),
            config_recovered: Mutex::new(config_recovered),
            stack_status: Mutex::new(StackStatus::default()),
            health_check_now: tokio::sync::Notify::new(),
            startup_error: Mutex::new(None),
            memory_status: Mutex::new(Default::default()),
            hotkey_failures: Mutex::new(Vec::new()),
            downloads: Mutex::new(HashMap::new()),
            memory_restart_for: Mutex::new(None),
            restart_in_progress: AtomicBool::new(false),
            engine_restart: Mutex::new(Default::default()),
            startup_phase: Mutex::new(StartupPhase::default()),
            active_session: Mutex::new(None),
            route_targets: Mutex::new(HashMap::new()),
            adaptive_pathway_embedding_status: Mutex::new(EmbeddingModelStatus::default()),
            bigtiny: Mutex::new(DaemonHandle::default()),
            overlay_runs: Mutex::new(HashMap::new()),
            recent_overlay_prompts: Mutex::new(Vec::new()),
            overlay_dedup_gate: tokio::sync::Mutex::new(()),
            overlay_hit_rects: Mutex::new(Vec::new()),
            pending_approvals: Mutex::new(HashMap::new()),
            app_events_started: AtomicBool::new(false),
            in_flight_sessions: Mutex::new(HashSet::new()),
            chat_windows: Mutex::new(HashMap::new()),
            next_chat_window_id: Mutex::new(0),
            pending_handoffs: Mutex::new(HashMap::new()),
            screenshot_preview: Mutex::new(None),
            screenshot_selection: Mutex::new(None),
            bigtiny_compaction_watermarks: Mutex::new(HashMap::new()),
            bigtiny_titled_sessions: Mutex::new(HashSet::new()),
            booted_windows: Mutex::new(HashSet::new()),
            session_cards: Mutex::new(HashMap::new()),
            effort_detecting: Mutex::new(HashSet::new()),
            effort_confirmed_sessions: Mutex::new(HashSet::new()),
            openrouter_catalog: Mutex::new(None),
            foreground: AtomicBool::new(true),
        }
    }
}

/// Connection details for the BigTiny daemon we manage.
#[derive(Default)]
pub struct DaemonHandle {
    pub process: ManagedProcess,
    pub port: Option<u16>,
    /// Sent as `X-API-Key` on every BigTiny request.
    pub secret_key: Option<String>,
    /// Whether `spawn`'s own startup health probe ever got a response within
    /// its bounded wait. `false` doesn't mean the daemon is dead — a Python
    /// interpreter + FastAPI import chain (plus `connect_all()`-ing every
    /// enabled MCP server before uvicorn even binds) can outlast that
    /// window — but it does mean callers must not assume `/api/mcp/servers`
    /// is reachable yet. See `lifecycle::sync_mcp_once_healthy`.
    pub healthy: bool,
    /// Whether this Kitty process started the daemon. When it did not,
    /// another app did, and the daemon runs with that app's engine settings
    /// until it next restarts (see `lifecycle::bigtiny_v2`).
    pub spawned_by_us: bool,
    /// The daemon process's identity from its handshake. A different id
    /// behind the same port means the daemon was replaced. Read by the
    /// desktop restart, which waits for this instance to go.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub instance_id: Option<String>,
    /// The daemon's own version, from its handshake.
    pub daemon_version: Option<String>,
    /// Graceful shutdown trigger for the in-process embedded daemon (Android).
    #[cfg(target_os = "android")]
    pub shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    /// Join handle for the in-process embedded daemon task (Android).
    #[cfg(target_os = "android")]
    pub task: Option<tauri::async_runtime::JoinHandle<()>>,
}

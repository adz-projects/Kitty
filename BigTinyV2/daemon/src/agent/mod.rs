pub mod access;
pub mod admission;
pub mod approval_policy;
pub mod calibration;
pub mod checkpoint;
pub mod compaction;
pub mod context;
pub mod cut_off;
pub mod shell_scope;
pub mod exchange_notes;
pub mod learning_model;
pub mod summarizer_model;
pub(crate) mod json_extract;
pub mod loop_;
pub mod memorabilia_harvest;
pub mod memory;
pub mod office_notes;
pub mod orchestrator;
pub mod reasoning_models;
pub mod repeats;
pub mod sandbox;
pub mod subagent_pick;
pub mod summarizer_chain;
pub mod title;
pub mod tokens;
pub mod tool_gate;
pub mod types;
pub mod user_text;
pub mod viz_view;
pub mod web_budget;

use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::{mpsc, Mutex, Notify};
use uuid::Uuid;

use crate::config::BigTinyConfig;
use crate::hitl::manager::HITLManager;
use crate::mcp::MCPManager;
use crate::provider::router::ProviderRouter;
use crate::server::events::{SSEEvent, SSEEventType};
use crate::storage::sessions;

use self::context::builder::ContextBuilder;
use self::context::stats::SessionStats;
use self::loop_::AgentLoop;
use self::memory::PreflightCounters;
use self::summarizer_chain::SummarizerChain;

/// Cross-session state the HTTP routes need: in-flight turn handles (for
/// `/cancel`), and the HITL pause/resume map (for `/approve`) — the pieces
/// `AgentLoop` alone doesn't own since it's constructed fresh per turn (see
/// `run_turn`). Ports the shape of `plugins/bigtiny/bigtiny/agent/loop.py`'s
/// `Agent` class.
pub struct Agent {
    db: SqlitePool,
    router: Arc<ProviderRouter>,
    mcp: Arc<MCPManager>,
    hitl: Arc<Mutex<HITLManager>>,
    hitl_notifies: Arc<DashMap<String, Arc<Notify>>>,
    /// Keyed by session id. The `Uuid` identifies *this specific turn* so the
    /// disconnect watcher spawned in `run_turn` can never abort a later,
    /// unrelated turn for the same session (see that method's doc comment).
    /// The sender clone lets `cancel()` emit the terminal `Cancelled`
    /// session-status frame before aborting the turn; it is dropped with the
    /// entry, so the stream still closes exactly when the turn ends.
    tasks: DashMap<
        String,
        (
            Uuid,
            tokio::task::JoinHandle<()>,
            mpsc::UnboundedSender<SSEEvent>,
        ),
    >,
    summarizer: Arc<SummarizerChain>,
    config: BigTinyConfig,
    /// Daemon-wide pre-flight recall counters, shared across every per-turn
    /// `AgentLoop` (each is built fresh). Read by `GET /api/memory/stats`.
    preflight: Arc<PreflightCounters>,
    /// BigTiny's app-data directory (`RunOptions::data_dir` — respects
    /// `BIGTINY_DATA_DIR`), threaded into every `AgentLoop` as the sandbox's
    /// always-allowed cache dir. See `sandbox::CACHE_DIR`'s doc comment.
    cache_dir: String,
    /// Loop-integrated plugins, hosted per app. The loop asks this for the
    /// engine belonging to the session's owning app rather than holding one
    /// daemon-wide handle, which is what keeps two frontends' belief graphs
    /// separate.
    ///
    /// This replaces V1's `pathway` + `pathway_shutdown` pair: each instance's
    /// background sweep is now owned and stopped by the host, so there is no
    /// single channel left to signal.
    plugins: Arc<crate::plugins::PluginHost>,
    /// The declarative factual-memory plugin, hosted per app alongside
    /// `plugins`. The loop asks it for the session app's engine to inject a
    /// summary+index of relevant memory before the turn and to ingest the
    /// exchange after it.
    memorabilia: Arc<crate::plugins::MemorabiliaHost>,
    /// Sessions already warned about a pinned-provider mismatch (see
    /// `AgentLoop::provider_mismatch_warned`) — daemon-lifetime, since each
    /// `AgentLoop` is rebuilt per turn.
    provider_mismatch_warned: Arc<DashMap<String, ()>>,
    /// Per-session cache of the working-directory listing injected into the
    /// prompt head: `session_id -> (cwd it describes, rendered block)`.
    ///
    /// Keyed on the cwd so it rebuilds exactly when the working directory
    /// changes and never otherwise. That is not only about the scan cost: the
    /// block sits in the stable head that `build_messages` keeps
    /// byte-identical so llama-server/OpenAI prefix caches keep hitting, and
    /// re-rendering it every turn would invalidate that prefix the moment any
    /// file in the folder changed. Kept on the session row too
    /// (`sessions::workspace_snapshot`), for the first turn after a restart.
    workspace_snapshots: Arc<DashMap<String, (String, String)>>,
    /// Handles for the fire-and-forget turn-end tasks (compaction, title
    /// derivation, the pathway learn pass), keyed by the session that spawned
    /// them, so deleting a chat stops them. A new turn does not: see
    /// `ProviderRouter::wait_for_turns` for how they keep out of its way.
    background_tasks: Arc<DashMap<String, Vec<tokio::task::AbortHandle>>>,
    /// Per-app events published outside a turn's own stream -- approvals
    /// waiting, scheduled runs finishing. See `server::app_events`.
    app_events: Arc<crate::server::app_events::AppEvents>,
    /// Per-app decision models (`crate::decider`). Owned here because every
    /// user of one — the loop, compaction, the memory hosts, the routes — can
    /// already reach the agent.
    decider: Arc<crate::decider::DeciderHub>,
    /// Per-app automatic approval policies (`approval_policy`).
    approval_policies: Arc<approval_policy::ApprovalPolicies>,
    /// The users' Google accounts (`crate::google`). `None` only when no HTTP
    /// client could be made.
    google: Option<Arc<crate::google::GoogleHub>>,
}

/// Removes the turn's `tasks` entry when the turn task ends — normally *or*
/// by panic. Lives inside the spawned task; tokio catches a panic at the
/// task boundary, so unwinding drops this guard and the cleanup still runs.
struct TurnCleanup {
    agent: Arc<Agent>,
    session_id: String,
    turn_token: Uuid,
}

impl Drop for TurnCleanup {
    fn drop(&mut self) {
        let removed = self
            .agent
            .tasks
            .remove_if(&self.session_id, |_, (tok, _, _)| *tok == self.turn_token);
        // The turn is over, so its specialist tickets are too. After a normal
        // end they were all collected and this only clears bookkeeping; after a
        // provider error, a disconnect or a panic it stops delegates still
        // spending on reports nobody will read. Only when this guard really was
        // the turn's — a stale guard must not reach into a newer turn's tickets.
        if removed.is_some() {
            if let Some(orchestrator) = self.agent.mcp.orchestrator() {
                let dropped = orchestrator.abandon(&self.session_id);
                if dropped > 0 {
                    tracing::warn!(
                        session_id = %self.session_id,
                        dropped,
                        "turn ended with specialist reports uncollected — stopped those delegates"
                    );
                    // Aborting a ticket stops only the task *waiting* on the
                    // delegate; the delegate's own turn is a separate task in
                    // `tasks` and kept running — spending on a report nobody
                    // could collect, and holding a specialist permit and a
                    // provider slot while it did. Cancel those too. Spawned,
                    // since `drop` cannot await; there is always a runtime here,
                    // because this guard lives inside the turn's own task.
                    if let Ok(rt) = tokio::runtime::Handle::try_current() {
                        let agent = self.agent.clone();
                        let parent = self.session_id.clone();
                        rt.spawn(async move { agent.cancel_delegates_of(&parent).await });
                    }
                }
            }
        }
    }
}

/// What a detached turn produced, beyond success or failure. See
/// [`Agent::run_turn_and_wait_outcome`].
#[derive(Debug, Clone, Default)]
pub struct TurnOutcome {
    /// Mid-run notices nobody else received (failovers, provider errors).
    pub notices: Vec<String>,
    /// Tool calls skipped because their approval timed out.
    pub approvals_timed_out: usize,
}

impl Agent {
    /// BigTiny's own data root (for protected-path checks in clients).
    pub fn data_root(&self) -> &str {
        &self.cache_dir
    }
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: SqlitePool,
        router: Arc<ProviderRouter>,
        mcp: Arc<MCPManager>,
        hitl: Arc<Mutex<HITLManager>>,
        summarizer: Arc<SummarizerChain>,
        config: BigTinyConfig,
        cache_dir: String,
        plugins: Arc<crate::plugins::PluginHost>,
        memorabilia: Arc<crate::plugins::MemorabiliaHost>,
    ) -> Self {
        let db_for_decider = db.clone();
        let db_for_policies = db.clone();
        Self {
            db,
            router,
            mcp,
            hitl,
            hitl_notifies: Arc::new(DashMap::new()),
            tasks: DashMap::new(),
            summarizer,
            preflight: Arc::new(PreflightCounters::new()),
            config,
            cache_dir,
            plugins,
            memorabilia,
            provider_mismatch_warned: Arc::new(DashMap::new()),
            workspace_snapshots: Arc::new(DashMap::new()),
            background_tasks: Arc::new(DashMap::new()),
            app_events: Arc::new(crate::server::app_events::AppEvents::new()),
            google: crate::google::GoogleHub::new(db_for_decider.clone()).map(Arc::new),
            decider: Arc::new(crate::decider::DeciderHub::new(db_for_decider)),
            approval_policies: Arc::new(approval_policy::ApprovalPolicies::new(db_for_policies)),
        }
    }

    /// The per-app automatic approval policies.
    pub fn approval_policies(&self) -> &Arc<approval_policy::ApprovalPolicies> {
        &self.approval_policies
    }

    pub fn google(&self) -> Option<&Arc<crate::google::GoogleHub>> {
        self.google.as_ref()
    }

    /// Use another hub: for tests, which call no Google.
    #[doc(hidden)]
    pub fn with_google(mut self, hub: crate::google::GoogleHub) -> Self {
        self.google = Some(Arc::new(hub));
        self
    }

    /// The per-app decision models (`crate::decider`).
    pub fn decider(&self) -> &Arc<crate::decider::DeciderHub> {
        &self.decider
    }

    /// Name a chat that has no turn of its own (a cartridge run's), the way a
    /// turn names its chat: in the background, once, and only while it has no
    /// name, drawn from `source` (what the chat is about). The title reaches
    /// the owning app on its event stream.
    pub fn title_in_background(
        &self,
        session_id: &str,
        provider_id: Option<String>,
        model: Option<String>,
        source: String,
    ) {
        let pool = self.db.clone();
        let summarizer = self.summarizer.clone();
        let app_events = self.app_events.clone();
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            // Nobody follows this chat's turn stream: the app stream is the
            // title's only reader.
            let (tx, _unread) = mpsc::unbounded_channel();
            title::derive_and_set_title(
                &pool,
                &session_id,
                &summarizer,
                provider_id.as_deref(),
                model,
                &tx,
                Some(app_events),
                Some(&source),
            )
            .await;
        });
    }

    /// Where events an app should hear about outside a turn's own stream are
    /// published (see `server::app_events`).
    pub fn app_events(&self) -> &Arc<crate::server::app_events::AppEvents> {
        &self.app_events
    }

    pub fn hitl(&self) -> &Arc<Mutex<HITLManager>> {
        &self.hitl
    }

    pub fn mcp(&self) -> &Arc<MCPManager> {
        &self.mcp
    }

    pub fn router(&self) -> &Arc<ProviderRouter> {
        &self.router
    }

    pub fn summarizer(&self) -> &Arc<SummarizerChain> {
        &self.summarizer
    }

    pub fn config(&self) -> &BigTinyConfig {
        &self.config
    }

    /// (total, injected) pre-flight recall counters — backs `GET
    /// /api/memory/stats`.
    pub fn preflight_snapshot(&self) -> (u64, u64) {
        self.preflight.snapshot()
    }

    pub fn preflight(&self) -> &Arc<PreflightCounters> {
        &self.preflight
    }

    /// Construct a fresh per-turn `AgentLoop`. `AgentLoop` holds no
    /// meaningful session-scoped state of its own (session id is passed to
    /// its methods, not baked into construction) so building one per turn is
    /// cheap and avoids needing to share a single `AgentLoop` — and its
    /// `&mut self` — across concurrent turns.
    fn build_loop(&self) -> AgentLoop {
        let context = ContextBuilder::new(
            self.db.clone(),
            self.config.token_management.clone(),
            self.config.summarizer.reserve_exchanges,
        );
        let stats = SessionStats::new(self.db.clone());
        AgentLoop::new(
            self.router.clone(),
            self.hitl.clone(),
            self.mcp.clone(),
            self.hitl_notifies.clone(),
            context,
            stats,
            self.summarizer.clone(),
            self.config.summarizer.clone(),
            self.config.memory.clone(),
            self.preflight.clone(),
            self.config.agent.max_concurrent_tool_calls.max(1) as usize,
            self.cache_dir.clone(),
            self.config.fallback.clone(),
            self.config.agent.sandbox_strict,
            self.plugins.clone(),
            self.config.pathway.clone(),
            self.memorabilia.clone(),
            self.provider_mismatch_warned.clone(),
            self.workspace_snapshots.clone(),
            self.background_tasks.clone(),
            self.db.clone(),
        )
        .with_app_events(self.app_events.clone())
        .with_decider(self.decider.clone())
        .with_google(self.google.clone())
        .with_approval_policies(self.approval_policies.clone())
    }

    /// Run one turn for `session_id` in the background, streaming events over
    /// `tx`. Tracks the spawned task so `cancel()` can abort it (matching
    /// Python's `asyncio.Task.cancel()` semantics — BigTiny's turn loop has
    /// no cooperative cancellation checkpoints of its own beyond what
    /// dropping the task achieves).
    ///
    /// Returns `Err` without starting anything if a turn for this session is
    /// already in flight. This isn't just a nicety: `tasks` is keyed by
    /// `session_id`, and two concurrent turns for the same session (two
    /// racing `/send` calls) would let whichever one finishes *first*
    /// overwrite-then-remove the *other* still-running turn's entry —
    /// `cancel()` would then find nothing to abort for the turn that's
    /// actually still running. Reserving the slot via `DashMap::entry`
    /// (atomic check-and-insert under that shard's lock) closes both the
    /// double-spawn race and that stale-removal race at once.
    pub fn run_turn(
        self: &Arc<Self>,
        session_id: String,
        user_message: String,
        images: Option<Vec<Value>>,
        provider_override: Option<String>,
        tx: mpsc::UnboundedSender<SSEEvent>,
        // The app's place under its turn limit (`admission`), released when the
        // turn task ends however it ends.
        admitted: admission::Admitted,
    ) -> Result<(), String> {
        let this = self.clone();
        let turn_token = Uuid::new_v4();

        // A finished-but-never-removed entry (only possible if something
        // outside the turn task's drop guard went wrong) must not wedge the
        // session into a permanent "turn in progress" — treat it as
        // replaceable. Atomic under the shard lock via `remove_if`.
        self.tasks
            .remove_if(&session_id, |_, (_, handle, _)| handle.is_finished());

        match self.tasks.entry(session_id.clone()) {
            dashmap::mapref::entry::Entry::Occupied(_) => Err(format!(
                "Session {session_id} already has a turn in progress"
            )),
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                // Disconnect watcher: `tx.closed()` resolves once the SSE
                // receiver (owned by the axum response body) is dropped —
                // i.e. when the client hangs up. We don't cancel immediately:
                // we wait out the grace window and then only cancel if *this
                // exact turn* (matched by `turn_token`) is still the one
                // registered for the session. This is what makes a dropped
                // mobile connection recoverable rather than an instant kill:
                // see `AgentConfig::disconnect_grace_secs`.
                //
                // The watcher must also stop when the turn simply *finishes*,
                // hence `turn_done`. Without it this deadlocked every SSE
                // response: the watcher held a live `tx` clone, so the channel
                // never closed, so the response body never ended, so the
                // receiver was never dropped, so `closed()` never resolved.
                // A client reading to EOF (rather than stopping at `llm_stop`)
                // would hang forever, and every turn leaked a task.
                let watch_tx = tx.clone();
                let watcher_agent = this.clone();
                let watcher_session_id = session_id.clone();
                let grace = Duration::from_secs(this.config.agent.disconnect_grace_secs.max(1));
                let (turn_done, turn_done_rx) = tokio::sync::oneshot::channel::<()>();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = watch_tx.closed() => {}
                        // Resolves (as `Err`) when the turn task drops its end,
                        // whether it completed or panicked. Either way there is
                        // nothing left to cancel.
                        _ = turn_done_rx => return,
                    }
                    // Release the last non-loop sender before sleeping, so a
                    // turn that ends during the grace window can still close
                    // its stream.
                    drop(watch_tx);
                    tokio::time::sleep(grace).await;
                    watcher_agent
                        .cancel_if_current(&watcher_session_id, turn_token)
                        .await;
                });

                let cleanup_session_id = session_id.clone();
                let cancel_tx = tx.clone();
                let handle = tokio::spawn(async move {
                    let _admitted = admitted;
                    // Drop-guard cleanup: if `run()` panics, everything after
                    // it in this task used to be skipped — leaking the
                    // `tasks` entry and wedging the session into a permanent
                    // "turn in progress". The guard removes the entry on
                    // unwind too (tokio catches the panic at the task
                    // boundary and reports it via the JoinHandle).
                    let _cleanup = TurnCleanup {
                        agent: this.clone(),
                        session_id: cleanup_session_id,
                        turn_token,
                    };
                    let mut agent_loop = this.build_loop();
                    agent_loop
                        .run(
                            &session_id,
                            &user_message,
                            tx,
                            provider_override.as_deref(),
                            images,
                            // A user is watching this one.
                            crate::provider::queue::Priority::Interactive,
                        )
                        .await;
                    drop(turn_done);
                });
                entry.insert((turn_token, handle, cancel_tx));
                Ok(())
            }
        }
    }

    /// Run one turn to completion in the *caller's* task rather than
    /// spawning — used by `RecipeEngine::execute`/the scheduler, which
    /// (like Python's `await self.agent.run(...)`) need the session fully
    /// populated before they return, not a fire-and-forget stream. SSE
    /// events are drained by a watcher (no other receiver reads them),
    /// matching Python's `_noop_callback` default.
    ///
    /// Returns the turn's outcome, derived from the terminal frame: a
    /// terminal `Error` event is `Err(message)`, anything else (the
    /// `SessionStatus "idle"` success frame, or the channel closing without
    /// a terminal frame) is `Ok(notices)`. Without this the scheduler recorded
    /// provider-failed runs as `'completed'` in `execution_history`.
    ///
    /// `notices` carries the mid-run frames a caller needs but nobody was
    /// receiving. This watcher is the *only* consumer of a detached turn's
    /// events, so anything it drops is gone: a `ModelFailover` telling the user
    /// their pinned provider vanished reached exactly nobody, which is how a
    /// specialist could silently run somewhere other than where it said.
    pub async fn run_turn_and_wait(
        self: &Arc<Self>,
        session_id: &str,
        user_message: &str,
        priority: crate::provider::queue::Priority,
    ) -> Result<Vec<String>, String> {
        self.run_turn_and_wait_outcome(session_id, user_message, priority)
            .await
            .map(|o| o.notices)
    }

    /// [`Self::run_turn_and_wait`], also reporting how many tool calls went
    /// unrun because nobody approved them in time -- which is how a scheduled
    /// run tells "completed" from "completed, but skipped tools".
    pub async fn run_turn_and_wait_outcome(
        self: &Arc<Self>,
        session_id: &str,
        user_message: &str,
        priority: crate::provider::queue::Priority,
    ) -> Result<TurnOutcome, String> {
        self.run_turn_observed(session_id, user_message, priority, None)
            .await
    }

    /// [`Self::run_turn_and_wait_outcome`], also sending every event of the
    /// turn to `observer` as it happens, the terminal frame included. A
    /// cartridge run reads its stage's final text and live state from them
    /// (`cartridges::runner`).
    pub async fn run_turn_observed(
        self: &Arc<Self>,
        session_id: &str,
        user_message: &str,
        priority: crate::provider::queue::Priority,
        observer: Option<mpsc::UnboundedSender<SSEEvent>>,
    ) -> Result<TurnOutcome, String> {
        let (tx, mut rx) = mpsc::unbounded_channel::<SSEEvent>();
        // The `tasks` entry keeps a sender so `cancel` can emit a terminal
        // frame to this turn's watcher, exactly as it does for `/send`.
        let tx_for_map = tx.clone();
        // `is_last` is only set on terminal frames (Error / SessionStatus) —
        // `LlmStop` mid-turn carries the default `false`.
        let watcher = tokio::spawn(async move {
            let mut failure: Option<String> = None;
            let mut notices: Vec<String> = Vec::new();
            let mut approvals_timed_out: usize = 0;
            while let Some(ev) = rx.recv().await {
                if let Some(observer) = &observer {
                    let _ = observer.send(ev.clone());
                }
                if ev.event_type == SSEEventType::ToolFinish
                    && ev.error_type.as_deref() == Some("approval_timeout")
                {
                    approvals_timed_out += 1;
                }
                // Frames a caller has to know about even when the turn
                // succeeds. Collected rather than logged, because the caller is
                // usually the orchestrator and its own caller is a model that
                // can only be told things in its tool result.
                if matches!(
                    ev.event_type,
                    SSEEventType::ModelFailover | SSEEventType::ProviderError
                ) {
                    if let Some(text) = ev.content.clone().or_else(|| ev.error_message.clone()) {
                        if !notices.contains(&text) {
                            notices.push(text);
                        }
                    }
                }
                if ev.is_last {
                    // `ProviderError` as well as `Error`: the classified
                    // failures (context exceeded, bad key, exhausted billing)
                    // were split onto their own event type so the frontend
                    // could offer specific guidance, and this watcher was not
                    // updated with them — so precisely the failures we
                    // understand best were the ones the scheduler recorded as
                    // `'completed'`.
                    if ev.event_type == SSEEventType::Error
                        || ev.event_type == SSEEventType::ProviderError
                    {
                        failure = Some(
                            ev.error_message
                                .clone()
                                .or(ev.content.clone())
                                .unwrap_or_else(|| "turn failed".to_string()),
                        );
                    }
                    break;
                }
            }
            (failure, notices, approvals_timed_out)
        });
        // Reserve the same per-session slot an interactive `/send` takes.
        //
        // V1 ran this loop directly in the caller's task, so a recipe or
        // scheduled run held no slot, never appeared in `tasks`, and was
        // invisible to `/cancel`. A user could start a turn on a session a
        // schedule was already driving and have the two interleave on one
        // transcript -- and neither could be stopped.
        let turn_token = Uuid::new_v4();
        self.tasks
            .remove_if(session_id, |_, (_, handle, _)| handle.is_finished());

        let this = self.clone();
        let sid = session_id.to_string();
        let msg = user_message.to_string();
        match self.tasks.entry(sid.clone()) {
            dashmap::mapref::entry::Entry::Occupied(_) => {
                return Err(format!(
                    "Session {session_id} already has a turn in progress"
                ))
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                let task = tokio::spawn(async move {
                    // Removes the `tasks` entry even on panic, and only if it
                    // is still *this* turn's -- so a stale guard cannot evict
                    // a newer turn for the same session.
                    let _cleanup = TurnCleanup {
                        agent: this.clone(),
                        session_id: sid.clone(),
                        turn_token,
                    };
                    let mut agent_loop = this.build_loop();
                    agent_loop.run(&sid, &msg, tx, None, None, priority).await;
                });
                // Both `tx` clones are now owned by the spawned task and the
                // map entry, so the watcher's channel closes when the turn
                // ends. Holding one here would make it wait forever.
                entry.insert((turn_token, task, tx_for_map));
            }
        }

        // The watcher completes on the turn's terminal frame -- including the
        // one `cancel` emits before aborting -- so waiting on it covers both
        // normal completion and cancellation without polling.
        match watcher.await {
            Ok((Some(msg), _, _)) => Err(msg),
            Ok((None, notices, approvals_timed_out)) => Ok(TurnOutcome {
                notices,
                approvals_timed_out,
            }),
            Err(_) => Ok(TurnOutcome::default()),
        }
    }

    /// Drop daemon-lifetime per-session bookkeeping for a session that is
    /// going away. `provider_mismatch_warned` is keyed by session id and is
    /// otherwise only ever removed when that session's pinned provider
    /// resolves again, so a deleted session's entry would sit in the map for
    /// the life of the process.
    pub fn forget_session(&self, session_id: &str) {
        self.provider_mismatch_warned.remove(session_id);
        // Same story: the workspace listing cached for the prompt is only ever
        // replaced by the session's next turn, which a deleted session never has.
        self.workspace_snapshots.remove(session_id);
        if let Some(google) = &self.google {
            google.forget_session(session_id);
        }
        // Turn-end work (compaction, learning) for a session that no longer
        // exists has nothing left to write to.
        if let Some((_, handles)) = self.background_tasks.remove(session_id) {
            for h in handles {
                h.abort();
            }
        }
    }

    /// Abort the in-flight turn for `session_id`, if any. Emits the terminal
    /// `Cancelled` session-status frame *before* aborting: Kitty's stream
    /// layer (`src-tauri/src/bigtiny/stream.rs`) matches
    /// `session_status == "Cancelled"` to report `stopReason: "cancelled"` —
    /// without this frame every user cancel was indistinguishable from a
    /// normal `end_turn`. After the frame, the aborted task's sender (and
    /// this clone) drop, so the route's stream ends right behind it.
    pub async fn cancel(&self, session_id: &str) {
        if let Some((_, (_, handle, tx))) = self.tasks.remove(session_id) {
            Self::emit_cancelled(&tx, session_id);
            handle.abort();
            self.cleanup_after_abort(session_id).await;
        }
        self.cancel_delegates_of(session_id).await;
    }

    /// Stop every delegate this session started.
    ///
    /// A parent's turn is what a delegate exists to answer, so a cancelled
    /// parent leaves its children with nobody to return to — and without this
    /// they would keep running to completion, spending on an answer no one
    /// will read. Cancelling the parent has to mean cancelling the work it
    /// caused.
    ///
    /// Not recursive: `Orchestrator::DEPTH_LIMIT` is 1, so a delegate has no
    /// delegates of its own to find.
    async fn cancel_delegates_of(&self, session_id: &str) {
        // Tickets first: aborting a ticket's task stops the waiting side, and
        // the loop below stops the child turns it was waiting on.
        if let Some(orchestrator) = self.mcp.orchestrator() {
            orchestrator.abandon(session_id);
        }
        let Ok(Some(app_id)) = sessions::owner_of(&self.db, session_id).await else {
            return;
        };
        let Ok(children) = sessions::children_of(&self.db, session_id, &app_id).await else {
            return;
        };
        for child in children {
            if let Some((_, (_, handle, tx))) = self.tasks.remove(&child) {
                tracing::info!(parent = session_id, child = %child, "cancelling delegate");
                Self::emit_cancelled(&tx, &child);
                handle.abort();
                self.cleanup_after_abort(&child).await;
            }
        }
    }

    /// Push one event into a session's live stream, if it has one.
    ///
    /// The `tasks` entry keeps the turn's sender precisely so out-of-band
    /// frames (`cancel`'s terminal status, a delegate's progress) can reach a
    /// watching client. A session with no in-flight turn, or a detached one
    /// whose receiver was discarded, simply drops the event — every caller here
    /// is reporting, not requesting.
    pub fn emit_to(&self, session_id: &str, event: SSEEvent) {
        if let Some(entry) = self.tasks.get(session_id) {
            let _ = entry.value().2.send(event);
        }
    }

    /// State an aborted turn cannot clean up for itself.
    ///
    /// `handle.abort()` unwinds the turn task wherever it happens to be
    /// awaiting. If that is the HITL approval wait, the task never reaches
    /// its own cleanup, so the `PendingAction` lingers (and
    /// `GET /api/chat/{id}/pending` keeps advertising an approval no waiter
    /// will ever honor) until some later `create_pending` happens to sweep
    /// it, and the parked `Notify` keyed by that action id is never dropped
    /// at all. Separately, only the explicit `/cancel` route reset
    /// `sessions.status`, so a turn killed by the disconnect watcher or by
    /// shutdown left the row stuck at `'active'` — a session that looks
    /// permanently busy.
    async fn cleanup_after_abort(&self, session_id: &str) {
        let dropped = {
            let mut hitl = self.hitl.lock().await;
            hitl.cancel_pending(session_id)
        };
        if !dropped.is_empty() {
            // Nobody can answer these any more: a client showing one as a
            // question is told to take it down.
            let app = sessions::owner_of(&self.db, session_id)
                .await
                .ok()
                .flatten();
            for action_id in dropped {
                self.hitl_notifies.remove(&action_id);
                if let Some(app) = &app {
                    self.app_events.publish(
                        app,
                        SSEEvent {
                            event_type: SSEEventType::HitlResolved,
                            session_id: Some(session_id.to_string()),
                            action_id: Some(action_id),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        if let Err(e) = sessions::update_session_status(&self.db, session_id, "idle").await {
            tracing::warn!("failed to mark session {session_id} idle after abort: {e}");
        }
    }

    /// The terminal frame for a cancelled turn. A send failure is expected
    /// and harmless — the disconnect watcher (`cancel_if_current`) fires
    /// precisely when the receiver is already gone.
    fn emit_cancelled(tx: &mpsc::UnboundedSender<SSEEvent>, session_id: &str) {
        let _ = tx.send(SSEEvent {
            event_type: SSEEventType::SessionStatus,
            session_id: Some(session_id.to_string()),
            content: Some("Cancelled".into()),
            is_last: true,
            ..Default::default()
        });
    }

    /// Cancel the in-flight turn for `session_id` only if it's still the
    /// specific turn identified by `turn_token` — used by the disconnect
    /// watcher in `run_turn` so a stale watcher for an already-finished (or
    /// already-replaced) turn can never abort a different, later turn. See
    /// that method's doc comment for why this distinction matters.
    async fn cancel_if_current(&self, session_id: &str, turn_token: Uuid) {
        if let Some((_, (_, handle, tx))) = self
            .tasks
            .remove_if(session_id, |_, (tok, _, _)| *tok == turn_token)
        {
            Self::emit_cancelled(&tx, session_id);
            handle.abort();
            self.cleanup_after_abort(session_id).await;
        }
    }

    /// Wake a tool call paused on `needs_approval` for `action_id`, after the
    /// caller has already recorded the decision via `hitl.record_decision`.
    ///
    /// Resolves by action id alone and performs no authorization of its own.
    /// The caller must first establish that the action is pending for a
    /// session the requester owns -- `routes::chat::approve_action` does this
    /// with `deny_unless_owned` plus a `get_pending_approvals` membership
    /// check, and any new caller must do the same. Waking another app's
    /// paused tool call is a decision about *their* consent gate.
    pub fn resolve_approval(&self, action_id: &str) {
        if let Some((_, notify)) = self.hitl_notifies.remove(action_id) {
            notify.notify_one();
        }
    }

    /// Cancel every in-flight turn — called during daemon shutdown.
    /// Whether any turn is currently in flight.
    ///
    /// Read by the idle-exit timer. A long generation makes no HTTP requests
    /// while it runs, so the activity clock alone would call an actively
    /// working daemon idle and shut it down mid-answer.
    ///
    /// Finished-but-unreaped entries are ignored rather than counted: the
    /// slot is only removed by `TurnCleanup`'s `Drop`, and a task that has
    /// completed but not yet been dropped is not work in progress.
    pub fn has_active_turns(&self) -> bool {
        self.tasks.iter().any(|e| !e.value().1.is_finished())
    }

    /// The sessions with a turn genuinely in progress -- interactive, detached
    /// job or scheduled run alike, since all of them hold a `tasks` slot.
    /// Same "finished but unreaped doesn't count" rule as
    /// [`Self::has_active_turns`].
    /// `(sessions with turn-end work, live background tasks, cached
    /// workspace listings)`, for the daemon's growth counters.
    pub fn bookkeeping_counts(&self) -> (usize, usize, usize) {
        let live = self
            .background_tasks
            .iter()
            .map(|e| e.value().iter().filter(|h| !h.is_finished()).count())
            .sum();
        (self.background_tasks.len(), live, self.workspace_snapshots.len())
    }

    pub fn active_session_ids(&self) -> Vec<String> {
        self.tasks
            .iter()
            .filter(|e| !e.value().1.is_finished())
            .map(|e| e.key().clone())
            .collect()
    }

    pub async fn shutdown(&self) {
        // Stop every plugin's background sweep first, so nothing is touching
        // the DB before we cancel turns (which may still read beliefs).
        self.plugins.shutdown().await;
        let ids: Vec<String> = self.tasks.iter().map(|e| e.key().clone()).collect();
        for id in ids {
            self.cancel(&id).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a real `Agent` against an in-memory, migrated DB — cheap
    /// enough to construct per test, and lets these tests exercise
    /// `cancel_if_current` (a private method) directly rather than through
    /// the full `run_turn`/HTTP/provider machinery, since the thing under
    /// test is purely the turn-token bookkeeping in `self.tasks`, not the
    /// agent loop itself.
    async fn test_agent() -> Arc<Agent> {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        let plugins = crate::plugins::test_plugin_host(&pool);
        let memorabilia = crate::plugins::test_memorabilia_host(&pool);

        let config = BigTinyConfig::default();
        let router = Arc::new(ProviderRouter::new(config.cache.clone()));
        let mcp = Arc::new(MCPManager::new(pool.clone(), None));
        let hitl = Arc::new(Mutex::new(HITLManager::new(
            pool.clone(),
            config.hitl.clone(),
        )));
        let summarizer = Arc::new(SummarizerChain::new(
            None,
            router.clone(),
            config.summarizer.clone(),
        ));
        Arc::new(Agent::new(
            pool,
            router,
            mcp,
            hitl,
            summarizer,
            config,
            std::env::temp_dir().to_string_lossy().into_owned(),
            plugins.clone(),
            memorabilia.clone(),
        ))
    }

    /// Inserts a task that never finishes on its own, standing in for an
    /// in-flight turn, so tests can assert on whether `cancel_if_current`
    /// actually aborted it. Returns the turn token and the channel receiver
    /// (kept alive by the caller so sends don't error for the wrong reason).
    fn insert_fake_turn(
        agent: &Agent,
        session_id: &str,
    ) -> (Uuid, mpsc::UnboundedReceiver<SSEEvent>) {
        let token = Uuid::new_v4();
        let handle = tokio::spawn(std::future::pending::<()>());
        let (tx, rx) = mpsc::unbounded_channel::<SSEEvent>();
        agent
            .tasks
            .insert(session_id.to_string(), (token, handle, tx));
        (token, rx)
    }

    /// Aborting a turn that was parked on an approval must not leave the
    /// approval (or its parked `Notify`) behind: `handle.abort()` unwinds at
    /// the `notified()` await, so the turn's own cleanup never runs.
    /// `GET /api/chat/{id}/pending` would otherwise keep advertising an
    /// approval no waiter will ever honor. The session row must also come
    /// back to `idle` — only the explicit `/cancel` route used to do that, so
    /// a disconnect-watcher abort left the session permanently `active`.
    #[tokio::test]
    async fn aborting_a_turn_clears_its_pending_approval_and_unsticks_the_session() {
        let agent = test_agent().await;
        sessions::create_session(&agent.db, "sess-1", "Test")
            .await
            .unwrap();
        sessions::update_session_status(&agent.db, "sess-1", "active")
            .await
            .unwrap();

        let action_id = {
            let mut hitl = agent.hitl.lock().await;
            let decision =
                hitl.force_approval("sess-1", "shell", &serde_json::json!({"cmd": "rm -rf /"}));
            decision.pending_action_id.expect("must be pending")
        };
        agent
            .hitl_notifies
            .insert(action_id.clone(), Arc::new(Notify::new()));

        let (token, _rx) = insert_fake_turn(&agent, "sess-1");
        agent.cancel_if_current("sess-1", token).await;

        let still_pending = agent.hitl.lock().await.get_pending_approvals("sess-1");
        assert!(
            still_pending.is_empty(),
            "an aborted turn must not leave an approval nobody is waiting on"
        );
        assert!(
            !agent.hitl_notifies.contains_key(&action_id),
            "the parked Notify must be dropped with its pending action"
        );

        let status: String = sqlx::query_scalar("SELECT status FROM sessions WHERE id = 'sess-1'")
            .fetch_one(&agent.db)
            .await
            .unwrap();
        assert_eq!(
            status, "idle",
            "an aborted turn must not leave the session busy"
        );
    }

    #[tokio::test]
    async fn cancel_if_current_is_a_noop_for_a_stale_token() {
        let agent = test_agent().await;
        let (real_token, _rx) = insert_fake_turn(&agent, "sess-1");
        let stale_token = Uuid::new_v4();

        // Simulates the disconnect watcher for a turn that already finished
        // (or was replaced by a later turn) firing after the fact: it must
        // not touch whatever is currently registered for this session.
        agent.cancel_if_current("sess-1", stale_token).await;

        let entry = agent.tasks.get("sess-1").expect("entry must survive");
        assert_eq!(entry.0, real_token);
        assert!(!entry.1.is_finished());
    }

    #[tokio::test]
    async fn cancel_if_current_aborts_the_matching_turn() {
        let agent = test_agent().await;
        let (token, _rx) = insert_fake_turn(&agent, "sess-1");

        agent.cancel_if_current("sess-1", token).await;

        assert!(agent.tasks.get("sess-1").is_none());
    }

    #[tokio::test]
    async fn cancel_if_current_does_not_touch_other_sessions() {
        let agent = test_agent().await;
        let (token_a, _rx_a) = insert_fake_turn(&agent, "sess-a");
        let (_token_b, _rx_b) = insert_fake_turn(&agent, "sess-b");

        agent.cancel_if_current("sess-a", token_a).await;

        assert!(agent.tasks.get("sess-a").is_none());
        assert!(agent.tasks.get("sess-b").is_some());
    }

    /// Regression: the `/cancel` path used to abort the turn task and drop
    /// the SSE sender without ever emitting a cancelled status, so Kitty's
    /// stream layer (which matches `session_status == "Cancelled"`) reported
    /// every user cancel as `stopReason: "end_turn"`. The terminal
    /// `Cancelled` frame must arrive before the stream closes.
    #[tokio::test]
    async fn cancel_emits_a_terminal_cancelled_frame_before_closing() {
        let agent = test_agent().await;
        let (_token, mut rx) = insert_fake_turn(&agent, "sess-1");

        agent.cancel("sess-1").await;

        let frame = rx.recv().await.expect("a Cancelled frame must be sent");
        assert_eq!(frame.event_type, SSEEventType::SessionStatus);
        assert_eq!(frame.content.as_deref(), Some("Cancelled"));
        assert!(frame.is_last, "the Cancelled frame is the terminal one");
        assert_eq!(frame.session_id.as_deref(), Some("sess-1"));
        // ...and the stream closes right behind it (every sender dropped).
        assert!(rx.recv().await.is_none());
    }

    /// Regression: a panic in `agent_loop.run()` used to skip the
    /// `tasks.remove_if` cleanup, permanently wedging the session as "turn
    /// in progress". The drop guard must remove the entry even when the turn
    /// task ends abnormally (verified here by dropping the guard directly —
    /// the same thing unwinding does).
    #[tokio::test]
    async fn turn_cleanup_guard_removes_the_entry_on_drop() {
        let agent = test_agent().await;
        let (token, _rx) = insert_fake_turn(&agent, "sess-1");

        {
            let _guard = TurnCleanup {
                agent: agent.clone(),
                session_id: "sess-1".to_string(),
                turn_token: token,
            };
            // guard dropped here — the panic path in the turn task
        }

        assert!(agent.tasks.get("sess-1").is_none());
    }

    /// A guard for a *stale* token must not remove a newer turn's entry.
    #[tokio::test]
    async fn turn_cleanup_guard_ignores_a_replaced_entry() {
        let agent = test_agent().await;
        let (new_token, _rx) = insert_fake_turn(&agent, "sess-1");

        drop(TurnCleanup {
            agent: agent.clone(),
            session_id: "sess-1".to_string(),
            turn_token: Uuid::new_v4(), // stale token, not the registered one
        });

        let entry = agent.tasks.get("sess-1").expect("entry must survive");
        assert_eq!(entry.0, new_token);
    }

    /// A finished-but-unremoved entry must not block the next turn forever —
    /// `run_turn` treats it as replaceable.
    #[tokio::test]
    async fn run_turn_replaces_a_finished_entry() {
        let agent = test_agent().await;
        let token = Uuid::new_v4();
        let (tx, _rx) = mpsc::unbounded_channel::<SSEEvent>();
        agent.tasks.insert(
            "no-such-session".to_string(),
            (token, tokio::spawn(async {}), tx),
        );
        // Let the runtime run the empty task to completion.
        for _ in 0..100 {
            if agent.tasks.get("no-such-session").unwrap().1.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(agent.tasks.get("no-such-session").unwrap().1.is_finished());

        let (tx2, _rx2) = mpsc::unbounded_channel::<SSEEvent>();
        let result = agent.run_turn("no-such-session".into(), "hi".into(), None, None, tx2, None);
        assert!(
            result.is_ok(),
            "a finished entry must be replaceable: {result:?}"
        );
    }

    /// The SSE channel must close once the turn is over.
    ///
    /// It used to deadlock: the disconnect watcher held a `tx` clone until the
    /// *receiver* was dropped, but axum only drops the receiver when the
    /// response body ends, which only happens when every sender is gone. Any
    /// client reading to end-of-stream — rather than stopping the moment it
    /// sees `llm_stop` — hung forever, and each turn leaked a watcher task.
    ///
    /// The turn itself fails immediately here (no such session, no providers
    /// registered); that's fine, since what's under test is channel teardown,
    /// which must hold regardless of how the turn ended.
    #[tokio::test]
    async fn the_event_channel_closes_when_the_turn_ends() {
        let agent = test_agent().await;
        let (tx, mut rx) = mpsc::unbounded_channel::<SSEEvent>();
        agent
            .run_turn("no-such-session".into(), "hi".into(), None, None, tx, None)
            .expect("first turn for a session is always accepted");

        // Drain to the end. `recv()` returning `None` *is* the assertion:
        // before the fix this future never resolved.
        // Generous: the real figure is well under a millisecond, so 10s only
        // ever trips on the deadlock this guards against.
        let drained = tokio::time::timeout(Duration::from_secs(10), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(
            drained.is_ok(),
            "the SSE channel never closed — the disconnect watcher is holding a sender"
        );
    }
}

use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::error::MCPServerError;
use crate::models::mcp::{MCPServerConfig, ToolDefinition, ToolResult, TransportType};
use crate::storage::{mcp_servers, sessions};

use super::client::MCPServerClient;
use super::kitty_grants;
use super::tools::validate_tool_args;

const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the engine's start waits for the servers on this machine
/// ([`MCPManager::connect_at_start`]). They answer in well under a second;
/// one that doesn't goes on connecting while the engine serves.
const START_LOCAL_WAIT: Duration = Duration::from_secs(5);
/// How long after the start a turn still waits for servers that are being
/// connected ([`MCPManager::wait_for_start`]).
const START_TURN_WAIT: Duration = Duration::from_secs(5);

/// How often the supervisor looks for servers that have died or never came
/// up. Short enough that a crashed server's tools stop being offered to the
/// model within a turn or two, long enough to be free.
const HEALTH_TICK: Duration = Duration::from_secs(15);
/// How often idle chats' downloads are looked for (`sweep_idle_chat_caches`).
const CHAT_CACHE_TICK: Duration = Duration::from_secs(60 * 60);
/// First reconnect delay after a failure; doubles per consecutive failure up
/// to `RECONNECT_MAX_BACKOFF`. A server that is broken (bad command, missing
/// binary) must not be respawned every tick forever.
const RECONNECT_BASE_BACKOFF: Duration = Duration::from_secs(5);
const RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(300);

/// The registry scope of servers in the shared pool (`mcp_servers.app_id IS
/// NULL`), which every app may use. An app id is never empty.
const SHARED_SCOPE: &str = "";

/// The registry key for tool `name` on a server owned by `owner`.
fn registry_key(owner: Option<&str>, name: &str) -> (String, String) {
    (owner.unwrap_or(SHARED_SCOPE).to_string(), name.to_string())
}

/// Registry/dispatcher over all connected MCP servers. Ports
/// `plugins/bigtiny/bigtiny/mcp/manager.py::MCPManager`.
///
/// `tool_registry` is flat *within a scope*: tool names are effectively global
/// among the servers of one app (and the shared pool), and a later-connected
/// server there silently shadows a same-named tool from an earlier one,
/// matching the Python reference. Existing deployments depend on that.
///
/// It is **not** flat across apps. Two apps that each run a server advertising
/// the same names (Kitty and Bacon both run `kitty-tools`, 26 `lean_*` tools)
/// used to overwrite each other: the later connection took the name, and the
/// earlier app's own tools then vanished from its list, because the surviving
/// entry belonged to a server it may not see. Entries are therefore keyed by
/// `(scope, name)`, where the scope is the owning app's id, or [`SHARED_SCOPE`]
/// for the shared pool, and an app resolves a name in its own scope first and
/// the shared pool second.
pub struct MCPManager {
    pool: SqlitePool,
    /// Handle to the delegated-run orchestrator, needed only to construct the
    /// `specialists` in-process server (`builtin::connect`).
    ///
    /// A `OnceLock` set after construction rather than a constructor argument,
    /// because the orchestrator needs the `Agent` and the `Agent` needs this
    /// manager — somebody has to be filled in second. `None` until then, and on
    /// every host that never registers the server, in which case
    /// `builtin::connect` refuses cleanly rather than half-connecting.
    orchestrator: std::sync::OnceLock<Arc<crate::agent::orchestrator::Orchestrator>>,
    /// Daemon data dir, used only to derive each app's `KITTY_PLUGIN_HOME`.
    /// Empty in tests and on hosts that never spawn stdio children.
    data_dir: std::path::PathBuf,
    /// Handle to the behavioral-memory engine, needed only to construct the
    /// `pathway` in-process server (`builtin::connect`). `None` whenever
    /// pathway is configured off, in which case connecting that server
    /// returns a clean error instead of half-succeeding.
    pathway: Option<Arc<adaptive_pathway::engine::PathwayEngine>>,
    /// The per-app plugin host, which is where a `PathwayEngine` actually
    /// lives in V2 — one graph per app rather than one per daemon.
    ///
    /// A `OnceLock` set after construction for the same reason as
    /// `orchestrator`: `PluginHost` is built after the `MCPManager` it would
    /// have to be a constructor argument of. Without it the `pathway`
    /// in-process server could only ever be handed the daemon-wide `pathway`
    /// field above, which production sets to `None` — so the server refused at
    /// every boot and the model lost its `record`/`forget` tools entirely,
    /// while recall (which reaches the host directly) went on working and hid
    /// the failure.
    plugins: std::sync::OnceLock<Arc<crate::plugins::PluginHost>>,
    /// The per-app memorabilia host, resolved the same way as `plugins` to
    /// hand the in-process `memorabilia` server the calling app's engine.
    memorabilia_plugins: std::sync::OnceLock<Arc<crate::plugins::MemorabiliaHost>>,
    /// `Arc` so a tool call can clone a client handle out of the map, drop the
    /// DashMap guard, and only then `.await` the call — holding the shard
    /// lock across an await previously blocked every sibling tool call on the
    /// same shard for the whole call duration.
    servers: DashMap<String, Arc<MCPServerClient>>,
    tool_registry: DashMap<(String, String), ToolDefinition>,
    /// Per-server tool-call timeout, captured at connect from the server's
    /// `timeout_s` column. Absent = `DEFAULT_TOOL_TIMEOUT`. Kept here rather
    /// than on the client because in-process servers are built by
    /// `mcp::builtin` and never see an `MCPServerConfig`.
    server_timeouts: DashMap<String, Duration>,
    /// One lock per server id, held for the duration of a connect. Without
    /// it a `POST /connect` racing a connection-relevant `PATCH` (or a recipe
    /// run, which connects on demand) could spawn two children for the same
    /// server, with only the second reachable and the first left running
    /// until process exit.
    connect_locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// Which app owns each *connected* server: `Some(app_id)` for a private
    /// server, `None` for one in the shared pool (`mcp_servers.app_id IS
    /// NULL`), which every app may use.
    ///
    /// The registry itself stays flat and un-namespaced -- see the type-level
    /// comment, which is load-bearing -- so ownership is tracked beside it
    /// rather than encoded into tool names. Written in the same block that
    /// installs a server's tools, so every entry in `tool_registry` has a
    /// matching entry here; a *missing* entry therefore means the server is
    /// not connected, and is treated as "not visible" rather than as shared.
    /// Fail-closed is right for the one map that decides whether app A may
    /// call app B's tools.
    server_app: DashMap<String, Option<String>>,
    /// server_id -> its display name, for telling a user which one is meant.
    server_names: DashMap<String, String>,
    /// The plugin home of each connected server that keeps files per chat
    /// (`sandbox::CHAT_STORE_SERVERS`): where its chats' folders are, for the
    /// allowed set and for removing a deleted chat's folder.
    chat_store_homes: DashMap<String, std::path::PathBuf>,
    /// The engine's own server each connected in-process server runs (its
    /// `command`, e.g. `plan`), so a call can be trusted for being *that*
    /// server's and not a same-named tool another server shadows it with.
    in_process: DashMap<String, String>,
    /// Consecutive failed reconnect attempts per server id, for the
    /// supervisor's exponential backoff. Cleared on a successful connect.
    reconnect_failures: DashMap<String, u32>,
    /// Earliest instant the supervisor may retry a server, derived from
    /// `reconnect_failures`.
    reconnect_after: DashMap<String, std::time::Instant>,
    /// Until when a turn waits for the start's connects, and `None` once they
    /// have all been tried (or none were started).
    starting: tokio::sync::watch::Sender<Option<tokio::time::Instant>>,
}

impl MCPManager {
    pub fn new(
        pool: SqlitePool,
        pathway: Option<Arc<adaptive_pathway::engine::PathwayEngine>>,
    ) -> Self {
        Self::with_data_dir(pool, pathway, std::path::PathBuf::new())
    }

    /// As [`Self::new`], but knowing the daemon's data dir so stdio servers can
    /// be given a per-app `KITTY_PLUGIN_HOME`. See `scoped_env`.
    pub fn with_data_dir(
        pool: SqlitePool,
        pathway: Option<Arc<adaptive_pathway::engine::PathwayEngine>>,
        data_dir: std::path::PathBuf,
    ) -> Self {
        Self {
            pool,
            pathway,
            plugins: std::sync::OnceLock::new(),
            memorabilia_plugins: std::sync::OnceLock::new(),
            orchestrator: std::sync::OnceLock::new(),
            data_dir,
            servers: DashMap::new(),
            tool_registry: DashMap::new(),
            server_timeouts: DashMap::new(),
            server_app: DashMap::new(),
            server_names: DashMap::new(),
            chat_store_homes: DashMap::new(),
            in_process: DashMap::new(),
            connect_locks: DashMap::new(),
            reconnect_failures: DashMap::new(),
            reconnect_after: DashMap::new(),
            starting: tokio::sync::watch::Sender::new(None),
        }
    }

    /// Supply the orchestrator the `specialists` built-in needs. Idempotent;
    /// a second call is ignored.
    pub fn attach_orchestrator(&self, orchestrator: Arc<crate::agent::orchestrator::Orchestrator>) {
        let _ = self.orchestrator.set(orchestrator);
    }

    /// Supply the per-app plugin host the `pathway` built-in resolves its
    /// engine through. Idempotent; a second call is ignored.
    ///
    /// Must be called before `connect_at_start`, or the `pathway` row connects with
    /// no engine and is left in `error` until the health supervisor retries.
    pub fn attach_plugins(&self, plugins: Arc<crate::plugins::PluginHost>) {
        let _ = self.plugins.set(plugins);
    }

    /// Attach the memorabilia host, so the in-process `memorabilia` server can
    /// be handed the calling app's engine (parallel to `attach_plugins`).
    pub fn attach_memorabilia(&self, memorabilia: Arc<crate::plugins::MemorabiliaHost>) {
        let _ = self.memorabilia_plugins.set(memorabilia);
    }

    /// The engine the in-process `pathway` server should hold for `row`.
    ///
    /// Resolved per row rather than per daemon: V2 gives each app its own
    /// belief graph (`PluginHost::pathway_for`), and a server row is owned by
    /// exactly one app. `None` here is a real answer — pathway is off for that
    /// app, or the engine would not open — and `builtin::connect` refuses
    /// cleanly on it rather than half-connecting.
    ///
    /// The daemon-wide `pathway` field is the fallback, for a host that really
    /// does own a single engine (tests, and any embedding host that passes one
    /// to `new`) and for a shared-pool row with no owning app to ask about.
    async fn pathway_engine_for(
        &self,
        name: &str,
        app_id: Option<&str>,
    ) -> Option<Arc<adaptive_pathway::engine::PathwayEngine>> {
        if name != "pathway" {
            return self.pathway.clone();
        }
        match (self.plugins.get(), app_id) {
            (Some(plugins), Some(app_id)) => plugins.pathway_for(app_id).await,
            _ => self.pathway.clone(),
        }
    }

    /// The engine the in-process `memorabilia` server should hold for `row` —
    /// the calling app's memory graph, or `None` when memorabilia is off for
    /// that app (on which `builtin::connect` refuses cleanly).
    async fn memorabilia_engine_for(
        &self,
        name: &str,
        app_id: Option<&str>,
    ) -> Option<Arc<memorabilia::engine::Engine>> {
        if name != "memorabilia" {
            return None;
        }
        match (self.memorabilia_plugins.get(), app_id) {
            (Some(host), Some(app_id)) => host.memorabilia_for(app_id).await,
            _ => None,
        }
    }

    /// The attached orchestrator, if any. The agent loop reaches specialist
    /// tickets through this, to collect them before a turn may end.
    pub fn orchestrator(&self) -> Option<&Arc<crate::agent::orchestrator::Orchestrator>> {
        self.orchestrator.get()
    }

    pub async fn connect_server(&self, server_id: &str) -> Result<(), MCPServerError> {
        // Serialize connects per server id (#23): two concurrent callers
        // would otherwise each spawn a child, and only the one that wins the
        // `servers.insert` race would ever be reachable or shut down.
        let lock = self.connect_lock_for(server_id);
        let _guard = lock.lock().await;

        let result = self.connect_server_locked(server_id).await;
        match &result {
            Ok(()) => {
                self.reconnect_failures.remove(server_id);
                self.reconnect_after.remove(server_id);
            }
            Err(_) => self.note_reconnect_failure(server_id),
        }
        result
    }

    /// The per-id lock every connect/evict for `server_id` serializes on.
    fn connect_lock_for(&self, server_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.connect_locks
            .entry(server_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn connect_server_locked(&self, server_id: &str) -> Result<(), MCPServerError> {
        let row = mcp_servers::get_server(&self.pool, server_id)
            .await
            .map_err(|e| MCPServerError::Generic(e.to_string()))?
            .ok_or_else(|| MCPServerError::NotFound(server_id.to_string()))?;

        let config = row_to_config(&row, &self.data_dir);

        // `InProcess` has no command/url `MCPServerClient::connect` could
        // dial — `command` here is a logical name looked up in
        // `mcp::builtin`'s registry instead. Both branches still share the
        // same connect-timeout/status-update/evict-stale handling below, so
        // an in-process server gets identical enable-toggle and
        // failed-reconnect behavior to a stdio one.
        let connect_result = if config.transport == TransportType::InProcess {
            let name = config.command.clone().unwrap_or_default();
            let engine = self.pathway_engine_for(&name, row.app_id.as_deref()).await;
            let mem_engine = self
                .memorabilia_engine_for(&name, row.app_id.as_deref())
                .await;
            tokio::time::timeout(
                CONNECT_TIMEOUT,
                super::builtin::connect(
                    &name,
                    server_id.to_string(),
                    config.env.as_ref(),
                    engine,
                    mem_engine,
                    self.orchestrator.get().cloned(),
                    self.pool.clone(),
                ),
            )
            .await
        } else {
            tokio::time::timeout(CONNECT_TIMEOUT, MCPServerClient::connect(&config)).await
        };

        match connect_result {
            Ok(Ok(client)) => {
                // Prune this server's previous (possibly stale) registry
                // entries before advertising the fresh tool list — on a
                // successful reconnect, tools the server no longer advertises
                // used to linger in the flat registry forever, keeping dead
                // tools callable (routing to the stale client) after a code
                // change or server-side tool removal.
                self.prune_registry_for(server_id);
                // Before the tools, not after: `list_tools_for_app` treats a
                // registry entry with no ownership record as invisible, so a
                // concurrent listing must never observe the tools first.
                self.server_app
                    .insert(server_id.to_string(), row.app_id.clone());
                // And whose server it is, before its tools can be listed: one of
                // the app's own must never pass for a server the user added.
                self.server_names
                    .insert(server_id.to_string(), config.name.clone());
                match (config.transport == TransportType::InProcess)
                    .then_some(config.command.as_deref())
                    .flatten()
                {
                    Some(name) => {
                        self.in_process
                            .insert(server_id.to_string(), name.to_string());
                    }
                    None => {
                        self.in_process.remove(server_id);
                    }
                }
                match chat_store_home(&config) {
                    Some(home) => {
                        self.chat_store_homes.insert(server_id.to_string(), home);
                    }
                    None => {
                        self.chat_store_homes.remove(server_id);
                    }
                }
                for tool in client.tools() {
                    self.tool_registry.insert(
                        registry_key(row.app_id.as_deref(), &tool.name),
                        tool.clone(),
                    );
                }
                self.servers.insert(server_id.to_string(), Arc::new(client));
                match config.timeout_s {
                    Some(secs) => {
                        self.server_timeouts
                            .insert(server_id.to_string(), Duration::from_secs(secs));
                    }
                    None => {
                        self.server_timeouts.remove(server_id);
                    }
                }
                let _ = mcp_servers::update_status(&self.pool, server_id, "connected", None).await;
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = mcp_servers::update_status(
                    &self.pool,
                    server_id,
                    "error",
                    Some(&e.to_string()),
                )
                .await;
                self.evict_stale(server_id).await;
                Err(e)
            }
            Err(_) => {
                let msg = format!("connect timed out after {}s", CONNECT_TIMEOUT.as_secs());
                let _ =
                    mcp_servers::update_status(&self.pool, server_id, "error", Some(&msg)).await;
                self.evict_stale(server_id).await;
                Err(MCPServerError::Timeout(CONNECT_TIMEOUT.as_secs_f64()))
            }
        }
    }

    /// Drop every registry entry advertising a tool for `server_id` — the
    /// flat registry is keyed by tool *name*, so a server's tools are
    /// identified by `ToolDefinition.server_id` rather than the key. Used on
    /// successful (re)connect (replace the old tool set before installing the
    /// fresh one), on failed (re)connect, and on disconnect.
    fn prune_registry_for(&self, server_id: &str) {
        self.tool_registry.retain(|_, t| t.server_id != server_id);
    }

    /// Remove a previous (now-stale) client + its tools for `server_id`, if
    /// any — called when a (re)connect attempt fails. Without this, a failed
    /// reconnect left the last-known-good client and its tool names in
    /// place: calls kept routing to a dead client (hanging until
    /// `DEFAULT_TOOL_TIMEOUT` instead of failing fast), and the tool
    /// registry kept advertising tools that were no longer reachable.
    async fn evict_stale(&self, server_id: &str) {
        self.server_timeouts.remove(server_id);
        self.server_app.remove(server_id);
        self.chat_store_homes.remove(server_id);
        self.in_process.remove(server_id);
        if let Some((_, client)) = self.servers.remove(server_id) {
            self.prune_registry_for(server_id);
            // `Arc::try_unwrap` recovers ownership of the client (needed for
            // the consuming `shutdown`); a live clone means an in-flight call
            // still holds it, in which case the drop-on-last-strong-ref tears
            // the handle down anyway.
            if let Ok(client) = Arc::try_unwrap(client) {
                client.shutdown().await;
            }
        }
    }

    /// Connect these servers at once. Each one's failure is its own: logged,
    /// never propagated.
    async fn connect_each(&self, ids: Vec<String>) {
        let futures = ids.into_iter().map(|id| async move {
            if let Err(e) = self.connect_server(&id).await {
                tracing::warn!("failed to connect mcp server {id}: {e}");
            }
        });
        futures::future::join_all(futures).await;
    }

    /// The start's connects: every enabled server, without letting one that
    /// doesn't answer hold up the engine.
    ///
    /// A remote server that is unreachable (a home server with the VPN off)
    /// takes 20 seconds or more to fail, and the engine used to answer nobody
    /// until it had. So this returns once the servers on this machine are
    /// connected, or after [`START_LOCAL_WAIT`], and the rest go on in the
    /// returned task. A turn that starts meanwhile gives them a moment
    /// ([`Self::wait_for_start`]).
    pub async fn connect_at_start(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let rows = match mcp_servers::list_servers(&self.pool).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("failed to list mcp servers: {e}");
                Vec::new()
            }
        };
        let (local, remote): (Vec<_>, Vec<_>) = rows
            .into_iter()
            .filter(|r| r.enabled != 0)
            .partition(|r| matches!(r.transport.as_str(), "stdio" | "in_process"));
        let ids = |rows: Vec<mcp_servers::MCPServerRow>| -> Vec<String> {
            rows.into_iter().map(|r| r.id).collect()
        };
        let (local, remote) = (ids(local), ids(remote));

        self.starting
            .send_replace(Some(tokio::time::Instant::now() + START_TURN_WAIT));
        let (local_tx, local_rx) = tokio::sync::oneshot::channel::<()>();
        let me = self.clone();
        let task = tokio::spawn(async move {
            let on_this_machine = async {
                me.connect_each(local).await;
                let _ = local_tx.send(());
            };
            tokio::join!(on_this_machine, me.connect_each(remote));
            me.starting.send_replace(None);
        });
        if tokio::time::timeout(START_LOCAL_WAIT, local_rx)
            .await
            .is_err()
        {
            tracing::warn!("an mcp server on this machine is slow to start; going on without it");
        }
        task
    }

    /// Wait for servers still being connected by the engine's start, so the
    /// first turn after it has their tools. Only up to [`START_TURN_WAIT`]
    /// after the start began, and not at all later.
    pub async fn wait_for_start(&self) {
        let mut starting = self.starting.subscribe();
        let Some(until) = *starting.borrow_and_update() else {
            return;
        };
        let _ = tokio::time::timeout_at(until, starting.wait_for(Option::is_none)).await;
    }

    fn note_reconnect_failure(&self, server_id: &str) {
        let attempts = {
            let mut entry = self
                .reconnect_failures
                .entry(server_id.to_string())
                .or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        // 5s, 10s, 20s … capped at 5 min.
        let backoff = RECONNECT_BASE_BACKOFF
            .saturating_mul(1u32 << attempts.saturating_sub(1).min(6))
            .min(RECONNECT_MAX_BACKOFF);
        self.reconnect_after
            .insert(server_id.to_string(), std::time::Instant::now() + backoff);
    }

    fn reconnect_is_due(&self, server_id: &str) -> bool {
        self.reconnect_after
            .get(server_id)
            .is_none_or(|t| std::time::Instant::now() >= *t)
    }

    /// One pass of the supervisor: retire servers whose transport has died,
    /// then try to bring back any `enabled` server that isn't connected.
    ///
    /// Before this existed, `connect_at_start` ran exactly once at boot: a server
    /// that crashed afterwards stayed in the map with its tools still in the
    /// registry and its DB row still reading `"connected"`, so the model kept
    /// being offered tools that could only ever fail, and the only recovery
    /// was a manual PATCH from the UI.
    pub async fn health_sweep(&self) {
        let dead: Vec<String> = self
            .servers
            .iter()
            .filter(|e| !e.value().is_transport_alive())
            .map(|e| e.key().clone())
            .collect();
        for id in dead {
            // Under the per-id connect lock: without it this could evict a
            // client a concurrent PATCH-triggered reconnect had *just*
            // installed, leaving the server down with its DB row saying
            // "connected".
            let lock = self.connect_lock_for(&id);
            let _guard = lock.lock().await;
            // Re-check now that we hold the lock — a reconnect may have
            // replaced the dead client while we were waiting.
            let still_dead = self
                .servers
                .get(&id)
                .is_some_and(|c| !c.value().is_transport_alive());
            if !still_dead {
                continue;
            }
            tracing::warn!("mcp server {id} transport closed; retiring its tools");
            let _ = mcp_servers::update_status(
                &self.pool,
                &id,
                "error",
                Some("transport closed unexpectedly"),
            )
            .await;
            // Prunes the registry immediately, so the very next turn stops
            // advertising this server's tools to the model.
            self.evict_stale(&id).await;
        }

        let rows = match mcp_servers::list_servers(&self.pool).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("mcp health sweep could not list servers: {e}");
                return;
            }
        };
        for row in rows {
            if row.enabled == 0 || self.servers.contains_key(&row.id) {
                continue;
            }
            if !self.reconnect_is_due(&row.id) {
                continue;
            }
            // Being connected right now (the start's own attempt, or a PATCH):
            // waiting for it here would hold up every other server's turn.
            if self.connect_lock_for(&row.id).try_lock().is_err() {
                continue;
            }
            match self.connect_server(&row.id).await {
                Ok(()) => tracing::info!("mcp server {} reconnected", row.id),
                Err(e) => tracing::debug!("mcp server {} still down: {e}", row.id),
            }
        }
    }

    /// Run `health_sweep` forever on `HEALTH_TICK`. The caller keeps the
    /// handle and aborts it at shutdown.
    pub fn spawn_health_watcher(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(HEALTH_TICK);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick fires immediately; skip it so this never races
            // the initial `connect_at_start`.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                self.health_sweep().await;
            }
        })
    }

    /// Sorted by tool name — feeds directly into the request-head tool-hints
    /// system message (`agent/context/builder.rs`), so a stable order here is
    /// required for LLM prompt-prefix caching to hit turn over turn. Without
    /// it, `tool_registry`'s `DashMap` iteration order (and, for a single
    /// server, whatever order that server's `tools/list` happened to return)
    /// is unspecified and can silently change between turns.
    pub fn list_tools(&self, server_id: Option<&str>) -> Vec<ToolDefinition> {
        let mut tools = match server_id {
            Some(id) => self
                .servers
                .get(id)
                .map(|c| c.tools().to_vec())
                .unwrap_or_default(),
            None => self
                .tool_registry
                .iter()
                .map(|e| e.value().clone())
                .collect(),
        };
        // Across apps a name can appear once per owner; the server id keeps
        // the order total, so repeat calls still agree.
        tools.sort_by(|a, b| (&a.name, &a.server_id).cmp(&(&b.name, &b.server_id)));
        tools
    }

    /// Register a server and its tools without connecting anything.
    ///
    /// Ownership is otherwise only ever recorded by a successful connect,
    /// which needs a real child process or endpoint. Cross-app visibility is
    /// exactly the property that must be tested, so it needs a way in.
    #[cfg(any(test, feature = "test-support"))]
    pub fn register_for_test(&self, server_id: &str, app_id: Option<&str>, tool_names: &[&str]) {
        self.server_app
            .insert(server_id.to_string(), app_id.map(str::to_string));
        for name in tool_names {
            self.tool_registry.insert(
                registry_key(app_id, name),
                ToolDefinition {
                    name: name.to_string(),
                    description: String::new(),
                    input_schema: serde_json::json!({"type": "object"}),
                    server_id: server_id.to_string(),
                },
            );
        }
    }

    /// Make a [`Self::register_for_test`] server one of the engine's own.
    #[cfg(any(test, feature = "test-support"))]
    pub fn mark_bundled_for_test(&self, server_id: &str) {
        self.in_process
            .insert(server_id.to_string(), server_id.to_string());
    }

    /// Drop the ownership record for `server_id` while leaving its tools in
    /// the registry -- the shape a mid-call eviction produces.
    #[cfg(any(test, feature = "test-support"))]
    pub fn forget_owner_for_test(&self, server_id: &str) {
        self.server_app.remove(server_id);
    }

    /// Whether `app_id` may see and call `server_id`.
    ///
    /// Shared servers (`app_id IS NULL`) are visible to everyone -- a user
    /// who configured one Anthropic key should not have to re-enter it per
    /// app. A server owned by another app is treated exactly as one that does
    /// not exist.
    fn server_visible_to(&self, server_id: &str, app_id: &str) -> bool {
        match self.server_app.get(server_id) {
            Some(owner) => match owner.value() {
                None => true,
                Some(owner) => owner == app_id,
            },
            // Not connected (or evicted mid-call): nothing to authorize.
            None => false,
        }
    }

    /// The tools `app_id` may use: its own servers' plus the shared pool's.
    ///
    /// This is what the agent loop advertises to the model. Sorted by name for
    /// the same prompt-prefix-caching reason as [`Self::list_tools`].
    pub fn list_tools_for_app(&self, app_id: &str) -> Vec<ToolDefinition> {
        // One entry per name: the app's own server wins over the shared pool's
        // when both advertise it, the same order `resolve_tool_for_app`
        // dispatches in.
        let mut by_name: std::collections::BTreeMap<String, (bool, ToolDefinition)> =
            std::collections::BTreeMap::new();
        for e in self.tool_registry.iter() {
            let (scope, name) = e.key();
            let own = scope == app_id;
            if !own && scope != SHARED_SCOPE {
                continue;
            }
            if !self.server_visible_to(&e.value().server_id, app_id) {
                continue;
            }
            match by_name.get(name) {
                Some((had_own, _)) if *had_own || !own => {}
                _ => {
                    by_name.insert(name.clone(), (own, e.value().clone()));
                }
            }
        }
        // BTreeMap order is by name: stable across calls, as the prompt-prefix
        // cache needs.
        by_name.into_values().map(|(_, t)| t).collect()
    }

    /// Who serves `server_id`: the engine or one of the app's bundled tool
    /// servers, or a server the user added (`agent::access`).
    pub fn origin_of(&self, server_id: &str) -> crate::agent::access::Origin {
        if self.in_process.contains_key(server_id) || self.chat_store_homes.contains_key(server_id)
        {
            return crate::agent::access::Origin::Bundled;
        }
        crate::agent::access::Origin::External {
            server_id: server_id.to_string(),
            name: self
                .server_names
                .get(server_id)
                .map(|n| n.value().clone())
                .unwrap_or_else(|| server_id.to_string()),
        }
    }

    /// [`Self::origin_of`] the tool `app_id` gets by calling `tool_name`. A
    /// name nobody serves is the engine's to answer.
    pub fn origin_for_app(&self, app_id: &str, tool_name: &str) -> crate::agent::access::Origin {
        match self.resolve_tool_for_app(app_id, tool_name) {
            Some(tool) => self.origin_of(&tool.server_id),
            None => crate::agent::access::Origin::Bundled,
        }
    }

    /// The tool `app_id` calls when it uses `name`: its own server's, else the
    /// shared pool's. `None` when neither exists or the owning server is no
    /// longer connected.
    /// Whether `tool_name`, as `app_id` would call it, is served by the
    /// engine's own in-process `builtin` server (`builtin::connect`), not by
    /// a same-named tool of another server.
    pub fn tool_is_builtin(&self, app_id: &str, tool_name: &str, builtin: &str) -> bool {
        self.resolve_tool_for_app(app_id, tool_name)
            .is_some_and(|tool| {
                self.in_process
                    .get(&tool.server_id)
                    .is_some_and(|name| name.value() == builtin)
            })
    }

    fn resolve_tool_for_app(&self, app_id: &str, name: &str) -> Option<ToolDefinition> {
        [app_id, SHARED_SCOPE].into_iter().find_map(|scope| {
            let tool = self
                .tool_registry
                .get(&(scope.to_string(), name.to_string()))
                .map(|e| e.value().clone())?;
            self.server_visible_to(&tool.server_id, app_id)
                .then_some(tool)
        })
    }

    /// [`Self::execute_tool`], but refusing to dispatch to a server `app_id`
    /// cannot see.
    ///
    /// The registry is a flat namespace in which a later server shadows an
    /// earlier one of the same name. That was harmless while one client owned
    /// the daemon; with several, resolving a name to a server the caller
    /// cannot see would let app A run app B's tool. Such a call is reported as
    /// an unknown tool -- the same answer B's tool not existing would give, so
    /// the response does not disclose that it exists.
    ///
    /// `chat` is the chat folder the call works in (`sandbox::tool_scope`),
    /// handed to Kitty's own tool servers only.
    pub async fn execute_tool_for_app(
        &self,
        app_id: &str,
        tool_name: &str,
        args: &Value,
        timeout: Option<Duration>,
        scope: crate::agent::sandbox::CallScope<'_>,
    ) -> ToolResult {
        let Some(tool) = self.resolve_tool_for_app(app_id, tool_name) else {
            return error_result(tool_name, format!("[Unknown tool: {tool_name}]"));
        };
        self.dispatch(tool, args, timeout, scope).await
    }

    /// The chat folders `scope` has under each of `app_id`'s servers that
    /// keep files per chat (its own and the shared pool's): what a session of
    /// that chat is allowed besides its own folders.
    pub fn chat_store_dirs(&self, app_id: &str, scope: &str) -> Vec<String> {
        let homes: Vec<std::path::PathBuf> = self
            .chat_store_homes
            .iter()
            .filter(|e| {
                self.server_app
                    .get(e.key())
                    .is_some_and(|owner| match owner.value() {
                        Some(owner) => owner == app_id,
                        None => true,
                    })
            })
            .map(|e| e.value().clone())
            .collect();
        crate::agent::sandbox::chat_store_dirs(homes.iter().map(|h| h.as_path()), scope)
    }

    /// Remove a chat's folders under every server that keeps them, once no
    /// session works in that chat any more. Best-effort: a folder that cannot
    /// be removed now is left, and harms nothing but disk space.
    pub fn remove_chat_store(&self, scope: &str) {
        let homes: Vec<std::path::PathBuf> = self
            .chat_store_homes
            .iter()
            .map(|e| e.value().clone())
            .collect();
        for dir in crate::agent::sandbox::chat_store_dirs(homes.iter().map(|h| h.as_path()), scope)
        {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => tracing::debug!(dir, "removed a deleted chat's tool folder"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(dir, error = %e, "could not remove a chat's tool folder"),
            }
        }
    }

    /// Clear the downloads and saved searches (`sandbox::CHAT_CACHE_DIRS`) of
    /// every chat whose sessions have all been idle for `idle`, under every
    /// connected server that keeps files per chat. Measures all scopes in one
    /// grouped SQL query, runs directory scans on a blocking thread, and skips
    /// folders containing recently modified files (prevents TOCTOU deletion of
    /// brand-new downloads when a chat just resumed).
    pub async fn sweep_idle_chat_caches(&self, idle: Duration) -> usize {
        const CLEAR_GRACE: Duration = Duration::from_secs(15 * 60);
        let mut homes: Vec<std::path::PathBuf> = self
            .chat_store_homes
            .iter()
            .map(|e| e.value().clone())
            .collect();
        homes.sort();
        homes.dedup();
        if homes.is_empty() {
            return 0;
        }
        let idle_map = match sessions::tool_scope_idle_secs_all(&self.pool).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(error = %e, "could not measure idle times for chat cache sweep");
                return 0;
            }
        };
        let idle_secs = idle.as_secs();
        tokio::task::spawn_blocking(move || {
            let mut cleared = 0usize;
            let now = std::time::SystemTime::now();
            for home in homes {
                let root = home.join(crate::agent::sandbox::CHAT_STORES_DIR);
                let Ok(entries) = std::fs::read_dir(&root) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let Some(scope) = entry.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    if let Some(&s) = idle_map.get(&scope) {
                        if (s as u64) < idle_secs {
                            continue;
                        }
                    }
                    let cache_dirs: Vec<std::path::PathBuf> = crate::agent::sandbox::CHAT_CACHE_DIRS
                        .iter()
                        .map(|d| entry.path().join(d))
                        .filter(|d| d.is_dir())
                        .collect();
                    if cache_dirs.is_empty() {
                        continue;
                    }
                    // Skip if any file inside was touched within CLEAR_GRACE.
                    let has_recent = cache_dirs.iter().any(|dir| {
                        std::fs::read_dir(dir)
                            .ok()
                            .into_iter()
                            .flatten()
                            .flatten()
                            .any(|f| {
                                f.metadata()
                                    .and_then(|m| m.modified())
                                    .ok()
                                    .and_then(|mt| now.duration_since(mt).ok())
                                    .is_some_and(|age| age < CLEAR_GRACE)
                            })
                    });
                    if has_recent {
                        continue;
                    }
                    let removed = cache_dirs
                        .iter()
                        .filter(|d| match std::fs::remove_dir_all(d) {
                            Ok(()) => true,
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                            Err(e) => {
                                tracing::warn!(dir = %d.display(), error = %e, "could not clear an idle chat's downloads");
                                false
                            }
                        })
                        .count();
                    if removed > 0 {
                        tracing::debug!(scope, "cleared an idle chat's downloads and saved searches");
                        cleared += 1;
                    }
                }
            }
            cleared
        })
        .await
        .unwrap_or(0)
    }

    /// Run [`Self::sweep_idle_chat_caches`] now and then every hour.
    pub fn spawn_chat_cache_sweeper(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(CHAT_CACHE_TICK);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let n = self
                    .sweep_idle_chat_caches(crate::agent::sandbox::CHAT_CACHE_IDLE)
                    .await;
                if n > 0 {
                    tracing::info!("cleared the downloads of {n} chat(s) idle for a day");
                }
            }
        })
    }

    /// Whether `app_id` can currently use a tool named `name`: its own server's
    /// or the shared pool's, exactly what [`Self::execute_tool_for_app`] would
    /// dispatch to. Two `DashMap` lookups, not a registry scan, and never another
    /// app's tool — the Adaptive Pathway turn hooks gate on the AP MCP server
    /// being connected without a full `list_tools` round-trip per tool call.
    pub fn has_tool(&self, app_id: &str, name: &str) -> bool {
        self.resolve_tool_for_app(app_id, name).is_some()
    }

    /// Never returns an `Err` — every failure mode (unknown tool, server not
    /// connected, invalid args, timeout, transport/protocol error) is encoded
    /// as `ToolResult { is_error: true, .. }`. Callers run tool calls
    /// concurrently and one failure must not cancel its siblings.
    pub async fn execute_tool(
        &self,
        tool_name: &str,
        args: &Value,
        timeout: Option<Duration>,
    ) -> ToolResult {
        // Unscoped: the shared pool's tool if there is one, else any app's.
        // Callers that act for an app use `execute_tool_for_app`.
        let found = self
            .tool_registry
            .get(&(SHARED_SCOPE.to_string(), tool_name.to_string()))
            .map(|e| e.value().clone())
            .or_else(|| {
                self.tool_registry
                    .iter()
                    .filter(|e| e.key().1 == tool_name)
                    .map(|e| e.value().clone())
                    .min_by(|a, b| a.server_id.cmp(&b.server_id))
            });
        let Some(tool) = found else {
            return error_result(tool_name, format!("[Unknown tool: {tool_name}]"));
        };
        self.dispatch(tool, args, timeout, Default::default()).await
    }

    /// Run `tool` on the server that advertised it.
    async fn dispatch(
        &self,
        tool: ToolDefinition,
        args: &Value,
        timeout: Option<Duration>,
        scope: crate::agent::sandbox::CallScope<'_>,
    ) -> ToolResult {
        let tool_name = tool.name.as_str();

        // Precedence: an explicit caller override, else the server's own
        // configured `timeout_s`, else the daemon default. Callers pass
        // `None` today, so in practice this is the per-server setting.
        let timeout = timeout
            .or_else(|| self.server_timeouts.get(&tool.server_id).map(|d| *d))
            .unwrap_or(DEFAULT_TOOL_TIMEOUT);

        // Numbers and booleans sent as text ("200") are converted to the
        // schema's types first; what the server receives is the converted
        // form (`mcp::tools::coerce_tool_args`).
        let coerced = crate::mcp::tools::coerce_tool_args(&tool, args);
        if coerced.is_some() {
            tracing::debug!(tool = tool_name, "converted text arguments to the schema's types");
        }
        let args = coerced.as_ref().unwrap_or(args);
        if let Err(msg) = validate_tool_args(&tool, args) {
            let detail = crate::mcp::tools::json_string_parse_hint(&tool, args)
                .unwrap_or(msg);
            return error_result(
                tool_name,
                format!("[Invalid arguments for tool '{tool_name}': {detail}]"),
            );
        }

        // Clone the client handle (an `Arc`) out of the map and drop the
        // DashMap guard before awaiting — the call can run for up to
        // `DEFAULT_TOOL_TIMEOUT`, and holding the shard lock across it would
        // block every sibling tool call sharing that shard.
        let Some(client) = self.servers.get(&tool.server_id).map(|c| c.value().clone()) else {
            return error_result(
                tool_name,
                format!("[Server for tool '{tool_name}' is not connected]"),
            );
        };

        // The chat a Kitty tool server files this call under. Whatever the
        // model put under that name is dropped first: only the engine says
        // which chat a call belongs to.
        let scoped;
        let args = if self.chat_store_homes.contains_key(&tool.server_id) {
            scoped = with_scope_args(tool_name, args, scope);
            &scoped
        } else {
            args
        };

        client.execute_tool(tool_name, args, timeout).await
    }

    pub async fn disconnect_server(&self, server_id: &str) {
        let lock = self.connect_lock_for(server_id);
        let _guard = lock.lock().await;
        self.server_timeouts.remove(server_id);
        self.chat_store_homes.remove(server_id);
        self.in_process.remove(server_id);
        self.server_app.remove(server_id);
        if let Some((_, client)) = self.servers.remove(server_id) {
            self.prune_registry_for(server_id);
            if let Ok(client) = Arc::try_unwrap(client) {
                client.shutdown().await;
            }
        }
        let _ = mcp_servers::update_status(&self.pool, server_id, "disconnected", None).await;
    }

    pub async fn disconnect_all(&self) {
        let ids: Vec<String> = self.servers.iter().map(|e| e.key().clone()).collect();
        for id in ids {
            self.disconnect_server(&id).await;
        }
    }
}

fn error_result(tool_name: &str, content: String) -> ToolResult {
    ToolResult {
        content,
        tool_call_id: format!(
            "{tool_name}_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ),
        duration_ms: 0,
        output_size_bytes: 0,
        is_error: true,
        truncated: false,
        images: Vec::new(),
    }
}

/// Give a stdio server owned by an app its own `KITTY_PLUGIN_HOME`.
///
/// `kitty-tools` resolves its home **once per process** from the environment
/// (`plugins/kitty-doc/src/paths.rs`), and everything it keeps -- the
/// scratchpad, the extract-once document cache -- hangs off that. Two apps
/// sharing one connection would therefore share a scratchpad, which is
/// somewhere between surprising and a data leak.
///
/// Pointing each app's child at `apps/<app_id>/plugin-home` fixes it for the
/// case that matters, because a stdio server is a separate process per row and
/// so can have a separate environment.
///
/// **Windows only, by design.** The in-process transport Android uses cannot
/// do this -- one process, one environment -- but Android hosts exactly one
/// app, so process-global *is* app-scoped there. This is a deliberate platform
/// difference, not deferred work.
///
/// A shared server (`app_id IS NULL`) keeps the daemon's own environment: it
/// belongs to no app, so there is no per-app home to give it.
fn scoped_env(
    data_dir: &std::path::Path,
    app_id: Option<&str>,
    env: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    let (Some(app_id), false) = (app_id, data_dir.as_os_str().is_empty()) else {
        return env;
    };
    let home = data_dir.join("apps").join(app_id).join("plugin-home");
    // Best-effort: a server whose home cannot be created still starts, it just
    // falls back to the process default rather than failing to connect.
    let _ = std::fs::create_dir_all(&home);

    let mut map = match env {
        Some(serde_json::Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    // Only when the row has not set one itself: an explicit value in the
    // server's own config is the operator speaking, and outranks this default.
    map.entry("KITTY_PLUGIN_HOME".to_string())
        .or_insert_with(|| serde_json::Value::String(home.to_string_lossy().into_owned()));

    // `KITTY_PLUGIN_HOME` scopes the server's own *storage*. It must not also
    // be the only tree the server will read: narrowing it to a per-app folder
    // (above) put the session's chat directory outside the file tools'
    // boundary, so the model was told by its system prompt to read attached
    // files from a path every reader then rejected as outside home.
    //
    // These two grant the rest. The static half — the user's home directory,
    // the OS temp directory, and the daemon's own data root — cannot change
    // for the life of the child, so it travels in the environment.
    map.entry(kitty_grants::ALLOWED_DIRS_ENV.to_string())
        .or_insert_with(|| serde_json::Value::String(kitty_grants::static_allowed_dirs(data_dir)));
    // The volatile half — attached files and chosen working folders — is
    // per-session and accumulates mid-turn, so it cannot: one stdio server is
    // shared by every session and its environment is fixed at spawn. The
    // daemon rewrites this file (see `kitty_grants::publish`) and the child
    // re-reads it when it changes.
    map.entry(kitty_grants::ALLOWED_DIRS_FILE_ENV.to_string())
        .or_insert_with(|| {
            serde_json::Value::String(
                kitty_grants::grants_file(data_dir, app_id)
                    .to_string_lossy()
                    .into_owned(),
            )
        });
    Some(serde_json::Value::Object(map))
}

/// The plugin home of a server that keeps files per chat, or `None` for any
/// other server. Its environment's `KITTY_PLUGIN_HOME` (the per-app home
/// `scoped_env` gave it, or the row's own), else the home the server itself
/// would fall back to.
fn chat_store_home(config: &MCPServerConfig) -> Option<std::path::PathBuf> {
    let name = match config.transport {
        TransportType::InProcess => config.command.as_deref().unwrap_or(&config.name),
        TransportType::Stdio => config.name.as_str(),
        // One reached over the network is somebody else's, whatever its name.
        _ => return None,
    };
    if !crate::agent::sandbox::CHAT_STORE_SERVERS.contains(&name) {
        return None;
    }
    config
        .env
        .as_ref()
        .and_then(|env| env.get("KITTY_PLUGIN_HOME"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(crate::agent::sandbox::home_dir)
}

/// `args` with the hidden arguments set from `scope`, or removed when it says
/// nothing: the chat for every tool, and for a scrape whether the session can
/// open a saved page.
fn with_scope_args(
    tool_name: &str,
    args: &Value,
    scope: crate::agent::sandbox::CallScope<'_>,
) -> Value {
    let mut args = args.clone();
    if let Some(obj) = args.as_object_mut() {
        obj.remove(crate::agent::sandbox::CHAT_ARG);
        obj.remove(crate::agent::sandbox::DOCS_ARG);
        if scope.docs && tool_name == "lean_web_scrape" {
            obj.insert(
                crate::agent::sandbox::DOCS_ARG.to_string(),
                Value::Bool(true),
            );
        }
        if let Some(chat) = scope.chat {
            obj.insert(
                crate::agent::sandbox::CHAT_ARG.to_string(),
                Value::String(crate::agent::sandbox::safe_scope(chat)),
            );
        }
    }
    args
}

fn row_to_config(row: &mcp_servers::MCPServerRow, data_dir: &std::path::Path) -> MCPServerConfig {
    let transport = match row.transport.as_str() {
        "stdio" => TransportType::Stdio,
        "sse" => TransportType::Sse,
        "in_process" => TransportType::InProcess,
        _ => TransportType::StreamableHttp,
    };
    MCPServerConfig {
        id: row.id.clone(),
        name: row.name.clone(),
        transport,
        command: row.command.clone(),
        args: row.args.as_ref().and_then(|s| serde_json::from_str(s).ok()),
        url: row.url.clone(),
        env: scoped_env(
            data_dir,
            row.app_id.as_deref(),
            row.env.as_ref().and_then(|s| serde_json::from_str(s).ok()),
        ),
        headers: row
            .headers
            .as_ref()
            .and_then(|s| serde_json::from_str(s).ok())
            .map(decrypt_headers_value),
        // A non-positive stored value is meaningless as a timeout; treat it
        // as "unset" rather than as an instantly-expiring call.
        timeout_s: row.timeout_s.filter(|s| *s > 0).map(|s| s as u64),
        status: row.status.clone(),
        error_message: row.error_message.clone(),
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

/// Decrypt every value in a parsed `headers` object — the single chokepoint
/// feeding both `mcp/client.rs` and `mcp/sse_transport.rs`, so neither of
/// those needs to know encryption exists. `decrypt` itself transparently
/// passes through legacy-plaintext values, so this is safe to run
/// unconditionally on whatever's stored.
fn decrypt_headers_value(headers: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(obj) = headers else {
        return headers;
    };
    let decrypted: serde_json::Map<String, serde_json::Value> = obj
        .into_iter()
        .map(|(k, v)| {
            let v = match v.as_str() {
                Some(s) => serde_json::json!(crate::crypto::decrypt(s)),
                None => v,
            };
            (k, v)
        })
        .collect();
    serde_json::Value::Object(decrypted)
}

#[cfg(test)]
mod scoped_env_tests {
    use super::{chat_store_home, scoped_env, with_scope_args, MCPServerConfig, TransportType};
    use crate::agent::sandbox::CallScope;
    use serde_json::json;

    fn home_of(v: &Option<serde_json::Value>) -> Option<String> {
        v.as_ref()?
            .get("KITTY_PLUGIN_HOME")?
            .as_str()
            .map(str::to_owned)
    }

    #[test]
    fn only_kittys_tool_servers_keep_chat_folders() {
        let config =
            |name: &str, transport: TransportType, command: Option<&str>| MCPServerConfig {
                id: "s".into(),
                name: name.into(),
                transport,
                command: command.map(str::to_string),
                args: None,
                url: None,
                env: Some(json!({"KITTY_PLUGIN_HOME": "/apps/kitty/plugin-home"})),
                headers: None,
                timeout_s: None,
                status: String::new(),
                error_message: None,
                created_at: None,
                updated_at: None,
            };
        assert_eq!(
            chat_store_home(&config("kitty-web", TransportType::Stdio, Some("x.exe"))),
            Some(std::path::PathBuf::from("/apps/kitty/plugin-home"))
        );
        // On Android the row's command names the built-in.
        assert!(
            chat_store_home(&config("web", TransportType::InProcess, Some("kitty-web"))).is_some()
        );
        assert_eq!(
            chat_store_home(&config("github", TransportType::Stdio, Some("gh"))),
            None
        );
        // A server on the network that borrows the name is not Kitty's.
        assert_eq!(
            chat_store_home(&config("kitty-web", TransportType::StreamableHttp, None)),
            None
        );
    }

    /// Only the engine names the chat: a value the model supplied is dropped,
    /// and replaced when there is a chat.
    #[test]
    fn the_chat_argument_is_the_engines_alone() {
        let forged = json!({"url": "u", "_kitty_chat": "someone-elses", "_kitty_docs": true});
        let sent = |tool, chat, docs| with_scope_args(tool, &forged, CallScope { chat, docs });
        assert_eq!(sent("lean_web_scrape", None, false), json!({"url": "u"}));
        assert_eq!(
            sent("lean_web_scrape", Some("mine"), false),
            json!({"url": "u", "_kitty_chat": "mine"})
        );
        // Whether the session can open a saved page is for a scrape only.
        assert_eq!(sent("lean_web_search", None, true), json!({"url": "u"}));
        assert_eq!(
            sent("lean_web_scrape", None, true),
            json!({"url": "u", "_kitty_docs": true})
        );
        // A scope is always a plain folder name by the time it is sent.
        let sent = with_scope_args(
            "lean_web_scrape",
            &json!({}),
            CallScope {
                chat: Some("../../x"),
                docs: false,
            },
        );
        let scope = sent["_kitty_chat"].as_str().unwrap();
        assert!(!scope.contains('/') && !scope.contains('.'), "{scope}");
    }

    #[test]
    fn two_apps_get_different_plugin_homes() {
        // The isolation this exists for: `kitty-tools` resolves its home once
        // per process, so a shared home means a shared scratchpad.
        let dir = tempfile::tempdir().unwrap();
        let a = scoped_env(dir.path(), Some("app-a"), None);
        let b = scoped_env(dir.path(), Some("app-b"), None);
        assert_ne!(home_of(&a), home_of(&b));
        assert!(home_of(&a).unwrap().contains("app-a"));
    }

    #[test]
    fn a_shared_server_keeps_the_daemon_environment() {
        // It belongs to no app, so there is no per-app home to give it.
        let dir = tempfile::tempdir().unwrap();
        assert!(scoped_env(dir.path(), None, None).is_none());
    }

    #[test]
    fn an_explicit_value_in_the_row_wins() {
        // An operator who set this by hand outranks our default.
        let dir = tempfile::tempdir().unwrap();
        let env = Some(json!({"KITTY_PLUGIN_HOME": "/operator/choice"}));
        assert_eq!(
            home_of(&scoped_env(dir.path(), Some("app-a"), env)),
            Some("/operator/choice".to_string())
        );
    }

    #[test]
    fn other_env_entries_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let out = scoped_env(dir.path(), Some("app-a"), Some(json!({"FOO": "bar"}))).unwrap();
        assert_eq!(out["FOO"], "bar");
        assert!(out.get("KITTY_PLUGIN_HOME").is_some());
    }

    #[test]
    fn an_empty_data_dir_changes_nothing() {
        // Tests and in-process hosts pass no data dir; they must be untouched.
        let env = Some(json!({"FOO": "bar"}));
        let out = scoped_env(std::path::Path::new(""), Some("app-a"), env.clone());
        assert_eq!(out, env);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.to_string(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            server_id: "srv".to_string(),
        }
    }

    #[tokio::test]
    async fn list_tools_is_sorted_and_stable_across_calls() {
        let pool = test_pool().await;
        let manager = MCPManager::new(pool, None);
        // Insert in deliberately shuffled order.
        for name in ["zebra", "alpha", "mike"] {
            manager
                .tool_registry
                .insert(registry_key(None, name), tool(name));
        }

        let first: Vec<String> = manager
            .list_tools(None)
            .into_iter()
            .map(|t| t.name)
            .collect();
        let second: Vec<String> = manager
            .list_tools(None)
            .into_iter()
            .map(|t| t.name)
            .collect();

        assert_eq!(first, vec!["alpha", "mike", "zebra"]);
        assert_eq!(
            first, second,
            "tool order must be identical across repeat calls"
        );
    }

    /// A server that never answers (here: a listener that accepts and stays
    /// silent) must not hold up the engine's start, and a turn waits for it
    /// only briefly.
    #[tokio::test]
    async fn an_unanswering_remote_server_does_not_hold_up_the_start() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = silent.local_addr().unwrap().port();
        let pool = test_pool().await;
        for (id, transport) in [("remote", "streamable_http"), ("plan", "in_process")] {
            mcp_servers::create_server(&pool, id, id, transport, None)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE mcp_servers SET url = ?, enabled = 1 WHERE id = 'remote'")
            .bind(format!("http://127.0.0.1:{port}/mcp"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE mcp_servers SET command = 'plan', enabled = 1 WHERE id = 'plan'")
            .execute(&pool)
            .await
            .unwrap();
        let manager = Arc::new(MCPManager::new(pool, None));

        let started = std::time::Instant::now();
        let task = manager.connect_at_start().await;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the start waited for the remote server"
        );
        assert!(
            manager.servers.contains_key("plan"),
            "the server on this machine is ready when the start returns"
        );
        assert!(!manager.servers.contains_key("remote"));
        assert!(!task.is_finished(), "the remote connect goes on");

        // The health sweep leaves the attempt in progress alone.
        tokio::time::timeout(Duration::from_secs(2), manager.health_sweep())
            .await
            .expect("the sweep must not queue behind the start's connect");

        manager.wait_for_start().await;
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_secs(4) && waited < Duration::from_secs(8),
            "a turn waits a moment, then goes ahead: {waited:?}"
        );
        let again = std::time::Instant::now();
        manager.wait_for_start().await;
        assert!(again.elapsed() < Duration::from_millis(100));
        task.abort();
    }

    #[tokio::test]
    async fn a_turn_does_not_wait_when_nothing_is_being_connected() {
        let manager = Arc::new(MCPManager::new(test_pool().await, None));
        manager.wait_for_start().await;
        manager.connect_at_start().await.await.unwrap();
        assert!(manager.starting.borrow().is_none());
    }

    /// Regression (WS3-4): a successful reconnect must prune the previous
    /// tool set for that server — tools the server no longer advertises
    /// otherwise linger in the flat registry forever.
    #[tokio::test]
    async fn prune_registry_for_drops_only_that_servers_tools() {
        let pool = test_pool().await;
        let manager = MCPManager::new(pool, None);
        for (name, server) in [
            ("a_tool", "srv-a"),
            ("a2_tool", "srv-a"),
            ("b_tool", "srv-b"),
        ] {
            manager.tool_registry.insert(
                registry_key(None, name),
                ToolDefinition {
                    name: name.to_string(),
                    description: String::new(),
                    input_schema: serde_json::json!({}),
                    server_id: server.to_string(),
                },
            );
        }

        manager.prune_registry_for("srv-a");

        let names: Vec<String> = manager
            .tool_registry
            .iter()
            .map(|e| e.key().1.clone())
            .collect();
        assert!(!names.contains(&"a_tool".to_string()));
        assert!(!names.contains(&"a2_tool".to_string()));
        assert!(names.contains(&"b_tool".to_string()));
    }

    /// The wiring bug this covers, and why the existing coverage missed it.
    ///
    /// `mcp::builtin`'s own tests call `connect` directly and hand it an engine
    /// they built themselves, so they prove the `pathway` arm works but say
    /// nothing about whether anything ever supplies it one. Production did not:
    /// `MCPManager` was constructed with `pathway: None` and had no route to
    /// `PluginHost`, so every boot refused the row with "the behavioral-memory
    /// engine is disabled" and the model silently lost `record`/`forget` —
    /// while recall, which reaches the host directly, kept working and hid it.
    ///
    /// This goes through `connect_server`, which is the path that was broken.
    #[tokio::test]
    async fn the_pathway_row_connects_through_the_manager_via_the_plugin_host() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO mcp_servers (id, name, transport, command, app_id, enabled) \
             VALUES ('srv-pathway', 'pathway', 'in_process', 'pathway', 'app-1', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let manager = MCPManager::new(pool.clone(), None);
        // Enabled by default, so `pathway_for` opens an engine for `app-1`
        // rather than declining — the same answer a user with memory switched
        // on gets.
        manager.attach_plugins(Arc::new(crate::plugins::PluginHost::new(
            pool.clone(),
            std::env::temp_dir().join(format!("bt-pathway-test-{}", uuid::Uuid::new_v4())),
            true,
            adaptive_pathway::config::Config::default(),
            None,
            Arc::new(crate::agent::summarizer_chain::SummarizerChain::new(
                None,
                Arc::new(crate::provider::router::ProviderRouter::new(
                    crate::config::CacheConfig::default(),
                )),
                crate::config::SummarizerConfig::default(),
            )),
        )));

        manager
            .connect_server("srv-pathway")
            .await
            .expect("the pathway row must connect once the plugin host is attached");

        let names: Vec<String> = manager
            .tool_registry
            .iter()
            .map(|e| e.key().1.clone())
            .collect();
        for tool in super::super::builtin::PATHWAY_TOOLS {
            assert!(
                names.contains(&tool.to_string()),
                "{tool} should be callable; registry holds {names:?}"
            );
        }
    }

    /// A chat's downloads and saved searches go once every session working
    /// in it has been idle long enough; a busy chat's stay, and so does the
    /// rest of an idle chat's folder.
    #[tokio::test]
    async fn an_idle_chats_downloads_are_cleared_and_a_busy_ones_kept() {
        let pool = test_pool().await;
        for (id, meta, age) in [
            ("idle", "{}", "-2 days"),
            ("busy", "{}", "-3 days"),
            ("busy-delegate", r#"{"tool_scope":"busy"}"#, "-1 minutes"),
        ] {
            sqlx::query(
                "INSERT INTO sessions (id, name, status, metadata, updated_at) \
                 VALUES (?, ?, 'active', ?, datetime('now', ?))",
            )
            .bind(id)
            .bind(id)
            .bind(meta)
            .bind(age)
            .execute(&pool)
            .await
            .unwrap();
        }
        let home = std::env::temp_dir().join(format!("bt-chat-sweep-{}", uuid::Uuid::new_v4()));
        let chats = home.join(crate::agent::sandbox::CHAT_STORES_DIR);
        for chat in ["idle", "busy", "gone"] {
            std::fs::create_dir_all(chats.join(chat).join("downloads")).unwrap();
            std::fs::create_dir_all(chats.join(chat).join("searches")).unwrap();
            std::fs::write(chats.join(chat).join("downloads").join("a.pdf"), b"x").unwrap();
            std::fs::write(chats.join(chat).join("download-sources.jsonl"), b"{}\n").unwrap();
            // Written an hour ago: the sweep leaves alone a file touched in
            // the last 15 minutes (a download the running turn just made).
            let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
            std::fs::File::options()
                .write(true)
                .open(chats.join(chat).join("downloads").join("a.pdf"))
                .unwrap()
                .set_modified(hour_ago)
                .unwrap();
        }
        let manager = MCPManager::new(pool.clone(), None);
        manager
            .chat_store_homes
            .insert("srv-web".into(), home.clone());
        manager
            .chat_store_homes
            .insert("srv-tools".into(), home.clone());

        assert_eq!(
            manager
                .sweep_idle_chat_caches(Duration::from_secs(24 * 3600))
                .await,
            2
        );
        for chat in ["idle", "gone"] {
            assert!(!chats.join(chat).join("downloads").exists(), "{chat}");
            assert!(!chats.join(chat).join("searches").exists(), "{chat}");
            assert!(
                chats.join(chat).join("download-sources.jsonl").exists(),
                "{chat}"
            );
        }
        assert!(
            chats.join("busy").join("downloads").join("a.pdf").exists(),
            "its delegate worked a minute ago"
        );
        assert_eq!(
            manager
                .sweep_idle_chat_caches(Duration::from_secs(24 * 3600))
                .await,
            0
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The plan tool skips approval only as the engine's own: a server that
    /// shadows the name later is not trusted for it.
    #[tokio::test]
    async fn only_the_engines_own_plan_tool_counts_as_builtin() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO mcp_servers (id, name, transport, command, app_id, enabled) \
             VALUES ('srv-plan', 'plan', 'in_process', 'plan', 'app-1', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let manager = MCPManager::new(pool.clone(), None);
        manager
            .connect_server("srv-plan")
            .await
            .expect("the plan row connects");
        assert!(manager.tool_is_builtin("app-1", "plan", "plan"));
        assert!(
            !manager.tool_is_builtin("app-2", "plan", "plan"),
            "another app cannot see it"
        );

        manager.register_for_test("srv-other", Some("app-1"), &["plan"]);
        assert!(
            !manager.tool_is_builtin("app-1", "plan", "plan"),
            "a same-named tool of another server is not the engine's"
        );
        manager.disconnect_server("srv-plan").await;
        assert!(!manager.tool_is_builtin("app-1", "plan", "plan"));
    }

    /// The same contract for `memorabilia`, built the way `run()` builds it:
    /// the engine comes from the attached host, not from a test that hands
    /// `connect` one directly -- which is exactly the blind spot that let the
    /// pathway arm stay broken in production while its own tests passed.
    #[tokio::test]
    async fn the_memorabilia_row_connects_through_the_manager_via_its_host() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO mcp_servers (id, name, transport, command, app_id, enabled)              VALUES ('srv-mem', 'memorabilia', 'in_process', 'memorabilia', 'app-1', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let manager = MCPManager::new(pool.clone(), None);
        manager.attach_memorabilia(Arc::new(crate::plugins::MemorabiliaHost::new(
            pool.clone(),
            std::env::temp_dir().join(format!("bt-mem-test-{}", uuid::Uuid::new_v4())),
            true,
            "memorabilia.db".to_string(),
            60,
            None,
            String::new(),
            Arc::new(crate::agent::summarizer_chain::SummarizerChain::new(
                None,
                Arc::new(crate::provider::router::ProviderRouter::new(
                    crate::config::CacheConfig::default(),
                )),
                crate::config::SummarizerConfig::default(),
            )),
        )));

        manager
            .connect_server("srv-mem")
            .await
            .expect("the memorabilia row must connect once its host is attached");
        let names: Vec<String> = manager
            .tool_registry
            .iter()
            .map(|e| e.key().1.clone())
            .collect();
        for tool in ["memorabilia_search", "memorabilia_read_item"] {
            assert!(names.contains(&tool.to_string()), "{tool} missing from {names:?}");
        }
    }

    /// The other half of the same contract: with no host attached the manager
    /// falls back to its constructor argument, so a host that genuinely owns
    /// one engine still works and a host with neither still refuses cleanly
    /// rather than connecting a server whose tools would all fail.
    #[tokio::test]
    async fn a_pathway_row_with_no_engine_anywhere_still_refuses() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO mcp_servers (id, name, transport, command, app_id, enabled) \
             VALUES ('srv-pathway', 'pathway', 'in_process', 'pathway', 'app-1', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let manager = MCPManager::new(pool, None);
        assert!(manager.connect_server("srv-pathway").await.is_err());
    }
}

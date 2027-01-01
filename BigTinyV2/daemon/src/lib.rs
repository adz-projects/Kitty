pub mod agent;
pub mod cartridges;
pub mod config;
pub mod discovery;
pub mod crypto;
pub mod memory_guard;
pub mod embed_priority;
pub mod log_rotate;
pub mod decider;
pub mod embed_cache;
pub mod env_contract;
pub mod error;
pub mod google;
pub mod hitl;
pub mod import;
#[cfg(feature = "litert-embed")]
pub mod litert;
pub mod llama;
pub mod local_prompt;
pub mod mcp;
pub mod models;
pub mod network;
pub mod overnight;
pub mod plan;
pub mod plugins;
pub mod private_fs;
pub mod provider;
pub mod routes;
pub mod schedule_draft;
pub mod scheduler;
pub mod ssh_draft;
pub mod server;
pub mod specialists;
pub mod tidy;
pub mod storage;
#[cfg(windows)]
mod win_counters;

use std::sync::Arc;

use tower_http::catch_panic::CatchPanicLayer;
use tower_http::cors::CorsLayer;

use agent::summarizer_chain::SummarizerChain;
use agent::Agent;
use config::BigTinyConfig;
use error::DaemonError;
use hitl::manager::HITLManager;
use mcp::MCPManager;
use provider::router::ProviderRouter;
use scheduler::Scheduler;

/// Everything the CLI entry point (or an embedding host, e.g. Kitty's Rust
/// core linking this crate directly instead of spawning a subprocess) needs
/// to hand `run()` beyond the config file itself.
#[derive(Default)]
pub struct RunOptions {
    pub host: String,
    /// Port to bind. `0` asks the OS for an ephemeral port — pair this with
    /// `ready_tx` to learn which one was actually chosen, since nothing else
    /// reports it back.
    pub port: u16,
    pub db_path: String,
    pub secret: Option<String>,
    /// When `true`, a `None` secret is treated as a misconfiguration and
    /// every `/api/*` route except `/api/health` is denied, rather than
    /// running unauthenticated. Loopback is not process-private on every
    /// platform (notably Android, where any app holding `INTERNET` can reach
    /// `127.0.0.1`), so an embedding host on such a platform should set this
    /// `true` and always supply a `secret`. Desktop's CLI entry point leaves
    /// this `false` to preserve existing single-user-localhost behavior. See
    /// `server::middleware::AuthConfig`.
    pub require_secret: bool,
    /// BigTiny's app-data directory (respects `BIGTINY_DATA_DIR`) — also
    /// used as the sandbox's always-allowed "cache dir"
    /// (`agent::sandbox::CACHE_DIR`'s real, non-fallback value).
    pub data_dir: String,
    /// Stable, hex-encoded 32-byte at-rest encryption key for provider API
    /// keys / MCP server auth headers — Kitty generates and persists this
    /// once in Windows Credential Manager and passes it via env on every
    /// launch (unlike `secret` above, which regenerates every launch and so
    /// can't double as this). `None` for a standalone run with no Kitty
    /// parent process — `crypto::init` falls back to a self-managed key
    /// file in `data_dir` in that case.
    pub encryption_key: Option<String>,
    /// Signalled once the listener is bound, with the actual address (useful
    /// with `port: 0`). An embedding host awaits this instead of pre-picking
    /// a free port and racing `run()` to bind it first.
    pub ready_tx: Option<tokio::sync::oneshot::Sender<std::net::SocketAddr>>,
    /// Lets an embedding host stop the daemon without a process signal.
    /// `run()` still also honors ctrl-c/SIGTERM (matching CLI usage) —
    /// whichever fires first triggers the same graceful shutdown sequence.
    /// The CLI entry point leaves this `None`.
    pub shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Exit after this many minutes with no authenticated request, no
    /// in-flight turn, and no running job. `None` disables it.
    ///
    /// This is what replaces V1's "the app that spawned me kills me on
    /// exit" lifetime. With several clients, no single one of them may
    /// decide the daemon is finished -- so the daemon decides for itself.
    pub idle_exit_mins: Option<u64>,
}

/// Construct every subsystem and serve, mirroring
/// `plugins/bigtiny/bigtiny/server/app.py`'s `lifespan()` startup/shutdown
/// order exactly. Runs until a ctrl-c/SIGTERM, then tears down in the same
/// order Python does (scheduler -> agent -> mcp), db pool dropped last via
/// `SqlitePool`'s own `Drop`.
pub async fn run(config: BigTinyConfig, options: RunOptions) -> Result<(), DaemonError> {
    // Owner-only before anything is written into it (see `private_fs`). A
    // failure is logged rather than fatal: a host-supplied directory we may
    // write to but not chmod should not stop the daemon; the key file and the
    // handshake are still created `0600` on their own.
    if !options.data_dir.is_empty() {
        if let Err(e) = private_fs::ensure_private_dir(std::path::Path::new(&options.data_dir)) {
            tracing::warn!("could not restrict data dir {} to its owner: {e}", options.data_dir);
        }
    }

    // One engine per data folder, taken before any database is opened: two
    // engines on one folder share its stores (one could not swap a rebuilt
    // memorabilia database into place) and its handshake (one withdrew the
    // other's). A restart's new engine may start before the old one has
    // exited, so wait a little for it to let go. Held until `run` returns.
    let _instance_lock = if options.data_dir.is_empty() {
        None
    } else {
        match discovery::lock_data_dir(
            std::path::Path::new(&options.data_dir),
            std::time::Duration::from_secs(10),
        )
        .await
        {
            Ok(lock) => Some(lock),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tracing::error!("not starting: {e}");
                return Err(DaemonError::AlreadyRunning(e.to_string()));
            }
            // A folder that cannot hold a lock file must not stop the engine.
            Err(e) => {
                tracing::warn!(
                    "could not lock data dir {}: {e}; starting anyway",
                    options.data_dir
                );
                None
            }
        }
    };

    // Must run before anything below that might decrypt a stored value
    // (`router.load_providers`, `mcp.connect_at_start`).
    crypto::init(
        std::path::Path::new(&options.data_dir),
        options.encryption_key.as_deref(),
    )?;

    let db = storage::Database::connect(&options.db_path).await?;
    let pool = db.pool().clone();

    // Anything still `running` belongs to a previous process that stopped
    // without finishing it. Marked `interrupted`, never re-queued: a turn may
    // have executed tools with side effects, and silently re-running it would
    // repeat them. The owner decides whether resubmitting is safe. `pending`
    // jobs ran nothing; they are resumed once the server state exists.
    match storage::jobs::mark_interrupted_on_boot(&pool).await {
        Ok(0) => {}
        Ok(n) => tracing::warn!("marked {n} job(s) interrupted by a previous shutdown"),
        Err(e) => tracing::warn!("could not sweep interrupted jobs: {e}"),
    }

    // Behavioral-memory plugin. V1 opened exactly ONE engine here, for the
    // whole daemon. V2 opens one per app, lazily, through `PluginHost` — a
    // single graph shared by several frontends would mix their beliefs, which
    // is both a privacy leak and a quality regression (beliefs blended across
    // two unrelated usage patterns describe nobody in particular).
    //
    // What stays shared is everything expensive: the embedder below is one
    // loaded model behind an `Arc`, and the config that tags its vector space.
    let (ap_config, ap_embedder) = {
        // Embeddings run in-process (no HTTP hop to our own listener) via the
        // LiteRT engine (EmbeddingGemma); when it isn't configured, AP keeps its
        // own behaviour (HTTP Ollama / lexical hashing). The space tag
        // (`ap_config.embedding.ollama_model`) must move in lockstep with the
        // weights so `reembed_stale_beliefs` migrates beliefs on a model change.
        #[allow(unused_mut)]
        let mut ap_config = adaptive_pathway::config::Config::default();
        #[allow(unused_mut)]
        let mut embedder: Option<Arc<dyn adaptive_pathway::embed::SemanticEmbedder>> = None;

        #[cfg(feature = "litert-embed")]
        if config.litert.enabled && !config.litert.embed_model_path.trim().is_empty() {
            let stem = std::path::Path::new(&config.litert.embed_model_path)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "unknown".into());
            // The space tag is the model's file stem, so moving to another
            // model (EmbeddingGemma 1 -> 2) is a new space, and
            // `reembed_stale_beliefs` / memorabilia's `reembed_stale` migrate
            // the stored vectors into it.
            ap_config.embedding.ollama_model = format!("litert:{stem}");
            embedder = Some(spawn_embedder(&config.litert));
            tracing::info!(
                space = %ap_config.embedding.ollama_model,
                "adaptive-pathway embeddings served in-process by LiteRT"
            );
        }

        // One cache in front of the model for both memory engines.
        let embedder = embedder.map(|e| {
            Arc::new(embed_cache::SharedEmbedCache::new(e))
                as Arc<dyn adaptive_pathway::embed::SemanticEmbedder>
        });
        (ap_config, embedder)
    };

    // No daemon-wide engine to hand over: the in-process `pathway` MCP server
    // is connected per app, holding that app's engine — see
    // `attach_plugins` below, which is what actually supplies it. That attach
    // is load-bearing: without it this `None` is the only engine the `pathway`
    // row could ever be given, and it refused at every boot.
    let mcp = Arc::new(MCPManager::with_data_dir(
        pool.clone(),
        None,
        std::path::PathBuf::from(&options.data_dir),
    ));
    let router = Arc::new(ProviderRouter::new(config.cache.clone()));
    router.load_providers(&pool).await?;

    // No in-process *chat* engine: local chat is not a product use case (the
    // retired llama.cpp `local` provider is gone). Chat always routes to a
    // configured remote provider; the only local roles are LiteRT embeddings
    // (above) and, on Windows, the local summarizer (below).

    let hitl = Arc::new(tokio::sync::Mutex::new(HITLManager::new(
        pool.clone(),
        config.hitl.clone(),
    )));

    // §4.3's chain, first leg: the summarizer on this computer, when one is
    // configured (Windows only): llama.cpp, or LiteRT-LM for an install whose
    // older model has not been replaced yet. `None` = the chain goes straight
    // to the session/router model (Android's path — no generative model on the
    // phone).
    let mut local_summarizer: Option<
        Arc<dyn adaptive_pathway::traits::StructuredChat + Send + Sync>,
    > = None;

    let llama = &config.llama;
    if !llama.server_path.trim().is_empty() && !llama.model_path.trim().is_empty() {
        let draft = llama.draft_path.trim();
        local_summarizer = Some(Arc::new(llama::LlamaSummarizer::new(llama::Files {
            server: llama.server_path.clone().into(),
            model: llama.model_path.clone().into(),
            draft: (!draft.is_empty()).then(|| draft.into()),
        })));
    }

    #[cfg(feature = "litert-embed")]
    if local_summarizer.is_none()
        && config.litert.enabled
        && !config.litert.summarizer_model_path.trim().is_empty()
    {
        // The same LiteRT-LM runtime as the embedding bundle.
        let lib = if config.litert.embed_lib_path.trim().is_empty() {
            default_litert_lm_embed_lib().to_string()
        } else {
            config.litert.embed_lib_path.clone()
        };
        let s = litert::LiteRtSummarizer::spawn(lib, config.litert.summarizer_model_path.clone());
        if s.is_available() {
            local_summarizer = Some(Arc::new(s));
        }
    }

    let local_window = local_summarizer
        .is_some()
        .then_some(local_prompt::LOCAL_WINDOW_TOKENS);
    let summarizer = Arc::new(
        SummarizerChain::new(local_summarizer, router.clone(), config.summarizer.clone())
            .with_local_window(local_window)
            .with_idle_clock(overnight::power::idle_for),
    );

    // One background sweep per *live* engine, owned by the host. V1 spawned a
    // single loop here because there was a single engine; carrying that
    // forward naively would mean one idle-sweep loop per registered app,
    // forever, whether or not the app ever sends a turn.
    // Capture the shared embedder before `ap_config`/`ap_embedder` are moved
    // into the pathway host: memorabilia reuses the *same* loaded model (never
    // a second one). Its live vector width is probed **lazily**, on the first
    // engine open inside `MemorabiliaHost`, not here — a cold LiteRt embed on
    // this startup path blocked `/api/health` until the model finished loading,
    // showing as a "stack degraded" flash on first launch.
    let mem_embed_space = ap_config.embedding.ollama_model.clone();
    let mem_embedder_for_host = ap_embedder.clone();

    let plugins = Arc::new(plugins::PluginHost::new(
        pool.clone(),
        std::path::PathBuf::from(&options.data_dir),
        config.pathway.enabled,
        ap_config,
        ap_embedder,
        summarizer.clone(),
    ));

    // The declarative factual-memory plugin, hosted per app alongside pathway,
    // sharing the same embedder and SummarizerChain.
    let memorabilia = Arc::new(plugins::MemorabiliaHost::new(
        pool.clone(),
        std::path::PathBuf::from(&options.data_dir),
        config.memorabilia.enabled,
        config.memorabilia.db_name.clone(),
        config.memorabilia.sweep_interval_s,
        mem_embedder_for_host,
        mem_embed_space,
        summarizer.clone(),
    ));

    // Built before the agent and pointed at it afterwards: the orchestrator
    // needs an `Agent` to run delegates on, and the agent's `MCPManager` needs
    // the orchestrator to construct the `specialists` tool server. One of the
    // two has to be filled in second (see `Orchestrator::attach`, which holds
    // a `Weak` so the cycle cannot leak the daemon).
    let orchestrator = Arc::new(agent::orchestrator::Orchestrator::new(
        pool.clone(),
        config.agent.max_concurrent_specialists.max(1) as usize,
        config.agent.specialist_reasoning_fraction,
        config.agent.subagent_model_deny.clone(),
        config.agent.specialist_timeout_secs,
    ));

    let agent = Arc::new(Agent::new(
        pool.clone(),
        router.clone(),
        mcp.clone(),
        hitl,
        summarizer,
        config.clone(),
        options.data_dir.clone(),
        plugins.clone(),
        memorabilia.clone(),
    ));

    orchestrator.attach(&agent);
    // Before any engine opens (they open lazily, on an app's first use).
    plugins.attach_decider(agent.decider().clone());
    memorabilia.attach_decider(agent.decider().clone());
    let overnight = overnight::OvernightHub::new(pool.clone());
    plugins.attach_overnight(overnight.clone());
    memorabilia.attach_overnight(overnight);
    orchestrator.attach_router(router.clone());
    mcp.attach_orchestrator(orchestrator.clone());
    // Before `connect_at_start`, like the orchestrator attach above and for the
    // same reason: the `pathway` built-in resolves its engine at connect time.
    mcp.attach_plugins(plugins.clone());
    mcp.attach_memorabilia(memorabilia.clone());

    // **Only now** connect the MCP servers. This used to run immediately after
    // `MCPManager::with_data_dir`, which is before the orchestrator exists --
    // so the `specialists` builtin, whose `builtin::connect` arm requires one,
    // failed at every boot with "no orchestrator is attached" and came back
    // only when the health watcher or a client's sync retried it later. Nothing
    // else connected here needs the agent, so deferring costs nothing.
    //
    // Waits for the servers on this machine only: one unreachable remote
    // server used to keep the engine from answering for 20 seconds or more.
    let mcp_start = mcp.connect_at_start().await;
    // Supervisor: retires the tools of a server whose transport died and
    // brings enabled-but-down servers back with exponential backoff. Without
    // it the start's connect above is the only attempt for the whole process
    // lifetime.
    let mcp_health_watcher = mcp.clone().spawn_health_watcher();
    // A chat's downloads and saved searches are a cache: cleared once the
    // chat has been idle for a day (`sandbox::CHAT_CACHE_IDLE`).
    let chat_cache_sweeper = mcp.clone().spawn_chat_cache_sweeper();

    // Written before the scheduler starts and before any app can register, so
    // the first `call_specialist` of the daemon's life already has a roster.
    // Never overwrites an edited definition -- see `seed_builtins`.
    match specialists::registry::seed_builtins(&pool).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("seeded {n} built-in specialists"),
        Err(e) => tracing::warn!("could not seed built-in specialists: {e}"),
    }

    let mut scheduler = Scheduler::new(pool.clone(), agent.clone()).await?;
    if config.scheduler.enabled {
        if let Err(e) = scheduler.start().await {
            tracing::warn!("Scheduler failed to start: {e}");
        }
    }
    let scheduler = Arc::new(tokio::sync::Mutex::new(scheduler));

    // Shared by the auth middleware (which populates it) and the app
    // routes (which invalidate it on revocation), so a deleted app stops
    // authenticating immediately rather than at some TTL boundary.
    // Kept back before the pool is moved into `AppState`, for the idle
    // timer's detached-job check.
    let idle_pool = pool.clone();

    let key_cache = Arc::new(server::middleware::KeyCache::new());

    // Regenerated every launch. This is what lets a client tell "the
    // daemon this handshake describes" from "a different daemon handed the
    // same port after a restart" -- a live PID on the recorded port is not
    // by itself proof. Surfaced on `/api/health` so the check needs no
    // authentication.
    let instance_id = discovery::generate_token();

    // Fired by `POST /api/admin/restart` once a restart is judged safe; joins
    // the other shutdown triggers in the graceful-shutdown select below.
    let restart_requested = Arc::new(tokio::sync::Notify::new());

    let state = Arc::new(routes::AppState {
        db: pool,
        agent: agent.clone(),
        mcp: mcp.clone(),
        router,
        orchestrator,
        scheduler: scheduler.clone(),
        config: config.clone(),
        plugins: plugins.clone(),
        memorabilia: memorabilia.clone(),
        replay: Arc::new(server::replay::ReplayBuffers::new()),
        admission: agent::admission::Admission::from_config(&config.agent),
        key_cache: key_cache.clone(),
        instance_id: instance_id.clone(),
        shutdown: restart_requested.clone(),
    });

    routes::jobs::resume_pending(&state).await;
    // A cartridge run's turns died with the previous process.
    cartridges::runner::interrupt_stale(&state.db).await;

    // The memory watchdog logs these counters when it fires. Weak, so the
    // registration never keeps a stopped engine's state alive.
    let stats_state = Arc::downgrade(&state);
    memory_guard::set_stats_source(Arc::new(move || {
        let s = stats_state.clone();
        Box::pin(async move {
            match s.upgrade() {
                Some(state) => routes::admin::stats_snapshot(&state).await,
                None => serde_json::json!({}),
            }
        })
    }));

    // Per-app identity replaces V1's single shared secret. `registration_token`
    // is the bootstrap credential published in the handshake file; it
    // authorizes `POST /api/apps/register` and nothing else, and is
    // regenerated every launch so it cannot outlive the daemon that issued it.
    let registration_token = options
        .secret
        .clone()
        .unwrap_or_else(crate::discovery::generate_token);
    let activity = Arc::new(server::middleware::ActivityClock::new());
    let auth = Arc::new(server::middleware::AuthState {
        pool: state.db.clone(),
        cache: key_cache.clone(),
        registration_token: registration_token.clone(),
        activity: activity.clone(),
    });
    let app = routes::create_router(state)
        .layer(axum::middleware::from_fn(
            server::middleware::request_logging_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            auth,
            server::middleware::auth_middleware,
        ))
        .layer(CatchPanicLayer::new())
        // No cross-origin caller has a legitimate reason to hit this API:
        // Kitty's own webview never fetches localhost directly (all I/O goes
        // through the Rust host, by design — see CLAUDE.md), and an
        // embedding host talks to it over plain HTTP, which CORS (a
        // browser-enforced policy, not a server-side request filter) never
        // touches. `CorsLayer::new()` allows no origins, closing off the one
        // consumer class this could ever matter for: a page loaded in some
        // *other* browser tab trying to reach this port.
        .layer(CorsLayer::new());

    let listener = tokio::net::TcpListener::bind((options.host.as_str(), options.port)).await?;
    let bound_addr = listener.local_addr()?;
    tracing::info!("BigTiny listening on {bound_addr}");
    if let Some(ready_tx) = options.ready_tx {
        let _ = ready_tx.send(bound_addr);
    }

    // Published only now: the listener is bound and migrations have run, so a
    // client that reads and validates this file can assume the daemon will
    // serve its next request. Publishing earlier would turn a startup race
    // into a confusing attach-then-fail.
    let handshake = discovery::build(
        instance_id.clone(),
        &options.host,
        bound_addr.port(),
        std::path::Path::new(&options.data_dir),
        registration_token,
    );
    if let Err(e) = discovery::publish(std::path::Path::new(&options.data_dir), &handshake).await {
        // Not fatal: the daemon still serves anyone holding a key. Only
        // discovery-by-file is lost, and saying so loudly beats refusing to
        // start.
        tracing::error!("failed to publish handshake: {e}");
    }
    // Put the handshake back if it goes missing while this engine runs.
    let handshake_keeper = discovery::keep(
        std::path::PathBuf::from(&options.data_dir),
        handshake,
        std::time::Duration::from_secs(30),
    );

    // Idle exit. Three conditions, all required -- an idle *connection* is not
    // an idle daemon:
    //   * no authenticated request within the window;
    //   * no turn in flight (a long generation makes no requests meanwhile);
    //   * no job or scheduled run active (detached work has no client at all,
    //     which is precisely why it must not be mistaken for inactivity).
    let idle_shutdown = options.idle_exit_mins.map(|mins| {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let activity = activity.clone();
        let agent = agent.clone();
        let scheduler_for_idle = scheduler.clone();
        let idle_pool = idle_pool.clone();
        tokio::spawn(async move {
            let window = std::time::Duration::from_secs(mins * 60);
            // Check several times per window so the actual exit lands close to
            // the deadline rather than up to a full window late.
            let tick = (window / 4).max(std::time::Duration::from_secs(30));
            let mut ticker = tokio::time::interval(tick);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // the first tick completes immediately
            loop {
                ticker.tick().await;
                if activity.idle_secs() < window.as_secs() {
                    continue;
                }
                if agent.has_active_turns() {
                    continue;
                }
                if scheduler_for_idle.lock().await.has_running_jobs() {
                    continue;
                }
                // Detached jobs have no client by definition, so the activity
                // clock cannot see them -- and they are exactly the work it
                // would be worst to kill halfway.
                match crate::storage::jobs::list_by_status(&idle_pool, "running", 1).await {
                    Ok(rows) if !rows.is_empty() => continue,
                    Err(e) => {
                        tracing::warn!("idle check could not read jobs: {e}; staying up");
                        continue;
                    }
                    _ => {}
                }
                tracing::info!("idle for {mins} minutes with no active work; shutting down");
                let _ = tx.send(());
                return;
            }
        });
        rx
    });

    // Cap on the post-signal HTTP drain: graceful shutdown waits for
    // in-flight connections, and a hung agent turn must not block SIGTERM
    // indefinitely (until now the drain completed BEFORE `agent.shutdown()`
    // aborted turns — a hung turn held the drain open forever, and the
    // supervisor's kill -9 was the only way out).
    const SHUTDOWN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    let (signal_tx, signal_rx) = tokio::sync::oneshot::channel::<()>();
    // TCP_NODELAY on every accepted connection: a turn streams one small
    // frame per token, and with Nagle's algorithm on (plus delayed ACKs on
    // the reader) those writes can be held back and arrive in bursts.
    let listener = {
        use axum::serve::ListenerExt;
        listener.tap_io(|tcp| {
            if let Err(e) = tcp.set_nodelay(true) {
                tracing::debug!("could not set TCP_NODELAY: {e}");
            }
        })
    };
    let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
        // Whichever fires first: ctrl-c/SIGTERM, an embedding host's explicit
        // stop, the idle timer, or an accepted restart request. All converge
        // on the same graceful teardown below.
        let restart = restart_requested.notified();
        match idle_shutdown {
            Some(idle) => {
                tokio::select! {
                    _ = shutdown_signal(options.shutdown) => {}
                    _ = idle => {}
                    _ = restart => tracing::info!("shutting down for a requested restart"),
                }
            }
            None => {
                tokio::select! {
                    _ = shutdown_signal(options.shutdown) => {}
                    _ = restart => tracing::info!("shutting down for a requested restart"),
                }
            }
        }
        let _ = signal_tx.send(());
    });
    // `WithGracefulShutdown` is only `IntoFuture` (and the trait isn't in
    // the 2021 prelude), so wrap it to get a future we can pin and select
    // on.
    let server = async move { serve.await };
    tokio::pin!(server);

    tokio::select! {
        res = &mut server => res?,
        _ = signal_rx => {
            // Signal received; the HTTP drain is now in progress. Tear the
            // subsystems down CONCURRENTLY with it rather than after it —
            // aborting in-flight turns is also what lets their SSE
            // connections close, so this shortens the drain instead of
            // competing with it.
            scheduler.lock().await.stop().await;
            agent.shutdown().await;
            mcp_start.abort();
            mcp_health_watcher.abort();
            chat_cache_sweeper.abort();
            mcp.disconnect_all().await;
            plugins.shutdown().await;
            memorabilia.shutdown().await;
            // Withdraw before the drain completes: a client that reads the
            // handshake from here on would be attaching to a daemon already on
            // its way out. Removal is best-effort -- a killed daemon leaves the
            // file behind regardless, which is why clients validate it rather
            // than trusting that it exists.
            handshake_keeper.abort();
            discovery::withdraw(std::path::Path::new(&options.data_dir), &instance_id).await;
            match tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, &mut server).await {
                // The drain finished inside the cap — propagate a serve
                // error the way the original `await?` did.
                Ok(res) => res?,
                Err(_) => {
                    tracing::warn!(
                        "graceful HTTP drain exceeded {SHUTDOWN_DRAIN_TIMEOUT:?}; forcing shutdown"
                    );
                }
            }
            return Ok(());
        }
    }

    // The server drained on its own (no in-flight connections when the
    // signal landed) — the subsystems still need their teardown.
    scheduler.lock().await.stop().await;
    agent.shutdown().await;
    mcp_start.abort();
    mcp_health_watcher.abort();
    chat_cache_sweeper.abort();
    mcp.disconnect_all().await;
    plugins.shutdown().await;
    memorabilia.shutdown().await;
    handshake_keeper.abort();
    discovery::withdraw(std::path::Path::new(&options.data_dir), &instance_id).await;

    Ok(())
}

/// The embedder for the configured model: a LiteRT-LM bundle, which carries
/// its own tokenizer and pooling, or (desktop only) an EmbeddingGemma 1
/// `.tflite` with its tokenizer.
#[cfg(feature = "litert-embed")]
fn spawn_embedder(
    cfg: &config::LiteRtConfig,
) -> Arc<dyn adaptive_pathway::embed::SemanticEmbedder> {
    let model = cfg.embed_model_path.clone();
    #[cfg(feature = "litert-tflite")]
    if !std::path::Path::new(&model)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("litertlm"))
    {
        return Arc::new(litert::LiteRtEmbedder::spawn(
            cfg.lib_path.clone(),
            model,
            cfg.tokenizer_path.clone(),
        ));
    }
    let lib = if cfg.embed_lib_path.trim().is_empty() {
        default_litert_lm_embed_lib().to_string()
    } else {
        cfg.embed_lib_path.clone()
    };
    Arc::new(litert::LiteRtLmEmbedder::spawn(lib, model))
}

/// The LiteRT-LM embedding runtime's file name when the host gave no path:
/// resolved by the OS loader, i.e. beside the engine on Windows and from the
/// APK's native libraries on Android -- where each is bundled.
#[cfg(feature = "litert-embed")]
fn default_litert_lm_embed_lib() -> &'static str {
    if cfg!(target_os = "android") {
        "liblitert-lm.so"
    } else {
        "litert-lm-embed.dll"
    }
}

/// Resolves on whichever comes first: a ctrl-c/SIGTERM (CLI usage) or the
/// embedding host closing `RunOptions::shutdown` (in-process usage, e.g.
/// Kitty's Rust core stopping the daemon without a process signal to send).
async fn shutdown_signal(shutdown: Option<tokio::sync::oneshot::Receiver<()>>) {
    match shutdown {
        Some(rx) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = rx => {}
            }
        }
        None => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    tracing::info!("Shutdown signal received");
}

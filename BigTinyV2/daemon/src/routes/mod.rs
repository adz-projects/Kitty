pub mod admin;
pub mod apps;
pub mod chat;
pub mod approval_policy;
pub mod decider;
pub mod embeddings;
pub mod events;
pub mod google;
pub mod health;
pub mod hitl;
pub mod jobs;
pub mod learning_model;
pub mod summarizer_model;
pub mod local;
pub mod mcp;
pub mod memorabilia;
pub mod memory;
pub mod overnight;
pub mod pathway;
pub mod plugins;
pub mod providers;
pub mod schedules;
pub mod search;
pub mod specialists;
pub mod tidy;

use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::routing::{delete, get, patch, post};
use axum::Router;

use crate::agent::Agent;
use crate::config::BigTinyConfig;
use crate::mcp::MCPManager;
use crate::provider::router::ProviderRouter;
use crate::scheduler::Scheduler;

/// Request-body ceiling for every route. axum's default is 2 MiB, which a
/// chat send carrying base64 screenshots blows straight past
/// (`Json<SendMessageRequest>` → 413): a full-res PNG is 5–15 MB and
/// base64 inflates by ~4/3, and a send can carry several. 64 MiB leaves
/// generous headroom without making the limit meaningless.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Shared state handed to every route handler.
pub struct AppState {
    pub db: sqlx::SqlitePool,
    pub agent: Arc<Agent>,
    pub mcp: Arc<MCPManager>,
    pub router: Arc<ProviderRouter>,
    /// Runs delegated turns for `/api/specialists/{name}/run` and, through the
    /// `specialists` MCP server, for the model itself. One orchestrator for
    /// both, so the concurrency cap and depth limit cannot be bypassed by
    /// picking the other entry point.
    pub orchestrator: Arc<crate::agent::orchestrator::Orchestrator>,
    pub scheduler: Arc<tokio::sync::Mutex<Scheduler>>,
    pub config: BigTinyConfig,
    /// Loop-integrated plugins, hosted per app. Replaces V1's single
    /// daemon-wide `PathwayEngine`; ask it for the calling app's instance
    /// rather than assuming one exists.
    pub plugins: Arc<crate::plugins::PluginHost>,
    /// The declarative factual-memory plugin, hosted per app alongside
    /// `plugins` (pathway). Ask it for the calling app's engine.
    pub memorabilia: Arc<crate::plugins::MemorabiliaHost>,
    /// Resolved-identity cache, shared with the auth middleware. Held here so
    /// revoking an app can invalidate it synchronously -- a revoked key that
    /// keeps working until a TTL expires is not an acceptable window.
    pub key_cache: Arc<crate::server::middleware::KeyCache>,
    /// Per-turn event buffers, so a client that drops can rejoin a stream
    /// already in progress. Necessary once work outlives its submitter --
    /// see `server::replay`.
    pub replay: crate::server::replay::SharedReplay,
    /// Per-app limits on concurrent turns and jobs (`agent::admission`).
    pub admission: Arc<crate::agent::admission::Admission>,
    /// This launch's identity, echoed on `/api/health` so a client can prove
    /// the process answering on a port is the one its handshake describes.
    pub instance_id: String,
    /// Signalled by `POST /api/admin/restart` once a restart is accepted.
    /// `run()` treats it exactly like the idle timer firing: the same graceful
    /// teardown, handshake withdrawn, so the requesting app can start a fresh
    /// daemon with its new settings.
    pub shutdown: Arc<tokio::sync::Notify>,
}

/// Builds the full route table. Paths/methods mirror
/// `plugins/bigtiny/bigtiny/server/routes/*.py` exactly — Kitty's existing
/// Rust client (`src-tauri/src/bigtiny/*.rs`) depends on this wire shape.
/// Auth/error/logging middleware and CORS are layered on separately in
/// `lib.rs::run()` (Phase E/G), not here.
pub fn create_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/health", get(health::check_health))
        // Registration is gated on the handshake's bootstrap token rather
        // than an app key -- see `server::middleware::auth_middleware`.
        .route("/api/apps/register", post(apps::register))
        .route("/api/apps/reclaim", post(apps::reclaim))
        .route("/api/apps", get(apps::list))
        .route(
            "/api/apps/me",
            get(apps::get_me)
                .patch(apps::update_me)
                .delete(apps::delete_me),
        )
        .route("/api/apps/{id}", delete(apps::delete))
        // Plugin selection is its own route family, not folded into
        // `/api/mcp/servers`: a plugin hooks the agent loop and carries
        // per-app instance state, an MCP server provides tools. See
        // `crate::plugins`.
        .route("/api/admin/restart", post(admin::restart))
        .route("/api/admin/stats", get(admin::stats))
        .route("/api/apps/me/events", get(events::events))
        .route("/api/apps/me/import-v1", post(apps::import_v1))
        .route("/api/apps/me/pending", get(hitl::pending_for_app))
        .route("/api/hitl/rules", get(hitl::list))
        .route("/api/hitl/rules/{id}", delete(hitl::delete))
        .route("/api/apps/me/plugins", get(plugins::list))
        .route(
            "/api/apps/me/plugins/{plugin}",
            axum::routing::put(plugins::set).delete(plugins::clear),
        )
        .route(
            "/api/apps/me/approval-policy",
            get(approval_policy::get)
                .put(approval_policy::put)
                .delete(approval_policy::clear),
        )
        .route(
            "/api/apps/me/decider",
            get(decider::get).put(decider::put).delete(decider::clear),
        )
        .route(
            "/api/apps/me/overnight",
            get(overnight::get).put(overnight::put).delete(overnight::clear),
        )
        .route(
            "/api/apps/me/learning-model",
            get(learning_model::get)
                .put(learning_model::put)
                .delete(learning_model::clear),
        )
        .route(
            "/api/apps/me/summarizer-model",
            get(summarizer_model::get)
                .put(summarizer_model::put)
                .delete(summarizer_model::clear),
        )
        .route("/api/google/accounts", get(google::list))
        .route(
            "/api/google/accounts/{id}",
            axum::routing::put(google::rename).delete(google::remove),
        )
        .route("/api/google/accounts/{id}/check", post(google::check))
        .route(
            "/api/google/sign-in",
            post(google::sign_in_start).delete(google::sign_in_cancel),
        )
        .route("/api/google/sign-in/{id}", get(google::sign_in_state))
        .route("/api/apps/me/overnight/run", post(overnight::run_now))
        .route(
            "/api/apps/me/memorabilia/screen-log",
            get(overnight::screen_log),
        )
        .route("/api/apps/me/decider/stats", get(decider::stats))
        .route("/api/apps/me/decider/probe", post(decider::probe))
        .route(
            "/api/apps/me/decider/screen-command",
            post(decider::screen_command),
        )
        .route("/api/status", get(health::status))
        .route("/api/local/models/status", get(local::models_status))
        .route("/api/memory/stats", get(memory::stats))
        // Full-text search across the calling app's own history. The
        // FTS5 index has existed since migration 009 but was only ever
        // reachable from the internal per-session recall path.
        .route("/api/search", get(search::search))
        // Detached work: submit, poll, collect. A job is a turn with the
        // stream taken away, so it survives its submitter going away.
        .route("/api/jobs", get(jobs::list).post(jobs::create))
        .route("/api/jobs/{id}", get(jobs::get).delete(jobs::cancel))
        // Cartridges (API 3): declarative commands the engine runs
        // (`crate::cartridges`, `docs/CARTRIDGES.md`).
        .route(
            "/api/cartridges",
            get(crate::cartridges::server::list).post(crate::cartridges::server::register),
        )
        .route(
            "/api/cartridges/{id}",
            delete(crate::cartridges::server::unregister),
        )
        .route(
            "/api/chat/{id}/cartridge",
            post(crate::cartridges::server::start),
        )
        .route(
            "/api/chat/{id}/cartridge-runs",
            get(crate::cartridges::server::list_for_chat),
        )
        .route(
            "/api/cartridge-runs/{run_id}",
            get(crate::cartridges::server::get),
        )
        .route(
            "/api/cartridge-runs/{run_id}/cancel",
            post(crate::cartridges::server::cancel),
        )
        .route(
            "/api/cartridge-runs/{run_id}/rerun",
            post(crate::cartridges::server::rerun),
        )
        // Ollama-compatible on purpose — see routes/embeddings.rs.
        .route("/api/embeddings", post(embeddings::embed))
        .route(
            "/api/pathway/beliefs",
            get(pathway::list_beliefs).delete(pathway::erase_all),
        )
        .route("/api/pathway/beliefs/{id}", delete(pathway::delete_belief))
        .route("/api/pathway/stats", get(pathway::stats))
        .route("/api/pathway/recover", post(pathway::recover))
        .route(
            "/api/pathway/sessions/{id}/pause",
            get(pathway::get_paused).patch(pathway::set_paused),
        )
        .route(
            "/api/memorabilia/items",
            get(memorabilia::list_items).delete(memorabilia::erase_all),
        )
        .route(
            "/api/memorabilia/items/{id}",
            delete(memorabilia::delete_item),
        )
        .route("/api/memorabilia/stats", get(memorabilia::stats))
        .route("/api/memorabilia/recover", post(memorabilia::recover))
        .route(
            "/api/memorabilia/migration",
            get(memorabilia::migration_status).post(memorabilia::start_migration),
        )
        .route(
            "/api/memorabilia/sessions/{id}/pause",
            get(memorabilia::get_paused).patch(memorabilia::set_paused),
        )
        .route(
            "/api/chat/",
            get(chat::list_sessions).post(chat::create_session),
        )
        .route(
            "/api/chat/{id}",
            get(chat::get_session)
                .patch(chat::rename_session)
                .delete(chat::delete_session),
        )
        .route("/api/chat/{id}/config", patch(chat::update_config))
        .route("/api/chat/{id}/allowed_dirs", get(chat::allowed_dirs))
        .route(
            "/api/chat/{id}/allowed_dirs/revoke",
            post(chat::revoke_dir),
        )
        .route("/api/chat/{id}/send", post(chat::send_message))
        // Rejoin a turn already in progress: a reconnecting client, or a
        // second window. A second *send* still 409s -- that rule is unchanged.
        .route("/api/chat/{id}/stream", get(chat::attach_stream))
        .route("/api/chat/{id}/history", get(chat::get_history))
        .route("/api/chat/{id}/stats", get(chat::get_stats))
        .route("/api/chat/{id}/timings", get(chat::get_timings))
        .route("/api/chat/{id}/pending", get(chat::get_pending))
        .route("/api/chat/{id}/fork", post(chat::fork_session))
        .route("/api/chat/{id}/compact", post(chat::compact_session))
        .route("/api/chat/{id}/cancel", post(chat::cancel_session))
        // Tidying the app's chats (`crate::tidy`): the client grades, the
        // chat's model proposes, the user decides.
        .route("/api/chat/{id}/tidy", get(tidy::get).post(tidy::start))
        .route("/api/chat/{id}/tidy/readable", post(tidy::allow_reading))
        .route("/api/apps/me/chats/stats", get(tidy::chat_stats))
        .route("/api/chat/{id}/approve", post(chat::approve_action))
        .route(
            "/api/providers",
            get(providers::list_providers).post(providers::create_provider),
        )
        .route(
            "/api/providers/{id}",
            patch(providers::update_provider).delete(providers::delete_provider),
        )
        .route("/api/providers/{id}/test", post(providers::test_provider))
        .route("/api/providers/{id}/models", get(providers::list_models))
        .route(
            "/api/mcp/servers",
            get(mcp::list_servers).post(mcp::create_server),
        )
        .route(
            "/api/mcp/servers/{id}",
            patch(mcp::update_server).delete(mcp::delete_server),
        )
        .route("/api/mcp/servers/{id}/connect", post(mcp::connect_server))
        .route("/api/mcp/servers/{id}/tools", get(mcp::list_tools))
        .route(
            "/api/specialists",
            get(specialists::list).post(specialists::create),
        )
        .route("/api/specialists/runs", get(specialists::runs))
        .route("/api/specialists/{id}", delete(specialists::delete))
        .route("/api/specialists/{name}/run", post(specialists::run))
        .route(
            "/api/schedules",
            get(schedules::list_schedules).post(schedules::create_schedule),
        )
        .route(
            "/api/schedules/{id}",
            patch(schedules::update_schedule).delete(schedules::delete_schedule),
        )
        .route("/api/schedules/{id}/run_now", post(schedules::run_now))
        .route("/api/schedules/{id}/runs", get(schedules::runs))
        // Applied here rather than in `lib.rs::run()`'s middleware stack so
        // every consumer of `create_router` (including the route smoke
        // tests) gets the same ceiling.
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

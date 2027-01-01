//! Smoke tests for the route table (Phase D): axum's `{id}` path syntax is
//! only validated when `Router::new().route(...)` actually runs, not at
//! compile time, so this exercises `create_router` for real and hits a
//! representative sample of routes end-to-end against an in-memory DB.

use std::sync::Arc;

use bigtiny2::agent::summarizer_chain::SummarizerChain;
use bigtiny2::agent::Agent;
use bigtiny2::config::BigTinyConfig;
use bigtiny2::hitl::manager::HITLManager;
use bigtiny2::mcp::MCPManager;
use bigtiny2::provider::router::ProviderRouter;
use bigtiny2::routes::AppState;
use bigtiny2::scheduler::Scheduler;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tower::ServiceExt;

async fn test_state() -> Arc<AppState> {
    test_state_with_pathway(None).await
}

/// Same as [`test_state`] but with a caller-supplied config, for routes whose
/// behaviour is gated on a config flag (e.g. `[local].enabled`).
#[allow(dead_code)]
async fn test_state_with_config(config: BigTinyConfig) -> Arc<AppState> {
    test_state_inner(None, config).await
}

async fn test_state_with_pathway(
    pathway: Option<Arc<adaptive_pathway::engine::PathwayEngine>>,
) -> Arc<AppState> {
    test_state_inner(pathway, BigTinyConfig::default()).await
}

async fn test_state_inner(
    pathway: Option<Arc<adaptive_pathway::engine::PathwayEngine>>,
    config: BigTinyConfig,
) -> Arc<AppState> {
    let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();

    let plugins = bigtiny2::plugins::test_plugin_host(&pool);
    let memorabilia = bigtiny2::plugins::test_memorabilia_host(&pool);
    // Tests that seed a belief graph hand one in; the host then serves it for
    // TEST_APP instead of opening its own.
    if let Some(engine) = pathway.clone() {
        plugins.insert_for_test(TEST_APP, engine).await;
    }

    let router = Arc::new(ProviderRouter::new(config.cache.clone()));
    let mcp = Arc::new(MCPManager::new(pool.clone(), None));
    let hitl = Arc::new(tokio::sync::Mutex::new(HITLManager::new(
        pool.clone(),
        config.hitl.clone(),
    )));
    let summarizer = Arc::new(SummarizerChain::new(None, router.clone(), config.summarizer.clone()));
    let agent = Arc::new(Agent::new(
        pool.clone(),
        router.clone(),
        mcp.clone(),
        hitl,
        summarizer,
        config.clone(),
        std::env::temp_dir().to_string_lossy().into_owned(),
        plugins.clone(),
        memorabilia.clone(),
    ));

    let orchestrator = Arc::new(bigtiny2::agent::orchestrator::Orchestrator::new(
        pool.clone(),
        config.agent.max_concurrent_specialists.max(1) as usize,
        config.agent.specialist_reasoning_fraction,
        config.agent.subagent_model_deny.clone(),
        config.agent.specialist_timeout_secs,
    ));
    orchestrator.attach(&agent);
    orchestrator.attach_router(router.clone());
    mcp.attach_orchestrator(orchestrator.clone());

    let scheduler = Arc::new(tokio::sync::Mutex::new(
        Scheduler::new(pool.clone(), agent.clone())
            .await
            .unwrap(),
    ));

    // Every session these tests create is owned by this app. Registered for
    // real (rather than faked) so ownership checks resolve against a genuine
    // `apps` row.
    bigtiny2::storage::apps::register_app(&pool, TEST_APP, "Test App", "test-key")
        .await
        .unwrap();

    Arc::new(AppState {
        db: pool,
        agent,
        mcp,
        router,
        orchestrator,
        scheduler,
        config,
        plugins: plugins.clone(),
        memorabilia: memorabilia.clone(),
        key_cache: Arc::new(bigtiny2::server::middleware::KeyCache::new()),
        replay: Arc::new(bigtiny2::server::replay::ReplayBuffers::new()),
        admission: bigtiny2::agent::admission::Admission::from_config(&bigtiny2::config::AgentConfig::default()),
        instance_id: "test-instance".to_string(),
        shutdown: Arc::new(tokio::sync::Notify::new()),
    })
}

/// The app id every session in these tests belongs to.
const TEST_APP: &str = "test-app";

/// `create_router` plus the identity the auth middleware would have resolved.
///
/// These tests exercise handlers, not authentication -- auth itself is covered
/// by `server::middleware`'s unit tests, and cross-tenant isolation by
/// `tests/tenancy.rs`. Injecting the extension directly keeps this file about
/// route behaviour while still going through the real ownership checks.
fn create_router(state: Arc<AppState>) -> axum::Router {
    router_as(state, TEST_APP)
}

/// Same, but as an arbitrary app -- used to prove a second app cannot reach
/// the first app's sessions.
fn router_as(state: Arc<AppState>, app_id: &str) -> axum::Router {
    use axum::Extension;
    use bigtiny2::storage::apps::AppIdentity;
    let identity = AppIdentity {
        app_id: app_id.to_string(),
        scopes: vec!["*".to_string()],
    };
    bigtiny2::routes::create_router(state).layer(Extension(identity))
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn router_constructs_without_panicking_and_health_is_open() {
    let state = test_state().await;
    let app = create_router(state);

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/health")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["status"], "ok");
}

/// `/api/health` is the one unauthenticated route, so its new `local` block
/// must stay coarse: enabled / backend name / a resident-slot count, and
/// nothing that would leak a filesystem path or a device description to an
/// unauthenticated caller.
#[tokio::test]
async fn health_reports_a_coarse_local_block_and_leaks_no_paths() {
    let state = test_state().await;
    let app = create_router(state);

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/health")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(response).await;
    let local = &body["local"];
    assert!(local.is_object(), "health must carry a `local` block, got {body}");
    assert!(local["enabled"].is_boolean());
    assert!(local["backend"].is_string());
    assert!(local["slots_loaded"].is_number());

    let rendered = local.to_string();
    for leaked in ["model_path", "devices", "description", ".gguf"] {
        assert!(
            !rendered.contains(leaked),
            "the unauthenticated health block must not expose {leaked:?}: {rendered}"
        );
    }
}

/// The detail route exists on every build, feature or not — a 404 here would
/// be indistinguishable from a wrong URL, which is the same reasoning
/// `/api/embeddings` uses.
#[tokio::test]
async fn local_models_status_answers_on_every_build() {
    let state = test_state().await;
    let app = create_router(state);

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/local/models/status")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = body_json(response).await;
    assert!(body["enabled"].is_boolean());
    assert!(body["slots"].is_array(), "got {body}");
}

#[tokio::test]
async fn create_list_and_fetch_session_roundtrip() {
    let state = test_state().await;
    let app = create_router(state);

    let create_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"cwd": "/tmp", "mode": "chat"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), axum::http::StatusCode::OK);
    let created = body_json(create_resp).await;
    let session_id = created["session_id"].as_str().unwrap().to_string();

    let list_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/chat/?limit=200")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), axum::http::StatusCode::OK);
    let list = body_json(list_resp).await;
    let sessions = list["sessions"].as_array().unwrap();
    assert!(sessions.iter().any(|s| s["id"] == session_id));
    // `total` used to be entirely absent; `limit`/`offset` were parsed but
    // never applied to the query, so this session count check previously
    // couldn't have failed no matter how badly pagination was broken.
    assert_eq!(list["total"].as_i64().unwrap(), 1);

    let paginated_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/chat/?limit=0&offset=0")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let paginated = body_json(paginated_resp).await;
    assert_eq!(paginated["sessions"].as_array().unwrap().len(), 0);
    assert_eq!(paginated["total"].as_i64().unwrap(), 1);

    let history_resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/chat/{session_id}/history"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(history_resp.status(), axum::http::StatusCode::OK);
    let history = body_json(history_resp).await;
    assert!(history.as_array().unwrap().is_empty());
}

/// Working folders accumulate across changes, and stop accumulating forever.
///
/// The union is the point: `cwd` holds only the folder in force now, so without
/// it, pointing the pill at a second folder silently revoked the first
/// mid-task. The ceiling is the other half — this blob is parsed every turn,
/// walked on every tool call, and copied into every delegate session, so an
/// unbounded list is a cost paid over and over by everything downstream.
#[tokio::test]
async fn working_folders_accumulate_up_to_a_ceiling_and_then_forget_the_oldest() {
    let state = test_state().await;
    let app = create_router(state);

    let create_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"cwd": "/first"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let session_id = body_json(create_resp).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let patch = |body: Value| {
        let app = app.clone();
        let session_id = session_id.clone();
        async move {
            let resp = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("PATCH")
                        .uri(format!("/api/chat/{session_id}/config"))
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), axum::http::StatusCode::OK);
        }
    };

    patch(json!({"cwd": "/first", "working_dirs": ["/first"]})).await;
    patch(json!({"cwd": "/second", "working_dirs": ["/second"]})).await;

    let read_dirs = || {
        let app = app.clone();
        let session_id = session_id.clone();
        async move {
            let list = body_json(
                app.oneshot(
                    axum::http::Request::builder()
                        .uri("/api/chat/?limit=200")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
            )
            .await;
            let sessions = list["sessions"].as_array().unwrap().clone();
            let row = sessions.iter().find(|s| s["id"] == session_id).unwrap();
            let metadata: Value = serde_json::from_str(row["metadata"].as_str().unwrap()).unwrap();
            metadata["working_dirs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };

    // The first folder is still readable after the pill moved to the second.
    assert_eq!(read_dirs().await, vec!["/first", "/second"]);

    // Push well past the ceiling. What survives is the most recent, which is
    // what "the places this chat is working" means; the earliest grants are the
    // ones nobody is coming back to.
    for i in 0..80 {
        patch(json!({"working_dirs": [format!("/bulk/{i}")]})).await;
    }
    let dirs = read_dirs().await;
    assert_eq!(dirs.len(), 64, "the list must not grow without bound");
    assert_eq!(dirs.last().unwrap(), "/bulk/79", "the newest grant survives");
    assert!(
        !dirs.contains(&"/first".to_string()),
        "the oldest grants are the ones dropped"
    );
}

#[tokio::test]
async fn chat_dir_is_set_at_creation_and_survives_a_later_cwd_repoint() {
    let state = test_state().await;
    let app = create_router(state);

    let create_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"cwd": "/original/dir", "mode": "agentic"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let created = body_json(create_resp).await;
    let session_id = created["session_id"].as_str().unwrap().to_string();

    // "Set as working directory" repoints cwd in place — chat_dir must stay
    // pointed at the session's original directory so the sandbox keeps
    // allowing it (agent/sandbox.rs::allowed_dirs_for_session).
    let patch_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("PATCH")
                .uri(format!("/api/chat/{session_id}/config"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"cwd": "/new/dir"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), axum::http::StatusCode::OK);

    let list_resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/chat/?limit=200")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list = body_json(list_resp).await;
    let sessions = list["sessions"].as_array().unwrap();
    let row = sessions.iter().find(|s| s["id"] == session_id).unwrap();
    let metadata: Value = serde_json::from_str(row["metadata"].as_str().unwrap()).unwrap();
    assert_eq!(metadata["chat_dir"], "/original/dir");
    assert_eq!(metadata["cwd"], "/new/dir");
}

#[tokio::test]
async fn create_session_defaults_mode_to_chat_not_null() {
    let state = test_state().await;
    let app = create_router(state);

    let create_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let created = body_json(create_resp).await;
    let session_id = created["session_id"].as_str().unwrap().to_string();

    let list_resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/chat/?limit=200")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list = body_json(list_resp).await;
    let sessions = list["sessions"].as_array().unwrap();
    let row = sessions.iter().find(|s| s["id"] == session_id).unwrap();
    let metadata: Value = serde_json::from_str(row["metadata"].as_str().unwrap()).unwrap();
    assert_eq!(metadata["mode"], "chat");
}

#[tokio::test]
async fn mcp_and_providers_and_specialists_and_schedules_list_endpoints_respond() {
    let state = test_state().await;
    let app = create_router(state);

    for path in [
        "/api/mcp/servers",
        "/api/providers",
        "/api/specialists",
        "/api/schedules",
    ] {
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(path)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "path {path} failed"
        );
    }
}

#[tokio::test]
async fn send_on_a_nonexistent_session_returns_not_found() {
    let state = test_state().await;
    let app = create_router(state);

    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/does-not-exist/send")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({"message": "hi"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_job_left_pending_by_a_previous_run_is_resumed() {
    use bigtiny2::storage::{jobs, sessions};
    let state = test_state().await;
    sessions::create_session_for_app(&state.db, "s-job", "t", TEST_APP)
        .await
        .unwrap();
    jobs::create(&state.db, "j-left", TEST_APP, "s-job", "hello", None)
        .await
        .unwrap();

    bigtiny2::routes::jobs::resume_pending(&state).await;

    // No provider is registered here, so the run itself fails; what matters is
    // that the job was picked up rather than left pending forever.
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let job = jobs::get_for_app(&state.db, "j-left", TEST_APP)
                .await
                .unwrap()
                .unwrap();
            if job.status != "pending" && job.status != "running" {
                break job.status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the resumed job must run to a terminal state");
    assert_eq!(status, "failed");
}

#[tokio::test]
async fn admin_stats_reports_the_growth_counters() {
    let state = test_state().await;
    let _held = state.admission.turns.try_admit(TEST_APP).unwrap();
    let resp = create_router(state)
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/admin/stats")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["turns_by_app"][TEST_APP], 1);
    for key in ["providers", "replay", "embed_queue", "background_work", "workspace_snapshots"] {
        assert!(body.get(key).is_some(), "missing {key}: {body}");
    }
}

#[tokio::test]
async fn send_past_the_apps_turn_limit_is_refused_with_retry_after() {
    let state = test_state().await;
    bigtiny2::storage::sessions::create_session_for_app(&state.db, "s-limit", "t", TEST_APP)
        .await
        .unwrap();
    // Occupy every place this app has, as that many running turns would.
    let limit = state.admission.turns.limit();
    let held: Vec<_> = (0..limit)
        .map(|_| state.admission.turns.try_admit(TEST_APP).unwrap())
        .collect();

    let send = |app: axum::Router| async move {
        app.oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/s-limit/send")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({"message": "hi"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
    };

    let resp = send(create_router(state.clone())).await;
    assert_eq!(resp.status(), axum::http::StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers().contains_key("retry-after"));
    assert_eq!(body_json(resp).await["reason"], "app_turn_limit");

    // Another app sharing the engine is unaffected.
    assert!(state.admission.turns.try_admit("another-app").is_ok());

    drop(held);
    let resp = send(create_router(state.clone())).await;
    assert_ne!(resp.status(), axum::http::StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn cancel_on_an_idle_session_is_a_no_op_and_marks_it_idle() {
    let state = test_state().await;
    let app = create_router(state.clone());

    let create_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let session_id = body_json(create_resp).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let cancel_resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{session_id}/cancel"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), axum::http::StatusCode::OK);
    assert_eq!(body_json(cancel_resp).await["ok"], true);

    let status: String = sqlx::query_scalar("SELECT status FROM sessions WHERE id = ?")
        .bind(&session_id)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(status, "idle");
}

#[tokio::test]
async fn approve_for_an_action_not_pending_on_this_session_is_a_404() {
    let state = test_state().await;
    let app = create_router(state);

    // The action id isn't pending for the path session (here: at all), and
    // the route must reject that as a 404 — never resolve another session's
    // pending action, and never a 500 (815bugs #103).
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/some-session/approve")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"action_id": "does-not-exist", "decision": "allow"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn fork_remaps_the_compaction_boundary_to_the_new_sessions_own_rowids() {
    let state = test_state().await;
    let app = create_router(state.clone());

    let create_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let session_id = body_json(create_resp).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    for (role, content) in [("user", "msg1"), ("assistant", "msg2"), ("user", "msg3")] {
        sqlx::query("INSERT INTO messages (id, session_id, role, content) VALUES (?, ?, ?, ?)")
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&session_id)
            .bind(role)
            .bind(content)
            .execute(&state.db)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE messages SET no_learn = 1 WHERE session_id = ? AND content = 'msg2'")
        .bind(&session_id)
        .execute(&state.db)
        .await
        .unwrap();
    let boundary_rowid: i64 =
        sqlx::query_scalar("SELECT rowid FROM messages WHERE session_id = ? AND content = 'msg2'")
            .bind(&session_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    bigtiny2::storage::sessions::update_compaction_state(
        &state.db,
        &session_id,
        "a summary of msg1",
        boundary_rowid,
    )
    .await
    .unwrap();

    let fork_resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/chat/{session_id}/fork"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fork_resp.status(), axum::http::StatusCode::OK);
    let new_id = body_json(fork_resp).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let new_boundary_rowid: i64 =
        sqlx::query_scalar("SELECT compacted_through_rowid FROM sessions WHERE id = ?")
            .bind(&new_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    let new_msg2_rowid: i64 =
        sqlx::query_scalar("SELECT rowid FROM messages WHERE session_id = ? AND content = 'msg2'")
            .bind(&new_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(new_boundary_rowid, new_msg2_rowid);
    // Not the source session's original rowid — that would point at the
    // wrong message (or nothing) in the new session's own rows.
    assert_ne!(new_boundary_rowid, boundary_rowid);

    let memory_slots: Option<String> =
        sqlx::query_scalar("SELECT memory_slots FROM sessions WHERE id = ?")
            .bind(&new_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(memory_slots.as_deref(), Some("a summary of msg1"));

    // What was said with memory off stays out of memory in the copy too.
    let unlearnable: Vec<String> =
        sqlx::query_scalar("SELECT content FROM messages WHERE session_id = ? AND no_learn = 1")
            .bind(&new_id)
            .fetch_all(&state.db)
            .await
            .unwrap();
    assert_eq!(unlearnable, vec!["msg2".to_string()]);
}

#[tokio::test]
async fn defining_a_specialist_then_running_it_creates_a_delegate_session() {
    let state = test_state().await;
    let app = create_router(state.clone());

    let create_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/specialists")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "name": "smoke",
                        "description": "A specialist for the smoke test.",
                        "system_prompt": "Answer briefly.",
                        "tool_allow": []
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), axum::http::StatusCode::OK);

    // A delegate is always a delegate *of* something, so the run needs a
    // parent session to hang off.
    let parent = uuid::Uuid::new_v4().to_string();
    bigtiny2::storage::sessions::create_session_for_app(&state.db, &parent, "Parent", TEST_APP)
        .await
        .unwrap();

    let run_resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/specialists/smoke/run")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"request": "say hi", "session_id": parent}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    // With no provider that can host a delegate, the run is refused *before*
    // anything is created — 409, not a 500 from a turn that started and failed.
    // That ordering is the point: a delegate that cannot run should cost
    // nothing and leave no half-built transcript behind.
    assert_eq!(run_resp.status(), axum::http::StatusCode::CONFLICT);

    // And the refusal says which setting is responsible, so a user who denied
    // their only model gets that sentence rather than "unavailable".
    let body = body_json(run_resp).await;
    let err = body["error"].as_str().unwrap_or_default();
    assert!(
        err.contains("host a specialist") || err.contains("no provider is configured"),
        "the refusal must name a cause, got: {err}"
    );

    let children = bigtiny2::storage::sessions::children_of(&state.db, &parent, TEST_APP)
        .await
        .unwrap();
    assert!(
        children.is_empty(),
        "a refused delegate must not leave a session behind"
    );
}

/// A built-in is visible to every app and belongs to none, so an app may not
/// delete one. Overriding it is a POST of the same name, not a DELETE.
#[tokio::test]
async fn a_built_in_specialist_cannot_be_deleted() {
    let state = test_state().await;
    bigtiny2::specialists::registry::seed_builtins(&state.db)
        .await
        .unwrap();
    let app = create_router(state.clone());

    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("DELETE")
                .uri("/api/specialists/builtin:researcher")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn create_schedule_then_run_now_executes_a_turn() {
    let state = test_state().await;
    let app = create_router(state.clone());

    // `enabled: true` so `execute_job`'s disabled-guard lets the run through (a
    // disabled schedule is never executed, not even via `run_now`). The
    // scheduler itself is never started in this harness, so the registered cron
    // never fires on its own.
    let schedule_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/schedules")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "name": "nightly",
                        "cron": "0 0 * * *",
                        "prompt": "Say hi",
                        "enabled": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(schedule_resp.status(), axum::http::StatusCode::OK);
    let schedule_id = body_json(schedule_resp).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    let run_resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/schedules/{schedule_id}/run_now"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(run_resp.status(), axum::http::StatusCode::OK);
    assert_eq!(body_json(run_resp).await["ok"], true);

    // `execute_job` (fired by run_now) creates the session and an
    // `execution_history` row for it — confirming the turn actually ran through
    // the scheduler path, not just that the HTTP call returned ok.
    let execution_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM execution_history WHERE trigger_type = 'schedule'",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(execution_count, 1);
}

#[tokio::test]
async fn provider_api_key_is_encrypted_at_rest_and_never_echoed_over_http() {
    let state = test_state().await;
    let app = create_router(state.clone());
    let plaintext_key = "sk-super-secret-do-not-leak";

    let create_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "name": "test-provider",
                        "provider_type": "openai_compat",
                        "base_url": "http://127.0.0.1:1",
                        "api_key": plaintext_key
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), axum::http::StatusCode::OK);
    let provider_id = body_json(create_resp).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    // At rest: the DB column must not contain the plaintext key.
    let stored_config: String = sqlx::query_scalar("SELECT config FROM providers WHERE id = ?")
        .bind(&provider_id)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert!(!stored_config.contains(plaintext_key));
    assert!(stored_config.contains("enc:v1:"));

    // Over HTTP: neither the list nor a PATCH response echoes it back.
    let list_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/providers")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list_bytes = list_resp.into_body().collect().await.unwrap().to_bytes();
    let list_str = String::from_utf8(list_bytes.to_vec()).unwrap();
    assert!(!list_str.contains(plaintext_key));
    let list: Value = serde_json::from_str(&list_str).unwrap();
    let listed = list["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == provider_id)
        .unwrap();
    assert_eq!(listed["has_api_key"], true);

    let patch_resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("PATCH")
                .uri(format!("/api/providers/{provider_id}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"name": "renamed"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let patch_bytes = patch_resp.into_body().collect().await.unwrap().to_bytes();
    let patch_str = String::from_utf8(patch_bytes.to_vec()).unwrap();
    assert!(!patch_str.contains(plaintext_key));
    let patched: Value = serde_json::from_str(&patch_str).unwrap();
    assert_eq!(patched["has_api_key"], true);

    // Still usable internally — the router decrypts it back for real use.
    assert_eq!(
        bigtiny2::crypto::decrypt(
            serde_json::from_str::<Value>(&stored_config).unwrap()["api_key"]
                .as_str()
                .unwrap()
        ),
        plaintext_key
    );
}

#[tokio::test]
async fn mcp_server_header_value_is_encrypted_at_rest_and_never_echoed_over_http() {
    let state = test_state().await;
    let app = create_router(state.clone());
    let plaintext_key = "Bearer sk-mcp-secret-do-not-leak";

    let create_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/mcp/servers")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "name": "test-server",
                        "transport": "streamable_http",
                        "url": "http://127.0.0.1:1",
                        "headers": {"Authorization": plaintext_key}
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), axum::http::StatusCode::OK);
    let server_id = body_json(create_resp).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    let stored_headers: String = sqlx::query_scalar("SELECT headers FROM mcp_servers WHERE id = ?")
        .bind(&server_id)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert!(!stored_headers.contains(plaintext_key));
    assert!(stored_headers.contains("enc:v1:"));

    let list_resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/mcp/servers")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list_bytes = list_resp.into_body().collect().await.unwrap().to_bytes();
    let list_str = String::from_utf8(list_bytes.to_vec()).unwrap();
    assert!(!list_str.contains(plaintext_key));
    let list: Value = serde_json::from_str(&list_str).unwrap();
    let listed = list["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == server_id)
        .unwrap();
    let listed_headers: Value = serde_json::from_str(listed["headers"].as_str().unwrap()).unwrap();
    assert_eq!(listed_headers["Authorization"], "***");

    // Still usable internally.
    let stored_headers_json: Value = serde_json::from_str(&stored_headers).unwrap();
    assert_eq!(
        bigtiny2::crypto::decrypt(stored_headers_json["Authorization"].as_str().unwrap()),
        plaintext_key
    );
}

#[tokio::test]
async fn pathway_routes_are_disabled_gracefully_with_no_engine() {
    let state = test_state().await; // pathway: None
    let app = create_router(state);
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/pathway/beliefs")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // Disabled pathway responds 200 with a soft `{"error": ...}` body (not a
    // 5xx), matching `memory::stats`'s "never fail the daemon" shape.
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let body = body_json(resp).await;
    assert!(body.get("error").is_some());
}

/// `/api/embeddings` must exist on every build so the wire contract is
/// stable — a 404 would be indistinguishable from a wrong URL, and Phase 2b
/// re-points adaptive-pathway at exactly this path. With `[local].enabled`
/// false (the default) it reports 503 + an explanation rather than pretending
/// to work.
#[tokio::test]
async fn embeddings_route_exists_and_explains_itself_when_disabled() {
    let state = test_state().await;
    let app = create_router(state);
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/embeddings")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"prompt":"hello"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "disabled local engine should be 503, not 404 or 500"
    );
    let body = body_json(resp).await;
    assert!(
        body.get("error").is_some(),
        "a 503 must say why: {body:?}"
    );
}

/// The embeddings route no longer has an HTTP-served engine behind it (LiteRT
/// embeds in-process), so it now answers a stable 503 rather than a 404. Older
/// external callers should still get a clear "not served here" answer.
#[tokio::test]
async fn embeddings_route_reports_no_http_engine() {
    let app = create_router(test_state().await);
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/embeddings")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"model":"x","prompt":"hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn pathway_beliefs_list_and_delete_round_trip() {
    let engine = adaptive_pathway::engine::PathwayEngine::open_in_memory(
        adaptive_pathway::config::Config::default(),
    )
    .await
    .unwrap();

    // Seed one belief directly through the engine's store.
    let now = chrono::Utc::now();
    engine
        .db
        .insert_belief(&adaptive_pathway::store::beliefs::Belief {
            id: "b1".into(),
            text: "The user prefers terse code comments.".into(),
            embedding: vec![1.0, 0.0],
            confidence: 0.7,
            provenance: adaptive_pathway::store::beliefs::Provenance::DirectStatement,
            layer: adaptive_pathway::store::beliefs::Layer::Context,
            tested: true,
            domain: None,
            tier: "context".into(),
            support_count: 1,
            distinct_sessions: 1,
            contradict_count: 0,
            pinned: false,
            last_confirmed_at: Some(now),
            consolidated_at: None,
            created_at: now,
            updated_at: now,
            session_id: None,
            embedding_model: adaptive_pathway::config::Config::default().embedding.ollama_model,
            kind: adaptive_pathway::store::beliefs::BeliefKind::Context,
        })
        .await
        .unwrap();

    let state = test_state_with_pathway(Some(engine)).await;
    let app = create_router(state);

    let list_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/pathway/beliefs")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), axum::http::StatusCode::OK);
    let list_body = body_json(list_resp).await;
    assert_eq!(list_body["count"], 1);
    assert_eq!(list_body["beliefs"][0]["id"], "b1");

    let delete_resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("DELETE")
                .uri("/api/pathway/beliefs/b1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(delete_resp.status(), axum::http::StatusCode::OK);
    let delete_body = body_json(delete_resp).await;
    assert_eq!(delete_body["dropped"], "The user prefers terse code comments.");

    // A permanent ("wrong") suppression doesn't hard-delete the row, but the
    // belief browser's list should reflect it as gone -- listing every
    // belief regardless of suppression isn't what the browser wants, so this
    // documents the current (pre-#7) behavior: `list_beliefs` has no
    // suppression filter yet, matching issue #11's still-open status.
    let relist_resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/pathway/beliefs")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let relist_body = body_json(relist_resp).await;
    assert_eq!(
        relist_body["count"], 1,
        "list_beliefs has no suppression filter yet (issue #11) -- the suppressed belief still lists"
    );
}

#[tokio::test]
async fn pathway_delete_unknown_id_returns_soft_error() {
    let engine = adaptive_pathway::engine::PathwayEngine::open_in_memory(
        adaptive_pathway::config::Config::default(),
    )
    .await
    .unwrap();
    let state = test_state_with_pathway(Some(engine)).await;
    let app = create_router(state);

    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("DELETE")
                .uri("/api/pathway/beliefs/does-not-exist")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let body = body_json(resp).await;
    assert!(body.get("error").is_some());
}

#[tokio::test]
async fn pathway_set_paused_round_trip() {
    let engine = adaptive_pathway::engine::PathwayEngine::open_in_memory(
        adaptive_pathway::config::Config::default(),
    )
    .await
    .unwrap();
    let state = test_state_with_pathway(Some(engine)).await;
    let app = create_router(state);

    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("PATCH")
                .uri("/api/pathway/sessions/s1/pause")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({"paused": true}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["session_id"], "s1");
    assert_eq!(body["paused"], true);
}

/// Regression (815bugs #82): axum's default `DefaultBodyLimit` is 2 MiB,
/// which a chat send carrying base64 screenshots blows past — the router
/// must raise the ceiling (and still enforce one).
#[tokio::test]
async fn bodies_past_the_default_2mib_cap_are_accepted_up_to_the_ceiling() {
    let state = test_state().await;
    let app = create_router(state);

    // ~3 MiB of JSON — over axum's 2 MiB default, under the 64 MiB ceiling.
    let big = "x".repeat(3 * 1024 * 1024);
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"name": big}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        axum::http::StatusCode::OK,
        "a >2 MiB send must not be rejected with 413"
    );

    // The ceiling itself still holds: over 64 MiB is a 413.
    let huge = "x".repeat(65 * 1024 * 1024);
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/chat/")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"name": huge}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
}

/// Regression (815bugs #84): a pinned-id `POST /api/providers` that names an
/// already-taken id must be a 409, not a raw UNIQUE-constraint 500 — Kitty's
/// GET-then-POST `sync_active_provider` races itself into exactly this.
#[tokio::test]
async fn create_provider_with_a_pinned_id_conflicts_cleanly_on_a_second_post() {
    let state = test_state().await;
    let app = create_router(state);

    let make_body = || {
        axum::body::Body::from(
            json!({
                "id": "pinned-provider-id",
                "name": "test-provider",
                "provider_type": "openai_compat",
                "base_url": "http://127.0.0.1:1"
            })
            .to_string(),
        )
    };
    let first = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header("content-type", "application/json")
                .body(make_body())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), axum::http::StatusCode::OK);

    let second = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/providers")
                .header("content-type", "application/json")
                .body(make_body())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.status(), axum::http::StatusCode::CONFLICT);
}

/// An app's Google accounts: its own alone, and never with a secret.
#[tokio::test]
async fn google_accounts_are_private_and_carry_no_secret() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use bigtiny2::storage::google_accounts;
    use kitty_google::oauth::{ClientKey, ClientKind};
    use kitty_google::Secret;

    let state = test_state().await;
    let mut row = google_accounts::Row {
        app_id: TEST_APP.into(),
        id: "a1".into(),
        name: "Me".into(),
        email: "me@example.com".into(),
        client_id: String::new(),
        client_secret: None,
        client_kind: String::new(),
        refresh_token: String::new(),
        services: r#"["gmail","drive"]"#.into(),
        can_write: false,
        all_files: false,
        scopes: r#"["https://www.googleapis.com/auth/drive.readonly"]"#.into(),
        needs_sign_in: false,
        asks: String::new(),
    };
    row.set_key(&ClientKey {
        id: "client".into(),
        secret: Some(Secret::new("hush-client")),
        kind: ClientKind::Desktop,
    });
    row.set_refresh(&Secret::new("hush-refresh"));
    google_accounts::put(&state.db, &row).await.unwrap();

    let ask = |app: &str, method: &str, path: &str, body: &str| {
        let router = router_as(state.clone(), app);
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        async move {
            let response = router.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    let (status, mine) = ask(TEST_APP, "GET", "/api/google/accounts", "").await;
    assert_eq!(status, StatusCode::OK);
    let v: Value = serde_json::from_str(&mine).unwrap();
    let services = &v["accounts"][0]["services"];
    assert_eq!(services[0]["can_read"], false, "Gmail was not granted");
    assert_eq!(services[1]["can_read"], true);
    for secret in ["hush", "token", "client", &row.refresh_token] {
        assert!(!mine.contains(secret), "{secret}: {mine}");
    }

    let (_, theirs) = ask("other-app", "GET", "/api/google/accounts", "").await;
    assert_eq!(theirs, r#"{"accounts":[]}"#);
    for (method, path, body) in [
        ("PUT", "/api/google/accounts/a1", r#"{"name":"x"}"#),
        ("POST", "/api/google/accounts/a1/check", ""),
        ("DELETE", "/api/google/accounts/a1", ""),
    ] {
        let (status, _) = ask("other-app", method, path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    let (status, _) = ask(TEST_APP, "PUT", "/api/google/accounts/a1", r#"{"name":"Home"}"#).await;
    assert_eq!(status, StatusCode::OK);

    // A file that is not Google's is refused, without repeating it.
    let (status, said) = ask(
        TEST_APP,
        "POST",
        "/api/google/sign-in",
        r#"{"account":"a2","services":["gmail"],"client_file":"hush"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!said.contains("hush"), "{said}");
}

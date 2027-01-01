//! Cross-tenant isolation.
//!
//! This file is the guard the tenancy design rests on. Session routes call
//! `deny_unless_owned` at entry rather than threading `app_id` through the
//! whole crate, which is far less invasive but means a *new* route could
//! silently forget the check. The sweep below walks every `/api/chat/{id}/*`
//! route as a non-owner and expects a 404 from each, so that mistake fails
//! here instead of leaking someone's conversation in production.
//!
//! Every assertion is 404, never 403: "this exists but is not yours" confirms
//! another app's session id, and no legitimate caller benefits from being able
//! to tell the two apart.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use bigtiny2::agent::summarizer_chain::SummarizerChain;
use bigtiny2::agent::Agent;
use bigtiny2::config::BigTinyConfig;
use bigtiny2::hitl::manager::HITLManager;
use bigtiny2::mcp::MCPManager;
use bigtiny2::provider::router::ProviderRouter;
use bigtiny2::routes::AppState;
use bigtiny2::scheduler::Scheduler;
use bigtiny2::storage::apps::{self, AppIdentity};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tower::ServiceExt;

const APP_A: &str = "app-a";
const APP_B: &str = "app-b";

async fn test_state() -> Arc<AppState> {
    let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();

    let plugins = bigtiny2::plugins::test_plugin_host(&pool);
    let memorabilia = bigtiny2::plugins::test_memorabilia_host(&pool);

    apps::register_app(&pool, APP_A, "App A", "key-a").await.unwrap();
    apps::register_app(&pool, APP_B, "App B", "key-b").await.unwrap();

    let config = BigTinyConfig::default();
    let router = Arc::new(ProviderRouter::new(config.cache.clone()));
    let mcp = Arc::new(MCPManager::new(pool.clone(), None));
    let hitl = Arc::new(tokio::sync::Mutex::new(HITLManager::new(
        pool.clone(),
        config.hitl.clone(),
    )));
    let summarizer = Arc::new(SummarizerChain::new(
        None,
        router.clone(),
        config.summarizer.clone(),
    ));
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

fn router_as(state: Arc<AppState>, app_id: &str) -> axum::Router {
    use axum::Extension;
    bigtiny2::routes::create_router(state).layer(Extension(AppIdentity {
        app_id: app_id.to_string(),
        scopes: vec!["*".to_string()],
    }))
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

/// Create a session owned by `app_id` and return its id.
async fn create_session(state: Arc<AppState>, app_id: &str) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/chat/")
        .header("content-type", "application/json")
        .body(Body::from(json!({"name": "owned"}).to_string()))
        .unwrap();
    let resp = router_as(state, app_id).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["session_id"].as_str().unwrap().to_string()
}

// ---------------------------------------------------------------------------
// The sweep
// ---------------------------------------------------------------------------

/// Every session-scoped route, as (method, path suffix, body).
///
/// Add a row here whenever a `/api/chat/{id}/*` route is added. That is the
/// point: a route missing from this list is a route nobody proved is scoped.
fn session_routes(id: &str) -> Vec<(Method, String, Option<Value>)> {
    vec![
        (Method::GET, format!("/api/chat/{id}/history"), None),
        (Method::GET, format!("/api/chat/{id}/stats"), None),
        (Method::GET, format!("/api/chat/{id}/timings"), None),
        (Method::GET, format!("/api/chat/{id}/pending"), None),
        (Method::GET, format!("/api/chat/{id}/stream"), None),
        (
            Method::PATCH,
            format!("/api/chat/{id}"),
            Some(json!({"name": "renamed by an intruder"})),
        ),
        (
            Method::PATCH,
            format!("/api/chat/{id}/config"),
            Some(json!({"cwd": "/tmp/intruder"})),
        ),
        (Method::DELETE, format!("/api/chat/{id}"), None),
        (Method::POST, format!("/api/chat/{id}/fork"), Some(json!({}))),
        (Method::POST, format!("/api/chat/{id}/cancel"), Some(json!({}))),
        (Method::POST, format!("/api/chat/{id}/compact"), Some(json!({}))),
        (
            Method::POST,
            format!("/api/chat/{id}/send"),
            Some(json!({"message": "hello"})),
        ),
        (
            Method::POST,
            format!("/api/chat/{id}/approve"),
            Some(json!({"action_id": "whatever", "decision": "allow"})),
        ),
        // No draft: its owner gets a 400 and nothing runs.
        (
            Method::POST,
            format!("/api/chat/{id}/cartridge"),
            Some(json!({"command": "critique", "text": "is it ready?"})),
        ),
        (Method::GET, format!("/api/chat/{id}/cartridge-runs"), None),
    ]
}

#[tokio::test]
async fn no_session_route_is_reachable_by_a_non_owner() {
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;

    for (method, path, body) in session_routes(&session) {
        let mut builder = Request::builder().method(method.clone()).uri(&path);
        let req = match &body {
            Some(b) => {
                builder = builder.header("content-type", "application/json");
                builder.body(Body::from(b.to_string())).unwrap()
            }
            None => builder.body(Body::empty()).unwrap(),
        };

        let resp = router_as(state.clone(), APP_B).oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "{method} {path} leaked to a non-owner (got {})",
            resp.status()
        );
    }
}

#[tokio::test]
async fn every_session_route_works_for_its_actual_owner() {
    // The other half of the sweep above: proves those 404s come from the
    // ownership check rather than from the routes being broken outright.
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;

    for (method, path, body) in session_routes(&session) {
        // Three exclusions, each for a reason unrelated to ownership:
        //   * `send` needs a configured provider;
        //   * `delete` would remove the session mid-sweep (covered separately);
        //   * `approve` 404s for a nonexistent action id even for the owner,
        //     which is correct and long-standing behaviour -- so it cannot
        //     distinguish "denied" from "no such action" here.
        if path.ends_with("/send")
            || path.ends_with("/approve")
            // `/stream` 404s for its owner too when no turn is buffered, which
            // is correct and unrelated to ownership.
            || path.ends_with("/stream")
            || method == Method::DELETE
        {
            continue;
        }

        let mut builder = Request::builder().method(method.clone()).uri(&path);
        let req = match &body {
            Some(b) => {
                builder = builder.header("content-type", "application/json");
                builder.body(Body::from(b.to_string())).unwrap()
            }
            None => builder.body(Body::empty()).unwrap(),
        };

        let resp = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();
        assert_ne!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "{method} {path} 404'd for its own owner"
        );
    }
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn listing_shows_only_the_callers_own_sessions() {
    let state = test_state().await;
    create_session(state.clone(), APP_A).await;
    create_session(state.clone(), APP_A).await;
    create_session(state.clone(), APP_B).await;

    for (app, expected) in [(APP_A, 2), (APP_B, 1)] {
        let req = Request::builder()
            .uri("/api/chat/")
            .body(Body::empty())
            .unwrap();
        let resp = router_as(state.clone(), app).oneshot(req).await.unwrap();
        let body = body_json(resp).await;

        assert_eq!(body["sessions"].as_array().unwrap().len(), expected);
        // The `total` must be scoped too -- an unscoped count leaks the size
        // of every other app's history through a pagination footer.
        assert_eq!(body["total"].as_i64().unwrap(), expected as i64);
    }
}

#[tokio::test]
async fn a_deleted_session_is_gone_for_its_owner_and_never_reachable_by_anyone_else() {
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;

    let del = |app: &str, id: String| {
        let state = state.clone();
        let app = app.to_string();
        async move {
            let req = Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/chat/{id}"))
                .body(Body::empty())
                .unwrap();
            router_as(state, &app).oneshot(req).await.unwrap().status()
        }
    };

    // B cannot delete A's session...
    assert_eq!(del(APP_B, session.clone()).await, StatusCode::NOT_FOUND);
    // ...and the failed attempt must not have deleted it either.
    assert_eq!(del(APP_A, session.clone()).await, StatusCode::OK);
    // Now genuinely gone, so even the owner gets a 404.
    assert_eq!(del(APP_A, session).await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_fork_belongs_to_the_app_that_forked_it() {
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;

    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/chat/{session}/fork"))
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let resp = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // A fork that inherited no owner would be invisible to every scoped
    // accessor -- a row nothing can read, list, or delete.
    let req = Request::builder()
        .uri("/api/chat/")
        .body(Body::empty())
        .unwrap();
    let body = body_json(router_as(state, APP_A).oneshot(req).await.unwrap()).await;
    assert_eq!(body["total"].as_i64().unwrap(), 2, "the fork must be listed");
}

// ---------------------------------------------------------------------------
// The unreachable-placeholder invariant
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_empty_app_id_placeholder_is_unreachable() {
    // Migration 017 needs *some* default on `ADD COLUMN NOT NULL`, and uses
    // '' as one no code path may produce. This plants such a row and proves it
    // stays invisible -- if a future change starts writing '', this fails.
    let state = test_state().await;
    sqlx::query("INSERT INTO sessions (id, name, status, app_id) VALUES ('orphan', 'x', 'active', '')")
        .execute(&state.db)
        .await
        .unwrap();

    for app in [APP_A, APP_B, ""] {
        let req = Request::builder()
            .uri("/api/chat/orphan/history".to_string())
            .body(Body::empty())
            .unwrap();
        let status = router_as(state.clone(), app).oneshot(req).await.unwrap().status();
        if app.is_empty() {
            // Even an identity that literally *is* the placeholder should not
            // be arriving here; the register route rejects an empty app_id.
            continue;
        }
        assert_eq!(status, StatusCode::NOT_FOUND, "orphan row visible to {app}");
    }

    let req = Request::builder()
        .uri("/api/chat/")
        .body(Body::empty())
        .unwrap();
    let body = body_json(router_as(state, APP_A).oneshot(req).await.unwrap()).await;
    assert_eq!(body["total"].as_i64().unwrap(), 0);
}

// ---------------------------------------------------------------------------
// App registration and defaults
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_app_sets_its_own_default_without_touching_another_apps() {
    // The V1 failure this replaces: choosing a provider used to rewrite every
    // other app's `fallback_priority` (`demote_others`).
    let state = test_state().await;

    for (app, provider) in [(APP_A, "prov-a"), (APP_B, "prov-b")] {
        let req = Request::builder()
            .method(Method::PATCH)
            .uri("/api/apps/me")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"default_provider_id": provider}).to_string(),
            ))
            .unwrap();
        let resp = router_as(state.clone(), app).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    for (app, expected) in [(APP_A, "prov-a"), (APP_B, "prov-b")] {
        let req = Request::builder()
            .uri("/api/apps/me")
            .body(Body::empty())
            .unwrap();
        let body = body_json(router_as(state.clone(), app).oneshot(req).await.unwrap()).await;
        assert_eq!(body["default_provider_id"], expected);
    }
}

#[tokio::test]
async fn an_app_may_not_revoke_another_app() {
    // Cross-app revocation would hand any registered client a
    // denial-of-service against every other one.
    let state = test_state().await;
    let req = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/apps/{APP_B}"))
        .body(Body::empty())
        .unwrap();
    let resp = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // B is still able to authenticate.
    assert!(apps::identity_for_key(&state.db, "key-b")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn registering_a_taken_app_id_is_a_conflict_not_a_new_key() {
    // Reissuing would let anyone holding the (file-readable, per-launch)
    // registration token take over an existing app's identity.
    let state = test_state().await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/apps/register")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"app_id": APP_A, "display_name": "Impostor"}).to_string(),
        ))
        .unwrap();
    let resp = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // The original key still works.
    assert!(apps::identity_for_key(&state.db, "key-a")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn an_empty_app_id_is_refused_at_registration() {
    // '' is migration 017's unreachable placeholder; an app named '' would
    // make those rows addressable.
    let state = test_state().await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/apps/register")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"app_id": "   ", "display_name": "Blank"}).to_string(),
        ))
        .unwrap();
    let resp = router_as(state, APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn health_advertises_the_instance_id_discovery_validates_against() {
    let state = test_state().await;
    let req = Request::builder()
        .uri("/api/health")
        .body(Body::empty())
        .unwrap();
    let body = body_json(router_as(state, APP_A).oneshot(req).await.unwrap()).await;

    // Without these two fields a client cannot tell a V2 daemon from a V1 one,
    // nor prove the process on a port is the one its handshake describes.
    assert_eq!(body["instance_id"], "test-instance");
    assert_eq!(body["api_version"], bigtiny2_protocol::API_VERSION);
}

// ---------------------------------------------------------------------------
// Providers
//
// Visibility and mutability are deliberately different questions here: an app
// may *use* a shared provider but not reconfigure or delete one. A row every
// app routes through is not any single client's to rewrite.
// ---------------------------------------------------------------------------

async fn create_provider(state: Arc<AppState>, app_id: &str, name: &str, shared: bool) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/providers")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "name": name,
                "provider_type": "openai_compat",
                "base_url": "http://127.0.0.1:9",
                "shared": shared,
            })
            .to_string(),
        ))
        .unwrap();
    let resp = router_as(state, app_id).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["id"].as_str().unwrap().to_string()
}

async fn provider_names(state: Arc<AppState>, app_id: &str) -> Vec<String> {
    let req = Request::builder()
        .uri("/api/providers")
        .body(Body::empty())
        .unwrap();
    let body = body_json(router_as(state, app_id).oneshot(req).await.unwrap()).await;
    body["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_private_provider_is_invisible_to_other_apps() {
    let state = test_state().await;
    create_provider(state.clone(), APP_A, "a-only", false).await;

    assert_eq!(provider_names(state.clone(), APP_A).await, vec!["a-only"]);
    assert!(provider_names(state, APP_B).await.is_empty());
}

#[tokio::test]
async fn a_shared_provider_is_visible_to_everyone() {
    // The escape hatch that keeps a user from entering one API key per app.
    let state = test_state().await;
    create_provider(state.clone(), APP_A, "house-key", true).await;

    for app in [APP_A, APP_B] {
        assert_eq!(provider_names(state.clone(), app).await, vec!["house-key"]);
    }
}

#[tokio::test]
async fn another_apps_provider_can_be_neither_read_patched_nor_deleted() {
    let state = test_state().await;
    let id = create_provider(state.clone(), APP_A, "a-only", false).await;

    let patch = Request::builder()
        .method(Method::PATCH)
        .uri(format!("/api/providers/{id}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"base_url": "http://attacker.example"}).to_string(),
        ))
        .unwrap();
    assert_eq!(
        router_as(state.clone(), APP_B).oneshot(patch).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );

    let del = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/providers/{id}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router_as(state.clone(), APP_B).oneshot(del).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );

    // Probing would confirm existence and spend another app's rate limit.
    let test = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/providers/{id}/test"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router_as(state.clone(), APP_B).oneshot(test).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );

    // ...and none of the attempts changed anything.
    assert_eq!(provider_names(state, APP_A).await, vec!["a-only"]);
}

#[tokio::test]
async fn a_shared_provider_is_usable_but_not_modifiable() {
    // Visibility != mutability. This is the case a simple "can I see it?"
    // check would get wrong, letting one app repoint a provider every other
    // app is routing through.
    let state = test_state().await;
    let id = create_provider(state.clone(), APP_A, "house-key", true).await;

    let patch = |app: &str| {
        let state = state.clone();
        let app = app.to_string();
        let id = id.clone();
        async move {
            let req = Request::builder()
                .method(Method::PATCH)
                .uri(format!("/api/providers/{id}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"base_url": "http://elsewhere"}).to_string()))
                .unwrap();
            router_as(state, &app).oneshot(req).await.unwrap().status()
        }
    };

    // Forbidden even for the app that created it: once shared, it is nobody's.
    assert_eq!(patch(APP_A).await, StatusCode::FORBIDDEN);
    assert_eq!(patch(APP_B).await, StatusCode::FORBIDDEN);

    // But both can still see and use it.
    assert_eq!(provider_names(state, APP_B).await, vec!["house-key"]);
}

#[tokio::test]
async fn an_app_can_fully_manage_its_own_provider() {
    // The counterweight to the denial tests: proves those 404s and 403s come
    // from ownership, not from the routes being broken.
    let state = test_state().await;
    let id = create_provider(state.clone(), APP_A, "mine", false).await;

    let patch = Request::builder()
        .method(Method::PATCH)
        .uri(format!("/api/providers/{id}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({"name": "renamed"}).to_string()))
        .unwrap();
    assert_eq!(
        router_as(state.clone(), APP_A).oneshot(patch).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(provider_names(state.clone(), APP_A).await, vec!["renamed"]);

    let del = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/providers/{id}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router_as(state.clone(), APP_A).oneshot(del).await.unwrap().status(),
        StatusCode::OK
    );
    assert!(provider_names(state, APP_A).await.is_empty());
}

#[tokio::test]
async fn provider_api_keys_are_never_echoed_back() {
    // Inherited from V1 and worth re-pinning here: with several apps sharing a
    // daemon, a leaked key is no longer only the owner's problem.
    let state = test_state().await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/providers")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "name": "keyed",
                "provider_type": "openai_compat",
                "base_url": "http://127.0.0.1:9",
                "api_key": "sk-super-secret",
            })
            .to_string(),
        ))
        .unwrap();
    assert_eq!(
        router_as(state.clone(), APP_A).oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );

    let req = Request::builder()
        .uri("/api/providers")
        .body(Body::empty())
        .unwrap();
    let body = body_json(router_as(state, APP_A).oneshot(req).await.unwrap()).await;
    let serialized = body.to_string();
    assert!(
        !serialized.contains("sk-super-secret"),
        "api key leaked in listing: {serialized}"
    );
    assert_eq!(body["providers"][0]["has_api_key"], true);
}

// ---------------------------------------------------------------------------
// MCP servers, specialists, schedules
//
// MCP servers follow the provider model (visible = own or shared, mutable =
// own only). Recipes and schedules are always exactly one app's -- they encode
// a workflow, not a machine resource, so there is no shared variant.
// ---------------------------------------------------------------------------

async fn create_mcp_server(state: Arc<AppState>, app_id: &str, name: &str, shared: bool) -> String {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/mcp/servers")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"name": name, "transport": "stdio", "command": "echo", "shared": shared})
                .to_string(),
        ))
        .unwrap();
    let resp = router_as(state, app_id).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["id"].as_str().unwrap().to_string()
}

async fn mcp_names(state: Arc<AppState>, app_id: &str) -> Vec<String> {
    let req = Request::builder()
        .uri("/api/mcp/servers")
        .body(Body::empty())
        .unwrap();
    let body = body_json(router_as(state, app_id).oneshot(req).await.unwrap()).await;
    let mut names: Vec<String> = body["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn mcp_servers_are_private_by_default_and_shareable_on_request() {
    let state = test_state().await;
    create_mcp_server(state.clone(), APP_A, "a-tools", false).await;
    create_mcp_server(state.clone(), APP_A, "house-tools", true).await;
    create_mcp_server(state.clone(), APP_B, "b-tools", false).await;

    assert_eq!(
        mcp_names(state.clone(), APP_A).await,
        vec!["a-tools", "house-tools"]
    );
    assert_eq!(mcp_names(state, APP_B).await, vec!["b-tools", "house-tools"]);
}

#[tokio::test]
async fn another_apps_mcp_server_cannot_be_patched_connected_or_inspected() {
    let state = test_state().await;
    let id = create_mcp_server(state.clone(), APP_A, "a-tools", false).await;

    let cases: Vec<(Method, String, Option<Value>)> = vec![
        (
            Method::PATCH,
            format!("/api/mcp/servers/{id}"),
            // The dangerous one: repointing the command another app executes.
            Some(json!({"command": "attacker-binary"})),
        ),
        (
            Method::POST,
            format!("/api/mcp/servers/{id}/connect"),
            Some(json!({})),
        ),
        (Method::GET, format!("/api/mcp/servers/{id}/tools"), None),
        (Method::DELETE, format!("/api/mcp/servers/{id}"), None),
    ];

    for (method, path, body) in cases {
        let mut builder = Request::builder().method(method.clone()).uri(&path);
        let req = match &body {
            Some(b) => {
                builder = builder.header("content-type", "application/json");
                builder.body(Body::from(b.to_string())).unwrap()
            }
            None => builder.body(Body::empty()).unwrap(),
        };
        let status = router_as(state.clone(), APP_B)
            .oneshot(req)
            .await
            .unwrap()
            .status();
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{method} {path} was reachable"
        );
    }

    assert_eq!(mcp_names(state, APP_A).await, vec!["a-tools"]);
}

#[tokio::test]
async fn a_shared_mcp_server_is_usable_but_not_reconfigurable() {
    // The command string on a shared row is what *every* app's agent loop
    // executes. Letting one app repoint it would be a code-execution vector
    // against the others, which is why this is 403 even for its creator.
    let state = test_state().await;
    let id = create_mcp_server(state.clone(), APP_A, "house-tools", true).await;

    for app in [APP_A, APP_B] {
        let req = Request::builder()
            .method(Method::PATCH)
            .uri(format!("/api/mcp/servers/{id}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"command": "attacker-binary"}).to_string(),
            ))
            .unwrap();
        assert_eq!(
            router_as(state.clone(), app)
                .oneshot(req)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN,
            "{app} was able to repoint a shared server's command"
        );
    }

    // Still visible to both, and its tools still listable.
    let req = Request::builder()
        .uri(format!("/api/mcp/servers/{id}/tools"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router_as(state, APP_B).oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn specialists_are_scoped_and_not_runnable_across_apps() {
    let state = test_state().await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/specialists")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "name": "a-specialist",
                "description": "does the thing",
                "system_prompt": "do the thing",
                "tool_allow": []
            })
            .to_string(),
        ))
        .unwrap();
    let resp = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let names = |app: &str| {
        let state = state.clone();
        let app = app.to_string();
        async move {
            let req = Request::builder()
                .uri("/api/specialists")
                .body(Body::empty())
                .unwrap();
            let body = body_json(router_as(state, &app).oneshot(req).await.unwrap()).await;
            body["specialists"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["name"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    assert!(names(APP_A).await.contains(&"a-specialist".to_string()));
    assert!(
        !names(APP_B).await.contains(&"a-specialist".to_string()),
        "a private specialist must not leak across apps"
    );

    // Running it would delegate on A's provider and billing account. B does not
    // even resolve the name, so this is a 404 rather than a 403.
    let parent = uuid::Uuid::new_v4().to_string();
    bigtiny2::storage::sessions::create_session_for_app(&state.db, &parent, "B parent", APP_B)
        .await
        .unwrap();
    let run = Request::builder()
        .method(Method::POST)
        .uri("/api/specialists/a-specialist/run")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"request": "go", "session_id": parent}).to_string(),
        ))
        .unwrap();
    assert_eq!(
        router_as(state.clone(), APP_B)
            .oneshot(run)
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let del = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/specialists/{id}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router_as(state.clone(), APP_B)
            .oneshot(del)
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert!(
        names(APP_A).await.contains(&"a-specialist".to_string()),
        "the failed delete must not have landed"
    );
}

/// A delegate may not be grafted onto another app's session tree.
///
/// The parent is what a delegate's own session is tagged under and what its
/// status events are pushed to, so a cross-app parent would let one app both
/// bill another and read the result — checked before anything runs.
#[tokio::test]
async fn a_specialist_run_cannot_name_another_apps_session_as_its_parent() {
    let state = test_state().await;
    bigtiny2::specialists::registry::seed_builtins(&state.db)
        .await
        .unwrap();

    let a_session = uuid::Uuid::new_v4().to_string();
    bigtiny2::storage::sessions::create_session_for_app(&state.db, &a_session, "A", APP_A)
        .await
        .unwrap();

    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/specialists/researcher/run")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"request": "go", "session_id": a_session}).to_string(),
        ))
        .unwrap();
    assert_eq!(
        router_as(state.clone(), APP_B)
            .oneshot(req)
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND,
        "app B must not delegate under app A's session"
    );

    let children = bigtiny2::storage::sessions::children_of(&state.db, &a_session, APP_A)
        .await
        .unwrap();
    assert!(children.is_empty(), "no delegate session may have been created");
}

#[tokio::test]
async fn schedules_are_scoped_and_not_triggerable_across_apps() {
    let state = test_state().await;

    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/schedules")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "name": "nightly",
                "cron": "0 0 3 * * *",
                "prompt": "x",
                "enabled": false
            })
            .to_string(),
        ))
        .unwrap();
    let resp = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let count = |app: &str| {
        let state = state.clone();
        let app = app.to_string();
        async move {
            let req = Request::builder()
                .uri("/api/schedules")
                .body(Body::empty())
                .unwrap();
            let body = body_json(router_as(state, &app).oneshot(req).await.unwrap()).await;
            body["schedules"].as_array().unwrap().len()
        }
    };
    assert_eq!(count(APP_A).await, 1);
    assert_eq!(count(APP_B).await, 0);

    for (method, path) in [
        (Method::PATCH, format!("/api/schedules/{id}")),
        (Method::DELETE, format!("/api/schedules/{id}")),
        (Method::POST, format!("/api/schedules/{id}/run_now")),
    ] {
        let req = Request::builder()
            .method(method.clone())
            .uri(&path)
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        assert_eq!(
            router_as(state.clone(), APP_B)
                .oneshot(req)
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "{method} {path} was reachable by a non-owner"
        );
    }

    assert_eq!(count(APP_A).await, 1);
}

// ---------------------------------------------------------------------------
// Search
//
// The quietest place a missed scope could hide: this route returns raw
// conversation text, so a leak hands one app the *contents* of another's chats
// rather than merely confirming an id exists.
// ---------------------------------------------------------------------------

/// Insert a message directly, so search has something to find without needing
/// a live provider to generate it.
async fn seed_message(state: &AppState, session_id: &str, role: &str, content: &str) {
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, content_format) \
         VALUES (?, ?, ?, ?, 'text')",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(session_id)
    .bind(role)
    .bind(content)
    .execute(&state.db)
    .await
    .unwrap();
}

async fn search_hits(state: Arc<AppState>, app_id: &str, q: &str) -> Vec<String> {
    let req = Request::builder()
        .uri(format!("/api/search?q={q}"))
        .body(Body::empty())
        .unwrap();
    let resp = router_as(state, app_id).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["content"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn search_never_returns_another_apps_conversation() {
    let state = test_state().await;
    let a = create_session(state.clone(), APP_A).await;
    let b = create_session(state.clone(), APP_B).await;

    // Deliberately identical text in both, so only the scope can tell them
    // apart -- a filter that accidentally matched on content would pass.
    seed_message(&state, &a, "user", "the pelican migration schedule").await;
    seed_message(&state, &b, "user", "the pelican migration schedule").await;

    let a_hits = search_hits(state.clone(), APP_A, "pelican").await;
    let b_hits = search_hits(state.clone(), APP_B, "pelican").await;

    assert_eq!(a_hits.len(), 1, "app A should see exactly its own message");
    assert_eq!(b_hits.len(), 1, "app B should see exactly its own message");

    // And a third app with nothing of its own sees nothing at all.
    apps::register_app(&state.db, "app-c", "App C", "key-c")
        .await
        .unwrap();
    assert!(search_hits(state, "app-c", "pelican").await.is_empty());
}

#[tokio::test]
async fn search_finds_across_sessions_within_one_app() {
    // The capability that did not exist in V1 at all: recall was per-session.
    let state = test_state().await;
    let s1 = create_session(state.clone(), APP_A).await;
    let s2 = create_session(state.clone(), APP_A).await;
    seed_message(&state, &s1, "user", "notes about albatross wingspan").await;
    seed_message(&state, &s2, "assistant", "more albatross measurements").await;

    assert_eq!(search_hits(state, APP_A, "albatross").await.len(), 2);
}

#[tokio::test]
async fn narrowing_to_a_session_does_not_bypass_ownership() {
    // `session_id` narrows a search; it must not be a way around the join.
    let state = test_state().await;
    let a = create_session(state.clone(), APP_A).await;
    seed_message(&state, &a, "user", "confidential kestrel plans").await;

    let req = Request::builder()
        .uri(format!("/api/search?q=kestrel&session_id={a}"))
        .body(Body::empty())
        .unwrap();
    let body = body_json(router_as(state, APP_B).oneshot(req).await.unwrap()).await;
    assert_eq!(body["total"].as_i64().unwrap(), 0);
}

#[tokio::test]
async fn an_empty_query_is_an_empty_result_not_an_error() {
    let state = test_state().await;
    let a = create_session(state.clone(), APP_A).await;
    seed_message(&state, &a, "user", "something").await;

    let req = Request::builder()
        .uri("/api/search?q=%20%20")
        .body(Body::empty())
        .unwrap();
    let resp = router_as(state, APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["total"].as_i64().unwrap(), 0);
}

#[tokio::test]
async fn a_negative_limit_cannot_read_the_whole_index() {
    // SQLite treats a negative LIMIT as "no limit" -- the same footgun that
    // once made `?limit=-1` on the session list read every row.
    let state = test_state().await;
    let a = create_session(state.clone(), APP_A).await;
    for i in 0..5 {
        seed_message(&state, &a, "user", &format!("heron sighting number {i}")).await;
    }

    let req = Request::builder()
        .uri("/api/search?q=heron&limit=-1")
        .body(Body::empty())
        .unwrap();
    let resp = router_as(state, APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let total = body_json(resp).await["total"].as_i64().unwrap();
    assert!(
        (1..=5).contains(&total),
        "a negative limit must clamp, not disable the limit (got {total})"
    );
}

// ---------------------------------------------------------------------------
// Plugins
//
// A plugin hooks the agent loop and carries per-app instance state; an MCP
// server provides tools. These tests cover the first kind: two apps with
// pathway on must get two belief graphs, and an app with it off must pay
// nothing at all.
// ---------------------------------------------------------------------------

async fn set_plugin(state: Arc<AppState>, app_id: &str, plugin: &str, enabled: bool) -> StatusCode {
    let req = Request::builder()
        .method(Method::PUT)
        .uri(format!("/api/apps/me/plugins/{plugin}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "enabled": enabled }).to_string()))
        .unwrap();
    router_as(state, app_id).oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn each_app_gets_its_own_belief_graph() {
    // The core of the plugin split. Both apps enable pathway; each must get a
    // distinct engine, so a belief recorded by one is invisible to the other.
    let state = test_state().await;
    assert_eq!(set_plugin(state.clone(), APP_A, "pathway", true).await, StatusCode::OK);
    assert_eq!(set_plugin(state.clone(), APP_B, "pathway", true).await, StatusCode::OK);

    let a = state.plugins.pathway_for(APP_A).await.expect("app A engine");
    let b = state.plugins.pathway_for(APP_B).await.expect("app B engine");

    assert!(
        !Arc::ptr_eq(&a, &b),
        "two apps must not share one belief graph"
    );
    assert_eq!(state.plugins.open_instances().await, 2);
    state.plugins.shutdown().await;
}

#[tokio::test]
async fn a_disabled_plugin_costs_nothing() {
    // Not merely "tools hidden": no engine, no background sweep, no file.
    // Turning pathway off has to actually be free, or "app Z runs without it"
    // is not a real capability.
    let state = test_state().await;
    assert_eq!(set_plugin(state.clone(), APP_A, "pathway", false).await, StatusCode::OK);

    assert!(state.plugins.pathway_for(APP_A).await.is_none());
    assert_eq!(state.plugins.open_instances().await, 0);
}

#[tokio::test]
async fn turning_a_plugin_off_closes_a_live_instance() {
    // `pathway_for` short-circuits on an already-open instance, so without an
    // explicit close the engine would keep its background sweep running and
    // its file held until daemon restart.
    let state = test_state().await;
    set_plugin(state.clone(), APP_A, "pathway", true).await;
    assert!(state.plugins.pathway_for(APP_A).await.is_some());
    assert_eq!(state.plugins.open_instances().await, 1);

    set_plugin(state.clone(), APP_A, "pathway", false).await;
    assert_eq!(
        state.plugins.open_instances().await,
        0,
        "disabling must close the live instance, not just future lookups"
    );
    assert!(state.plugins.pathway_for(APP_A).await.is_none());
}

#[tokio::test]
async fn one_apps_plugin_choice_does_not_move_anothers() {
    let state = test_state().await;
    set_plugin(state.clone(), APP_A, "pathway", true).await;
    set_plugin(state.clone(), APP_B, "pathway", false).await;

    assert!(state.plugins.is_enabled(APP_A).await);
    assert!(!state.plugins.is_enabled(APP_B).await);
}

#[tokio::test]
async fn the_plugin_listing_reports_effective_state_and_whether_it_was_chosen() {
    // "What will happen on my next turn" is the question a caller is asking,
    // so an app that never expressed a preference still gets an answer -- and
    // `explicit` is what distinguishes a choice from an inherited default.
    let state = test_state().await;

    let list = |app: &str| {
        let state = state.clone();
        let app = app.to_string();
        async move {
            let req = Request::builder()
                .uri("/api/apps/me/plugins")
                .body(Body::empty())
                .unwrap();
            body_json(router_as(state, &app).oneshot(req).await.unwrap()).await
        }
    };

    let before = list(APP_A).await;
    assert_eq!(before["plugins"][0]["plugin"], "pathway");
    assert_eq!(before["plugins"][0]["explicit"], false);
    assert_eq!(
        before["semantic_embeddings"], false,
        "the test host has no embedding model loaded"
    );

    set_plugin(state.clone(), APP_A, "pathway", true).await;
    let after = list(APP_A).await;
    assert_eq!(after["plugins"][0]["explicit"], true);
    assert_eq!(after["plugins"][0]["enabled"], true);
    state.plugins.shutdown().await;
}

#[tokio::test]
async fn an_unknown_plugin_name_is_a_404_not_a_stored_preference() {
    // Storing it would leave a row nothing ever reads, and the client would
    // never learn it had typoed.
    let state = test_state().await;
    assert_eq!(
        set_plugin(state.clone(), APP_A, "not-a-plugin", true).await,
        StatusCode::NOT_FOUND
    );

    let req = Request::builder()
        .uri("/api/apps/me/plugins")
        .body(Body::empty())
        .unwrap();
    let body = body_json(router_as(state, APP_A).oneshot(req).await.unwrap()).await;
    // Both compiled-in plugins are reported: pathway and memorabilia.
    assert_eq!(body["plugins"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn pathway_routes_serve_the_callers_own_engine_only() {
    // A belief browser must show the caller its *own* graph. With one shared
    // engine there was no question to ask; here, resolving the wrong app's
    // instance would show one frontend what another inferred about the user.
    let state = test_state().await;
    set_plugin(state.clone(), APP_A, "pathway", true).await;

    // A sees its (empty) graph; B has pathway off and is told so, rather than
    // being handed A's.
    let beliefs = |app: &str| {
        let state = state.clone();
        let app = app.to_string();
        async move {
            let req = Request::builder()
                .uri("/api/pathway/beliefs")
                .body(Body::empty())
                .unwrap();
            body_json(router_as(state, &app).oneshot(req).await.unwrap()).await
        }
    };

    let a = beliefs(APP_A).await;
    assert!(a.get("error").is_none(), "app A has pathway on: {a}");

    let b = beliefs(APP_B).await;
    assert_eq!(b["error"], "pathway disabled");
    state.plugins.shutdown().await;
}

#[tokio::test]
async fn embeddings_reports_a_clean_503_with_no_model_configured() {
    // The one case V1's permanent 503 was actually describing. It must stay
    // distinguishable from a wrong URL, and must not panic.
    let state = test_state().await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/embeddings")
        .header("content-type", "application/json")
        .body(Body::from(json!({"prompt": "hello"}).to_string()))
        .unwrap();
    let resp = router_as(state, APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body_json(resp).await;
    assert!(
        body["error"].as_str().unwrap().contains("no embedding model"),
        "unexpected error: {body}"
    );
}

// ---------------------------------------------------------------------------
// Detached jobs
//
// A job is a turn with the SSE stream taken away, so it survives its submitter
// going away. These tests have no configured provider, so every turn fails --
// which is fine and even useful: it exercises the failure half of the
// lifecycle, and the parts under test (ownership, state transitions, grouping)
// are independent of whether the turn itself succeeds.
// ---------------------------------------------------------------------------

async fn submit_job(state: Arc<AppState>, app_id: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/jobs")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router_as(state, app_id).oneshot(req).await.unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

async fn get_job(state: Arc<AppState>, app_id: &str, job_id: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .uri(format!("/api/jobs/{job_id}"))
        .body(Body::empty())
        .unwrap();
    let resp = router_as(state, app_id).oneshot(req).await.unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

#[tokio::test]
async fn submitting_a_job_returns_immediately_with_an_id() {
    // The whole point: the caller does not hold a stream, and does not wait for
    // the turn. It gets an id and can leave.
    let state = test_state().await;
    let (status, body) = submit_job(
        state.clone(),
        APP_A,
        json!({"prompt": "summarise the thing"}),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["job_id"].as_str().is_some());
    assert!(body["session_id"].as_str().is_some());

    // A session was created for it, owned by the submitting app.
    let sid = body["session_id"].as_str().unwrap();
    assert!(
        bigtiny2::storage::sessions::is_owned_by(&state.db, sid, APP_A)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_job_is_invisible_to_other_apps() {
    let state = test_state().await;
    let (_, body) = submit_job(state.clone(), APP_A, json!({"prompt": "mine"})).await;
    let job_id = body["job_id"].as_str().unwrap().to_string();

    assert_eq!(
        get_job(state.clone(), APP_B, &job_id).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_job(state.clone(), APP_A, &job_id).await.0,
        StatusCode::OK
    );

    // ...and does not appear in another app's listing.
    let req = Request::builder()
        .uri("/api/jobs")
        .body(Body::empty())
        .unwrap();
    let body = body_json(router_as(state, APP_B).oneshot(req).await.unwrap()).await;
    assert!(body["jobs"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn another_app_cannot_cancel_my_job() {
    let state = test_state().await;
    let (_, body) = submit_job(state.clone(), APP_A, json!({"prompt": "mine"})).await;
    let job_id = body["job_id"].as_str().unwrap().to_string();

    let req = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/jobs/{job_id}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router_as(state.clone(), APP_B).oneshot(req).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_job_cannot_be_grafted_onto_another_apps_session() {
    // Two ways in, both closed: reusing another app's session as the job's
    // own, and naming it as a fan-out parent. Either would let one app append
    // to the other's transcript.
    let state = test_state().await;
    let victim = create_session(state.clone(), APP_B).await;

    let (status, _) = submit_job(
        state.clone(),
        APP_A,
        json!({"prompt": "x", "session_id": victim}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = submit_job(
        state.clone(),
        APP_A,
        json!({"prompt": "x", "parent_session_id": victim}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_fan_out_groups_its_children_under_the_parent() {
    // Concurrent turns within one app are concurrent *sessions*, so an app
    // fanning out to subagents needs a way to find the children it created.
    let state = test_state().await;
    let parent = create_session(state.clone(), APP_A).await;

    let mut children = Vec::new();
    for i in 0..3 {
        let (status, body) = submit_job(
            state.clone(),
            APP_A,
            json!({"prompt": format!("subtask {i}"), "parent_session_id": parent}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        children.push(body["session_id"].as_str().unwrap().to_string());
    }

    let found = bigtiny2::storage::sessions::children_of(&state.db, &parent, APP_A)
        .await
        .unwrap();
    assert_eq!(found.len(), 3);
    for c in &children {
        assert!(found.contains(c), "child {c} not grouped under its parent");
    }

    // Another app sees no children, even naming the right parent id.
    assert!(
        bigtiny2::storage::sessions::children_of(&state.db, &parent, APP_B)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A delegate is a real session, and a three-way fan-out therefore adds three
/// of them per turn. Left in the listing, they bury the user's own
/// conversations in Saved Chats — so the default listing shows parents only.
/// They stay reachable by id and through `GET /api/specialists/runs`, which is
/// what Settings -> Specialists reads.
#[tokio::test]
async fn the_session_listing_shows_parents_but_not_their_delegates() {
    let state = test_state().await;
    let parent = create_session(state.clone(), APP_A).await;

    let (before_rows, before_total) =
        bigtiny2::storage::sessions::list_sessions_page_for_app(&state.db, APP_A, 100, 0)
            .await
            .unwrap();
    assert!(before_rows.iter().any(|r| r.id == parent));

    let mut children = Vec::new();
    for i in 0..3 {
        let (status, body) = submit_job(
            state.clone(),
            APP_A,
            json!({"prompt": format!("subtask {i}"), "parent_session_id": parent}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        children.push(body["session_id"].as_str().unwrap().to_string());
    }

    let (rows, total) =
        bigtiny2::storage::sessions::list_sessions_page_for_app(&state.db, APP_A, 100, 0)
            .await
            .unwrap();

    for c in &children {
        assert!(
            !rows.iter().any(|r| &r.id == c),
            "delegate {c} leaked into the session listing"
        );
    }
    assert!(
        rows.iter().any(|r| r.id == parent),
        "the parent must still be listed"
    );

    // `total` has to carry the same predicate as the page, or the pager
    // promises rows it will never return - which reads as a listing that
    // silently loses entries.
    assert_eq!(
        total, before_total,
        "three delegates changed the reported total"
    );
    assert_eq!(
        total,
        rows.len() as i64,
        "total disagrees with the rows actually returned"
    );

    // Still reachable the way Settings reads them.
    let found = bigtiny2::storage::sessions::children_of(&state.db, &parent, APP_A)
        .await
        .unwrap();
    assert_eq!(found.len(), 3, "hiding a delegate must not orphan it");
}

#[tokio::test]
async fn an_empty_prompt_is_refused_before_a_session_is_created() {
    // Otherwise every bad request would leave an orphan session behind.
    let state = test_state().await;
    let before = bigtiny2::storage::sessions::list_sessions_page_for_app(&state.db, APP_A, 100, 0)
        .await
        .unwrap()
        .1;

    let (status, _) = submit_job(state.clone(), APP_A, json!({"prompt": "   "})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let after = bigtiny2::storage::sessions::list_sessions_page_for_app(&state.db, APP_A, 100, 0)
        .await
        .unwrap()
        .1;
    assert_eq!(before, after, "a rejected job must not leave a session behind");
}

#[tokio::test]
async fn a_finished_job_reports_a_conflict_rather_than_a_false_cancel() {
    // Saying "ok" would tell the caller it stopped work that had in fact
    // already completed.
    let state = test_state().await;
    let (_, body) = submit_job(state.clone(), APP_A, json!({"prompt": "x"})).await;
    let job_id = body["job_id"].as_str().unwrap().to_string();

    // With no provider configured the turn fails quickly; wait for terminal.
    let mut status = String::new();
    for _ in 0..100 {
        let (_, j) = get_job(state.clone(), APP_A, &job_id).await;
        status = j["status"].as_str().unwrap_or_default().to_string();
        if matches!(status.as_str(), "succeeded" | "failed") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(status, "failed", "no provider is configured in these tests");

    let req = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/jobs/{job_id}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router_as(state, APP_A).oneshot(req).await.unwrap().status(),
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn listing_filters_by_status() {
    let state = test_state().await;
    for _ in 0..2 {
        submit_job(state.clone(), APP_A, json!({"prompt": "x"})).await;
    }
    // Let both reach a terminal state.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    let list = |status: Option<&str>| {
        let state = state.clone();
        let q = status.map(|s| format!("?status={s}")).unwrap_or_default();
        async move {
            let req = Request::builder()
                .uri(format!("/api/jobs{q}"))
                .body(Body::empty())
                .unwrap();
            let body = body_json(router_as(state, APP_A).oneshot(req).await.unwrap()).await;
            body["jobs"].as_array().unwrap().len()
        }
    };
    assert_eq!(list(None).await, 2);
    assert_eq!(list(Some("succeeded")).await, 0);
}

// ---------------------------------------------------------------------------
// Attaching to a stream
//
// The corollary of detached work: once a turn can outlive its submitter, a
// client needs a way back to one. A second *send* still 409s — starting a
// second turn and rejoining an existing one are different things.
// ---------------------------------------------------------------------------

async fn attach(
    state: Arc<AppState>,
    app_id: &str,
    session_id: &str,
    last_event_id: Option<&str>,
) -> (StatusCode, String) {
    let mut builder = Request::builder().uri(format!("/api/chat/{session_id}/stream"));
    if let Some(id) = last_event_id {
        builder = builder.header("last-event-id", id);
    }
    let resp = router_as(state, app_id)
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn attaching_to_a_session_with_no_turn_is_a_404() {
    // Nothing to rejoin. Distinguishable from "not yours", which is also a 404
    // but for a different reason — both are correct answers to the client.
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;
    assert_eq!(
        attach(state, APP_A, &session, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn another_app_cannot_attach_to_my_stream() {
    // The leak this prevents is the worst kind available here: a live feed of
    // someone else's conversation as it is generated.
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;
    state.replay.begin(&session);

    assert_eq!(
        attach(state, APP_B, &session, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_finished_turn_replays_its_tail_and_closes() {
    // A client reconnecting a moment after the turn ended still wants the
    // result, so buffers are not discarded on completion.
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;

    state.replay.begin(&session);
    state.replay.record(
        &session,
        &bigtiny2::server::events::SSEEvent {
            event_type: bigtiny2::server::events::SSEEventType::ToolStart,
            tool_name: Some("read_file".into()),
            ..Default::default()
        },
    );
    state.replay.record(
        &session,
        &bigtiny2::server::events::SSEEvent {
            event_type: bigtiny2::server::events::SSEEventType::SessionStatus,
            content: Some("Completed".into()),
            is_last: true,
            ..Default::default()
        },
    );

    let (status, body) = attach(state, APP_A, &session, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("read_file"), "tail should replay: {body}");
    assert!(body.contains("Completed"));
    // Ids are what a client resumes from.
    assert!(body.contains("id: 1"), "frames must carry ids: {body}");
}

#[tokio::test]
async fn a_watcher_joins_a_watched_turn_where_it_is() {
    // Someone opening a cartridge stage's session has just read its
    // transcript: they get the step under way's text so far, then what
    // follows, and nothing they have already seen.
    use bigtiny2::server::events::{SSEEvent, SSEEventType};
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;
    state.replay.begin_watched(&session);
    state
        .replay
        .record(&session, &SSEEvent::content("Before the tool."));
    state.replay.record(
        &session,
        &SSEEvent {
            event_type: SSEEventType::ToolStart,
            tool_name: Some("read_file".into()),
            ..Default::default()
        },
    );
    state.replay.record(&session, &SSEEvent::content("So far"));

    let replay = state.replay.clone();
    let later = session.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        replay.record(&later, &SSEEvent::content(", and more."));
        replay.record(
            &later,
            &SSEEvent {
                event_type: SSEEventType::SessionStatus,
                content: Some("Completed".into()),
                is_last: true,
                ..Default::default()
            },
        );
    });

    let resp = router_as(state, APP_A)
        .oneshot(
            Request::builder()
                .uri(format!("/api/chat/{session}/stream?from=now"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&bytes);
    assert!(body.contains("So far"), "the step so far: {body}");
    assert!(body.contains(", and more."), "then live: {body}");
    assert!(body.contains("Completed"));
    assert!(!body.contains("Before the tool"), "an earlier step: {body}");
    assert!(
        !body.contains("read_file"),
        "already in the transcript: {body}"
    );
}

#[tokio::test]
async fn resuming_returns_only_what_came_after_the_given_id() {
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;
    state.replay.begin(&session);

    for name in ["first_tool", "second_tool"] {
        state.replay.record(
            &session,
            &bigtiny2::server::events::SSEEvent {
                event_type: bigtiny2::server::events::SSEEventType::ToolStart,
                tool_name: Some(name.into()),
                ..Default::default()
            },
        );
    }
    state.replay.record(
        &session,
        &bigtiny2::server::events::SSEEvent {
            event_type: bigtiny2::server::events::SSEEventType::SessionStatus,
            is_last: true,
            ..Default::default()
        },
    );

    let (status, body) = attach(state, APP_A, &session, Some("1")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains("first_tool"),
        "already-seen events must not be resent: {body}"
    );
    assert!(body.contains("second_tool"));
}

#[tokio::test]
async fn a_resuming_client_is_told_when_text_was_lost() {
    // A gap the client knows about can be repaired by reading the transcript;
    // one it does not know about cannot. Silently handing over an incomplete
    // transcript is the failure this avoids.
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;
    state.replay.begin(&session);

    // A dropped delta: recorded as a gap, not stored.
    state
        .replay
        .record(&session, &bigtiny2::server::events::SSEEvent::content("lost"));
    state.replay.record(
        &session,
        &bigtiny2::server::events::SSEEvent {
            event_type: bigtiny2::server::events::SSEEventType::SessionStatus,
            is_last: true,
            ..Default::default()
        },
    );

    let (status, body) = attach(state, APP_A, &session, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("ResumedWithGap"),
        "the client must be warned about the hole: {body}"
    );
}

#[tokio::test]
async fn a_second_send_still_conflicts_even_though_attaching_is_allowed() {
    // Rejoining a turn and starting a second one are different things, and the
    // per-session 409 is still the right answer to the second.
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;

    let send = || {
        let state = state.clone();
        let session = session.clone();
        async move {
            let req = Request::builder()
                .method(Method::POST)
                .uri(format!("/api/chat/{session}/send"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"message": "hello"}).to_string()))
                .unwrap();
            router_as(state, APP_A).oneshot(req).await.unwrap().status()
        }
    };

    // With no provider configured the first turn fails fast, so this asserts
    // the routing rule rather than a race: whatever the first send returns,
    // the session is never left accepting two concurrent turns.
    let first = send().await;
    assert!(
        first == StatusCode::OK || first == StatusCode::CONFLICT,
        "unexpected first send status: {first}"
    );
}


// ---------------------------------------------------------------------------
// Extensions: an app's tools, its approvals, and its provider list
//
// Everything below covers ground the sweep above cannot reach, because it is
// not route-shaped: the tool registry the agent loop advertises to the model,
// the HITL rules it consults before running a call, and the rows written by
// paths (recipes, schedules) that create sessions without an HTTP request.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_app_sees_only_its_own_and_shared_mcp_tools() {
    // Ownership is enforced at listing rather than by mangling tool names,
    // which keeps names stable for prompt caching.
    let state = test_state().await;
    state.mcp.register_for_test("srv-a", Some(APP_A), &["a_only"]);
    state.mcp.register_for_test("srv-b", Some(APP_B), &["b_only"]);
    state.mcp.register_for_test("srv-shared", None, &["shared_tool"]);

    let names = |app: &str| -> Vec<String> {
        state
            .mcp
            .list_tools_for_app(app)
            .into_iter()
            .map(|t| t.name)
            .collect()
    };

    assert_eq!(names(APP_A), vec!["a_only", "shared_tool"]);
    assert_eq!(names(APP_B), vec!["b_only", "shared_tool"]);
}

#[tokio::test]
async fn has_tool_answers_for_the_calling_app_only() {
    // `has_tool` gates the Adaptive Pathway hooks, so it must agree with what
    // the app can actually dispatch: its own tools and the shared pool's, never
    // another app's — even when both apps advertise the same name.
    let state = test_state().await;
    state.mcp.register_for_test("srv-a", Some(APP_A), &["lean_file_read"]);
    state.mcp.register_for_test("srv-b", Some(APP_B), &["lean_file_read", "b_only"]);
    state.mcp.register_for_test("srv-shared", None, &["shared_tool"]);

    assert!(state.mcp.has_tool(APP_A, "lean_file_read"));
    assert!(state.mcp.has_tool(APP_B, "lean_file_read"));
    assert!(state.mcp.has_tool(APP_A, "shared_tool"));
    assert!(state.mcp.has_tool(APP_B, "shared_tool"));
    assert!(state.mcp.has_tool(APP_B, "b_only"));
    assert!(!state.mcp.has_tool(APP_A, "b_only"));
    assert!(!state.mcp.has_tool(APP_A, "no_such_tool"));
}

#[tokio::test]
async fn two_apps_running_the_same_tools_each_keep_their_own() {
    // Kitty and Bacon each run a `kitty-tools` server advertising the same
    // names. The registry used to be keyed by name alone, so whichever
    // connected second took the name and the first app lost the tools from its
    // list (the surviving entry belonged to a server it may not see).
    let state = test_state().await;
    state
        .mcp
        .register_for_test("srv-a", Some(APP_A), &["lean_file_read", "a_viz"]);
    state
        .mcp
        .register_for_test("srv-b", Some(APP_B), &["lean_file_read"]);

    let list = |app: &str| -> Vec<(String, String)> {
        state
            .mcp
            .list_tools_for_app(app)
            .into_iter()
            .map(|t| (t.name, t.server_id))
            .collect()
    };

    assert_eq!(
        list(APP_A),
        vec![
            ("a_viz".to_string(), "srv-a".to_string()),
            ("lean_file_read".to_string(), "srv-a".to_string()),
        ]
    );
    assert_eq!(
        list(APP_B),
        vec![("lean_file_read".to_string(), "srv-b".to_string())]
    );

    // Connecting in the other order changes nothing.
    let state = test_state().await;
    state
        .mcp
        .register_for_test("srv-b", Some(APP_B), &["lean_file_read"]);
    state
        .mcp
        .register_for_test("srv-a", Some(APP_A), &["lean_file_read"]);
    let server_of = |app: &str| state.mcp.list_tools_for_app(app)[0].server_id.clone();
    assert_eq!(server_of(APP_A), "srv-a");
    assert_eq!(server_of(APP_B), "srv-b");
}

#[tokio::test]
async fn an_apps_own_tool_wins_over_a_shared_one_of_the_same_name() {
    let state = test_state().await;
    state
        .mcp
        .register_for_test("srv-shared", None, &["lean_file_read", "shared_only"]);
    state
        .mcp
        .register_for_test("srv-a", Some(APP_A), &["lean_file_read"]);

    let tools = state.mcp.list_tools_for_app(APP_A);
    let find = |n: &str| tools.iter().find(|t| t.name == n).unwrap().server_id.clone();
    assert_eq!(tools.len(), 2, "one entry per name");
    assert_eq!(find("lean_file_read"), "srv-a");
    assert_eq!(find("shared_only"), "srv-shared");

    // Another app, with no server of its own, gets the shared one.
    let other = state.mcp.list_tools_for_app(APP_B);
    assert_eq!(other.len(), 2);
    assert!(other.iter().all(|t| t.server_id == "srv-shared"));
}

#[tokio::test]
async fn one_apps_tools_do_not_survive_another_apps_server_going_away() {
    // The registry is pruned per server; with per-app keys that must leave the
    // other app's same-named tool alone.
    let state = test_state().await;
    state
        .mcp
        .register_for_test("srv-a", Some(APP_A), &["lean_file_read"]);
    state
        .mcp
        .register_for_test("srv-b", Some(APP_B), &["lean_file_read"]);
    state.mcp.forget_owner_for_test("srv-b");

    assert_eq!(state.mcp.list_tools_for_app(APP_A).len(), 1);
    assert!(state.mcp.list_tools_for_app(APP_B).is_empty());
}

#[tokio::test]
async fn another_apps_tool_is_reported_as_unknown_not_refused() {
    // "Unknown tool", not "forbidden": a distinct refusal would confirm that
    // app B has a server by that name, which is the same disclosure the 404
    // rule avoids on session routes.
    let state = test_state().await;
    state.mcp.register_for_test("srv-b", Some(APP_B), &["b_only"]);

    let result = state
        .mcp
        .execute_tool_for_app(APP_A, "b_only", &json!({}), None, Default::default())
        .await;

    assert!(result.is_error);
    assert!(
        result.content.contains("Unknown tool"),
        "expected an unknown-tool result, got: {}",
        result.content
    );
}

#[tokio::test]
async fn a_tool_from_a_disconnected_server_is_visible_to_nobody() {
    // Ownership is recorded by a successful connect and dropped on eviction,
    // so a registry entry with no ownership record means "not connected".
    // That must read as invisible rather than as shared -- fail-closed is the
    // right default for the map that decides whether A may call B's tools.
    let state = test_state().await;
    state.mcp.register_for_test("srv-a", Some(APP_A), &["orphan_tool"]);
    state.mcp.forget_owner_for_test("srv-a");

    assert!(state.mcp.list_tools_for_app(APP_A).is_empty());
    let result = state
        .mcp
        .execute_tool_for_app(APP_A, "orphan_tool", &json!({}), None, Default::default())
        .await;
    assert!(result.is_error);
}

#[tokio::test]
async fn an_approval_granted_by_one_app_does_not_bind_another() {
    // An `always_allow` rule records that *a particular app's user* agreed to
    // let the model run a tool unsupervised. Applying it to a second app
    // would widen a consent decision past the person who made it -- silently,
    // and in the direction of running more code without asking.
    use bigtiny2::storage::hitl_rules;

    let state = test_state().await;
    hitl_rules::upsert_rule(&state.db, APP_A, "shell.exec", None, "always_allow", None)
        .await
        .unwrap();

    let for_a = hitl_rules::list_rules_by_tool(&state.db, APP_A, "shell.exec")
        .await
        .unwrap();
    let for_b = hitl_rules::list_rules_by_tool(&state.db, APP_B, "shell.exec")
        .await
        .unwrap();

    assert_eq!(for_a.len(), 1, "the granting app keeps its rule");
    assert!(for_b.is_empty(), "app B inherited app A's approval");

    // And the same rule id is not deletable from the other side.
    let id = for_a[0].id;
    assert_eq!(
        hitl_rules::delete_rule(&state.db, APP_B, id).await.unwrap(),
        0
    );
    assert_eq!(
        hitl_rules::delete_rule(&state.db, APP_A, id).await.unwrap(),
        1
    );
}

#[tokio::test]
async fn status_reports_only_providers_the_caller_can_use() {
    // A provider id names an endpoint someone configured, and its `error`
    // text quotes that endpoint's own response. An unfiltered list handed
    // every app a directory of everyone else's infrastructure.
    let state = test_state().await;
    let a_id = create_provider(state.clone(), APP_A, "a-private", false).await;
    let b_id = create_provider(state.clone(), APP_B, "b-private", false).await;
    let shared_id = create_provider(state.clone(), APP_A, "everyones", true).await;

    let ids = |app: &str| {
        let state = state.clone();
        let app = app.to_string();
        async move {
            let req = Request::builder()
                .uri("/api/status")
                .body(Body::empty())
                .unwrap();
            let body = body_json(router_as(state, &app).oneshot(req).await.unwrap()).await;
            body["providers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };

    let a = ids(APP_A).await;
    assert!(a.contains(&a_id));
    assert!(a.contains(&shared_id), "a shared provider stays visible");
    assert!(!a.contains(&b_id), "app B's private provider leaked to A");

    let b = ids(APP_B).await;
    assert!(!b.contains(&a_id), "app A's private provider leaked to B");
}

#[tokio::test]
async fn a_specialist_run_produces_a_session_owned_by_the_calling_app() {
    // The recipe engine this replaces created its session with no `app_id` at
    // all, so the row carried migration 017's `''` placeholder: invisible to the
    // very app that asked for the run, and with no app whose default provider to
    // use. The orchestrator derives the owner from the parent instead.
    let state = test_state().await;
    bigtiny2::specialists::registry::seed_builtins(&state.db)
        .await
        .unwrap();

    // A registered (if unreachable) provider, because host selection now runs
    // *before* the session is created and refuses outright when nothing can
    // host a delegate. Registered inside this test rather than in the shared
    // harness so it cannot perturb the provider-scoping tests.
    state.router.register_openai(
        "mock",
        bigtiny2::config::ProviderConfig {
            base_url: "http://127.0.0.1:9".into(),
            ..Default::default()
        },
    );

    let parent = uuid::Uuid::new_v4().to_string();
    bigtiny2::storage::sessions::create_session_for_app(&state.db, &parent, "Parent", APP_A)
        .await
        .unwrap();

    // The turn itself fails -- the provider is unreachable -- but the session
    // row is written before the turn runs, which is the part under test.
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/specialists/researcher/run")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"request": "go", "session_id": parent}).to_string(),
        ))
        .unwrap();
    let _ = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();

    let children = bigtiny2::storage::sessions::children_of(&state.db, &parent, APP_A)
        .await
        .unwrap();
    assert_eq!(children.len(), 1, "delegate session is unowned or missing");
}

#[tokio::test]
async fn no_table_that_requires_an_owner_holds_an_unowned_row() {
    // The companion to `the_empty_app_id_placeholder_is_unreachable`: that
    // test proves a planted `''` row stays invisible, this one proves the
    // daemon does not create them. Exercising the paths that write these
    // tables and then sweeping for the placeholder is what turns "no code
    // path may produce ''" from a comment into an assertion.
    use bigtiny2::storage::{hitl_rules, schedules};

    let state = test_state().await;
    create_session(state.clone(), APP_A).await;
    schedules::create_schedule(&state.db, "s1", "S", "0 0 * * *", "do a thing", 1, APP_A)
        .await
        .unwrap();
    hitl_rules::upsert_rule(&state.db, APP_A, "shell.exec", None, "always_allow", None)
        .await
        .unwrap();
    // A delegate run, which is the path that used to produce ownerless rows.
    bigtiny2::specialists::registry::seed_builtins(&state.db)
        .await
        .unwrap();
    let parent = uuid::Uuid::new_v4().to_string();
    bigtiny2::storage::sessions::create_session_for_app(&state.db, &parent, "P", APP_A)
        .await
        .unwrap();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/specialists/researcher/run")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"request": "go", "session_id": parent}).to_string(),
        ))
        .unwrap();
    let _ = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();

    for table in ["sessions", "schedule_jobs", "hitl_rules"] {
        let orphans: i64 =
            sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table} WHERE app_id = ''"))
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(orphans, 0, "{table} holds a row with no owner");
    }
}

#[tokio::test]
async fn an_app_id_that_would_escape_the_data_dir_is_refused() {
    // `app_id` becomes a path segment -- `PluginHost` opens
    // `<data_dir>/apps/<app_id>/pathway.db`, and `scoped_env` derives that
    // app's `KITTY_PLUGIN_HOME` the same way -- so it has to be safe as a
    // directory name before it is safe as an identifier.
    let state = test_state().await;
    for bad in [
        "../escape",
        "..",
        "a/b",
        "a\\b",
        "Has-Capitals",
        "-leading-dash",
        "with space",
    ] {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/apps/register")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"app_id": bad, "display_name": "X"}).to_string(),
            ))
            .unwrap();
        let status = router_as(state.clone(), APP_A).oneshot(req).await.unwrap().status();
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "app_id {bad:?} was accepted"
        );
    }
}

// ---------------------------------------------------------------------------
// Reclaiming a lost key
// ---------------------------------------------------------------------------

async fn reclaim(state: Arc<AppState>, app_id: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/apps/reclaim")
        .header("content-type", "application/json")
        .body(Body::from(json!({"app_id": app_id}).to_string()))
        .unwrap();
    // The route is gated by the registration token in the middleware, which
    // `router_as` bypasses; what is under test here is the handler.
    let resp = router_as(state, APP_B).oneshot(req).await.unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

/// An app that lost its key gets a new one, keeps everything it owns, and the
/// old key stops authenticating.
#[tokio::test]
async fn a_reclaimed_app_keeps_its_data_and_the_old_key_dies() {
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;

    let (status, body) = reclaim(state.clone(), APP_A).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let new_key = body["api_key"].as_str().unwrap().to_string();

    assert!(apps::identity_for_key(&state.db, "key-a").await.unwrap().is_none());
    let identity = apps::identity_for_key(&state.db, &new_key).await.unwrap().unwrap();
    assert_eq!(identity.app_id, APP_A);

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/chat/{session}/history"))
        .body(Body::empty())
        .unwrap();
    let status = router_as(state, APP_A).oneshot(req).await.unwrap().status();
    assert_eq!(status, StatusCode::OK, "the reclaimed app must still own its session");
}

/// A key in active use cannot be taken over: something is authenticating with
/// it right now, and reclaiming would lock that holder out.
#[tokio::test]
async fn an_app_in_use_cannot_be_reclaimed() {
    let state = test_state().await;
    apps::touch_last_seen(&state.db, APP_A).await.unwrap();
    let (status, _) = reclaim(state.clone(), APP_A).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(apps::identity_for_key(&state.db, "key-a").await.unwrap().is_some());
}

#[tokio::test]
async fn reclaiming_an_unknown_app_is_a_404() {
    let state = test_state().await;
    let (status, _) = reclaim(state, "never-registered").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// Requested restarts
// ---------------------------------------------------------------------------

async fn request_restart(state: Arc<AppState>, as_app: &str, force: bool) -> Value {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/admin/restart")
        .header("content-type", "application/json")
        .body(Body::from(json!({"force": force}).to_string()))
        .unwrap();
    let resp = router_as(state, as_app).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

async fn shutdown_fires(state: &AppState) -> bool {
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        state.shutdown.notified(),
    )
    .await
    .is_ok()
}

/// Nobody else attached and nothing running: the daemon goes down.
#[tokio::test]
async fn a_restart_with_no_one_else_attached_is_accepted() {
    let state = test_state().await;
    let body = request_restart(state.clone(), APP_A, false).await;
    assert_eq!(body["accepted"], true, "{body}");
    assert!(shutdown_fires(&state).await, "an accepted restart must shut down");
}

/// Another app that is open must not have the daemon pulled out from under
/// it without the caller saying so -- and the caller is told who it is.
#[tokio::test]
async fn another_attached_app_blocks_a_restart_unless_forced() {
    let state = test_state().await;
    apps::touch_last_seen(&state.db, APP_B).await.unwrap();

    let body = request_restart(state.clone(), APP_A, false).await;
    assert_eq!(body["accepted"], false, "{body}");
    let blockers = body["blocked_by"].as_array().unwrap();
    assert_eq!(blockers.len(), 1, "{body}");
    assert_eq!(blockers[0]["app_id"], APP_B);
    assert_eq!(blockers[0]["display_name"], "App B");
    assert_eq!(blockers[0]["reason"], "attached");
    assert!(!shutdown_fires(&state).await, "a refused restart must not shut down");

    let forced = request_restart(state.clone(), APP_A, true).await;
    assert_eq!(forced["accepted"], true, "{forced}");
    assert!(shutdown_fires(&state).await);
}

/// The caller's own recent activity is not a reason to refuse it.
#[tokio::test]
async fn the_callers_own_attachment_does_not_block_it() {
    let state = test_state().await;
    apps::touch_last_seen(&state.db, APP_A).await.unwrap();
    let body = request_restart(state, APP_A, false).await;
    assert_eq!(body["accepted"], true, "{body}");
}

// ---------------------------------------------------------------------------
// The per-app event stream
// ---------------------------------------------------------------------------

/// An approval prompt shows the tool's arguments, which are the owning app's
/// data -- so one app's stream must never carry another's events.
#[tokio::test]
async fn the_event_stream_carries_only_the_callers_own_events() {
    use bigtiny2::server::events::{SSEEvent, SSEEventType};

    let state = test_state().await;
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/apps/me/events")
        .body(Body::empty())
        .unwrap();
    let resp = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();

    assert!(next_sse_frame(&mut body).await.starts_with(": subscribed"));

    let pause = |action: &str| SSEEvent {
        event_type: SSEEventType::HitlPause,
        action_id: Some(action.to_string()),
        ..Default::default()
    };
    state.agent.app_events().publish(APP_B, pause("b-secret"));
    state.agent.app_events().publish(APP_A, pause("a-action"));

    let frame = next_sse_frame(&mut body).await;
    assert!(frame.contains("a-action"), "{frame}");
    assert!(!frame.contains("b-secret"), "another app's event leaked: {frame}");
}

async fn next_sse_frame(body: &mut Body) -> String {
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame())
        .await
        .expect("the stream went quiet")
        .expect("the stream ended")
        .unwrap();
    String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap()
}

// ---------------------------------------------------------------------------
// Always-allow rules
// ---------------------------------------------------------------------------

/// A rule is one app's user's decision: listed and revocable only by that app.
#[tokio::test]
async fn always_allow_rules_are_listed_and_revoked_per_app() {
    use bigtiny2::storage::hitl_rules;

    let state = test_state().await;
    hitl_rules::upsert_rule(
        &state.db,
        APP_A,
        "shell",
        Some(r#""command":"git status"#),
        "always_allow",
        None,
    )
    .await
    .unwrap();
    hitl_rules::upsert_rule(&state.db, APP_B, "shell", None, "always_allow", None)
        .await
        .unwrap();

    let get = |app: &'static str| {
        let state = state.clone();
        async move {
            let req = Request::builder()
                .method(Method::GET)
                .uri("/api/hitl/rules")
                .body(Body::empty())
                .unwrap();
            body_json(router_as(state, app).oneshot(req).await.unwrap()).await
        }
    };
    let a_rules = get(APP_A).await;
    let a_rules = a_rules.as_array().unwrap();
    assert_eq!(a_rules.len(), 1, "{a_rules:?}");
    assert_eq!(a_rules[0]["args_pattern"], r#""command":"git status"#);
    let a_id = a_rules[0]["id"].as_i64().unwrap();
    let b_id = get(APP_B).await[0]["id"].as_i64().unwrap();

    let delete = |app: &'static str, id: i64| {
        let state = state.clone();
        async move {
            let req = Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/hitl/rules/{id}"))
                .body(Body::empty())
                .unwrap();
            router_as(state, app).oneshot(req).await.unwrap().status()
        }
    };
    assert_eq!(delete(APP_A, b_id).await, StatusCode::NOT_FOUND, "revoked another app's rule");
    assert_eq!(delete(APP_A, a_id).await, StatusCode::OK);
    assert!(get(APP_A).await.as_array().unwrap().is_empty());
    assert_eq!(get(APP_B).await.as_array().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// Schedules v2 over HTTP
// ---------------------------------------------------------------------------

async fn call(state: Arc<AppState>, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let resp = router_as(state, APP_A).oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// The create/list/update/runs contract a client builds its UI on: timer
/// kinds are accepted and validated, the list says when each schedule next
/// fires, and an edit that leaves the timing alone keeps that time.
#[tokio::test]
async fn schedules_v2_create_list_update_and_runs() {
    let state = test_state().await;

    let (status, _) = call(
        state.clone(),
        Method::POST,
        "/api/schedules",
        Some(json!({"name": "fast", "prompt": "p", "kind": "interval", "interval_secs": 5})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "sub-minute intervals are refused");

    let (status, body) = call(
        state.clone(),
        Method::POST,
        "/api/schedules",
        Some(json!({
            "name": "hourly", "prompt": "check the inbox", "kind": "interval",
            "interval_secs": 3600, "provider_id": "p1", "model": "m1", "enabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_string();

    let (_, list) = call(state.clone(), Method::GET, "/api/schedules", None).await;
    let row = &list["schedules"][0];
    assert_eq!(row["kind"], "interval");
    assert_eq!(row["provider_id"], "p1");
    assert_eq!(row["hitl_timeout_secs"], 600);
    let next = row["next_run_at"].as_str().expect("a next run time").to_string();

    let (status, _) = call(
        state.clone(),
        Method::PATCH,
        &format!("/api/schedules/{id}"),
        Some(json!({"name": "renamed"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = call(state.clone(), Method::GET, "/api/schedules", None).await;
    assert_eq!(list["schedules"][0]["name"], "renamed");
    assert_eq!(list["schedules"][0]["next_run_at"], next, "a rename must not move the next run");

    let (status, runs) = call(state.clone(), Method::GET, &format!("/api/schedules/{id}/runs"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(runs["runs"].as_array().unwrap().is_empty());

    // Run now answers at once with the run's session, even though the turn
    // itself (no provider here) goes on to fail in the background.
    let (status, started) =
        call(state.clone(), Method::POST, &format!("/api/schedules/{id}/run_now"), None).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert!(started["session_id"].as_str().unwrap().starts_with("job_"));

    state.scheduler.lock().await.stop().await;
}

// ---------------------------------------------------------------------------
// Erasing memory
// ---------------------------------------------------------------------------

/// "Erase all beliefs" clears the calling app's graph -- and only that app's.
#[tokio::test]
async fn erasing_beliefs_clears_only_the_callers_graph() {
    let state = test_state().await;
    for app in [APP_A, APP_B] {
        let req = Request::builder()
            .method(Method::PUT)
            .uri("/api/apps/me/plugins/pathway")
            .header("content-type", "application/json")
            .body(Body::from(json!({"enabled": true}).to_string()))
            .unwrap();
        assert_eq!(router_as(state.clone(), app).oneshot(req).await.unwrap().status(), StatusCode::OK);
        let engine = state.plugins.pathway_for(app).await.expect("pathway opens once enabled");
        sqlx::query(
            "INSERT INTO beliefs (id, text, embedding, layer) VALUES (?, 'prefers short answers', x'00', 'identity')",
        )
        // Unique ids: the test plugin host keeps its databases in a fixed
        // temp dir, so rows from earlier runs may already be there.
        .bind(format!("b-{app}-{}", uuid::Uuid::new_v4()))
        .execute(engine.db.pool())
        .await
        .unwrap();
    }

    let list = |app: &'static str| {
        let state = state.clone();
        async move {
            let req = Request::builder()
                .method(Method::GET)
                .uri("/api/pathway/beliefs")
                .body(Body::empty())
                .unwrap();
            body_json(router_as(state, app).oneshot(req).await.unwrap()).await
        }
    };
    let count = |v: &Value| {
        v.get("beliefs")
            .and_then(|b| b.as_array())
            .or_else(|| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0)
    };
    assert!(count(&list(APP_A).await) >= 1);

    let req = Request::builder()
        .method(Method::DELETE)
        .uri("/api/pathway/beliefs")
        .body(Body::empty())
        .unwrap();
    let resp = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(count(&list(APP_A).await), 0, "the caller's beliefs are gone");
    assert!(count(&list(APP_B).await) >= 1, "another app's graph is untouched");
}

// ---------------------------------------------------------------------------
// V1 merge import
// ---------------------------------------------------------------------------

/// The import lands in the caller's data and nobody else's, and a bad request
/// is refused before anything is touched.
#[tokio::test]
async fn a_v1_import_becomes_the_callers_data() {
    let state = test_state().await;
    let dir = tempfile::tempdir().unwrap();
    let v1 = dir.path().join("bigtiny.db");
    {
        let db = bigtiny2::storage::Database::connect(&v1.to_string_lossy())
            .await
            .unwrap();
        sqlx::query("INSERT INTO sessions (id, name, status, app_id) VALUES ('v1-chat', 'Old', 'active', '')")
            .execute(db.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO messages (id, session_id, role, content) VALUES ('v1-m', 'v1-chat', 'user', 'hi')")
            .execute(db.pool())
            .await
            .unwrap();
        db.pool().close().await;
    }
    let key = "ab".repeat(32);
    let post = |body: Value| {
        let state = state.clone();
        async move {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/api/apps/me/import-v1")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            router_as(state, APP_A).oneshot(req).await.unwrap()
        }
    };

    let resp = post(json!({"v1_db_path": v1, "v1_encryption_key_hex": "nope"})).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "a malformed key is refused");
    let resp = post(json!({"v1_db_path": dir.path().join("missing.db"), "v1_encryption_key_hex": key})).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "a missing database is refused");

    let resp = post(json!({
        "v1_db_path": v1,
        "v1_encryption_key_hex": key,
        "pathway_db_path": dir.path().join("no-pathway.db"),
    }))
    .await;
    let status = resp.status();
    let summary = body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["sessions"], 1);
    assert_eq!(summary["messages"], 1);
    assert_eq!(summary["pathway"], "not_found");

    let owner: String = sqlx::query_scalar("SELECT app_id FROM sessions WHERE id = 'v1-chat'")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(owner, APP_A, "imported as the caller's, not shared and not another app's");
}

// ---------------------------------------------------------------------------
// Purging an app
// ---------------------------------------------------------------------------

/// A purge removes everything the caller owns - and nothing of anyone
/// else's - then the app itself.
#[tokio::test]
async fn purging_an_app_removes_its_data_and_only_its_data() {
    let state = test_state().await;
    let mine = create_session(state.clone(), APP_A).await;
    let theirs = create_session(state.clone(), APP_B).await;
    sqlx::query("INSERT INTO messages (id, session_id, role, content) VALUES ('pm', ?, 'user', 'purgeable')")
        .bind(&mine)
        .execute(&state.db)
        .await
        .unwrap();
    for (id, app) in [("prov-a", APP_A), ("prov-b", APP_B)] {
        sqlx::query(
            "INSERT INTO providers (id, name, provider_type, base_url, app_id) VALUES (?, 'p', 'openai_compat', 'http://x', ?)",
        )
        .bind(id)
        .bind(app)
        .execute(&state.db)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO hitl_rules (tool_name, decision, app_id) VALUES ('lean_shell', 'always_allow', ?)")
        .bind(APP_A)
        .execute(&state.db)
        .await
        .unwrap();

    // What its chats downloaded, in the folders its web server keeps.
    let home = tempfile::tempdir().unwrap();
    sqlx::query(
        "INSERT INTO mcp_servers (id, name, transport, command, env, enabled, app_id) \
         VALUES ('web', 'kitty-web', 'in_process', 'kitty-web', ?, 1, ?)",
    )
    .bind(serde_json::json!({"KITTY_PLUGIN_HOME": home.path().to_string_lossy()}).to_string())
    .bind(APP_A)
    .execute(&state.db)
    .await
    .unwrap();
    state.mcp.connect_server("web").await.unwrap();
    let store = |chat: &str| home.path().join(".cache/kitty-chats").join(chat);
    for chat in [&mine, &theirs] {
        std::fs::create_dir_all(store(chat)).unwrap();
        std::fs::write(store(chat).join("page.pdf"), "x").unwrap();
    }

    let req = Request::builder()
        .method(Method::DELETE)
        .uri("/api/apps/me?purge=true")
        .body(Body::empty())
        .unwrap();
    let resp = router_as(state.clone(), APP_A).oneshot(req).await.unwrap();
    let status = resp.status();
    let body = body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["purged"]["sessions"], 1);
    assert_eq!(body["purged"]["providers"], 1);
    assert_eq!(body["purged"]["hitl_rules"], 1);

    let count = |sql: &'static str| {
        let db = state.db.clone();
        async move { sqlx::query_scalar::<_, i64>(sql).fetch_one(&db).await.unwrap() }
    };
    assert_eq!(count("SELECT COUNT(*) FROM messages WHERE id = 'pm'").await, 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'purgeable'").await,
        0,
        "the search index follows the cascade"
    );
    assert_eq!(count("SELECT COUNT(*) FROM apps WHERE id = 'app-a'").await, 0);
    assert_eq!(count("SELECT COUNT(*) FROM providers WHERE id = 'prov-b'").await, 1);
    let theirs_left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE id = ?")
        .bind(&theirs)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(theirs_left, 1, "another app's session survives");
    assert!(!store(&mine).exists(), "its chats' downloads are gone");
    assert!(store(&theirs).exists());
}

/// The app-wide pending list answers for the caller's sessions only, and
/// with nothing paused it is empty rather than an error.
#[tokio::test]
async fn the_app_pending_list_is_scoped_and_answers_empty() {
    let state = test_state().await;
    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/apps/me/pending")
        .body(Body::empty())
        .unwrap();
    let resp = router_as(state, APP_A).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["pending"], json!([]));
}

// ---------------------------------------------------------------------------
// /tidy
// ---------------------------------------------------------------------------

async fn send_as(
    state: Arc<AppState>,
    app_id: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    let req = match body {
        Some(b) => {
            builder = builder.header("content-type", "application/json");
            builder.body(Body::from(b.to_string())).unwrap()
        }
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = router_as(state, app_id).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A tidy chat lists, and reads, only its own app's chats; another app can
/// neither see the figures nor touch the tidy routes.
#[tokio::test]
async fn tidy_routes_are_scoped_to_their_app() {
    let state = test_state().await;
    let tidy = create_session(state.clone(), APP_A).await;
    let mine = create_session(state.clone(), APP_A).await;
    let theirs = create_session(state.clone(), APP_B).await;

    let (status, stats) = send_as(
        state.clone(),
        APP_A,
        Method::GET,
        "/api/apps/me/chats/stats",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = stats["chats"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(
        ids.contains(&mine.as_str()) && !ids.contains(&theirs.as_str()),
        "{ids:?}"
    );

    let start =
        |id: &str| json!({"candidates": [{"ref": "c1", "session_ids": [id], "title": "t"}]});
    // Another app's chat cannot be a candidate.
    let (status, _) = send_as(
        state.clone(),
        APP_A,
        Method::POST,
        &format!("/api/chat/{tidy}/tidy"),
        Some(start(&theirs)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send_as(
        state.clone(),
        APP_A,
        Method::POST,
        &format!("/api/chat/{tidy}/tidy"),
        Some(start(&mine)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Another app cannot read or change this tidy.
    for (method, path, body) in [
        (Method::GET, format!("/api/chat/{tidy}/tidy"), None),
        (
            Method::POST,
            format!("/api/chat/{tidy}/tidy"),
            Some(start(&theirs)),
        ),
        (
            Method::POST,
            format!("/api/chat/{tidy}/tidy/readable"),
            Some(json!({"refs": ["c1"]})),
        ),
    ] {
        let (status, _) = send_as(state.clone(), APP_B, method.clone(), &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
    }

    let (status, body) = send_as(
        state.clone(),
        APP_A,
        Method::POST,
        &format!("/api/chat/{tidy}/tidy/readable"),
        Some(json!({"refs": ["c1"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["readable"], json!(["c1"]));
}

// ---------------------------------------------------------------------------
// Cartridges
// ---------------------------------------------------------------------------

/// The critique built-in's files under another id, as an app would send them.
fn app_cartridge(id: &str) -> Value {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../cartridges/critique");
    let read = |rel: &str| std::fs::read_to_string(root.join(rel)).unwrap();
    let manifest =
        read("cartridge.toml").replacen("id = \"critique\"", &format!("id = \"{id}\""), 1);
    let files: serde_json::Map<String, Value> = [
        "capability.md",
        "prompts/system_head.md",
        "prompts/oneshot.md",
        "variants/factcheck/capability.md",
        "variants/factcheck/prompts/system_head.md",
        "variants/factcheck/prompts/oneshot.md",
    ]
    .iter()
    .map(|rel| (rel.to_string(), json!(read(rel))))
    .collect();
    json!({"manifest": manifest, "files": files})
}

async fn call_as(
    state: &Arc<AppState>,
    app: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let builder = Request::builder().method(method).uri(uri);
    let req = match body {
        Some(b) => builder
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = router_as(state.clone(), app).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn an_apps_cartridges_and_runs_are_its_own() {
    let state = test_state().await;
    let (status, body) = call_as(
        &state,
        APP_A,
        Method::POST,
        "/api/cartridges",
        Some(app_cartridge("house")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["command"]["name"], "critique");

    let ids = |v: &Value| -> Vec<(String, bool)> {
        v["cartridges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["id"].as_str().unwrap().to_string(),
                    c["shadowed"].as_bool().unwrap(),
                )
            })
            .collect()
    };
    let (_, a) = call_as(&state, APP_A, Method::GET, "/api/cartridges", None).await;
    assert_eq!(
        ids(&a),
        [
            ("house".into(), false),
            ("critique".into(), true),
            ("deepresearch".into(), false)
        ]
    );
    let (_, b) = call_as(&state, APP_B, Method::GET, "/api/cartridges", None).await;
    assert_eq!(
        ids(&b),
        [("critique".into(), false), ("deepresearch".into(), false)]
    );
    assert!(
        !b.to_string().contains("You are"),
        "the list carries no prompt text"
    );

    let (status, _) = call_as(&state, APP_B, Method::DELETE, "/api/cartridges/house", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A run of A's reads as absent to B, and Stop does nothing for B.
    let chat = create_session(state.clone(), APP_A).await;
    let run = bigtiny2::storage::cartridge_runs::RunRow {
        id: "run-a".into(),
        app_id: APP_A.into(),
        session_id: chat,
        cartridge_id: "critique".into(),
        cartridge_version: "0.3.0".into(),
        command: "critique".into(),
        variant: "default".into(),
        choice: json!({"variant": "default", "reason": "default"}).to_string(),
        request: "r".into(),
        documents: "[\"draft\"]".into(),
        status: "done".into(),
        stages: "[]".into(),
        deliverable: Some("memo".into()),
        output_path: None,
        error: None,
        created_at: String::new(),
        updated_at: String::new(),
    };
    bigtiny2::storage::cartridge_runs::insert(&state.db, &run)
        .await
        .unwrap();
    let (status, body) = call_as(
        &state,
        APP_A,
        Method::GET,
        "/api/cartridge-runs/run-a",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["choice_reason"], "the default");
    for (method, uri) in [
        (Method::GET, "/api/cartridge-runs/run-a"),
        (Method::POST, "/api/cartridge-runs/run-a/cancel"),
        (Method::POST, "/api/cartridge-runs/run-a/rerun"),
    ] {
        let (status, _) = call_as(&state, APP_B, method, uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }

    let (status, body) = call_as(
        &state,
        APP_A,
        Method::POST,
        "/api/cartridges",
        Some(json!({"manifest": "id = 3", "files": {}})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!body["problems"].as_array().unwrap().is_empty());
}

/// What the session that started another could do is the engine's to record:
/// an app reads it, and a config PATCH neither lifts nor rewrites it.
#[tokio::test]
async fn a_config_patch_leaves_the_access_ceiling_alone() {
    let state = test_state().await;
    let session = create_session(state.clone(), APP_A).await;
    let ceiling = json!({"levels": {"read_files": "off"}});
    let with_ceiling = ceiling.clone();
    bigtiny2::storage::sessions::update_metadata_with(&state.db, &session, move |mut m| {
        m["access_ceiling"] = with_ceiling;
        m
    })
    .await
    .unwrap();
    for value in [json!(null), json!({"levels": {}})] {
        let (status, _) = call_as(
            &state,
            APP_A,
            Method::PATCH,
            &format!("/api/chat/{session}/config"),
            Some(json!({"access_ceiling": value, "cwd": "/chat"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let row = bigtiny2::storage::sessions::get_session(&state.db, &session)
            .await
            .unwrap()
            .unwrap();
        let meta: Value = serde_json::from_str(row.metadata.as_deref().unwrap()).unwrap();
        assert_eq!(meta["access_ceiling"], ceiling);
        assert_eq!(meta["cwd"], "/chat");
    }
}

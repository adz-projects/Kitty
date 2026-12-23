//! A tool call cut off by the output limit, end to end (`agent::cut_off`):
//! through a real `Orchestrator::run` against a mock provider that records
//! every request, what the model is sent back is read off the next request.

use std::sync::{Arc, Mutex};

use bigtiny2::agent::orchestrator::{DelegateRun, Orchestrator, SpawnRefusal};
use bigtiny2::agent::summarizer_chain::SummarizerChain;
use bigtiny2::agent::Agent;
use bigtiny2::config::{BigTinyConfig, ProviderConfig};
use bigtiny2::hitl::manager::HITLManager;
use bigtiny2::mcp::MCPManager;
use bigtiny2::provider::router::ProviderRouter;
use bigtiny2::storage::sessions;
use serde_json::{json, Value};
use sqlx::SqlitePool;

const APP: &str = "test-app";
const TOOL: &str = "lean_file_replace_str";

async fn test_pool() -> SqlitePool {
    let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    bigtiny2::storage::apps::register_app(&pool, APP, "Test App", "k")
        .await
        .unwrap();
    sessions::create_session_for_app(&pool, "parent", "Parent", APP)
        .await
        .unwrap();
    pool
}

fn orchestrator_on(pool: &SqlitePool, url: &str) -> Arc<Orchestrator> {
    let config = BigTinyConfig::default();
    let router = Arc::new(ProviderRouter::new(config.cache.clone()));
    router.register_openai(
        "mock",
        ProviderConfig {
            provider_type: "openai".into(),
            base_url: url.to_string(),
            model: "gpt-test".into(),
            ..Default::default()
        },
    );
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
        mcp,
        hitl,
        summarizer,
        config,
        std::env::temp_dir().to_string_lossy().into_owned(),
        bigtiny2::plugins::test_plugin_host(pool),
        bigtiny2::plugins::test_memorabilia_host(pool),
    ));
    let orchestrator = Arc::new(Orchestrator::new(pool.clone(), 3, 0.25, vec![], 60));
    orchestrator.attach(&agent);
    orchestrator.attach_router(router);
    // The orchestrator holds the agent weakly, as the daemon does.
    std::mem::forget(agent);
    orchestrator
}

/// Text of the half-sent call: arguments that stop inside `new_str`.
const PARTIAL: &str =
    "{\"path\":\"notes.md\",\"old_str\":\"draft\",\"new_str\":\"a very long replac";

fn cut_off_sse() -> String {
    let call = json!({
        "index": 0,
        "id": "c1",
        "type": "function",
        "function": {"name": TOOL, "arguments": PARTIAL},
    });
    let delta = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [call]}, "finish_reason": null}]});
    let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "length"}]});
    format!("data: {delta}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
}

fn text_sse(text: &str) -> String {
    let content = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]});
    let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
    format!("data: {content}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
}

/// The model is told it hit the output limit and what to do, and the call
/// sent back to it carries none of the half-sent text.
#[tokio::test]
async fn a_cut_off_call_is_explained_and_its_text_is_not_kept() {
    let pool = test_pool().await;
    let mut server = mockito::Server::new_async().await;
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    server
        .mock("POST", "/v1/chat/completions")
        .with_status(200)
        .with_header("content-type", "text/event-stream")
        .with_body_from_request(move |req| {
            let body: Value = req
                .utf8_lossy_body()
                .ok()
                .and_then(|b| serde_json::from_str(&b).ok())
                .unwrap_or(Value::Null);
            let first = seen.lock().unwrap().is_empty();
            seen.lock().unwrap().push(body);
            if first {
                cut_off_sse()
            } else {
                text_sse("Understood.")
            }
            .into_bytes()
        })
        .expect_at_least(1)
        .create_async()
        .await;
    let orchestrator = orchestrator_on(&pool, &server.url());
    let outcome = match orchestrator
        .run(DelegateRun {
            name: "researcher".into(),
            parent_session_id: "parent".into(),
            prompt: "edit the notes".into(),
            system_prompt: None,
            provider: None,
            model: None,
            tool_allow: vec![TOOL.into()],
            response_schema: None,
            max_steps: 4,
            reasoning_cap: None,
            max_concurrent: None,
            force_host: false,
            max_tool_calls: None,
        })
        .await
    {
        Ok(result) => result.expect("the delegate reports"),
        Err(SpawnRefusal::NoHost(why)) => panic!("no host: {why}"),
        Err(other) => panic!("refused: {other}"),
    };
    assert!(outcome.answer.contains("Understood."), "{}", outcome.answer);

    let bodies = bodies.lock().unwrap().clone();
    let second = serde_json::to_string(&bodies[1]).unwrap();
    let result = bodies[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .unwrap()
        .to_string();
    assert!(
        // A replace is not continued by appending: the advice is smaller edits.
        result.contains("output limit") && result.contains("smaller, targeted edits"),
        "{result}"
    );
    assert!(
        !second.contains("a very long replac"),
        "the half-sent text went back: {second}"
    );

    // The refused call is stored as failed, so a reopened chat shows it so.
    let failed: Vec<Option<bool>> =
        sqlx::query_scalar("SELECT tool_failed FROM messages WHERE role = 'tool'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(failed, [Some(true)]);
}

//! `max_tool_calls` end to end (`docs/CARTRIDGES.md` §5): a delegate whose
//! model asks for more tool calls than its cap, through a real
//! `Orchestrator::run` against a mock provider that records every request.
//!
//! What the model is sent back is what matters, so the assertions read the
//! tool results off the next request on the wire.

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
const TOOL: &str = "lean_web_search";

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

/// One streamed step that calls `TOOL` once per id, in parallel.
fn tool_calls_sse(ids: &[&str]) -> String {
    let calls: Vec<Value> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            json!({
                "index": i,
                "id": id,
                "type": "function",
                "function": {"name": TOOL, "arguments": json!({"query": id}).to_string()},
            })
        })
        .collect();
    let delta = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": calls}, "finish_reason": null}]});
    let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]});
    format!("data: {delta}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
}

fn text_sse(text: &str) -> String {
    let content = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]});
    let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
    format!("data: {content}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
}

/// The tool results a request carries, by tool-call id.
fn tool_results(body: &Value) -> Vec<(String, String)> {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "tool")
        .map(|m| {
            (
                m["tool_call_id"].as_str().unwrap_or_default().to_string(),
                m["content"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn refusal(cap: u64) -> String {
    format!(
        "Tool {TOOL} was denied by the user: Tool-call budget reached ({cap}/{cap}). \
         Stop searching and complete your response now using the evidence already retrieved."
    )
}

/// Three parallel calls under a cap of two: the first two run, the third is
/// refused. The next step's two calls are both refused, because the count
/// carries across the steps of the turn. The model then answers.
#[tokio::test]
async fn calls_past_the_cap_are_refused_in_order_and_across_steps() {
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
            let out = match tool_results(&body).len() {
                0 => tool_calls_sse(&["c1", "c2", "c3"]),
                3 => tool_calls_sse(&["c4", "c5"]),
                _ => text_sse("Done with what I have."),
            };
            seen.lock().unwrap().push(body);
            out.into_bytes()
        })
        .expect_at_least(1)
        .create_async()
        .await;
    let orchestrator = orchestrator_on(&pool, &server.url());

    let outcome = match orchestrator
        .run(DelegateRun {
            name: "researcher".into(),
            parent_session_id: "parent".into(),
            prompt: "look it up".into(),
            system_prompt: None,
            provider: None,
            model: None,
            tool_allow: vec![TOOL.into()],
            response_schema: None,
            max_steps: 6,
            reasoning_cap: None,
            max_concurrent: None,
            force_host: false,
            max_tool_calls: Some(2),
        })
        .await
    {
        Ok(result) => result.expect("the delegate reports"),
        Err(SpawnRefusal::NoHost(why)) => panic!("no host: {why}"),
        Err(other) => panic!("refused: {other}"),
    };
    assert!(
        outcome.answer.contains("Done with what I have."),
        "{}",
        outcome.answer
    );

    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(
        bodies.len(),
        3,
        "two tool steps and the answer: {bodies:#?}"
    );

    let second = tool_results(&bodies[1]);
    let ids: Vec<&str> = second.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["c1", "c2", "c3"]);
    assert_ne!(second[0].1, refusal(2), "c1 ran");
    assert_ne!(second[1].1, refusal(2), "c2 ran");
    assert_eq!(second[2].1, refusal(2), "c3 is past the cap");

    let third = tool_results(&bodies[2]);
    assert_eq!(third.len(), 5);
    assert_eq!(third[3], ("c4".into(), refusal(2)));
    assert_eq!(third[4], ("c5".into(), refusal(2)));

    // The cap is on the child session's own config, where a cartridge stage
    // sets it too.
    let child = &sessions::children_of(&pool, "parent", APP).await.unwrap()[0];
    let meta: Value = serde_json::from_str(
        &sessions::get_session(&pool, child)
            .await
            .unwrap()
            .unwrap()
            .metadata
            .unwrap(),
    )
    .unwrap();
    assert_eq!(meta["max_tool_calls"], 2);
}

/// A search past both the tool-call budget and the step's own search limit is
/// told only that the budget is spent, never to plan its next queries.
#[tokio::test]
async fn a_spent_budget_speaks_before_the_search_step_limit() {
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
            let out = if tool_results(&body).is_empty() {
                tool_calls_sse(&["c1", "c2", "c3", "c4"])
            } else {
                text_sse("Done with what I have.")
            };
            seen.lock().unwrap().push(body);
            out.into_bytes()
        })
        .expect_at_least(1)
        .create_async()
        .await;
    let run = orchestrator_on(&pool, &server.url())
        .run(DelegateRun {
            name: "researcher".into(),
            parent_session_id: "parent".into(),
            prompt: "look it up".into(),
            system_prompt: None,
            provider: None,
            model: None,
            tool_allow: vec![TOOL.into()],
            response_schema: None,
            max_steps: 6,
            reasoning_cap: None,
            max_concurrent: None,
            force_host: false,
            max_tool_calls: Some(3),
        })
        .await;
    assert!(matches!(run, Ok(Ok(_))), "the delegate reports");

    let bodies = bodies.lock().unwrap().clone();
    let results = tool_results(&bodies[1]);
    assert_eq!(results.len(), 4);
    assert_eq!(results[3], ("c4".into(), refusal(3)));
}

/// A specialist counts its searches with its parent's reply
/// (`agent::web_budget`): once that reply has made ten, the specialist's
/// search is refused too, and is not told to save a file.
#[tokio::test]
async fn a_specialist_is_held_to_its_parents_search_budget() {
    let pool = test_pool().await;
    sessions::create_session_for_app(&pool, "budget-parent", "Parent", APP)
        .await
        .unwrap();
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
            let out = match tool_results(&body).len() {
                0 => tool_calls_sse(&["s1"]),
                _ => text_sse("Done with what I have."),
            };
            seen.lock().unwrap().push(body);
            out.into_bytes()
        })
        .expect_at_least(1)
        .create_async()
        .await;
    let orchestrator = orchestrator_on(&pool, &server.url());

    let parents = bigtiny2::agent::web_budget::WebBudget::begin("budget-parent", None, false);
    for _ in 0..10 {
        parents.count_search("{}");
    }
    let ran = orchestrator
        .run(DelegateRun {
            name: "researcher".into(),
            parent_session_id: "budget-parent".into(),
            prompt: "look it up".into(),
            system_prompt: None,
            provider: None,
            model: None,
            tool_allow: vec![TOOL.into()],
            response_schema: None,
            max_steps: 6,
            reasoning_cap: None,
            max_concurrent: None,
            force_host: false,
            max_tool_calls: None,
        })
        .await;
    assert!(matches!(ran, Ok(Ok(_))), "the delegate reports");

    let bodies = bodies.lock().unwrap().clone();
    let results = tool_results(&bodies[1]);
    assert!(
        results[0]
            .1
            .starts_with("Not run: searching is closed after 10 searches"),
        "{results:?}"
    );
    assert!(!results[0].1.contains("outputs/"), "{results:?}");
}

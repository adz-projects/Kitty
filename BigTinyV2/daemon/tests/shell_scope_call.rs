//! `lean_shell` judged per call, end to end (`agent::shell_scope`): a
//! specialist allowed `lean_shell_ro` runs a real `Orchestrator::run` against
//! a mock provider, and what each call came back with is read off the next
//! request.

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

#[cfg(windows)]
const OUTSIDE: &str = "C:\\Windows";
#[cfg(not(windows))]
const OUTSIDE: &str = "/etc";

/// A command the read list has on this system.
const LIST: &str = if cfg!(windows) { "dir" } else { "ls" };

fn calls_sse() -> String {
    let call = |i: usize, name: &str, args: Value| {
        json!({
            "index": i,
            "id": format!("c{i}"),
            "type": "function",
            "function": {"name": name, "arguments": args.to_string()},
        })
    };
    let calls = vec![
        call(0, "lean_shell", json!({"command": "del notes.md"})),
        call(1, "lean_shell_ro", json!({"command": "copy a.txt b.txt"})),
        call(2, "lean_shell", json!({"command": LIST, "cwd": OUTSIDE})),
    ];
    let delta = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": calls}, "finish_reason": null}]});
    let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]});
    format!("data: {delta}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
}

fn text_sse(text: &str) -> String {
    let content = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]});
    let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
    format!("data: {content}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
}

/// A run allowed only the shell's reads: its writes are refused by either
/// name, and a read outside the chat's folders needs a person, which an
/// unattended run reports rather than waits for.
#[tokio::test]
async fn a_read_only_grant_refuses_writes_and_a_read_outside_needs_a_person() {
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
                calls_sse()
            } else {
                text_sse("Done.")
            }
            .into_bytes()
        })
        .expect_at_least(1)
        .create_async()
        .await;
    let orchestrator = orchestrator_on(&pool, &server.url());
    match orchestrator
        .run(DelegateRun {
            name: "locator".into(),
            parent_session_id: "parent".into(),
            prompt: "find it".into(),
            system_prompt: None,
            provider: None,
            model: None,
            tool_allow: vec!["lean_shell_ro".into()],
            response_schema: None,
            max_steps: 4,
            reasoning_cap: None,
            max_concurrent: None,
            force_host: false,
            max_tool_calls: None,
        })
        .await
    {
        Ok(result) => {
            result.expect("the delegate reports");
        }
        Err(SpawnRefusal::NoHost(why)) => panic!("no host: {why}"),
        Err(other) => panic!("refused: {other}"),
    }

    let bodies = bodies.lock().unwrap().clone();
    // The shell is offered under its one name.
    let offered: Vec<String> = bodies[0]["tools"]
        .as_array()
        .map(|t| {
            t.iter()
                .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    assert!(!offered.iter().any(|n| n == "lean_shell_ro"), "{offered:?}");
    let results: Vec<String> = bodies[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(results.len(), 3, "{results:?}");
    for r in &results[..2] {
        assert!(r.contains("may use the shell only to read"), "{r}");
    }
    assert!(
        results[2].contains("requires human approval")
            && results[2].contains("reads outside this chat's folders"),
        "{}",
        results[2]
    );
}

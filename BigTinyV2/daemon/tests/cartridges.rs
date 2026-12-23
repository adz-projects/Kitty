//! Cartridge runs end to end (`docs/CARTRIDGES.md`), through the real runner,
//! agent loop and storage, against a mock provider that records every
//! request it is sent.
//!
//! The first group drives both built-ins through both of their variants.
//! The last test is the conformance check: when the Harness folder is next
//! to this repository, the Harness's own runner is run against a recording
//! client (`scripts/harness_conformance.py`) on the same inputs, and each
//! stage must send the same message, in a session set up the same way.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bigtiny2::agent::summarizer_chain::SummarizerChain;
use bigtiny2::agent::Agent;
use bigtiny2::cartridges::registry;
use bigtiny2::cartridges::runner::{Runner, StartError, StartRequest};
use bigtiny2::config::{BigTinyConfig, ProviderConfig};
use bigtiny2::hitl::manager::HITLManager;
use bigtiny2::mcp::MCPManager;
use bigtiny2::provider::router::ProviderRouter;
use bigtiny2::server::events::SSEEventType;
use bigtiny2::storage::{messages, sessions};
use serde_json::{json, Value};
use sqlx::SqlitePool;

const APP: &str = "test-app";
const RESEARCH_TOOLS: [&str; 8] = [
    "lean_web_search",
    "lean_web_search_read_chunk",
    "lean_web_scrape",
    "lean_web_find_document",
    "lean_file_read",
    "lean_pdf_read_text",
    "lean_doc_read_chunk",
    "lean_doc_search",
];

type Bodies = Arc<Mutex<Vec<Value>>>;

struct Rig {
    pool: SqlitePool,
    /// Unique per rig: runs in progress are tracked process-wide by chat.
    chat: String,
    runner: Runner,
    /// The runner's replay buffers: what a watcher of a stage is served.
    replay: bigtiny2::server::replay::SharedReplay,
    bodies: Bodies,
    _server: mockito::ServerGuard,
    _dir: tempfile::TempDir,
    dir: PathBuf,
}

/// The chat, a mock model answering through `respond(body, n)` (n counts
/// requests from 1), and, when `tools`, the research tools registered.
async fn rig<F>(tools: bool, respond: F) -> Rig
where
    F: Fn(&Value, usize) -> String + Send + Sync + 'static,
{
    let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    bigtiny2::storage::apps::register_app(&pool, APP, "Test App", "k")
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let chat = uuid::Uuid::new_v4().to_string();
    sessions::create_session_for_app(&pool, &chat, "Chat", APP)
        .await
        .unwrap();
    let chat_dir = dir.path().to_string_lossy().into_owned();
    sessions::update_session_config(
        &pool,
        &chat,
        &json!({"mode": "chat", "provider": "mock", "model": "gpt-test",
                "cwd": chat_dir, "chat_dir": chat_dir})
        .to_string(),
    )
    .await
    .unwrap();

    let mut server = mockito::Server::new_async().await;
    let bodies: Bodies = Arc::new(Mutex::new(Vec::new()));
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
            let mut all = seen.lock().unwrap();
            all.push(body.clone());
            respond(&body, all.len()).into_bytes()
        })
        .expect_at_least(0)
        .create_async()
        .await;

    let config = BigTinyConfig::default();
    let router = Arc::new(ProviderRouter::new(config.cache.clone()));
    router.register_openai(
        "mock",
        ProviderConfig {
            provider_type: "openai".into(),
            base_url: server.url(),
            model: "gpt-test".into(),
            ..Default::default()
        },
    );
    let mcp = Arc::new(MCPManager::new(pool.clone(), None));
    if tools {
        mcp.register_for_test("web", None, &RESEARCH_TOOLS);
    }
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
        router,
        mcp.clone(),
        hitl,
        summarizer,
        config,
        std::env::temp_dir().to_string_lossy().into_owned(),
        bigtiny2::plugins::test_plugin_host(&pool),
        bigtiny2::plugins::test_memorabilia_host(&pool),
    ));
    let replay: bigtiny2::server::replay::SharedReplay =
        Arc::new(bigtiny2::server::replay::ReplayBuffers::new());
    Rig {
        runner: Runner {
            pool: pool.clone(),
            agent,
            mcp,
            replay: replay.clone(),
        },
        replay,
        pool,
        chat,
        bodies,
        _server: server,
        dir: dir.path().to_path_buf(),
        _dir: dir,
    }
}

fn text_sse(text: &str) -> String {
    let content = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]});
    let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
    format!("data: {content}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
}

fn tool_calls_sse(name: &str, n: usize) -> String {
    let calls: Vec<Value> = (0..n)
        .map(|i| {
            json!({"index": i, "id": format!("c{i}"), "type": "function",
                   "function": {"name": name, "arguments": json!({"query": format!("q{i}")}).to_string()}})
        })
        .collect();
    let delta = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": calls}, "finish_reason": null}]});
    let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]});
    format!("data: {delta}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
}

fn reply_n(_: &Value, n: usize) -> String {
    text_sse(&format!("reply {n}"))
}

fn request(command: &str, text: &str, documents: &[&str]) -> StartRequest {
    StartRequest {
        command: command.into(),
        text: text.into(),
        documents: documents.iter().map(|d| d.to_string()).collect(),
        variant: None,
        message: None,
    }
}

/// Start a run and wait for it to end.
async fn run(rig: &Rig, req: StartRequest) -> Value {
    let started = rig.runner.start(APP, &rig.chat, req).await.expect("starts");
    wait(rig, started["id"].as_str().unwrap()).await
}

/// Wait for a started run to end.
async fn wait(rig: &Rig, id: &str) -> Value {
    for _ in 0..1000 {
        let v = rig.runner.view(APP, id).await.unwrap();
        if v["status"] != "running" {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("run {id} did not end");
}

fn messages_of(body: &Value) -> Vec<(String, String)> {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            (
                m["role"].as_str().unwrap_or_default().to_string(),
                m["content"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn last_user(body: &Value) -> String {
    messages_of(body)
        .into_iter()
        .rev()
        .find(|(r, _)| r == "user")
        .map(|(_, c)| c)
        .unwrap_or_default()
}

fn offered_tools(body: &Value) -> BTreeSet<String> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
        .collect()
}

async fn chat_messages(pool: &SqlitePool, id: &str) -> Vec<(String, String)> {
    messages::get_messages_by_session(pool, id)
        .await
        .unwrap()
        .into_iter()
        .map(|m| (m.role, m.content.unwrap_or_default()))
        .collect()
}

async fn meta_of(pool: &SqlitePool, id: &str) -> Value {
    serde_json::from_str(
        &sessions::get_session_metadata(pool, id)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap()
}

fn stage_sessions(view: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in view["stages"].as_array().unwrap() {
        let id = s["session_id"].as_str().unwrap().to_string();
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn builtin(id: &str) -> &'static bigtiny2::cartridges::spec::Cartridge {
    registry::builtins().iter().find(|c| c.id == id).unwrap()
}

// ---- the built-ins, both variants ------------------------------------------

/// An app that lays out documents its own way sends the chat's copy of the
/// request; the stage is still sent the cartridge's own rendering.
#[tokio::test]
async fn the_chat_stores_the_apps_own_message_when_it_sends_one() {
    let rig = rig(false, |_, _| text_sse("The memo.")).await;
    let mut req = request("critique", "", &["\nThe draft.\n"]);
    req.message = Some("--- draft.md ---\nThe draft.\n--- end of draft.md ---\n\n/critique".into());
    let view = run(&rig, req).await;
    assert_eq!(view["status"], "done", "{view:#}");
    let stage = &builtin("critique").default_variant().stages[0];
    let expected_task =
        "Could you read this draft and tell me what most limits it?\n\n---\n\nThe draft.\n";
    assert_eq!(
        last_user(&rig.bodies.lock().unwrap()[0]),
        stage.prompt.replace("{{task}}", expected_task)
    );
    assert_eq!(
        chat_messages(&rig.pool, &rig.chat).await[0].1,
        "--- draft.md ---\nThe draft.\n--- end of draft.md ---\n\n/critique"
    );
}

/// A chat that is only a run is named like any other: from what it is about,
/// not from its bare command.
#[tokio::test]
async fn a_runs_chat_is_named_from_what_it_is_about() {
    let rig = rig(false, |_, _| text_sse("The memo.")).await;
    sessions::update_session_name(&rig.pool, &rig.chat, "")
        .await
        .unwrap();
    let view = run(&rig, request("critique", "", &["\nA draft about cats.\n"])).await;
    assert_eq!(view["status"], "done", "{view:#}");
    let mut name = String::new();
    for _ in 0..200 {
        name = sessions::get_session(&rig.pool, &rig.chat)
            .await
            .unwrap()
            .and_then(|r| r.name)
            .unwrap_or_default();
        if !name.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!name.is_empty(), "the chat is named");
    assert!(!name.starts_with('/'), "not from the bare command: {name}");
}

/// Watch follows a stage's own session: its events, text included, are kept
/// for the stream route, and the buffer ends when the stage does.
#[tokio::test]
async fn a_stage_can_be_watched_text_and_all() {
    let rig = rig(false, |_, _| text_sse("The memo.")).await;
    let view = run(&rig, request("critique", "", &["\nThe draft.\n"])).await;
    assert_eq!(view["status"], "done", "{view:#}");
    let stage = &stage_sessions(&view)[0];
    let kept = rig
        .replay
        .since(stage, None)
        .expect("a buffer for the stage");
    assert!(kept.finished, "the stage's end closes it");
    let text: String = kept
        .events
        .iter()
        .filter(|r| r.event.event_type == SSEEventType::LlmDelta && !r.event.is_last)
        .filter_map(|r| r.event.content.clone())
        .collect();
    assert_eq!(text, "The memo.");
    assert_eq!(kept.dropped_deltas, 0);
}

#[tokio::test]
async fn critique_runs_one_turn_without_tools_and_answers_in_the_chat() {
    let rig = rig(false, |_, _| text_sse("The memo.")).await;
    let view = run(&rig, request("critique", "", &["\nThe draft.\n"])).await;
    assert_eq!(view["status"], "done", "{view:#}");
    assert_eq!(view["variant"], "default");
    assert_eq!(view["choice"]["reason"], "default");

    let bodies = rig.bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    let critique = builtin("critique");
    let stage = &critique.default_variant().stages[0];
    let msgs = messages_of(&bodies[0]);
    assert_eq!(msgs[0].0, "system");
    assert!(
        msgs[0].1.contains(&stage.persona),
        "the persona leads the prompt"
    );
    let expected_task =
        "Could you read this draft and tell me what most limits it?\n\n---\n\nThe draft.\n";
    assert_eq!(
        last_user(&bodies[0]),
        stage.prompt.replace("{{task}}", expected_task)
    );
    assert!(
        offered_tools(&bodies[0])
            .iter()
            .all(|t| t == "request_more_steps"),
        "no tools: {:?}",
        offered_tools(&bodies[0])
    );

    assert_eq!(
        chat_messages(&rig.pool, &rig.chat).await,
        [
            (
                "user".to_string(),
                "/critique\n\n---\n\nThe draft.".to_string()
            ),
            ("assistant".to_string(), "The memo.".to_string()),
        ]
    );
    // The stage ran in a child of the chat, with memory off.
    let session = &stage_sessions(&view)[0];
    let meta = meta_of(&rig.pool, session).await;
    assert_eq!(meta["memory_off"], true);
    assert!(sessions::children_of(&rig.pool, &rig.chat, APP)
        .await
        .unwrap()
        .contains(session));
}

/// The card's "run it with fact-checking": the same request and draft, as
/// the other variant, without the app sending the draft again. The chat gets
/// the command line alone; the draft is already above it.
#[tokio::test]
async fn a_run_can_be_run_again_as_the_other_variant() {
    let rig = rig(true, reply_n).await;
    let first = run(&rig, request("critique", "is it ready?", &["The draft."])).await;
    assert_eq!(first["variant"], "default");
    assert_eq!(first["documents"], 1);

    let again = rig
        .runner
        .rerun(APP, first["id"].as_str().unwrap(), Some("factcheck".into()))
        .await
        .expect("reruns");
    let again = wait(&rig, again["id"].as_str().unwrap()).await;
    assert_eq!(again["status"], "done", "{again:#}");
    assert_eq!(again["variant"], "factcheck");
    assert_eq!(again["choice"]["reason"], "requested");

    let bodies = rig.bodies.lock().unwrap().clone();
    assert!(last_user(bodies.last().unwrap()).contains("The draft."));
    let chat: Vec<String> = chat_messages(&rig.pool, &rig.chat)
        .await
        .into_iter()
        .map(|(role, text)| format!("{role}: {text}"))
        .collect();
    assert_eq!(chat[2], "user: /critique is it ready?", "{chat:#?}");
    assert_eq!(chat.len(), 4, "{chat:#?}");

    // The same variant again when none is named.
    let third = rig
        .runner
        .rerun(APP, again["id"].as_str().unwrap(), None)
        .await
        .expect("reruns");
    assert_eq!(
        wait(&rig, third["id"].as_str().unwrap()).await["variant"],
        "factcheck"
    );
    assert!(matches!(
        rig.runner.rerun(APP, "nope", None).await,
        Err(bigtiny2::cartridges::runner::StartError::UnknownRun(_))
    ));
}

#[tokio::test]
async fn asking_for_a_fact_check_runs_the_tool_variant_under_its_cap() {
    let rig = rig(true, |body, _| {
        if body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool")
        {
            text_sse("Checked memo.")
        } else {
            // Past the count at which an ordinary chat gets a line of facts
            // (`agent::repeats`): a run gets its results as they are.
            tool_calls_sse("lean_web_search", 45)
        }
    })
    .await;
    let view = run(
        &rig,
        request("critique", "Please fact-check this.", &["Draft."]),
    )
    .await;
    assert_eq!(view["status"], "done", "{view:#}");
    assert_eq!(view["variant"], "factcheck");
    assert_eq!(view["choice"]["trigger"], "fact-check");

    let bodies = rig.bodies.lock().unwrap().clone();
    let tools = offered_tools(&bodies[0]);
    assert!(tools.contains("lean_web_search"));
    assert!(
        tools
            .iter()
            .all(|t| t == "lean_web_search" || t == "request_more_steps"),
        "{tools:?}"
    );
    let results: Vec<String> = bodies[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap_or_default().to_string())
        .collect();
    let refusal = "Tool lean_web_search was denied by the user: Tool-call budget reached (5/5). \
                   Stop searching and complete your response now using the evidence already retrieved.";
    assert_eq!(results.len(), 45);
    assert!(results[..5].iter().all(|r| r != refusal), "{results:?}");
    assert!(results[5..].iter().all(|r| r == refusal), "{results:?}");
    assert_eq!(view["stages"][0]["tool_calls"], 45);
}

#[tokio::test]
async fn deep_research_one_shot_saves_the_report_in_outputs() {
    let rig = rig(true, |_, _| text_sse("# Tea in Kenya\n\nThe report.")).await;
    let view = run(
        &rig,
        request("deepresearch", "How is tea grown in Kenya?", &[]),
    )
    .await;
    assert_eq!(view["status"], "done", "{view:#}");
    assert_eq!(view["variant"], "oneshot");
    let path = PathBuf::from(view["output_path"].as_str().expect("saved"));
    assert_eq!(path.parent().unwrap(), rig.dir.join("outputs"));
    assert!(path.ends_with("tea-in-kenya.md"), "{path:?}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# Tea in Kenya\n\nThe report."
    );
    let bodies = rig.bodies.lock().unwrap().clone();
    let offered = offered_tools(&bodies[0]);
    for t in RESEARCH_TOOLS {
        assert!(offered.contains(t), "{t} offered: {offered:?}");
    }
    assert!(
        offered
            .iter()
            .all(|t| RESEARCH_TOOLS.contains(&t.as_str()) || t == "request_more_steps"),
        "{offered:?}"
    );
}

#[tokio::test]
async fn deep_research_multishot_runs_two_waves_then_writes_from_their_evidence() {
    let rig = rig(true, reply_n).await;
    let view = run(
        &rig,
        request("deepresearch", "A multishot look at tea in Kenya", &[]),
    )
    .await;
    assert_eq!(view["status"], "done", "{view:#}");
    assert_eq!(view["variant"], "multishot");
    assert_eq!(view["deliverable"], "reply 3");

    let sessions_used = stage_sessions(&view);
    assert_eq!(
        sessions_used.len(),
        2,
        "the waves share one session, the write-up has its own"
    );
    let bodies = rig.bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 3);
    // Wave 2 sees wave 1's exchange.
    let wave2 = messages_of(&bodies[1]);
    assert!(wave2
        .iter()
        .any(|(r, c)| r == "assistant" && c == "reply 1"));
    // The write-up starts clean and gets both waves' final texts.
    let write = messages_of(&bodies[2]);
    assert_eq!(
        write.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>(),
        ["system", "user"]
    );
    assert!(
        write[1].1.contains("reply 1\n\n---\n\nreply 2"),
        "{}",
        write[1].1
    );
    assert!(offered_tools(&bodies[2])
        .iter()
        .all(|t| t == "request_more_steps"));
}

#[tokio::test]
async fn a_run_that_cannot_happen_is_refused_before_anything_is_written() {
    let rig = rig(false, reply_n).await;
    match rig
        .runner
        .start(APP, &rig.chat, request("critique", "hi", &[]))
        .await
    {
        Err(StartError::NeedsDocument(c)) => assert_eq!(c, "critique"),
        other => panic!("expected NeedsDocument, got {other:?}"),
    }
    match rig
        .runner
        .start(APP, &rig.chat, request("deepresearch", "x", &[]))
        .await
    {
        Err(StartError::MissingTools { missing, .. }) => assert_eq!(missing.len(), 8),
        other => panic!("expected MissingTools, got {other:?}"),
    }
    match rig
        .runner
        .start(APP, &rig.chat, request("nope", "x", &[]))
        .await
    {
        Err(StartError::UnknownCommand(_)) => {}
        other => panic!("expected UnknownCommand, got {other:?}"),
    }
    let mut named = request("critique", "x", &["d"]);
    named.variant = Some("nope".into());
    assert!(matches!(
        rig.runner.start(APP, &rig.chat, named).await,
        Err(StartError::UnknownVariant { .. })
    ));
    assert!(chat_messages(&rig.pool, &rig.chat).await.is_empty());
}

#[tokio::test]
async fn stop_cancels_the_running_stage_and_posts_nothing() {
    let rig = rig(false, |_, _| {
        std::thread::sleep(Duration::from_millis(1500));
        text_sse("too late")
    })
    .await;
    let started = rig
        .runner
        .start(APP, &rig.chat, request("critique", "", &["Draft."]))
        .await
        .unwrap();
    let id = started["id"].as_str().unwrap().to_string();
    // A second run on the same chat waits its turn.
    assert!(matches!(
        rig.runner
            .start(APP, &rig.chat, request("critique", "", &["Draft."]))
            .await,
        Err(StartError::Busy(_))
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    rig.runner.cancel(APP, &id).await.unwrap();
    let mut view = Value::Null;
    for _ in 0..200 {
        view = rig.runner.view(APP, &id).await.unwrap();
        if view["status"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(view["status"], "cancelled", "{view:#}");
    assert_eq!(view["stages"][0]["status"], "cancelled");
    let chat = chat_messages(&rig.pool, &rig.chat).await;
    assert_eq!(chat.len(), 1, "the request only: {chat:?}");
}

// ---- conformance with the Harness -------------------------------------------

fn harness_dir() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../Harness");
    dir.join("trainer/runner.py").is_file().then_some(dir)
}

/// The Harness's own runner on the same inputs, recorded.
fn harness_calls(harness: &Path, cases: &Value) -> Option<Value> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/harness_conformance.py");
    let mut child = Command::new("python")
        .arg(&script)
        .arg("--harness")
        .arg(harness)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(cases.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "harness_conformance.py failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(serde_json::from_slice(&out.stdout).unwrap())
}

/// Each case: the Harness cartridge and mode, and the engine command, words
/// and documents that stand for the same input.
struct Case {
    name: &'static str,
    harness_cartridge: &'static str,
    harness_mode: Option<&'static str>,
    command: &'static str,
    text: &'static str,
    documents: &'static [&'static str],
}

const CASES: &[Case] = &[
    Case {
        name: "critique",
        harness_cartridge: "critique",
        harness_mode: None,
        command: "critique",
        text: "Is this ready for the paper's op-ed page?",
        documents: &["\n  Cities should tax parking.\n\nHere is why.  \n"],
    },
    Case {
        name: "critique-factcheck",
        harness_cartridge: "critique-verify",
        harness_mode: None,
        command: "critique",
        text: "Please fact-check the figures.",
        documents: &["In 2024, 40% of trips were by car."],
    },
    Case {
        name: "research-oneshot",
        harness_cartridge: "scholarly-research",
        harness_mode: Some("direct"),
        command: "deepresearch",
        text: "What is known about microplastics in drinking water?",
        documents: &[],
    },
    Case {
        name: "research-multishot",
        harness_cartridge: "scholarly-research",
        harness_mode: None,
        command: "deepresearch",
        text: "A multishot review of microplastics in drinking water.",
        documents: &[],
    },
];

/// What the Harness passed to `run` for a case: the request alone, or, for a
/// critique, the writer's request and the draft (`eval_critique.py`).
fn harness_prompt(case: &Case) -> String {
    match case.documents {
        [] => case.text.to_string(),
        [draft] => format!("{}\n\n---\n\n{}\n", case.text, draft.trim()),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn each_stage_sends_what_the_harness_sent() {
    let Some(harness) = harness_dir() else {
        eprintln!("skipped: no Harness folder next to this repository");
        return;
    };
    let cases = json!(CASES
        .iter()
        .map(|c| json!({"name": c.name, "cartridge": c.harness_cartridge,
                        "mode": c.harness_mode, "prompt": harness_prompt(c)}))
        .collect::<Vec<_>>());
    let Some(expected) = harness_calls(&harness, &cases) else {
        eprintln!("skipped: python is not available");
        return;
    };

    for case in CASES {
        let calls = expected[case.name].as_array().unwrap();
        let rig = rig(true, reply_n).await;
        let view = run(&rig, request(case.command, case.text, case.documents)).await;
        assert_eq!(view["status"], "done", "{}: {view:#}", case.name);
        let cartridge = builtin(view["cartridge"]["id"].as_str().unwrap());
        let variant = cartridge
            .variant(view["variant"].as_str().unwrap())
            .unwrap();

        // Sessions: the Harness's create body and config patch, key for key.
        let harness_sessions: Vec<&str> = calls
            .iter()
            .filter(|c| c["op"] == "create")
            .map(|c| c["session"].as_str().unwrap())
            .collect();
        let ours = stage_sessions(&view);
        assert_eq!(
            ours.len(),
            harness_sessions.len(),
            "{}: sessions",
            case.name
        );
        for (h, mine) in harness_sessions.iter().zip(&ours) {
            let meta = meta_of(&rig.pool, mine).await;
            for c in calls.iter().filter(|c| c["session"] == *h) {
                let fields = match c["op"].as_str().unwrap() {
                    "create" => &c["body"],
                    "patch" => &c["patch"],
                    _ => continue,
                };
                for (k, v) in fields.as_object().unwrap() {
                    if k == "name" {
                        continue; // a label, not part of the prompt
                    }
                    assert_eq!(&meta[k], v, "{}: session {h} key {k}", case.name);
                }
            }
        }

        // Turns: the same message, cap, approvals and time limit, in order.
        let sends: Vec<&Value> = calls.iter().filter(|c| c["op"] == "send").collect();
        assert_eq!(sends.len(), variant.stages.len(), "{}: turns", case.name);
        let bodies = rig.bodies.lock().unwrap().clone();
        assert_eq!(
            bodies.len(),
            sends.len(),
            "{}: one request per turn",
            case.name
        );
        for (i, ((send, stage), body)) in sends.iter().zip(&variant.stages).zip(&bodies).enumerate()
        {
            let message = send["message"].as_str().unwrap();
            assert_eq!(last_user(body), message, "{}: stage {i} message", case.name);
            let session = view["stages"][i]["session_id"].as_str().unwrap();
            let stored = chat_messages(&rig.pool, session).await;
            assert!(
                stored.iter().any(|(r, c)| r == "user" && c == message),
                "{}: stage {i} stored message",
                case.name
            );
            let meta = meta_of(&rig.pool, session).await;
            match send["max_tool_calls"].as_u64() {
                Some(cap) => {
                    assert_eq!(meta["max_tool_calls"], cap, "{}: stage {i} cap", case.name)
                }
                None => assert!(
                    stage.tools.is_empty() || meta.get("max_tool_calls").is_none(),
                    "{}: stage {i} cap",
                    case.name
                ),
            }
            let approved: BTreeSet<String> = send["auto_approve"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t.as_str().unwrap().to_string())
                .collect();
            let allowed: BTreeSet<String> = stage.tools.iter().cloned().collect();
            assert_eq!(approved, allowed, "{}: stage {i} approvals", case.name);
            assert_eq!(meta["hitl_policy"], "auto_reject");
            assert_eq!(
                send["timeout_secs"].as_f64().unwrap() as u64,
                stage.timeout_secs,
                "{}: stage {i} time limit",
                case.name
            );
        }
        assert_eq!(
            view["deliverable"],
            format!("reply {}", sends.len()),
            "{}: the deliverable is the last turn's text",
            case.name
        );
    }
}

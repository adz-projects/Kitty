//! The real program, model and graphics card. Opt-in: set `KITTY_LLAMA_SERVER`
//! to `llama-server.exe`, `KITTY_TEST_GGUF` to the model and
//! `KITTY_TEST_DRAFT` to its drafter, and run with `--ignored
//! --test-threads=1`.

use std::time::{Duration, Instant};

use adaptive_pathway::traits::StructuredChat;
use serde_json::{json, Value};

use super::plan::{self, Mode};
use super::server::{list_devices, LoadErrorKind, Server};
use super::*;

fn files() -> Option<Files> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("bigtiny2=info")
        .try_init();
    let var = |name| std::env::var(name).ok().map(PathBuf::from);
    Some(Files {
        server: var("KITTY_LLAMA_SERVER")?,
        model: var("KITTY_TEST_GGUF")?,
        draft: var("KITTY_TEST_DRAFT"),
    })
}

fn yes() -> (Vec<Value>, Value) {
    (
        vec![json!({"role": "user", "content": "Reply with the answer yes."})],
        json!({"type": "object", "properties": {"answer": {"type": "string", "maxLength": 20}}, "required": ["answer"]}),
    )
}

/// The mode and process id of what is running.
async fn running(s: &LlamaSummarizer) -> Option<(Mode, u32)> {
    let state = s.shared.state.lock().await;
    let run = state.running.as_ref()?;
    Some((run.step.mode, run.server.pid()?))
}

fn end(pid: u32) {
    let done = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output()
        .expect("taskkill");
    assert!(done.status.success());
}

/// Every step on every device starts, passes its check and writes.
#[tokio::test]
#[ignore]
async fn every_step_runs() {
    let Some(files) = files() else { return };
    let schema = json!({"type": "object", "properties": {"text": {"type": "string", "maxLength": 700}}, "required": ["text"], "additionalProperties": false});
    for step in plan::steps(list_devices(&files.server).await, files.draft.is_some()) {
        let what = format!(
            "{} on {}",
            step.mode.label(),
            step.device.as_ref().map_or("CPU", |d| &d.name)
        );
        let started = Instant::now();
        let mut server = match Server::start(&files, &step).await {
            Ok(s) => s,
            // Expected of the drafter on an old integrated chip.
            Err(e) if e.kind == LoadErrorKind::TooSlow => {
                eprintln!("{what}: {}", e.message);
                continue;
            }
            Err(e) => panic!("{what}: {e:?}"),
        };
        let load = started.elapsed();
        let r = server
            .complete(
                "Describe the water cycle in `text`, in 120 words.",
                &schema,
                GENERATION_LIMIT,
            )
            .await
            .unwrap_or_else(|e| panic!("{what}: {e:?}"));
        eprintln!(
            "{what}: loaded in {load:.1?}, {} tokens at {:.1}/s",
            r.reply_tokens, r.tokens_per_second
        );
    }
}

/// Every schema the engine asks the summarizer for is one it can follow.
#[tokio::test]
#[ignore]
async fn every_schema_in_use_is_accepted() {
    let Some(files) = files() else { return };
    let s = LlamaSummarizer::new(files);
    let text = "On 3 May 2026 Ana moved the release to Friday because the installer failed \
                on two test machines. She prefers short status notes. Ben argued for waiting \
                until Monday.";
    for (name, schema) in [
        (
            "memorabilia extraction",
            memorabilia::learn::extraction::extraction_schema(),
        ),
        (
            "pathway extraction",
            adaptive_pathway::learn::extraction_schema(),
        ),
        (
            "pathway synthesis",
            adaptive_pathway::learn::synthesis_schema(),
        ),
        (
            "one note",
            crate::agent::exchange_notes::NOTE_SCHEMA.clone(),
        ),
        ("eight notes", crate::agent::exchange_notes::batch_schema(8)),
    ] {
        let started = Instant::now();
        let ask = vec![
            json!({"role": "user", "content": format!("Read this and fill in the JSON.\n{text}")}),
        ];
        let v = s
            .structured_chat(ask, &schema)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        for key in schema["required"].as_array().into_iter().flatten() {
            assert!(
                v.get(key.as_str().unwrap()).is_some(),
                "{name}: no {key} in {v}"
            );
        }
        eprintln!("{name}: {:.1?} {:.160}", started.elapsed(), v.to_string());
    }
    assert_eq!(running(&s).await.map(|r| r.0), Some(Mode::GpuDraft));
    eprintln!("{:?}", super::status());
}

/// Dropping a running request stops it, and the next is answered at once by
/// the same process.
#[tokio::test]
#[ignore]
async fn an_abandoned_request_stops_and_the_next_one_runs() {
    let Some(files) = files() else { return };
    let s = LlamaSummarizer::new(files);
    let (ask, schema) = yes();
    s.structured_chat(ask.clone(), &schema)
        .await
        .expect("warm-up");
    let before = running(&s).await.unwrap();
    let story = vec![json!({"role": "user", "content": "Write a 3000-word story in `story`."})];
    let long = json!({"type": "object", "properties": {"story": {"type": "string"}}, "required": ["story"]});
    let ran = tokio::time::timeout(Duration::from_secs(4), s.structured_chat(story, &long)).await;
    assert!(
        ran.is_err(),
        "the long reply ended before it could be cancelled"
    );
    let started = Instant::now();
    s.structured_chat(ask, &schema)
        .await
        .expect("reply after a cancel");
    eprintln!("answered {:.1?} after the cancel", started.elapsed());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(running(&s).await.unwrap(), before);
}

/// A process that dies while writing is started again; dying a second time
/// moves the request to the next step, which answers it.
#[tokio::test]
#[ignore]
async fn a_crash_is_retried_and_then_stepped_down() {
    let Some(files) = files() else { return };
    let s = Arc::new(LlamaSummarizer::new(files));
    let (ask, schema) = yes();
    s.structured_chat(ask, &schema).await.expect("warm-up");
    let (mode, mut pid) = running(&s).await.unwrap();
    assert_eq!(mode, Mode::GpuDraft);
    let asked = s.clone();
    let request = tokio::spawn(async move {
        let ask =
            vec![json!({"role": "user", "content": "Write about the sea in `text`, at length."})];
        let schema = json!({"type": "object", "properties": {"text": {"type": "string", "maxLength": 1500}}, "required": ["text"]});
        asked.structured_chat(ask, &schema).await
    });
    tokio::time::sleep(Duration::from_millis(1200)).await;
    end(pid);
    // The state is locked while the request runs: find the new process by its
    // parent, this test.
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(next) = children().into_iter().find(|p| *p != pid) {
            pid = next;
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(2500)).await;
    end(pid);
    let v = request
        .await
        .unwrap()
        .expect("an answer from the next step");
    eprintln!("{:.80}", v.to_string());
    let after = running(&s).await.unwrap();
    eprintln!("{after:?}");
    assert_ne!(after.1, pid);
}

fn children() -> Vec<u32> {
    let query = format!(
        // Not the short-lived one that lists the devices.
        "(Get-CimInstance Win32_Process -Filter \"ParentProcessId={} AND Name='llama-server.exe' AND CommandLine LIKE '%--port%'\").ProcessId",
        std::process::id()
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &query])
        .output()
        .expect("powershell");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect()
}

/// A drafter that does not load costs the drafter, not the GPU.
#[tokio::test]
#[ignore]
async fn a_broken_drafter_leaves_the_gpu_run() {
    let Some(mut files) = files() else { return };
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.gguf");
    std::fs::write(&bad, b"GGUF not really").unwrap();
    files.draft = Some(bad);
    let s = LlamaSummarizer::new(files);
    let (ask, schema) = yes();
    s.structured_chat(ask, &schema).await.expect("an answer");
    assert_eq!(running(&s).await.map(|r| r.0), Some(Mode::Gpu));
}

/// A card another program is filling is passed over, and used again once it
/// is free.
#[tokio::test]
#[ignore]
async fn a_full_card_is_passed_over_until_it_is_free() {
    let Some(files) = files() else { return };
    let steps = plan::steps(list_devices(&files.server).await, true);
    let hog = Server::start(&files, &steps[0])
        .await
        .map_err(|e| e.message)
        .expect("the other program");
    let s = LlamaSummarizer::new(files);
    let (ask, schema) = yes();
    s.structured_chat(ask.clone(), &schema)
        .await
        .expect("an answer meanwhile");
    let meanwhile = super::status().unwrap();
    eprintln!("meanwhile: {meanwhile:?}");
    assert_ne!(
        meanwhile.device,
        steps[0].device.as_ref().map(|d| d.name.clone())
    );
    drop(hog);
    tokio::time::sleep(Duration::from_secs(2)).await;
    {
        let mut state = s.shared.state.lock().await;
        let run = state.running.as_mut().unwrap();
        run.checked = Instant::now()
            .checked_sub(RECHECK)
            .expect("the PC has been on a while");
    }
    s.structured_chat(ask, &schema)
        .await
        .expect("an answer after");
    eprintln!("after: {:?}", super::status());
    assert_eq!(running(&s).await.map(|r| r.0), Some(Mode::GpuDraft));
}

/// A prompt too long for the window is turned down at once, and nothing is
/// held against the device for it.
#[tokio::test]
#[ignore]
async fn an_overlong_prompt_is_refused() {
    let Some(files) = files() else { return };
    let s = LlamaSummarizer::new(files);
    let (ask, schema) = yes();
    s.structured_chat(ask, &schema).await.expect("warm-up");
    let huge = "The quick brown fox jumps over the lazy dog. ".repeat(4000);
    let started = Instant::now();
    let e = s
        .structured_chat(vec![json!({"role": "user", "content": huge})], &schema)
        .await
        .unwrap_err();
    assert!(e.contains("does not fit"), "{e}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(s.shared.state.lock().await.failures.is_empty());
}

/// A model file that is not one fails on every step, and says so.
#[tokio::test]
#[ignore]
async fn a_broken_model_is_an_error_not_a_hang() {
    let Some(mut files) = files() else { return };
    let dir = tempfile::tempdir().unwrap();
    files.model = dir.path().join("bad.gguf");
    std::fs::write(&files.model, b"GGUF not really").unwrap();
    let steps = plan::steps(vec![], false);
    let e = Server::start(&files, &steps[0]).await.err().unwrap();
    assert_eq!(e.kind, LoadErrorKind::Other);
    eprintln!("{}", e.message);
}

/// The process does not outlive the engine, however the engine ends. Run as
/// two processes: this test starts itself again as the engine, and kills it.
#[tokio::test]
#[ignore]
async fn the_process_ends_with_a_killed_engine() {
    const ENGINE: &str = "KITTY_TEST_IS_THE_ENGINE";
    let Some(files) = files() else { return };
    if std::env::var_os(ENGINE).is_some() {
        let s = LlamaSummarizer::new(files);
        let (ask, schema) = yes();
        s.structured_chat(ask, &schema).await.expect("an answer");
        println!("server={}", running(&s).await.unwrap().1);
        tokio::time::sleep(Duration::from_secs(120)).await;
        return;
    }
    let mut engine = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "the_process_ends_with_a_killed_engine",
            "--ignored",
            "--nocapture",
        ])
        .env(ENGINE, "1")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let out = std::io::BufReader::new(engine.stdout.take().unwrap());
    let server: u32 = std::io::BufRead::lines(out)
        .map_while(Result::ok)
        .find_map(|l| l.rsplit_once("server=")?.1.trim().parse().ok())
        .expect("the engine names its server");
    let alive = || {
        let list = std::process::Command::new("tasklist")
            .args(["/NH", "/FI", &format!("PID eq {server}")])
            .output()
            .expect("tasklist");
        String::from_utf8_lossy(&list.stdout).contains("llama-server")
    };
    assert!(alive());
    engine.kill().unwrap();
    engine.wait().unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!alive(), "llama-server {server} outlived the engine");
}

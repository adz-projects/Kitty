//! LiteRT-LM generative summarizer: compaction, chat titles and (on `Auto`)
//! memory learning, run on the computer. Implements the
//! [`adaptive_pathway::traits::StructuredChat`] seam the summarizer chain's
//! local leg uses, so everything above it is unchanged.
//!
//! Runs on the LiteRT-LM runtime the engine already ships for embeddings,
//! through [`super::lm_generator`]. Kitty configures it on Windows only
//! (Android summarizes with the chat's model), but nothing here is
//! Windows-specific.
//!
//! **Per-model settings ([`ModelProfile`]).** A model's needs belong to the
//! model, not to the slot: LFM3 is a hybrid reasoning model that must have
//! thinking off and does best with schema-constrained JSON; Gemma 4 E2B runs
//! as it always has. A future swap is one row in [`profile_for`].
//!
//! **Why an actor thread.** The engine is a raw C handle with no documented
//! thread-safety, so it lives on one dedicated OS thread and requests arrive
//! over a channel. The (multi-second) model load happens there when the first
//! request arrives, not at spawn, and the engine is dropped again after
//! [`IDLE_UNLOAD`] without a request: summarizing is occasional, and the model
//! is the size of a small LLM in RAM or VRAM. Each request runs on a fresh
//! conversation.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use adaptive_pathway::traits::StructuredChat;

use super::lm_generator::{Engine, GenOptions};
use crate::agent::json_extract::{extract_json, extract_truncated_json};

/// One request: the fully rendered prompt, the schema to constrain to (when
/// the model's profile asks for it), and a channel for the raw reply.
struct Req {
    prompt: String,
    schema: String,
    reply: mpsc::Sender<Result<String, String>>,
    /// Set when the caller stopped waiting (its task was aborted or timed
    /// out). The actor skips a request whose caller is gone instead of
    /// generating an answer nobody will read.
    cancelled: Arc<AtomicBool>,
}

/// The context window requested from LiteRT-LM. Its default is smaller than
/// a compaction chunk is allowed to be (a 14k-token prompt fails at the
/// default and at 8,192, and succeeds at 16,384 and 32,768, measured on
/// gemma-4-E2B-it), so it is set explicitly. Compaction sizes its chunks to
/// this when the local summarizer is present. LFM3's bundle is built for
/// exactly this window.
pub const LOCAL_WINDOW_TOKENS: i32 = 32_768;

/// The window assumed when the engine could only be built at LiteRT-LM's
/// default size.
const DEFAULT_WINDOW_TOKENS: i32 = 4_096;

/// Room kept for the reply when checking a prompt against the window.
const LOCAL_REPLY_RESERVE: i32 = 4_096;

/// Drop the loaded engine after this long without a request.
const IDLE_UNLOAD: Duration = Duration::from_secs(5 * 60);

/// The longest a caller waits for one answer, queue time included. The chain
/// has its own overall deadline; this bounds the blocking-pool thread too.
const REPLY_WAIT: Duration = Duration::from_secs(600);

/// How one model is run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelProfile {
    /// `Some(false)`: turn a hybrid model's thinking off.
    pub thinking: Option<bool>,
    /// Constrain the reply to the caller's JSON schema (llguidance).
    pub constrained: bool,
    /// Upper bound on a reply, in tokens.
    pub max_output_tokens: i32,
    /// Backends to try, in order.
    pub backends: &'static [&'static str],
}

/// The profile for the model at `model_path`, by its file name.
///
/// - LFM3: thinking off (it thinks by default and its scratchpad otherwise
///   fills the reply), constrained JSON (unconstrained, one reply in four
///   failed on a trailing comma; constrained, the format holds).
/// - Anything else (Gemma 4 E2B): as before the runtime move.
pub fn profile_for(model_path: &str) -> ModelProfile {
    let name = Path::new(model_path)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.starts_with("lfm") {
        ModelProfile {
            thinking: Some(false),
            constrained: true,
            max_output_tokens: 4096,
            backends: &["gpu", "cpu"],
        }
    } else {
        ModelProfile {
            thinking: None,
            constrained: false,
            max_output_tokens: 4096,
            backends: &["gpu", "cpu"],
        }
    }
}

/// Marks the request cancelled when the waiting caller goes away, by any path.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub struct LiteRtSummarizer {
    // `Mutex` only for `Sync` (`StructuredChat: Send + Sync`); not held across work.
    tx: Mutex<mpsc::Sender<Req>>,
    available: bool,
}

impl LiteRtSummarizer {
    /// Spawn the actor thread for the `.litertlm` at `model_path`, run by the
    /// LiteRT-LM library at `lib_path`. An empty model path is unavailable
    /// (the chain then skips straight to the provider fallback); a library or
    /// model that fails to load answers every request with an error, which
    /// the chain also falls back on.
    pub fn spawn(lib_path: impl Into<String>, model_path: impl Into<String>) -> Self {
        let (lib_path, model_path) = (lib_path.into(), model_path.into());
        if model_path.trim().is_empty() {
            let (tx, _rx) = mpsc::channel();
            return Self {
                tx: Mutex::new(tx),
                available: false,
            };
        }
        let (tx, rx) = mpsc::channel::<Req>();
        thread::Builder::new()
            .name("litert-summarizer".into())
            .spawn(move || actor(lib_path, model_path, rx))
            .expect("spawn litert-summarizer thread");
        Self {
            tx: Mutex::new(tx),
            available: true,
        }
    }

    pub fn is_available(&self) -> bool {
        self.available
    }
}

#[async_trait]
impl StructuredChat for LiteRtSummarizer {
    async fn structured_chat(&self, messages: Vec<Value>, schema: &Value) -> Result<Value, String> {
        if !self.available {
            return Err("litert summarizer is not configured".into());
        }
        let prompt = render_prompt(&messages, schema);
        let (rtx, rrx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(cancelled.clone());
        self.tx
            .lock()
            .map_err(|_| "litert summarizer lock poisoned".to_string())?
            .send(Req {
                prompt,
                schema: schema.to_string(),
                reply: rtx,
                cancelled,
            })
            .map_err(|_| "litert summarizer thread is gone".to_string())?;
        let raw = tokio::task::spawn_blocking(move || rrx.recv_timeout(REPLY_WAIT))
            .await
            .map_err(|e| format!("summarizer join failed: {e}"))?
            .map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => {
                    "litert summarizer did not answer in time".to_string()
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    "litert summarizer dropped the reply".to_string()
                }
            })??;

        extract_json(&raw)
            .or_else(|| extract_truncated_json(&raw))
            .ok_or_else(|| "litert summarizer produced no parseable JSON".into())
    }
}

/// Flatten the chat messages + an explicit schema instruction into a single
/// user prompt. LiteRT-LM applies the model's own chat template around it.
fn render_prompt(messages: &[Value], schema: &Value) -> String {
    let mut out = String::new();
    for m in messages {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let content = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
        if !content.is_empty() {
            out.push_str(role);
            out.push_str(": ");
            out.push_str(content);
            out.push_str("\n\n");
        }
    }
    out.push_str(&format!(
        "Respond with JSON only, matching this schema:\n{}",
        serde_json::to_string(schema).unwrap_or_else(|_| "{}".into())
    ));
    out
}

/// Actor thread: load the engine on the first request, answer requests on
/// fresh conversations, and drop the engine after [`IDLE_UNLOAD`] of quiet.
fn actor(lib_path: String, model_path: String, rx: mpsc::Receiver<Req>) {
    let profile = profile_for(&model_path);
    let mut engine: Option<(Engine, i32)> = None;
    loop {
        let req = if engine.is_some() {
            match rx.recv_timeout(IDLE_UNLOAD) {
                Ok(req) => req,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    tracing::info!("litert summarizer idle; unloading the model");
                    engine = None;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(req) => req,
                Err(_) => return,
            }
        };
        if req.cancelled.load(Ordering::SeqCst) {
            continue;
        }
        if engine.is_none() {
            match load_engine(&lib_path, &model_path, &profile) {
                Ok(e) => engine = Some(e),
                Err(e) => {
                    // Answered, not retried in a loop: the next request tries
                    // the load again (a GPU driver may come back, a file be
                    // replaced), and the chain falls back to the provider.
                    let _ = req.reply.send(Err(format!("engine unavailable: {e}")));
                    continue;
                }
            }
        }
        let Some((eng, window)) = engine.as_ref() else {
            continue;
        };
        // A prompt the window cannot hold fails inside LiteRT-LM after the
        // prefill has been paid for; checked here first with the model's own
        // tokenizer, it fails at once and the chain moves to the provider.
        if let Ok(tokens) = eng.count_tokens(&req.prompt) {
            let need = tokens as i32 + LOCAL_REPLY_RESERVE;
            if need > *window {
                let _ = req.reply.send(Err(format!(
                    "prompt of {tokens} tokens does not fit the local model's {window}-token window"
                )));
                continue;
            }
        }
        let opts = GenOptions {
            max_output_tokens: profile.max_output_tokens,
            thinking: profile.thinking,
            json_schema: profile.constrained.then(|| closed_schema(&req.schema)),
        };
        let started = std::time::Instant::now();
        let result = eng.generate(&req.prompt, &opts);
        tracing::debug!(
            ms = started.elapsed().as_millis() as u64,
            ok = result.is_ok(),
            "litert summarizer pass"
        );
        let _ = req.reply.send(result);
    }
}

/// `schema` (JSON text) with every object that lists its `properties` closed
/// (`additionalProperties: false`) unless it says otherwise.
///
/// Under constrained decoding an open object lets the grammar accept another
/// key after the last real one, so a small model keeps going (invented keys,
/// numbers, its own reasoning in a key) until the output cap, instead of
/// closing the object. Seen with LFM3 on llguidance. A map such as
/// `active_artifacts` declares its own `additionalProperties` and is left
/// alone.
fn closed_schema(schema: &str) -> String {
    fn close(v: &mut Value) {
        match v {
            Value::Object(map) => {
                if map.contains_key("properties") && !map.contains_key("additionalProperties") {
                    map.insert("additionalProperties".into(), Value::Bool(false));
                }
                for child in map.values_mut() {
                    close(child);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(close),
            _ => {}
        }
    }
    match serde_json::from_str::<Value>(schema) {
        Ok(mut v) => {
            close(&mut v);
            v.to_string()
        }
        Err(_) => schema.to_string(),
    }
}

/// Build the engine on each of the profile's backends in turn, at
/// [`LOCAL_WINDOW_TOKENS`] first and then at the runtime's default window.
/// Returns the engine and the window it was built with.
fn load_engine(
    lib_path: &str,
    model_path: &str,
    profile: &ModelProfile,
) -> Result<(Engine, i32), String> {
    let mut last = String::new();
    for window in [Some(LOCAL_WINDOW_TOKENS), None] {
        for backend in profile.backends {
            match Engine::open(lib_path, model_path, backend, window, None) {
                Ok(e) => {
                    let w = window.unwrap_or(DEFAULT_WINDOW_TOKENS);
                    tracing::info!(model = %model_path, backend, window = w, "litert summarizer ready");
                    return Ok((e, w));
                }
                Err(e) => {
                    tracing::warn!(
                        "litert summarizer: could not build on {backend} (window {window:?}) for {model_path}: {e}"
                    );
                    last = e;
                }
            }
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn render_prompt_includes_schema_and_messages() {
        let p = render_prompt(
            &[json!({"role":"user","content":"hi"})],
            &json!({"type":"object"}),
        );
        assert!(p.contains("user: hi"));
        assert!(p.contains("JSON only"));
    }

    #[test]
    fn an_empty_model_path_is_unavailable() {
        let s = LiteRtSummarizer::spawn("litert-lm-embed.dll", "");
        assert!(!s.is_available());
    }

    #[test]
    fn constrained_schemas_close_their_objects_but_not_maps() {
        let schema = json!({
            "type": "object",
            "properties": {
                "art": {"type": "object", "additionalProperties": {"type": "string"}},
                "ids": {"type": "object", "properties": {"paths": {"type": "array"}}}
            }
        });
        let closed: Value = serde_json::from_str(&closed_schema(&schema.to_string())).unwrap();
        assert_eq!(closed["additionalProperties"], json!(false));
        assert_eq!(
            closed["properties"]["ids"]["additionalProperties"],
            json!(false)
        );
        assert_eq!(
            closed["properties"]["art"]["additionalProperties"],
            json!({"type": "string"})
        );
        assert_eq!(closed_schema("not json"), "not json");
    }

    #[test]
    fn lfm3_runs_with_thinking_off_and_constrained_json() {
        let p = profile_for("C:/models/LFM3-1.7B_int8_32k_fp16.litertlm");
        assert_eq!(p.thinking, Some(false));
        assert!(p.constrained);
        let g = profile_for("C:/models/gemma-4-E2B-it.litertlm");
        assert_eq!(g.thinking, None);
        assert!(!g.constrained);
    }

    /// A runtime that is not there answers with an error, so the chain falls
    /// back, rather than hanging the caller.
    #[tokio::test]
    async fn a_missing_runtime_answers_an_error() {
        let s = LiteRtSummarizer::spawn("no-such-litert-lm", "model.litertlm");
        let r = s
            .structured_chat(
                vec![json!({"role": "user", "content": "hi"})],
                &json!({"type": "object"}),
            )
            .await;
        assert!(r.unwrap_err().contains("engine unavailable"));
    }
}

/// Measures the real runtime and model. Opt-in: set `KITTY_LITERT_LM_EMBED_LIB`
/// to the LiteRT-LM library and `KITTY_TEST_LITERTLM` to a `.litertlm`, and
/// run with `--ignored`.
#[cfg(test)]
mod live_model {
    use adaptive_pathway::traits::StructuredChat;
    use serde_json::json;

    fn env() -> Option<(String, String)> {
        Some((
            std::env::var("KITTY_LITERT_LM_EMBED_LIB").ok()?,
            std::env::var("KITTY_TEST_LITERTLM").ok()?,
        ))
    }

    /// The actor refuses a prompt its window cannot hold, quickly, and still
    /// answers one that fits.
    #[tokio::test]
    #[ignore]
    async fn an_overlong_prompt_is_refused_before_generation() {
        let Some((lib, path)) = env() else { return };
        let s = super::LiteRtSummarizer::spawn(lib, path);
        let schema = json!({"type": "object", "properties": {"answer": {"type": "string"}}, "required": ["answer"]});
        let small = vec![json!({"role": "user", "content": "Reply with the answer yes."})];
        let ok = s.structured_chat(small, &schema).await;
        eprintln!("small: {ok:?}");
        assert!(ok.is_ok());
        let huge = "The quick brown fox jumps over the lazy dog. ".repeat(4000);
        let started = std::time::Instant::now();
        let err = s
            .structured_chat(vec![json!({"role": "user", "content": huge})], &schema)
            .await
            .unwrap_err();
        eprintln!("huge: {err} in {:?}", started.elapsed());
        assert!(err.contains("does not fit"));
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }

    /// Schema limits hold under constrained decoding: a string capped by
    /// `maxLength` and an array capped by `maxItems` stay inside them even
    /// when the prompt asks for far more.
    #[tokio::test]
    #[ignore]
    async fn constrained_decoding_honours_schema_limits() {
        let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
        let Some((lib, path)) = env() else { return };
        let started = std::time::Instant::now();
        let s = super::LiteRtSummarizer::spawn(lib, path);
        let schema = json!({
            "type": "object",
            "properties": {
                "story": {"type": "string", "maxLength": 120},
                "names": {"type": "array", "maxItems": 3, "items": {"type": "string", "maxLength": 20}}
            },
            "required": ["story", "names"]
        });
        let ask = vec![json!({"role": "user", "content":
            "Write a 500-word story in `story` and list 15 character names in `names`."})];
        let v = s.structured_chat(ask, &schema).await.expect("reply");
        eprintln!("{v} in {:?}", started.elapsed());
        assert!(v["story"].as_str().unwrap().chars().count() <= 120);
        assert!(v["names"].as_array().unwrap().len() <= 3);
    }
}

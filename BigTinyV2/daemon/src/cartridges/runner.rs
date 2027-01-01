//! Runs a cartridge variant's stages (`docs/CARTRIDGES.md` §5).
//!
//! A run belongs to the chat it was started from, but none of its turns
//! happen there. Each stage runs in a session of its own, a child of the
//! chat, set up exactly as the Harness set up the session it tuned the
//! prompts in. The chat gets the user's request when the run starts and the
//! deliverable when it ends, so the chat's own model can discuss the result.
//!
//! What the run is doing right now (stage, step, tool activity, live text)
//! is held in memory and published as `cartridge_progress`; what it did is
//! stored (`storage::cartridge_runs`). A run is never resumed after a
//! restart.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::registry;
use super::resolve::{self, Choice, Reason};
use super::spec::{self, Cartridge, Stage, StageSession, SEPARATOR};
use crate::agent::Agent;
use crate::mcp::MCPManager;
use crate::provider::queue::Priority;
use crate::server::events::{SSEEvent, SSEEventType};
use crate::storage::cartridge_runs::{self as store, RunRow};
use crate::storage::{messages, sessions};

/// Most recent tool calls shown for the current stage.
const MAX_TOOL_ACTIVITY: usize = 8;
/// Most characters of the current stage's live text a progress event carries.
const MAX_LIVE_TEXT: usize = 4000;
/// Least time between two progress events for streamed text alone.
const TEXT_PUBLISH_EVERY: Duration = Duration::from_millis(400);

/// Metadata keys marking a stage session (and which run and stage it is).
pub const META_RUN: &str = "cartridge_run";
pub const META_STAGE: &str = "cartridge_stage";

/// A run in progress in this process.
struct LiveRun {
    app_id: String,
    cancel: CancellationToken,
    current: Mutex<Option<Current>>,
}

static LIVE: Lazy<DashMap<String, Arc<LiveRun>>> = Lazy::new(DashMap::new);

/// The run each chat has in progress. Claimed with one atomic insert, so two
/// starts on one chat cannot both get through.
static CLAIMS: Lazy<DashMap<String, String>> = Lazy::new(DashMap::new);

/// Releases a run's claim on its chat and its live state however the run
/// ends, a panic included: otherwise the chat would stay busy until restart.
struct Release {
    run_id: String,
    chat: String,
}

impl Drop for Release {
    fn drop(&mut self) {
        LIVE.remove(&self.run_id);
        CLAIMS.remove_if(&self.chat, |_, run| *run == self.run_id);
    }
}

/// What the current stage is doing.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Current {
    pub stage: String,
    pub session_id: String,
    /// Model calls finished so far in this stage's turn.
    pub step: u32,
    pub tool_calls: u32,
    pub tools: Vec<ToolActivity>,
    /// The tail of what the stage has written since its last tool call.
    pub text: String,
    /// When the stage started, and when it last did anything (text,
    /// reasoning, a step, a tool call): Unix milliseconds. A model can reason
    /// for minutes without writing, so this, not the text, says it is alive.
    pub started_ms: i64,
    pub last_activity_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolActivity {
    pub call_id: String,
    pub name: String,
    /// `running`, `done` or `failed`.
    pub status: String,
}

/// One stage of a run, as stored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StageRecord {
    pub id: String,
    pub session_id: Option<String>,
    /// `pending`, `running`, `done`, `timed_out`, `failed` or `cancelled`.
    pub status: String,
    pub tool_calls: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `POST /api/chat/{id}/cartridge`.
#[derive(Debug, Clone, Deserialize)]
pub struct StartRequest {
    pub command: String,
    /// The user's words after the command.
    #[serde(default)]
    pub text: String,
    /// Pasted or attached text, for a `draft` command.
    #[serde(default)]
    pub documents: Vec<String>,
    /// Run this variant rather than choosing one (the card's "run the other
    /// variant").
    #[serde(default)]
    pub variant: Option<String>,
    /// The user's message as the chat should store it, when the app lays out
    /// documents its own way (so its chat shows them as it shows any turn's).
    /// Absent: the command line, then each document after a `---` line.
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("no cartridge has the command /{0}")]
    UnknownCommand(String),
    #[error("/{command} has no variant {variant:?}")]
    UnknownVariant { command: String, variant: String },
    #[error("/{0} works on a draft: paste or attach the text to work on")]
    NeedsDocument(String),
    #[error("/{command} needs tools this app does not have: {}", missing.join(", "))]
    MissingTools {
        command: String,
        missing: Vec<String>,
    },
    #[error("this chat is busy: {0}")]
    Busy(String),
    #[error("no such run: {0}")]
    UnknownRun(String),
    #[error("{0}")]
    Internal(String),
}

/// The final text of a turn as the Harness read it from the stream: the
/// text streamed after the last tool call, or, when that is empty, the last
/// text written before one (`trainer/bigtiny.py send_turn`).
#[derive(Debug, Default)]
pub struct FinalText {
    current: String,
    pre_tool: Vec<String>,
    ended: bool,
}

impl FinalText {
    pub fn observe(&mut self, ev: &SSEEvent) {
        if self.ended {
            return;
        }
        match ev.event_type {
            SSEEventType::LlmDelta => self.current.push_str(ev.content.as_deref().unwrap_or("")),
            SSEEventType::ToolStart | SSEEventType::HitlPause => self.flush(),
            _ => {}
        }
        if ev.is_last {
            self.ended = true;
        }
    }

    fn flush(&mut self) {
        let text = self.current.trim();
        if !text.is_empty() {
            self.pre_tool.push(text.to_string());
        }
        self.current.clear();
    }

    /// What has been written since the last tool call.
    pub fn since_tool(&self) -> &str {
        &self.current
    }

    pub fn finish(self) -> String {
        if self.current.trim().is_empty() {
            if let Some(last) = self.pre_tool.last() {
                return last.clone();
            }
        }
        self.current
    }
}

/// A stage session's config: what the Harness sent when it created the
/// session and patched its config, then what the engine does in place of the
/// Harness's client (the tool-call cap and approvals) and of its app-wide
/// settings (memory off). The first part is what conformance pins.
pub fn stage_config(
    cartridge: &Cartridge,
    stage: &Stage,
    chat_meta: &Value,
    run_id: &str,
) -> Value {
    let mut meta = json!({"mode": "chat"});
    if let Some(provider) = chat_meta
        .get("provider")
        .filter(|p| p.as_str().is_some_and(|s| !s.is_empty()))
    {
        meta["provider"] = provider.clone();
        if let Some(model) = chat_meta
            .get("model")
            .filter(|m| m.as_str().is_some_and(|s| !s.is_empty()))
        {
            meta["model"] = model.clone();
        }
    }
    if !cartridge.session.no_folder {
        for key in ["cwd", "chat_dir", "working_dirs"] {
            if let Some(v) = chat_meta.get(key) {
                meta[key] = v.clone();
            }
        }
    }
    meta["persona_override"] = json!(stage.persona);
    meta["max_steps"] = json!(stage.max_steps);
    meta["thinking_effort"] = json!(cartridge.session.thinking_effort);
    meta["tool_allow"] = json!(stage.tools);
    // The Harness refused calls past the cap and approved the listed tools
    // itself; here the engine does both.
    if let Some(cap) = stage.max_tool_calls {
        meta["max_tool_calls"] = json!(cap);
    }
    meta["hitl_policy"] = json!("auto_reject");
    if cartridge.session.memory_off {
        meta["memory_off"] = json!(true);
    }
    meta[META_RUN] = json!(run_id);
    meta[META_STAGE] = json!(stage.id);
    meta
}

/// The message a stage sends: its prompt with `task`, the variables earlier
/// stages collected, and its own `vars` filled in.
pub fn stage_message(
    stage: &Stage,
    task: &str,
    collected: &BTreeMap<String, Vec<String>>,
) -> String {
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    vars.insert("task".into(), task.to_string());
    for (k, texts) in collected {
        vars.insert(k.clone(), texts.join(SEPARATOR));
    }
    for (k, v) in &stage.vars {
        vars.insert(k.clone(), v.clone());
    }
    spec::render(&stage.prompt, &vars)
}

/// The user's request as it is added to the chat: the command line, then
/// each document.
pub fn chat_request(command: &str, text: &str, documents: &[String]) -> String {
    let mut out = format!("/{command}");
    if !text.trim().is_empty() {
        out.push(' ');
        out.push_str(text.trim());
    }
    for doc in documents {
        out.push_str(SEPARATOR);
        out.push_str(doc.trim());
    }
    out
}

#[derive(Clone)]
pub struct Runner {
    pub pool: SqlitePool,
    pub agent: Arc<Agent>,
    pub mcp: Arc<MCPManager>,
    /// Where a stage's events are kept for someone watching its session
    /// (`GET /api/chat/{id}/stream?from=now`).
    pub replay: crate::server::replay::SharedReplay,
}

impl Runner {
    /// Whether what a run adds to `chat` stays out of memory: the chat's
    /// provider has it off, or the chat holds something from Google.
    async fn no_learn(&self, chat: &str) -> bool {
        let meta = chat_metadata(&self.pool, chat).await;
        if crate::google::is_marked(&meta) {
            return true;
        }
        let provider = meta["provider"]
            .as_str()
            .and_then(|p| self.agent.router().access(p));
        crate::agent::access::for_session(&meta, provider)
            .is_some_and(|p| p.is_off(bigtiny2_protocol::access::MEMORY))
    }

    /// Choose the variant, check the run can happen, record it, and start it.
    pub async fn start(
        &self,
        app_id: &str,
        chat: &str,
        req: StartRequest,
    ) -> Result<Value, StartError> {
        let command = req.command.trim().trim_start_matches('/').to_string();
        let cartridge = registry::for_command(&self.pool, app_id, &command)
            .await
            .map_err(|e| StartError::Internal(e.to_string()))?
            .ok_or_else(|| StartError::UnknownCommand(command.clone()))?;
        let documents: Vec<String> = req
            .documents
            .into_iter()
            .filter(|d| !d.trim().is_empty())
            .collect();
        if cartridge.command.input == spec::InputKind::Draft && documents.is_empty() {
            return Err(StartError::NeedsDocument(command));
        }

        let choice = match req.variant.as_deref().filter(|v| !v.is_empty()) {
            Some(v) => {
                if cartridge.variant(v).is_none() {
                    return Err(StartError::UnknownVariant {
                        command,
                        variant: v.to_string(),
                    });
                }
                Choice {
                    variant: v.to_string(),
                    reason: Reason::Requested,
                }
            }
            None => {
                resolve::choose(&cartridge, &req.text, Some(self.agent.decider()), app_id).await
            }
        };
        let variant = cartridge
            .variant(&choice.variant)
            .ok_or_else(|| StartError::Internal("chosen variant vanished".into()))?;

        let mut missing: Vec<String> = Vec::new();
        for t in variant.stages.iter().flat_map(|s| &s.tools) {
            if !self.mcp.has_tool(app_id, t) && !missing.contains(t) {
                missing.push(t.clone());
            }
        }
        if !missing.is_empty() {
            return Err(StartError::MissingTools { command, missing });
        }

        if self.agent.active_session_ids().iter().any(|s| s == chat) {
            return Err(StartError::Busy("a reply is still being written".into()));
        }
        let run_id = uuid::Uuid::new_v4().to_string();
        match CLAIMS.entry(chat.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(_) => {
                return Err(StartError::Busy("a cartridge run is in progress".into()));
            }
            dashmap::mapref::entry::Entry::Vacant(v) => {
                v.insert(run_id.clone());
            }
        }
        let release = Release {
            run_id: run_id.clone(),
            chat: chat.to_string(),
        };
        let stages: Vec<StageRecord> = variant
            .stages
            .iter()
            .map(|s| StageRecord {
                id: s.id.clone(),
                status: "pending".into(),
                ..Default::default()
            })
            .collect();
        let row = RunRow {
            id: run_id.clone(),
            app_id: app_id.to_string(),
            session_id: chat.to_string(),
            cartridge_id: cartridge.id.clone(),
            cartridge_version: cartridge.version.clone(),
            command: command.clone(),
            variant: choice.variant.clone(),
            choice: serde_json::to_string(&choice).unwrap_or_default(),
            request: req.text.trim().to_string(),
            documents: serde_json::to_string(&documents).unwrap_or_else(|_| "[]".into()),
            status: store::STATUS_RUNNING.into(),
            stages: serde_json::to_string(&stages).unwrap_or_default(),
            deliverable: None,
            output_path: None,
            error: None,
            created_at: now(),
            updated_at: now(),
        };
        let live = Arc::new(LiveRun {
            app_id: app_id.to_string(),
            cancel: CancellationToken::new(),
            current: Mutex::new(None),
        });
        LIVE.insert(run_id.clone(), live.clone());

        let started = async {
            store::insert(&self.pool, &row).await?;
            let message = req
                .message
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| chat_request(&command, &req.text, &documents));
            append_message(
                &self.pool,
                chat,
                "user",
                &message,
                self.no_learn(chat).await,
            )
            .await
        };
        if let Err(e) = started.await {
            drop(release);
            return Err(StartError::Internal(e.to_string()));
        }
        // A chat that is only a run is named like any other, from what it
        // is about; one already named (a rerun, a run in a longer chat)
        // keeps its name.
        let chat_meta = chat_metadata(&self.pool, chat).await;
        let text = |k: &str| chat_meta.get(k).and_then(Value::as_str).map(str::to_string);
        self.agent.title_in_background(
            chat,
            text("provider"),
            text("model"),
            title_source(&cartridge.name, &req.text, &documents),
        );

        let task = spec::render_task(&cartridge.command, &req.text, &documents);
        let view = run_view(&row, &cartridge, None);
        self.publish(&row, &cartridge, None);
        let me = self.clone();
        tokio::spawn(async move {
            let _release = release;
            me.drive(row, cartridge, task, live).await;
        });
        Ok(view)
    }

    /// Whether a cartridge run currently owns `chat` (checked by `send_message`
    /// so normal turns and cartridge runs never interleave on one chat).
    pub fn is_claimed(chat: &str) -> bool {
        CLAIMS.contains_key(chat)
    }

    /// Cancel any active cartridge run owned by `chat` (used on chat delete).
    pub async fn cancel_for_chat(&self, app_id: &str, chat: &str) {
        let Some(run_id) = CLAIMS.get(chat).map(|v| v.clone()) else {
            return;
        };
        let _ = self.cancel(app_id, &run_id).await;
    }

    /// Run an earlier run's request again in its chat, with the documents it
    /// was given: as `variant`, else as the variant it ran. The chat gets the
    /// command line alone, since the documents are already above it.
    pub async fn rerun(
        &self,
        app_id: &str,
        run_id: &str,
        variant: Option<String>,
    ) -> Result<Value, StartError> {
        let row = store::get_for_app(&self.pool, app_id, run_id)
            .await
            .map_err(|e| StartError::Internal(e.to_string()))?
            .ok_or_else(|| StartError::UnknownRun(run_id.to_string()))?;
        if sessions::get_session(&self.pool, &row.session_id)
            .await
            .ok()
            .flatten()
            .is_none()
        {
            return Err(StartError::UnknownRun(run_id.to_string()));
        }
        let documents: Vec<String> = serde_json::from_str(&row.documents).unwrap_or_default();
        let request = StartRequest {
            message: Some(chat_request(&row.command, &row.request, &[])),
            command: row.command,
            text: row.request,
            documents,
            variant: Some(variant.filter(|v| !v.is_empty()).unwrap_or(row.variant)),
        };
        self.start(app_id, &row.session_id, request).await
    }

    /// Stop a run. Returns its state, or `None` when there is no such run.
    pub async fn cancel(&self, app_id: &str, run_id: &str) -> Option<Value> {
        if let Some(live) = LIVE.get(run_id).map(|l| l.clone()) {
            if live.app_id == app_id {
                live.cancel.cancel();
                let session = live
                    .current
                    .lock()
                    .ok()
                    .and_then(|c| c.as_ref().map(|c| c.session_id.clone()));
                if let Some(session) = session {
                    self.agent.cancel(&session).await;
                }
            }
        }
        self.view(app_id, run_id).await
    }

    /// A run's state: stored, plus what it is doing now if it is running here.
    pub async fn view(&self, app_id: &str, run_id: &str) -> Option<Value> {
        let row = store::get_for_app(&self.pool, app_id, run_id)
            .await
            .ok()??;
        let cartridge = cartridge_of(&self.pool, &row).await;
        let current = LIVE
            .get(run_id)
            .and_then(|l| l.current.lock().ok().and_then(|c| c.clone()));
        Some(match cartridge {
            Some(c) => run_view(&row, &c, current.as_ref()),
            None => bare_view(&row),
        })
    }

    /// A chat's runs, newest first (loads the app's cartridge catalog once).
    pub async fn list_for_chat(&self, app_id: &str, chat: &str) -> Vec<Value> {
        let rows = store::list_for_session(&self.pool, app_id, chat)
            .await
            .unwrap_or_default();
        let catalog: std::collections::HashMap<String, Cartridge> =
            registry::list_for_app(&self.pool, app_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|e| (e.cartridge.id.clone(), e.cartridge))
                .collect();
        rows.iter()
            .map(|row| {
                let current = LIVE
                    .get(&row.id)
                    .and_then(|l| l.current.lock().ok().and_then(|c| c.clone()));
                match catalog.get(&row.cartridge_id) {
                    Some(c) => run_view(row, c, current.as_ref()),
                    None => bare_view(row),
                }
            })
            .collect()
    }

    fn publish(&self, row: &RunRow, cartridge: &Cartridge, current: Option<&Current>) {
        let ev = SSEEvent {
            event_type: SSEEventType::CartridgeProgress,
            run_id: Some(row.id.clone()),
            session_id: Some(row.session_id.clone()),
            content: Some(row.status.clone()),
            run: Some(run_view(row, cartridge, current)),
            ..Default::default()
        };
        self.agent.app_events().publish(&row.app_id, ev.clone());
        self.agent.emit_to(&row.session_id, ev);
    }

    async fn drive(&self, mut row: RunRow, cartridge: Cartridge, task: String, live: Arc<LiveRun>) {
        let chat_meta = chat_metadata(&self.pool, &row.session_id).await;
        let variant = match cartridge.variant(&row.variant) {
            Some(v) => v.clone(),
            None => return,
        };
        let mut records: Vec<StageRecord> = serde_json::from_str(&row.stages).unwrap_or_default();
        let mut sessions_by_stage: BTreeMap<String, String> = BTreeMap::new();
        let mut collected: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut last_text = String::new();
        let mut failure: Option<String> = None;

        for (i, stage) in variant.stages.iter().enumerate() {
            if live.cancel.is_cancelled() {
                break;
            }
            let session = match &stage.session {
                StageSession::New => {
                    match self
                        .new_stage_session(&row, &cartridge, stage, &chat_meta)
                        .await
                    {
                        Ok(id) => id,
                        Err(e) => {
                            failure = Some(format!("Could not start stage {}: {e}", stage.id));
                            records[i].status = "failed".into();
                            records[i].error = failure.clone();
                            break;
                        }
                    }
                }
                StageSession::Continue(other) => match sessions_by_stage.get(other) {
                    Some(id) => {
                        // Update continued stage metadata so its own
                        // `max_steps`, `max_tool_calls`, and stage id apply.
                        let stage_id = stage.id.clone();
                        let max_steps = stage.max_steps;
                        let max_tool_calls = stage.max_tool_calls;
                        let _ = sessions::update_metadata_with(&self.pool, id, move |mut m| {
                            if let Some(obj) = m.as_object_mut() {
                                obj.insert(META_STAGE.into(), Value::String(stage_id));
                                obj.insert("max_steps".into(), json!(max_steps));
                                match max_tool_calls {
                                    Some(cap) => {
                                        obj.insert("max_tool_calls".into(), json!(cap));
                                    }
                                    None => {
                                        obj.remove("max_tool_calls");
                                    }
                                }
                            }
                            m
                        })
                        .await;
                        id.clone()
                    }
                    None => {
                        failure = Some(format!("Stage {} has no session to continue", stage.id));
                        break;
                    }
                },
            };
            sessions_by_stage.insert(stage.id.clone(), session.clone());
            records[i].session_id = Some(session.clone());
            records[i].status = "running".into();
            self.save_stages(&mut row, &records).await;

            let message = stage_message(stage, &task, &collected);
            let outcome = self
                .run_stage(&row, &cartridge, stage, &session, &message, &live)
                .await;
            records[i].tool_calls = outcome.tool_calls;

            if outcome.cancelled {
                records[i].status = "cancelled".into();
                break;
            }
            let text = if stage.id == "critique" || stage.id == "factcheck" || stage.id == "verify" {
                strip_verify_plan(&outcome.text)
            } else {
                outcome.text.clone()
            };
            // Only salvage partial output on timeout; a fatal stage error
            // (401/429/network/context limit) must fail the run rather than
            // posting pre-tool narration as the deliverable.
            if outcome.error.is_some() && !outcome.timed_out {
                let why = outcome.error.clone().unwrap_or_else(|| "failed".into());
                records[i].status = "failed".into();
                records[i].error = Some(why.clone());
                failure = Some(format!("Stage {} {why}", stage.id));
                break;
            }
            if text.trim().is_empty() {
                let why = if outcome.timed_out {
                    format!("ran out of time after {} s", stage.timeout_secs)
                } else {
                    outcome
                        .error
                        .clone()
                        .unwrap_or_else(|| "wrote nothing".into())
                };
                records[i].status = "failed".into();
                records[i].error = Some(why.clone());
                failure = Some(format!("Stage {} {why}", stage.id));
                break;
            }
            // A stage that ran out of time after writing something still hands that on.
            records[i].status = if outcome.timed_out {
                "timed_out".into()
            } else {
                "done".into()
            };
            records[i].error = outcome.error;
            if let Some(var) = &stage.collect {
                collected.entry(var.clone()).or_default().push(text.clone());
            }
            last_text = text;
        }
        if let Ok(mut c) = live.current.lock() {
            *c = None;
        }
        for r in records.iter_mut().filter(|r| r.status == "pending") {
            r.status = "cancelled".into();
        }
        self.save_stages(&mut row, &records).await;

        let (status, deliverable, output, error) = if live.cancel.is_cancelled() {
            (store::STATUS_CANCELLED, None, None, None)
        } else if let Some(why) = failure {
            (store::STATUS_FAILED, None, None, Some(why))
        } else {
            let deliverable = last_text.trim().to_string();
            let output = if cartridge.output_file {
                let meta_c = chat_meta.clone();
                let cart_c = cartridge.clone();
                let deliv_c = deliverable.clone();
                tokio::task::spawn_blocking(move || save_output(&meta_c, &cart_c, &deliv_c))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let no_learn = self.no_learn(&row.session_id).await;
            if let Err(e) = append_message(
                &self.pool,
                &row.session_id,
                "assistant",
                &deliverable,
                no_learn,
            )
            .await
            {
                tracing::warn!(run = %row.id, "cartridge: could not add the deliverable to the chat: {e}");
            }
            (store::STATUS_DONE, Some(deliverable), output, None)
        };
        let output = output.map(|p| p.to_string_lossy().into_owned());
        let _ = store::finish(
            &self.pool,
            &row.id,
            status,
            deliverable.as_deref(),
            output.as_deref(),
            error.as_deref(),
        )
        .await;
        row.status = status.to_string();
        row.deliverable = deliverable;
        row.output_path = output;
        row.error = error;
        row.updated_at = now();
        self.publish(&row, &cartridge, None);
    }

    async fn new_stage_session(
        &self,
        row: &RunRow,
        cartridge: &Cartridge,
        stage: &Stage,
        chat_meta: &Value,
    ) -> Result<String, String> {
        let id = uuid::Uuid::new_v4().to_string();
        let name = format!("{} \u{00b7} {}", cartridge.name, stage.id);
        sessions::create_session_for_app(&self.pool, &id, &name, &row.app_id)
            .await
            .map_err(|e| e.to_string())?;
        let mut meta = stage_config(cartridge, stage, chat_meta, &row.id);
        // The chat's folder for what the stage downloads and searches.
        crate::agent::sandbox::inherit_tool_scope(chat_meta, &row.session_id, &mut meta);
        sessions::update_session_config(&self.pool, &id, &meta.to_string())
            .await
            .map_err(|e| e.to_string())?;
        sessions::set_parent(&self.pool, &id, &row.session_id, &row.app_id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(id)
    }

    /// One stage's turn, watched: its final text, live state, time limit and
    /// Stop.
    async fn run_stage(
        &self,
        row: &RunRow,
        cartridge: &Cartridge,
        stage: &Stage,
        session: &str,
        message: &str,
        live: &LiveRun,
    ) -> StageOutcome {
        let started_ms = chrono::Utc::now().timestamp_millis();
        let mut current = Current {
            stage: stage.id.clone(),
            session_id: session.to_string(),
            started_ms,
            last_activity_ms: started_ms,
            ..Default::default()
        };
        set_current(live, &current);
        self.publish(row, cartridge, Some(&current));
        self.replay.begin_watched(session);
        let mut watch = WatchFeed::new(session, self.replay.clone());

        let (otx, mut orx) = mpsc::unbounded_channel::<SSEEvent>();
        let turn = self
            .agent
            .run_turn_observed(session, message, Priority::Interactive, Some(otx));
        tokio::pin!(turn);
        let deadline = tokio::time::sleep(Duration::from_secs(stage.timeout_secs));
        tokio::pin!(deadline);

        let mut text = FinalText::default();
        let mut timed_out = false;
        let mut cancelled = false;
        let mut last_publish = Instant::now();
        let result = loop {
            tokio::select! {
                // The turn first: its first poll registers it with the agent,
                // which a Stop or the time limit then cancels.
                biased;
                r = &mut turn => break r,
                Some(ev) = orx.recv() => {
                    watch.push(&ev);
                    text.observe(&ev);
                    current.last_activity_ms = chrono::Utc::now().timestamp_millis();
                    let urgent = update_current(&mut current, &ev);
                    if urgent || last_publish.elapsed() >= TEXT_PUBLISH_EVERY {
                        current.text = tail(text.since_tool(), MAX_LIVE_TEXT);
                        set_current(live, &current);
                        self.publish(row, cartridge, Some(&current));
                        last_publish = Instant::now();
                    }
                }
                _ = &mut deadline, if !timed_out && !cancelled => {
                    timed_out = true;
                    self.agent.cancel(session).await;
                }
                _ = live.cancel.cancelled(), if !cancelled && !timed_out => {
                    cancelled = true;
                    self.agent.cancel(session).await;
                }
            }
        };
        // The watcher has finished, so the rest of the events are queued.
        while let Some(ev) = orx.recv().await {
            watch.push(&ev);
            text.observe(&ev);
            update_current(&mut current, &ev);
        }
        current.text = tail(text.since_tool(), MAX_LIVE_TEXT);
        watch.flush();
        // Avoid leaking a live `TurnBuffer` when a stage aborted before any
        // terminal event was emitted.
        if !self.replay.is_live(session) {
            // Already finished cleanly.
        } else {
            self.replay.forget(session);
        }
        StageOutcome {
            text: text.finish(),
            tool_calls: current.tool_calls,
            error: result.err(),
            timed_out,
            cancelled: cancelled || live.cancel.is_cancelled(),
        }
    }

    async fn save_stages(&self, row: &mut RunRow, records: &[StageRecord]) {
        row.stages = serde_json::to_string(records).unwrap_or_default();
        let _ = store::set_stages(&self.pool, &row.id, &row.stages).await;
    }
}

struct StageOutcome {
    text: String,
    tool_calls: u32,
    error: Option<String>,
    timed_out: bool,
    cancelled: bool,
}

/// How often a watched stage's text goes to its replay buffer: one chunk per
/// tick rather than one event per token, so the buffer's caps hold minutes.
const WATCH_TEXT_EVERY: Duration = Duration::from_millis(250);

/// A stage's events on their way to its replay buffer, text deltas merged.
struct WatchFeed {
    session: String,
    replay: crate::server::replay::SharedReplay,
    /// Text of one kind (answer or reasoning) not yet recorded.
    pending: Option<SSEEvent>,
    since: Instant,
}

impl WatchFeed {
    fn new(session: &str, replay: crate::server::replay::SharedReplay) -> Self {
        Self {
            session: session.to_string(),
            replay,
            pending: None,
            since: Instant::now(),
        }
    }

    fn push(&mut self, ev: &SSEEvent) {
        let text = matches!(
            ev.event_type,
            SSEEventType::LlmDelta | SSEEventType::ReasoningDelta
        ) && !ev.is_last;
        if !text {
            self.flush();
            self.replay.record(&self.session, ev);
            return;
        }
        match &mut self.pending {
            Some(p) if p.event_type == ev.event_type => {
                let more = ev.content.as_deref().unwrap_or_default();
                p.content.get_or_insert_with(String::new).push_str(more);
            }
            _ => {
                self.flush();
                self.pending = Some(ev.clone());
                self.since = Instant::now();
            }
        }
        if self.since.elapsed() >= WATCH_TEXT_EVERY {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(p) = self.pending.take() {
            self.replay.record(&self.session, &p);
        }
    }
}

fn set_current(live: &LiveRun, current: &Current) {
    if let Ok(mut c) = live.current.lock() {
        *c = Some(current.clone());
    }
}

/// Fold one event into the live state. `true` when it is worth publishing at
/// once (a step or a tool call), rather than at the next text tick.
fn update_current(current: &mut Current, ev: &SSEEvent) -> bool {
    match ev.event_type {
        SSEEventType::LlmDelta => false,
        SSEEventType::LlmStop => {
            current.step += 1;
            true
        }
        SSEEventType::ToolStart => {
            current.tool_calls += 1;
            current.text.clear();
            current.tools.push(ToolActivity {
                call_id: ev.tool_call_id.clone().unwrap_or_default(),
                name: ev.tool_name.clone().unwrap_or_default(),
                status: "running".into(),
            });
            if current.tools.len() > MAX_TOOL_ACTIVITY {
                current.tools.remove(0);
            }
            true
        }
        SSEEventType::ToolFinish => {
            let id = ev.tool_call_id.as_deref().unwrap_or_default();
            if let Some(t) = current.tools.iter_mut().rev().find(|t| t.call_id == id) {
                t.status = if ev.is_error == Some(true) {
                    "failed"
                } else {
                    "done"
                }
                .into();
            }
            true
        }
        _ => false,
    }
}

/// Remove any `VERIFY PLAN: ... END PLAN` scratchpad block from a deliverable
/// (emitted by `critique/factcheck` before its first search).
fn strip_verify_plan(s: &str) -> String {
    static RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r"(?is)\A\s*VERIFY PLAN:.*?END PLAN\s*").unwrap()
    });
    RE.replace(s, "").trim().to_string()
}

/// The last `max` characters of `s` (O(max) reverse scan instead of O(len)).
fn tail(s: &str, max: usize) -> String {
    if max == 0 || s.is_empty() {
        return String::new();
    }
    match s.char_indices().rev().nth(max - 1) {
        Some((idx, _)) => s[idx..].to_string(),
        None => s.to_string(),
    }
}

fn now() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// The cartridge a stored run used, if it can still be found. A built-in
/// updated since the run is still the same command; the stored version says
/// which one ran.
async fn cartridge_of(pool: &SqlitePool, row: &RunRow) -> Option<Cartridge> {
    registry::list_for_app(pool, &row.app_id)
        .await
        .ok()?
        .into_iter()
        .map(|e| e.cartridge)
        .find(|c| c.id == row.cartridge_id)
}

/// A run's state, as the routes return it and `cartridge_progress` carries it.
pub fn run_view(row: &RunRow, cartridge: &Cartridge, current: Option<&Current>) -> Value {
    let mut v = bare_view(row);
    v["cartridge"] = json!({
        "id": cartridge.id,
        "version": row.cartridge_version,
        "name": cartridge.name,
        "command": cartridge.command.name,
    });
    v["variants"] = json!(cartridge
        .variants
        .iter()
        .map(|x| x.id.clone())
        .collect::<Vec<_>>());
    v["default_variant"] = json!(cartridge.default_variant);
    if let Some(current) = current {
        v["current"] = json!(current);
    }
    v
}

fn bare_view(row: &RunRow) -> Value {
    let choice: Value = serde_json::from_str(&row.choice).unwrap_or(Value::Null);
    let described = serde_json::from_str::<Choice>(&row.choice)
        .map(|c| c.describe())
        .ok();
    let stages: Value = serde_json::from_str(&row.stages).unwrap_or_else(|_| json!([]));
    json!({
        "id": row.id,
        "session_id": row.session_id,
        "cartridge": {"id": row.cartridge_id, "version": row.cartridge_version, "command": row.command},
        "variant": row.variant,
        "choice": choice,
        "choice_reason": described,
        "request": row.request,
        "documents": serde_json::from_str::<Vec<String>>(&row.documents).map_or(0, |d| d.len()),
        "status": row.status,
        "stages": stages,
        "deliverable": row.deliverable,
        "output_path": row.output_path,
        "error": row.error,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
    })
}

/// What a run's chat is titled from: the cartridge, the request, and the start
/// of the first document (a draft to critique often comes with no request).
fn title_source(cartridge: &str, request: &str, documents: &[String]) -> String {
    let request = request.trim();
    let head = if request.is_empty() {
        format!("{cartridge} of this document")
    } else {
        format!("{cartridge}: {request}")
    };
    match documents.iter().map(|d| d.trim()).find(|d| !d.is_empty()) {
        Some(doc) => format!("{head}\n\n{}", doc.chars().take(1500).collect::<String>()),
        None => head,
    }
}

async fn chat_metadata(pool: &SqlitePool, session: &str) -> Value {
    sessions::get_session_metadata(pool, session)
        .await
        .ok()
        .flatten()
        .and_then(|m| serde_json::from_str(&m).ok())
        .unwrap_or_else(|| json!({}))
}

async fn append_message(
    pool: &SqlitePool,
    chat: &str,
    role: &str,
    text: &str,
    no_learn: bool,
) -> Result<(), crate::error::StorageError> {
    let row = messages::MessageRow {
        rowid: 0,
        id: uuid::Uuid::new_v4().to_string(),
        session_id: chat.to_string(),
        role: role.to_string(),
        content: Some(text.to_string()),
        tool_calls: None,
        tool_call_id: None,
        token_count: None,
        content_format: None,
        created_at: Some(chrono::Utc::now()),
        reasoning: None,
        provider_id: None,
        model: None,
        memory_block: None,
        memory_trace: None,
        reasoning_blocks: None,
        tool_failed: None,
        no_learn,
    };
    messages::save_messages(pool, chat, &[row]).await
}

/// Save the deliverable to the chat's `outputs/` folder, never overwriting
/// an earlier file. `None` when the chat has no folder or the write failed.
fn save_output(chat_meta: &Value, cartridge: &Cartridge, deliverable: &str) -> Option<PathBuf> {
    let dir = chat_meta
        .get("chat_dir")
        .or_else(|| chat_meta.get("cwd"))
        .and_then(Value::as_str)
        .filter(|d| !d.trim().is_empty())?;
    let dir = Path::new(dir).join("outputs");
    match write_output(
        &dir,
        &file_stem(deliverable, &cartridge.command.name),
        deliverable,
    ) {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!(
                "cartridge: could not save the deliverable in {}: {e}",
                dir.display()
            );
            None
        }
    }
}

fn write_output(dir: &Path, stem: &str, text: &str) -> std::io::Result<PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let safe_stem = if matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        format!("{stem}-out")
    } else {
        stem.to_string()
    };
    let mut n = 1;
    loop {
        let name = if n == 1 {
            format!("{safe_stem}.md")
        } else {
            format!("{safe_stem}-{n}.md")
        };
        let path = dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(text.as_bytes())?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                n += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// A file name from the deliverable's first heading (else its first line),
/// lowercase words joined by `-`, at most 60 characters.
fn file_stem(text: &str, fallback: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with('#'))
        .or_else(|| text.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("");
    let mut slug = String::new();
    for ch in first.trim_start_matches('#').chars() {
        if ch.is_alphanumeric() {
            slug.extend(ch.to_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.chars().count() >= 60 {
            break;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        fallback.to_string()
    } else {
        slug
    }
}

/// Mark runs a previous process left running as interrupted. Called once at
/// start-up.
pub async fn interrupt_stale(pool: &SqlitePool) {
    match store::interrupt_running(pool).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("cartridge: {n} run(s) interrupted by the restart"),
        Err(e) => tracing::warn!("cartridge: could not mark interrupted runs: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(t: SSEEventType, content: Option<&str>) -> SSEEvent {
        SSEEvent {
            event_type: t,
            content: content.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn final_text_is_what_follows_the_last_tool_call() {
        let mut f = FinalText::default();
        f.observe(&ev(SSEEventType::LlmDelta, Some("Let me look. ")));
        f.observe(&ev(SSEEventType::ToolStart, None));
        f.observe(&ev(SSEEventType::LlmDelta, Some("\n# Answer\n")));
        f.observe(&ev(SSEEventType::LlmDelta, Some("Body.")));
        assert_eq!(
            f.finish(),
            "\n# Answer\nBody.",
            "raw, as the Harness kept it"
        );
    }

    #[test]
    fn with_nothing_after_the_last_tool_the_last_text_before_one_counts() {
        let mut f = FinalText::default();
        f.observe(&ev(SSEEventType::LlmDelta, Some("  first  ")));
        f.observe(&ev(SSEEventType::ToolStart, None));
        f.observe(&ev(SSEEventType::LlmDelta, Some("second")));
        f.observe(&ev(SSEEventType::HitlPause, None));
        f.observe(&ev(SSEEventType::LlmDelta, Some("  ")));
        assert_eq!(f.finish(), "second");
    }

    #[test]
    fn nothing_after_the_terminal_frame_is_read() {
        let mut f = FinalText::default();
        f.observe(&ev(SSEEventType::LlmDelta, Some("done")));
        f.observe(&SSEEvent {
            event_type: SSEEventType::SessionStatus,
            is_last: true,
            ..Default::default()
        });
        f.observe(&ev(SSEEventType::LlmDelta, Some(" more")));
        assert_eq!(f.finish(), "done");
    }

    #[test]
    fn collected_texts_join_with_the_separator_and_stage_vars_win() {
        let research = registry::builtins()
            .iter()
            .find(|c| c.id == "deepresearch")
            .unwrap();
        let write = &research.variant("multishot").unwrap().stages[2];
        let collected: BTreeMap<String, Vec<String>> = [(
            "evidence".to_string(),
            vec!["A ".to_string(), "B".to_string()],
        )]
        .into();
        let msg = stage_message(write, "the brief", &collected);
        assert!(msg.contains("A \n\n---\n\nB"), "{msg}");
        assert!(msg.contains("the brief"));
        assert!(!msg.contains("{{"), "{msg}");
    }

    #[test]
    fn the_chat_gets_the_command_line_and_the_documents() {
        assert_eq!(
            chat_request("critique", "  is it ready? ", &["\nDraft.\n".into()]),
            "/critique is it ready?\n\n---\n\nDraft."
        );
        assert_eq!(chat_request("deepresearch", "", &[]), "/deepresearch");
    }

    #[test]
    fn file_names_come_from_the_first_heading() {
        assert_eq!(
            file_stem("Intro\n# The State of X: 2026\n", "r"),
            "the-state-of-x-2026"
        );
        assert_eq!(
            file_stem("Plain first line here", "r"),
            "plain-first-line-here"
        );
        assert_eq!(file_stem("   \n", "deepresearch"), "deepresearch");
    }

    #[test]
    fn a_stage_session_is_what_the_harness_made_plus_the_engines_own_keys() {
        let critique = registry::builtins()
            .iter()
            .find(|c| c.id == "critique")
            .unwrap();
        let stage = &critique.variant("factcheck").unwrap().stages[0];
        let chat = json!({"provider": "p1", "model": "m1", "cwd": "C:/x", "chat_dir": "C:/x"});
        let meta = stage_config(critique, stage, &chat, "run-1");
        assert_eq!(meta["mode"], "chat");
        assert_eq!(
            (meta["provider"].as_str(), meta["model"].as_str()),
            (Some("p1"), Some("m1"))
        );
        assert_eq!(meta["tool_allow"], json!(["lean_web_search"]));
        assert_eq!(meta["max_steps"], 8);
        assert_eq!(meta["thinking_effort"], "high");
        assert_eq!(meta["persona_override"], json!(stage.persona));
        assert_eq!(meta["max_tool_calls"], 5);
        assert_eq!(meta["hitl_policy"], "auto_reject");
        assert_eq!(meta["memory_off"], true);
        assert!(
            meta.get("cwd").is_none() && meta.get("chat_dir").is_none(),
            "folder = none"
        );
    }
}

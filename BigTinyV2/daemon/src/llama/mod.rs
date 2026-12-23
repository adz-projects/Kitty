//! The local summarizer on **llama.cpp**: compaction, chat titles and (on
//! `Auto`) memory learning, run on the computer. Windows only; Android has no
//! local summarizer. Implements the [`StructuredChat`] seam the summarizer
//! chain's local leg uses, as `litert::LiteRtSummarizer` does for an install
//! that still has the older model.
//!
//! **A process, not a library.** The model runs in a hidden `llama-server`
//! ([`server`]) that this module starts for the first request and ends after
//! [`IDLE_UNLOAD`] without one. Its memory, on the GPU too, is given back the
//! moment it ends, and a graphics driver that crashes takes the process with
//! it and not the engine.
//!
//! **The GPU wherever there is one** ([`plan`]). The ways to run are tried in
//! order: each graphics device with the DFlash2 drafter, then without it, the
//! dedicated card before the integrated one, and the CPU last. A step is
//! passed over when
//! - its device has not enough memory free now (a game is running): it is
//!   looked at again every [`RECHECK`];
//! - it is too slow to finish a long request (the drafter on an integrated
//!   chip from 2020 is four times slower than no drafter);
//! - it failed, or ran out of [`GENERATION_LIMIT`], twice within
//!   [`FAILURE_MEMORY`], or answered the check question wrongly.
//!
//! **A request ends when its caller does.** Dropping the future closes the
//! connection, and the server stops writing.

mod gpu_memory;
#[cfg(all(test, windows))]
mod live;
pub mod plan;
pub mod server;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;

use adaptive_pathway::traits::StructuredChat;

use crate::agent::json_extract::{extract_json, extract_truncated_json};
use crate::local_prompt::{closed_schema, render_prompt};
use plan::{Mode, Step};
use server::{Fail, LoadErrorKind, Reply, Server};

/// End the process after this long without a request.
const IDLE_UNLOAD: Duration = Duration::from_secs(5 * 60);
/// The longest one answer may take to write, loading not counted. An
/// integrated GPU from 2020 writes the longest extraction in about 270 s.
const GENERATION_LIMIT: Duration = Duration::from_secs(420);
/// The longest a caller waits, queue and load included.
const REPLY_WAIT: Duration = Duration::from_secs(600);
/// How often a server on a lesser step looks whether a better one is free.
const RECHECK: Duration = Duration::from_secs(10 * 60);
/// How long a failure counts against a step.
const FAILURE_MEMORY: Duration = Duration::from_secs(6 * 60 * 60);
/// Failures within [`FAILURE_MEMORY`] that rule a step out. One is forgiven:
/// a laptop waking from sleep loses its graphics device once.
const FAILURES_ALLOWED: usize = 2;

/// Where the pieces are.
#[derive(Debug, Clone)]
pub struct Files {
    /// `llama-server.exe`, with its libraries beside it.
    pub server: PathBuf,
    /// The model (`.gguf`).
    pub model: PathBuf,
    /// Its DFlash2 drafter, when that is on disk.
    pub draft: Option<PathBuf>,
}

/// What the summarizer last ran on, for Settings.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    /// `gpu_dflash2`, `gpu`, `gpu_basic` or `cpu`.
    pub mode: &'static str,
    /// The graphics device, when it ran on one.
    pub device: Option<String>,
    /// Whether this computer has a graphics device llama.cpp can use.
    pub gpu_found: bool,
}

static STATUS: Mutex<Option<Status>> = Mutex::new(None);

/// What the summarizer last ran on; `None` until it has run.
pub fn status() -> Option<Status> {
    STATUS.lock().ok()?.clone()
}

pub struct LlamaSummarizer {
    shared: Arc<Shared>,
}

struct Shared {
    files: Files,
    /// Held for the length of a request: one runs at a time.
    state: tokio::sync::Mutex<State>,
    /// Requests ended so far, so an idle timer can tell it is still the last.
    ended: AtomicU64,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    failures: HashMap<(Mode, String), Vec<Instant>>,
}

struct Running {
    server: Server,
    step: Step,
    /// Whether a better step was open to it when it was chosen.
    lesser: bool,
    /// When that was last looked at.
    checked: Instant,
}

impl LlamaSummarizer {
    pub fn new(files: Files) -> Self {
        Self {
            shared: Arc::new(Shared {
                files,
                state: Default::default(),
                ended: AtomicU64::new(0),
            }),
        }
    }
}

#[async_trait]
impl StructuredChat for LlamaSummarizer {
    async fn structured_chat(&self, messages: Vec<Value>, schema: &Value) -> Result<Value, String> {
        let prompt = render_prompt(&messages, schema);
        let schema = closed_schema(schema);
        let work = async {
            let mut state = self.shared.state.lock().await;
            let mut pass = Pass::begin(&self.shared, prompt.len());
            let reply = state.answer(&self.shared.files, &prompt, &schema).await;
            pass.finish(&reply);
            reply
        };
        let reply = tokio::time::timeout(REPLY_WAIT, work)
            .await
            .map_err(|_| "the local model did not answer in time".to_string())??;
        extract_json(&reply.text)
            .or_else(|| extract_truncated_json(&reply.text))
            .ok_or_else(|| "the local model produced no parseable JSON".into())
    }
}

/// One request, from its turn in the queue to its end, however it ends: logs
/// it and sets the idle timer.
struct Pass<'a> {
    shared: &'a Arc<Shared>,
    started: Instant,
    prompt_chars: usize,
    logged: bool,
}

impl<'a> Pass<'a> {
    fn begin(shared: &'a Arc<Shared>, prompt_chars: usize) -> Self {
        Self {
            shared,
            started: Instant::now(),
            prompt_chars,
            logged: false,
        }
    }

    fn finish(&mut self, reply: &Result<Reply, String>) {
        self.logged = true;
        let ms = self.started.elapsed().as_millis() as u64;
        match reply {
            Ok(r) => tracing::info!(
                ms,
                prompt_tokens = r.prompt_tokens,
                reply_tokens = r.reply_tokens,
                tokens_per_second = r.tokens_per_second.round() as u64,
                "local summarizer pass"
            ),
            Err(e) => tracing::warn!(ms, "local summarizer pass failed: {e}"),
        }
    }
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        if !self.logged {
            tracing::info!(
                ms = self.started.elapsed().as_millis() as u64,
                prompt_chars = self.prompt_chars,
                "local summarizer pass cancelled"
            );
        }
        let mine = self.shared.ended.fetch_add(1, Ordering::SeqCst) + 1;
        let shared = Arc::downgrade(self.shared);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            tokio::time::sleep(IDLE_UNLOAD).await;
            let Some(shared) = shared.upgrade() else {
                return;
            };
            if shared.ended.load(Ordering::SeqCst) != mine {
                return;
            }
            // Locked: a request is running, and sets a timer of its own.
            if let Ok(mut state) = shared.state.try_lock() {
                if state.running.take().is_some() {
                    tracing::info!("local summarizer idle; unloaded the model");
                }
            };
        });
    }
}

impl State {
    async fn answer(
        &mut self,
        files: &Files,
        prompt: &str,
        schema: &Value,
    ) -> Result<Reply, String> {
        loop {
            let run = self.ensure(files).await?;
            match run.server.complete(prompt, schema, GENERATION_LIMIT).await {
                Ok(reply) => return Ok(reply),
                Err(Fail::Refused(e)) => return Err(e),
                Err(Fail::TooSlow) => {
                    // Hung, or a graphics chip too slow for the longest
                    // requests: either way the second time moves on from it.
                    let step = run.step.clone();
                    self.running = None;
                    self.failed(&step, 1);
                    return Err(format!(
                        "the local model did not finish within {}s",
                        GENERATION_LIMIT.as_secs()
                    ));
                }
                Err(Fail::Broken(e)) => {
                    let step = run.step.clone();
                    self.running = None;
                    tracing::warn!(mode = step.mode.label(), "local summarizer broke: {e}");
                    self.failed(&step, 1);
                    if step.mode == Mode::Cpu {
                        return Err(e);
                    }
                    // Once more on the same step, then on the next.
                }
            }
        }
    }

    /// The running server, starting one on the best step that works.
    async fn ensure(&mut self, files: &Files) -> Result<&mut Running, String> {
        let mut steps = None;
        if let Some(run) = &mut self.running {
            let mut keep = run.server.is_running();
            if keep && run.lesser && run.checked.elapsed() >= RECHECK {
                run.checked = Instant::now();
                let current = run.step.key();
                let open = self.open_steps(files).await;
                let better = better_than(&open, &current).iter().any(fits);
                if better {
                    tracing::info!("a better way to run the local summarizer is free again");
                }
                keep = !better;
                steps = Some(open);
            }
            if !keep {
                self.running = None;
            }
        }
        if self.running.is_none() {
            let steps = match steps {
                Some(s) => s,
                None => self.open_steps(files).await,
            };
            self.running = Some(self.load(files, steps).await?);
        }
        self.running
            .as_mut()
            .ok_or_else(|| "the local model is not running".to_string())
    }

    /// The steps not ruled out by earlier failures, best first.
    async fn open_steps(&self, files: &Files) -> Vec<Step> {
        let mut devices = server::list_devices(&files.server).await;
        gpu_memory::correct(&mut devices);
        self.not_ruled_out(plan::steps(devices, files.draft.is_some()))
    }

    fn not_ruled_out(&self, steps: Vec<Step>) -> Vec<Step> {
        let out = |mode: Mode, step: &Step| {
            let key = (mode, step.key().1);
            self.failures.get(&key).is_some_and(|at| {
                at.iter().filter(|t| t.elapsed() < FAILURE_MEMORY).count() >= FAILURES_ALLOWED
            })
        };
        steps
            .into_iter()
            .filter(|s| match s.mode {
                // The last resort is always open.
                Mode::Cpu => true,
                Mode::GpuBasic => out(Mode::Gpu, s) && !out(Mode::GpuBasic, s),
                mode => !out(mode, s),
            })
            .collect()
    }

    async fn load(&mut self, files: &Files, steps: Vec<Step>) -> Result<Running, String> {
        let gpu_found = steps.iter().any(|s| s.device.is_some());
        let mut last = "nothing to run the local model on".to_string();
        // A device that ran out of memory with the drafter may still hold the
        // model; one that failed otherwise is not asked twice in one load.
        let mut skip: HashSet<(Mode, String)> = HashSet::new();
        for (i, step) in steps.iter().cloned().enumerate() {
            if skip.contains(&step.key()) {
                continue;
            }
            let device = step.device.as_ref().map_or("CPU", |d| d.name.as_str());
            let mode = step.mode.label();
            if !step.fits_device() {
                tracing::info!(mode, device, "local summarizer: not enough GPU memory free");
                last = format!("not enough memory free on {device}");
                continue;
            }
            if let Err(e) = crate::memory_guard::system_room_for(step.commit_bytes()) {
                tracing::info!(mode, device, "local summarizer: {e}");
                last = e;
                continue;
            }
            let started = Instant::now();
            match Server::start(files, &step).await {
                Ok(server) => {
                    tracing::info!(
                        mode,
                        device,
                        ms = started.elapsed().as_millis() as u64,
                        "local summarizer ready"
                    );
                    if let Ok(mut status) = STATUS.lock() {
                        *status = Some(Status {
                            mode,
                            device: step.device.as_ref().map(|d| d.name.clone()),
                            gpu_found,
                        });
                    }
                    return Ok(Running {
                        server,
                        step,
                        lesser: i > 0,
                        checked: Instant::now(),
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        mode,
                        device,
                        "local summarizer did not start: {}",
                        e.message
                    );
                    match e.kind {
                        LoadErrorKind::Memory => {}
                        LoadErrorKind::WrongAnswer => self.failed(&step, FAILURES_ALLOWED),
                        LoadErrorKind::TooSlow | LoadErrorKind::Other => self.failed(&step, 1),
                    }
                    skip.insert(step.key());
                    last = e.message;
                }
            }
        }
        Err(format!("the local model is unavailable: {last}"))
    }

    fn failed(&mut self, step: &Step, times: usize) {
        let at = self.failures.entry(step.key()).or_default();
        at.retain(|t| t.elapsed() < FAILURE_MEMORY);
        at.extend(std::iter::repeat_n(Instant::now(), times));
    }
}

/// The steps of `open` that come before the one identified by `current`; all
/// of them when it is no longer among them.
fn better_than<'a>(open: &'a [Step], current: &(Mode, String)) -> &'a [Step] {
    let at = open.iter().position(|s| s.key() == *current);
    &open[..at.unwrap_or(open.len())]
}

/// Whether `step` has the memory it needs, on its device and in the computer.
fn fits(step: &Step) -> bool {
    step.fits_device() && crate::memory_guard::system_room_for(step.commit_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::plan::{steps, Device};
    use super::*;
    use serde_json::json;

    fn card() -> Device {
        Device {
            id: "Vulkan0".into(),
            name: "Card".into(),
            integrated: false,
            total_mib: 8000,
            free_mib: 8000,
        }
    }

    fn open(state: &State) -> Vec<Mode> {
        state
            .not_ruled_out(steps(vec![card()], true))
            .iter()
            .map(|s| s.mode)
            .collect()
    }

    #[test]
    fn a_step_is_ruled_out_by_its_second_failure() {
        let mut state = State::default();
        assert_eq!(open(&state), [Mode::GpuDraft, Mode::Gpu, Mode::Cpu]);
        let all = steps(vec![card()], true);
        state.failed(&all[0], 1);
        assert_eq!(open(&state), [Mode::GpuDraft, Mode::Gpu, Mode::Cpu]);
        state.failed(&all[0], 1);
        assert_eq!(open(&state), [Mode::Gpu, Mode::Cpu]);
    }

    /// Once the drafter is ruled out, the plain GPU run is the best there is:
    /// it must not count as better than itself and be reloaded for ever.
    #[test]
    fn the_best_open_step_has_nothing_better() {
        let mut state = State::default();
        let all = steps(vec![card()], true);
        let gpu = all[1].key();
        let modes = |s: &[Step]| s.iter().map(|s| s.mode).collect::<Vec<_>>();
        assert_eq!(
            modes(better_than(&state.not_ruled_out(all.clone()), &gpu)),
            [Mode::GpuDraft]
        );
        state.failed(&all[0], FAILURES_ALLOWED);
        assert!(better_than(&state.not_ruled_out(all), &gpu).is_empty());
    }

    /// Without the optional driver features only once the plain GPU run has
    /// failed, and the CPU whatever happened to it before.
    #[test]
    fn the_basic_gpu_step_opens_when_the_plain_one_is_out() {
        let mut state = State::default();
        let all = steps(vec![card()], true);
        state.failed(&all[1], FAILURES_ALLOWED);
        assert_eq!(open(&state), [Mode::GpuDraft, Mode::GpuBasic, Mode::Cpu]);
        for step in &all {
            state.failed(step, FAILURES_ALLOWED);
        }
        assert_eq!(open(&state), [Mode::Cpu]);
    }

    /// With nothing to run it, a request fails and the chain moves on.
    #[tokio::test]
    async fn a_missing_program_answers_an_error() {
        let s = LlamaSummarizer::new(Files {
            server: "no-such-llama-server".into(),
            model: "m.gguf".into(),
            draft: None,
        });
        let ask = vec![json!({"role": "user", "content": "hi"})];
        let e = s
            .structured_chat(ask, &json!({"type": "object"}))
            .await
            .unwrap_err();
        assert!(e.contains("unavailable"), "{e}");
    }
}

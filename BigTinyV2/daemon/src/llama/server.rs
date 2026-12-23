//! One `llama-server` process: started hidden on a loopback port with a key
//! of its own, checked with a question it must get right, and gone when
//! dropped (or when the engine ends, however it ends).

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};

use super::plan::{parse_devices, Device, Mode, Step};
use super::Files;
use crate::local_prompt::{LOCAL_REPLY_TOKENS, LOCAL_WINDOW_TOKENS};

/// The longest a load may take. The first one on a GPU also compiles its
/// shaders, which the driver then caches.
const LOAD_LIMIT: Duration = Duration::from_secs(180);
/// The longest the check question may take, shaders included.
const CHECK_LIMIT: Duration = Duration::from_secs(90);
/// Tokens a second a GPU step must write to be used: under this it could not
/// finish a long request in the time one is given.
const MIN_GPU_SPEED: f64 = 6.0;
/// The longest a device listing may take: a driver that hangs on it is a
/// driver to run without.
const LIST_LIMIT: Duration = Duration::from_secs(30);
/// Tokens the drafter guesses ahead. Liquid suggests 15; on a GTX 1650 Ti 4
/// was a third faster than no drafter where 15 gained a tenth.
const DRAFT_TOKENS: &str = "4";
/// A ceiling on the process's own commit, well over the 3.2 GiB it needs.
#[cfg(windows)]
const PROCESS_CEILING_BYTES: u64 = 8 << 30;
/// How much of the process's log is kept to explain a failure.
const LOG_LINES: usize = 60;

/// Why a request got no answer.
#[derive(Debug)]
pub enum Fail {
    /// The request itself was turned down (too long, a schema it cannot
    /// follow). Another device would say the same.
    Refused(String),
    /// Still writing at the time limit.
    TooSlow,
    /// The process or its device failed.
    Broken(String),
}

/// Why a server did not start.
#[derive(Debug)]
pub struct LoadError {
    pub message: String,
    pub kind: LoadErrorKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadErrorKind {
    /// Not enough memory on the device just now.
    Memory,
    /// It runs, but answered the check question wrongly.
    WrongAnswer,
    /// It runs, but under [`MIN_GPU_SPEED`].
    TooSlow,
    Other,
}

pub struct Server {
    child: Child,
    base: String,
    key: String,
    client: reqwest::Client,
    log: Arc<Mutex<VecDeque<String>>>,
    /// Ends the process when it is closed, by us or by the OS after a crash.
    #[cfg(windows)]
    _job: Option<crate::memory_guard::ChildJob>,
}

/// An answer, with the server's own count of what it cost.
pub struct Reply {
    pub text: String,
    pub prompt_tokens: u64,
    pub reply_tokens: u64,
    pub tokens_per_second: f64,
}

/// The graphics devices this computer offers llama.cpp; empty when there are
/// none, or the listing fails.
pub async fn list_devices(server: &Path) -> Vec<Device> {
    let mut cmd = command(server);
    cmd.args(["-v", "--list-devices"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let run = async { cmd.output().await };
    match tokio::time::timeout(LIST_LIMIT, run).await {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
            text.push('\n');
            text.push_str(&String::from_utf8_lossy(&out.stdout));
            let devices = parse_devices(&text);
            if devices.is_empty() {
                tracing::info!(exit = ?out.status.code(), "llama.cpp found no graphics device");
            }
            devices
        }
        Ok(Err(e)) => {
            tracing::warn!("could not run llama-server to list devices: {e}");
            Vec::new()
        }
        Err(_) => {
            tracing::warn!("listing graphics devices did not finish; leaving the GPU alone");
            Vec::new()
        }
    }
}

/// `llama-server`, hidden, at low priority, with an environment that hides no
/// GPU and leaks nothing of the engine's.
fn command(server: &Path) -> Command {
    let mut cmd = Command::new(server);
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_uppercase();
        // The user's own llama.cpp settings would change what we measured and
        // which device a number means; the engine's hold its keys.
        if ["LLAMA_", "GGML_", "BIGTINY", "KITTY_"]
            .iter()
            .any(|p| upper.starts_with(p))
        {
            cmd.env_remove(&name);
        }
    }
    // Vulkan layers other programs install (overlays, recorders, the graphics
    // switchers) load into every Vulkan process. The AMD and NVIDIA switchers
    // can each hide the other maker's card, and an overlay has no business
    // here. The first turns all of them off on a current Vulkan loader, the
    // others the switchers on an older one.
    cmd.env("VK_LOADER_LAYERS_DISABLE", "~implicit~")
        .env("DISABLE_LAYER_AMD_SWITCHABLE_GRAPHICS_1", "1")
        .env("DISABLE_LAYER_NV_OPTIMUS_1", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    cmd
}

/// The arguments for `step`.
fn arguments(files: &Files, step: &Step, port: u16) -> Vec<String> {
    let window = LOCAL_WINDOW_TOKENS.to_string();
    let port = port.to_string();
    let model = files.model.to_string_lossy().into_owned();
    let mut args: Vec<String> = [
        "-m",
        &model,
        "--host",
        "127.0.0.1",
        "--port",
        &port,
        "-c",
        &window,
        // One request at a time, nothing kept between them.
        "-np",
        "1",
        "-cram",
        "0",
        "--jinja",
        // LFM3 thinks by default, and its scratchpad fills the reply.
        "--reasoning",
        "off",
        // Never quietly put part of the model on the CPU to make it fit: a
        // load that does not fit fails, and the next step is taken.
        "-fit",
        "off",
        "--offline",
        "--no-webui",
        "--no-slots",
    ]
    .map(str::to_string)
    .to_vec();
    let mut add = |more: &[&str]| args.extend(more.iter().map(|s| s.to_string()));
    match &step.device {
        Some(d) => add(&["-dev", &d.id, "-ngl", "99"]),
        None => add(&["-dev", "none", "-ngl", "0"]),
    }
    if let (Mode::GpuDraft, Some(draft)) = (step.mode, &files.draft) {
        add(&[
            "-md",
            &draft.to_string_lossy(),
            "--spec-type",
            "draft-dflash2",
            "--spec-draft-n-max",
            DRAFT_TOKENS,
            "-ngld",
            "99",
            "-fa",
            "on",
        ]);
    }
    args
}

/// Environment `step` adds to [`command`]'s.
fn environment(mode: Mode) -> &'static [(&'static str, &'static str)] {
    match mode {
        Mode::GpuDraft | Mode::Gpu => &[],
        Mode::GpuBasic => &[
            ("GGML_VK_DISABLE_COOPMAT", "1"),
            ("GGML_VK_DISABLE_COOPMAT2", "1"),
            ("GGML_VK_DISABLE_BFLOAT16", "1"),
            ("GGML_VK_DISABLE_INTEGER_DOT_PRODUCT", "1"),
            ("GGML_VK_DISABLE_FUSION", "1"),
            ("GGML_VK_DISABLE_ASYNC", "1"),
        ],
        // Keep the CPU run clear of a graphics driver that may be the reason
        // for it.
        Mode::Cpu => &[
            ("VK_LOADER_DRIVERS_DISABLE", "*"),
            ("GGML_VK_VISIBLE_DEVICES", ""),
        ],
    }
}

/// Whether a load failed for want of device memory.
fn out_of_memory(log: &str) -> bool {
    let log = log.to_lowercase();
    [
        "outofdevicememory",
        "out of device memory",
        "outofhostmemory",
        "to allocate",
    ]
    .iter()
    .any(|m| log.contains(m))
}

impl Server {
    /// Start on `step` and return once it has answered the check question.
    pub async fn start(files: &Files, step: &Step) -> Result<Self, LoadError> {
        let other = |message: String| LoadError {
            message,
            kind: LoadErrorKind::Other,
        };
        let port = free_port().map_err(|e| other(format!("no free port: {e}")))?;
        let key = uuid::Uuid::new_v4().simple().to_string();
        let mut child = command(&files.server)
            .args(arguments(files, step, port))
            .envs(environment(step.mode).iter().copied())
            // In the environment, since a command line is there for any
            // program to read.
            .env("LLAMA_API_KEY", &key)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| other(format!("could not start llama-server: {e}")))?;
        #[cfg(windows)]
        let job = match crate::memory_guard::contain_child(&child, PROCESS_CEILING_BYTES) {
            Ok(job) => Some(job),
            Err(e) => {
                tracing::warn!("llama-server runs without a job of its own: {e}");
                None
            }
        };
        let log: Arc<Mutex<VecDeque<String>>> = Arc::default();
        // Read to the end, or a full pipe would stop the process.
        if let Some(out) = child.stdout.take() {
            tokio::spawn(keep_log(out, log.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(keep_log(err, log.clone()));
        }
        let mut server = Self {
            child,
            base: format!("http://127.0.0.1:{port}"),
            key,
            // Never through the user's proxy.
            client: reqwest::Client::builder()
                .no_proxy()
                .build()
                .map_err(|e| other(e.to_string()))?,
            log,
            #[cfg(windows)]
            _job: job,
        };
        server.wait_ready().await?;
        server.check(step.mode != Mode::Cpu).await?;
        Ok(server)
    }

    async fn wait_ready(&mut self) -> Result<(), LoadError> {
        let started = Instant::now();
        let url = format!("{}/health", self.base);
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                // Let the readers take in its last words.
                tokio::time::sleep(Duration::from_millis(100)).await;
                let log = self.log_tail(LOG_LINES);
                let kind = if out_of_memory(&log) {
                    LoadErrorKind::Memory
                } else {
                    LoadErrorKind::Other
                };
                let message = format!("llama-server ended ({status}): {}", self.log_tail(4));
                return Err(LoadError { message, kind });
            }
            let ready = self
                .client
                .get(&url)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            if ready {
                return Ok(());
            }
            if started.elapsed() > LOAD_LIMIT {
                return Err(LoadError {
                    message: format!("the model did not load in {}s", LOAD_LIMIT.as_secs()),
                    kind: LoadErrorKind::Other,
                });
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// A question with one right answer. Some drivers load the model and then
    /// compute nonsense, which constrained output would dress up as JSON.
    /// The sentence after the answer is there to time.
    async fn check(&mut self, timed: bool) -> Result<(), LoadError> {
        let schema = json!({
            "type": "object",
            "properties": {
                "city": {"type": "string", "maxLength": 40},
                "about": {"type": "string", "maxLength": 160}
            },
            "required": ["city", "about"],
            "additionalProperties": false
        });
        let ask = "What is the capital of France? Reply with JSON: its name in `city`, one \
                   sentence about it in `about`.";
        match self.ask(ask, &schema, 80, CHECK_LIMIT).await {
            Ok(r) if timed && r.tokens_per_second < MIN_GPU_SPEED => Err(LoadError {
                message: format!("too slow: {:.1} tokens a second", r.tokens_per_second),
                kind: LoadErrorKind::TooSlow,
            }),
            Ok(r) if r.text.to_lowercase().contains("paris") => Ok(()),
            Ok(r) => Err(LoadError {
                message: format!("wrong answer to the check question: {:.80}", r.text),
                kind: LoadErrorKind::WrongAnswer,
            }),
            Err(e) => {
                let kind = if out_of_memory(&self.log_tail(LOG_LINES)) {
                    LoadErrorKind::Memory
                } else {
                    LoadErrorKind::Other
                };
                Err(LoadError {
                    message: format!("no answer to the check question: {e:?}"),
                    kind,
                })
            }
        }
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    #[cfg(test)]
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Answer `prompt` as JSON matching `schema`, within `limit`. Dropping the
    /// future closes the connection, which stops the generation.
    pub async fn complete(
        &mut self,
        prompt: &str,
        schema: &Value,
        limit: Duration,
    ) -> Result<Reply, Fail> {
        // Counted first: a prompt the window cannot hold with its reply would
        // be read in full before failing, or answered with half a reply.
        let counted = self
            .post("/tokenize", &json!({"content": prompt}), limit)
            .await?;
        let tokens = counted["tokens"].as_array().map_or(0, Vec::len);
        if tokens as i32 + LOCAL_REPLY_TOKENS > LOCAL_WINDOW_TOKENS {
            return Err(Fail::Refused(format!(
                "prompt of {tokens} tokens does not fit the local model's {LOCAL_WINDOW_TOKENS}-token window"
            )));
        }
        self.ask(prompt, schema, LOCAL_REPLY_TOKENS, limit).await
    }

    async fn ask(
        &mut self,
        prompt: &str,
        schema: &Value,
        max_tokens: i32,
        limit: Duration,
    ) -> Result<Reply, Fail> {
        let body = json!({
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": max_tokens,
            "temperature": 0,
            "cache_prompt": false,
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "reply", "schema": schema, "strict": true}
            }
        });
        let v = self.post("/v1/chat/completions", &body, limit).await?;
        let Some(text) = v["choices"][0]["message"]["content"].as_str() else {
            return Err(Fail::Broken("a reply without content".into()));
        };
        let timing = &v["timings"];
        Ok(Reply {
            text: text.to_string(),
            prompt_tokens: timing["prompt_n"].as_u64().unwrap_or(0),
            reply_tokens: timing["predicted_n"].as_u64().unwrap_or(0),
            tokens_per_second: timing["predicted_per_second"].as_f64().unwrap_or(0.0),
        })
    }

    async fn post(&mut self, path: &str, body: &Value, limit: Duration) -> Result<Value, Fail> {
        let sent = self
            .client
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.key)
            .timeout(limit)
            .json(body)
            .send()
            .await;
        let failed = |e: reqwest::Error| {
            if e.is_timeout() {
                Fail::TooSlow
            } else {
                Fail::Broken(e.without_url().to_string())
            }
        };
        let response = match sent {
            Ok(r) => r,
            Err(e) => return Err(self.explain(failed(e))),
        };
        let status = response.status();
        let bytes = match response.bytes().await {
            Ok(b) => b,
            Err(e) => return Err(self.explain(failed(e))),
        };
        if status.is_success() {
            return serde_json::from_slice(&bytes)
                .map_err(|e| Fail::Broken(format!("unreadable reply: {e}")));
        }
        let said: String = String::from_utf8_lossy(&bytes).chars().take(300).collect();
        Err(if status.is_client_error() {
            Fail::Refused(format!(
                "llama-server refused the request ({status}): {said}"
            ))
        } else {
            self.explain(Fail::Broken(format!(
                "llama-server failed ({status}): {said}"
            )))
        })
    }

    /// Add the process's last lines to a breakage.
    fn explain(&self, fail: Fail) -> Fail {
        match fail {
            Fail::Broken(e) => Fail::Broken(format!("{e}; {}", self.log_tail(3))),
            other => other,
        }
    }

    fn log_tail(&self, lines: usize) -> String {
        let Ok(log) = self.log.lock() else {
            return String::new();
        };
        let from = log.len().saturating_sub(lines);
        log.iter()
            .skip(from)
            .cloned()
            .collect::<Vec<_>>()
            .join(" / ")
    }
}

/// A loopback port nothing is using. Another program could take it before the
/// server does; that load then fails and is tried again later.
fn free_port() -> std::io::Result<u16> {
    std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()
        .map(|a| a.port())
}

async fn keep_log(pipe: impl AsyncRead + Unpin, log: Arc<Mutex<VecDeque<String>>>) {
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();
    // By bytes: a line that is not UTF-8 must not end the reading.
    while matches!(reader.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
        let text = String::from_utf8_lossy(&line);
        let text: String = text.trim_end().chars().take(300).collect();
        line.clear();
        if text.is_empty() {
            continue;
        }
        if let Ok(mut log) = log.lock() {
            if log.len() == LOG_LINES {
                log.pop_front();
            }
            log.push_back(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> Files {
        Files {
            server: "llama-server.exe".into(),
            model: "m.gguf".into(),
            draft: Some("d.gguf".into()),
        }
    }

    fn step(mode: Mode) -> Step {
        let device = (mode != Mode::Cpu).then(|| Device {
            id: "Vulkan1".into(),
            name: "Card".into(),
            integrated: false,
            total_mib: 4000,
            free_mib: 4000,
        });
        Step { mode, device }
    }

    #[test]
    fn only_the_drafter_step_loads_the_drafter() {
        let has = |mode, arg: &str| arguments(&files(), &step(mode), 1).iter().any(|a| a == arg);
        assert!(has(Mode::GpuDraft, "d.gguf"));
        for mode in [Mode::Gpu, Mode::GpuBasic, Mode::Cpu] {
            assert!(!has(mode, "d.gguf"), "{mode:?}");
        }
        assert!(has(Mode::Gpu, "Vulkan1"));
        assert!(has(Mode::Cpu, "none"));
    }

    /// The server listens on this computer only, and its key is not on the
    /// command line.
    #[test]
    fn it_listens_on_loopback() {
        let args = arguments(&files(), &step(Mode::Gpu), 1234);
        let host = args.iter().position(|a| a == "--host").unwrap();
        assert_eq!(args[host + 1], "127.0.0.1");
        assert!(!args.iter().any(|a| a.contains("api-key")));
    }

    #[test]
    fn running_out_of_device_memory_is_recognised() {
        assert!(out_of_memory(
            "vk::Device::allocateMemory: ErrorOutOfDeviceMemory"
        ));
        assert!(!out_of_memory("vk::DeviceLostError"));
    }

    #[tokio::test]
    async fn a_missing_program_lists_no_devices_and_starts_nothing() {
        let mut files = files();
        files.server = "no-such-llama-server".into();
        assert!(list_devices(&files.server).await.is_empty());
        let e = Server::start(&files, &step(Mode::Cpu)).await.err().unwrap();
        assert_eq!(e.kind, LoadErrorKind::Other);
    }
}

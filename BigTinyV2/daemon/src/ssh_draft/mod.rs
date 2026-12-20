//! Working on a remote server over SSH from a chat: the in-process MCP server
//! a `/ssh` chat's model works through.
//!
//! The client (Kitty's `/ssh`) marks the chat by setting [`META_SSH_DRAFT`]
//! in its metadata (`PATCH /api/chat/{id}/config`) with the host it works on,
//! and hands the model a brief. The engine never connects to anything: every
//! command runs in the client, which owns the SSH keys, the host list and
//! the sudo password prompt. The three tools are how the model asks:
//!
//! - `ssh_inspect` runs one command on the host to look around. It pauses for
//!   approval like any tool (it is in `hitl::manager::ALWAYS_ASK_TOOLS` so it
//!   always pauses, whatever an app's policy says), and the client answers it
//!   itself when the command only reads, after running it.
//! - `propose_ssh_plan` puts a plan to the user: approve, revise or reject.
//! - `run_ssh_script` asks to upload a script (and the files it installs) and
//!   run it, as the login user or as root. The user approves it on a card;
//!   the client runs it, streams its output, and records the result.
//!
//! The client runs the command *before* it answers `allow`, and records what
//! happened under [`result_key`] in the chat's metadata: a top-level key per
//! call, named from a hash of what the call asked to run, so parallel calls
//! never overwrite one another's results. The tool, once allowed, takes its
//! result from there and removes it.
//!
//! Like `schedule`, the connection is daemon-lifetime and shared, so the
//! calling session is injected into each call by `agent::loop_`
//! ([`SSH_TOOLS`]), and the tools are withheld from every chat the client has
//! not marked (`agent::loop_::withhold_ssh_tools`).

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::storage::sessions;

/// The session-metadata key that makes a chat a `/ssh` chat. Its value names
/// the host: `{"host": "<ssh alias>", ...}`.
pub const META_SSH_DRAFT: &str = "ssh_draft";

pub const INSPECT_TOOL: &str = "ssh_inspect";
pub const PLAN_TOOL: &str = "propose_ssh_plan";
pub const RUN_TOOL: &str = "run_ssh_script";

/// Every tool this server owns. All of them need the calling session
/// injected.
pub const SSH_TOOLS: [&str; 3] = [INSPECT_TOOL, PLAN_TOOL, RUN_TOOL];

/// Where the client records what running `what` did, for the tool to report:
/// `ssh_result:` and the first 16 hex digits of `what`'s SHA-256. `what` is
/// the inspect call's `command`, or the run call's `script`.
pub fn result_key(what: &str) -> String {
    let digest = Sha256::digest(what.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("ssh_result:{hex}")
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InspectRequest {
    /// One shell command to run on the server, as the login user, to look at
    /// how it is set up: `cat /etc/nginx/nginx.conf`, `docker ps -a`,
    /// `systemctl status nginx --no-pager`, `apt list --installed 2>/dev/null
    /// | grep nginx`. Read only: change nothing with it.
    pub command: String,
    /// Host-injected, never model-supplied.
    #[serde(default)]
    #[schemars(skip)]
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlanRequest {
    /// One sentence: what the change achieves.
    pub goal: String,
    /// What you found on the server that the plan rests on (markdown).
    #[serde(default)]
    pub findings: Option<String>,
    /// The steps, in order, each one sentence.
    pub steps: Vec<String>,
    /// What the change touches: files, packages, containers, services, ports.
    #[serde(default)]
    pub changes: Vec<String>,
    /// How the scripts will check that it worked.
    #[serde(default)]
    pub verify: Option<String>,
    /// How to undo it if it goes wrong.
    #[serde(default)]
    pub rollback: Option<String>,
    /// Whether any step needs root (sudo).
    #[serde(default)]
    pub needs_root: bool,
    /// Host-injected, never model-supplied.
    #[serde(default)]
    #[schemars(skip)]
    pub session_id: Option<String>,
}

/// A file the script uses, uploaded next to it.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScriptFile {
    /// A plain file name (no folders): the script finds it in its own
    /// working directory, e.g. `nginx.conf`.
    pub name: String,
    /// The file's whole text.
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunRequest {
    /// One sentence: what this script does.
    pub purpose: String,
    /// The whole bash script. It runs from a fresh temporary folder that
    /// holds it and its `files`, which is removed afterwards.
    pub script: String,
    /// Other files the script installs or reads (config files, compose
    /// files), uploaded next to it.
    #[serde(default)]
    pub files: Vec<ScriptFile>,
    /// Run the whole script as root (through sudo). Leave false when nothing
    /// in it needs root.
    #[serde(default)]
    pub as_root: bool,
    /// Host-injected, never model-supplied.
    #[serde(default)]
    #[schemars(skip)]
    pub session_id: Option<String>,
}

#[derive(Clone)]
pub struct SshDraftServer {
    pool: SqlitePool,
    tool_router: ToolRouter<Self>,
}

fn refuse(message: impl Into<String>) -> String {
    json!({"ok": false, "error": message.into()}).to_string()
}

const NOT_SSH: &str = "this chat is not working on a server (start it with /ssh)";

/// The chat's marker, if the client made it a `/ssh` chat.
pub fn draft_from_metadata(metadata: &Value) -> Option<&Value> {
    metadata.get(META_SSH_DRAFT).filter(|v| !v.is_null())
}

async fn metadata_of(pool: &SqlitePool, session_id: &str) -> Option<Value> {
    let meta = sessions::get_session_metadata(pool, session_id)
        .await
        .ok()
        .flatten()?;
    serde_json::from_str(&meta).ok()
}

/// The result the client recorded for `what`, removed so it is reported once.
async fn take_result(pool: &SqlitePool, session_id: &str, key: &str) -> Option<Value> {
    let meta = metadata_of(pool, session_id).await?;
    let result = meta.get(key).filter(|v| !v.is_null()).cloned()?;
    let key = key.to_string();
    if let Err(e) = sessions::update_metadata_with(pool, session_id, move |mut meta| {
        if let Some(obj) = meta.as_object_mut() {
            obj.remove(&key);
        }
        meta
    })
    .await
    {
        tracing::warn!("ssh: could not clear a reported result on {session_id}: {e}");
    }
    Some(result)
}

fn not_run() -> String {
    refuse(
        "Kitty recorded no result for this call, so it may not have run. Check the server \
         before trying again.",
    )
}

impl SshDraftServer {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            tool_router: Self::core_tool_router(),
        }
    }

    pub async fn serve_in_process<S>(self, stream: S) -> Result<(), String>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
    {
        let server = self.serve(stream).await.map_err(|e| e.to_string())?;
        server
            .waiting()
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// The marker of a `/ssh` chat, or why the call is refused.
    async fn marker(&self, session_id: Option<&str>) -> Result<(String, Value), String> {
        let Some(session_id) = session_id.filter(|s| !s.is_empty()) else {
            return Err(refuse(NOT_SSH));
        };
        let meta = metadata_of(&self.pool, session_id)
            .await
            .unwrap_or(Value::Null);
        match draft_from_metadata(&meta) {
            Some(draft) => Ok((session_id.to_string(), draft.clone())),
            None => Err(refuse(NOT_SSH)),
        }
    }

    async fn reported(&self, session_id: &str, what: &str) -> String {
        match take_result(&self.pool, session_id, &result_key(what)).await {
            Some(result) => result.to_string(),
            None => not_run(),
        }
    }
}

#[tool_router(router = core_tool_router)]
impl SshDraftServer {
    #[tool(
        name = "ssh_inspect",
        description = "Use for: looking at the server this chat works on before proposing a \
change: one read-only shell command as the login user (files, packages, containers, services, \
logs), with its output.\n\
Not for: changing anything: changes go in a script through run_ssh_script, after the user \
approved a plan.\n\
How: pass one `command`; anything that is not read-only asks the user first."
    )]
    pub async fn ssh_inspect(&self, Parameters(req): Parameters<InspectRequest>) -> String {
        match self.marker(req.session_id.as_deref()).await {
            Ok((session_id, _)) => self.reported(&session_id, &req.command).await,
            Err(refusal) => refusal,
        }
    }

    #[tool(
        name = "propose_ssh_plan",
        description = "Use for: putting a plan for changing the server to the user, once you \
have looked around with ssh_inspect.\n\
Not for: scripts: write none before the plan is approved.\n\
How: give the `goal`, your `findings`, the `steps` and the `changes` it makes. The user approves \
it, asks for revisions (you get their words back: revise and call again), or rejects it."
    )]
    pub async fn propose_ssh_plan(&self, Parameters(req): Parameters<PlanRequest>) -> String {
        if let Err(refusal) = self.marker(req.session_id.as_deref()).await {
            return refusal;
        }
        json!({
            "ok": true,
            "note": "The user approved the plan. Carry it out now: call run_ssh_script with \
                     each script in turn, and read each result before the next. If a script \
                     fails, find out why with ssh_inspect and run a corrected script."
        })
        .to_string()
    }

    #[tool(
        name = "run_ssh_script",
        description = "Use for: running a bash script (and any files it installs) on the server, \
as the login user or as root, once the user approved a plan.\n\
Not for: looking around (ssh_inspect), or before a plan is approved (propose_ssh_plan).\n\
How: one script per call; check its result before the next. The user sees the script and \
approves, revises or rejects it; Kitty then runs it and you get its exit code and output."
    )]
    pub async fn run_ssh_script(&self, Parameters(req): Parameters<RunRequest>) -> String {
        match self.marker(req.session_id.as_deref()).await {
            Ok((session_id, _)) => self.reported(&session_id, &req.script).await,
            Err(refusal) => refusal,
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for SshDraftServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            instructions: Some(
                "Inspect a server, propose a plan, and run approved scripts on it.".to_string(),
            ),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        crate::storage::apps::register_app(&pool, "kitty", "Kitty", "k1")
            .await
            .unwrap();
        for id in ["s", "plain"] {
            sessions::create_session_for_app(&pool, id, id, "kitty")
                .await
                .unwrap();
        }
        pool
    }

    async fn set(pool: &SqlitePool, id: &str, key: &str, value: Value) {
        let key = key.to_string();
        sessions::update_metadata_with(pool, id, move |mut meta| {
            if !meta.is_object() {
                meta = json!({});
            }
            meta[&key] = value;
            meta
        })
        .await
        .unwrap();
    }

    fn inspect(session: Option<&str>, command: &str) -> Parameters<InspectRequest> {
        Parameters(InspectRequest {
            command: command.into(),
            session_id: session.map(str::to_string),
        })
    }

    #[test]
    fn the_result_key_is_stable_and_short() {
        let k = result_key("docker ps");
        assert!(k.starts_with("ssh_result:"));
        assert_eq!(k.len(), "ssh_result:".len() + 16);
        assert_eq!(k, result_key("docker ps"));
        assert_ne!(k, result_key("docker ps -a"));
    }

    #[tokio::test]
    async fn only_a_marked_chat_may_use_the_tools() {
        let server = SshDraftServer::new(pool().await);
        let out = server.ssh_inspect(inspect(Some("plain"), "ls")).await;
        assert!(out.contains("/ssh"), "{out}");
        let out = server.ssh_inspect(inspect(None, "ls")).await;
        assert!(out.contains("/ssh"), "{out}");
    }

    #[tokio::test]
    async fn a_recorded_result_is_reported_once() {
        let pool = pool().await;
        set(&pool, "s", META_SSH_DRAFT, json!({"host": "prod"})).await;
        set(
            &pool,
            "s",
            &result_key("docker ps"),
            json!({"exit_code": 0, "output": "CONTAINER ID"}),
        )
        .await;
        let server = SshDraftServer::new(pool.clone());
        let out = server.ssh_inspect(inspect(Some("s"), "docker ps")).await;
        assert!(out.contains("CONTAINER ID"), "{out}");
        let again = server.ssh_inspect(inspect(Some("s"), "docker ps")).await;
        assert!(again.contains("no result"), "{again}");
    }

    #[tokio::test]
    async fn an_approved_plan_says_to_carry_it_out() {
        let pool = pool().await;
        set(&pool, "s", META_SSH_DRAFT, json!({"host": "prod"})).await;
        let server = SshDraftServer::new(pool);
        let out = server
            .propose_ssh_plan(Parameters(PlanRequest {
                goal: "Serve the app over HTTPS".into(),
                findings: None,
                steps: vec!["Install nginx".into()],
                changes: vec![],
                verify: None,
                rollback: None,
                needs_root: true,
                session_id: Some("s".into()),
            }))
            .await;
        assert!(out.contains("run_ssh_script"), "{out}");
    }

    #[tokio::test]
    async fn a_script_run_reports_what_the_client_recorded() {
        let pool = pool().await;
        set(&pool, "s", META_SSH_DRAFT, json!({"host": "prod"})).await;
        let script = "#!/bin/bash\nset -euo pipefail\necho hi\n";
        set(
            &pool,
            "s",
            &result_key(script),
            json!({"exit_code": 1, "output": "boom"}),
        )
        .await;
        let server = SshDraftServer::new(pool);
        let out = server
            .run_ssh_script(Parameters(RunRequest {
                purpose: "p".into(),
                script: script.into(),
                files: vec![],
                as_root: false,
                session_id: Some("s".into()),
            }))
            .await;
        assert!(out.contains("boom"), "{out}");
    }
}

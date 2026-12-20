//! Drafting a scheduled task in chat: the in-process MCP server a
//! scheduling chat's model proposes a task through.
//!
//! The client (Kitty's `/schedule`) marks the chat by setting
//! [`META_SCHEDULE_DRAFT`] in its metadata (`PATCH /api/chat/{id}/config`),
//! and hands the model the date, the time and the folders it may name. The
//! model puts its plan to the user through `propose_schedule`, an always-ask
//! tool (`hitl::manager::ALWAYS_ASK_TOOLS`), so the user approves, revises or
//! rejects it. Creating the schedule is the client's: it owns the timing
//! rules, the folder and the model the task runs on, and it creates it with
//! `POST /api/schedules` like any other. Before it answers `allow` it records
//! what it saved under the marker's `saved` key, which is what the tool
//! reports back once it runs.
//!
//! The same chat can change a task that exists: the client lists the app's
//! tasks in its brief, and the model proposes an edit, a pause, a resume or
//! a deletion through `propose_schedule_change`, also always-ask. The client
//! applies it and records what it did under the marker's `changed` key,
//! which the tool takes (reads and removes) when it runs.
//!
//! Like `tidy`, the connection is daemon-lifetime and shared, so the calling
//! session is injected into each call by `agent::loop_` ([`SCHEDULE_TOOLS`]),
//! and the tool is withheld from every chat the client has not marked
//! (`agent::loop_::withhold_schedule_tools`).

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::storage::sessions;

/// The session-metadata key that makes a chat a scheduling chat.
pub const META_SCHEDULE_DRAFT: &str = "schedule_draft";

pub const PROPOSE_TOOL: &str = "propose_schedule";

pub const CHANGE_TOOL: &str = "propose_schedule_change";

/// Every tool this server owns. They need the calling session injected.
pub const SCHEDULE_TOOLS: [&str; 2] = [PROPOSE_TOOL, CHANGE_TOOL];

/// How often a repeating task runs: a calendar rule (`cron`), or a fixed
/// interval (`every` and `unit`).
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct Repeat {
    /// A calendar rule, as a 5-field crontab in local time: `minute hour
    /// day-of-month month weekday`. `0 9 * * 1-5` is weekdays at 09:00,
    /// `30 8 1 * *` the 1st of each month at 08:30, `0 17 * * 5L` the last
    /// Friday of each month at 17:00. Use it for anything daily, weekly or
    /// monthly.
    #[serde(default)]
    pub cron: Option<String>,
    /// For a fixed interval: how many units between runs.
    #[serde(default)]
    pub every: Option<u32>,
    /// For a fixed interval: `minutes`, `hours`, `days` or `weeks`.
    #[serde(default)]
    pub unit: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProposeRequest {
    /// A short name for the task, as a list shows it.
    pub name: String,
    /// The instructions each run is given, complete in themselves: the run
    /// starts in a fresh chat that has not seen this one. Name the folders
    /// and files to read and to write, and what to produce.
    pub instructions: String,
    /// When it (first) runs, in the user's local time: `YYYY-MM-DDTHH:MM`.
    /// Not needed with a calendar rule, which runs at its next match.
    #[serde(default)]
    pub first_run: Option<String>,
    /// How often it runs after that. Leave it out for a task that runs once.
    #[serde(default)]
    pub repeat: Option<Repeat>,
    /// The folder each run works in (absolute path), when the task is about
    /// one. Runs may read and write in it without asking.
    #[serde(default)]
    pub folder: Option<String>,
    /// One sentence on what the task does and when, for the user.
    #[serde(default)]
    pub summary: Option<String>,
    /// Host-injected, never model-supplied.
    #[serde(default)]
    #[schemars(skip)]
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ChangeRequest {
    /// The task's id, from the list of tasks in the instructions.
    pub task_id: String,
    /// `update`, `pause`, `resume` or `delete`.
    pub action: String,
    /// For `update`, only what changes: a new name.
    #[serde(default)]
    pub name: Option<String>,
    /// For `update`: the whole new instructions, complete in themselves.
    #[serde(default)]
    pub instructions: Option<String>,
    /// For `update`: a new (first) run time, local `YYYY-MM-DDTHH:MM`.
    #[serde(default)]
    pub first_run: Option<String>,
    /// For `update`: a new repeat; `{}` makes it run once.
    #[serde(default)]
    pub repeat: Option<Repeat>,
    /// For `update`: a new folder (absolute path).
    #[serde(default)]
    pub folder: Option<String>,
    /// One sentence on the change, for the user.
    #[serde(default)]
    pub summary: Option<String>,
    /// Host-injected, never model-supplied.
    #[serde(default)]
    #[schemars(skip)]
    pub session_id: Option<String>,
}

#[derive(Clone)]
pub struct ScheduleDraftServer {
    pool: SqlitePool,
    tool_router: ToolRouter<Self>,
}

fn refuse(message: impl Into<String>) -> String {
    json!({"ok": false, "error": message.into()}).to_string()
}

/// The chat's marker, if the client made it a scheduling chat.
pub fn draft_from_metadata(metadata: &Value) -> Option<&Value> {
    metadata.get(META_SCHEDULE_DRAFT).filter(|v| !v.is_null())
}

async fn draft_of(pool: &SqlitePool, session_id: &str) -> Option<Value> {
    let meta = sessions::get_session_metadata(pool, session_id)
        .await
        .ok()
        .flatten()?;
    let meta: Value = serde_json::from_str(&meta).ok()?;
    draft_from_metadata(&meta).cloned()
}

/// What the tool says once the user approved: what the client saved, or,
/// when it recorded nothing, that the plan was approved.
fn approved_note(draft: &Value) -> String {
    let Some(saved) = draft.get("saved").filter(|v| v.is_object()) else {
        return json!({
            "ok": true,
            "note": "The user approved the plan. Confirm in one sentence."
        })
        .to_string();
    };
    let field = |k: &str| saved.get(k).and_then(Value::as_str).unwrap_or("");
    let test_run = if saved.get("run_session_id").is_some_and(Value::is_string) {
        " A test run has also started now, in its own chat; say the user can follow it \
         there (Settings \u{2192} Scheduled tasks, Open chat)."
    } else {
        ""
    };
    json!({
        "ok": true,
        "saved": saved,
        "note": format!(
            "The user approved the plan and the task \u{201c}{}\u{201d} is saved: {}.{test_run} \
             Confirm it in one sentence and say it can be changed here with /schedule or in \
             Settings \u{2192} Scheduled tasks. Do not carry out the task now.",
            field("name"),
            field("when"),
        )
    })
    .to_string()
}

/// What the tool says once the user approved a change: what the client did
/// (taken from the marker), or that it was approved.
fn changed_note(changed: Option<Value>) -> String {
    match changed.filter(|v| v.is_object()) {
        Some(c) => json!({
            "ok": true,
            "changed": c,
            "note": "The user approved the change and Kitty made it. Confirm it in one sentence."
        })
        .to_string(),
        None => json!({
            "ok": true,
            "note": "The user approved the change. Confirm in one sentence."
        })
        .to_string(),
    }
}

/// Read and remove the marker's `changed` record.
async fn take_changed(pool: &SqlitePool, session_id: &str) -> Option<Value> {
    let mut taken = None;
    let slot = &mut taken;
    let _ = sessions::update_metadata_with(pool, session_id, |mut meta| {
        if let Some(draft) = meta.get_mut(META_SCHEDULE_DRAFT).and_then(Value::as_object_mut) {
            *slot = draft.remove("changed");
        }
        meta
    })
    .await;
    taken
}

impl ScheduleDraftServer {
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
}

#[tool_router(router = core_tool_router)]
impl ScheduleDraftServer {
    #[tool(
        name = "propose_schedule",
        description = "Use for: putting a new scheduled task to the user: what each run does, \
when it first runs and how often it repeats.\n\
Not for: carrying out the task yourself, or changing a task that already exists \
(propose_schedule_change).\n\
How: call it once the plan is ready. The user approves (Kitty then saves the task), asks for \
revisions (you get their words back: revise and call again), or rejects it."
    )]
    pub async fn propose_schedule(&self, Parameters(req): Parameters<ProposeRequest>) -> String {
        let Some(session_id) = req.session_id.as_deref().filter(|s| !s.is_empty()) else {
            return refuse("this chat is not scheduling a task");
        };
        match draft_of(&self.pool, session_id).await {
            Some(draft) => approved_note(&draft),
            None => refuse("this chat is not scheduling a task"),
        }
    }

    #[tool(
        name = "propose_schedule_change",
        description = "Use for: putting a change to one of the user's existing scheduled tasks \
to them: update, pause, resume or delete.\n\
Not for: a new task (propose_schedule).\n\
How: pass the task's `task_id` and `action`; for an update, give only what changes. The user \
approves (Kitty then makes the change), asks for revisions (revise and call again), or rejects \
it."
    )]
    pub async fn propose_schedule_change(&self, Parameters(req): Parameters<ChangeRequest>) -> String {
        let Some(session_id) = req.session_id.as_deref().filter(|s| !s.is_empty()) else {
            return refuse("this chat is not scheduling a task");
        };
        if draft_of(&self.pool, session_id).await.is_none() {
            return refuse("this chat is not scheduling a task");
        }
        changed_note(take_changed(&self.pool, session_id).await)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ScheduleDraftServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            instructions: Some("Propose a scheduled task for the user to approve.".to_string()),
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

    async fn mark(pool: &SqlitePool, id: &str, draft: Value) {
        sessions::update_metadata_with(pool, id, move |mut meta| {
            if !meta.is_object() {
                meta = json!({});
            }
            meta[META_SCHEDULE_DRAFT] = draft;
            meta
        })
        .await
        .unwrap();
    }

    fn propose(session: Option<&str>) -> Parameters<ProposeRequest> {
        Parameters(ProposeRequest {
            name: "Downloads triage".into(),
            instructions: "List what to delete.".into(),
            first_run: Some("2026-12-04T12:00".into()),
            repeat: Some(Repeat {
                every: Some(1),
                unit: Some("weeks".into()),
                cron: None,
            }),
            folder: None,
            summary: None,
            session_id: session.map(str::to_string),
        })
    }

    #[tokio::test]
    async fn only_a_marked_chat_may_propose() {
        let server = ScheduleDraftServer::new(pool().await);
        let out = server.propose_schedule(propose(Some("plain"))).await;
        assert!(out.contains("not scheduling"), "{out}");
        let out = server.propose_schedule(propose(None)).await;
        assert!(out.contains("not scheduling"), "{out}");
    }

    #[tokio::test]
    async fn an_approved_plan_reports_what_the_client_saved() {
        let pool = pool().await;
        mark(&pool, "s", json!({"started_at": "now"})).await;
        let server = ScheduleDraftServer::new(pool.clone());
        let out = server.propose_schedule(propose(Some("s"))).await;
        assert!(
            out.contains("\"ok\":true") && out.contains("approved"),
            "{out}"
        );

        mark(
            &pool,
            "s",
            json!({"saved": {"id": "x", "name": "Downloads triage",
                             "when": "Fridays at 12:00, from 4 Dec 2026"}}),
        )
        .await;
        let out = server.propose_schedule(propose(Some("s"))).await;
        assert!(
            out.contains("Downloads triage") && out.contains("Fridays"),
            "{out}"
        );
        assert!(out.contains("Do not carry out the task now"), "{out}");
    }

    #[tokio::test]
    async fn a_change_reports_what_the_client_did_once() {
        let pool = pool().await;
        let server = ScheduleDraftServer::new(pool.clone());
        let change = |session: &str| {
            Parameters(ChangeRequest {
                task_id: "t1".into(),
                action: "pause".into(),
                name: None,
                instructions: None,
                first_run: None,
                repeat: None,
                folder: None,
                summary: None,
                session_id: Some(session.into()),
            })
        };
        let out = server.propose_schedule_change(change("plain")).await;
        assert!(out.contains("not scheduling"), "{out}");

        mark(&pool, "s", json!({"changed": {"id": "t1", "did": "Paused"}})).await;
        let out = server.propose_schedule_change(change("s")).await;
        assert!(out.contains("Paused"), "{out}");
        let out = server.propose_schedule_change(change("s")).await;
        assert!(!out.contains("Paused"), "taken once: {out}");
    }

    #[test]
    fn a_repeat_may_be_a_calendar_rule_alone() {
        let r: Repeat = serde_json::from_value(json!({"cron": "0 9 * * 1-5"})).unwrap();
        assert_eq!(r.cron.as_deref(), Some("0 9 * * 1-5"));
        assert!(r.every.is_none());
        let p: ProposeRequest = serde_json::from_value(
            json!({"name": "n", "instructions": "i", "repeat": {"cron": "0 9 * * *"}}),
        )
        .unwrap();
        assert!(p.first_run.is_none());
    }
}

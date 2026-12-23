//! A chat's task plan: the steps a model wrote for itself, kept by the
//! engine so the model can follow them.
//!
//! A mid-sized model plans well and then loses the plan while it works: the
//! plan sits further and further back in a long turn, the newest tool output
//! wins its attention, and once the turn outgrows the window the engine's
//! in-turn shrink (`compaction::shrink_live_turn`) drops the oldest steps,
//! the plan first. So the plan is stored state, not conversation:
//!
//! - the model writes it once and marks steps done through one small tool,
//!   [`PLAN_TOOL`], whose every reply names the next step;
//! - the loop adds a one-line reminder (`[Plan 4/7: …]`) to a tool result
//!   only when the model seems to be drifting (several calls without
//!   progress, the first tool result after a new user message), never on
//!   every result ([`Drift`]);
//! - the shrink's note names the current step when it drops steps;
//! - compaction writes the task state from the plan instead of guessing it
//!   ([`Plan::task_state`]).
//!
//! The plan lives in the session's metadata under [`META_PLAN`]. A plan with
//! every step done, or one left untouched across [`IDLE_TURNS_TO_CLOSE`] user
//! messages, is closed, so an unrelated question is never nagged.
//!
//! Like `schedule_draft`, the server is in-process and daemon-lifetime, so
//! the calling session is injected into each call by `agent::loop_`. An app
//! opts in by registering an `in_process` row whose command is `plan`; the
//! tool needs no approval (`agent::loop_` skips the gate for it), since it
//! only writes this session's own plan.

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::storage::sessions;

/// The session-metadata key the plan is kept under.
pub const META_PLAN: &str = "task_plan";

pub const PLAN_TOOL: &str = "plan";

/// Every tool this server owns. They need the calling session injected.
pub const PLAN_TOOLS: [&str; 1] = [PLAN_TOOL];

/// Most steps a plan may have.
pub const MAX_STEPS: usize = 12;

/// Longest a step is kept, in characters.
pub const MAX_STEP_CHARS: usize = 120;

/// Longest a step's finding is kept, in characters.
pub const MAX_FINDING_CHARS: usize = 240;

/// User messages without progress after which an open plan is closed.
pub const IDLE_TURNS_TO_CLOSE: u32 = 2;

/// Tool calls without progress after which the loop reminds the model of
/// the current step.
pub const DRIFT_CALLS: u32 = 4;

/// On the first call made after the plan was finished.
pub const BEYOND_PLAN_NOTE: &str = "\n\n[note] Your plan is complete. If something is missing, \
     add a step for it (`plan`, action `revise`); otherwise answer.";

/// Longest the task state compaction writes from a plan, in characters.
const TASK_STATE_MAX_CHARS: usize = 1600;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub text: String,
    #[serde(default)]
    pub done: bool,
    /// What the model settled on this step, in a line, given back with every
    /// later step so it is not worked out again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Dropped by the model, finished, or left idle.
    #[serde(default)]
    pub closed: bool,
    /// User messages since the last progress.
    #[serde(default)]
    pub idle_turns: u32,
    /// Whether the plan changed during the current user message's turns.
    #[serde(default)]
    pub progressed: bool,
    /// The user message whose turns the counters above describe.
    #[serde(default)]
    pub user_rowid: Option<i64>,
}

fn clean_step(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // Only strip explicit list markers (`1. `, `2) `, `- `), never digits
    // belonging to the step itself (`2026 budget`, `3D export`, `2FA setup`).
    let trimmed = strip_list_prefix(&one_line).trim();
    let base = if trimmed.is_empty() {
        one_line.trim()
    } else {
        trimmed
    };
    if base.chars().count() <= MAX_STEP_CHARS {
        base.to_string()
    } else {
        let mut s: String = base.chars().take(MAX_STEP_CHARS - 1).collect();
        s.push('\u{2026}');
        s
    }
}

fn clean_finding(text: &str) -> Option<String> {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.is_empty() {
        return None;
    }
    if one_line.chars().count() <= MAX_FINDING_CHARS {
        return Some(one_line);
    }
    let mut s: String = one_line.chars().take(MAX_FINDING_CHARS - 1).collect();
    s.push('\u{2026}');
    Some(s)
}

fn strip_list_prefix(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
        return rest;
    }
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &s[digits..];
        if let Some(after) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return after;
        }
    }
    s
}

fn clean_steps(steps: &[String]) -> Vec<Step> {
    steps
        .iter()
        .map(|s| clean_step(s))
        .filter(|s| !s.is_empty())
        .take(MAX_STEPS)
        .map(|text| Step {
            text,
            done: false,
            finding: None,
        })
        .collect()
}

impl Plan {
    /// The first step not done, as (index, step).
    pub fn current(&self) -> Option<(usize, &Step)> {
        self.steps.iter().enumerate().find(|(_, s)| !s.done)
    }

    pub fn done_count(&self) -> usize {
        self.steps.iter().filter(|s| s.done).count()
    }

    /// Open: not closed, and a step is left.
    pub fn is_open(&self) -> bool {
        !self.closed && self.current().is_some()
    }

    /// Every step done (not dropped or left idle).
    pub fn is_finished(&self) -> bool {
        !self.steps.is_empty() && self.steps.iter().all(|s| s.done)
    }

    /// `[Plan 4/7: draft the summary]`, the reminder a tool result carries.
    pub fn footer(&self) -> Option<String> {
        if !self.is_open() {
            return None;
        }
        let (i, step) = self.current()?;
        Some(format!(
            "\n\n[Plan {}/{}: {}]",
            i + 1,
            self.steps.len(),
            step.text
        ))
    }

    /// `You are on step 4 of 7: draft the summary.`, for the shrink's note.
    pub fn position(&self) -> Option<String> {
        if !self.is_open() {
            return None;
        }
        let (i, step) = self.current()?;
        Some(format!(
            "You are on step {} of {} of your plan: {}.{}",
            i + 1,
            self.steps.len(),
            step.text.trim_end_matches('.'),
            self.findings().map(|f| format!(" {f}")).unwrap_or_default()
        ))
    }

    /// `Settled so far: 1. two sources disagree; 3. the date is wrong.`
    fn findings(&self) -> Option<String> {
        let found: Vec<String> = self
            .steps
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                let f = s.finding.as_deref()?.trim_end_matches('.');
                Some(format!("{}. {f}", i + 1))
            })
            .collect();
        (!found.is_empty()).then(|| format!("Settled so far: {}.", found.join("; ")))
    }

    /// The task state compaction writes while a plan exists: what is done,
    /// what is under way and what is left, from the plan itself.
    pub fn task_state(&self) -> Option<String> {
        if self.steps.is_empty() {
            return None;
        }
        let total = self.steps.len();
        let mut out = match (self.is_open(), self.current()) {
            (true, Some((i, s))) => format!(
                "Following a {total}-step plan; now on step {}: {}.",
                i + 1,
                s.text.trim_end_matches('.')
            ),
            _ if self.done_count() == total => format!("Finished a {total}-step plan."),
            _ => format!(
                "A {total}-step plan was set aside with {} steps done.",
                self.done_count()
            ),
        };
        let done: Vec<String> = self
            .steps
            .iter()
            .enumerate()
            .filter(|(_, s)| s.done)
            .map(|(i, s)| format!("{}. {}", i + 1, s.text))
            .collect();
        let left: Vec<String> = self
            .steps
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.done)
            .map(|(i, s)| format!("{}. {}", i + 1, s.text))
            .collect();
        if !done.is_empty() {
            out.push_str(&format!(" Done: {}.", done.join("; ")));
        }
        if !left.is_empty() && !self.closed {
            out.push_str(&format!(" Left: {}.", left.join("; ")));
        }
        if let Some(f) = self.findings() {
            out.push_str(&format!(" {f}"));
        }
        if out.chars().count() > TASK_STATE_MAX_CHARS {
            out = out.chars().take(TASK_STATE_MAX_CHARS - 1).collect();
            out.push('\u{2026}');
        }
        Some(out)
    }

    fn next_line(&self) -> String {
        match self.current() {
            Some((i, s)) => format!(
                "Next: step {} of {}: {}.",
                i + 1,
                self.steps.len(),
                s.text.trim_end_matches('.')
            ),
            None => "Every step is done.".to_string(),
        }
    }
}

/// Actions supported by the `plan` tool (constrains JSON Schema to an enum
/// for grammar-constrained local 20-90B models and hosted providers alike).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PlanAction {
    Set,
    Done,
    Revise,
    Drop,
}

impl PlanAction {
    fn as_str(self) -> &'static str {
        match self {
            PlanAction::Set => "set",
            PlanAction::Done => "done",
            PlanAction::Revise => "revise",
            PlanAction::Drop => "drop",
        }
    }
}

/// What the model asked the tool to do.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlanRequest {
    /// `set` (write the plan), `done` (mark a step finished), `revise`
    /// (replace the steps not yet done) or `drop` (abandon the plan).
    pub action: PlanAction,
    /// For `set` and `revise`: the steps, in order, each a short instruction
    /// to yourself. At most 12.
    #[serde(default)]
    pub steps: Option<Vec<String>>,
    /// For `done`: which step (1-based). Leave it out to mark the current
    /// step done.
    #[serde(default)]
    pub step: Option<u32>,
    /// For `done`, optional: what the step settled, in one line. It comes back
    /// with the later steps.
    #[serde(default)]
    pub finding: Option<String>,
    /// Host-injected, never model-supplied.
    #[serde(default)]
    #[schemars(skip)]
    pub session_id: Option<String>,
}

/// The session's plan, if it has one (open or not).
pub fn from_metadata(metadata: &Value) -> Option<Plan> {
    metadata
        .get(META_PLAN)
        .filter(|v| v.is_object())
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

/// Read the session's plan.
pub async fn load(pool: &SqlitePool, session_id: &str) -> Option<Plan> {
    let meta = sessions::get_session_metadata(pool, session_id)
        .await
        .ok()
        .flatten()?;
    let meta: Value = serde_json::from_str(&meta).ok()?;
    from_metadata(&meta)
}

/// Change the session's plan in one metadata write; returns what `change`
/// returned and the plan as stored.
async fn update<R>(
    pool: &SqlitePool,
    session_id: &str,
    change: impl FnOnce(&mut Option<Plan>) -> R,
) -> Result<(R, Option<Plan>), String> {
    let mut out = None;
    let slot = &mut out;
    sessions::update_metadata_with(pool, session_id, move |mut meta| {
        if !meta.is_object() {
            meta = json!({});
        }
        let mut plan = from_metadata(&meta);
        let r = change(&mut plan);
        match &plan {
            Some(p) => meta[META_PLAN] = serde_json::to_value(p).unwrap_or(Value::Null),
            None => {
                if let Some(obj) = meta.as_object_mut() {
                    obj.remove(META_PLAN);
                }
            }
        }
        *slot = Some((r, plan));
        meta
    })
    .await
    .map_err(|e| e.to_string())?;
    out.ok_or_else(|| "the plan could not be saved".to_string())
}

/// The newest user message in the session.
async fn last_user_rowid(pool: &SqlitePool, session_id: &str) -> Option<i64> {
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MAX(rowid) FROM messages WHERE session_id = ? AND role = 'user'",
    )
    .bind(session_id)
    .fetch_one(pool)
    .await
    .ok()
    .flatten()
}

/// Called as a turn starts. On a new user message, counts the previous one
/// as idle when the plan made no progress during it, and closes a plan idle
/// for [`IDLE_TURNS_TO_CLOSE`] messages. Returns the plan when it is open.
pub async fn begin_turn(pool: &SqlitePool, session_id: &str) -> Option<Plan> {
    let plan = load(pool, session_id).await?;
    if !plan.is_open() {
        return None;
    }
    let user = last_user_rowid(pool, session_id).await;
    if plan.user_rowid == user {
        return Some(plan);
    }
    let (_, stored) = update(pool, session_id, |p| {
        if let Some(p) = p.as_mut() {
            if p.user_rowid.is_some() {
                p.idle_turns = if p.progressed { 0 } else { p.idle_turns + 1 };
            }
            p.progressed = false;
            p.user_rowid = user;
            if p.idle_turns >= IDLE_TURNS_TO_CLOSE {
                p.closed = true;
            }
        }
    })
    .await
    .ok()?;
    stored.filter(Plan::is_open)
}

/// Apply one tool call to the stored plan and say what the model should do
/// next.
pub async fn apply(pool: &SqlitePool, session_id: &str, req: &PlanRequest) -> String {
    let action = req.action.as_str();
    let steps = req.steps.as_deref().map(clean_steps).unwrap_or_default();
    let step = req.step;
    let finding = req.finding.as_deref().and_then(clean_finding);
    let user = last_user_rowid(pool, session_id).await;
    let result = update(pool, session_id, |slot| -> Result<String, String> {
        match action {
            "set" => {
                if steps.is_empty() {
                    return Err("give the plan's steps in `steps`".into());
                }
                let plan = Plan {
                    steps,
                    closed: false,
                    idle_turns: 0,
                    progressed: true,
                    user_rowid: user,
                };
                let reply = format!(
                    "Plan saved: {} steps. Start with step 1: {}.",
                    plan.steps.len(),
                    plan.steps[0].text.trim_end_matches('.')
                );
                *slot = Some(plan);
                Ok(reply)
            }
            "done" => {
                let plan = slot
                    .as_mut()
                    .filter(|p| !p.closed)
                    .ok_or("no plan is open; write one with action `set` first")?;
                let idx = match step {
                    Some(n) if n >= 1 && (n as usize) <= plan.steps.len() => n as usize - 1,
                    Some(n) => return Err(format!("the plan has no step {n}")),
                    None => plan
                        .current()
                        .map(|(i, _)| i)
                        .ok_or("every step is already done")?,
                };
                plan.steps[idx].done = true;
                if finding.is_some() {
                    plan.steps[idx].finding = finding;
                }
                let settled = plan.findings().map(|f| format!("{f} ")).unwrap_or_default();
                plan.progressed = true;
                plan.idle_turns = 0;
                plan.user_rowid = user;
                let total = plan.steps.len();
                if plan.current().is_none() {
                    plan.closed = true;
                    Ok(format!(
                        "Step {} of {total} done. {settled}All {total} steps are done: finish the \
                         task and report to the user.",
                        idx + 1
                    ))
                } else {
                    Ok(format!(
                        "Step {} of {total} done. {settled}{}",
                        idx + 1,
                        plan.next_line()
                    ))
                }
            }
            "revise" => {
                if steps.is_empty() {
                    return Err("give the steps that replace the unfinished ones in `steps`".into());
                }
                let plan = slot
                    .as_mut()
                    .filter(|p| !p.closed || p.is_finished())
                    .ok_or("no plan is open; write one with action `set` first")?;
                let mut kept: Vec<Step> = plan.steps.iter().filter(|s| s.done).cloned().collect();
                if plan.is_finished() {
                    // Something was missing after all (`BEYOND_PLAN_NOTE`).
                    // A full plan gives up its oldest steps for the new ones.
                    let over = (kept.len() + steps.len()).saturating_sub(MAX_STEPS);
                    kept.drain(..over.min(kept.len()));
                    plan.closed = false;
                }
                let room = MAX_STEPS.saturating_sub(kept.len());
                kept.extend(steps.into_iter().take(room));
                plan.steps = kept;
                plan.progressed = true;
                plan.idle_turns = 0;
                plan.user_rowid = user;
                Ok(format!(
                    "Plan revised: {} of {} done. {}",
                    plan.done_count(),
                    plan.steps.len(),
                    plan.next_line()
                ))
            }
            "drop" => match slot.as_mut() {
                Some(p) if !p.closed => {
                    p.closed = true;
                    Ok("Plan dropped.".to_string())
                }
                _ => Ok("No plan was open.".to_string()),
            },
            other => Err(format!(
                "unknown action `{other}`: use set, done, revise or drop"
            )),
        }
    })
    .await;
    match result {
        Ok((Ok(reply), _)) => reply,
        Ok((Err(e), _)) | Err(e) => json!({"ok": false, "error": e}).to_string(),
    }
}

/// When the loop should remind the model of its current step, tracked for
/// one turn.
#[derive(Debug, Clone, Default)]
pub struct Drift {
    /// Tool calls since the plan last changed or was last shown.
    calls: u32,
    /// No tool result has carried the plan yet this turn.
    first_pending: bool,
}

impl Drift {
    /// For a turn whose plan is open as it starts.
    pub fn new(open_at_start: bool) -> Self {
        Self {
            calls: 0,
            first_pending: open_at_start,
        }
    }

    /// Account one step's tool calls. `plan_called` = the step called the
    /// plan tool itself (its reply already names the next step). Returns
    /// whether the step's last result should carry the reminder.
    pub fn after_step(&mut self, calls: u32, plan_called: bool) -> bool {
        if plan_called {
            self.calls = 0;
            self.first_pending = false;
            return false;
        }
        self.calls += calls;
        if self.first_pending || self.calls >= DRIFT_CALLS {
            self.calls = 0;
            self.first_pending = false;
            return true;
        }
        false
    }
}

#[derive(Clone)]
pub struct PlanServer {
    pool: SqlitePool,
    tool_router: ToolRouter<Self>,
}

impl PlanServer {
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
impl PlanServer {
    #[tool(
        name = "plan",
        description = "Use for: keeping the steps of a task that takes three or more, and \
ticking them off; each reply names the next step.\n\
Not for: a task of one or two steps, or for notes and results, which belong in files.\n\
How: `set` the steps once, before starting (short, at most 12); mark each `done` as you finish \
it, with a one-line `finding` when it settled something; `revise` the unfinished steps if the approach changes; `drop` the plan if the task is \
abandoned."
    )]
    pub async fn plan(&self, Parameters(req): Parameters<PlanRequest>) -> String {
        let Some(session_id) = req.session_id.as_deref().filter(|s| !s.is_empty()) else {
            return json!({"ok": false, "error": "no chat to keep a plan for"}).to_string();
        };
        apply(&self.pool, session_id, &req).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for PlanServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            instructions: Some("Keep a step-by-step plan for a long task.".to_string()),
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
        sessions::create_session_for_app(&pool, "s", "s", "kitty")
            .await
            .unwrap();
        pool
    }

    async fn user_message(pool: &SqlitePool, text: &str) {
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at) \
             VALUES (?, 's', 'user', ?, datetime('now'))",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(text)
        .execute(pool)
        .await
        .unwrap();
    }

    fn req(action: &str, steps: &[&str], step: Option<u32>) -> PlanRequest {
        let action = match action {
            "set" => PlanAction::Set,
            "done" => PlanAction::Done,
            "revise" => PlanAction::Revise,
            "drop" => PlanAction::Drop,
            other => panic!("unexpected test plan action: {other}"),
        };
        PlanRequest {
            action,
            steps: (!steps.is_empty()).then(|| steps.iter().map(|s| s.to_string()).collect()),
            step,
            finding: None,
            session_id: Some("s".into()),
        }
    }

    #[tokio::test]
    async fn a_finding_comes_back_with_the_later_steps() {
        let pool = pool().await;
        user_message(&pool, "check the essay").await;
        apply(
            &pool,
            "s",
            &req("set", &["List sources", "Check dates", "Report"], None),
        )
        .await;
        let mut done = req("done", &[], None);
        done.finding = Some("Six sources;\n the fourth is not in the library.".into());
        let out = apply(&pool, "s", &done).await;
        assert_eq!(
            out,
            "Step 1 of 3 done. Settled so far: 1. Six sources; the fourth is not in the library. \
             Next: step 2 of 3: Check dates."
        );
        // A step done without one still brings the earlier findings back.
        let out = apply(&pool, "s", &req("done", &[], None)).await;
        assert!(out.contains("Settled so far: 1. Six sources"), "{out}");
        let plan = load(&pool, "s").await.unwrap();
        assert!(plan.position().unwrap().ends_with("not in the library."));
        assert!(plan.task_state().unwrap().contains("Settled so far"));
        done.finding = Some("x".repeat(900));
        let out = apply(&pool, "s", &done).await;
        assert!(
            out.chars().count() < 600 && out.contains("All 3 steps are done"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_finished_plan_can_be_given_another_step() {
        let pool = pool().await;
        user_message(&pool, "check the essay").await;
        let twelve: Vec<String> = (1..=MAX_STEPS).map(|n| format!("Part {n}")).collect();
        let twelve: Vec<&str> = twelve.iter().map(String::as_str).collect();
        apply(&pool, "s", &req("set", &twelve, None)).await;
        for _ in 0..MAX_STEPS {
            apply(&pool, "s", &req("done", &[], None)).await;
        }
        assert!(load(&pool, "s").await.unwrap().is_finished());
        let out = apply(&pool, "s", &req("revise", &["Check the last source"], None)).await;
        assert!(
            out.contains("step 12 of 12: Check the last source"),
            "{out}"
        );
        let plan = load(&pool, "s").await.unwrap();
        assert!(plan.is_open() && !plan.is_finished());
        // A dropped plan stays dropped.
        apply(&pool, "s", &req("drop", &[], None)).await;
        assert!(apply(&pool, "s", &req("revise", &["More"], None))
            .await
            .contains("no plan is open"));
    }

    #[tokio::test]
    async fn each_reply_names_the_next_step() {
        let pool = pool().await;
        user_message(&pool, "do the thing").await;
        let out = apply(
            &pool,
            "s",
            &req(
                "set",
                &["1. Read the files", "Draft the summary", "Save it"],
                None,
            ),
        )
        .await;
        assert_eq!(
            out,
            "Plan saved: 3 steps. Start with step 1: Read the files."
        );
        let out = apply(&pool, "s", &req("done", &[], None)).await;
        assert_eq!(
            out,
            "Step 1 of 3 done. Next: step 2 of 3: Draft the summary."
        );
        let plan = load(&pool, "s").await.unwrap();
        assert_eq!(plan.footer().unwrap(), "\n\n[Plan 2/3: Draft the summary]");
        let out = apply(
            &pool,
            "s",
            &req(
                "revise",
                &["Draft it shorter", "Save it", "Tell the user"],
                None,
            ),
        )
        .await;
        assert_eq!(
            out,
            "Plan revised: 1 of 4 done. Next: step 2 of 4: Draft it shorter."
        );
        for _ in 0..2 {
            apply(&pool, "s", &req("done", &[], None)).await;
        }
        let out = apply(&pool, "s", &req("done", &[], None)).await;
        assert!(
            out.starts_with("Step 4 of 4 done. All 4 steps are done"),
            "{out}"
        );
        let plan = load(&pool, "s").await.unwrap();
        assert!(!plan.is_open());
        assert!(plan.footer().is_none());
        assert!(plan
            .task_state()
            .unwrap()
            .starts_with("Finished a 4-step plan."));
    }

    #[tokio::test]
    async fn bad_calls_are_explained_not_applied() {
        let pool = pool().await;
        let out = apply(&pool, "s", &req("done", &[], None)).await;
        assert!(out.contains("no plan is open"), "{out}");
        let out = apply(&pool, "s", &req("set", &[], None)).await;
        assert!(out.contains("give the plan"), "{out}");
        apply(&pool, "s", &req("set", &["a", "b"], None)).await;
        let out = apply(&pool, "s", &req("done", &[], Some(9))).await;
        assert!(out.contains("no step 9"), "{out}");
        assert!(
            serde_json::from_value::<PlanRequest>(json!({"action": "frobnicate"})).is_err(),
            "PlanAction enum must reject unknown actions at deserialization"
        );
        assert_eq!(load(&pool, "s").await.unwrap().done_count(), 0);
    }

    #[tokio::test]
    async fn steps_are_trimmed_and_capped() {
        let pool = pool().await;
        let long = "x".repeat(400);
        let many: Vec<String> = (0..20).map(|i| format!("step {i}")).collect();
        let mut steps: Vec<&str> = vec![&long];
        steps.extend(many.iter().map(String::as_str));
        apply(&pool, "s", &req("set", &steps, None)).await;
        let plan = load(&pool, "s").await.unwrap();
        assert_eq!(plan.steps.len(), MAX_STEPS);
        assert_eq!(plan.steps[0].text.chars().count(), MAX_STEP_CHARS);
    }

    #[tokio::test]
    async fn a_plan_left_alone_for_two_messages_closes() {
        let pool = pool().await;
        user_message(&pool, "start").await;
        apply(&pool, "s", &req("set", &["a", "b"], None)).await;
        // Same message: still open, no counting.
        assert!(begin_turn(&pool, "s").await.is_some());
        user_message(&pool, "unrelated question").await;
        // The previous message made progress (the plan was set).
        assert!(begin_turn(&pool, "s").await.is_some());
        user_message(&pool, "another").await;
        // One idle message.
        assert!(begin_turn(&pool, "s").await.is_some());
        user_message(&pool, "and another").await;
        assert!(
            begin_turn(&pool, "s").await.is_none(),
            "two idle messages close it"
        );
        assert!(load(&pool, "s").await.unwrap().closed);
    }

    #[tokio::test]
    async fn progress_keeps_a_plan_open_across_messages() {
        let pool = pool().await;
        user_message(&pool, "start").await;
        apply(&pool, "s", &req("set", &["a", "b", "c"], None)).await;
        for msg in ["go on", "continue", "keep going"] {
            user_message(&pool, msg).await;
            assert!(begin_turn(&pool, "s").await.is_some(), "{msg}");
            apply(&pool, "s", &req("done", &[], None)).await;
            if load(&pool, "s").await.unwrap().closed {
                break;
            }
        }
        assert!(
            load(&pool, "s").await.unwrap().closed,
            "finished, so closed"
        );
    }

    #[test]
    fn drift_reminds_first_and_after_several_calls() {
        let mut d = Drift::new(true);
        assert!(d.after_step(1, false), "first result of the turn");
        assert!(!d.after_step(2, false));
        assert!(!d.after_step(1, false));
        assert!(d.after_step(1, false), "four calls without progress");
        assert!(!d.after_step(1, true), "the plan tool's own reply says it");
        assert!(!d.after_step(3, false));
        assert!(d.after_step(1, false));
        let mut quiet = Drift::new(false);
        assert!(
            !quiet.after_step(1, false),
            "a plan set mid-turn is not re-announced"
        );
    }

    #[test]
    fn task_state_lists_done_and_left() {
        let plan = Plan {
            steps: vec![
                Step {
                    text: "Read".into(),
                    done: true,
                    finding: None,
                },
                Step {
                    text: "Draft".into(),
                    done: false,
                    finding: None,
                },
                Step {
                    text: "Save".into(),
                    done: false,
                    finding: None,
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            plan.task_state().unwrap(),
            "Following a 3-step plan; now on step 2: Draft. Done: 1. Read. Left: 2. Draft; 3. Save."
        );
        assert_eq!(
            plan.position().unwrap(),
            "You are on step 2 of 3 of your plan: Draft."
        );
    }
}

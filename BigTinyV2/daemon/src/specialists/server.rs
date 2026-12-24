//! The in-process MCP server that puts specialists in front of the model.
//!
//! This is the daemon's only MCP *server* role — everything else in `mcp::` is
//! a client dialing something else. It lives here rather than in a plugin crate
//! because its whole job is to reach back into the daemon: it needs the
//! orchestrator to run a delegate and the database to resolve which definition
//! the calling app should get.
//!
//! # One tool, not one per specialist
//!
//! An MCP connection here is daemon-lifetime and shared across every app and
//! every concurrently-streaming session (the same constraint that makes
//! `pathway` take an injected session id). Its `tools/list` is therefore
//! global, and a per-app tool surface is not expressible. So the roster reaches
//! the model two ways: the built-ins are named in `call_specialist`'s static
//! description, which covers the common case in zero round trips, and
//! `list_specialists` returns the calling app's actual set — including anything
//! the user has defined — for when the request does not obviously match one.

use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use sqlx::SqlitePool;

use crate::agent::orchestrator::{
    DelegateOutcome, DelegateRun, HostChoice, Orchestrator, TicketWait,
};
use crate::storage::{sessions, specialists as store};

/// One line naming what a delegated run actually used.
fn summarize(specialist: &str, outcome: &DelegateOutcome) -> String {
    let plural = if outcome.host.instances == 1 {
        "instance"
    } else {
        "instances"
    };
    format!(
        "{specialist} · {} {plural} · {} ({}) · {} tokens",
        outcome.host.instances, outcome.host.model, outcome.host.provider, outcome.host.tokens
    )
}

/// The tool a model calls to delegate. Named here so `agent::loop_` can inject
/// the executing session id into its arguments, and so a delegate's own
/// `tool_allow` can be checked for it.
pub const CALL_TOOL: &str = "call_specialist";
pub const LIST_TOOL: &str = "list_specialists";
/// Collects the reports `call_specialist` tickets promise. Also the name the
/// agent loop uses for the collection it performs itself when a model tries to
/// answer with tickets outstanding, so both read the same in a transcript.
pub const AWAIT_TOOL: &str = "await_specialists";
/// Random speaking orders for a debate. Offered only to a chat that has armed
/// a debate at least once (`debate_used`), and refused outside an armed turn.
pub const DEBATE_ORDER_TOOL: &str = "debate_order";

/// Most rounds `debate_order` will deal, as a guard against a model passing an
/// absurd count; a real debate is a handful.
const MAX_DEBATE_ROUNDS: usize = 20;
/// Most debaters it will order.
const MAX_DEBATERS: usize = 12;

/// A fresh, independent random order of `personas` for each of rounds
/// `2..=rounds`. Round 1 has no order: everyone speaks at once.
pub fn debate_orders(personas: &[String], rounds: usize) -> Vec<Vec<String>> {
    use rand::seq::SliceRandom;
    let mut rng = rand::thread_rng();
    (2..=rounds)
        .map(|_| {
            let mut order = personas.to_vec();
            order.shuffle(&mut rng);
            order
        })
        .collect()
}

/// Tool names owned by this server that need the calling session injected.
/// All of them do: none can be answered without knowing which session (and so
/// which app, and which turn's tickets) is asking.
pub const SESSION_SCOPED_TOOLS: [&str; 4] = [CALL_TOOL, LIST_TOOL, AWAIT_TOOL, DEBATE_ORDER_TOOL];

/// Absolute ceiling on refs one call may fan out over.
///
/// A model handed a directory listing will happily pass all of it, and each ref
/// is a full paid agent run — so this is a spend guard, not an efficiency one.
/// Refused above the cap rather than truncated: silently doing part of the work
/// is worse than saying the request was too big.
///
/// This is only the outer bound. The binding limit is usually
/// `Orchestrator::completable_fan_out()` — `max_concurrent_specialists` times
/// the number of deadline waves, which at default config is **9**, not 32.
/// Refusing on this constant alone left everything between the two enforced by
/// the batch deadline instead, which does exactly the silent partial work the
/// paragraph above rejects: pass twenty sources and eleven come back saying
/// "the batch ran out of time before this source was reached", with no single
/// message anywhere saying the request was too big.
const MAX_FAN_OUT: usize = 32;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CallRequest {
    /// Which specialist to call.
    pub specialist: String,
    /// What you want it to do, in your own words. Be specific about the
    /// question and about what a good answer looks like.
    pub request: String,
    /// Document ids, file paths, or URLs the specialist should work from.
    #[serde(default)]
    pub refs: Option<Vec<String>>,
    /// Only for a specialist you were told to give a host (a debate): the
    /// host id to run it on, from the panel you were given. Omit otherwise.
    #[serde(default)]
    pub host: Option<String>,
    /// Host-injected, never model-supplied.
    #[serde(default)]
    #[schemars(skip)]
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DebateOrderRequest {
    /// Every debater's persona name.
    pub personas: Vec<String>,
    /// How many rounds the debate has in total, round 1 included.
    pub rounds: usize,
    /// Host-injected, never model-supplied.
    #[serde(default)]
    #[schemars(skip)]
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AwaitRequest {
    /// Which tickets to collect. Omit to collect every outstanding one.
    #[serde(default)]
    pub tickets: Option<Vec<String>>,
    /// "all" (default), "any", or "none".
    #[serde(default)]
    pub wait: Option<String>,
    /// Host-injected, never model-supplied.
    #[serde(default)]
    #[schemars(skip)]
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListRequest {
    /// Host-injected, never model-supplied.
    #[serde(default)]
    #[schemars(skip)]
    pub session_id: Option<String>,
}

#[derive(Clone)]
pub struct SpecialistServer {
    pool: SqlitePool,
    orchestrator: Arc<Orchestrator>,
    tool_router: ToolRouter<Self>,
}

impl SpecialistServer {
    pub fn new(pool: SqlitePool, orchestrator: Arc<Orchestrator>) -> Self {
        Self {
            pool,
            orchestrator,
            tool_router: Self::core_tool_router(),
        }
    }

    /// Serve over an arbitrary duplex stream, as `mcp::client::connect_in_process`
    /// hands us.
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

    /// Which app is asking. `None` when the session id was not injected, which
    /// can only mean a caller outside `agent::loop_`'s dispatch site.
    async fn app_for(&self, session_id: Option<&str>) -> Option<String> {
        let session_id = session_id.filter(|s| !s.is_empty())?;
        sessions::owner_of(&self.pool, session_id)
            .await
            .ok()
            .flatten()
    }

    /// A soft error, in the same envelope as a success.
    ///
    /// Failures come back as a *result*, not as an MCP error: the caller is a
    /// model mid-turn, and a protocol-level error gives it nothing to reason
    /// about or report, while `{"ok": false, "error": ...}` it can put in its
    /// own answer.
    fn refuse(message: impl Into<String>) -> String {
        json!({"ok": false, "error": message.into()}).to_string()
    }
}

#[tool_router(router = core_tool_router)]
impl SpecialistServer {
    #[tool(
        name = "call_specialist",
        description = "Use for: handing a self-contained task to a specialist agent that runs in \
the background with its own context and tools. Delegate ONLY when all of these hold:
- the task needs many tool calls (reading many files or long documents);
- it can be done without this conversation's context, from the request and refs you pass;
- you have other work to do while it runs.

Not for (NEVER delegate):
- a single lookup, file read or command;
- web lookups or fact checks, however many there are: search yourself;
- anything answerable from the conversation so far;
- anything you could finish yourself in about 3 tool calls;
- a follow-up question about the user's last message.
If unsure, do it yourself.

How: specialists are `researcher` (in-depth web research the user asked for; findings with citations), `summarizer` (long \
documents; notes and anchors; one run per ref), and `locator` (where something is across files; \
paths only); `list_specialists` shows the others. Pass `specialist` and `request`; put \
independent pieces in ONE call (several refs, or one request covering them), not one call per \
small step. Pass document ids and paths in `refs`, never pasted content; more refs than the \
limit is refused outright. At most two `researcher`s per reply, started together, each on its own part of the \
question. Pass `host` only when you were told to choose one. It returns a \
ticket at once and the report reaches you automatically when it finishes: do not wait idly, \
carry on, and call `await_specialists` only when nothing else is left. Every report is \
collected before your answer counts."
    )]
    pub async fn call_specialist(&self, Parameters(req): Parameters<CallRequest>) -> String {
        let Some(app_id) = self.app_for(req.session_id.as_deref()).await else {
            return Self::refuse("this session cannot call specialists");
        };
        let Some(parent_session_id) = req.session_id.clone() else {
            return Self::refuse("this session cannot call specialists");
        };

        let name = req.specialist.trim();
        let spec = match store::resolve(&self.pool, &app_id, name).await {
            Ok(Some(s)) if s.enabled => s,
            // An unknown or disabled name answers with the real roster rather
            // than just "no": the model picked a name for a reason, and the
            // cheapest correction is showing it what it could have picked.
            Ok(_) => {
                let available = store::list_visible(&self.pool, &app_id)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|s| s.enabled)
                    .map(|s| s.name)
                    .collect::<Vec<_>>();
                return json!({
                    "ok": false,
                    "error": format!("no specialist named '{name}'"),
                    "available": available,
                })
                .to_string();
            }
            Err(e) => return Self::refuse(format!("could not look up '{name}': {e}")),
        };

        // A specialist whose host the caller names runs only inside a turn the
        // app armed with a panel, and only on a host from that panel. Outside
        // one it is refused outright: the panel is what opted those hosts in,
        // and without it there is nothing to choose from.
        let host = req.host.as_deref().map(str::trim).filter(|h| !h.is_empty());
        let forced_host: Option<String> = if spec.caller_hosted() {
            let Some(panel) = self.orchestrator.debate_panel(&parent_session_id) else {
                return Self::refuse(format!(
                    "'{name}' runs only in a debate the user started with /debate; \
                     write the debate yourself instead, voicing every persona"
                ));
            };
            let Some(host) = host else {
                return json!({
                    "ok": false,
                    "error": format!("'{name}' needs a `host` from the debate panel"),
                    "panel": panel,
                })
                .to_string();
            };
            if !panel.iter().any(|p| p == host) {
                return json!({
                    "ok": false,
                    "error": format!("'{host}' is not on this debate's panel"),
                    "panel": panel,
                })
                .to_string();
            }
            Some(host.to_string())
        } else {
            // Ignored rather than refused: a host only means something to a
            // caller-hosted specialist, and failing an otherwise good call
            // over a stray argument would cost a step for nothing.
            None
        };

        // Refs are appended to the request rather than templated into it: the
        // specialist's system prompt already tells it to work from ids and
        // paths, and a fixed trailing block is one less thing for a small model
        // to garble than an interpolated prompt would be.
        let request = req.request.trim().to_string();
        if request.is_empty() {
            return Self::refuse("`request` must say what the specialist should do");
        }
        let refs: Vec<String> = req.refs.clone().unwrap_or_default();

        // A fan-out: one delegate per ref, when the specialist declares that its
        // work really is per-document. This is the split the caller cannot
        // express by batching its own tool calls — `execute_tools` already runs
        // a step's calls concurrently, but only when the model knows how many
        // there are, and the usual case is a folder or a search result.
        let fan_out = spec.fan_out.as_deref() == Some("per_ref") && refs.len() > 1;
        // The smaller of the spend ceiling and what the limiter plus the batch
        // deadline can actually get through.
        let fan_out_cap = self.orchestrator.completable_fan_out().min(MAX_FAN_OUT);
        if fan_out && refs.len() > fan_out_cap {
            return Self::refuse(format!(
                "{} sources is more than one call may fan out over (limit {fan_out_cap}). \
                 Narrow the list, or call the specialist more than once. Raising \
                 `agent.max_concurrent_specialists` raises this limit.",
                refs.len()
            ));
        }

        let base = |sources: &[String]| {
            let mut prompt = request.clone();
            if !sources.is_empty() {
                prompt.push_str("\n\nWork from these sources:\n");
                for r in sources {
                    prompt.push_str(&format!("- {r}\n"));
                }
            }
            prompt
        };
        let prompt = base(&refs);

        let run = DelegateRun {
            name: spec.name.clone(),
            parent_session_id,
            prompt,
            system_prompt: Some(spec.system_prompt.clone()),
            provider: forced_host.clone().or_else(|| spec.provider.clone()),
            // A chosen host serves its own configured model: a model pinned
            // in the definition was chosen for some other provider.
            model: if forced_host.is_some() {
                None
            } else {
                spec.model.clone()
            },
            force_host: forced_host.is_some(),
            max_tool_calls: None,
            // The spawn tools are stripped rather than trusted to be absent: a
            // user-defined specialist could list them, and `Orchestrator`'s
            // depth check would then refuse mid-run instead of the definition
            // simply never having offered them.
            tool_allow: spec
                .tool_allow
                .iter()
                .filter(|t| !SESSION_SCOPED_TOOLS.contains(&t.as_str()))
                .cloned()
                .collect(),
            response_schema: spec.response_schema.clone(),
            max_steps: spec.max_steps,
            reasoning_cap: spec.reasoning_cap,
            max_concurrent: spec.max_concurrent,
        };

        // Everything above answers straight away: a bad name, an empty request
        // or an oversized fan-out is refused before anything starts. What
        // follows is the run itself, which goes onto a ticket so the calling
        // model can keep working while it happens.
        let fan_specs: Option<Vec<DelegateRun>> = fan_out.then(|| {
            refs.iter()
                .map(|r| DelegateRun {
                    prompt: base(std::slice::from_ref(r)),
                    ..run.clone()
                })
                .collect()
        });
        let orchestrator = self.orchestrator.clone();
        let specialist = spec.name.clone();
        let parent = run.parent_session_id.clone();
        let work = Self::run_to_report(orchestrator, spec.name.clone(), run, fan_specs, refs);
        let ticket = self.orchestrator.start_ticket(&parent, &specialist, work);
        json!({
            "ok": true,
            "ticket": ticket,
            "specialist": specialist,
            "status": "running",
            "note": "Keep working; the report reaches you on its own when ready.",
        })
        .to_string()
    }

    #[tool(
        name = "await_specialists",
        description = "Use for: waiting for reports from specialists started with \
`call_specialist`, when you have nothing else to do.\n\
Not for: while other work is left: reports arrive on their own.\n\
How: no `tickets` means every outstanding report. `wait`: \"any\" returns the next to finish \
(prefer it, and act on each report as it lands); \"all\" (default) waits for every selected \
ticket; \"none\" returns only what is already finished. `still_running` lists tickets still \
working; they will reach you without being asked for. A report names where each point came \
from (a file and its lines): to check a point, read those lines (start_line/end_line), not the \
whole file again, and trust what you do not need to check."
    )]
    pub async fn await_specialists(&self, Parameters(req): Parameters<AwaitRequest>) -> String {
        let Some(session_id) = req.session_id.as_deref().filter(|s| !s.is_empty()) else {
            return Self::refuse("this session cannot call specialists");
        };
        let Some(wait) = TicketWait::parse(req.wait.as_deref()) else {
            return Self::refuse("`wait` must be \"all\", \"any\" or \"none\"");
        };
        match self
            .orchestrator
            .collect(session_id, req.tickets.as_deref(), wait)
            .await
        {
            Ok(collected) => collected.to_json().to_string(),
            Err(why) => Self::refuse(why),
        }
    }

    #[tool(
        name = "list_specialists",
        description = "Use for: listing the specialists you can delegate to, with what each is \
for, when a task meets `call_specialist`'s rules for delegating and none of the specialists it \
names fits.\n\
Not for: any other time; the usual specialists are named in `call_specialist`.\n\
How: call it with no arguments."
    )]
    pub async fn list_specialists(&self, Parameters(req): Parameters<ListRequest>) -> String {
        let Some(app_id) = self.app_for(req.session_id.as_deref()).await else {
            return Self::refuse("this session cannot call specialists");
        };
        // A caller-hosted specialist is listed only while a debate is armed:
        // anywhere else it would be refused, so listing it only invites a
        // wasted call.
        let armed = req
            .session_id
            .as_deref()
            .is_some_and(|s| self.orchestrator.debate_panel(s).is_some());
        match store::list_visible(&self.pool, &app_id).await {
            Ok(list) => {
                let entries: Vec<_> = list
                    .into_iter()
                    .filter(|s| s.enabled && (armed || !s.caller_hosted()))
                    .map(|s| json!({"name": s.name, "description": s.description}))
                    .collect();
                json!({"ok": true, "specialists": entries}).to_string()
            }
            Err(e) => Self::refuse(format!("could not list specialists: {e}")),
        }
    }

    #[tool(
        name = "debate_order",
        description = "Use for: the speaking order of a debate the user started with /debate, \
for each round from round 2 on.\n\
Not for: any chat without /debate, or round 1, which runs in parallel.\n\
How: call it once, after round 1, with every persona's name in `personas` and the total number \
of `rounds`; follow the order exactly, one speaker at a time."
    )]
    pub async fn debate_order(&self, Parameters(req): Parameters<DebateOrderRequest>) -> String {
        let Some(session_id) = req.session_id.as_deref().filter(|s| !s.is_empty()) else {
            return Self::refuse("this session cannot run a debate");
        };
        if self.orchestrator.debate_panel(session_id).is_none() {
            return Self::refuse(
                "there is no debate running; only a turn started with /debate has one",
            );
        }
        let mut personas: Vec<String> = Vec::new();
        for p in req
            .personas
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
        {
            if !personas.iter().any(|q| q == p) {
                personas.push(p.to_string());
            }
        }
        if personas.len() < 2 || personas.len() > MAX_DEBATERS {
            return Self::refuse(format!(
                "a debate needs between 2 and {MAX_DEBATERS} distinct personas"
            ));
        }
        if req.rounds < 2 || req.rounds > MAX_DEBATE_ROUNDS {
            return Self::refuse(format!(
                "`rounds` must be between 2 and {MAX_DEBATE_ROUNDS} (round 1 included)"
            ));
        }
        let orders: Vec<_> = debate_orders(&personas, req.rounds)
            .into_iter()
            .enumerate()
            .map(|(i, order)| json!({"round": i + 2, "order": order}))
            .collect();
        json!({"ok": true, "orders": orders}).to_string()
    }
}

impl SpecialistServer {
    /// Run one delegated call to completion and render the report its ticket
    /// will hand back. `fan_specs` is `Some` for a per-ref fan-out.
    async fn run_to_report(
        orchestrator: Arc<Orchestrator>,
        specialist: String,
        run: DelegateRun,
        fan_specs: Option<Vec<DelegateRun>>,
        refs: Vec<String>,
    ) -> String {
        if let Some(specs) = fan_specs {
            let outcomes = orchestrator.run_many(specs).await;

            let mut results = Vec::new();
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            let mut host: Option<HostChoice> = None;
            let mut batch_tokens: i64 = 0;
            let mut notes: Vec<String> = Vec::new();

            for (source, outcome) in refs.iter().zip(outcomes) {
                match outcome {
                    Ok(Ok(o)) => {
                        succeeded += 1;
                        let value = serde_json::from_str::<serde_json::Value>(&o.answer)
                            .unwrap_or_else(|_| json!(o.answer));
                        results.push(json!({"source": source, "ok": true, "result": value}));
                        for n in o.notes {
                            if !notes.contains(&n) {
                                notes.push(n);
                            }
                        }
                        batch_tokens += o.host.tokens;
                        host.get_or_insert(o.host);
                    }
                    // A failure is this element's, not the batch's: nine good
                    // rows and a named miss beats an error that says nothing
                    // about the nine.
                    Ok(Err(why)) => {
                        failed += 1;
                        results.push(json!({"source": source, "ok": false, "error": why}));
                    }
                    Err(refusal) => {
                        failed += 1;
                        results.push(
                            json!({"source": source, "ok": false, "error": refusal.to_string()}),
                        );
                    }
                }
            }

            let mut host = host.unwrap_or(HostChoice {
                provider: "unknown".into(),
                model: "unknown".into(),
                instances: 0,
                tokens: 0,
            });
            host.instances = refs.len();
            // The batch's total, not one child's — what the caller wants to
            // know is what the fan-out cost, and each element reported only its
            // own.
            host.tokens = batch_tokens;

            // `summary` already names the host, model and tokens, so the
            // structured `ran_on` copy of them is not sent; nor are empty
            // `notes`. This goes to the model, whose context pays for both.
            let mut report = json!({
                "ok": succeeded > 0,
                "specialist": specialist,
                "summary": format!(
                    "{} · {} of {} sources · {} ({}) · {} tokens",
                    specialist, succeeded, refs.len(), host.model, host.provider, host.tokens
                ),
                "succeeded": succeeded,
                "failed": failed,
                "results": results,
            });
            if !notes.is_empty() {
                report["notes"] = json!(notes);
            }
            return report.to_string();
        }

        match orchestrator.run(run).await {
            Ok(Ok(outcome)) => {
                // The answer is already JSON when the specialist had a schema
                // (validated by `agent::loop_::finalize_structured`), so it is
                // embedded as a value rather than a string — a caller should
                // not have to parse a string out of a parsed object.
                let result = serde_json::from_str::<serde_json::Value>(&outcome.answer)
                    .unwrap_or_else(|_| json!(outcome.answer));
                // A plain sentence rather than the structured host, because
                // the question it answers — what did this actually cost me —
                // should be readable at a glance in the transcript; the
                // structured copy said the same again in the model's context.
                let mut report = json!({
                    "ok": true,
                    "specialist": specialist,
                    "summary": summarize(&specialist, &outcome),
                    "result": result,
                });
                if !outcome.notes.is_empty() {
                    report["notes"] = json!(outcome.notes);
                }
                report.to_string()
            }
            Ok(Err(why)) => json!({
                "ok": false,
                "specialist": specialist,
                "error": why,
            })
            .to_string(),
            // A refusal names the setting responsible (see
            // `subagent_pick::choose_host`), so it reaches the model verbatim
            // rather than being flattened into "unavailable".
            Err(refusal) => Self::refuse(refusal.to_string()),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for SpecialistServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            instructions: Some(
                "Delegate bounded work to specialist agents that run in their own context."
                    .to_string(),
            ),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn description(name: &str) -> String {
        SpecialistServer::core_tool_router()
            .list_all()
            .into_iter()
            .find(|t| t.name == name)
            .and_then(|t| t.description.map(|d| d.to_string()))
            .unwrap_or_else(|| panic!("{name} is not registered"))
    }

    /// The guidance small models delegate by: stated as rules, with the
    /// cases that must never be delegated named outright, and short enough
    /// to be read rather than skimmed.
    #[test]
    fn call_specialist_states_when_not_to_delegate_as_rules() {
        let d = description(CALL_TOOL);
        for rule in [
            "Delegate ONLY when",
            "NEVER delegate",
            "a single lookup, file read or command",
            "answerable from the conversation so far",
            "about 3 tool calls",
            "follow-up question about the user's last message",
            "If unsure, do it yourself",
            "ONE call",
        ] {
            assert!(d.contains(rule), "missing {rule:?} in: {d}");
        }
        assert!(d.len() < 2000, "keep it short: {} chars", d.len());
    }
}

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use futures::{Stream, StreamExt};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::pin::Pin;
use tokio::sync::{mpsc, Mutex, Notify, Semaphore};
use tokio::time::Instant;

use crate::agent::calibration;
use crate::agent::compaction::run_compaction;
use crate::agent::context::builder::ContextBuilder;
use crate::agent::context::stats::SessionStats;
use crate::agent::memory::{preflight_recall, PreflightCounters};
use crate::agent::reasoning_models;
use crate::agent::sandbox::{
    allowed_dirs_for_session, check_containment, module_outside, workspace_outside,
};
use crate::agent::summarizer_chain::SummarizerChain;
use crate::agent::tokens;
use crate::agent::tool_gate;
use crate::agent::types::TimingResult;
use crate::agent::web_budget::WebBudget;
use crate::config::MemoryConfig;
use crate::config::{FallbackConfig, PathwayConfig, SummarizerConfig};
use crate::error::ProviderError;
use crate::hitl::manager::HITLManager;
use crate::mcp::MCPManager;
use crate::models::mcp::ToolDefinition;
use crate::provider::base::{Delta, ToolCall};
use crate::provider::router::ProviderRouter;
use crate::provider::schema::{self as response_schema, ResponseSpec, ANTHROPIC_STRUCTURED_TOOL};
use crate::server::events::{SSEEvent, SSEEventType};
use crate::storage::hitl_rules;
use crate::storage::sessions;
use crate::storage::timings;

/// Keywords whose value is a schema but which are purely restrictive, so
/// deleting them is always valid (the constraint just stops applying).
const OMITTABLE_SUBSCHEMA_KEYWORDS: [&str; 8] = [
    "additionalProperties",
    "unevaluatedProperties",
    "items",
    "additionalItems",
    "unevaluatedItems",
    "contains",
    "propertyNames",
    "not",
];
/// Keywords whose value is an object mapping names to schemas.
const SUBSCHEMA_MAP_KEYWORDS: [&str; 4] =
    ["properties", "patternProperties", "$defs", "definitions"];
/// Keywords whose value is an array of schemas.
const SUBSCHEMA_LIST_KEYWORDS: [&str; 4] = ["anyOf", "allOf", "oneOf", "prefixItems"];

/// Ceiling for the jittered retry backoff — no retry sleeps longer than this.
const MAX_BACKOFF_MS: u64 = 60_000;

/// Lock-free xorshift64 — the crate pulls no `rand` dependency, and this
/// only needs to be *unpredictable enough* to stop retries from colliding
/// (thundering herd), not cryptographically random.
fn next_random_u64() -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    // Seed once on first use.
    let _ = STATE.compare_exchange(0, now | 1, Ordering::Relaxed, Ordering::Relaxed);
    let mut cur = STATE.load(Ordering::Relaxed);
    loop {
        let next = cur ^ (cur << 13);
        let next = next ^ (next >> 7);
        let next = next ^ (next << 17);
        match STATE.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => cur = actual,
        }
    }
}

/// Partial-jitter exponential backoff in milliseconds for a retry `attempt`
/// (1-based) with a `retry_delay_ms` base: the cap doubles each attempt up to
/// `MAX_BACKOFF_MS`, and the actual sleep is a random value in
/// `[cap/2, cap)` — guaranteed minimum plus spread, so concurrent failures
/// don't all retry on the same tick.
fn backoff_ms(retry_delay_ms: u64, attempt: u32) -> u64 {
    let base = retry_delay_ms.max(1);
    let cap = base
        .saturating_mul(1u64 << attempt.saturating_sub(1).min(16))
        .min(MAX_BACKOFF_MS);
    let half = cap / 2;
    if half == 0 {
        return cap;
    }
    half + next_random_u64() % half
}

/// Rewrite boolean sub-schemas out of a JSON Schema, in place.
///
/// JSON Schema permits a bare boolean anywhere a schema is expected (`true` =
/// "anything", `false` = "nothing"), and schema generators reach for it
/// routinely: `schemars` renders a `serde_json::Value` field as bare `true`,
/// and Pydantic renders `dict[str, Any]` as
/// `{"type": "object", "additionalProperties": true}`.
///
/// llama.cpp's grammar-constrained tool-call parser does not accept them. It
/// aborts converting the tool list with `Unrecognized schema: true` and
/// returns HTTP 400 for the *entire request* — so one such sub-schema
/// anywhere in the list breaks every message in the session, including ones
/// that would never have called the offending tool. Ollama builds no grammar
/// from tool schemas, which is why the identical setup works there and fails
/// against llama-server.
///
/// Policing the schemas of every MCP server a user might register isn't
/// possible, so normalize on the way out instead:
///
/// * In a position where the keyword can simply be dropped, drop it. `true`
///   there is exactly equivalent to absence; `false` is a constraint so
///   exotic in a tool signature that losing it beats risking a 400 — except
///   for `additionalProperties: false`/`unevaluatedProperties: false`, which
///   are ubiquitous ("don't invent parameters"), universally understood, and
///   therefore kept.
/// * In a position that *requires* a schema (a `properties` entry, an
///   `anyOf` branch), substitute `{}` — the object spelling of "anything".
///
/// Both substitutions only ever loosen a hint the model is free to ignore
/// anyway, and neither can make the request fail.
fn sanitize_boolean_subschemas(schema: &mut Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };

    for kw in OMITTABLE_SUBSCHEMA_KEYWORDS {
        match obj.get_mut(kw) {
            Some(Value::Bool(false))
                if kw == "additionalProperties" || kw == "unevaluatedProperties" => {}
            Some(Value::Bool(_)) => {
                obj.remove(kw);
            }
            Some(v) => sanitize_boolean_subschemas(v),
            None => {}
        }
    }
    for kw in SUBSCHEMA_MAP_KEYWORDS {
        if let Some(Value::Object(map)) = obj.get_mut(kw) {
            for v in map.values_mut() {
                if v.is_boolean() {
                    *v = json!({});
                } else {
                    sanitize_boolean_subschemas(v);
                }
            }
        }
    }
    for kw in SUBSCHEMA_LIST_KEYWORDS {
        if let Some(Value::Array(list)) = obj.get_mut(kw) {
            for v in list.iter_mut() {
                if v.is_boolean() {
                    *v = json!({});
                } else {
                    sanitize_boolean_subschemas(v);
                }
            }
        }
    }
}

/// AP recall/record are handled automatically and in-process by the daemon
/// itself — `pathway_recall` before every turn and a coalesced turn-end
/// observation pass (both below) — so nothing is auto-invoked as a model
/// tool; the in-process `pathway` server's `record`/`forget` tools stay
/// legitimate model-invocable introspection/control tools and are sent to
/// the provider like any other. There used to be an
/// `llm_visible_tools_openai_format` wrapper here that filtered
/// `active_tools` against an `AUTO_INVOKED_AP_TOOL_NAMES` list before
/// formatting -- with that list permanently empty (nothing is auto-invoked
/// anymore), the wrapper was a no-op that still cloned and re-collected the
/// full tool list every single turn. Callers now call
/// `tools_to_openai_format` directly.
///
/// Write-capable MCP tools the model can reach for (bundled kitty-tools
/// plugins). A write-class call whose path resolves outside the session's
/// allowed dirs is hard-denied (see `execute_one_tool_call`), never escalated
/// to approval. Read/analysis tools (`lean_file_read`, `lean_excel_*`,
/// `lean_pdf_*`, `lean_analyze_workspace`, …) deliberately stay out of this —
/// an out-of-dir *read* is still worth surfacing to the user, not silently
/// blocked. `lean_shell` is listed, but not judged here: its paths are found
/// in command text, so it is judged per call by `agent::shell_scope` and asks
/// rather than being refused.
const WRITE_TOOL_NAMES: &[&str] = &[
    "lean_file_write",
    "lean_file_append",
    "lean_file_replace_str",
    "lean_file_replace_lines",
    "lean_cache_delete",
    "lean_cache_clear",
    "lean_scratchpad_set",
    "lean_scratchpad_delete",
    "lean_shell",
];

/// True if `tool_name` is a classified write-capable tool.
pub fn is_write_tool(tool_name: &str) -> bool {
    WRITE_TOOL_NAMES.contains(&tool_name)
}

/// True if this specific tool call writes to disk (also catches
/// `lean_web_scrape` when given a non-empty `path`, without marking read-only
/// scraping as a write tool for specialists or strict-sandbox checks).
fn is_write_call(tool_name: &str, tool_args: &Value) -> bool {
    is_write_tool(tool_name)
        || (tool_name == "lean_web_scrape"
            && tool_args
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(|p| !p.trim().is_empty()))
}

/// Convert ToolDefinitions to OpenAI function-calling format.
fn tools_to_openai_format(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        // Same filter `tool_to_anthropic` has applied all along, which this
        // path lacked: a tool advertised as `"name": ""` is not usable by any
        // model, 400s the request on stricter gateways, and is a plausible way
        // to end up with a model echoing an empty name back in a tool call.
        .filter(|t| {
            if t.name.trim().is_empty() {
                tracing::warn!("dropping a tool with no name from the OpenAI-format request");
                return false;
            }
            true
        })
        .map(|t| {
            // A tool whose whole schema is a boolean (or anything other than
            // an object) can't describe parameters at all — send the empty
            // object schema rather than something no backend will parse.
            let mut parameters = if t.input_schema.is_object() {
                t.input_schema.clone()
            } else {
                json!({ "type": "object", "properties": {} })
            };
            sanitize_boolean_subschemas(&mut parameters);
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": parameters,
                }
            })
        })
        .collect()
}

/// Whether this session is a delegate's (a specialist run), as the
/// orchestrator marks it. Delegate sessions skip the per-user memory hooks
/// and the post-turn housekeeping: they are one-shot transcripts nobody will
/// continue, written by a model working for another session, so learning from
/// them or compacting them is cost with no reader.
fn is_delegate(metadata: &Value) -> bool {
    metadata.get("delegate").and_then(|v| v.as_bool()) == Some(true)
}

/// Whether the session runs with both memory engines off: no recall into its
/// prompt and no learning from it. A delegate's session, or one marked
/// `memory_off: true`, as a cartridge stage is (`docs/CARTRIDGES.md` §2,
/// `memory = "off"`): its prompts were tuned without memory.
fn memory_off(metadata: &Value) -> bool {
    is_delegate(metadata) || metadata.get("memory_off").and_then(|v| v.as_bool()) == Some(true)
}

/// Whether the user switched specialists off for this chat
/// (`specialists_disabled: true` in its metadata, set from the chat's menu).
fn specialists_disabled(metadata: &Value) -> bool {
    metadata
        .get("specialists_disabled")
        .and_then(|v| v.as_bool())
        == Some(true)
}

/// The tools that start, collect or list delegates.
fn is_specialist_tool(name: &str) -> bool {
    use crate::specialists::server::{AWAIT_TOOL, CALL_TOOL, DEBATE_ORDER_TOOL, LIST_TOOL};
    name == CALL_TOOL || name == AWAIT_TOOL || name == LIST_TOOL || name == DEBATE_ORDER_TOOL
}

/// Whether two providers' models may do the same, whoever's saved answers they
/// use.
fn same_limits(
    a: Option<&bigtiny2_protocol::AccessPolicy>,
    b: Option<&bigtiny2_protocol::AccessPolicy>,
) -> bool {
    let bare = |p: Option<&bigtiny2_protocol::AccessPolicy>| {
        p.map(|p| bigtiny2_protocol::AccessPolicy {
            scope: None,
            ..p.clone()
        })
    };
    bare(a) == bare(b)
}

/// Whether a turn on a provider with the limits `from` may go on at one with
/// `to`. With content from Google in the chat (`google`), only where that may
/// be read as well.
fn may_take_over(
    from: Option<&bigtiny2_protocol::AccessPolicy>,
    to: Option<&bigtiny2_protocol::AccessPolicy>,
    google: bool,
) -> bool {
    same_limits(from, to)
        && (!google
            || from
                .zip(to)
                .is_some_and(|(from, to)| to.reads_as_much_google_as(from)))
}

/// The provider a turn goes on with, when the router now answers `now`: that
/// one if its models may do what those of the provider the turn was set up for
/// may, else the one it was set up for, whose failure is then reported as
/// such. `None` when it was set up for none and `now` has limits nothing has
/// applied.
fn hold_to_start(
    started: Option<&str>,
    now: String,
    google: bool,
    access: impl Fn(&str) -> Option<bigtiny2_protocol::AccessPolicy>,
) -> Option<String> {
    match started {
        Some(s)
            if s != now && !may_take_over(access(s).as_ref(), access(&now).as_ref(), google) =>
        {
            Some(s.to_string())
        }
        Some(_) => Some(now),
        None => access(&now).is_none().then_some(now),
    }
}

/// Withhold `debate_order` from a chat that has never armed a debate.
///
/// Keyed on the sticky `debate_used` flag rather than on whether *this* turn
/// is armed: the tool list may only grow within a chat, so once a chat has
/// been offered the tool it keeps it, and a later ordinary turn is refused by
/// the tool itself instead (`prompt_determinism.md`).
fn withhold_debate_tool(tools: &mut Vec<ToolDefinition>, metadata: &Value) -> usize {
    let used = metadata
        .get(crate::routes::chat::DEBATE_USED_KEY)
        .and_then(|v| v.as_bool())
        == Some(true);
    if used {
        return 0;
    }
    let before = tools.len();
    tools.retain(|t| t.name != crate::specialists::server::DEBATE_ORDER_TOOL);
    before - tools.len()
}

/// Withhold `/tidy`'s tools from every session that is not tidying: listing
/// and reading the user's other chats is for a chat the user started a tidy
/// in, and nothing else. Returns how many were withheld.
fn withhold_tidy_tools(tools: &mut Vec<ToolDefinition>, metadata: &Value) -> usize {
    use crate::tidy::server::TIDY_TOOLS;
    if metadata.get(crate::tidy::META_TIDY).is_some() {
        return 0;
    }
    let before = tools.len();
    tools.retain(|t| !TIDY_TOOLS.contains(&t.name.as_str()));
    before - tools.len()
}

/// Withhold `/schedule`'s proposal tool from every chat the client has not
/// made a scheduling chat. Returns how many were withheld.
fn withhold_schedule_tools(tools: &mut Vec<ToolDefinition>, metadata: &Value) -> usize {
    use crate::schedule_draft::{draft_from_metadata, SCHEDULE_TOOLS};
    if draft_from_metadata(metadata).is_some() {
        return 0;
    }
    let before = tools.len();
    tools.retain(|t| !SCHEDULE_TOOLS.contains(&t.name.as_str()));
    before - tools.len()
}

/// Withhold `/ssh`'s tools from every chat the client has not made a `/ssh`
/// chat. Returns how many were withheld.
fn withhold_ssh_tools(tools: &mut Vec<ToolDefinition>, metadata: &Value) -> usize {
    use crate::ssh_draft::{draft_from_metadata, SSH_TOOLS};
    if draft_from_metadata(metadata).is_some() {
        return 0;
    }
    let before = tools.len();
    tools.retain(|t| !SSH_TOOLS.contains(&t.name.as_str()));
    before - tools.len()
}

/// Withhold the delegate tools from a chat whose user switched specialists
/// off. Withheld rather than offered and refused: a small model that sees
/// `call_specialist` will reach for it whatever the result says, and a refusal
/// costs a step and a sentence of apology where an absent tool costs nothing.
/// Returns how many were withheld.
fn withhold_specialist_tools(tools: &mut Vec<ToolDefinition>, metadata: &Value) -> usize {
    if !specialists_disabled(metadata) {
        return 0;
    }
    let before = tools.len();
    tools.retain(|t| !is_specialist_tool(&t.name));
    before - tools.len()
}

/// Pure: build the assistant-role message for one turn's streamed output —
/// factored out so every path that needs to persist it (the normal
/// tool-execution flow and both budget-check early-exit branches) builds
/// the identical shape, rather than some paths building it and others
/// silently skipping it.
/// The `tool_allow` list from a session's metadata, or `None` when it has none.
///
/// An empty array is *not* `None`: a definition that names no tools means a
/// run with no tools, and collapsing that to "unrestricted" would hand the
/// most restricted run the widest surface.
fn parse_tool_allow(metadata: &Value) -> Option<std::collections::HashSet<String>> {
    let entries = metadata.get("tool_allow")?.as_array()?;
    Some(
        entries
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::to_string)
            .collect(),
    )
}

/// The sampling fields that can change an answer, as a value for the cache key.
///
/// `SamplingParams` is not `Serialize`, and should not become so for this: the
/// key must cover exactly what alters the response and nothing that merely
/// alters transport. Missing a field here would serve a response generated under
/// different settings, which is worse than a miss because it looks like success.
fn sampling_fingerprint(s: &crate::provider::base::SamplingParams) -> Value {
    json!({
        "temperature": s.temperature,
        "top_p": s.top_p,
        "top_k": s.top_k,
        "min_p": s.min_p,
        "presence_penalty": s.presence_penalty,
        "frequency_penalty": s.frequency_penalty,
        "max_tokens": s.max_tokens,
        "effort": s.effort.as_ref().map(|e| match e {
            crate::provider::base::Effort::Off => "off",
            crate::provider::base::Effort::On => "on",
            other => other.wire_level().unwrap_or(""),
        }),
        "reasoning_max_tokens": s.reasoning_max_tokens,
    })
}

/// One drained schema-constrained response.
#[derive(Debug, Default)]
struct StructuredDraft {
    text: String,
    /// The forced tool's arguments, on the dialect that answers that way.
    forced: Option<Value>,
    /// The answer stopped at the output limit (`length` / `max_tokens`).
    truncated: bool,
    /// The stream failed part-way (a dropped connection, an idle timeout).
    failed: bool,
}

/// Drain a schema-constrained response stream.
///
/// Simpler than `process_stream` on purpose: this request carries no tools of
/// its own, cannot fail over, and produces no timings — the things to recover
/// are the answer, in whichever of the two places the dialect put it, and
/// whether it was cut off or broke, which decide how it is retried.
async fn drain_structured_answer(
    mut stream: Pin<Box<dyn Stream<Item = Delta> + Send>>,
) -> StructuredDraft {
    let mut out = StructuredDraft::default();
    while let Some(delta) = stream.next().await {
        if delta.error_type.as_deref() == Some("request") {
            out.failed = true;
            break;
        }
        if matches!(
            delta.finish_reason.as_deref(),
            Some("length" | "max_tokens")
        ) {
            out.truncated = true;
        }
        if let Some(c) = delta.content {
            out.text.push_str(&c);
        }
        for tc in delta.tool_calls.into_iter().flatten() {
            if tc.function.get("name").and_then(|v| v.as_str()) != Some(ANTHROPIC_STRUCTURED_TOOL) {
                continue;
            }
            // `arguments` is a JSON string on the OpenAI-shaped wire and an
            // object on Anthropic's; accept either rather than assuming the
            // dialect that produced this directive.
            out.forced = match tc.function.get("arguments") {
                Some(Value::String(raw)) => serde_json::from_str(raw).ok(),
                Some(v) => Some(v.clone()),
                None => None,
            };
        }
    }
    out
}

/// This turn's final answer text and the item ids it looked up with
/// `memorabilia_read_item`: everything after the turn's last user message.
fn turn_answer_and_lookups(messages: &[Value]) -> (String, Vec<String>) {
    let start = messages
        .iter()
        .rposition(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .map(|i| i + 1)
        .unwrap_or(0);
    let mut answer = String::new();
    let mut looked_up = Vec::new();
    for m in &messages[start..] {
        if m.get("role").and_then(|r| r.as_str()) != Some("assistant") {
            continue;
        }
        if let Some(text) = m.get("content").and_then(|c| c.as_str()) {
            answer.push_str(text);
            answer.push('\n');
        }
        for call in m.get("tool_calls").and_then(|t| t.as_array()).into_iter().flatten() {
            let f = &call["function"];
            if !f["name"].as_str().unwrap_or("").ends_with("memorabilia_read_item") {
                continue;
            }
            let args: Value = match &f["arguments"] {
                Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
                v => v.clone(),
            };
            if let Some(id) = args["item_id"].as_str() {
                looked_up.push(id.to_string());
            }
        }
    }
    (answer, looked_up)
}

#[cfg(test)]
mod turn_use_tests {
    use super::turn_answer_and_lookups;
    use serde_json::json;

    #[test]
    fn the_turn_answer_and_its_memorabilia_lookups_come_from_after_the_last_user_message() {
        let messages = vec![
            json!({"role": "user", "content": "earlier"}),
            json!({"role": "assistant", "content": "old answer [p_old]"}),
            json!({"role": "user", "content": "now"}),
            json!({"role": "assistant", "content": "", "tool_calls": [
                {"id": "t1", "type": "function", "function": {
                    "name": "memorabilia__memorabilia_read_item",
                    "arguments": "{\"item_id\": \"p_abc\"}"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "t1", "content": "..."}),
            json!({"role": "assistant", "content": "final answer"}),
        ];
        let (answer, looked_up) = turn_answer_and_lookups(&messages);
        assert!(answer.contains("final answer") && !answer.contains("old answer"));
        assert_eq!(looked_up, vec!["p_abc".to_string()]);
    }
}

/// Attach what the persisted row should record about an assistant message --
/// its reasoning and who actually produced it -- under `_`-prefixed keys,
/// which `ContextBuilder::save_messages` reads and
/// `provider::wire::sanitize_for_wire` strips before any request.
fn annotate_assistant(mut msg: Value, timing: &TimingResult) -> Value {
    if let Some(obj) = msg.as_object_mut() {
        if !timing.reasoning_text.trim().is_empty() {
            obj.insert(
                "_reasoning".into(),
                Value::String(timing.reasoning_text.clone()),
            );
        }
        if let Some(b) = &timing.reasoning_blocks {
            obj.insert(
                crate::provider::reasoning_echo::KEY.into(),
                Value::Array(b.clone()),
            );
        }
        if let Some(p) = &timing.provider_id {
            obj.insert("_provider_id".into(), Value::String(p.clone()));
        }
        if let Some(m) = timing.model.as_ref().filter(|m| !m.is_empty()) {
            obj.insert("_model".into(), Value::String(m.clone()));
        }
    }
    msg
}

/// `SamplingParams::session_key` for a chat: a hash, so a provider can tell a
/// chat's requests belong together and learns nothing else.
fn provider_session_key(session_id: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(format!("chat:{session_id}").as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// Whether `m` is this turn's own reply that stopped short: an assistant
/// message not yet persisted (no DB `id`), with no tool calls. The loop
/// leaves one at the end of `messages` when a step ends without `stop` /
/// `end_turn` (typically `length`, at the reply cap), and the next request
/// sends it as the trailing message for the provider to continue from.
fn is_open_reply(m: &Value) -> bool {
    m.get("role").and_then(Value::as_str) == Some("assistant")
        && m.get("id").is_none()
        && m.get("tool_calls")
            .and_then(Value::as_array)
            .is_none_or(|calls| calls.is_empty())
        && m.get("content").is_some_and(Value::is_string)
}

/// Add a step's assistant message to the turn — or, when the last message is
/// the turn's own reply that stopped short ([`is_open_reply`]), continue that
/// one instead: the new text is its continuation (the provider was handed
/// the cut-off reply as the trailing message), and its tool calls, reasoning
/// and provenance replace the old. Pushing a second message instead left the
/// next request ending in two assistant messages, which llama-server refuses
/// outright ("Cannot have 2 or more assistant messages at the end of the
/// list") — so a reply cut off twice failed the whole turn.
fn push_assistant(messages: &mut Vec<Value>, msg: Value) {
    let Some(prev) = messages.last_mut().filter(|m| is_open_reply(m)) else {
        messages.push(msg);
        return;
    };
    crate::agent::tokens::clear_token_hint(prev);
    let (Some(prev_obj), Value::Object(next)) = (prev.as_object_mut(), msg) else {
        return;
    };
    // The two parts were reasoned about separately, and the second's reasoning
    // came after text that is now part of the same message: neither can be
    // sent back in place.
    prev_obj.remove(crate::provider::reasoning_echo::KEY);
    for (key, value) in next {
        if key == crate::provider::reasoning_echo::KEY {
            continue;
        }
        if key == "content" {
            let tail = value.as_str().unwrap_or_default();
            if let Some(Value::String(text)) = prev_obj.get_mut("content") {
                text.push_str(tail);
            }
        } else if key == "_reasoning" {
            let tail = value.as_str().unwrap_or_default().to_string();
            match prev_obj.get_mut("_reasoning") {
                Some(Value::String(text)) => text.push_str(&tail),
                _ => {
                    prev_obj.insert(key, Value::String(tail));
                }
            }
        } else {
            prev_obj.insert(key, value);
        }
    }
}

fn build_assistant_message(content: &str, turn_tool_calls: &[ToolCall]) -> Value {
    let mut assistant_msg = json!({
        "role": "assistant",
        "content": content,
    });
    if !turn_tool_calls.is_empty() {
        let tool_call_values: Vec<Value> = turn_tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": tc.r#type,
                    "function": tc.function
                })
            })
            .collect();
        if let Some(obj) = assistant_msg.as_object_mut() {
            obj.insert("tool_calls".to_string(), json!(tool_call_values));
        }
    }
    assistant_msg
}

/// Pure: synthetic `tool`-role messages for the budget-abort branch, one per
/// tool call the model issued but never executed.
///
/// The assistant message persisted in that branch carries `tool_calls` with
/// no `tool` result following them — some OpenAI-compatible backends reject a
/// subsequent request outright (HTTP 400: "tool_calls ... must be followed by
/// a tool role message") when the per-message pairing is violated. Emit a
/// single error result per pending call so the protocol invariant holds *and*
/// the model can see what it attempted was cut off.
fn build_aborted_tool_results(tool_calls: &[ToolCall], reason: &str) -> Vec<Value> {
    tool_calls
        .iter()
        .map(|tc| {
            json!({
                "role": "tool",
                "content": reason,
                "tool_call_id": tc.id,
                "_tool_failed": true,
            })
        })
        .collect()
}

/// The original hardcoded reason, kept as a constant so the one existing call
/// site reads the same as it did before `build_aborted_tool_results` was
/// widened to take one.
const ABORTED_FOR_STEP_BUDGET: &str =
    "[Tool call cancelled: the step budget was exhausted before this call could be executed.]";

/// FNV-1a 64-bit hash, used to deterministically derive a session's pinned
/// llama-server `id_slot` (see `prompt_determinism.md`). Deliberately not
/// `std::hash::DefaultHasher` — its output isn't stable across Rust
/// versions/releases, which would defeat the point of a *stable* per-session
/// slot assignment.
#[allow(dead_code)]
fn fnv1a64(s: &str) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET_BASIS;
    for byte in s.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Hard ceiling on accumulated content characters for a single streamed
/// turn, independent of any specific failure mode. `sampling::defaults_for`
/// now sends a finite `max_tokens` to every self-hosted provider, which
/// should make this unreachable in practice — but a provider that ignores
/// `max_tokens`, or a future model that finds a different way to loop,
/// should not be able to stream forever. Set well above any plausible
/// legitimate reply (a very long essay is a few thousand words, comfortably
/// under 20k characters) so it never fires in a healthy session.
const MAX_TURN_CONTENT_CHARS: usize = 300_000;

/// Synthetic tool name for the reasoning-budget notice.
///
/// Distinct from `BUDGET_TOOL`'s `__budget__`, which Kitty's stream layer
/// suppresses — this one is meant to be visible, because a delegate that
/// stopped thinking part-way is something the reader should be able to see in
/// the transcript.
const REASONING_BUDGET_TOOL: &str = "__reasoning_budget__";

/// Output room held back for a delegate's structured report when no schema-
/// derived figure is available, and the bounds that figure is clamped to. A
/// twenty-field schema genuinely needs more room than a three-field one, so the
/// reserve is derived from the schema rather than fixed — but never so small
/// that the answer cannot be written, nor so large that it eats the whole
/// window.
const REPORT_RESERVE_FLOOR: i32 = 1024;
const REPORT_RESERVE_CEILING: i32 = 4096;

/// Output room the schema-constrained final pass asks for at the least.
///
/// The report reserve above was the old figure, and it was the reason runs
/// failed: a reasoning model spends most of 4096 tokens thinking before the
/// JSON starts, the answer is cut off, both passes fail and the whole delegate
/// errors. Bounded by the window (`FINAL_PASS_WINDOW_MARGIN`) so a small
/// self-hosted context is never asked for more than it can hold.
const FINAL_PASS_MAX_TOKENS_FLOOR: i32 = 8192;
/// Headroom kept between the final pass's prompt and the window edge.
const FINAL_PASS_WINDOW_MARGIN: i32 = 512;
/// Pause before the final pass's one retry after a transport failure.
const FINAL_PASS_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(750);

/// How much output the final pass can ask for before the request itself no
/// longer fits the window: the window, less the prompt, less a margin.
fn final_pass_window_room(context_length: i32, attempt: &[Value]) -> i32 {
    context_length
        .saturating_sub(tokens::count_messages_tokens(attempt))
        .saturating_sub(FINAL_PASS_WINDOW_MARGIN)
}

/// One completed streamed attempt: the assembled content chunks, tool calls,
/// finish reason, usage, and timing — or a `ProviderError` (including
/// mid-stream failures, which `process_stream` surfaces the same way as a
/// pre-stream `chat_completion` error so both ride one retry/failover budget).
type TurnStreamResult = Result<
    (
        String,
        Vec<ToolCall>,
        Option<String>,
        Option<Value>,
        TimingResult,
    ),
    ProviderError,
>;

/// Pure predicate factored out of `AgentLoop::process_stream` so the
/// containment threshold is unit-testable without constructing a full
/// `AgentLoop` (which needs a live pool, MCP manager, summarizer, etc.).
fn exceeds_content_ceiling(content_chars: usize) -> bool {
    content_chars > MAX_TURN_CONTENT_CHARS
}

/// Everything the model actually generated for one call, thinking included.
///
/// Endpoints disagree about `reasoning_tokens`, and the disagreement is not
/// detectable from the field alone. OpenAI's spec counts them *inside*
/// `completion_tokens` and reports the breakdown for information; plenty of
/// OpenAI-compatible servers instead report `completion_tokens` as the visible
/// completion only, with thinking accounted separately. Summing blindly double
/// counts on the first kind; ignoring them undercounts badly on the second —
/// which is what made a reasoning model's measured tokens/sec come out around a
/// third of what the server itself reported.
///
/// The one thing that *is* decidable: reasoning tokens cannot exceed a total
/// they are part of. So `reasoning >= output` proves they are being reported
/// outside it, and only then are they added. A server that excludes them but
/// happens to think less than it says is still undercounted; that is a narrower
/// wrong answer than either blanket rule, and it never over-reports.
fn output_tokens_including_reasoning(usage: &Value) -> Option<i32> {
    // Saturating casts, not `as i32` (which wraps an absurd reported value
    // negative) — same pattern as `record_usage`.
    let clamp = |v: i64| i32::try_from(v).unwrap_or(i32::MAX);
    let output = clamp(usage.get("output_tokens").and_then(|v| v.as_i64())?);
    let reasoning = usage
        .get("reasoning_tokens")
        .and_then(|v| v.as_i64())
        .map(clamp)
        .unwrap_or(0);
    if reasoning >= output {
        Some(output.saturating_add(reasoning))
    } else {
        Some(output)
    }
}

/// The tool gate's whole budget for one question round. It runs alongside
/// memory recall, so within this it costs the turn nothing.
// 700, not less: a cold decision is five questions in one call, measured at
// 110 to 320 ms against a d1 reached over Tailscale.
const GATE_BUDGET_MS: u64 = 700;
/// How much recent history a mid-chat cold decision looks at.
const GATE_RECENT_MESSAGES: i64 = 6;

/// The state text for a new chat's tool decision: its first message and the
/// names of any files attached to it (a `.xlsx` says more than the prose).
fn new_chat_state(metadata: &Value, user_message: &str) -> String {
    let files: Vec<String> = attached_paths(metadata)
        .iter()
        .filter_map(|p| std::path::Path::new(p).file_name())
        .map(|f| f.to_string_lossy().into_owned())
        .collect();
    if files.is_empty() {
        user_message.to_string()
    } else {
        format!("{user_message}\n\nAttached files: {}", files.join(", "))
    }
}

/// The session's `attached_paths` metadata.
fn attached_paths(metadata: &Value) -> Vec<String> {
    metadata
        .get("attached_paths")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(str::to_string)
        .collect()
}

async fn persist_gate_state(pool: &SqlitePool, session_id: &str, state: &tool_gate::GateState) {
    let value = state.to_value();
    let r = sessions::update_metadata_with(pool, session_id, move |mut meta| {
        if let Some(obj) = meta.as_object_mut() {
            obj.insert(tool_gate::META_KEY.to_string(), value);
        }
        meta
    })
    .await;
    if let Err(e) = r {
        tracing::warn!(session_id, "could not record the chat's tool set: {e}");
    }
}

const BUDGET_TOOL: &str = "request_more_steps";
// The checkpoint's message is built per turn from what the engine can see:
// `agent::checkpoint::message`.
/// How many extra steps a `request_more_steps` call actually grants.
const BUDGET_EXTENSION_STEPS: i32 = 20;
/// Ceiling (inclusive) for a session's `max_steps` metadata value, clamped at
/// the top of `run_tool_loop`. Prevents a pathological/negative `max_steps`
/// from making `step >= max_steps` true on the very first iteration (ending
/// the turn before it starts) while still bounding runaway loops.
const MAX_STEPS_CEILING: i64 = 10_000;

/// Steps granted when the step limit arrives with specialists outstanding:
/// one to collect their reports, one to answer with them.
const SPECIALIST_EXTENSION_STEPS: i64 = 2;

/// Minimum token savings required before a checkpoint trim replaces `messages`
/// and drops `last_usage` (avoiding cache-breaking no-op trims like
/// `45059 → 45059`).
const MIN_CHECKPOINT_TRIM_SAVINGS: i32 = 500;

/// Maximum automatic step-budget extensions granted at a checkpoint when
/// `outputs/` changed during the last window (reserving the forced
/// `request_more_steps` pause for stalled turns).
const AUTO_PROGRESS_EXTENSIONS: u32 = 2;

/// Carried in the result of a collection the loop performed because the model
/// answered with specialist tickets outstanding. In the tool result rather than
/// a control message: it explains *this* result, and a mid-turn user-role
/// message is exactly what a small model mistakes for the user speaking.
const AUTO_COLLECT_AFTER_ANSWER: &str =
    "You answered before collecting these specialist reports, so that answer was not final. \
     Write your answer again, using the reports below.";
/// The same, for the collection made just before a context wrap-up reply.
const AUTO_COLLECT_BEFORE_WRAPUP: &str =
    "Specialist reports collected before finishing. Use them in your final answer.";
/// The same, for a report that arrived mid-turn and was handed over the moment
/// it did. Phrased as information rather than as an instruction to stop: the
/// model was in the middle of something when this landed, and most reports
/// change nothing about what it was doing.
const SPECIALIST_REPORT_ARRIVED: &str =
    "A specialist you started has finished and its report is above. Use it now if it changes \
     what you were about to do; otherwise carry on. Anything listed in `still_running` is still \
     working and will reach you the same way, so there is no need to wait for it. The report \
     names where each point came from: check a point by reading those lines, not the whole \
     file again.";

/// Synthetic tool name for the wrap-up valve's notice. Deliberately NOT
/// `__budget__`: Kitty suppresses that one (`bigtiny/stream.rs`) because the
/// step-budget nudge is internal bookkeeping the user has no stake in. Running
/// out of *context* is the opposite — it ends the turn early and the answer is
/// visibly shorter than it would have been, so the user needs told why.
const CONTEXT_BUDGET_TOOL: &str = "__context_budget__";

/// Injected as a system message on the one request that carries no tools.
///
/// It has three jobs and each clause earns its place: forbid tool calls (some
/// models emit one from habit even when none are offered, and any it emits are
/// discarded), demand brevity (`max_tokens` is clamped to at most
/// `WRAPUP_MAX_TOKENS_CEILING`, so an overrun is truncated mid-sentence), and
/// state what remains — that last part lands in the transcript, where the
/// summarizer folds it into the `current_task_state` memory slot and the user's
/// next turn picks it up after compaction has reclaimed room.
/// Room the pre-flight guard keeps for the reply itself. Smaller than the
/// wrap-up reserve on purpose: by the time the guard is deciding, the wrap-up
/// valve has already clamped `max_tokens` to at most
/// `WRAPUP_MAX_TOKENS_CEILING`, and the question is no longer "is there room
/// to work" but "will this request be rejected outright".
const PREFLIGHT_OUTPUT_FLOOR: i32 = 1024;

/// The model name a provider will actually use, for user-facing copy.
fn provider_model_for(
    router: &ProviderRouter,
    provider_id: &str,
    model_override: Option<&str>,
) -> String {
    router.resolve_model(provider_id, model_override)
}

const WRAPUP_SYSTEM_MESSAGE: &str =
    "[System: This conversation is close to the model's context limit, so no tools \
     are available for this reply and this is the final step of the turn. Do not \
     attempt any tool calls. Give the best answer you can from what you already \
     have, briefly and directly. If anything still needs checking, say plainly \
     what it is and that it will need a follow-up turn to verify.]";

/// The closing instruction of a turn rebuilt by `compaction::salvage_turn`.
const SALVAGE_INSTRUCTION: &str =
    "No tools are available for this reply, and it ends the turn. Answer the request \
     above now, as fully as what you learned allows: your notes and the reports above \
     are what you found. Say plainly what you did not get to check.";

/// The most a salvaged turn's answer may write: more than the wrap-up valve's
/// ceiling, since it is the turn's whole answer and the request is small.
const SALVAGE_MAX_TOKENS: i32 = 8192;

/// A turn that no longer fits `window`, rebuilt to half of it so the model
/// can still answer (`compaction::salvage_turn`). `None` when even that does
/// not fit (a system prompt bigger than the window).
fn salvage_request(
    messages: &[Value],
    window: i32,
    plan_position: Option<&str>,
) -> Option<(Vec<Value>, i32)> {
    let (out, n) = crate::agent::compaction::salvage_turn(
        messages,
        window / 2,
        plan_position,
        SALVAGE_INSTRUCTION,
    );
    (n.saturating_add(SALVAGE_MAX_TOKENS.min(window / 4)) <= window).then_some((out, n))
}

/// The same valve, fired because the run is nearly out of *time* rather than
/// out of context.
///
/// Three jobs, like `WRAPUP_SYSTEM_MESSAGE`, and one it does not have: restate
/// that a report is still owed. Running out of context ends a chat turn, where
/// the transcript itself is the deliverable; running out of time ends a
/// *delegate*, whose caller contracted for a structured answer and gets nothing
/// at all if the schema-constrained pass never runs. Naming `refusals` matters
/// for the same reason — the difference between a short honest report and a
/// short misleading one is whether the gaps are declared.
const DEADLINE_SYSTEM_MESSAGE: &str =
    "[System: You are nearly out of time for this task. Stop what you are doing now — do \
     not start anything else and do not attempt any tool calls. Report what you have \
     already found, in the answer shape you were given, and list everything you did not \
     get to under `refusals`. A short report delivered now is worth far more than a \
     complete one that arrives too late to be used.]";

/// How much of a run's wall-clock budget is held back for it to stop and write
/// its report.
///
/// The reserve exists because a delegate's *last* action is its most expensive:
/// `finalize_structured` re-sends the whole history with tools withdrawn, and
/// retries once on a rejected shape. Issuing that at the very end of the budget
/// is what made a finished run look like a timed-out one.
///
/// Sized for what the reserve actually has to pay for: a wrap-up reply, then
/// the final pass, which may run twice (a retry after a rejected shape, a cut-
/// off answer or a dropped connection) at up to `FINAL_PASS_MAX_TOKENS_FLOOR`
/// tokens each. Sixty seconds covered the old 4096-token pass on a hosted API
/// and not much else; on a self-hosted model at 30-40 tokens/s a single 8k
/// pass is several minutes, so the flat figure is two minutes and the fraction
/// (two fifths) keeps short budgets workable — a 60s delegate still gets 36s
/// of actual work.
const DEADLINE_WRAPUP_RESERVE: std::time::Duration = std::time::Duration::from_secs(120);
const DEADLINE_RESERVE_NUMERATOR: u32 = 2;
const DEADLINE_RESERVE_DIVISOR: u32 = 5;

/// The slice of `budget` held back for the report.
fn deadline_reserve(budget: std::time::Duration) -> std::time::Duration {
    DEADLINE_WRAPUP_RESERVE.min(budget * DEADLINE_RESERVE_NUMERATOR / DEADLINE_RESERVE_DIVISOR)
}

/// Output budget for the wrap-up reply. The floor keeps `max_tokens` a positive
/// integer Anthropic will accept even when the window is already overshot; the
/// ceiling is comfortably more than a closing paragraph while staying small
/// enough that the reply itself can't push the request over the limit.
const WRAPUP_MAX_TOKENS_FLOOR: i32 = 512;
const WRAPUP_MAX_TOKENS_CEILING: i32 = 2048;

/// Which of the two mutually exclusive budget interventions applies to an
/// iteration.
///
/// Extracted so the precedence decision is assertable in a test rather than
/// living implicitly in an `if/else if` that a later refactor could flatten
/// back into two independent `if`s — which is exactly the shape that would
/// reintroduce the incoherent state (offering `request_more_steps` on the same
/// request that withdraws every tool).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnMode {
    Normal,
    StepNudge,
    WrapUp(WrapUpReason),
}

/// Which exhausted resource ended the turn. Both withdraw every tool and take
/// the same final reply; they differ in what the model is told and in what the
/// user is shown, and conflating them produced a "close to the context limit"
/// notice on a run that had plenty of context and no time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrapUpReason {
    Context,
    Deadline,
}

/// Deadline outranks context exhaustion outranks the step nudge, always.
///
/// The two interventions contradict each other on the wire — the nudge's whole
/// purpose is to *append* `request_more_steps` to the tool list while wrap-up
/// *empties* it — and in prose, one saying "call request_more_steps to
/// continue" while the other says stop now. And even reconciled, granting 20
/// more *steps* is a non-answer when the exhausted resource is *context*: more
/// steps against a full window is precisely what this valve exists to prevent.
///
/// Note there is deliberately no `step > 0` guard on the wrap-up arm. The
/// condition is reachable at step 0, because `ContextBuilder` budgets against
/// the daemon-wide `max_context_tokens` while this checks the provider's own
/// window — so a provider with a smaller real window starts the turn already
/// over. Suppressing the valve there would convert a graceful degradation into
/// the hard provider 400 it exists to avoid. The same holds for the deadline
/// arm: a delegate handed a deadline that has already passed (a fan-out element
/// at the tail of a spent batch) should write what it can, not open a tool.
///
/// Time outranks context, in turn, for the reason context outranks the step
/// nudge: it is the exhaustion nothing can extend. A run out of context can at
/// least be continued in a fresh turn; a run out of time is about to be killed
/// by the orchestrator, and every token it spends between here and then is
/// spent on an answer nobody will receive.
fn decide_turn_mode(
    step: i64,
    wrapup_issued: bool,
    wrapup_due: bool,
    deadline_due: bool,
    budget_pending: bool,
) -> TurnMode {
    let step_due = budget_pending || (step > 0 && step % 20 == 0);
    if wrapup_issued {
        // Already fired once; the unconditional `break` in the completion
        // block is what normally ends the turn, this is the belt.
        if step_due {
            return TurnMode::StepNudge;
        }
        return TurnMode::Normal;
    }
    if deadline_due {
        TurnMode::WrapUp(WrapUpReason::Deadline)
    } else if wrapup_due {
        TurnMode::WrapUp(WrapUpReason::Context)
    } else if step_due {
        TurnMode::StepNudge
    } else {
        TurnMode::Normal
    }
}

/// The `request_more_steps` tool definition. Offered from the first
/// checkpoint to the end of the turn: adding it at step 20 and dropping it
/// at step 21, as before, changed the tool list (the head of every request)
/// twice per checkpoint, and each change missed the whole prompt cache.
fn budget_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": BUDGET_TOOL,
            "description": "Use for: continuing a task that still has work left, when the step checkpoint asks.\nNot for: a task that is done, or one you cannot move forward: give your answer instead.\nHow: say in two or three lines what is done and what remains, then call it with no arguments for 20 more steps.",
            "parameters": {"type": "object", "properties": {}}
        }
    })
}

/// What `request_more_steps` returns when called with no checkpoint asking.
const BUDGET_NOT_DUE: &str =
    "Not needed yet: keep working. The step checkpoint will ask when it is time.";

/// Synthetic tool result returned for `request_more_steps` so the transcript
/// keeps a valid `assistant(tool_calls) -> tool(result)` exchange instead of
/// ending on a bare assistant message (which providers reject or treat as
/// finished).
fn budget_grant_message(max_steps: i64) -> String {
    format!(
        "Granted {BUDGET_EXTENSION_STEPS} additional steps (step limit is now {max_steps}). \
         Continue with the task."
    )
}

/// What a tool call past the session's `max_tool_calls` gets instead of
/// running (`docs/CARTRIDGES.md` §5).
///
/// Worded exactly as the Harness's refusal reached the model: its runner
/// enforced the cap by denying the approval with the budget message, and this
/// loop prefixed the denial (see the `reject` arm of `execute_one_tool_call`).
/// A cartridge tuned there must see the same words here, so the prefix stays
/// even though no user is involved.
fn tool_cap_refusal(tool_name: &str, cap: u64) -> String {
    format!(
        "Tool {tool_name} was denied by the user: Tool-call budget reached ({cap}/{cap}). \
         Stop searching and complete your response now using the evidence already retrieved."
    )
}

/// Pure: which of a step's calls the tool-call cap refuses, in call order.
///
/// `counts[i]` says whether call `i` would reach a tool at all; one that
/// cannot (arguments the stream could not parse) fails on its own and, as in
/// the Harness, where only approved calls counted, does not spend the budget.
/// Calls of a parallel batch are taken in the order the model wrote them, so
/// the first ones run and the rest are refused. `used` carries the count
/// across the steps of one turn.
fn tool_cap_refusals(counts: &[bool], cap: Option<u64>, used: &mut u64) -> Vec<bool> {
    counts
        .iter()
        .map(|&counts| {
            if !counts {
                return false;
            }
            match cap {
                Some(cap) if *used >= cap => true,
                _ => {
                    *used += 1;
                    false
                }
            }
        })
        .collect()
}

/// Pure: how a wrap-up turn's output is persisted.
///
/// Tool calls are **stripped**, not paired with synthetic results. A model can
/// still emit one despite being offered none (habit, or a proxy injecting its
/// own list), and `save_messages` would write those `tool_calls` to the DB —
/// where, with no `tool` role following them, they are a hard 400 on the *next*
/// turn's first request. The "the model would have no memory of having tried"
/// argument that justifies keeping them in the step-budget branch does not
/// apply here: that branch `continue`s and the model gets another attempt in
/// the same turn, this one `break`s. Stripping is also the smaller write, which
/// matters when the whole reason we are here is that the history is too big.
///
/// The empty-content guard is not theoretical: strip the calls from a reply
/// that was *only* a tool call and the result is `{"content": ""}` with no
/// `tool_calls`, which several backends reject outright.
fn wrapup_persist_shape(text: &str, turn_tool_calls: &[ToolCall]) -> Value {
    let content = if text.trim().is_empty() {
        if turn_tool_calls.is_empty() {
            "[No reply: the turn ended at the context limit.]"
        } else {
            "[The turn ended at the context limit before this step could run.]"
        }
    } else {
        text
    };
    json!({ "role": "assistant", "content": content })
}

/// Best-effort budget for embedding the current user message at turn-start
/// recall. Bounds the latency tax of query grounding — a timeout degrades to
/// empty-vector (weight-only, still-capped) selection rather than a failure.
const AP_RECALL_EMBED_BUDGET_MS: u64 = 1500;

enum BudgetOutcome<T> {
    Done(T),
    TimedOut,
}

/// Run one memory engine's recall within [`AP_RECALL_EMBED_BUDGET_MS`].
/// Returns `TimedOut` when it ran out of time, which is logged and surfaced
/// in the UI Memory Inspector (`MemoryRecall` SSE).
async fn recall_within_budget<T>(
    engine: &str,
    session_id: &str,
    fut: impl std::future::Future<Output = T>,
) -> BudgetOutcome<T> {
    let started = std::time::Instant::now();
    // A user is waiting on this turn: its embeddings go ahead of background
    // memory work from every app (`embed_priority`).
    let fut = crate::embed_priority::interactive(fut);
    match tokio::time::timeout(Duration::from_millis(AP_RECALL_EMBED_BUDGET_MS), fut).await {
        Ok(v) => BudgetOutcome::Done(v),
        Err(_) => {
            tracing::warn!(
                engine,
                session_id,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "memory recall ran out of time; this turn has no {engine} memory"
            );
            BudgetOutcome::TimedOut
        }
    }
}

/// Ceiling on how long a paused tool call waits for `/approve` before it's
/// treated as denied. Matches `hitl::manager::MAX_PENDING_AGE` — the same
/// horizon the pending-action sweep already uses to decide an approval is
/// stale, so this doesn't introduce a second, inconsistent notion of "too
/// old". Without this, a tool call from a session with no live approver
/// (recipe/scheduled runs, or an interactive session whose user just never
/// responds) would wait on `Notify::notified()` forever.
const HITL_APPROVAL_TIMEOUT: Duration = Duration::from_secs(3600);

/// Consecutive steps calling the same tool before the model is reminded to
/// check whether it still needs it.
///
/// This replaced a hard block. Kitty's frontend used to *decline* the fifth
/// identical call outright, on the theory that a model repeating one tool is
/// stuck. That theory stopped holding once the lean readers and writers went
/// paged: `lean_file_read`, `lean_pdf_read_text` and `lean_doc_read_chunk`
/// are *designed* to be called once per window, so reading a long document
/// end to end is a legitimate run of a dozen identical-looking calls, and the
/// guard cut it off mid-document. The block also only ever fired on calls
/// that paused for approval, so it was inconsistent as well as wrong.
///
/// A nudge is the right shape for this: the failure it guards against is the
/// model not noticing it already has what it needs, and the fix for that is
/// telling it to look — not removing its ability to continue. A model that
/// genuinely needs the next chunk reads the note and carries on.
const REPEAT_TOOL_NUDGE_AFTER: u32 = 5;

/// A control message the daemon injects mid-conversation — a budget warning,
/// a wrap-up instruction, a step nudge, "now give me the answer".
///
/// **Role `user`, never `system`.** These land after an assistant or tool turn,
/// and a system message in a non-first position is not portable: Qwen-family
/// chat templates walk the transcript expecting `system` only at the head and
/// throw inside the Jinja when they meet a later one. llama-server surfaces
/// that from whichever layer notices first, so the same defect appears as
/// `Failed to initialize samplers: std::exception` on one build and
/// `While executing CallExpression at line 110` on another. Neither names a
/// system message; both read like a sampler or grammar fault, which is what
/// made this expensive to find.
///
/// Confirmed against two live llama-servers: the exact shapes these call sites
/// produce fail on a Qwen 27B host and succeed with nothing changed but the
/// role. A trailing `user` turn is accepted by every template, and it is also
/// the honest description of what these messages are — the caller speaking, not
/// a new system prompt.
fn control_message(content: impl Into<Value>) -> Value {
    // `_ephemeral: true` keeps internal notices out of SQLite (`save_messages`)
    // and marks them so we never pop the wrong message when removing them.
    json!({"role": "user", "content": content.into(), "_ephemeral": true})
}

fn control_message_tagged(content: impl Into<Value>, tag: &str) -> Value {
    json!({"role": "user", "content": content.into(), "_ephemeral": true, "_ephemeral_tag": tag})
}

/// Remove the most recent ephemeral control message matching `tag`, leaving
/// unrelated notices (such as `reasoning_exhausted`) intact.
fn pop_control_message(messages: &mut Vec<Value>, tag: &str) {
    if let Some(pos) = messages
        .iter()
        .rposition(|m| {
            m.get("_ephemeral").and_then(|v| v.as_bool()) == Some(true)
                && m.get("_ephemeral_tag").and_then(|v| v.as_str()) == Some(tag)
        })
    {
        messages.remove(pos);
    }
}

/// Remove the most recent ephemeral control message injected by this step.
#[allow(dead_code)]
fn pop_last_control_message(messages: &mut Vec<Value>) {
    if let Some(pos) = messages
        .iter()
        .rposition(|m| m.get("_ephemeral").and_then(|v| v.as_bool()) == Some(true))
    {
        messages.remove(pos);
    }
}

/// A cheap identity for a tool list: its names in order. Within a turn a
/// tool's schema does not change, so the names decide the encoded size.
fn tools_fingerprint(tools: &[Value]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for t in tools {
        t.get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut h);
    }
    tools.len().hash(&mut h);
    h.finish()
}

/// Tokens the tool definitions add to a request, counted once per distinct
/// list (`cache` is `(fingerprint, tokens)`).
fn schema_tokens(tools: &[Value], cache: &mut Option<(u64, i32)>) -> i32 {
    if tools.is_empty() {
        return 0;
    }
    let key = tools_fingerprint(tools);
    match *cache {
        Some((k, n)) if k == key => n,
        _ => {
            let n = tokens::count_text_tokens(&serde_json::to_string(tools).unwrap_or_default());
            *cache = Some((key, n));
            n
        }
    }
}

fn has_image(messages: &[Value]) -> bool {
    messages
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .any(|b| matches!(b["type"].as_str(), Some("image" | "image_url")))
}

/// A call's arguments as JSON, whether the provider sent them as an object
/// or as JSON text.
fn call_args(tc: &ToolCall) -> Value {
    tc.function
        .get("arguments")
        .and_then(|a| match a {
            Value::String(s) => serde_json::from_str(s).ok(),
            other => Some(other.clone()),
        })
        .unwrap_or(Value::Null)
}

/// The note appended to a tool result once the same tool has been called
/// `REPEAT_TOOL_NUDGE_AFTER` steps in a row.
fn repeat_tool_nudge(tool_name: &str, runs: u32) -> String {
    format!(
        "\n\n[note] You have called `{tool_name}` {runs} times in a row this turn. Before \
         calling it again, check whether the results above already answer the question — a \
         paged reader returns a document_id and a window, so what you need may already be in \
         hand, and lean_doc_search can find a specific passage without paging to it. If you \
         have what you need, stop calling this tool and continue with the task. If you \
         genuinely need the next chunk, carry on: this is a reminder, not a limit."
    )
}

/// A note on a failed call when the very same call (name and arguments)
/// already failed earlier in this turn: running it again cannot give a
/// different answer. In the A/B benchmark v3 made 58 calls straight after a
/// failure, many of them the same call again.
fn repeated_failure(
    failed: &mut HashMap<u64, u32>,
    tc: &ToolCall,
    result: &str,
) -> Option<String> {
    let failed_now = result.starts_with("[Tool '") || reports_tool_error(result);
    if !failed_now {
        return None;
    }
    let name = tc.function.get("name").and_then(|v| v.as_str()).unwrap_or("");
    // Keyed by a digest, so a turn of failing 30 KB writes does not keep
    // every argument alive until the turn ends.
    let key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut h);
        match tc.function.get("arguments") {
            Some(Value::String(a)) => a.hash(&mut h),
            Some(a) => a.to_string().hash(&mut h),
            None => {}
        }
        h.finish()
    };
    let times = failed.entry(key).or_insert(0);
    *times += 1;
    (*times >= 2).then(|| {
        format!(
            "\n\n[note] This exact `{name}` call has now failed {} times this turn. Running \
             it unchanged will fail again: change what you pass, or take another route.",
            *times
        )
    })
}

/// Counts the pages a web read takes the turn to, and carries the note on the
/// read that closes research (`agent::checkpoint`): enough pages, nothing
/// saved in `outputs/` yet.
fn research_note_at(
    web: &WebBudget,
    outputs: &crate::agent::checkpoint::OutputsWatch,
    tc: &ToolCall,
    result: &str,
    gate_pages: u32,
) -> Option<String> {
    let name = tc.function.get("name").and_then(|v| v.as_str()).unwrap_or("");
    // Only a scrape reads pages: decide that before parsing anything.
    if name != "lean_web_scrape"
        || result.starts_with("[Tool '")
        || result.starts_with("Not run: ")
        || reports_tool_error(result)
    {
        return None;
    }
    let args = call_args(tc);
    let pages = crate::agent::checkpoint::pages_in_call(name, &args);
    if pages == 0 {
        return None;
    }
    let (before, after) = web.add_pages(pages);
    crate::agent::checkpoint::research_closing_note_at(before, after, outputs, gate_pages)
}

/// Tells the reply's web budget what one call's whole result held, before it
/// is shortened for the conversation: what a search found, which pages a read
/// loaded. Returns the count a search that ran brings the reply to.
fn count_web_call(web: &WebBudget, tc: &ToolCall, result: &str) -> Option<u32> {
    let name = tc.function.get("name").and_then(|v| v.as_str()).unwrap_or("");
    if result.starts_with("[Tool '") || result.starts_with("Not run: ") {
        return None;
    }
    if crate::agent::web_budget::is_search(name) {
        return (!reports_tool_error(result)).then(|| web.count_search(result));
    }
    if name == "lean_web_scrape" {
        web.note_read(&crate::agent::checkpoint::urls_in_call(&call_args(tc)), result);
    }
    None
}

#[cfg(test)]
fn research_note(
    web: &WebBudget,
    outputs: &crate::agent::checkpoint::OutputsWatch,
    tc: &ToolCall,
    result: &str,
) -> Option<String> {
    research_note_at(
        web,
        outputs,
        tc,
        result,
        crate::agent::checkpoint::RESEARCH_GATE_PAGES,
    )
}

#[cfg(test)]
mod control_message_tests {
    use super::control_message;

    /// The whole point of the helper. A `system` role here is not a style
    /// preference — it is a request a Qwen-family chat template cannot render,
    /// and the error it produces names neither the role nor the message.
    #[test]
    fn control_messages_are_user_turns_not_system_turns() {
        let m = control_message("now answer");
        assert_eq!(
            m["role"], "user",
            "a mid-conversation system message is not portable"
        );
        assert_eq!(m["content"], "now answer");

        // Owned content goes through unchanged too — several call sites pass a
        // formatted String rather than a literal.
        let owned = control_message(String::from("budget exhausted"));
        assert_eq!(owned["role"], "user");
        assert_eq!(owned["content"], "budget exhausted");
    }
}

#[cfg(test)]
mod continuation_tests {
    use super::push_assistant;
    use serde_json::json;

    /// A reply cut off at the cap is continued in the same message, however
    /// many times: the request never ends in two assistant messages, which
    /// llama-server refuses with a 400.
    #[test]
    fn a_reply_cut_off_twice_stays_one_message() {
        let mut messages = vec![json!({"role": "user", "content": "critique this", "id": 7})];
        push_assistant(&mut messages, json!({"role": "assistant", "content": "Part one, "}));
        push_assistant(
            &mut messages,
            json!({"role": "assistant", "content": "part two, ", "_reasoning": "a"}),
        );
        push_assistant(
            &mut messages,
            json!({"role": "assistant", "content": "done.", "_reasoning": "b", "_model": "q"}),
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1]["content"], "Part one, part two, done.");
        assert_eq!(messages[1]["_reasoning"], "ab");
        assert_eq!(messages[1]["_model"], "q");
    }

    /// A continuation that ends in tool calls carries them on the one message.
    #[test]
    fn a_continuation_may_end_in_tool_calls() {
        let mut messages = vec![json!({"role": "user", "content": "go", "id": 1})];
        push_assistant(&mut messages, json!({"role": "assistant", "content": "Let me "}));
        let calls = json!([{"id": "c1", "type": "function", "function": {"name": "f"}}]);
        push_assistant(
            &mut messages,
            json!({"role": "assistant", "content": "check.", "tool_calls": calls}),
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1]["content"], "Let me check.");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "c1");
    }

    /// Anything else is a new message: after a tool call, after tool results,
    /// and after an assistant message already saved (a previous turn's).
    #[test]
    fn only_the_turns_own_open_reply_is_continued() {
        let calls = json!([{"id": "c1", "type": "function", "function": {"name": "f"}}]);
        let mut after_call = vec![json!({"role": "assistant", "content": "", "tool_calls": calls})];
        push_assistant(&mut after_call, json!({"role": "assistant", "content": "x"}));
        assert_eq!(after_call.len(), 2);

        let mut after_result = vec![json!({"role": "tool", "content": "r", "tool_call_id": "c1"})];
        push_assistant(&mut after_result, json!({"role": "assistant", "content": "x"}));
        assert_eq!(after_result.len(), 2);

        let mut saved = vec![json!({"role": "assistant", "content": "old", "id": 3})];
        push_assistant(&mut saved, json!({"role": "assistant", "content": "x"}));
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0]["content"], "old");
    }
}

#[cfg(test)]
mod repeat_nudge_tests {
    use super::repeat_tool_nudge;

    #[test]
    fn the_nudge_names_the_tool_and_does_not_forbid_another_call() {
        let note = repeat_tool_nudge("lean_pdf_read_text", 5);
        assert!(note.contains("lean_pdf_read_text"));
        assert!(note.contains('5'));
        // The whole point of replacing the old hard block: paging through a
        // long document is legitimate, so the note must leave that open.
        assert!(
            note.contains("carry on") && note.contains("not a limit"),
            "the nudge must not read as a prohibition: {note}"
        );
        // Its own lines, so it cannot be mistaken for the tool's own output.
        assert!(note.starts_with(
            "

[note]"
        ));
    }
}

/// A session's `(id, owner app, that app's default provider)`, cached per turn.
type ScopeEntry = (String, Option<String>, Option<String>);

/// Core agent loop: manages LLM turns, tool execution, HITL, and compaction.
/// Why a call waits for the user, as it is shown to them.
struct Pause {
    reason: Option<String>,
    escalated: bool,
    access: Option<String>,
    /// What to show instead of the arguments.
    card: Option<Value>,
}

pub struct AgentLoop {
    /// Used only to resolve which app owns the session being run, and
    /// that app's default provider. Provider selection is per-app now, and
    /// the loop is the layer that knows the session id.
    pool: sqlx::SqlitePool,
    router: Arc<ProviderRouter>,
    hitl: Arc<Mutex<HITLManager>>,
    mcp: Arc<MCPManager>,
    /// Keyed by HITL `action_id`; woken by the `/approve` route (once it
    /// exists) via `record_decision` + `notify_one()` so a paused tool call
    /// can resume. Shared with whatever owns this loop (see Phase G's `Agent`).
    hitl_notifies: Arc<DashMap<String, Arc<Notify>>>,
    context: ContextBuilder,
    stats: SessionStats,
    summarizer: Arc<SummarizerChain>,
    summarizer_cfg: SummarizerConfig,
    /// Pre-flight recall config (enabled/bm25 gate/token budgets). Passed
    /// through to both `preflight_recall` and post-turn `run_compaction`.
    memory_cfg: MemoryConfig,
    /// Shared daemon-wide recall counters (see `Agent::preflight`).
    preflight: Arc<PreflightCounters>,
    max_concurrent_tool_calls: usize,
    /// BigTiny's own app-data directory, where the grants file for Kitty's
    /// tool servers is written and whose key and databases no tool may touch
    /// (`sandbox::daemon_internal_path`). No longer allowed to every session:
    /// it holds every app's plugin home. Threaded
    /// through from `RunOptions::data_dir` rather than using
    /// `sandbox::CACHE_DIR` directly, so it respects `BIGTINY_DATA_DIR` /
    /// Kitty's consolidated data root instead of always being `~/.bigtiny`.
    cache_dir: String,
    /// Retry/failover policy for a failed `chat_completion` call. Was
    /// entirely dead config before — a transient provider error (timeout,
    /// 5xx, rate limit) ended the whole turn immediately with no retry, even
    /// though the router already tracks multiple providers by
    /// `fallback_priority` specifically to support this.
    fallback_cfg: FallbackConfig,
    /// See `sandbox::check_containment`'s `strict` parameter and
    /// `AgentConfig::sandbox_strict`.
    sandbox_strict: bool,
    /// Behavioral-memory engine. `None` when disabled.
    plugins: Arc<crate::plugins::PluginHost>,
    /// Pathway learning cadence (`learn_every_n` exchanges).
    pathway_cfg: PathwayConfig,
    /// The declarative factual-memory plugin, hosted per app.
    memorabilia: Arc<crate::plugins::MemorabiliaHost>,
    /// Sessions already warned about a pinned-provider mismatch (the
    /// `ModelFailover` notice at step 0). Shared with the daemon-lifetime
    /// `Agent` — this loop is rebuilt per turn, so the memory of "we already
    /// told the user" must outlive it. An entry is removed the moment the
    /// pinned provider resolves again, so a *new* mismatch appearance
    /// re-warns.
    provider_mismatch_warned: Arc<DashMap<String, ()>>,
    workspace_snapshots: Arc<DashMap<String, (String, String)>>,
    /// The chat folder each session of this turn works in
    /// (`sandbox::tool_scope`), set where the allowed set is built and handed
    /// to Kitty's tool servers with every call.
    chat_scopes: DashMap<String, String>,
    /// The turn's tool list has the tools that open a saved page
    /// (`sandbox::DOCS_TOOLS`), so a scrape may save one. Set per turn in
    /// `run_inner`, once the list is settled.
    offers_docs: bool,
    /// Ids of this turn's calls that failed, stored with their results
    /// (`messages.tool_failed`) so a chat loaded later shows them as failed.
    failed_call_ids: dashmap::DashSet<String>,
    background_tasks: Arc<DashMap<String, Vec<tokio::task::AbortHandle>>>,
    /// The tool names this turn may call, or `None` for "everything the
    /// owning app can see" — the ordinary chat case.
    ///
    /// Set from session metadata at the top of `run_inner`, which is safe
    /// because a loop is built fresh per turn (`Agent::build_loop`) and holds
    /// no session state between them. It is a field rather than an argument
    /// because the enforcement point is `execute_one_tool_call`, five frames
    /// below the only place that can read the session's metadata.
    tool_allow: Option<std::collections::HashSet<String>>,
    /// The user switched specialists off for this chat: the delegate tools are
    /// withheld from its tool list, and a call to one anyway (from a stale
    /// prompt or plain invention) is refused at dispatch. Set per turn in
    /// `run_inner`, like `tool_allow`.
    specialists_off: bool,
    /// Whether a tool call that would need human approval is refused outright
    /// instead of pausing for one. Set per session; see `run_inner`.
    hitl_auto_reject: bool,
    /// The run's allow-list names `lean_shell_ro` but not `lean_shell`: the
    /// shell is offered for reads only (`agent::shell_scope`). Set per turn
    /// in `run_inner`, like `tool_allow`.
    shell_reads_only: bool,
    /// What this turn's model may do with the app's tools (`agent::access`).
    /// `None`: not limited. Set per turn in `run_inner`, and again where
    /// `run_tool_loop` settles which provider answers.
    access: Option<bigtiny2_protocol::AccessPolicy>,
    /// The provider this turn's tools, folders and memory were settled for,
    /// in `run_inner`. `None`: none was healthy then.
    started_on: Option<String>,
    /// Where this session's shell commands may go without asking
    /// (`agent::shell_scope::session_scope`). Set per turn in `run_inner`.
    shell_scope: Option<shell_policy::Scope>,
    /// How this turn's model calls queue for the provider. Interactive by
    /// default; a detached run (job, schedule, specialist) sets `Background` so
    /// a user waiting on a chat message never sits behind a batch.
    ///
    /// Was hardcoded `Interactive` at the one `chat_completion` site, which
    /// silently contradicted both `routes::jobs`' own comment and API.md — so
    /// every job competed with live chat at full priority.
    priority: crate::provider::queue::Priority,
    /// Where approvals this turn waits on are also announced, so the owning
    /// app hears about them even with no stream of its own open for this
    /// session (a chat it switched away from, a scheduled run). `None` only in
    /// loops built without an `Agent`, i.e. some tests.
    app_events: Option<Arc<crate::server::app_events::AppEvents>>,
    /// How long a paused tool call waits for `/approve`. The hour-long
    /// default, unless the session's metadata sets `hitl_timeout_secs` (a
    /// scheduled run waits ten minutes, then carries on without the tool).
    hitl_timeout: Duration,
    /// Per-app decision models (`crate::decider`). `None` in loops built
    /// without an `Agent` (some tests), which behave as if no app had one.
    decider: Option<Arc<crate::decider::DeciderHub>>,
    google: Option<Arc<crate::google::GoogleHub>>,
    /// This turn's chat held something from Google when the turn began.
    google_marked: bool,
    /// This turn has sent, shared or trashed something at Google, or may
    /// have. Another provider's model must not take it from there: it could
    /// do it again.
    google_reached_others: std::sync::atomic::AtomicBool,
    /// Changes at Google are made one after the other: what the user is asked
    /// about must not be changed by the next call while they read it.
    /// Holds when one of its questions last went unanswered.
    google_change: tokio::sync::Mutex<Option<std::time::Instant>>,
    /// Questions about reading at Google come one after the other too, since an
    /// answer may cover the next. Holds when one last went unanswered.
    google_question: tokio::sync::Mutex<Option<std::time::Instant>>,
    /// The model at work, as a question about Google names it.
    google_asker: std::sync::Mutex<String>,
    /// Per-app automatic approval (`agent::approval_policy`).
    approval_policies: Option<Arc<crate::agent::approval_policy::ApprovalPolicies>>,
    /// The session's owner and that app's default provider, read once per
    /// turn (a loop is built per turn): they were looked up five times or
    /// more on every turn. `(session_id, owner, app default)`.
    scope_cache: std::sync::Mutex<Option<ScopeEntry>>,
    /// The previous user message, read once per turn for both memory
    /// engines' recalls (see `previous_user_message`).
    previous_user_cache: tokio::sync::OnceCell<Option<String>>,
    /// This turn's tool gate, when the app has tool gating on. Set in
    /// `run_inner`; read at dispatch (the safety valve, and recording a group
    /// whose hidden tool was called anyway) and at each step (a group loaded
    /// mid-turn joins the tool list from the next model call).
    gate: Option<Arc<TurnGate>>,
    /// What Memorabilia showed this turn (`(query_event_id, item_ids)`), set
    /// at turn start and read at turn end to report which items the model
    /// used (`Engine::record_use`): reinforcement follows use, not display.
    memorabilia_shown: Option<(String, Vec<String>)>,
    /// Which active Adaptive Pathway directives fired on the current turn
    /// (`challenge`, `tension`, `worth_testing`, `fresh_angle`), read at turn
    /// end to log whether the assistant reply engaged with them.
    pathway_fired_signals: Vec<adaptive_pathway::engine::FiredSignal>,
}

/// Returns a picture, so it is only for models that take them.
const READ_IMAGE_TOOL: &str = "lean_read_image";

/// One turn's tool gate: the catalog, the ungated tool list it filters, and the
/// chat's [`tool_gate::GateState`] as it stands.
struct TurnGate {
    catalog: Vec<crate::decider::ToolGroup>,
    all_tools: Vec<ToolDefinition>,
    state: std::sync::Mutex<tool_gate::GateState>,
    /// A group was loaded mid-turn; rebuild the offered list before the next
    /// model call.
    dirty: std::sync::atomic::AtomicBool,
    /// Changing the list would cost too much now: see `tool_gate`'s third
    /// rule. Follows the chat's size and what its replies report.
    costly: std::sync::atomic::AtomicBool,
    /// The list differs from the one the chat's last call was sent with.
    changed: std::sync::atomic::AtomicBool,
    app_id: String,
}

/// What came of asking for a group.
enum GroupLoad {
    Unknown,
    /// In the tool list already.
    Listed,
    /// Joins the list at the next step.
    Joins(tool_gate::GateState),
    /// To be called through `use_tool`; the list stays as it is.
    Called(tool_gate::GateState),
}

impl TurnGate {
    /// The tools to offer for the current state: the ungated list filtered to
    /// the loaded groups, plus the safety valve, in name order.
    fn offered(&self) -> Vec<ToolDefinition> {
        let loaded = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .groups
            .clone();
        let mut tools = self.all_tools.clone();
        tool_gate::filter(&mut tools, &self.catalog, &loaded);
        tools.push(tool_gate::load_group_tool(&self.catalog));
        tools.push(tool_gate::use_tool());
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        tools
    }

    /// Give the model `group`: in the tool list, or, when changing that is
    /// costly, by definition only.
    fn load(&self, group: &str) -> GroupLoad {
        use std::sync::atomic::Ordering::SeqCst;
        if !tool_gate::gateable(&self.catalog)
            .iter()
            .any(|g| g.name == group)
        {
            return GroupLoad::Unknown;
        }
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.groups.contains(group) {
            return GroupLoad::Listed;
        }
        if self.costly.load(SeqCst) {
            st.called.insert(group.to_string());
            return GroupLoad::Called(st.clone());
        }
        st.called.remove(group);
        st.groups.insert(group.to_string());
        self.dirty.store(true, SeqCst);
        GroupLoad::Joins(st.clone())
    }

    /// The tools of one group.
    fn tools_of<'a>(&'a self, group: &'a str) -> impl Iterator<Item = &'a ToolDefinition> {
        self.all_tools.iter().filter(move |t| {
            tool_gate::group_of(&self.catalog, &t.name).is_some_and(|g| g.name == group)
        })
    }

    /// `messages` with calls to unlisted tools as the model wrote them, or
    /// `None` when there are none.
    fn as_written(&self, messages: &[Value]) -> Option<Vec<Value>> {
        let groups = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .groups
            .clone();
        tool_gate::rewrap_calls(messages, |name| {
            tool_gate::group_of(&self.catalog, name).is_none_or(|g| groups.contains(&g.name))
        })
    }
}

struct PathwayRecallInfo {
    ap_hints: Option<String>,
    thought_seed: Option<String>,
    challenge: Option<String>,
    signals: Vec<adaptive_pathway::engine::FiredSignal>,
    status: &'static str,
}

impl PathwayRecallInfo {
    fn disabled() -> Self {
        Self::empty("disabled")
    }

    /// Nothing injected, for `status`.
    fn empty(status: &'static str) -> Self {
        Self {
            ap_hints: None,
            thought_seed: None,
            challenge: None,
            signals: Vec::new(),
            status,
        }
    }
}

struct MemorabiliaRecallInfo {
    recalled: Option<memorabilia::recall::Recalled>,
    status: &'static str,
}

impl MemorabiliaRecallInfo {
    fn disabled() -> Self {
        Self {
            recalled: None,
            status: "disabled",
        }
    }
}

impl AgentLoop {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        router: Arc<ProviderRouter>,
        hitl: Arc<Mutex<HITLManager>>,
        mcp: Arc<MCPManager>,
        hitl_notifies: Arc<DashMap<String, Arc<Notify>>>,
        context: ContextBuilder,
        stats: SessionStats,
        summarizer: Arc<SummarizerChain>,
        summarizer_cfg: SummarizerConfig,
        memory_cfg: MemoryConfig,
        preflight: Arc<PreflightCounters>,
        max_concurrent_tool_calls: usize,
        cache_dir: String,
        fallback_cfg: FallbackConfig,
        sandbox_strict: bool,
        plugins: Arc<crate::plugins::PluginHost>,
        pathway_cfg: PathwayConfig,
        memorabilia: Arc<crate::plugins::MemorabiliaHost>,
        provider_mismatch_warned: Arc<DashMap<String, ()>>,
        workspace_snapshots: Arc<DashMap<String, (String, String)>>,
        background_tasks: Arc<DashMap<String, Vec<tokio::task::AbortHandle>>>,
        pool: sqlx::SqlitePool,
    ) -> Self {
        Self {
            pool,
            router,
            hitl,
            mcp,
            hitl_notifies,
            context,
            stats,
            summarizer,
            summarizer_cfg,
            memory_cfg,
            preflight,
            max_concurrent_tool_calls,
            cache_dir,
            fallback_cfg,
            sandbox_strict,
            plugins,
            pathway_cfg,
            memorabilia,
            provider_mismatch_warned,
            workspace_snapshots,
            chat_scopes: DashMap::new(),
            offers_docs: false,
            failed_call_ids: dashmap::DashSet::new(),
            background_tasks,
            tool_allow: None,
            specialists_off: false,
            hitl_auto_reject: false,
            shell_reads_only: false,
            access: None,
            started_on: None,
            shell_scope: None,
            priority: crate::provider::queue::Priority::Interactive,
            app_events: None,
            hitl_timeout: HITL_APPROVAL_TIMEOUT,
            decider: None,
            google: None,
            google_marked: false,
            google_reached_others: Default::default(),
            google_change: Default::default(),
            google_question: Default::default(),
            google_asker: Default::default(),
            approval_policies: None,
            scope_cache: std::sync::Mutex::new(None),
            previous_user_cache: tokio::sync::OnceCell::new(),
            gate: None,
            memorabilia_shown: None,
            pathway_fired_signals: Vec::new(),
        }
    }

    /// Give this loop the per-app automatic approval policies.
    pub fn with_approval_policies(
        mut self,
        policies: Arc<crate::agent::approval_policy::ApprovalPolicies>,
    ) -> Self {
        self.approval_policies = Some(policies);
        self
    }

    /// Whether the decision model's shell screen, when the app has it on,
    /// flags `command`. Not asked in a chat with something from Google in it,
    /// whose commands may hold some of that: there, running a program always
    /// asks the user anyway (`crate::google::guard`).
    async fn screened(&self, session_id: &str, caller_app: &str, command: &str) -> bool {
        match &self.decider {
            Some(hub) if !self.holds_google(session_id) => {
                crate::decider::shell_screen::screen(hub, caller_app, command)
                    .await
                    .is_some_and(|v| v.flagged)
            }
            _ => false,
        }
    }

    /// Whether `caller_app`'s policy approves this call without a pause:
    /// its paths are inside the session's folders, its command is not one
    /// the app calls sensitive, and the decision model's shell screen (when
    /// the app has it on) does not flag it.
    async fn auto_approved(
        &self,
        session_id: &str,
        caller_app: &str,
        args: &Value,
        allowed_dirs: &[String],
        shell: Option<&shell_policy::Judgement>,
    ) -> bool {
        let Some(policies) = &self.approval_policies else {
            return false;
        };
        let Some(policy) = policies.for_app(caller_app).await else {
            return false;
        };
        match policy.allows(args, allowed_dirs, shell) {
            None => false,
            Some(None) => true,
            Some(Some(command)) => !self.screened(session_id, caller_app, command).await,
        }
    }

    /// Whether a call that needs nobody's word for its paths is also free of
    /// what always needs it: a command the app calls sensitive, or one the
    /// decision model's shell screen flags (asked only of one that is not a
    /// known read, as in `auto_approved`).
    async fn command_is_safe(
        &self,
        session_id: &str,
        caller_app: &str,
        args: &Value,
        shell: Option<&shell_policy::Judgement>,
    ) -> bool {
        let Some(command) = crate::agent::approval_policy::ApprovalPolicy::command(args) else {
            return true;
        };
        if let Some(policies) = &self.approval_policies {
            if let Some(policy) = policies.for_app(caller_app).await {
                if policy.is_sensitive_shell(args) {
                    return false;
                }
            }
        }
        if shell.is_some_and(|j| j.kind == shell_policy::Kind::Read) {
            return true;
        }
        !self.screened(session_id, caller_app, command).await
    }

    /// Give this loop the per-app decision models.
    pub fn with_google(mut self, hub: Option<Arc<crate::google::GoogleHub>>) -> Self {
        self.context.no_learn_replies = hub.as_ref().map(|h| h.marks());
        self.google = hub;
        self
    }

    pub fn with_decider(mut self, hub: Arc<crate::decider::DeciderHub>) -> Self {
        self.decider = Some(hub);
        self
    }

    /// Announce this loop's approval pauses on the per-app event stream too.
    pub fn with_app_events(mut self, hub: Arc<crate::server::app_events::AppEvents>) -> Self {
        self.app_events = Some(hub);
        self
    }

    pub fn pool(&self) -> &SqlitePool {
        self.context.pool()
    }

    /// Main entry point: run the agent loop for one user message. Deltas are
    /// streamed out over `event_tx` rather than a callback, since tool calls
    /// now run concurrently and a cloned channel sender is what's safely
    /// shareable across `join_all`'d futures.
    pub async fn run(
        &mut self,
        session_id: &str,
        user_message: &str,
        event_tx: mpsc::UnboundedSender<SSEEvent>,
        provider_override: Option<&str>,
        images: Option<Vec<Value>>,
        priority: crate::provider::queue::Priority,
    ) {
        self.priority = priority;
        self.run_inner(
            session_id,
            user_message,
            &event_tx,
            provider_override,
            images,
        )
        .await;
    }

    async fn run_inner(
        &mut self,
        session_id: &str,
        user_message: &str,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
        provider_override: Option<&str>,
        images: Option<Vec<Value>>,
    ) {
        let pool = self.context.pool().clone();
        let session = match sessions::get_session(&pool, session_id).await {
            Ok(Some(s)) => s,
            _ => {
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::Error,
                    content: Some(format!("Session {} not found", session_id)),
                    error_message: Some(format!("Session {} not found", session_id)),
                    session_id: Some(session_id.to_string()),
                    is_last: true,
                    ..Default::default()
                });
                return;
            }
        };

        let mut metadata: Value = session
            .metadata
            .as_ref()
            .and_then(|m| serde_json::from_str(m).ok())
            .unwrap_or(json!({}));
        // What this turn's provider lets its model do. Before anything reads
        // the metadata: a policy takes memory, specialists or another working
        // folder out of this turn's copy of it.
        let resolved_provider_id = {
            let wanted = provider_override
                .or_else(|| metadata.get("provider").and_then(|v| v.as_str()))
                .map(String::from);
            self.resolve_provider(session_id, wanted.as_deref())
                .await
                .ok()
        };
        self.access = crate::agent::access::for_session(
            &metadata,
            resolved_provider_id
                .as_deref()
                .and_then(|p| self.router.access(p)),
        );
        if let Some(policy) = &self.access {
            crate::agent::access::apply_to_session(policy, &mut metadata);
        }
        self.started_on = resolved_provider_id.clone();
        // The learn pass also runs over chats left idle, from the messages
        // alone: each one says whether it may be learned from, as it is saved,
        // so a turn stopped half-way is covered too.
        self.context.no_learn = self
            .access
            .as_ref()
            .is_some_and(|p| p.is_off(bigtiny2_protocol::access::MEMORY));
        self.google_marked = crate::google::is_marked(&metadata);
        *self.google_reached_others.get_mut() = false;
        if let Some(hub) = &self.google {
            hub.load_mark(session_id, &metadata);
        }
        let metadata = metadata;

        let persona_override = metadata.get("persona_override").and_then(|v| v.as_str());
        let effective_provider: Option<String> =
            provider_override.map(String::from).or_else(|| {
                metadata
                    .get("provider")
                    .and_then(|v| v.as_str().map(String::from))
            });
        // `filter(|m| !m.is_empty())`: `activate_provider` stamps
        // `models.first().cloned().unwrap_or_default()`, so a profile with no
        // discovered models writes `"model": ""` into session metadata. Without
        // this filter that empty string is a *successful* override — it wins
        // over the provider's configured model and goes out as an empty
        // `model` field on the wire. An empty pin is no pin; treat it as absent
        // so the provider's own default applies.
        let model_override = metadata
            .get("model")
            .and_then(|v| v.as_str())
            .filter(|m| !m.trim().is_empty());

        // The chat's own folder under Kitty's tool servers, and nothing that
        // other chats share (`sandbox::CHAT_STORE_SERVERS`).
        let chat_scope = crate::agent::sandbox::tool_scope(&metadata, session_id);
        let owner = self.app_scope(session_id).await.0;
        let chat_stores = match owner.as_deref() {
            Some(app_id) => self.mcp.chat_store_dirs(app_id, &chat_scope),
            None => Vec::new(),
        };
        self.chat_scopes.insert(session_id.to_string(), chat_scope);
        let allowed_dirs = allowed_dirs_for_session(&metadata, &chat_stores);
        // The shell's scope: the same folders split by what they allow, the
        // app's read setting and protected folders, and the engine's own.
        let (read_anywhere, protected_extra) = match (owner.as_deref(), &self.approval_policies) {
            (Some(app_id), Some(policies)) => match policies.for_app(app_id).await {
                Some(p) => (
                    p.config.shell_read_scope
                        == crate::agent::approval_policy::ShellReadScope::Anywhere,
                    p.config.protected_paths.clone(),
                ),
                None => (false, Vec::new()),
            },
            _ => (false, Vec::new()),
        };
        // A provider with its own level for reading outside decides that
        // instead of the app-wide setting.
        let read_anywhere = read_anywhere
            && !self
                .access
                .as_ref()
                .is_some_and(|p| p.level(bigtiny2_protocol::access::READ_FILES).is_some());
        self.shell_scope = Some(crate::agent::shell_scope::session_scope(
            &metadata,
            &chat_stores,
            read_anywhere,
            &protected_extra,
            &self.cache_dir,
        ));
        // Hand the same set to the bundled stdio tool servers.
        //
        // Those enforce a boundary of their own as defense-in-depth, and it is
        // resolved from their environment — which, for a process shared by
        // every session and spawned once, cannot know about this session's
        // attached files or chosen working folders. Without this the two gates
        // disagree: the daemon allows the session's chat directory, the tool
        // refuses it as outside its own home, and the model is left unable to
        // open a file the user just attached. See `mcp::kitty_grants`.
        if let (Some(app_id), false) = (owner.as_deref(), self.cache_dir.is_empty()) {
            let cache_dir = self.cache_dir.clone();
            let app_id = app_id.to_string();
            let grant_session = session_id.to_string();
            let dirs = allowed_dirs.clone();
            let _ = tokio::task::spawn_blocking(move || {
                crate::mcp::kitty_grants::publish_session(
                    std::path::Path::new(&cache_dir),
                    &app_id,
                    &grant_session,
                    &dirs,
                );
            })
            .await;
        }
        let chat_dir = metadata.get("chat_dir").and_then(|v| v.as_str());
        let cwd = metadata.get("cwd").and_then(|v| v.as_str());

        // Orientation block for the prompt head. Rebuilt only when this
        // session's working directory differs from the one the cached listing
        // describes — see `Agent::workspace_snapshots`.
        let cached_snapshot = cwd.and_then(|dir| {
            self.workspace_snapshots
                .get(session_id)
                .filter(|hit| hit.0 == dir)
                .map(|hit| hit.1.clone())
        });
        let workspace_snapshot: Option<String> = match (cached_snapshot, cwd) {
            (Some(hit), _) => Some(hit),
            (None, Some(dir)) => {
                // After a restart, the listing this chat's prompt already
                // starts with: a fresh one would differ, and the provider
                // would read the whole chat again.
                let stored = sessions::workspace_snapshot(&pool, session_id, dir)
                    .await
                    .unwrap_or_default();
                let rendered = match stored {
                    Some(block) => Some(block),
                    None => {
                        // A directory walk: off the async thread, since a cold
                        // or network folder can take a while to list.
                        let owned = dir.to_string();
                        let block = tokio::task::spawn_blocking(move || {
                            crate::agent::context::workspace_snapshot::block(&owned)
                        })
                        .await
                        .ok()
                        .flatten();
                        if let Some(b) = &block {
                            if let Err(e) =
                                sessions::set_workspace_snapshot(&pool, session_id, dir, b).await
                            {
                                tracing::debug!("could not keep the folder listing: {e}");
                            }
                        }
                        block
                    }
                };
                if let Some(r) = &rendered {
                    self.workspace_snapshots
                        .insert(session_id.to_string(), (dir.to_string(), r.clone()));
                }
                rendered
            }
            (None, None) => None,
        };

        // Only this app's own MCP servers, plus the shared pool. An
        // unresolvable owner falls through to `""`, which matches no private
        // server and so yields the shared pool alone -- a scheduled run on an
        // unexpected session keeps working with shared tools rather than
        // either failing or seeing everyone's.
        let tool_scope = owner.clone().unwrap_or_default();
        // Right after the engine's start, servers may still be connecting.
        self.mcp.wait_for_start().await;
        let mut active_tools: Vec<ToolDefinition> = self.mcp.list_tools_for_app(&tool_scope);

        // Per-run narrowing, on top of the per-app scope above. A specialist
        // gets only the tools its definition names; an ordinary chat turn has
        // no list and keeps everything.
        //
        // Filtering here shapes what the model is *offered*. It is not the
        // enforcement point — a model can name a tool it was never shown, so
        // `execute_one_tool_call` checks the same list again at dispatch. Both,
        // deliberately: the filter is what makes the restriction cheap (a
        // narrower prompt), the check is what makes it true.
        self.tool_allow = parse_tool_allow(&metadata);
        // `lean_shell_ro` in the list is the shell for reads only.
        self.shell_reads_only = self
            .tool_allow
            .as_mut()
            .is_some_and(crate::agent::shell_scope::normalize_allow);
        // A detached run — a specialist, a job, a scheduled turn — has no user
        // attached to answer an approval prompt. The bounded wait below is an
        // hour, which is not a hang but is indistinguishable from one to a
        // caller waiting on the result, and it is an hour *per tool call*. Such
        // a run refuses instead, immediately, and reports the refusal in its
        // own answer.
        self.hitl_auto_reject = metadata
            .get("hitl_policy")
            .and_then(|v| v.as_str())
            .is_some_and(|p| p == "auto_reject");
        self.hitl_timeout = hitl_timeout_from(&metadata);
        if let Some(allow) = self.tool_allow.as_ref() {
            let before = active_tools.len();
            active_tools.retain(|t| allow.contains(&t.name) || t.name == BUDGET_TOOL);
            tracing::debug!(
                session_id,
                before,
                after = active_tools.len(),
                "tool set narrowed by the session's allow-list"
            );
        }
        self.specialists_off = specialists_disabled(&metadata);
        withhold_debate_tool(&mut active_tools, &metadata);
        withhold_tidy_tools(&mut active_tools, &metadata);
        withhold_schedule_tools(&mut active_tools, &metadata);
        withhold_ssh_tools(&mut active_tools, &metadata);
        let withheld = withhold_specialist_tools(&mut active_tools, &metadata);
        if withheld > 0 {
            tracing::debug!(session_id, withheld, "specialists are off for this chat");
        }
        if let Some(policy) = &self.access {
            let before = active_tools.len();
            active_tools.retain(|t| {
                let origin = self.mcp.origin_of(&t.server_id);
                !crate::agent::access::withheld(policy, &t.name, &origin)
            });
            tracing::debug!(
                session_id,
                withheld = before - active_tools.len(),
                "tools the provider's permissions switch off"
            );
        }
        // Google's: only with an account and a service this model may use.
        if active_tools
            .iter()
            .any(|t| crate::google::tools::is_ours(&t.name))
        {
            let (app, _) = self.app_scope(session_id).await;
            let accounts = match (&self.google, app) {
                (Some(hub), Some(app))
                    if crate::google::tools::allows_any(self.access.as_ref()) =>
                {
                    hub.accounts(&app).await
                }
                _ => Vec::new(),
            };
            let offered = crate::google::tools::offered(
                self.access.as_ref(),
                &accounts,
                self.hitl_auto_reject,
            );
            active_tools.retain(|t| {
                !crate::google::tools::is_ours(&t.name)
                    || offered.contains(t.name.as_str())
                    || self.mcp.origin_of(&t.server_id) != crate::agent::access::Origin::Bundled
            });
        }
        let mut active_tools = active_tools;

        // The active provider's own `context_length` (Settings → Providers →
        // Advanced) wins over the daemon-wide `token_management.max_context_tokens`
        // default when set — same override `context_length` uses below for the
        // post-turn compaction check. `.ok()` here (rather than surfacing "no
        // healthy providers" as an error) is deliberate: this is a soft budget
        // hint for context assembly, not the point where an unresolvable
        // provider should abort the turn — `run_tool_loop`'s own
        // `get_provider_id` call does that properly a few lines of control flow
        // later. Resolved once, at the top, and reused by the pathway-recall
        // path-pick below, which also needs to know which provider/model is
        // active.
        if let Some(pid) = resolved_provider_id.as_deref() {
            if !self.router.takes_images(pid) {
                active_tools.retain(|t| t.name != READ_IMAGE_TOOL);
            }
        }
        let context_tokens_override = match resolved_provider_id.as_deref() {
            Some(pid) => {
                let model = self.model_for(pid, effective_provider.as_deref(), model_override);
                let ratio = self.router.calibration.ratio(&pool, pid, &model).await;
                self.router
                    .context_length(pid)
                    .map(|n| calibration::to_ours(n, ratio))
            }
            None => None,
        };

        // Turn-end work from the previous message (compaction, a title, the
        // learn pass) keeps running. It used to be aborted here, and a chat
        // whose messages came quickly could put it off for ever. Each has its
        // own lock against a second pass, and on a server that answers one
        // request at a time it gives way to this turn (`wait_for_turns`,
        // `preempt_signal`).

        // Adaptive Pathway turn-start hook: in-process recall so the model
        // sees learned behavioral beliefs *before* picking tools this turn.
        // Cache-aware by construction: exactly one of `ap_hints`/`thought_seed`
        // is ever `Some` (see `pathway_recall`'s doc comment) and each is
        // injected into the tail region — `ap_hints` right before the new
        // user message, `thought_seed` right after it — never into the
        // stable head, and a disabled engine (or a turn with no beliefs)
        // produces `(None, None)`, i.e. zero delta to the prompt (the
        // byte-identity regression test in `context/builder.rs` guards
        // this).
        //
        // None of the three run for a delegate. Its "user message" is another
        // model's request, so recalling the user's beliefs against it, or
        // their compacted history, is a prompt cost (and on a self-hosted
        // host, an embedding call) with nothing to find.
        let delegate = is_delegate(&metadata);
        let no_memory = memory_off(&metadata);
        // Cleared before the lookups below borrow `self`.
        self.memorabilia_shown = None;
        self.pathway_fired_signals.clear();
        // Strip inlined attachments/file lists so both memory engines embed the
        // user's actual question (and hit `SharedEmbedCache` with identical text).
        // The same goes for the prompt an app wraps the question in.
        let own_words = match crate::agent::user_text::tag_in(&metadata) {
            Some(tag) => crate::agent::user_text::own_words(user_message, &tag),
            None => user_message,
        };
        let recall_query = crate::agent::memorabilia_harvest::strip_turn_attachments(own_words);
        let recall = async {
            match &resolved_provider_id {
                _ if no_memory => PathwayRecallInfo::disabled(),
                Some(pid) => {
                    let model = self.router.resolve_model(pid, model_override);
                    self.pathway_recall(session_id, &recall_query, pid, &model)
                        .await
                }
                None => PathwayRecallInfo::disabled(),
            }
        };
        // The tool gate asks its question alongside recall, so it adds no
        // latency of its own. Never for a delegate (its run has its own
        // allow-list, or none) or a run with an allow-list, which wins.
        let gate = async {
            if delegate || self.tool_allow.is_some() {
                return None;
            }
            self.compute_tool_gate(
                session_id,
                &session,
                &metadata,
                user_message,
                resolved_provider_id.as_deref().unwrap_or(""),
                model_override,
                &tool_scope,
                &active_tools,
            )
            .await
        };
        // Memorabilia turn-start hook: its compact summary+index rides the
        // same tail `system`-block channel as `ap_hints` (both plugins may be
        // on), so the stable head stays byte-identical and no `build_messages`
        // signature changes. `None`+`None` is still zero prompt delta.
        let mem = async {
            match &resolved_provider_id {
                _ if no_memory => MemorabiliaRecallInfo::disabled(),
                Some(_) => self.memorabilia_recall(session_id, &recall_query).await,
                None => MemorabiliaRecallInfo::disabled(),
            }
        };
        // Pre-flight memory recall ("the detour"): best-effort FTS5 lookup
        // over the session's *already-compacted* history, gated by recall
        // intent, injected into the tail region (like `ap_hints`) so the
        // stable head stays byte-identical. Any miss/disabled/error yields
        // `None` → zero delta to the prompt; the counter drops are the only
        // side effect.
        let preflight = async {
            if delegate {
                None
            } else {
                self.preflight_recall(session_id, &recall_query, session.compacted_through_rowid)
                    .await
            }
        };
        // Independent lookups, so they run together: one after another, each
        // with its own budget, they could hold the request back several
        // seconds before it was sent.
        let recall_started = std::time::Instant::now();
        let (pw_info, gate, mem_info, preflight_recalled) =
            tokio::join!(recall, gate, mem, preflight);
        if let Some(gate) = gate {
            active_tools = gate.offered();
            self.gate = Some(Arc::new(gate));
        }
        let active_tools = active_tools;
        self.offers_docs = crate::agent::sandbox::offers_docs(&active_tools);

        let pathway_status = pw_info.status;
        let pathway_trace_text = pw_info.ap_hints.clone().or_else(|| pw_info.thought_seed.clone());
        self.pathway_fired_signals = pw_info.signals;
        let ap_hints = pw_info.ap_hints;
        let thought_seed = pw_info.thought_seed;
        let challenge = pw_info.challenge;

        let mem_status = mem_info.status;
        let mem_item_count = mem_info
            .recalled
            .as_ref()
            .map(|r| r.item_ids.len())
            .unwrap_or(0);
        let mem_hints = mem_info.recalled.map(|r| {
            self.memorabilia_shown = Some((r.query_event_id, r.item_ids));
            r.text
        });
        // The counterpoint channel (`[Worth challenging]`): when Pathway
        // flagged a stance this turn and Memorabilia holds a documented claim
        // disputing it, add that claim with its citation, so the other side
        // is grounded in something the user actually read. Waits for
        // Pathway's answer, so it cannot join the lookups above.
        let counter = match (&challenge, no_memory) {
            // What is left of the same recall budget, not a fresh one: the
            // lookups above already spent their part of it. A short floor
            // still lets a quick lookup through.
            (Some(stance), false) => {
                let left = Duration::from_millis(AP_RECALL_EMBED_BUDGET_MS)
                    .saturating_sub(recall_started.elapsed())
                    .max(Duration::from_millis(250));
                match crate::embed_priority::interactive(
                    self.memorabilia_counterpoint(session_id, stance, left),
                )
                .await
                {
                    Some((text, item_id)) => {
                        match &mut self.memorabilia_shown {
                            Some((_, ids)) => {
                                if !ids.contains(&item_id) {
                                    ids.push(item_id);
                                }
                            }
                            None => {
                                // No recall this turn, so no query event to
                                // hang the use on: a deterministic one for
                                // this chat and message, so a retried turn
                                // end cannot reinforce the same item twice.
                                self.memorabilia_shown = Some((
                                    counterpoint_event_id(session_id, user_message),
                                    vec![item_id],
                                ));
                            }
                        }
                        Some(text)
                    }
                    None => None,
                }
            }
            _ => None,
        };
        let recall_duration_ms = recall_started.elapsed().as_millis() as i64;
        let ap_hints = [ap_hints, mem_hints.clone(), counter.clone()]
            .into_iter()
            .flatten()
            .reduce(|a, b| format!("{a}\n\n{b}"));

        let recalled = preflight_recalled.as_deref();

        // Build initial context
        // Who this turn is for, so the replies that model wrote go back with
        // their reasoning.
        let echo_model = resolved_provider_id
            .as_deref()
            .map(|pid| self.model_for(pid, effective_provider.as_deref(), model_override));
        let echo_target = resolved_provider_id.as_deref().zip(echo_model.as_deref());
        let mut messages = match self
            .context
            .build_messages_for(
                echo_target,
                session_id,
                user_message,
                persona_override,
                images.as_deref(),
                context_tokens_override,
                chat_dir,
                cwd,
                workspace_snapshot.as_deref(),
                ap_hints.as_deref(),
                recalled,
                thought_seed.as_deref(),
            )
            .await
        {
            Ok(m) => m,
            Err(e) => {
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::Error,
                    content: Some(e),
                    error_message: Some("Context build failed".to_string()),
                    session_id: Some(session_id.to_string()),
                    is_last: true,
                    ..Default::default()
                });
                return;
            }
        };

        // The thought-seed is an ephemeral prefill for the provider's eyes
        // only — never transcript content. `build_messages` appended it as
        // the trailing assistant message; strip it back off BEFORE the first
        // persistence below, or the literal `<think>` seed lands in saved
        // chats (and the next turn's request would carry two adjacent
        // assistant messages — a 400 on Anthropic). `run_tool_loop` gets it
        // separately and appends it to the outgoing provider request only.
        let thought_seed_msg =
            crate::agent::context::builder::strip_trailing_thought_seed(&mut messages);

        // Assemble MemoryRecall trace for the UI Memory Inspector (kept separate
        // from `_memory_block` so prompt-prefix determinism is unchanged).
        let memory_trace = if !delegate
            && (pathway_status != "disabled"
                || mem_status != "disabled"
                || preflight_recalled.is_some())
        {
            let block_injected = messages
                .iter()
                .rev()
                .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
                .is_some_and(|m| m.get("_memory_block").is_some());
            let delta_unchanged = ap_hints.is_some() && !block_injected;
            let overall_status = if block_injected
                || thought_seed.is_some()
                || preflight_recalled.is_some()
            {
                "injected"
            } else if delta_unchanged {
                "unchanged"
            } else if pathway_status == "timed_out" || mem_status == "timed_out" {
                "timed_out"
            } else if pathway_status == "paused" || mem_status == "paused" {
                "paused"
            } else {
                "empty"
            };
            let trace = serde_json::json!({
                "status": overall_status,
                "duration_ms": recall_duration_ms,
                "pathway": {
                    "status": pathway_status,
                    "text": pathway_trace_text,
                },
                "memorabilia": {
                    "status": mem_status,
                    "item_count": mem_item_count,
                    "text": mem_hints,
                },
                "counterpoint": counter,
                "preflight": preflight_recalled,
                "combined_block": ap_hints,
            });
            if let Ok(trace_str) = serde_json::to_string(&trace) {
                if let Some(obj) = messages
                    .iter_mut()
                    .rev()
                    .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
                    .and_then(|m| m.as_object_mut())
                {
                    obj.insert("_memory_trace".to_string(), serde_json::Value::String(trace_str));
                }
            }
            Some(trace)
        } else {
            None
        };

        // Session title derivation (release-fixes item 12) moved to
        // `derive_and_set_title`, fired post-turn from `run_tool_loop` once
        // there's an actual exchange for the summarizer to work from,
        // instead of here at send time off just the raw first message. Same
        // "only when not already named" gate, re-checked there.

        // Save initial user message
        if let Err(e) = self.context.save_messages(session_id, &mut messages).await {
            tracing::warn!("failed to save initial message for session {session_id}: {e}");
        }
        if let Err(e) = sessions::update_session_status(&pool, session_id, "active").await {
            tracing::warn!("failed to mark session {session_id} active: {e}");
        }

        let _ = event_tx.send(SSEEvent {
            event_type: SSEEventType::SessionStatus,
            session_id: Some(session_id.to_string()),
            content: Some("active".into()),
            ..Default::default()
        });
        if let Some(trace) = memory_trace {
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::MemoryRecall,
                session_id: Some(session_id.to_string()),
                duration_ms: Some(recall_duration_ms),
                memory_recall: Some(trace),
                ..Default::default()
            });
        }

        // Main tool-use loop
        self.run_tool_loop(
            session_id,
            &pool,
            &allowed_dirs,
            cwd.or(chat_dir),
            effective_provider,
            model_override,
            messages,
            &metadata,
            &active_tools,
            event_tx,
            thought_seed_msg,
        )
        .await;

        if let Err(e) = sessions::update_session_status(&pool, session_id, "idle").await {
            tracing::warn!("failed to mark session {session_id} idle: {e}");
        }

        let _ = event_tx.send(SSEEvent {
            event_type: SSEEventType::SessionStatus,
            session_id: Some(session_id.to_string()),
            content: Some("idle".into()),
            is_last: true,
            ..Default::default()
        });
    }

    #[allow(clippy::too_many_arguments)]
    /// Record turn-end background work (compaction, title derivation, the
    /// pathway learn pass) against the **session** that spawned it, so
    /// deleting the chat stops it. Drops handles that have already finished,
    /// so the vector cannot grow across a long session.
    fn track_background(&self, session_id: &str, handle: tokio::task::AbortHandle) {
        let mut entry = self
            .background_tasks
            .entry(session_id.to_string())
            .or_default();
        entry.retain(|h| !h.is_finished());
        entry.push(handle);
    }

    /// Fire off a compaction pass for this session and return immediately.
    ///
    /// Extracted so the post-turn pass and the two context-overflow exits
    /// share one definition. The overflow exits are the reason this is not
    /// still inline: they `return` out of the tool loop from *above* the
    /// post-turn block, so the one pass that could shrink the session for the
    /// user's next message was skipped in exactly the situation that needed
    /// it — which is why a blown context stayed blown until the user found
    /// `/compact` by hand. Those callers pass `force = true`, since the
    /// high-water gate is about routine housekeeping and this is not that.
    ///
    /// Fire-and-forget in every case: the CAS lock inside `run_compaction` is
    /// the overlap guard if two passes for one session ever race, and a slow
    /// summarizer must never hold up the turn's terminal event.
    fn spawn_compaction(
        &self,
        pool: &SqlitePool,
        session_id: &str,
        provider_id: &str,
        model: Option<String>,
        context_length: i32,
        force: bool,
    ) {
        let pool = pool.clone();
        let session_id = session_id.to_string();
        // Kept back from the move below so the spawned task can still be
        // registered against the session that owns it.
        let tracked_session = session_id.clone();
        let provider_id = provider_id.to_string();
        let summarizer = self.summarizer.clone();
        let token_cfg = self.context.config().clone();
        let summarizer_cfg = self.summarizer_cfg.clone();
        let memory_cfg = self.memory_cfg.clone();
        let decider = self.decider.clone();
        let handle = tokio::spawn(async move {
            // Compaction runs *before* the note-writing below, which waits
            // for the user to leave the machine.
            let outcome = run_compaction(
                &pool,
                &session_id,
                &summarizer,
                Some(provider_id.as_str()),
                model,
                &token_cfg,
                &summarizer_cfg,
                &memory_cfg,
                context_length,
                force,
                decider.as_deref(),
            )
            .await;
            // Still fire-and-forget as far as the turn is concerned, but no
            // longer silent. A forced pass runs because a turn just overflowed
            // the window and the user was told the session "is being compacted
            // — send your message again"; when that pass frees nothing, the
            // same overflow repeats on every retry. Logging the reason at
            // `warn` is what makes that diagnosable at all, since the promise
            // itself is made on a stream this task cannot reach.
            match outcome {
                Ok(r) => tracing::debug!(
                    "compaction: session {session_id} folded {} messages ({} -> {} tokens)",
                    r.messages_compacted,
                    r.tokens_before,
                    r.tokens_after,
                ),
                Err(skip) if force => tracing::warn!(
                    "compaction: forced pass for session {session_id} freed nothing: {}",
                    skip.message(),
                ),
                Err(skip) => tracing::debug!(
                    "compaction: session {session_id} skipped: {}",
                    skip.message(),
                ),
            }
            if !force {
                let n =
                    crate::agent::exchange_notes::write_when_away(&pool, &session_id, &summarizer)
                        .await;
                if n > 0 {
                    tracing::debug!("compaction: wrote {n} exchange note(s) for {session_id}");
                }
            }
        });
        self.track_background(&tracked_session, handle.abort_handle());
    }

    /// Decide this turn's tool set (see `agent::tool_gate`), persisting any
    /// change to the chat's metadata. `None` means "offer every tool": no
    /// decision model, tool gating off, no catalog, or a chat still waiting
    /// for a cold moment.
    #[allow(clippy::too_many_arguments)]
    async fn compute_tool_gate(
        &self,
        session_id: &str,
        session: &sessions::SessionRow,
        metadata: &Value,
        user_message: &str,
        provider_now: &str,
        model_override: Option<&str>,
        app_id: &str,
        tools: &[ToolDefinition],
    ) -> Option<TurnGate> {
        use crate::decider::Feature;

        let hub = self.decider.as_ref()?;
        let decider = hub.enabled(app_id, Feature::ToolGating).await?;
        let catalog = decider.config.tool_groups.clone();
        if tool_gate::gateable(&catalog).is_empty() {
            return None;
        }
        let thresholds = &decider.config.thresholds;
        let budget = Duration::from_millis(GATE_BUDGET_MS);

        let recent = crate::storage::messages::get_last_messages_by_session(
            &self.pool,
            session_id,
            GATE_RECENT_MESSAGES,
        )
        .await
        .unwrap_or_default();
        let idle = recent
            .last()
            .and_then(|m| m.created_at)
            .and_then(|t| (chrono::Utc::now() - t).to_std().ok());
        let previous = tool_gate::GateState::read(metadata);
        let last_prompt = crate::storage::usage::last_prompt_tokens(&self.pool, session_id)
            .await
            .unwrap_or_default();
        let costly = !recent.is_empty()
            && self.router.tool_change_is_costly(
                provider_now,
                &self.router.resolve_model(provider_now, model_override),
                last_prompt,
            );
        // Groups this turn's attachments load whatever the model says: the
        // files listed in the message, and (on a chat's first turn) the chat's
        // attached paths.
        let mut files = crate::agent::memorabilia_harvest::parse_file_paths(user_message);
        if recent.is_empty() {
            files.extend(attached_paths(metadata));
        }
        let forced = tool_gate::groups_for_files(&catalog, files.iter().map(String::as_str));
        let moment = tool_gate::moment(&tool_gate::Situation {
            state: previous.as_ref(),
            has_history: !recent.is_empty(),
            compacted_now: session.compacted_through_rowid,
            provider_now,
            idle,
            cache_ttl: Duration::from_secs(decider.config.cache_ttl_secs),
            keeps_cache: costly && !self.router.is_hosted(provider_now),
        });
        // What the model was already calling joins the list at a cold moment.
        let called = previous
            .as_ref()
            .map(|p| p.called.clone())
            .unwrap_or_default();

        let next = match moment {
            tool_gate::Moment::Waiting => return None,
            tool_gate::Moment::Cold(reason) => {
                let state_text = if reason == tool_gate::ColdReason::NewChat {
                    new_chat_state(metadata, user_message)
                } else {
                    let pairs: Vec<(String, String)> = recent
                        .iter()
                        // Not what was said about the user's Google content,
                        // nor pictures a tool returned.
                        .filter(|m| {
                            (m.role == "user"
                                && !crate::agent::user_text::is_tool_images(
                                    m.content.as_deref().unwrap_or_default(),
                                ))
                                || (m.role == "assistant" && !self.holds_google(session_id))
                        })
                        .map(|m| (m.role.clone(), m.content.clone().unwrap_or_default()))
                        .collect();
                    tool_gate::recent_state(&pairs, user_message)
                };
                let questions = tool_gate::questions(tool_gate::gateable(&catalog));
                match hub
                    .ask(app_id, Feature::ToolGating, &state_text, &questions, budget)
                    .await
                {
                    Some(answers) => {
                        let mut groups =
                            tool_gate::decide_cold(&catalog, &answers, thresholds.tool_gating_cold);
                        groups.extend(forced.iter().cloned());
                        groups.extend(called);
                        if groups.len() < tool_gate::gateable(&catalog).len() {
                            hub.note_acted(app_id, Feature::ToolGating);
                        }
                        tracing::debug!(session_id, ?reason, ?groups, "tool set decided");
                        tool_gate::GateState {
                            groups,
                            called: Default::default(),
                            compacted: session.compacted_through_rowid,
                            provider: provider_now.to_string(),
                            epoch: previous.as_ref().map_or(0, |p| p.epoch + 1),
                        }
                    }
                    // No answer: keep what the chat had (its prefix is warm
                    // with it), or offer everything and record nothing. The
                    // groups this turn's files call for are added either way:
                    // they load whatever the decision model says, including
                    // nothing.
                    None => {
                        let mut kept = previous.clone()?;
                        kept.groups.extend(forced.iter().cloned());
                        kept.groups.extend(called);
                        kept.called.clear();
                        kept
                    }
                }
            }
            // The list stays as it is; the model loads what it finds missing.
            tool_gate::Moment::Warm if costly => previous.clone()?,
            tool_gate::Moment::Warm => {
                let current = previous.clone()?;
                let unloaded: Vec<&crate::decider::ToolGroup> = tool_gate::gateable(&catalog)
                    .into_iter()
                    .filter(|g| !current.groups.contains(&g.name))
                    .collect();
                let mut next = current.clone();
                next.groups.extend(forced.iter().cloned());
                let unloaded: Vec<&crate::decider::ToolGroup> = unloaded
                    .into_iter()
                    .filter(|g| !forced.contains(&g.name))
                    .collect();
                if !unloaded.is_empty() {
                    if let Some(answers) = hub
                        .ask(
                            app_id,
                            Feature::ToolGating,
                            user_message,
                            &tool_gate::questions(unloaded),
                            budget,
                        )
                        .await
                    {
                        next.groups = tool_gate::decide_warm(
                            &next.groups,
                            &answers,
                            thresholds.tool_gating_add,
                        );
                    }
                }
                next.called = &next.called - &next.groups;
                if next.groups != current.groups {
                    hub.note_acted(app_id, Feature::ToolGating);
                    tracing::debug!(session_id, groups = ?next.groups, "tool group added");
                }
                next
            }
        };
        if previous.as_ref() != Some(&next) {
            persist_gate_state(&self.pool, session_id, &next).await;
        }
        let changed =
            moment == tool_gate::Moment::Warm && previous.is_some_and(|p| p.groups != next.groups);
        Some(TurnGate {
            catalog,
            all_tools: tools.to_vec(),
            state: std::sync::Mutex::new(next),
            dirty: std::sync::atomic::AtomicBool::new(false),
            costly: std::sync::atomic::AtomicBool::new(costly),
            changed: std::sync::atomic::AtomicBool::new(changed),
            app_id: app_id.to_string(),
        })
    }

    /// Which app owns `session_id`, and what that app's default provider is.
    ///
    /// Both are `None` for a session with no resolvable owner, which should not
    /// happen -- ownership is stamped at creation -- but must degrade to V1's
    /// global behaviour rather than killing the turn, since a background or
    /// scheduled run reaching here with an unexpected session is not worth
    /// failing a user's work over.
    async fn app_scope(&self, session_id: &str) -> (Option<String>, Option<String>) {
        if let Some((sid, owner, default)) = self
            .scope_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            if sid == session_id {
                return (owner.clone(), default.clone());
            }
        }
        let owner = crate::storage::sessions::owner_of(&self.pool, session_id)
            .await
            .ok()
            .flatten();
        let default = match &owner {
            Some(app_id) => crate::storage::apps::get_app(&self.pool, app_id)
                .await
                .ok()
                .flatten()
                .and_then(|a| a.default_provider_id),
            None => None,
        };
        // Only a found owner is remembered: a lookup that failed is retried.
        if owner.is_some() {
            *self.scope_cache.lock().unwrap_or_else(|p| p.into_inner()) =
                Some((session_id.to_string(), owner.clone(), default.clone()));
        }
        (owner, default)
    }

    /// A provider's window counted in our own tokens (`agent::calibration`).
    async fn window_in_our_tokens(&self, pool: &SqlitePool, provider_id: &str, model: &str) -> i32 {
        let window = self
            .router
            .context_length(provider_id)
            .unwrap_or(self.context.config().max_context_tokens);
        let ratio = self
            .router
            .calibration
            .ratio(pool, provider_id, model)
            .await;
        calibration::to_ours(window, ratio)
    }

    /// Resolve a provider for this turn, scoped to the session's owning app.
    ///
    /// Falls back to the daemon-global selection only when the session has no
    /// resolvable owner -- see [`Self::app_scope`].
    /// A model pin is only valid for the provider it was pinned to.
    ///
    /// `model_override` comes from the session's `model` metadata and was
    /// chosen *for* `pinned_provider`. When the resolved provider is a
    /// substitute — the pinned one was deleted, or a mid-turn failover moved
    /// us — carrying the override across sends one vendor's model id to
    /// another's endpoint. Best case that is a 400; worst case a self-hosted
    /// server ignores the field and serves whatever it has loaded, which looks
    /// exactly like success.
    fn model_for(
        &self,
        resolved_provider: &str,
        pinned_provider: Option<&str>,
        model_override: Option<&str>,
    ) -> String {
        let pin_still_applies = pinned_provider == Some(resolved_provider);
        self.router.resolve_model(
            resolved_provider,
            pin_still_applies.then_some(model_override).flatten(),
        )
    }

    async fn resolve_provider(
        &self,
        session_id: &str,
        preferred: Option<&str>,
    ) -> Result<String, crate::error::ProviderError> {
        match self.app_scope(session_id).await {
            (Some(app_id), default) => {
                self.router
                    .resolve_provider_for_app(&app_id, preferred, default.as_deref())
            }
            (None, _) => self.router.get_provider_id(preferred),
        }
    }

    /// Publish a validated structured answer as the turn's final message.
    ///
    /// Persisted as the last assistant message so
    /// `sessions::last_assistant_text` — what jobs and specialist runs read
    /// back — returns the validated JSON rather than the prose that preceded
    /// it. Shared by the live and cached paths so a cache hit is
    /// indistinguishable downstream.
    async fn emit_structured_answer(
        &mut self,
        session_id: &str,
        messages: &mut Vec<Value>,
        value: &Value,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
    ) {
        let rendered = value.to_string();
        let _ = event_tx.send(SSEEvent {
            event_type: SSEEventType::LlmDelta,
            content: Some(rendered.clone()),
            session_id: Some(session_id.to_string()),
            ..Default::default()
        });
        messages.push(json!({"role": "assistant", "content": rendered}));
        if let Err(e) = self.context.save_messages(session_id, messages).await {
            tracing::warn!("failed to save structured answer for session {session_id}: {e}");
        }
    }

    /// Re-ask for the turn's final answer with a schema attached, and
    /// validate it.
    ///
    /// The one retry is the whole point: a model that returns the wrong shape
    /// almost always fixes it when shown the validator's complaint, and a
    /// second failure is a signal the caller needs (a bad schema, or a model
    /// too small for it) rather than something to paper over. Unvalidated
    /// prose is never returned as if it were structured — a parent that asked
    /// for a guarantee gets one or gets an error, and on an error the
    /// orchestrator still hands back the delegate's last prose as how far it
    /// got.
    ///
    /// The retry also covers the two ways this request used to fail outright:
    /// a transport error (it used to end the pass with no second attempt), and
    /// a truncated answer (reasoning ate the output room and the JSON stopped
    /// mid-object), which retries the same request with twice the room.
    #[allow(clippy::too_many_arguments)]
    async fn finalize_structured(
        &mut self,
        session_id: &str,
        messages: &mut Vec<Value>,
        provider_id: &str,
        provider_model: &str,
        sampling: crate::provider::base::SamplingParams,
        effort: Option<crate::provider::base::Effort>,
        context_length: i32,
        app_id: &str,
        spec: &ResponseSpec,
        report_reserve: i32,
        cache: &crate::provider::response_cache::CacheDirective,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
    ) {
        const INSTRUCTION: &str = "Now return your final answer for this task, \
             as JSON matching the required schema. Return only the JSON.";

        // Built from the turn's own history so the answer is grounded in the
        // tool results the loop actually gathered, not re-derived.
        let mut attempt: Vec<Value> = messages.clone();
        // A delegate's transcript always ends on an assistant turn, so this
        // instruction necessarily lands after one — see `control_message` for
        // why that makes the role load-bearing.
        attempt.push(control_message(INSTRUCTION));

        // The effort this request runs at, and the room it gets — and both
        // are fixes, not precautions.
        //
        // Effort: the delegate's own level (low on its host's ladder), never
        // `None`. `None` does not mean "no thinking", it means "the model's
        // default" — xhigh on a self-hosted Qwen3.8 template, and on regardless
        // on the adaptive Claude models. This request withholds tools, which on
        // budget-style Anthropic is exactly what switches extended thinking
        // on, so leaving the level to the model made the report request the
        // most expensive think of the whole run.
        //
        // Room: the old 1024-4096 reserve was routinely eaten by reasoning
        // before the JSON started, the answer was truncated, both passes failed
        // and the whole run errored. A real floor now, bounded by what is left
        // of the window so a small self-hosted context is not asked for more
        // output than it can hold.
        let mut sampling = sampling;
        sampling.effort = effort;
        sampling.reasoning_max_tokens = None;
        let window_room = final_pass_window_room(context_length, &attempt);
        let floor = report_reserve.max(REPORT_RESERVE_FLOOR);
        let room = |wanted: i32| -> i32 { wanted.min(window_room).max(floor) };
        let mut max_tokens = room(
            sampling
                .max_tokens
                .unwrap_or(0)
                .max(report_reserve)
                .max(FINAL_PASS_MAX_TOKENS_FLOOR),
        );
        sampling.max_tokens = Some(max_tokens);

        // Cached on the *final* request only, which is the one place in a
        // delegate's run where caching is unambiguously safe: it carries no
        // tools by construction, so replaying it cannot claim work that never
        // happened. It is also the expensive request to repeat and the one whose
        // inputs are most stable — same schema, same pinned model, same corpus.
        //
        // A hit takes no provider permit. That is the point: a hit that queued
        // behind live traffic would save the tokens but not the latency, which
        // is most of what a pipeline is buying.
        let cache_key = cache.is_active().then(|| {
            crate::provider::response_cache::cache_key(
                app_id,
                cache.shared,
                provider_id,
                provider_model,
                &attempt,
                None,
                &sampling_fingerprint(&sampling),
                spec.schema.as_ref(),
            )
        });

        if cache.read {
            if let Some(key) = cache_key.as_deref() {
                if let Ok(Some(hit)) = crate::provider::response_cache::get(&self.pool, key).await {
                    if let Some(value) = response_schema::extract(&hit) {
                        // Re-validated rather than trusted: an entry written
                        // under an older schema would otherwise be served as if
                        // it still matched.
                        let still_valid = spec
                            .schema
                            .as_ref()
                            .is_none_or(|sc| response_schema::validate(sc, &value).is_ok());
                        if still_valid {
                            tracing::debug!(session_id, "structured answer served from cache");
                            self.emit_structured_answer(session_id, messages, &value, event_tx)
                                .await;
                            return;
                        }
                    }
                }
            }
        }

        let mut last_error = String::new();
        for pass in 0..2 {
            let stream = match self
                .router
                .chat_completion(
                    provider_id,
                    &attempt,
                    // Withheld: this request is the answer, not another step.
                    None,
                    sampling.clone(),
                    Some(provider_model.to_string()),
                    None,
                    app_id,
                    self.priority,
                    spec,
                )
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    last_error = format!("structured-response request failed: {e}");
                    // Once more after a short pause: the request was fine, the
                    // network moment was not, and this is the request the
                    // whole run exists to make.
                    if pass == 0 && e.is_retryable() {
                        tracing::info!(
                            session_id,
                            error = %e,
                            "structured answer request failed; retrying once"
                        );
                        tokio::time::sleep(FINAL_PASS_RETRY_DELAY).await;
                        continue;
                    }
                    break;
                }
            };

            let draft = drain_structured_answer(stream).await;
            if draft.failed {
                last_error = "structured-response stream failed mid-response (connection \
                              dropped or idle timeout)"
                    .to_string();
                if pass == 0 {
                    tokio::time::sleep(FINAL_PASS_RETRY_DELAY).await;
                    continue;
                }
                break;
            }
            // Anthropic's forced tool returns the answer as the tool's
            // arguments; every other mechanism returns it as the message body.
            let candidate = draft
                .forced
                .clone()
                .or_else(|| response_schema::extract(&draft.text));
            let Some(value) = candidate else {
                if draft.truncated {
                    // Out of room, not out of ideas: the same request with more
                    // room, rather than a correction the model cannot act on.
                    last_error =
                        "the schema-constrained answer was cut off at the output limit".to_string();
                    max_tokens = room(max_tokens.saturating_mul(2));
                    sampling.max_tokens = Some(max_tokens);
                } else {
                    last_error =
                        "model returned no JSON for a schema-constrained answer".to_string();
                    attempt.push(json!({"role": "assistant", "content": draft.text}));
                    // `user` for the same reason as the first instruction
                    // above: this one also lands after an assistant turn.
                    attempt.push(control_message(format!("{last_error}. {INSTRUCTION}")));
                }
                continue;
            };

            if let Some(schema) = spec.schema.as_ref() {
                if let Err(why) = response_schema::validate(schema, &value) {
                    last_error = format!("response did not match the required schema: {why}");
                    if pass == 0 {
                        tracing::info!(
                            session_id,
                            "structured answer failed validation; retrying once with the error"
                        );
                        attempt.push(json!({"role": "assistant", "content": value.to_string()}));
                        attempt.push(control_message(format!(
                            "That response was rejected — {why}. {INSTRUCTION}"
                        )));
                    }
                    continue;
                }
            }

            if cache.write {
                if let Some(key) = cache_key.as_deref() {
                    let ttl = cache
                        .ttl_s
                        .unwrap_or(crate::provider::response_cache::DEFAULT_TTL_SECS);
                    if let Err(e) = crate::provider::response_cache::put(
                        &self.pool,
                        key,
                        &value.to_string(),
                        ttl,
                    )
                    .await
                    {
                        // Never fatal: a cache that cannot be written is slower,
                        // not wrong.
                        tracing::warn!("could not cache structured answer: {e}");
                    }
                }
            }
            self.emit_structured_answer(session_id, messages, &value, event_tx)
                .await;
            return;
        }

        tracing::warn!(session_id, error = %last_error, "structured answer unavailable");
        let _ = event_tx.send(SSEEvent {
            event_type: SSEEventType::Error,
            content: Some(last_error.clone()),
            error_message: Some(last_error),
            session_id: Some(session_id.to_string()),
            is_last: true,
            ..Default::default()
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_tool_loop(
        &mut self,
        session_id: &str,
        pool: &SqlitePool,
        allowed_dirs: &[String],
        // The session's working directory — the base a relative tool `path`
        // argument is qualified against (see `qualify_relative_path_args`).
        session_cwd: Option<&str>,
        effective_provider: Option<String>,
        model_override: Option<&str>,
        mut messages: Vec<Value>,
        metadata: &Value,
        active_tools: &[ToolDefinition],
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
        thought_seed_msg: Option<Value>,
    ) {
        // `max_steps` is compared as i64, not truncated to i32, and clamped
        // to `1..=MAX_STEPS_CEILING` — the old `... as i32` truncated a huge
        // value, and a non-positive value made `step >= max_steps` instantly
        // true, ending the turn before any model call.
        let mut max_steps: i64 = metadata
            .get("max_steps")
            .and_then(|v| v.as_i64())
            .unwrap_or(50)
            .clamp(1, MAX_STEPS_CEILING);
        // Tool calls this turn may make (`docs/CARTRIDGES.md` §5); counted
        // across every step of the turn, and reset by the next one.
        let max_tool_calls: Option<u64> = metadata.get("max_tool_calls").and_then(|v| v.as_u64());
        let mut tool_calls_used: u64 = 0;
        // Converted once per turn, not once per tool-loop iteration. The
        // registered tool set cannot change mid-turn, but
        // `tools_to_openai_format` clones every tool's `input_schema` and then
        // walks it recursively (`sanitize_boolean_subschemas`) — with ~40 tools
        // registered that was a full rebuild of the whole schema array on every
        // step. Iterations still take an owned copy, since the wrap-up and
        // step-nudge branches mutate their own view of it, but a `Vec<Value>`
        // clone is far cheaper than redoing the conversion.
        let mut tools_base: Vec<Value> = tools_to_openai_format(active_tools);
        let session_key = provider_session_key(session_id);
        // Resolved once per turn rather than per attempt: an unknown name
        // yields `None` (no preset), never someone else's settings.
        let preset = metadata
            .get("sampling_preset")
            .and_then(|v| v.as_str())
            .and_then(crate::provider::presets::resolve);
        // Requested reasoning effort for this session — translated per dialect
        // at each provider's wire boundary, ignored by dialects that have no
        // such parameter. Resolved once per turn like `preset`.
        let effort = metadata
            .get("thinking_effort")
            .and_then(|v| v.as_str())
            .and_then(crate::provider::base::Effort::from_wire);
        // A delegate's own level — low on its host's ladder, written by the
        // orchestrator as `thinking_effort` — is also the level its reasoning
        // cap drops to and its final pass runs at. Never Off and never `None`
        // there: `None` is the model's default, which is usually *more*
        // thinking than the delegate started with.
        let delegate_effort = is_delegate(metadata)
            .then(|| effort.clone().filter(crate::provider::base::Effort::is_on))
            .flatten();
        // Whether this turn's final answer may be served from, and written to,
        // the response cache.
        //
        // On for delegates and jobs, off for interactive chat: a repeat question
        // in a conversation usually wants a fresh answer, while a pipeline
        // re-running over the same corpus is paying for identical calls.
        let cache_directive: crate::provider::response_cache::CacheDirective = metadata
            .get("response_cache")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        // How much of this run may go on reasoning. Set by a specialist run;
        // absent for an ordinary chat turn, which is deliberately uncapped —
        // cutting off a user's own hard question is a worse failure than an
        // expensive one, and unlike a delegate they can see it happening and
        // stop it themselves.
        let reasoning_cap: Option<tokens::ReasoningCap> = metadata
            .get("reasoning_cap")
            .and_then(|v| serde_json::from_value(v.clone()).ok());

        // Models this session may never run on. Written into a delegate's
        // metadata by `Orchestrator::run`, absent for an ordinary chat turn.
        //
        // `subagent_pick::choose_host` gates the models it can see, but it is
        // not the last word: the provider is re-resolved here at step 0 (the
        // picked one may have gone unhealthy in between) and again on every
        // failover in the attempt loop, and neither of those knows a specialist
        // is asking. A delegate placed on a permitted host could therefore fail
        // over onto the expensive model the denylist exists to keep it off —
        // the same class of bypass as applying the list only while scoring.
        let model_deny: Vec<String> = metadata
            .get("subagent_model_deny")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        // A delegate whose host the *caller* chose (a debate seat). It runs
        // there or not at all: the caller picked that model on purpose, so a
        // re-resolution or failover onto some other provider would silently
        // put a different model behind the persona it was given.
        let host_pinned: Option<String> = metadata
            .get("host_pinned")
            .and_then(|v| v.as_bool())
            .filter(|b| *b)
            .and_then(|_| metadata.get("provider"))
            .and_then(|v| v.as_str())
            .map(str::to_string);

        // When this run will be killed, and the slice of its budget held back
        // so it can stop and write a report first.
        //
        // Set by `Orchestrator::run_by` for a delegate; absent for an ordinary
        // chat turn, which has no wall-clock bound at all and must not acquire
        // one — a user watching their own turn can stop it themselves, and
        // cutting them off mid-answer is a worse failure than a slow one.
        //
        // The reserve is computed from what was left *when the turn started*
        // rather than from the configured timeout, because that is the budget
        // this particular run was given: a fan-out element inherits whatever
        // remains of the batch deadline.
        let deadline_at: Option<std::time::SystemTime> = metadata
            .get("deadline_unix_ms")
            .and_then(|v| v.as_u64())
            .map(|ms| std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms));
        let time_reserve = deadline_at.map(|at| {
            deadline_reserve(
                at.duration_since(std::time::SystemTime::now())
                    .unwrap_or_default(),
            )
        });

        // The shape this turn's final answer must take. Set by a specialist
        // run (and by `POST /api/jobs` with a schema); absent, and therefore
        // `Text`, for an ordinary chat turn.
        let response_spec: ResponseSpec = metadata
            .get("response_schema")
            .cloned()
            .map(ResponseSpec::schema)
            .unwrap_or_default();
        let mut step: i64 = 0;
        // Tracks a run of steps that all called the same single tool, for
        // `REPEAT_TOOL_NUDGE_AFTER`. Per turn, like every other loop guard
        // here: repeating a tool across separate turns is ordinary use.
        let mut repeat_tool: Option<String> = None;
        let mut repeat_runs: u32 = 0;
        // Calls that failed this turn, by name and arguments, and how often.
        let mut failed_calls: HashMap<u64, u32> = HashMap::new();
        // (fingerprint of `tools_for_turn`, its schemas' token count).
        let mut schema_tokens_cache: Option<(u64, i32)> = None;
        // Whether this turn has already compared the provider's token count
        // with ours.
        let mut calibrated = false;
        // The reply's web searches and page reads, shared with the specialists
        // it starts (`agent::web_budget`).
        let delegate = is_delegate(metadata);
        let web_parent = if delegate {
            crate::storage::sessions::parent_of(pool, session_id)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let web = WebBudget::begin(
            session_id,
            web_parent.as_deref(),
            metadata.get(crate::cartridges::runner::META_RUN).is_some(),
        );
        // What this turn's results already showed, and the notes that follow
        // from it (`agent::repeats`). Not in a cartridge run: its stages were
        // tuned without them.
        let chat_notes = metadata.get(crate::cartridges::runner::META_RUN).is_none();
        let mut repeats = crate::agent::repeats::Repeats::default();
        // The plan was finished this turn, and the model has not been told
        // since that it is working beyond it.
        let mut plan_finished = false;
        // Said once a turn (`WebBudget::answer_note`).
        let mut answer_note_given = false;
        // `outputs/` from step to step, and whether the step just granted
        // more steps at a checkpoint (the turn is trimmed on the next one).
        let mut outputs = crate::agent::checkpoint::OutputsWatch::new(session_cwd);
        let mut trim_after_checkpoint = false;
        // The chat's task plan (`crate::plan`), when one is open, and when to
        // remind the model of its current step: on the turn's first tool
        // result and after several calls without progress, never on every
        // result.
        let mut task_plan = crate::plan::begin_turn(pool, session_id).await;
        let mut plan_drift = crate::plan::Drift::new(task_plan.is_some());
        // Wrap-up valve state, alongside the other survives-iterations values
        // below. `wrapup_issued` is a belt against re-injecting on a later
        // iteration; the unconditional `break` in the completion block is the
        // braces. Both, deliberately — see that block's comment.
        let mut wrapup_issued = false;
        // The turn was rebuilt to fit after it ran out of room
        // (`salvage_request`); its next reply ends it.
        let mut salvaged = false;
        // Latch for the one step-limit extension outstanding specialists earn.
        let mut specialist_extension_granted = false;
        // A report was handed over after the last reply, so no reply has used
        // it yet.
        let mut report_unread = false;
        // Count of automatic checkpoint extensions granted for forward progress.
        let mut auto_progress_extensions: u32 = 0;
        // True after a step-budget checkpoint bounced other tool calls back so
        // the very next iteration keeps offering `request_more_steps` instead
        // of dropping it because `step % 20` moved on to 21.
        let mut budget_pending = false;
        // `request_more_steps` is offered from the first step of every turn
        // (`budget_tool_definition`), except in a cartridge run, which has no
        // checkpoint. Added only at the first checkpoint, it made the tool
        // list of the turn's later calls differ from the next turn's first
        // call, and the tools are at the front of the prompt: the next turn
        // then read its whole prompt again on a prefix-caching server.
        let budget_tool_offered = metadata.get(crate::cartridges::runner::META_RUN).is_none();
        // Reasoning spend across the whole run, and the latch it trips.
        //
        // Per *run*, not per response: `MAX_TURN_CONTENT_CHARS` already bounds
        // one response, and a delegate with twenty steps could spend that
        // twenty times over while never tripping it once.
        let mut reasoning_spent: i32 = 0;
        let mut reasoning_exhausted = false;
        // Derived from the answer schema: the room the delegate still needs
        // after thinking, to actually write its report.
        let report_reserve = response_spec
            .schema
            .as_ref()
            .map(|s| {
                (tokens::count_text_tokens(&s.to_string()) * 3)
                    .clamp(REPORT_RESERVE_FLOOR, REPORT_RESERVE_CEILING)
            })
            .unwrap_or(REPORT_RESERVE_FLOOR);
        // (messages.len(), provider-reported input_tokens) as of the last
        // completed response. The provider's own count already includes the
        // tool schemas and system framing that a local count of `messages`
        // cannot see, so this is the accurate base and everything appended
        // since is the delta (`tokens::projected_input_tokens`).
        let mut last_usage: Option<(usize, i32)> = None;
        // The provider/model the last completed model call actually used
        // (fallback can switch mid-turn) — remembered for the ONCE-per-turn
        // post-turn compaction pass below.
        let mut last_provider_id: Option<String> = None;
        let mut last_provider_model: Option<String> = None;

        // Provider and model are resolved ONCE for the whole turn, not per
        // step.
        //
        // They used to be re-resolved from the live router on every tool-loop
        // iteration. The router is shared, and a Settings edit replaces the
        // entry in place: `sync_active_provider` PATCHes the profile, the
        // daemon's `update_provider` calls `register_from_row`, and that
        // `insert`s a fresh `ProviderEntry` over the one the in-flight turn is
        // using. So changing the default model in Settings switched the model
        // of every *running* turn at its next step — mid-thought, on the wire,
        // with no event and no banner (the mismatch warning below is gated on
        // `step == 0`). A chat must keep the model it started with.
        //
        // Retry/failover inside the attempt loop still reassigns both, and
        // that reassignment now persists for the rest of the turn rather than
        // being reverted by the next iteration's re-resolution — which is what
        // you want after failing over: a turn should not flap between engines
        // step by step.
        // Resolved once per turn, alongside the provider: every request this
        // turn makes queues in its owning app's lane, so one app's batch cannot
        // put another app's user behind it.
        let turn_app_id = self.app_scope(session_id).await.0;

        // Health can change between the turn's start and here, and the router
        // then answers with another provider. The turn's tools, folders and
        // memory were settled for the first one: it goes on with that one,
        // unless the other's models may do exactly the same.
        let resolved = self
            .resolve_provider(session_id, effective_provider.as_deref())
            .await
            .ok()
            .and_then(|now| {
                hold_to_start(
                    self.started_on.as_deref(),
                    now,
                    self.holds_google(session_id),
                    |p| self.router.access(p),
                )
            });
        let mut turn_provider_id = match resolved {
            Some(id) => id,
            None => {
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::Error,
                    content: Some("No healthy providers available".into()),
                    error_message: Some("No healthy providers available".into()),
                    session_id: Some(session_id.to_string()),
                    is_last: true,
                    ..Default::default()
                });
                return;
            }
        };
        if let Some(pinned) = host_pinned.as_deref().filter(|p| *p != turn_provider_id) {
            let msg = format!(
                "the chosen host '{pinned}' is unavailable right now, so this run did not start;                  choose another"
            );
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::Error,
                content: Some(msg.clone()),
                error_message: Some(msg),
                session_id: Some(session_id.to_string()),
                is_last: true,
                ..Default::default()
            });
            return;
        }
        // Its permissions can have been edited since the turn started: hold
        // the turn to both.
        let settled =
            crate::agent::access::for_session(metadata, self.router.access(&turn_provider_id));
        if settled != self.access {
            self.access = match (self.access.take(), settled) {
                (Some(was), Some(now)) => Some(now.stricter(&was)),
                (was, now) => now.or(was),
            };
        }
        let mut turn_provider_model = self.model_for(
            &turn_provider_id,
            effective_provider.as_deref(),
            model_override,
        );

        // Held for the whole turn, tools included, so background work on a
        // one-at-a-time server waits for the turn rather than for a gap in it.
        let turn_guard = self.router.begin_turn(&turn_provider_id);

        // Refused rather than downgraded. There is no cheaper host to fall back
        // to at this point — the picker already searched — and running anyway is
        // the one outcome the setting was added to prevent, so the honest answer
        // is to say which pattern stopped it and let the delegate report that.
        if let Some(pattern) =
            crate::agent::subagent_pick::denied_by(&turn_provider_model, &model_deny)
        {
            let msg = format!(
                "'{turn_provider_model}' matches '{pattern}' on the subagent denylist, so this \
                 specialist did not run. Edit the list in Settings, or give the specialist a \
                 provider that is not denied."
            );
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::Error,
                content: Some(msg.clone()),
                error_message: Some(msg),
                session_id: Some(session_id.to_string()),
                is_last: true,
                ..Default::default()
            });
            return;
        }

        loop {
            // Stop generating once the SSE consumer is gone — a disconnected
            // client's stream body is dropped by axum, the receiver end is
            // closed, and each further LLM round trip would be pure wasted
            // work. (The `disconnect_grace_secs` watcher in `Agent::run_turn`
            // is the backstop that aborts the whole task shortly after.)
            if event_tx.is_closed() {
                break;
            }

            // Out of steps with specialists still outstanding, or with a report
            // that arrived during the last step: one extension, enough to
            // collect the reports and answer with them. Ending here
            // would throw away work already paid for and break the rule that a
            // turn's answer uses every report it asked for. Once only, and
            // clamped like `request_more_steps`, so it cannot become a way
            // round the step ceiling.
            if step >= max_steps
                && !specialist_extension_granted
                && max_steps < MAX_STEPS_CEILING
                && (report_unread || self.has_outstanding_specialists(session_id))
            {
                specialist_extension_granted = true;
                max_steps = (max_steps + SPECIALIST_EXTENSION_STEPS).min(MAX_STEPS_CEILING);
                tracing::info!(
                    session_id,
                    max_steps,
                    "step limit reached with specialists outstanding — extending to collect them"
                );
            }

            if step >= max_steps {
                // Collect before announcing the limit. `TurnCleanup::drop`
                // aborts anything still outstanding when the turn unwinds, so
                // without this a budget exit throws away reports the user has
                // already paid for — and the structured-answer pass below,
                // which deliberately still runs after a step-limit exit, would
                // write its answer without them.
                self.collect_outstanding_specialists(
                    session_id,
                    "",
                    AUTO_COLLECT_BEFORE_WRAPUP,
                    &mut messages,
                    event_tx,
                )
                .await;
                let err_msg = format!("Step limit ({max_steps}) reached.");
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::ToolFinish,
                    tool_name: Some("__budget__".into()),
                    tool_result: Some(err_msg.clone()),
                    session_id: Some(session_id.to_string()),
                    ..Default::default()
                });
                messages.push(control_message(err_msg.clone()));
                if let Err(e) = self.context.save_messages(session_id, &mut messages).await {
                    tracing::warn!("failed to save messages for session {session_id}: {e}");
                }
                break;
            }

            let provider_id = turn_provider_id.clone();

            // The session pinned a provider that isn't registered, so the
            // router fell back to a different one. Tell the user once per
            // mismatch *appearance* (tracked daemon-side, since this loop is
            // rebuilt per turn) rather than silently running the whole
            // conversation on an engine they didn't choose — this is what
            // hid a bad provider stamp behind a working-looking chat on the
            // local engine. The entry clears the moment the pinned provider
            // resolves again, so a later re-occurrence re-warns.
            if step == 0 {
                match effective_provider.as_deref() {
                    Some(pinned) if pinned != provider_id => {
                        if self
                            .provider_mismatch_warned
                            .insert(session_id.to_string(), ())
                            .is_none()
                        {
                            let _ = event_tx.send(SSEEvent {
                                event_type: SSEEventType::ModelFailover,
                                content: Some(format!(
                                    "The provider this chat was set to ('{pinned}') isn't available — using '{provider_id}' instead. Re-pick the provider in settings if this isn't what you want."
                                )),
                                session_id: Some(session_id.to_string()),
                                reason: Some("pinned_unavailable".to_string()),
                                provider_id: Some(provider_id.clone()),
                                from_provider_id: Some(pinned.to_string()),
                                ..Default::default()
                            });
                        }
                    }
                    _ => {
                        self.provider_mismatch_warned.remove(session_id);
                    }
                }
            }

            // A provider that can't take tools gets none — and the user is
            // told once per turn, rather than the old arrangement where the
            // provider silently dropped them behind a daemon-side `warn!` and
            // the session just looked like a model that refused to act.
            let provider_takes_tools = self.router.supports_tools(&provider_id);
            if !provider_takes_tools && !active_tools.is_empty() {
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::ModelFailover,
                    content: Some(format!(
                        "Provider '{}' can't call tools — this turn runs without the {} tool(s) that are connected.",
                        provider_id,
                        active_tools.len()
                    )),
                    session_id: Some(session_id.to_string()),
                    reason: Some("no_tool_support".to_string()),
                    provider_id: Some(provider_id.clone()),
                    ..Default::default()
                });
            }
            // Progressive budget check
            let mut in_budget_check = false;
            let mut pushed_budget_nudge = false;
            let mut in_wrapup = false;
            // Same two outcomes as the `provider_takes_tools` slice shadowing
            // this replaced: the full converted set, or nothing at all.
            // A group loaded mid-turn (the tool gate's safety valve) joins the
            // list here, before the next model call: one cache miss, once.
            if let Some(gate) = self.gate.as_ref() {
                if gate.dirty.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    tools_base = tools_to_openai_format(&gate.offered());
                    gate.changed
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let mut tools_for_turn: Vec<Value> = if provider_takes_tools {
                tools_base.clone()
            } else {
                Vec::new()
            };

            // How much room is left before the provider's own context limit.
            //
            // This is the in-loop check that used to not exist: context was
            // assembled once, before the loop, and then every iteration
            // appended tool results and re-sent the whole grown history with
            // nothing watching. A turn could start comfortably inside the
            // window and walk to 100% across 50 steps. Full compaction per
            // iteration was rightly removed for cost (see the post-turn pass
            // below); this is arithmetic on a running count, not a compaction
            // pass, so it costs effectively nothing.
            //
            // Resolved against the *pre-failover* provider, matching
            // `supports_tools` above. If the retry block switches provider
            // mid-attempt the window may differ; that inconsistency predates
            // this code and is not worth diverging from the neighbouring
            // pattern to fix here.
            //
            // Counted in our own tokens: `real_window` is the provider's
            // figure, and `ratio` how many of its tokens one of ours comes
            // to (`agent::calibration`).
            let real_window = self
                .router
                .context_length(&provider_id)
                .unwrap_or(self.context.config().max_context_tokens);
            let ratio = self
                .router
                .calibration
                .ratio(pool, &provider_id, &turn_provider_model)
                .await;
            let context_length = calibration::to_ours(real_window, ratio);
            // What the user is told is in the provider's tokens.
            let shown = |n: i32| calibration::to_theirs(n, ratio);
            let token_cfg = self.context.config();
            let wrapup_reserve = tokens::context_reserve_tokens(
                context_length,
                token_cfg.wrapup_reserve_ratio,
                token_cfg.wrapup_reserve_cap,
            );
            let mut projected_input = tokens::projected_input_tokens(last_usage, &messages);
            if last_usage.is_none() {
                // Nothing reported yet to include the tool definitions.
                projected_input = projected_input
                    .saturating_add(schema_tokens(&tools_for_turn, &mut schema_tokens_cache));
            }
            let mut wrapup_due = tokens::wrapup_due(projected_input, context_length, wrapup_reserve);

            // The step after a checkpoint the model answered: it has just
            // summarized its progress, so trim the turn's older tool output
            // down to a share of the window. Every later call resends less,
            // and the model forgets nothing its summary did not keep.
            // Only trim at a checkpoint when projected input is already high
            // (so large cloud models keep their warm prompt cache and middle
            // verbatim quotes when they have plenty of headroom).
            let trim_trigger = (context_length as f64
                * crate::agent::checkpoint::CHECKPOINT_TRIM_TRIGGER_RATIO)
                as i32;
            if std::mem::take(&mut trim_after_checkpoint)
                && !wrapup_issued
                && projected_input >= trim_trigger
            {
                let target = (context_length as f64
                    * crate::agent::checkpoint::CHECKPOINT_TRIM_RATIO)
                    as i32;
                let overhead = projected_input
                    .saturating_sub(tokens::count_messages_tokens(&messages))
                    .max(0);
                if let Some((shrunk, shrunk_tokens)) =
                    crate::agent::compaction::mask_live_turn_counted(
                        &messages,
                        target.saturating_sub(overhead),
                        token_cfg,
                    )
                {
                    let before = projected_input;
                    let after = shrunk_tokens + overhead;
                    // Skip no-op or near-no-op trims so we never discard
                    // `last_usage` or break the provider's prompt cache for
                    // negligible savings.
                    if after.saturating_add(MIN_CHECKPOINT_TRIM_SAVINGS) < before {
                        let facts = crate::agent::compaction::workspace_facts_note(&messages);
                        tracing::info!(
                            session_id,
                            step,
                            before,
                            after,
                            "checkpoint trim: elided older tool output"
                        );
                        messages = shrunk;
                        if let Some(f) = facts {
                            pop_control_message(&mut messages, "workspace_facts");
                            messages.push(control_message_tagged(
                                format!("[Workspace state retained across trim: {f}]"),
                                "workspace_facts",
                            ));
                        }
                        let _ = event_tx.send(SSEEvent {
                            event_type: SSEEventType::ToolFinish,
                            tool_name: Some("__checkpoint_trim__".into()),
                            tool_result: Some(format!(
                                "Trimmed earlier steps of this turn at the checkpoint \
                                 ({} → {} tokens).",
                                shown(before),
                                shown(after)
                            )),
                            session_id: Some(session_id.to_string()),
                            ..Default::default()
                        });
                        last_usage = None;
                        projected_input = after;
                        wrapup_due =
                            tokens::wrapup_due(projected_input, context_length, wrapup_reserve);
                    }
                }
            }

            // Before ending the turn for room, make room: mask and drop this
            // turn's older tool output (the same shrink the pre-flight guard
            // uses at the very edge) down to two reserves short of the
            // window, and carry on if that is enough. The reserve itself is
            // unchanged; in the A/B benchmark 41 of 50 runs stopped here
            // with old, already-used tool results still in the history, and
            // most handed over a half-built file.
            if wrapup_due && !wrapup_issued && step > 0 {
                let target = context_length.saturating_sub(wrapup_reserve.saturating_mul(2));
                let overhead = projected_input
                    .saturating_sub(tokens::count_messages_tokens(&messages))
                    .max(0);
                if let Some((shrunk, shrunk_tokens)) =
                    crate::agent::compaction::shrink_live_turn_counted(
                        &messages,
                        target.saturating_sub(overhead),
                        token_cfg,
                        task_plan
                            .as_ref()
                            .and_then(crate::plan::Plan::position)
                            .as_deref(),
                    )
                {
                    let before = projected_input;
                    let after = shrunk_tokens + overhead;
                    if !tokens::wrapup_due(after, context_length, wrapup_reserve) {
                        tracing::info!(
                            session_id,
                            step,
                            context_length,
                            before,
                            after,
                            "early shrink: elided older tool output instead of ending the turn"
                        );
                        messages = shrunk;
                        let _ = event_tx.send(SSEEvent {
                            event_type: SSEEventType::ToolFinish,
                            tool_name: Some(CONTEXT_BUDGET_TOOL.into()),
                            tool_result: Some(format!(
                                "Trimmed earlier steps of this turn to stay inside this \
                                 model's context window ({} → {} of \
                                 {real_window} tokens). Continuing.",
                                shown(before),
                                shown(after)
                            )),
                            session_id: Some(session_id.to_string()),
                            ..Default::default()
                        });
                        last_usage = None;
                        projected_input = after;
                        wrapup_due = false;
                    }
                }
            }

            // How long is left, checked once per iteration — which is the only
            // place it can be checked. A tool call that runs past the deadline
            // on its own cannot be interrupted from here; the orchestrator's
            // salvage of the transcript is what covers that case.
            let time_left = deadline_at.map(|at| {
                at.duration_since(std::time::SystemTime::now())
                    .unwrap_or_default()
            });
            let deadline_due = match (time_left, time_reserve) {
                (Some(left), Some(reserve)) => left <= reserve,
                _ => false,
            };

            // Exactly one intervention per iteration, chosen here rather than
            // by two independent `if`s — see `decide_turn_mode`. Cartridge runs
            // enforce their own bounded `max_steps` per stage, so suppress the
            // interactive 20-step `request_more_steps` nudge on them.
            let is_cartridge_run = metadata
                .get(crate::cartridges::runner::META_RUN)
                .is_some();
            let turn_mode = match decide_turn_mode(
                step,
                wrapup_issued,
                wrapup_due,
                deadline_due,
                budget_pending,
            ) {
                TurnMode::StepNudge if is_cartridge_run => TurnMode::Normal,
                other => other,
            };
            match turn_mode {
                TurnMode::WrapUp(reason) => {
                    // Only the context valve can misfire this way; a deadline
                    // that has already passed at step 0 is a fan-out element at
                    // the tail of a spent batch, which is ordinary.
                    if reason == WrapUpReason::Context && step == 0 {
                        // The fingerprint of a provider whose `context_length`
                        // is unset or wrong: the context builder assembled
                        // against the daemon-wide budget and blew the real
                        // window before a single tool ran. Without this line it
                        // looks like a mysteriously terse assistant.
                        tracing::warn!(
                            session_id,
                            context_length,
                            projected_input,
                            wrapup_reserve,
                            "wrap-up valve fired before any tool ran — check this \
                             provider's context_length"
                        );
                    }
                    tracing::info!(
                        session_id,
                        step,
                        context_length,
                        projected_input,
                        wrapup_reserve,
                        ?reason,
                        "budget reserve reached — withdrawing tools for a wrap-up reply"
                    );
                    // The wrap-up reply is this turn's last word, so it has to be
                    // written with every specialist report in hand. Collected
                    // before the wrap-up message, which must stay the last
                    // message pushed this iteration (it is popped below).
                    self.collect_outstanding_specialists(
                        session_id,
                        "",
                        AUTO_COLLECT_BEFORE_WRAPUP,
                        &mut messages,
                        event_tx,
                    )
                    .await;
                    messages.push(control_message_tagged(
                        match reason {
                            WrapUpReason::Context => WRAPUP_SYSTEM_MESSAGE,
                            WrapUpReason::Deadline => DEADLINE_SYSTEM_MESSAGE,
                        },
                        "wrapup",
                    ));
                    in_wrapup = true;
                    wrapup_issued = true;
                    // The tools stay, with `tool_choice: none`
                    // (`SamplingParams::no_tool_calls`): withdrawing them
                    // changed the front of the prompt, and this request is
                    // the one with the most history behind it.
                    // Surfaced, unlike `__budget__` — the turn is about to end
                    // early and the user is owed the reason.
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ToolFinish,
                        tool_name: Some(CONTEXT_BUDGET_TOOL.into()),
                        tool_result: Some(match reason {
                            WrapUpReason::Context => format!(
                                "Close to this model's context limit ({} of \
                                 {real_window} tokens used) — finishing this turn now. \
                                 Send another message to continue; the conversation will \
                                 be compacted first.",
                                shown(projected_input)
                            ),
                            // Names the setting, because the fix for a delegate
                            // that keeps running out of time is a bigger budget
                            // and nothing in the transcript says where it lives.
                            WrapUpReason::Deadline => format!(
                                "About {}s of this task's time budget left — wrapping up \
                                 now so it reports what it has rather than being cut off \
                                 mid-thought. Raise agent.specialist_timeout_secs if this keeps \
                                 happening.",
                                time_left.unwrap_or_default().as_secs()
                            ),
                        }),
                        session_id: Some(session_id.to_string()),
                        ..Default::default()
                    });
                }
                // Fire the budget nudge at 20/40/60 *executed steps*. The old
                // check counted messages carrying `tool_calls`/`tool_call_id`,
                // which jumps by the number of tool calls per turn (usually > 1,
                // often several) — so it skipped over multiples of 20 entirely
                // and the nudge silently never fired for sessions doing any
                // parallel tool execution. `step` is incremented exactly once per
                // completed tool-loop iteration, so `step % 20 == 0` lands on the
                // 20th, 40th, 60th... iteration reliably.
                TurnMode::StepNudge => {
                    // Auto-extend up to AUTO_PROGRESS_EXTENSIONS times when
                    // outputs/ visibly changed during the last checkpoint
                    // window, reserving the forced request_more_steps pause
                    // for stalled turns.
                    if !budget_pending
                        && auto_progress_extensions < AUTO_PROGRESS_EXTENSIONS
                        && !outputs.is_empty()
                        && outputs.steps_since_change() < 20
                        && max_steps < MAX_STEPS_CEILING
                    {
                        auto_progress_extensions += 1;
                        max_steps = (max_steps + BUDGET_EXTENSION_STEPS as i64).min(MAX_STEPS_CEILING);
                        tracing::info!(
                            session_id,
                            step,
                            max_steps,
                            auto_progress_extensions,
                            "checkpoint auto-extended: forward progress detected in outputs/"
                        );
                    } else {
                        if !budget_pending {
                            let gate = crate::agent::checkpoint::gate_pages_for(context_length);
                            messages.push(control_message_tagged(
                                crate::agent::checkpoint::message_at(
                                    step,
                                    web.pages(),
                                    repeats.searches_line().as_deref(),
                                    &outputs,
                                    gate,
                                ),
                                "budget_nudge",
                            ));
                            pushed_budget_nudge = true;
                        }
                        in_budget_check = true;
                    }
                }
                TurnMode::Normal => {}
            }
            // Offered from the first step, in the same place every step and
            // through the wrap-up, so the tool list (and the cached prefix)
            // stays the same from one turn to the next.
            if budget_tool_offered && !tools_for_turn.is_empty() {
                let already_offered = tools_for_turn.iter().any(|t| {
                    t.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        == Some(BUDGET_TOOL)
                });
                if !already_offered {
                    tools_for_turn.push(budget_tool_definition());
                }
            }

            // ----------------------------------------------------------------
            // Pre-flight: never hand the provider a request we already know is
            // too big.
            //
            // The wrap-up valve above can only stop the history *growing* — it
            // withdraws tools and clamps `max_tokens`, then sends the same
            // array one more time. When a single step's tool results have
            // already carried the history past the window (the results cap is
            // 100 KB each, ~25-33k tokens, against a 15k default reserve, so
            // one step can clear the guard in a single bound) that wrap-up
            // request is itself the one that 400s, and the turn dies
            // mid-thought with nothing salvaged. This is the check that was
            // missing entirely: measure, shrink, and only then send.
            // ----------------------------------------------------------------
            {
                // The delta estimate is deliberately cheap; a full cl100k
                // encode of the transcript per iteration is what
                // `projected_input_tokens` exists to avoid. Only pay for the
                // exact count once the estimate says we are anywhere near the
                // edge.
                let preflight_gate =
                    context_length.saturating_sub(wrapup_reserve.saturating_mul(3) / 2);
                if projected_input > preflight_gate {
                    // Tool schemas ride along on every request and are
                    // routinely 2-6k tokens, so a count of `messages` alone
                    // understates what the provider will bill.
                    let schema_tokens = schema_tokens(&tools_for_turn, &mut schema_tokens_cache);
                    let budget = context_length
                        .saturating_sub(PREFLIGHT_OUTPUT_FLOOR)
                        .saturating_sub(schema_tokens);

                    let mut msg_tokens = tokens::count_messages_tokens(&messages);
                    if msg_tokens > budget {
                        if let Some((shrunk, shrunk_tokens)) =
                            crate::agent::compaction::shrink_live_turn_counted(
                                &messages,
                                budget,
                                token_cfg,
                                task_plan
                                    .as_ref()
                                    .and_then(crate::plan::Plan::position)
                                    .as_deref(),
                            )
                        {
                            let before = msg_tokens;
                            let after = shrunk_tokens;
                            tracing::info!(
                                session_id,
                                step,
                                context_length,
                                before,
                                after,
                                "pre-flight shrink: elided in-turn history to fit the window"
                            );
                            messages = shrunk;
                            // The user is owed the reason their earlier tool
                            // output stopped being visible to the model.
                            let _ = event_tx.send(SSEEvent {
                                event_type: SSEEventType::ToolFinish,
                                tool_name: Some(CONTEXT_BUDGET_TOOL.into()),
                                tool_result: Some(format!(
                                    "Trimmed earlier steps of this turn to stay inside \
                                     this model's context window ({} → {} of \
                                     {real_window} tokens). Continuing.",
                                    shown(before),
                                    shown(after)
                                )),
                                session_id: Some(session_id.to_string()),
                                ..Default::default()
                            });
                            // The provider's count no longer describes this
                            // array — drop the mark so the next iteration
                            // recounts from scratch instead of adding a delta
                            // to a base that included what we just removed.
                            last_usage = None;
                            msg_tokens = after;
                            projected_input = after;
                        }
                    }

                    // Still over after shrinking: stop asking for tools and
                    // take the smallest possible final reply. This is the same
                    // shape the wrap-up valve produces, reached from the other
                    // direction.
                    if !in_wrapup && msg_tokens > budget {
                        // `decide_turn_mode` guarantees exactly one injected
                        // system message per iteration, and both branches rely
                        // on popping *the last* message to remove their own.
                        // Overriding a step nudge from here would push a
                        // second one and leave both `in_budget_check` and
                        // `in_wrapup` set, so retract the nudge first — running
                        // out of context outranks running out of steps, and the
                        // nudge would be asking the model to keep going into a
                        // window that has no room left anyway.
                        if in_budget_check {
                            if pushed_budget_nudge {
                                pop_control_message(&mut messages, "budget_nudge");
                                pushed_budget_nudge = false;
                            }
                            in_budget_check = false;
                        }
                        messages.push(control_message_tagged(WRAPUP_SYSTEM_MESSAGE, "wrapup"));
                        in_wrapup = true;
                        wrapup_issued = true;
                        tools_for_turn.clear();
                    }

                    // Nothing left to give. Fail here, deliberately, rather
                    // than letting the provider fail: this way the error is
                    // correctly classified, compaction runs before the user's
                    // next send, and the session does not become a wall the
                    // user can only escape with a manual `/compact`.
                    let final_count = tokens::count_messages_tokens(&messages);
                    if final_count > context_length && !salvaged {
                        let plan_pos = task_plan.as_ref().and_then(crate::plan::Plan::position);
                        if let Some((rebuilt, n)) =
                            salvage_request(&messages, context_length, plan_pos.as_deref())
                        {
                            tracing::warn!(
                                session_id,
                                step,
                                context_length,
                                final_count,
                                after = n,
                                "pre-flight: the turn no longer fits even after shrinking — \
                                 rebuilt it from the model's notes for a final answer"
                            );
                            messages = rebuilt;
                            tools_for_turn.clear();
                            in_wrapup = true;
                            wrapup_issued = true;
                            salvaged = true;
                            last_usage = None;
                            projected_input = n;
                            let _ = event_tx.send(SSEEvent {
                                event_type: SSEEventType::ToolFinish,
                                tool_name: Some(CONTEXT_BUDGET_TOOL.into()),
                                tool_result: Some(format!(
                                    "This turn's tool output no longer fits this model's \
                                     context window ({} of {real_window} tokens), \
                                     so it was set aside; the answer is written from the \
                                     model's notes and reports.",
                                    shown(final_count)
                                )),
                                session_id: Some(session_id.to_string()),
                                ..Default::default()
                            });
                        }
                    }
                    if final_count > context_length && !salvaged {
                        tracing::warn!(
                            session_id,
                            step,
                            context_length,
                            final_count,
                            "pre-flight: cannot fit this turn in the window even after \
                             shrinking — ending the turn and compacting"
                        );
                        self.spawn_compaction(
                            pool,
                            session_id,
                            &provider_id,
                            Some(provider_model_for(
                                &self.router,
                                &provider_id,
                                model_override,
                            )),
                            context_length,
                            true,
                        );
                        let _ = event_tx.send(SSEEvent {
                            event_type: SSEEventType::ProviderError,
                            error_message: Some(format!(
                                "This conversation no longer fits in {model_label}'s \
                                 {real_window}-token context window ({needed} tokens \
                                 needed). Older messages are being compacted now, which can take a                                  minute; send your message again once that finishes.",
                                needed = shown(final_count),
                                model_label =
                                    provider_model_for(&self.router, &provider_id, model_override),
                            )),
                            error_type: Some("context_exceeded".into()),
                            session_id: Some(session_id.to_string()),
                            is_last: true,
                            ..Default::default()
                        });
                        return;
                    }
                }
            }

            let mut provider_id = provider_id;
            let mut provider_model = turn_provider_model.clone();

            // Retry and failover are two different decisions and are no
            // longer taken by one switch.
            //
            // **Retrying the same provider** after a transient error (a reset
            // connection, a 502, a gateway timeout, a 429) is what any HTTP
            // client should do, and it is what a flaky endpoint needs: the
            // request that failed was fine, the network moment was not.
            // Reaching a hosted endpoint that intermittently refuses — the
            // reported case was an Alibaba `compatible-mode/v1` region —
            // otherwise ends the user's whole turn on the first hiccup, with
            // no attempt to simply ask again. The classification
            // (`is_retryable`), the jittered backoff and the `Retry-After`
            // floor below were all already built and correct; only the
            // attempt budget was missing, because it was tied to a setting
            // about something else.
            //
            // **Failing over to a different provider** is a different matter:
            // it sends the conversation somewhere the user did not choose for
            // this turn, on someone else's credentials and bill. That stays
            // opt-in, gated on `fallback.enabled` at the re-resolution below.
            let max_attempts = self.fallback_cfg.max_retries + 1;
            let mut attempt = 0u32;
            let turn_result = loop {
                attempt += 1;
                // Recomputed every attempt, not once up front: fallback can
                // switch `provider_id` mid-loop (below), and each provider's
                // own `-np`/`--parallel` slot count is independent — reusing
                // an id_slot derived from a *different* provider's slot
                // count against this one would pin to a slot that may not
                // even exist there, or collide with an unrelated session.
                let id_slot = self
                    .router
                    .parallel_slots(&provider_id)
                    .filter(|&n| n > 0)
                    .map(|n| crate::provider::slots::assign_slot(&provider_id, session_id, n as usize));
                // Same reasoning as `id_slot` above: sampling is per-provider
                // (a self-hosted endpoint gets a repetition-safe floor, a
                // hosted one gets none — see `provider::sampling`), so it
                // must be re-resolved against whichever provider fallback
                // has landed on for this attempt, not cached from the first.
                //
                // A session's `sampling_preset` (§6.2/D6) merges *over* that
                // floor, so a preset overrides only what it names and the
                // per-dialect floor still fills the rest.
                let provider_sampling = self.router.sampling(&provider_id);
                let mut sampling = match preset.as_ref() {
                    Some(p) => crate::provider::sampling::merge(p, &provider_sampling),
                    None => provider_sampling,
                };
                // Applied after the preset/floor merge — effort is a level to
                // translate per dialect, not a knob to merge, and neither
                // presets nor floors carry one to combine it with. Cloned
                // because this runs once per tool-loop iteration and `Effort` is
                // no longer `Copy` (it can carry a model-specific level string).
                sampling.effort = effort.clone();
                sampling.session_key = Some(session_key.clone());
                sampling.own_reasoning = chat_notes;
                if let Some(cap) = reasoning_cap {
                    if reasoning_exhausted {
                        // Latched. Drop to the delegate's low level *and* pin an
                        // explicit max_tokens. The low level, not `None`: `None`
                        // is the model's own default, which on a self-hosted
                        // Qwen3.8 is xhigh and on the adaptive Claude models is
                        // thinking on — so the old "effort off" latch widened
                        // thinking rather than narrowing it. The pin: on
                        // Anthropic, a lower effort falls out of the
                        // `(base + 4096)` branch toward a bare 4096, which would
                        // shrink the delegate's output room at exactly the step
                        // it has to write its report.
                        sampling.effort = delegate_effort.clone();
                        sampling.reasoning_max_tokens = None;
                        sampling.max_tokens = Some(
                            sampling
                                .max_tokens
                                .unwrap_or(0)
                                .max(report_reserve.max(REPORT_RESERVE_FLOOR)),
                        );
                    } else {
                        // A hint, where the dialect has a field for it. The
                        // accumulator below is what actually enforces this.
                        let remaining = (tokens::reasoning_budget_tokens(
                            cap,
                            Some(context_length),
                            projected_input,
                            report_reserve,
                            i32::MAX,
                        ) - reasoning_spent)
                            .max(0);
                        sampling.reasoning_max_tokens = Some(remaining);
                    }
                }
                if in_wrapup {
                    // Counter-intuitive and load-bearing: withdrawing the tools
                    // switches Anthropic extended thinking *on*.
                    // `anthropic_thinking` short-circuits with
                    // `if has_tools { return (max, None) }`, and that guard —
                    // derived from the very tool list emptied above — is the
                    // only thing suppressing thinking on a normal agent step.
                    // At Medium effort with no explicit cap it would otherwise
                    // return `((16384 + 4096).min(65536), Some(16384))`, i.e.
                    // max_tokens jumping 4096 -> 20480 on the one request
                    // issued *because* input is already near the ceiling.
                    //
                    // Clamping max_tokens alone does not fix it: with a 2048
                    // cap the budget arithmetic yields `16384.min(2048 - 1024)`
                    // = 1024, which clears the >= 1024 test, so thinking stays
                    // on and eats half the wrap-up budget on reasoning nobody
                    // will read. Zero the effort as well — except on a
                    // delegate, whose floor is its own low level: there
                    // `None` is the model's default (xhigh on a self-hosted
                    // Qwen3.8 template), which would spend the whole clamped
                    // budget thinking and leave the wrap-up empty.
                    //
                    // All of that is about a request whose tools were
                    // withdrawn, which only the pre-flight valve still does
                    // (it has no room left for them). The context valve keeps
                    // the tools and rules out the call, so the guard above
                    // still holds and the effort stays the turn's own: the
                    // effort is rendered at the front of the prompt on some
                    // servers, and changing it lost the whole cached prefix.
                    if tools_for_turn.is_empty() {
                        sampling.effort = delegate_effort.clone();
                    } else {
                        sampling.no_tool_calls = true;
                    }
                    sampling.max_tokens = Some(tokens::wrapup_max_tokens(
                        real_window,
                        shown(projected_input),
                        WRAPUP_MAX_TOKENS_FLOOR,
                        if salvaged {
                            SALVAGE_MAX_TOKENS
                        } else {
                            WRAPUP_MAX_TOKENS_CEILING
                        },
                    ));
                }
                // The ephemeral thought-seed prefill rides the FIRST provider
                // request only: it primes the model's reply to the new user
                // message; later iterations continue from real tool results.
                // It is deliberately NOT in `messages` (so it can never be
                // persisted into the transcript) — appended to a copy here
                // instead.
                //
                // That copy is now made *only* when there is a seed to append.
                // This used to deep-clone the entire conversation on every
                // attempt, inside the retry loop, inside the step loop — N
                // steps x M attempts full copies of a structure that grows all
                // turn, and with serde_json's `preserve_order` every clone
                // rebuilds an IndexMap per message. The providers immediately
                // rebuild the array anyway (system-message merge/hoist, tool
                // argument stringification), so the caller's copy was pure
                // duplicate work; they take `&[Value]` now and materialize once.
                // Calls made through `use_tool` go back as the model wrote
                // them; everywhere else they are the real tool's.
                let as_written = self.gate.as_ref().and_then(|g| g.as_written(&messages));
                let seeded: Option<Vec<Value>> = match &thought_seed_msg {
                    Some(seed) if step == 0 => {
                        let mut o = as_written.clone().unwrap_or_else(|| messages.clone());
                        o.push(seed.clone());
                        Some(o)
                    }
                    _ => None,
                };
                let outgoing: &[Value] = seeded
                    .as_deref()
                    .or(as_written.as_deref())
                    .unwrap_or(&messages);
                // A `chat_completion` `Err` and a mid-stream failure from
                // `process_stream` are the same kind of failure — a transient
                // error that the retry/failover block below must handle with a
                // shared attempt budget. (Mid-stream errors used to fall
                // through as an empty `finish_reason:"error"` delta and then
                // re-call the same provider unboundedly, one `step` per
                // failure, until `max_steps` — see `process_stream`.)
                let outcome: TurnStreamResult = match self
                    .router
                    .chat_completion(
                        &provider_id,
                        outgoing,
                        // `None`, not `Some(vec![])`: `openai_compat` writes the
                        // vec through unconditionally, and a bare `"tools": []`
                        // is a 400 on several OpenAI-compatible endpoints.
                        if tools_for_turn.is_empty() {
                            None
                        } else {
                            Some(tools_for_turn.clone())
                        },
                        sampling,
                        Some(provider_model.clone()),
                        id_slot,
                        // The user is waiting on this one, and it is charged to
                        // the app that owns the session.
                        turn_app_id
                            .as_deref()
                            .unwrap_or(crate::provider::queue::DAEMON_LANE),
                        self.priority,
                        // Unconstrained, deliberately: a schema is applied to
                        // the final answer only, by `finalize_structured`
                        // after this loop. Constraining the tool loop itself
                        // would forbid tool calls outright on Anthropic (whose
                        // mechanism *is* a forced tool) — see
                        // `provider::schema`'s "Interaction with tools".
                        &ResponseSpec::text(),
                    )
                    .await
                {
                    // Stamp who actually answered: `provider_id`/`provider_model`
                    // are this attempt's, i.e. after any failover.
                    Ok(s) => self.process_stream(s, event_tx).await.map(|mut r| {
                        r.4.provider_id = Some(provider_id.clone());
                        r.4.model = Some(provider_model.clone());
                        r
                    }),
                    Err(e) => Err(e),
                };
                match outcome {
                    Ok(result) => break result,
                    Err(e) => {
                        // Passive circuit breaker: a transport-class failure
                        // (connect error, header timeout, mid-stream drop —
                        // `Request`/`ConnectFailed`/`Timeout`, see
                        // `is_transport_error`) marks this provider unhealthy
                        // with a cooldown, so the failover re-resolution below
                        // — and any future unpinned turn — skips it until a
                        // health probe flips it back.
                        if e.is_transport_error() {
                            self.router.mark_unhealthy(&provider_id, &format!("{e}"));
                        }
                        // The provider counted more than we did (a code-heavy
                        // turn tokenizes worse than our estimate): rebuild the
                        // turn from the model's notes and ask once more,
                        // rather than end it with nothing.
                        if let ProviderError::ContextExceeded { context_window, .. } = &e {
                            if let Some(real) = context_window {
                                if Some(*real) != self.router.context_length(&provider_id) {
                                    self.router.set_context_length(&provider_id, *real);
                                }
                            }
                            // The refused prompt was at least a window long,
                            // whatever our count of it said.
                            let real = context_window.unwrap_or(real_window).max(1);
                            if !has_image(&messages) {
                                let ours = tokens::count_messages_tokens(&messages)
                                    + schema_tokens(&tools_for_turn, &mut schema_tokens_cache);
                                if ours < real {
                                    self.router.calibration.observe(
                                        &provider_id,
                                        &provider_model,
                                        real as i64,
                                        ours as i64,
                                    );
                                }
                            }
                            let ratio = self
                                .router
                                .calibration
                                .ratio(pool, &provider_id, &provider_model)
                                .await;
                            let window = calibration::to_ours(real, ratio).max(1);
                            let plan_pos =
                                task_plan.as_ref().and_then(crate::plan::Plan::position);
                            if !salvaged {
                                if let Some((rebuilt, n)) =
                                    salvage_request(&messages, window, plan_pos.as_deref())
                                {
                                    tracing::warn!(
                                        session_id,
                                        step,
                                        window,
                                        after = n,
                                        "provider says the turn exceeds its window — rebuilt \
                                         it from the model's notes for a final answer"
                                    );
                                    messages = rebuilt;
                                    tools_for_turn.clear();
                                    in_wrapup = true;
                                    wrapup_issued = true;
                                    salvaged = true;
                                    last_usage = None;
                                    projected_input = n;
                                    let _ = event_tx.send(SSEEvent {
                                        event_type: SSEEventType::ToolFinish,
                                        tool_name: Some(CONTEXT_BUDGET_TOOL.into()),
                                        tool_result: Some(
                                            "This turn's tool output no longer fits this \
                                             model's context window, so it was set aside; the \
                                             answer is written from the model's notes and \
                                             reports."
                                                .into(),
                                        ),
                                        session_id: Some(session_id.to_string()),
                                        ..Default::default()
                                    });
                                    continue;
                                }
                            }
                        }
                        // A fatal classification (bad key, exhausted billing,
                        // overlong context) won't be fixed by another attempt
                        // — fail fast instead of burning the budget and
                        // possibly triggering a pointless `ModelFailover`.
                        if attempt >= max_attempts || !e.is_retryable() {
                            // release-fixes item 27: `wire_type_tag` is `Some`
                            // for the classified cases the frontend can give
                            // real guidance on (context/credits/auth/network)
                            // — those go out as the distinct `provider_error`
                            // event so `error_type` actually reaches it,
                            // instead of the generic untagged `error` every
                            // chat_completion failure used to collapse into
                            // regardless of what was actually wrong.
                            // A context overflow that still got past the
                            // pre-flight guard means our idea of the window
                            // was wrong. The provider just told us the real
                            // one (`n_ctx`), so record it — otherwise the
                            // valve keeps budgeting against the same bad
                            // number and blows the window again next turn —
                            // and compact before returning, because this
                            // `return` is above the post-turn compaction pass
                            // and without it the session stays a wall.
                            if let ProviderError::ContextExceeded { context_window, .. } = &e {
                                if let Some(real) = context_window {
                                    if Some(*real) != self.router.context_length(&provider_id) {
                                        tracing::warn!(
                                            session_id,
                                            provider_id,
                                            real,
                                            "provider reports a different context window than \
                                             configured — correcting"
                                        );
                                        self.router.set_context_length(&provider_id, *real);
                                    }
                                }
                                let real = context_window.unwrap_or(real_window);
                                let ratio = self
                                    .router
                                    .calibration
                                    .ratio(pool, &provider_id, &provider_model)
                                    .await;
                                let window = calibration::to_ours(real, ratio).max(1);
                                self.spawn_compaction(
                                    pool,
                                    session_id,
                                    &provider_id,
                                    Some(provider_model.clone()),
                                    window,
                                    true,
                                );
                            }
                            let tag = e.wire_type_tag();
                            let _ = event_tx.send(SSEEvent {
                                event_type: if tag.is_some() {
                                    SSEEventType::ProviderError
                                } else {
                                    SSEEventType::Error
                                },
                                error_message: Some(format!("{}", e)),
                                error_type: tag.map(String::from),
                                session_id: Some(session_id.to_string()),
                                is_last: true,
                                ..Default::default()
                            });
                            return;
                        }
                        // Jittered exponential backoff; a provider-supplied
                        // `Retry-After` hint (429/503) is honored as a floor
                        // so we don't hammer a rate-limited endpoint on our
                        // own (shorter) schedule.
                        let backoff = backoff_ms(self.fallback_cfg.retry_delay_ms, attempt);
                        let delay_ms = match e.retry_after() {
                            Some(secs) => backoff.max(secs.saturating_mul(1000)),
                            None => backoff,
                        };
                        if delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                        // Re-resolve — the router prefers a healthy provider,
                        // so if a background health check has since marked
                        // the one that just failed unhealthy (or another
                        // provider outranks it), this can pick a different
                        // one; otherwise it retries the same provider.
                        //
                        // Skipped entirely when failover is off: the retry
                        // above still happens, it just goes back to the
                        // provider the user picked. Re-resolving anyway would
                        // reintroduce the cross-provider switch through the
                        // back door, since the router is free to return a
                        // different id.
                        if !self.fallback_cfg.enabled
                            || host_pinned.is_some()
                            || self
                                .google_reached_others
                                .load(std::sync::atomic::Ordering::SeqCst)
                        {
                            continue;
                        }
                        if let Ok(next_id) = self.resolve_provider(session_id, None).await {
                            // A failover that lands on a denied model is not a
                            // failover, it is the bypass. Staying put and
                            // retrying the provider that just failed is the
                            // lesser harm: it may recover, and if it does not
                            // the run ends with an error the caller can read
                            // rather than a bill it cannot.
                            let next_model = self.model_for(
                                &next_id,
                                effective_provider.as_deref(),
                                model_override,
                            );
                            if next_id != provider_id
                                && crate::agent::subagent_pick::is_denied(&next_model, &model_deny)
                            {
                                tracing::info!(
                                    session_id,
                                    from = %provider_id,
                                    to = %next_id,
                                    "declining a failover onto a denylisted subagent model"
                                );
                            } else if next_id != provider_id
                                && !may_take_over(
                                    self.router.access(&provider_id).as_ref(),
                                    self.router.access(&next_id).as_ref(),
                                    self.holds_google(session_id),
                                )
                            {
                                // The turn's tools and folders were settled
                                // for the provider it started on.
                                tracing::info!(
                                    session_id,
                                    from = %provider_id,
                                    to = %next_id,
                                    "declining a failover onto a provider with other permissions"
                                );
                            } else if next_id != provider_id {
                                let _ = event_tx.send(SSEEvent {
                                    event_type: SSEEventType::ModelFailover,
                                    content: Some(format!(
                                        "Switching from provider '{provider_id}' to '{next_id}' \
                                         after error: {e}. The model changes with it — a model \
                                         pinned to '{provider_id}' does not apply to '{next_id}'."
                                    )),
                                    session_id: Some(session_id.to_string()),
                                    reason: Some("error_switch".to_string()),
                                    provider_id: Some(next_id.clone()),
                                    from_provider_id: Some(provider_id.clone()),
                                    ..Default::default()
                                });
                                provider_id = next_id;
                                // Its limits are the same, but not whose
                                // saved answers count.
                                let scope = self.router.access(&provider_id).and_then(|p| p.scope);
                                if let (Some(policy), Some(scope)) = (self.access.as_mut(), scope) {
                                    policy.scope = Some(scope);
                                }
                                // The pin does not follow the failover either —
                                // same rule, and this site is the one that
                                // switches providers *mid-turn*, so a carried
                                // pin here changes the model under a
                                // conversation already in progress.
                                provider_model = self.model_for(
                                    &provider_id,
                                    effective_provider.as_deref(),
                                    model_override,
                                );
                            }
                        }
                    }
                }
            };

            let (content_buf, mut turn_tool_calls, finish_reason, mut turn_usage, timing) =
                turn_result;
            // What arrived of a call the output limit cut off, out of the call
            // before it is saved anywhere (`cut_off`).
            let cut_off_partials =
                crate::agent::cut_off::take_partials_indexed(&mut turn_tool_calls);
            let step_hit_limit = finish_reason
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case("length") || r.eq_ignore_ascii_case("max_tokens"));

            // Reasoning accounting. This — not the wire fields — is what makes
            // the cap real: three of the five dialects have no budget field at
            // all, including the self-hosted ones where an over-thinking
            // quantized model is most likely.
            if let Some(cap) = reasoning_cap {
                reasoning_spent = reasoning_spent.saturating_add(timing.reasoning_tokens);
                let budget = tokens::reasoning_budget_tokens(
                    cap,
                    Some(context_length),
                    projected_input,
                    report_reserve,
                    i32::MAX,
                );
                // `budget > 0` is not redundant with the comparison. A budget
                // below `MIN_REASONING_BUDGET` resolves to zero — which happens
                // at step 0 on any model whose window leaves less than a
                // thousand tokens of headroom once the report reserve is taken —
                // and `0 >= 0` then latched on a run that had not thought at
                // all, announcing "spent 0 of 0 tokens" and turning thinking off
                // before the first step. A budget of zero means there was never
                // room to think here, which the wrap-up valve already handles;
                // it is not a run that overspent.
                if !reasoning_exhausted && budget > 0 && reasoning_spent >= budget {
                    reasoning_exhausted = true;
                    tracing::info!(
                        session_id,
                        spent = reasoning_spent,
                        budget,
                        "reasoning budget exhausted; thinking disabled for the rest of this run"
                    );
                    // A latch, not an abort. The delegate still owes its caller
                    // a report, and one written without further thinking is far
                    // more useful than a turn that ended with nothing.
                    let notice = format!(
                        "Reasoning budget spent ({reasoning_spent} of {budget} tokens). \
                         Thinking is now off. Finish with what you have, and record anything \
                         you could not determine in `refusals`."
                    );
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ToolFinish,
                        tool_name: Some(REASONING_BUDGET_TOOL.to_string()),
                        tool_result: Some(notice.clone()),
                        session_id: Some(session_id.to_string()),
                        ..Default::default()
                    });
                    messages.push(control_message(notice.clone()));
                }
            }

            // A failover inside the attempt loop above is a real, announced
            // switch — carry it to the remaining steps instead of letting the
            // next iteration silently revert to the pinned provider.
            turn_provider_id = provider_id.clone();
            turn_provider_model = provider_model.clone();
            last_provider_id = Some(provider_id.clone());
            last_provider_model = Some(provider_model.clone());

            if finish_reason.as_deref() == Some("content_ceiling_exceeded") {
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::Error,
                    error_message: Some(format!(
                        "Response exceeded {} characters without stopping, most likely a \
                         repetition loop — the reply was cut off. If this keeps happening on \
                         this provider, check Settings → Providers → Advanced for a \
                         presence-penalty override.",
                        MAX_TURN_CONTENT_CHARS
                    )),
                    session_id: Some(session_id.to_string()),
                    is_last: true,
                    ..Default::default()
                });
                return;
            }

            // Record usage
            if let Some(usage_val) = turn_usage.as_mut() {
                let count = |usage: &Value, key: &str| usage.get(key).and_then(Value::as_i64);
                let input_tokens = count(usage_val, "input_tokens").unwrap_or(0);
                // Our own count of the same prompt, once per turn: it is a
                // full encode, and one sample is enough to follow a model.
                let estimated = if calibrated || input_tokens <= 0 || has_image(&messages) {
                    None
                } else {
                    calibrated = true;
                    let ours = tokens::count_messages_tokens(&messages)
                        + schema_tokens(&tools_for_turn, &mut schema_tokens_cache);
                    self.router.calibration.observe(
                        &provider_id,
                        &provider_model,
                        input_tokens,
                        ours as i64,
                    );
                    Some(ours as i64)
                };
                let ratio = self
                    .router
                    .calibration
                    .ratio(pool, &provider_id, &provider_model)
                    .await;
                // Mark taken here, before the assistant message is pushed
                // below, so it cleanly separates "what the provider counted"
                // from "what we appended after" — that split is what makes the
                // next iteration's reserve check a delta rather than a full
                // re-encode of the transcript.
                last_usage = Some((
                    messages.len(),
                    calibration::to_ours(i32::try_from(input_tokens).unwrap_or(i32::MAX), ratio),
                ));
                let mut call = crate::storage::usage::UsageRow {
                    provider_id: provider_id.clone(),
                    model: provider_model.clone(),
                    prompt_tokens: input_tokens,
                    completion_tokens: count(usage_val, "output_tokens").unwrap_or(0),
                    cache_read_tokens: count(usage_val, "cache_read_tokens"),
                    cache_creation_tokens: count(usage_val, "cache_creation_tokens"),
                    estimated_prompt_tokens: estimated,
                    ..Default::default()
                };
                let prefill_ms = count(usage_val, crate::provider::base::PREFILL_KEY);
                self.router.cache_costs.observe(
                    &provider_id,
                    &provider_model,
                    &crate::provider::cache_cost::Call {
                        prompt_tokens: input_tokens,
                        cached_tokens: call.cache_read_tokens,
                        prefill_ms,
                        ttft_ms: timing.ttft_ms,
                        tools_changed: self.gate.as_ref().is_some_and(|g| {
                            g.changed.swap(false, std::sync::atomic::Ordering::SeqCst)
                        }),
                    },
                );
                if let Some(gate) = self.gate.as_ref() {
                    gate.costly.store(
                        self.router.tool_change_is_costly(
                            &provider_id,
                            &provider_model,
                            input_tokens,
                        ),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                }
                let reported =
                    count(usage_val, crate::provider::base::COST_KEY).map(|n| n as f64 / 1e8);
                let (cost, source) = crate::agent::context::stats::call_cost(
                    reported,
                    self.router.pricing(&provider_id),
                    &call,
                );
                if let Some(obj) = usage_val.as_object_mut() {
                    obj.remove(crate::provider::base::COST_KEY);
                    obj.remove(crate::provider::base::PREFILL_KEY);
                    if let Some(cost) = cost {
                        obj.insert("cost_usd".into(), json!(cost));
                        obj.insert("cost_source".into(), json!(source));
                    }
                }
                call.cost_usd = cost;
                call.cost_source = source.map(String::from);
                self.stats.record_usage(session_id, &call).await;
            }

            // Emit timing
            let _ = timings::insert_timing(
                pool,
                &timings::TimingRow {
                    id: uuid::Uuid::new_v4().to_string(),
                    session_id: session_id.to_string(),
                    provider_id: Some(provider_id.clone()),
                    model: Some(provider_model.clone()),
                    ttfb_ms: Some(timing.ttfb_ms),
                    ttft_ms: Some(timing.ttft_ms),
                    generation_ms: Some(timing.generation_ms),
                    total_tokens: Some(timing.total_tokens),
                    created_at: None,
                },
            )
            .await;

            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::LlmTiming,
                session_id: Some(session_id.to_string()),
                ttfb_ms: Some(timing.ttfb_ms),
                ttft_ms: Some(timing.ttft_ms),
                generation_ms: Some(timing.generation_ms),
                tokens_per_second: timing.tokens_per_second,
                provider_id: Some(provider_id.clone()),
                model: Some(provider_model.clone()),
                total_tokens: Some(timing.total_tokens as i64),
                ..Default::default()
            });

            if let Some(ref fr) = finish_reason {
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::LlmStop,
                    content: Some(fr.clone()),
                    session_id: Some(session_id.to_string()),
                    usage: turn_usage.clone(),
                    ..Default::default()
                });
            }

            // Budget check handling
            let mut budget_granted_this_step = false;
            if in_budget_check {
                let has_budget = turn_tool_calls.iter().any(|tc| {
                    tc.function.get("name").and_then(|v| v.as_str()) == Some(BUDGET_TOOL)
                });
                let has_other = turn_tool_calls.iter().any(|tc| {
                    tc.function.get("name").and_then(|v| v.as_str()) != Some(BUDGET_TOOL)
                });
                if pushed_budget_nudge {
                    pop_control_message(&mut messages, "budget_nudge");
                }

                if has_other && !has_budget {
                    let err: String =
                        "Step limit reached. Call request_more_steps or stop.".to_string();
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ToolFinish,
                        tool_name: Some("__budget__".into()),
                        tool_result: Some(err.clone()),
                        session_id: Some(session_id.to_string()),
                        ..Default::default()
                    });
                    // Persist what the model actually produced this turn
                    // (including any tool call(s) it attempted) before
                    // bouncing it back for another attempt — this used to
                    // fall straight to `continue` without ever appending
                    // the assistant message, silently discarding it: the
                    // model would have no memory of having tried, and its
                    // output was gone from history for good.
                    push_assistant(
                        &mut messages,
                        annotate_assistant(
                            build_assistant_message(&content_buf, &turn_tool_calls),
                            &timing,
                        ),
                    );
                    // Those persisted `tool_calls` are never executed here, so
                    // without results the next provider request carried
                    // dangling tool_calls (HTTP 400 on OpenAI-compatible
                    // endpoints) — append a synthetic error result per call so
                    // the pairing stays valid (`build_aborted_tool_results`).
                    messages.extend(build_aborted_tool_results(
                        &turn_tool_calls,
                        ABORTED_FOR_STEP_BUDGET,
                    ));
                    messages.push(control_message(err.clone()));
                    budget_pending = true;
                    step += 1;
                    if let Err(e) = self.context.save_messages(session_id, &mut messages).await {
                        tracing::warn!("failed to save messages for session {session_id}: {e}");
                    }
                    continue;
                }

                if has_budget {
                    budget_pending = false;
                    budget_granted_this_step = true;
                    // Actually grant the extension the model was told it got —
                    // previously this stripped the call without emitting a tool
                    // result, leaving a bare trailing assistant message (which
                    // providers reject or treat as finished) and even breaking
                    // immediately when `finish_reason` was `stop`/`end_turn`.
                    // Keeping `request_more_steps` in `turn_tool_calls` and
                    // answering it synthetically below preserves a valid
                    // `assistant(tool_calls) -> tool(result)` exchange.
                    max_steps = (max_steps + BUDGET_EXTENSION_STEPS as i64).min(MAX_STEPS_CEILING);
                } else if turn_tool_calls.is_empty() {
                    budget_pending = false;
                    let finishing = finish_reason.as_deref() == Some("stop")
                        || finish_reason.as_deref() == Some("end_turn");
                    if finishing
                        && self
                            .collect_outstanding_specialists(
                                session_id,
                                &content_buf,
                                AUTO_COLLECT_AFTER_ANSWER,
                                &mut messages,
                                event_tx,
                            )
                            .await
                    {
                        step += 1;
                        continue;
                    }
                    // Same fix as above: this path used to `break`/`continue`
                    // without ever appending the assistant message.
                    push_assistant(
                        &mut messages,
                        annotate_assistant(
                            build_assistant_message(&content_buf, &turn_tool_calls),
                            &timing,
                        ),
                    );
                    if let Err(e) = self.context.save_messages(session_id, &mut messages).await {
                        tracing::warn!("failed to save messages for session {session_id}: {e}");
                    }
                    if finish_reason.as_deref() == Some("stop")
                        || finish_reason.as_deref() == Some("end_turn")
                    {
                        break;
                    }
                    step += 1;
                    continue;
                }
            }

            // Wrap-up completion. `in_wrapup` and `in_budget_check` are
            // mutually exclusive by `decide_turn_mode`, so the two
            // `messages.pop()` calls can never both run in one iteration —
            // that invariant is what makes "exactly one system message is
            // injected per iteration and it is always popped" checkable.
            if in_wrapup {
                // Popped for the same reason as the budget branch's pop. Note
                // this is NOT about persistence: `save_messages` skips
                // `role == "system"` entirely. It is about not leaving a stale
                // message to drift every later delta count, and about keeping
                // that invariant one line long.
                pop_control_message(&mut messages, "wrapup");
                messages.push(annotate_assistant(
                    wrapup_persist_shape(&content_buf, &turn_tool_calls),
                    &timing,
                ));
                if let Err(e) = self.context.save_messages(session_id, &mut messages).await {
                    tracing::warn!("failed to save messages for session {session_id}: {e}");
                }
                // Unconditional — `finish_reason` is deliberately ignored.
                //
                // A clamped `max_tokens` makes `finish_reason: "length"` the
                // *likely* outcome for a chatty model, and the normal path
                // below only breaks on `stop`/`end_turn`. Falling through would
                // `step += 1; continue` with `projected_input` now larger,
                // whereupon the latch stops the re-injection but the full tool
                // set is offered again with less room than when we intervened —
                // the feature would cost a round trip and achieve nothing, then
                // burn to `max_steps`.
                //
                // Ignoring the finish reason is sound because another iteration
                // cannot acquire room, only consume it. Breaking here falls
                // through to the post-turn compaction spawn below, which
                // reclaims room for the user's *next* turn. The valve is a
                // graceful bridge to compaction, not a retry loop — which is
                // exactly what the system message promises the model.
                break;
            }

            // The model is answering, but specialists it started have not all
            // been collected. A turn may not end on an answer written without
            // their reports, so collect them now and give the model a step to
            // write the answer again. Checked *before* the assistant message is
            // pushed: once saved it has a DB id, and the answer text has to
            // travel on the same message as the collection call instead.
            //
            // Deliberately not gated on `finish_reason`. A model that stopped
            // calling tools is done working whatever reason the provider
            // reported, and the reasons that are not `stop`/`end_turn` —
            // `length`, a dialect that reports nothing at all — are exactly the
            // ones that used to fall through to `step += 1` and let the turn
            // burn to its ceiling with paid-for reports still uncollected.
            if turn_tool_calls.is_empty()
                && self
                    .collect_outstanding_specialists(
                        session_id,
                        &content_buf,
                        AUTO_COLLECT_AFTER_ANSWER,
                        &mut messages,
                        event_tx,
                    )
                    .await
            {
                step += 1;
                continue;
            }

            // Resolve cut-off calls *before* pushing the assistant message and
            // counting against `max_tool_calls`, so persisted history holds the
            // resolved arguments instead of `{"__error": ...}` and salvaged
            // writes count against the tool-call budget.
            let mut cut_off_notes: Vec<Option<String>> = vec![None; turn_tool_calls.len()];
            for (idx, tc) in turn_tool_calls.iter_mut().enumerate() {
                let Some(raw) = cut_off_partials.get(&idx) else {
                    continue;
                };
                let tname = tc
                    .function
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("unknown")
                    .to_string();
                if let Some(args) = tc.function.get_mut("arguments") {
                    cut_off_notes[idx] = crate::agent::cut_off::resolve(
                        &tname,
                        args,
                        raw,
                        step_hit_limit,
                        session_cwd,
                    );
                }
            }

            // Add assistant message (reached for a non-budget-check turn, or
            // a budget-check turn that approved more steps and still has
            // real tool calls left to execute this same turn).
            push_assistant(
                &mut messages,
                annotate_assistant(
                    build_assistant_message(&content_buf, &turn_tool_calls),
                    &timing,
                ),
            );

            if turn_tool_calls.is_empty() {
                if finish_reason.as_deref() == Some("stop")
                    || finish_reason.as_deref() == Some("end_turn")
                {
                    if let Err(e) = self.context.save_messages(session_id, &mut messages).await {
                        tracing::warn!("failed to save messages for session {session_id}: {e}");
                    }
                    break;
                }
                step += 1;
                continue;
            }

            // Execute tool calls concurrently (bounded by max_concurrent_tool_calls).
            // Any synthetic `request_more_steps` call is answered in-process here
            // rather than routed through HITL/MCP, granting the extension if it
            // was not already granted in the budget-check block above.
            let tool_images: dashmap::DashMap<String, Vec<crate::models::mcp::ToolResultImage>> =
                dashmap::DashMap::new();
            let counts: Vec<bool> = turn_tool_calls
                .iter()
                .map(|tc| {
                    tc.function.get("name").and_then(|v| v.as_str()) != Some(BUDGET_TOOL)
                        && tc
                            .function
                            .get("arguments")
                            .and_then(|a| a.get("__error"))
                            .is_none()
                })
                .collect();
            let refused = tool_cap_refusals(&counts, max_tool_calls, &mut tool_calls_used);
            // Judged once for the step: searches sent together run up to the
            // per-step cap (3 on the first search step, 2 thereafter).
            let can_save = outputs.has_folder() && !delegate;
            let search_closed = web.search_refusal(can_save);
            let (first_search_step, step_search_limit) = web.begin_search_step();
            let mut step_searches_admitted: usize = 0;
            let mut real_calls: Vec<ToolCall> = Vec::with_capacity(turn_tool_calls.len());
            let mut real_notes: Vec<Option<String>> = Vec::with_capacity(turn_tool_calls.len());
            // Per call: answered in-process (`request_more_steps`, or refused
            // by the tool-call cap) with this text, or `None` to run it.
            let mut answered: Vec<Option<String>> = Vec::with_capacity(turn_tool_calls.len());
            for (((tc, &refuse), &valid_args), note) in turn_tool_calls
                .iter()
                .zip(&refused)
                .zip(&counts)
                .zip(cut_off_notes)
            {
                let name = tc
                    .function
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let is_search = crate::agent::web_budget::is_search(name);
                if name == BUDGET_TOOL {
                    if !(in_budget_check || budget_granted_this_step) {
                        // Offered between checkpoints only to keep the tool
                        // list stable: no checkpoint asked, so no grant.
                        answered.push(Some(BUDGET_NOT_DUE.to_string()));
                        continue;
                    }
                    if !budget_granted_this_step {
                        budget_pending = false;
                        budget_granted_this_step = true;
                        max_steps =
                            (max_steps + BUDGET_EXTENSION_STEPS as i64).min(MAX_STEPS_CEILING);
                    }
                    // Filled in below, once every grant this step is counted.
                    answered.push(Some(String::new()));
                } else if let Some(text) = (if is_search {
                    search_closed.clone().or_else(|| {
                        // Past the tool-call budget, that refusal speaks alone.
                        (valid_args && !refuse)
                            .then_some(step_search_limit)
                            .flatten()
                            .filter(|&limit| step_searches_admitted >= limit)
                            .map(|limit| WebBudget::step_limit_refusal(first_search_step, limit))
                    })
                } else {
                    None
                })
                .or_else(|| {
                    (crate::agent::checkpoint::reads_web(name)
                        && crate::agent::checkpoint::research_closed_at(
                            web.pages(),
                            &outputs,
                            crate::agent::checkpoint::gate_pages_for(context_length),
                        )
                        && metadata.get(crate::cartridges::runner::META_RUN).is_none())
                    .then(|| crate::agent::checkpoint::research_closed_refusal(web.pages()))
                }) {
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ToolStart,
                        tool_name: Some(name.to_string()),
                        tool_args: tc.function.get("arguments").cloned(),
                        tool_call_id: Some(tc.id.clone()),
                        session_id: Some(session_id.to_string()),
                        ..Default::default()
                    });
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ToolFinish,
                        tool_name: Some(name.to_string()),
                        tool_result: Some(text.clone()),
                        tool_call_id: Some(tc.id.clone()),
                        session_id: Some(session_id.to_string()),
                        is_error: Some(self.mark_failed(&tc.id)),
                        ..Default::default()
                    });
                    answered.push(Some(text));
                } else if refuse {
                    let text = tool_cap_refusal(name, max_tool_calls.unwrap_or(0));
                    // A card for the call the model made, so a client shows it
                    // was refused rather than silently dropped.
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ToolStart,
                        tool_name: Some(name.to_string()),
                        tool_args: tc.function.get("arguments").cloned(),
                        tool_call_id: Some(tc.id.clone()),
                        session_id: Some(session_id.to_string()),
                        ..Default::default()
                    });
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ToolFinish,
                        tool_name: Some(name.to_string()),
                        tool_result: Some(text.clone()),
                        tool_call_id: Some(tc.id.clone()),
                        session_id: Some(session_id.to_string()),
                        is_error: Some(self.mark_failed(&tc.id)),
                        ..Default::default()
                    });
                    answered.push(Some(text));
                } else {
                    if is_search && valid_args {
                        step_searches_admitted += 1;
                    }
                    answered.push(None);
                    real_calls.push(tc.clone());
                    real_notes.push(note);
                }
            }
            *self
                .google_asker
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = provider_model.clone();
            let step_started = std::time::SystemTime::now();
            let real_results = if real_calls.is_empty() {
                Vec::new()
            } else {
                self.execute_tools(
                    session_id,
                    &real_calls,
                    allowed_dirs,
                    session_cwd,
                    &real_notes,
                    event_tx,
                    &tool_images,
                )
                .await
            };
            let mut real_iter = real_results.into_iter();
            let budget_reply = budget_grant_message(max_steps);
            let tool_results: Vec<String> = turn_tool_calls
                .iter()
                .zip(answered)
                .map(|(tc, answer)| match answer {
                    None => real_iter.next().unwrap_or_default(),
                    Some(text)
                        if text.is_empty()
                            && tc.function.get("name").and_then(|v| v.as_str())
                                == Some(BUDGET_TOOL) =>
                    {
                        budget_reply.clone()
                    }
                    Some(text) => text,
                })
                .collect();
            // One step may not fill the window on its own: a batch of 40
            // reads carried a turn past it before any shrink could run
            // (`compaction::fit_step_results`).
            let mut tool_results = tool_results;
            let search_counts: Vec<u32> = turn_tool_calls
                .iter()
                .zip(&tool_results)
                .filter_map(|(tc, result)| count_web_call(&web, tc, result))
                .collect();
            // The first step's note plans further searches, so it is left out
            // once the tool-call budget is spent.
            let calls_left = max_tool_calls.is_none_or(|cap| tool_calls_used < cap);
            let search_note =
                web.search_note(&search_counts, first_search_step && calls_left, can_save);
            // Items this turn already returned, shortened to what changed. An
            // earlier result of this same step does not count as shown: it
            // may yet be cut to fit, just below.
            let calls_before = repeats.total();
            let mut condensed: Vec<crate::agent::repeats::Condensed> = Vec::new();
            if chat_notes {
                let visible = crate::agent::repeats::visible(&messages);
                for (tc, result) in turn_tool_calls.iter().zip(tool_results.iter_mut()) {
                    let name = tc.function.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let mut c = repeats.condense(name, result, &visible);
                    repeats.count(name, &c);
                    if let Some(text) = c.text.take() {
                        *result = text;
                    }
                    if let Some(note) = c.note(name) {
                        result.push_str(&note);
                    }
                    condensed.push(c);
                }
            }
            let uncut: Vec<usize> = tool_results.iter().map(String::len).collect();
            {
                let keep: Vec<bool> = turn_tool_calls
                    .iter()
                    .map(|tc| {
                        matches!(
                            tc.function.get("name").and_then(|v| v.as_str()),
                            Some("await_specialists" | "call_specialist" | "plan")
                                | Some(BUDGET_TOOL)
                        )
                    })
                    .collect();
                let budget = crate::agent::compaction::step_output_budget(
                    context_length,
                    tokens::projected_input_tokens(last_usage, &messages),
                    wrapup_reserve,
                );
                let cut =
                    crate::agent::compaction::fit_step_results(&mut tool_results, &keep, budget);
                if cut > 0 {
                    tracing::info!(session_id, step, cut, budget, "cut this step's tool results to fit");
                }
            }

            // A step that called exactly one distinct non-budget tool continues
            // (or starts) a run; a step that fanned out across several tools or
            // only requested more steps is not the shape this is about.
            let distinct: std::collections::BTreeSet<&str> = real_calls
                .iter()
                .filter_map(|tc| tc.function.get("name").and_then(|v| v.as_str()))
                .collect();
            let single =
                (distinct.len() == 1).then(|| distinct.iter().next().copied().unwrap_or(""));
            match single {
                Some(name) if repeat_tool.as_deref() == Some(name) => repeat_runs += 1,
                Some(name) => {
                    repeat_tool = Some(name.to_string());
                    repeat_runs = 1;
                }
                None => {
                    repeat_tool = None;
                    repeat_runs = 0;
                }
            }
            // Appended to the last result only: the note is for the model's
            // next decision, and repeating it on every result of a fan-out
            // step would just spend context saying the same thing.
            let nudge = (repeat_runs >= REPEAT_TOOL_NUDGE_AFTER)
                .then(|| {
                    repeat_tool
                        .as_deref()
                        .map(|t| repeat_tool_nudge(t, repeat_runs))
                })
                .flatten();
            // The plan's reminder, on the same last result. Reloaded after a
            // step that called the plan tool, which is what changes it.
            let plan_called = real_calls.iter().any(|tc| {
                tc.function.get("name").and_then(|v| v.as_str()) == Some(crate::plan::PLAN_TOOL)
            });
            let mut beyond_plan = None;
            let mut answer_note = None;
            if plan_called {
                let stored = crate::plan::load(pool, session_id).await;
                plan_finished = stored.as_ref().is_some_and(crate::plan::Plan::is_finished);
                // The model answers next.
                if plan_finished && !answer_note_given && !delegate {
                    answer_note = web.answer_note();
                    answer_note_given = answer_note.is_some();
                }
                task_plan = stored.filter(crate::plan::Plan::is_open);
            } else if plan_finished && !real_calls.is_empty() && chat_notes {
                plan_finished = false;
                beyond_plan = Some(crate::plan::BEYOND_PLAN_NOTE);
            }
            let tally = chat_notes.then(|| repeats.tally(calls_before)).flatten();
            // A change to `outputs/` is progress too: the drift reminder
            // counts calls since the plan or the deliverable last moved.
            let could_write = real_calls.iter().any(|tc| {
                let name = tc.function.get("name").and_then(|v| v.as_str()).unwrap_or("");
                !crate::agent::checkpoint::cannot_write(name, &call_args(tc))
            });
            // A page or document a scrape saved is a source, not the
            // deliverable, wherever the model put it.
            for tc in &real_calls {
                if tc.function.get("name").and_then(|v| v.as_str()) == Some("lean_web_scrape") {
                    if let Some(path) = call_args(tc).get("path").and_then(|v| v.as_str()) {
                        outputs.note_scrape_save(path);
                    }
                }
            }
            let outputs_changed = outputs.after_step_of(could_write);
            if outputs_changed {
                web.note_saved();
            }
            if budget_granted_this_step {
                trim_after_checkpoint = true;
            }
            let plan_note = match &task_plan {
                Some(p)
                    if plan_drift
                        .after_step(real_calls.len() as u32, plan_called || outputs_changed) =>
                {
                    p.footer()
                }
                _ => None,
            };
            // A Word or Excel file saved this step that will not open
            // cleanly or has formulas in error (`office_notes`).
            let office_note = if real_calls.iter().any(|tc| {
                let name = tc.function.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = call_args(tc);
                crate::agent::office_notes::call_may_write(name, &args)
            }) && self.mcp.has_tool(
                &self.app_scope(session_id).await.0.unwrap_or_default(),
                crate::agent::office_notes::CHECK_TOOL,
            ) {
                let mut roots: Vec<std::path::PathBuf> =
                    allowed_dirs.iter().map(std::path::PathBuf::from).collect();
                if let Some(cwd) = session_cwd {
                    roots.insert(0, std::path::PathBuf::from(cwd));
                }
                crate::agent::office_notes::after_step(roots, step_started).await
            } else {
                None
            };
            let last = turn_tool_calls.len().saturating_sub(1);
            let mut condensed = condensed.into_iter();
            for (idx, (tc, result)) in turn_tool_calls.iter().zip(tool_results).enumerate() {
                let intact = uncut.get(idx) == Some(&result.len());
                let result = match repeated_failure(&mut failed_calls, tc, &result) {
                    Some(note) => format!("{result}{note}"),
                    None => result,
                };
                let result = match research_note_at(
                    &web,
                    &outputs,
                    tc,
                    &result,
                    crate::agent::checkpoint::gate_pages_for(context_length),
                ) {
                    Some(note) => format!("{result}{note}"),
                    None => result,
                };
                let content = if idx == last {
                    format!(
                        "{result}{}{}{}{}{}{}{}",
                        office_note.as_deref().unwrap_or(""),
                        nudge.as_deref().unwrap_or(""),
                        tally.as_deref().unwrap_or(""),
                        search_note.as_deref().unwrap_or(""),
                        answer_note.as_deref().unwrap_or(""),
                        beyond_plan.unwrap_or(""),
                        plan_note.as_deref().unwrap_or("")
                    )
                } else {
                    result
                };
                if let Some(c) = condensed.next() {
                    repeats.shown(&content, c, intact);
                }
                // A figure's markup goes to the user, not back to the model:
                // the row keeps the whole result (`viz_view`).
                let mut msg = match crate::agent::viz_view::model_view(&content) {
                    Some(view) => json!({
                        "role": "tool",
                        "content": view,
                        "tool_call_id": tc.id,
                        "_stored_content": content,
                    }),
                    None => json!({
                        "role": "tool",
                        "content": content,
                        "tool_call_id": tc.id,
                    }),
                };
                msg["_tool_failed"] = json!(self.take_failed(&tc.id));
                messages.push(msg);
            }

            // A `tool`-role message can't carry image blocks on every provider,
            // so any images a tool returned (e.g. `lean_read_image`) are
            // surfaced as one synthesized `user` turn right after the tool
            // results — the shape every vision provider accepts and the context
            // builder already normalizes (`normalize_image_block`). Ordered by
            // the tool calls so the images track the order they were produced.
            let mut image_parts: Vec<Value> = Vec::new();
            for tc in &turn_tool_calls {
                if let Some((_, imgs)) = tool_images.remove(&tc.id) {
                    for img in imgs {
                        image_parts.push(json!({
                            "type": "image_url",
                            "image_url": {
                                "url": format!("data:{};base64,{}", img.mime_type, img.data)
                            }
                        }));
                    }
                }
            }
            if !image_parts.is_empty() {
                let mut content = vec![json!({
                    "type": "text",
                    "text": crate::agent::user_text::TOOL_IMAGES
                })];
                content.extend(image_parts);
                messages.push(json!({ "role": "user", "content": content, "_from_tool": true }));
            }

            if let Err(e) = self.context.save_messages(session_id, &mut messages).await {
                tracing::warn!("failed to save messages for session {session_id}: {e}");
            }
            // Hand over any specialist that finished while this step's tools
            // ran, so the model sees it on its very next thought instead of at
            // the end of the turn. Silent and free when nothing is ready.
            report_unread = self
                .drain_ready_specialists(session_id, &mut messages, event_tx)
                .await;
            step += 1;
        }

        // Cloned before the compaction block below moves `last_provider_id`/
        // `last_provider_model` — the title-derivation and pathway learn
        // passes further down need their own copies of whichever
        // provider/model actually handled this turn.
        let title_provider_id = last_provider_id.clone();
        let title_provider_model = last_provider_model.clone();
        let learn_provider_id = last_provider_id.clone();
        let learn_provider_model = last_provider_model.clone();

        // Schema-constrained final answer.
        //
        // Runs after the tool loop rather than inside it: the loop must stay
        // unconstrained so the model can call tools, and every dialect's
        // structured-output mechanism is mutually exclusive with ordinary tool
        // use to some degree. So the answer is re-asked for, once, with tools
        // withheld and the schema attached — one extra cheap call in exchange
        // for a guarantee instead of a scrape.
        //
        // Deliberately also runs after a step-limit exit: a specialist that ran
        // out of budget still owes its caller a report of what it did get, and
        // a truncated structured answer is far more useful to the parent than
        // prose it cannot parse. It does not run for a vanished client, where
        // there is nobody to answer and the next request would be wasted work.
        if response_spec.is_constrained() && !event_tx.is_closed() {
            if let Some(pid) = title_provider_id.clone() {
                let provider_sampling = self.router.sampling(&pid);
                let sampling = match preset.as_ref() {
                    Some(p) => crate::provider::sampling::merge(p, &provider_sampling),
                    None => provider_sampling,
                };
                let model = title_provider_model
                    .clone()
                    .unwrap_or_else(|| self.router.resolve_model(&pid, model_override));
                let context_length = self.window_in_our_tokens(pool, &pid, &model).await;
                self.finalize_structured(
                    session_id,
                    &mut messages,
                    &pid,
                    &model,
                    sampling,
                    delegate_effort.clone(),
                    context_length,
                    turn_app_id
                        .as_deref()
                        .unwrap_or(crate::provider::queue::DAEMON_LANE),
                    &response_spec,
                    report_reserve,
                    &cache_directive,
                    event_tx,
                )
                .await;
            }
        }

        // The turn's own calls are over: background work may use the server.
        drop(turn_guard);

        // Post-turn compaction check — ONCE per turn, fire-and-forget. This
        // used to be awaited inline on EVERY tool-loop iteration: O(steps ×
        // history) DB reads plus a full summarizer stall between tool steps,
        // against its own doc contract ("compaction fires fire-and-forget
        // after every turn"). The CAS compaction lock inside
        // `run_compaction` is the overlap guard if passes for the same
        // session ever race. The provider's own `context_length` (Settings →
        // Providers → Advanced) wins when set; fall back to the daemon-wide
        // `token_management.max_context_tokens` otherwise.
        //
        // Not for a delegate: its transcript is finished the moment this turn
        // ends — nobody sends it a second message — so compacting it is a
        // summarizer call on the same (often single-slot) host for a session
        // that will never be read past its report.
        let delegate = is_delegate(metadata);
        if let Some(pid) = last_provider_id.filter(|_| !delegate) {
            let model = last_provider_model.clone().unwrap_or_default();
            let context_length = self.window_in_our_tokens(pool, &pid, &model).await;
            self.spawn_compaction(
                pool,
                session_id,
                &pid,
                last_provider_model,
                context_length,
                false,
            );
        }

        // Name the chat, or give an automatic title its one second look
        // (`agent::title`). Fire-and-forget like the passes above: a slow or
        // failed title call must never hold up the turn's completion event.
        {
            let pool = pool.clone();
            let session_id = session_id.to_string();
            // Kept back from the move below so the spawned task can still be
            // registered against the session that owns it.
            let tracked_session = session_id.clone();
            let summarizer = self.summarizer.clone();
            let event_tx = event_tx.clone();
            let app_events = self.app_events.clone();
            let handle = tokio::spawn(async move {
                crate::agent::title::derive_and_set_title(
                    &pool,
                    &session_id,
                    &summarizer,
                    title_provider_id.as_deref(),
                    title_provider_model,
                    &event_tx,
                    app_events,
                    None,
                )
                .await;
            });
            self.track_background(&tracked_session, handle.abort_handle());
        }

        // Neither turn-end memory pass runs for a delegate, or for a session
        // with memory off (a cartridge stage). The pathway learn
        // pass extracts beliefs about *the user* from a dialogue the user never
        // took part in, and the harvest would ingest the delegate's working
        // documents a second time — the parent's own turn already brings in
        // anything worth keeping. Title derivation above still runs, so a
        // delegate's transcript stays findable.
        if memory_off(metadata) {
            return;
        }

        // Turn-end Adaptive Pathway pass (runs once per turn, fire-and-forget):
        // every `learn_every_n` exchanges, run the LLM extraction learn pass
        // over the session's unlearned tail. `extract_and_record` re-checks
        // the per-session learn lock, pause state, and its forward-only
        // watermark, so the redundant outer guards stay light. Doesn't block
        // the turn or perturb prompt caching.
        //
        // This used to also synthesize a belief directly from each
        // successful tool call ("User got positive result from {tool}:
        // {context}") -- removed. That's a fact about a *tool*, not the
        // user, which is exactly what the extraction prompt explicitly
        // instructs the LLM extractor never to record; hard-coding the same
        // violation on this separate path undermined it regardless of what
        // the prompt said, and surfaced tool-usage trivia in `[What I know
        // about you]` as if it were a personality trait.
        // Resolved per turn from the session's owning app, not held as one
        // daemon-wide handle: learning writes into that app's graph and no
        // other's.
        let learn_app = self.app_scope(session_id).await.0;
        let engine = match &learn_app {
            Some(app_id) => self.plugins.pathway_for(app_id).await,
            None => None,
        };
        // An app that moved pathway learning into its overnight window keeps
        // the bookkeeping below (the exchange counter) but skips the learn
        // pass; the overnight sweep learns past the session's watermark.
        let defer_learning = match (&learn_app, self.plugins.overnight()) {
            (Some(app_id), Some(hub)) => hub.defers_pathway(app_id).await,
            _ => false,
        };
        // `learn_every_n` is a user-editable u32 (`PathwayConfig::learn_every_n`).
        // A 0 (or negative-after-cast) value would make `%` below divide by
        // zero — a guaranteed panic inside this spawned task on the very
        // first turn — and what the cadence was *meant* to mean ("never
        // learn") is at any rate not "learn on every turn". Clamp to the
        // default cadence.
        let learn_every_n = self.pathway_cfg.learn_every_n.max(1);
        let host_pool = pool.clone();
        // This session's own provider, never another app's: see
        // `SessionSummarizer`.
        let chat = super::summarizer_chain::SessionSummarizer {
            chain: self.summarizer.clone(),
            provider_id: learn_provider_id,
            model: learn_provider_model,
            learning: learn_app.clone().map(|a| (pool.clone(), a)),
        };
        let learn_session_id = session_id.to_string();
        let fired_signals = std::mem::take(&mut self.pathway_fired_signals);
        let turn_reply_text = if fired_signals.is_empty() {
            String::new()
        } else {
            turn_answer_and_lookups(&messages).0
        };
        // Kept back from the move below so the spawned task can still be
        // registered against the session that owns it.
        let learn_session_id_for_tracking = learn_session_id.clone();
        let handle = tokio::spawn(async move {
            let Some(engine) = engine else { return };
            if engine.is_paused(&learn_session_id).await.unwrap_or(false) {
                return;
            }
            for signal in &fired_signals {
                let engaged = detect_signal_engagement(signal, &turn_reply_text);
                engine
                    .record_signal_engagement(&learn_session_id, signal.kind, engaged)
                    .await;
            }
            // Bump `pathway.db`'s own per-session exchange counter --
            // `PathwayEngine::recall`'s `[Where I'm unsure]` cadence gate
            // reads this same `conversation_state.exchange_count` field
            // (`unsure_due`, every 12 exchanges), and nothing anywhere else
            // in the daemon incremented it: that section could never
            // actually fire. Reusing the returned count for the learn
            // cadence below also replaces what used to be a separate
            // `COUNT(*) FROM messages` query issued every single turn
            // (against the host db, not even the pathway one) purely to
            // recompute a number `pathway.db` already tracks incrementally.
            // On a DB error, skip this turn's learn pass entirely rather than
            // falling back to 0 — `0 % N == 0` would otherwise make the
            // cadence gate "learn on every turn", and the bump's failure is
            // in no way a signal to alter cadence.
            // Turn-end bookkeeping recall deliberately leaves to here (it is
            // read-only so the same turn always renders the same block):
            // advance this chat's `[Check yourself]` streak.
            engine.record_turn_end(&learn_session_id).await;
            let exchange_count = match engine.db.bump_exchange(&learn_session_id).await {
                Ok(n) => n,
                Err(e) => {
                    // Logged: this is the first write of every learn pass, so
                    // a database that refuses writes stops all learning here,
                    // and silence is how that went unnoticed for weeks.
                    tracing::warn!(
                        "pathway turn-end learn skipped for {learn_session_id}: could not record the exchange: {e}"
                    );
                    return;
                }
            };
            // The MAX(rowid) guard below is redundant with
            // `extract_and_record`'s watermark, so we skip re-deriving it here.
            if !defer_learning && exchange_count % learn_every_n as i64 == 0 {
                let max_rowid: i64 =
                    sqlx::query_scalar("SELECT MAX(rowid) FROM messages WHERE session_id = ?")
                        .bind(&learn_session_id)
                        .fetch_one(&host_pool)
                        .await
                        .unwrap_or(0);
                if max_rowid > 0 {
                    // Logged rather than discarded: a silently failing learn
                    // pass is how pathway went weeks without committing.
                    if let Err(e) = adaptive_pathway::learn::extract_and_record(
                        &engine,
                        &host_pool,
                        &chat,
                        adaptive_pathway::learn::LearnRequest {
                            session_id: &learn_session_id,
                            through_rowid: max_rowid,
                            given_chunk: None,
                        },
                        adaptive_pathway::learn::LearnTrigger::TurnEnd,
                    )
                    .await
                    {
                        tracing::warn!("pathway turn-end learn failed for {learn_session_id}: {e}");
                    }
                }
            }
        });
        self.track_background(&learn_session_id_for_tracking, handle.abort_handle());

        // Turn-end memorabilia harvest (fire-and-forget): ingest the
        // *documents* this turn brought in — pasted text, attached files, and
        // successfully scraped pages — each as its own evidence source. The
        // dialogue itself is no longer ingested (user and model are both
        // frequently wrong, so message pairs are weak evidence). The harvester
        // scopes itself to this turn's rows and is idempotent (memorabilia
        // dedups by document hash), so there is no cadence gate — documents are
        // discrete events, ingested the turn they appear.
        let mem_engine = match self.app_scope(session_id).await.0 {
            Some(app_id) => self.memorabilia.memorabilia_for(&app_id).await,
            None => None,
        };
        let mem_pool = pool.clone();
        let mem_session_id = session_id.to_string();
        let holds_google = self.holds_google(session_id);
        // Which shown items the model used this turn: looked up by id, cited,
        // or carried into the answer (`Engine::used_items`).
        let mem_use = self.memorabilia_shown.take().map(|(event, shown)| {
            let (answer, looked_up) = turn_answer_and_lookups(&messages);
            (event, shown, answer, looked_up)
        });
        // Not registered with `track_background`: ingest only chunks and
        // embeds locally, and an aborted one lost the turn's pages outright.
        // Extraction, which does use a model, runs in the memorabilia host's
        // sweep instead.
        tokio::spawn(async move {
            let Some(engine) = mem_engine else {
                return;
            };
            // Unified incognito: skip a paused session entirely (matches the
            // recall hook and adaptive-pathway's learn gate).
            if engine.is_paused(&mem_session_id).await.unwrap_or(false) {
                return;
            }
            if let Some((event, shown, answer, looked_up)) = mem_use {
                let used = engine.used_items(&shown, &answer, &looked_up).await;
                if !used.is_empty() {
                    engine.record_use(&event, &used).await;
                }
            }
            crate::agent::memorabilia_harvest::harvest_turn(
                &engine,
                &mem_pool,
                &mem_session_id,
                // What was searched for, or which page was opened, may say
                // what an email did.
                !holds_google,
            )
            .await;
        });
    }

    /// Adaptive Pathway turn-start hook: in-process recall against the
    /// `PathwayEngine`. Replaces the old MCP-based `decide` call. Delegates
    /// to `PathwayEngine::recall`, which selects ≤6 beliefs via DPP grounded
    /// in the current user query (capped at `MAX_CANDIDATES` so cost stays
    /// bounded as the store grows), filters suppressed beliefs, routes by
    /// inferred domain, and renders the full `[Working assumptions about you]` +
    /// `[Worth testing this turn]` + `[Where I'm unsure]` + `[Check
    /// yourself]` block within the token budget. Wrapped in the same
    /// timeout budget the embed step alone used to get — now bounding the
    /// whole call (embed + several small DB reads), since a cold/down
    /// Ollama or a slow query must degrade to `None` (zero prompt delta)
    /// rather than stall the turn. Returns `None` when the engine is
    /// absent, paused, has nothing to say, or the budget is exceeded.
    /// Decide the pathway-recall path for this turn and produce its
    /// rendered text as `(ap_hints, thought_seed)` — **at most one is ever
    /// `Some`**. Picks `recall_thought_seed` (a trailing assistant `<think>`
    /// prefill — see `context::builder::build_messages`'s `thought_seed`
    /// param) only when both hold: the resolved provider has confirmed it
    /// honors a trailing assistant-role prefill
    /// (`Provider::supports_assistant_prefill` — protocol-native for
    /// Anthropic, an explicit user opt-in for everything else, never
    /// assumed), and the resolved model's name matches the reasoning-model
    /// heuristic (`reasoning_models::supports_reasoning` — seeding a
    /// `<think>` block into a model with no real thinking phase would leak
    /// the seed's raw framing into the visible answer). Otherwise falls back
    /// to today's `recall` → `ap_hints` system-block path. Both `None` on a
    /// disabled engine, timeout, or no match — zero prompt delta either way.
    async fn pathway_recall(
        &self,
        session_id: &str,
        user_message: &str,
        provider_id: &str,
        model: &str,
    ) -> PathwayRecallInfo {
        let engine_owned = match self.app_scope(session_id).await.0 {
            Some(app_id) => self.plugins.pathway_for(&app_id).await,
            None => None,
        };
        let Some(engine) = engine_owned.as_ref() else {
            return PathwayRecallInfo::disabled();
        };
        if engine.is_paused(session_id).await.unwrap_or(false) {
            return PathwayRecallInfo::empty("paused");
        }
        let seed_eligible = self.router.supports_assistant_prefill(provider_id)
            && reasoning_models::supports_reasoning(model);
        // The chat's previous user message drives recall's trajectory
        // extrapolation (the engine keeps no in-memory history, so recall is
        // a function of what is stored). The current message is not saved
        // yet, so the latest stored user message is the previous one.
        let previous = self.previous_user_message(session_id).await;
        match recall_within_budget(
            "pathway",
            session_id,
            engine.recall_turn(session_id, user_message, previous.as_deref(), seed_eligible),
        )
        .await
        {
            BudgetOutcome::TimedOut => PathwayRecallInfo::empty("timed_out"),
            BudgetOutcome::Done(None) => PathwayRecallInfo::empty("empty"),
            BudgetOutcome::Done(Some(turn)) => {
                let challenge = turn.challenge;
                let signals = turn.signals;
                let text = turn.text;
                if seed_eligible {
                    PathwayRecallInfo {
                        ap_hints: None,
                        thought_seed: Some(text),
                        challenge,
                        signals,
                        status: "seeded",
                    }
                } else {
                    PathwayRecallInfo {
                        ap_hints: Some(text),
                        thought_seed: None,
                        challenge,
                        signals,
                        status: "injected",
                    }
                }
            }
        }
    }

    /// The latest stored user message of `session_id`, as text: during turn
    /// start, before the new message is saved, that is the previous one.
    async fn previous_user_message(&self, session_id: &str) -> Option<String> {
        // Both recalls ask, at the same moment; one read serves them (a loop
        // serves one session's turn).
        self.previous_user_cache
            .get_or_init(|| self.read_previous_user_message(session_id))
            .await
            .clone()
    }

    async fn read_previous_user_message(&self, session_id: &str) -> Option<String> {
        let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT content, content_format FROM messages              WHERE session_id = ? AND role = 'user' ORDER BY rowid DESC LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(self.context.pool())
        .await
        .ok()
        .flatten();
        let (content, format) = row?;
        let text = crate::agent::compaction::stored_content_as_text(content.as_deref()?, format.as_deref());
        let tag = crate::agent::user_text::tag_for_session(self.context.pool(), session_id).await;
        let own_words = match &tag {
            Some(tag) => crate::agent::user_text::own_words(&text, tag),
            None => &text,
        };
        let cleaned = crate::agent::memorabilia_harvest::strip_turn_attachments(own_words);
        (!cleaned.trim().is_empty()).then_some(cleaned)
    }

    /// Memorabilia turn-start hook: a compact summary + index of relevant
    /// factual memory, injected as a tail `system` block (merged with
    /// `ap_hints`) before the new user message. The model pulls any item in
    /// full on demand through the `memorabilia_read_item` MCP tool. `None`
    /// (zero prompt delta) when memorabilia is off for the app, times out, or
    /// has nothing relevant — byte-identical to no-memory behavior.
    async fn memorabilia_recall(
        &self,
        session_id: &str,
        user_message: &str,
    ) -> MemorabiliaRecallInfo {
        let engine_owned = match self.app_scope(session_id).await.0 {
            Some(app_id) => self.memorabilia.memorabilia_for(&app_id).await,
            None => None,
        };
        let Some(engine) = engine_owned.as_ref() else {
            return MemorabiliaRecallInfo::disabled();
        };
        // Unified incognito: the chat-header "pause memory" control pauses
        // both engines. A paused session injects nothing (zero prompt delta).
        if engine.is_paused(session_id).await.unwrap_or(false) {
            return MemorabiliaRecallInfo {
                recalled: None,
                status: "paused",
            };
        }
        // The previous user message steers a follow-up's query (4.6).
        let previous = self.previous_user_message(session_id).await;
        // Recall keys on what the message is about, not what it asks for.
        // A message about nothing in particular ("summarize the attached")
        // borrows the previous message's topic, else recalls nothing.
        let previous_topic = previous
            .as_deref()
            .and_then(crate::agent::memorabilia_harvest::topic_query);
        let Some(topic) = crate::agent::memorabilia_harvest::topic_query(user_message)
            .or_else(|| previous_topic.clone())
        else {
            return MemorabiliaRecallInfo {
                recalled: None,
                status: "empty",
            };
        };
        // Items this chat was already shown stay in the conversation where
        // they were added; showing them again only repeats them.
        let shown = self.memorabilia_items_shown_in_chat(session_id).await;
        match recall_within_budget(
            "memorabilia",
            session_id,
            engine.recall_turn_excluding(&topic, previous_topic.as_deref(), &shown),
        )
        .await
        {
            BudgetOutcome::TimedOut => MemorabiliaRecallInfo {
                recalled: None,
                status: "timed_out",
            },
            BudgetOutcome::Done(None) => MemorabiliaRecallInfo {
                recalled: None,
                status: "empty",
            },
            BudgetOutcome::Done(Some(recalled)) => MemorabiliaRecallInfo {
                recalled: Some(recalled),
                status: "injected",
            },
        }
    }

    /// The Memorabilia item ids (`[p_…]`) in this chat's stored memory
    /// blocks: what it has already been shown. Best-effort; empty on error.
    async fn memorabilia_items_shown_in_chat(
        &self,
        session_id: &str,
    ) -> std::collections::HashSet<String> {
        let blocks: Vec<String> = sqlx::query_scalar(
            "SELECT memory_block FROM messages WHERE session_id = ? AND memory_block IS NOT NULL",
        )
        .bind(session_id)
        .fetch_all(self.context.pool())
        .await
        .unwrap_or_default();
        blocks.iter().flat_map(|b| memorabilia_item_ids(b)).collect()
    }

    /// A documented counter-view to `stance` from this app's Memorabilia, as
    /// `(block_section, item_id)`, or `None` when it holds none (the model
    /// then gives the other side from its own knowledge, as `[Worth challenging]` asks).
    async fn memorabilia_counterpoint(
        &self,
        session_id: &str,
        stance: &str,
        budget: Duration,
    ) -> Option<(String, String)> {
        let engine_owned = match self.app_scope(session_id).await.0 {
            Some(app_id) => self.memorabilia.memorabilia_for(&app_id).await,
            None => None,
        };
        let engine = engine_owned.as_ref()?;
        if engine.is_paused(session_id).await.unwrap_or(false) {
            return None;
        }
        let view = tokio::time::timeout(budget, engine.counterpoint(stance))
        .await
        .ok()
        .flatten()?;
        Some((
            format!(
                "[A documented counter-view]\nOn \"{stance}\", something the user read says otherwise: [{}] {} ({}).",
                view.item_id, view.claim, view.citation
            ),
            view.item_id,
        ))
    }
}

/// The Memorabilia item ids (`[p_<24 hex>]`) a rendered memory block names.
fn memorabilia_item_ids(block: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = block;
    while let Some(i) = rest.find("[p_") {
        let tail = &rest[i + 1..];
        let id: String = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if tail[id.len()..].starts_with(']') && id.len() == 26 {
            out.push(id.clone());
        }
        rest = &tail[id.len().max(1)..];
    }
    out
}

/// The reinforcement event id for a counterpoint shown on a turn with no
/// memorabilia recall: stable for one chat and message (the outbox dedupes on
/// it), never colliding with a recall's own event id.
fn counterpoint_event_id(session_id: &str, user_message: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{session_id}\u{0}{user_message}").as_bytes());
    let hex: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!("counterpoint-{hex}")
}

/// Content words of `text` (lowercase, four letters or more, not a common
/// function word), for the engagement check.
fn content_words(text: &str) -> std::collections::HashSet<String> {
    const COMMON: &[&str] = &[
        "that", "this", "with", "from", "they", "their", "them", "have", "what", "when", "which",
        "would", "could", "should", "about", "into", "than", "then", "also", "more", "most", "some",
        "user", "they're", "there", "where", "been", "being", "will", "your", "just", "very", "over",
        "like", "prefers", "prefer", "usually", "thinks",
    ];
    text.split(|c: char| !c.is_alphanumeric() && c != '\'')
        .map(|w| w.trim_matches('\'').to_lowercase())
        .filter(|w| w.chars().count() >= 4 && !COMMON.contains(&w.as_str()))
        .collect()
}

/// Approximate check of whether the reply engaged with a fired directive,
/// for the uptake telemetry in Settings (`signal_feedback`). Two things must
/// both hold: the reply uses the directive's kind of move (a counter-case, a
/// tension named, an alternative offered), and it is about the same thing,
/// sharing at least two content words with what the directive is about. A
/// stray "however" or question mark no longer counts.
fn detect_signal_engagement(
    signal: &adaptive_pathway::engine::FiredSignal,
    reply: &str,
) -> bool {
    let lower = reply.to_lowercase();
    if lower.trim().is_empty() {
        return false;
    }
    let cues: &[&str] = match signal.kind {
        "challenge" => &[
            "counter-argument",
            "counterargument",
            "counterpoint",
            "the case against",
            "argument against",
            "on the other hand",
            "the other side",
            "push back",
            "caveat",
            "alternatively",
            "an alternative",
            "a different approach",
        ],
        "tension" => &[
            "tension",
            "on one hand",
            "pull in different",
            "conflict",
            "which of these",
            "which holds",
            "trade-off",
            "tradeoff",
        ],
        "worth_testing" => &[
            "is that still",
            "do you still",
            "are you still",
            "is that right",
            "correct me",
            "i'm assuming",
            "i am assuming",
            "check whether",
        ],
        "fresh_angle" => &[
            "another angle",
            "different angle",
            "reframe",
            "analogy",
            "premise",
            "from another perspective",
            "different lens",
            "step back",
            "alternatively",
        ],
        _ => return false,
    };
    if !cues.iter().any(|c| lower.contains(c)) {
        return false;
    }
    let about = content_words(&signal.about);
    if about.is_empty() {
        return true;
    }
    let said = content_words(reply);
    about.intersection(&said).count() >= 2.min(about.len())
}

impl AgentLoop {

    /// Pre-flight memory recall hook, mirroring `pathway_recall`'s
    /// cache-aware tail-injection shape. Runs `agent::memory::preflight_recall`
    /// and records the daemon-wide counters (`total`/`injected`) for the
    /// settings readout. Any failure, disabled recall, or miss returns `None`
    /// (zero prompt delta).
    async fn preflight_recall(
        &self,
        session_id: &str,
        user_message: &str,
        compacted_through: i64,
    ) -> Option<String> {
        let pool = self.context.pool().clone();
        let injected = match preflight_recall(
            &pool,
            session_id,
            user_message,
            compacted_through,
            &self.memory_cfg,
        )
        .await
        {
            Ok(Some(block)) => Some(block),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!("memory preflight failed for {session_id}: {e}");
                None
            }
        };
        self.preflight.record(
            self.memory_cfg.preflight_enabled && compacted_through > 0,
            injected.is_some(),
        );
        injected
    }

    async fn process_stream(
        &self,
        mut stream: Pin<Box<dyn Stream<Item = Delta> + Send>>,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
    ) -> Result<
        (
            String,
            Vec<ToolCall>,
            Option<String>,
            Option<Value>,
            TimingResult,
        ),
        ProviderError,
    > {
        // One growing buffer rather than one heap `String` per streamed
        // delta: the vec was only ever `join("")`d, so the per-token
        // allocations bought nothing and were held for the whole call.
        let mut content_buf = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut finish_reason: Option<String> = None;
        let mut usage: Option<Value> = None;
        let mut timing = TimingResult::default();

        let start = Instant::now();
        let mut first_token = true;
        let mut token_count = 0;
        // Deltas that carried output of any kind (content, reasoning, a tool
        // call) — `finalize_rate` needs at least two to have a decode window.
        let mut output_deltas = 0u32;
        let mut content_chars = 0usize;
        // Buffered and tokenized once at end of stream rather than per delta:
        // `count_text_tokens` runs a real BPE encode, and doing that on every
        // fragment of a long think would cost more than the think.
        let mut reasoning_buf = String::new();
        let mut reasoning_blocks: Vec<Value> = Vec::new();

        while let Some(mut delta) = stream.next().await {
            // A mid-stream provider failure (connection drop, idle timeout,
            // or an SSE `error` event) arrives as a Delta with
            // `error_type == "request"` (see `openai_compat.rs`/`anthropic.rs`
            // transient-error emission). It used to fall through as an empty
            // `finish_reason: "error"` delta, and the turn then treated a
            // non-`stop` finish as "another step" — re-calling the same
            // provider with no backoff, no failover, and no shared retry
            // budget, up to `max_steps` times per turn. Surface it as a
            // `ProviderError` instead so the caller's retry/failover block
            // handles it exactly like any other transient failure.
            if delta.error_type.as_deref() == Some("request") {
                return Err(ProviderError::Request {
                    user_message:
                        "Provider stream failed mid-response (connection dropped or idle timeout)"
                            .to_string(),
                    raw_message: format!(
                        "finish_reason={:?} error_type={:?}",
                        delta.finish_reason, delta.error_type
                    ),
                    http_status: 0,
                });
            }

            if first_token {
                timing.ttfb_ms = start.elapsed().as_secs_f64() * 1000.0;
                timing.ttft_ms = start.elapsed().as_secs_f64() * 1000.0;
                first_token = false;
            }

            if delta.content.as_deref().is_some_and(|c| !c.is_empty())
                || delta.reasoning.as_deref().is_some_and(|r| !r.is_empty())
                || delta.tool_calls.as_ref().is_some_and(|t| !t.is_empty())
            {
                output_deltas += 1;
            }

            if let Some(content) = delta.content.take() {
                if !content.is_empty() {
                    // Count characters, not bytes: the backstop threshold
                    // (`MAX_TURN_CONTENT_CHARS`) is documented in characters,
                    // and `content.len()` (byte count) inflated multi-byte
                    // UTF-8 ~3x, so a legitimate long CJK/emoji reply could
                    // be cut off early.
                    content_chars += content.chars().count();
                    content_buf.push_str(&content);
                    token_count += 1;
                    // One clone per delta, not two: the accumulator now grows a
                    // single buffer (it was a `Vec<String>` that only ever got
                    // `join("")`d, i.e. one small heap allocation per token held
                    // for the whole call), so `content` itself can move into the
                    // event.
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::LlmDelta,
                        content: Some(content),
                        ..Default::default()
                    });
                }
            }

            if let Some(blocks) = delta.reasoning_blocks.take() {
                reasoning_blocks.extend(blocks);
            }

            if let Some(reasoning) = delta.reasoning.take() {
                if !reasoning.is_empty() {
                    // Reasoning counts toward the same ceiling as content —
                    // a thinking-loop stream is exactly the unbounded-output
                    // case `MAX_TURN_CONTENT_CHARS` exists to catch, and
                    // hosted providers get no max_tokens floor.
                    content_chars += reasoning.chars().count();
                    reasoning_buf.push_str(&reasoning);
                    // ...and toward the same delta count. This is only the
                    // fallback for a provider that reports no usage at all,
                    // but leaving thinking out of it meant a reasoning model
                    // on such a provider had most of its generated output
                    // missing from the measured rate.
                    token_count += 1;
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ReasoningDelta,
                        content: Some(reasoning),
                        ..Default::default()
                    });
                }
            }

            // Backstop against a genuinely unbounded reply — see
            // `MAX_TURN_CONTENT_CHARS`'s doc comment. Dropping `stream`
            // (falling out of this loop without polling it again) cancels
            // the underlying request; the caller treats this exactly like
            // any other fatal stream error.
            if exceeds_content_ceiling(content_chars) {
                finish_reason = Some("content_ceiling_exceeded".to_string());
                break;
            }

            if let Some(ref tcs) = delta.tool_calls {
                for tc in tcs {
                    let mut tc = tc.clone();
                    if self.gate.is_some() {
                        tool_gate::unwrap_call(&mut tc.function);
                    }
                    tool_calls.push(tc);
                }
            }

            if let Some(ref fr) = delta.finish_reason {
                finish_reason = Some(fr.clone());
            }

            if let Some(ref u) = delta.usage {
                // Merge rather than replace: Anthropic splits usage across two
                // events (input/cache tokens on `message_start`, the final
                // `output_tokens` on `message_delta`) — replacing wholesale
                // on each usage-bearing Delta silently dropped whichever
                // fields arrived first the moment the second one showed up.
                let obj = usage.get_or_insert_with(|| Value::Object(serde_json::Map::new()));
                if let Some(map) = obj.as_object_mut() {
                    for (k, v) in u {
                        map.insert(k.clone(), json!(v));
                    }
                }
            }
        }

        timing.generation_ms = start.elapsed().as_secs_f64() * 1000.0;
        // Prefer the provider's own reported output-token count — `token_count`
        // is actually a count of non-empty SSE deltas, not tokens (a single
        // delta can be a sub-token fragment or bundle several tokens depending
        // on the provider's streaming granularity), and was misleadingly
        // reported as `total_tokens` in LlmTiming/the timings table. Only fall
        // back to the delta count when the provider genuinely didn't report
        // usage.
        timing.total_tokens = usage
            .as_ref()
            .and_then(output_tokens_including_reasoning)
            .unwrap_or(token_count);
        // The provider's own count when it reports one — it knows what it
        // charged for. Otherwise the tokenizer over what we actually received,
        // which under-counts for CJK and some code. Erring low is deliberate:
        // a budget that trips late costs some tokens, while one that trips
        // early cuts off a legitimately hard question.
        timing.reasoning_tokens = usage
            .as_ref()
            .and_then(|u| u.get("reasoning_tokens"))
            .and_then(|v| v.as_i64())
            .map(|v| v as i32)
            .unwrap_or_else(|| tokens::count_text_tokens(&reasoning_buf));
        timing.reasoning_text = reasoning_buf;
        timing.reasoning_blocks = (!reasoning_blocks.is_empty()).then_some(reasoning_blocks);
        timing.finalize_rate(output_deltas);

        Ok((content_buf, tool_calls, finish_reason, usage, timing))
    }

    /// Run every tool call in `tool_calls` concurrently (bounded by
    /// `max_concurrent_tool_calls`), preserving call order in the returned
    /// `Vec<String>` regardless of completion order (mirrors Python's
    /// `asyncio.gather`, which is also order-preserving).
    /// Whether this session has specialist tickets it has not collected.
    fn has_outstanding_specialists(&self, session_id: &str) -> bool {
        self.mcp
            .orchestrator()
            .is_some_and(|o| !o.uncollected(session_id).is_empty())
    }

    /// Collect every outstanding specialist report on the model's behalf.
    ///
    /// Blocking: waits until every outstanding ticket has reported. Used at the
    /// points a turn may not pass with a report unread — the model answering,
    /// the wrap-up reply, the step ceiling.
    ///
    /// Returns false, having touched nothing, when there was nothing to
    /// collect; and false, having recorded the failure, when the collection
    /// itself errored. A failed collection deliberately does not count as one:
    /// a `true` costs the caller a step and makes the model write its answer
    /// again, which is not worth paying for a result carrying no reports.
    async fn collect_outstanding_specialists(
        &self,
        session_id: &str,
        content: &str,
        note: &str,
        messages: &mut Vec<Value>,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
    ) -> bool {
        let Some(orchestrator) = self.mcp.orchestrator() else {
            return false;
        };
        if orchestrator.uncollected(session_id).is_empty() {
            return false;
        }

        let args = json!({"wait": "all", "auto": true});
        let call = Self::auto_await_call(&args);
        // The assistant message and the start frame go out *before* the wait:
        // the transcript is then already in its final shape, and the user
        // watches a live "collecting" card instead of a silent gap.
        messages.push(build_assistant_message(
            content,
            std::slice::from_ref(&call),
        ));
        Self::emit_auto_await_start(session_id, &call, &args, event_tx);

        let started = Instant::now();
        let collected = orchestrator
            .collect(
                session_id,
                None,
                crate::agent::orchestrator::TicketWait::All,
            )
            .await;
        let ok = collected.is_ok();
        let result = Self::auto_await_result(collected, note);
        Self::emit_auto_await_finish(session_id, &call, &result, started, event_tx);
        messages.push(json!({
            "role": "tool",
            "content": result,
            "tool_call_id": call.id,
        }));
        if let Err(e) = self.context.save_messages(session_id, messages).await {
            tracing::warn!("failed to save messages for session {session_id}: {e}");
        }
        ok
    }

    /// Hand over any specialist report that has finished, without waiting for
    /// the ones that have not.
    ///
    /// This is what makes delegation collaborative rather than a batch job: a
    /// report reaches the model on its very next thought, so it can act on the
    /// first answer while the rest are still running. Called once per step,
    /// after that step's tool results have been appended — the only point in
    /// the iteration where the transcript is in a complete assistant/tool
    /// state, and naturally the point where a long sibling tool call has given
    /// a delegate time to finish.
    ///
    /// Non-blocking by construction (`TicketWait::None`) and silent when
    /// nothing is ready: with tickets outstanding but none finished this
    /// returns having touched neither `messages` nor the event stream, which is
    /// what keeps it from appending an empty pair on every step of a long turn.
    /// Returns whether it handed anything over.
    async fn drain_ready_specialists(
        &self,
        session_id: &str,
        messages: &mut Vec<Value>,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
    ) -> bool {
        let Some(orchestrator) = self.mcp.orchestrator() else {
            return false;
        };
        if orchestrator.uncollected(session_id).is_empty() {
            return false;
        }
        let started = Instant::now();
        let Ok(collected) = orchestrator
            .collect(
                session_id,
                None,
                crate::agent::orchestrator::TicketWait::None,
            )
            .await
        else {
            // `ids: None` cannot error today; were that to change, a failed
            // poll is not worth a message — the blocking collection at the end
            // of the turn is the backstop that must not be skipped.
            return false;
        };
        if collected.reports.is_empty() {
            return false;
        }

        let args = json!({"wait": "none", "auto": true});
        let call = Self::auto_await_call(&args);
        // Start and finish go out together: the collection has already
        // happened and took no measurable time, so a separate "collecting"
        // phase would be a card that flickers rather than one that informs.
        Self::emit_auto_await_start(session_id, &call, &args, event_tx);
        let result = Self::auto_await_result(Ok(collected), SPECIALIST_REPORT_ARRIVED);
        Self::emit_auto_await_finish(session_id, &call, &result, started, event_tx);
        // No content on the assistant message: the model's text for this step
        // was already appended with its own tool calls, and repeating it here
        // would show the user the same paragraph twice.
        messages.push(build_assistant_message("", std::slice::from_ref(&call)));
        messages.push(json!({
            "role": "tool",
            "content": result,
            "tool_call_id": call.id,
        }));
        if let Err(e) = self.context.save_messages(session_id, messages).await {
            tracing::warn!("failed to save messages for session {session_id}: {e}");
        }
        true
    }

    /// The synthetic `await_specialists` call both collections are recorded as.
    ///
    /// Recorded as though the model had made the call itself — an assistant
    /// message carrying one call, then that call's result — rather than as an
    /// injected message: the pair is the one shape every chat template already
    /// accepts, and it keeps the answer text and the reports on the same turn.
    /// Dispatched straight to the orchestrator rather than through the MCP
    /// server, because the tickets are the orchestrator's own and a collection
    /// the daemon *requires* must not depend on a tool server being connected
    /// or on its call timeout. `"auto": true` in the arguments is how a client
    /// tells these apart from an `await_specialists` the model chose to make
    /// (Kitty renders the two differently).
    fn auto_await_call(args: &Value) -> ToolCall {
        ToolCall {
            id: format!("auto-await-{}", uuid::Uuid::new_v4()),
            r#type: "function".into(),
            function: json!({
                "name": crate::specialists::server::AWAIT_TOOL,
                "arguments": args,
            }),
        }
    }

    fn auto_await_result(
        collected: Result<crate::agent::orchestrator::Collected, String>,
        note: &str,
    ) -> String {
        match collected {
            Ok(collected) => {
                let mut v = collected.to_json();
                v["note"] = json!(note);
                v.to_string()
            }
            Err(why) => json!({"ok": false, "error": why}).to_string(),
        }
    }

    fn emit_auto_await_start(
        session_id: &str,
        call: &ToolCall,
        args: &Value,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
    ) {
        let _ = event_tx.send(SSEEvent {
            event_type: SSEEventType::ToolStart,
            tool_name: Some(crate::specialists::server::AWAIT_TOOL.to_string()),
            tool_call_id: Some(call.id.clone()),
            tool_args: Some(args.clone()),
            session_id: Some(session_id.to_string()),
            ..Default::default()
        });
    }

    fn emit_auto_await_finish(
        session_id: &str,
        call: &ToolCall,
        result: &str,
        started: Instant,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
    ) {
        let _ = event_tx.send(SSEEvent {
            event_type: SSEEventType::ToolFinish,
            tool_name: Some(crate::specialists::server::AWAIT_TOOL.to_string()),
            tool_call_id: Some(call.id.clone()),
            tool_result: Some(result.to_string()),
            duration_ms: Some(started.elapsed().as_millis() as i64),
            session_id: Some(session_id.to_string()),
            ..Default::default()
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_tools(
        &self,
        session_id: &str,
        tool_calls: &[ToolCall],
        allowed_dirs: &[String],
        session_cwd: Option<&str>,
        // Pre-resolved cut-off notes aligned with `tool_calls` (see `cut_off`).
        cut_off_notes: &[Option<String>],
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
        image_sink: &dashmap::DashMap<String, Vec<crate::models::mcp::ToolResultImage>>,
    ) -> Vec<String> {
        let semaphore = Arc::new(Semaphore::new(self.max_concurrent_tool_calls.max(1)));

        let futures = tool_calls.iter().enumerate().map(|(idx, tc)| {
            // `filter(non-empty)` as well as `unwrap_or`: the key is always
            // present in a streamed call, so an empty name read as `""` rather
            // than falling through to "unknown" — which made the failure
            // invisible to every log filter looking for the latter.
            let tool_name = tc
                .function
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or("unknown")
                .to_string();
            let mut tool_args = tc.function.get("arguments").cloned().unwrap_or(json!({}));
            let is_dry_run = tool_args
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let kept_note = if is_dry_run {
                None
            } else {
                cut_off_notes.get(idx).and_then(|n| n.clone())
            };
            // Before containment and HITL, so both judge the path the tool
            // will really open rather than a bare "." the tool process would
            // resolve against its own (wrong) working directory.
            if let Some(cwd) = session_cwd {
                if crate::agent::sandbox::qualify_relative_path_args(
                    &tool_name,
                    &mut tool_args,
                    cwd,
                ) {
                    tracing::debug!(
                        session_id,
                        tool_name,
                        cwd,
                        "qualified a relative tool path against the session working directory"
                    );
                }
            }
            let semaphore = semaphore.clone();
            let call = self.execute_one_tool_call(
                session_id,
                // The model's own id for this call, so a client can pair this
                // card's finish with its start even though the whole step runs
                // concurrently below.
                tc.id.clone(),
                tool_name,
                tool_args,
                allowed_dirs,
                semaphore,
                event_tx,
                image_sink,
            );
            async move {
                let result = call.await;
                match kept_note {
                    // Only once the kept part was really written.
                    Some(note)
                        if result.contains("\"status\": \"success\"")
                            || result.contains("\"status\":\"success\"") =>
                    {
                        format!("{result}\n\n{note}")
                    }
                    _ => result,
                }
            }
        });

        futures::future::join_all(futures).await
    }

    /// Note that call `id` failed. Returns `true`, the event's `is_error`.
    fn mark_failed(&self, id: &str) -> bool {
        self.failed_call_ids.insert(id.to_string());
        true
    }

    /// Whether call `id` failed, forgetting it: some local servers use the
    /// same call ids again on the next step.
    fn take_failed(&self, id: &str) -> bool {
        self.failed_call_ids.remove(id).is_some()
    }

    /// Put one pending call to the user and wait: their decision and message,
    /// or `None` when nobody answered within the time also returned.
    #[allow(clippy::too_many_arguments)]
    async fn ask_person(
        &self,
        session_id: &str,
        caller_app: &str,
        tool_name: &str,
        tool_args: &Value,
        action_id: &str,
        pause: Pause,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
    ) -> (Option<(String, Option<String>)>, Duration) {
        let Pause {
            reason,
            escalated,
            access,
            card,
        } = pause;
        // Register the Notify *before* emitting HitlPause — Kitty's own
        // frontend races to auto-decide/approve the instant it sees this
        // event (see `stream.rs`'s `hitl_pause` handler), so if the
        // `/approve` call's `resolve_approval` ran before this entry
        // existed, its `notify_one()` would be lost (no entry to find),
        // and the fresh `Notify` inserted afterward would then wait
        // forever with nothing left to wake it.
        let notify = self
            .hitl_notifies
            .entry(action_id.to_string())
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone();

        let pause = SSEEvent {
            event_type: SSEEventType::HitlPause,
            tool_name: Some(tool_name.to_string()),
            tool_args: Some(tool_args.clone()),
            session_id: Some(session_id.to_string()),
            action_id: Some(action_id.to_string()),
            content: reason.clone(),
            reason,
            escalated,
            access,
            card,
            ..Default::default()
        };
        if let Some(hub) = &self.app_events {
            hub.publish(caller_app, pause.clone());
        }
        let _ = event_tx.send(pause);

        // Bounded wait, not an unconditional one: nothing guarantees a
        // live approver is watching this session (recipe/scheduled runs
        // call `run_turn_and_wait` with the SSE receiver discarded, so
        // `HitlPause` above has no listener that could ever call
        // `/approve`) — an unconditional `.await` here deadlocked those
        // runs permanently, with no way to cancel a `run_turn_and_wait`
        // call even from `shutdown()`. Timing out and falling through to
        // the "denied" branch below fails safe rather than silently
        // auto-executing an unattended tool call.
        // A call that is itself a question for the user (a proposed task)
        // waits as long as a checkpoint should, not an interruption.
        let wait = {
            let hitl = self.hitl.lock().await;
            if crate::hitl::manager::is_always_ask(tool_name, &hitl.config) {
                crate::hitl::manager::ALWAYS_ASK_TIMEOUT.max(self.hitl_timeout)
            } else {
                self.hitl_timeout
            }
        };
        let timed_out = tokio::time::timeout(wait, notify.notified())
            .await
            .is_err();
        self.hitl_notifies.remove(action_id);

        let resolved: Option<(String, Option<String>)> = if timed_out {
            // Remove the pending record AND any decision that raced in
            // after the timeout: the pending-approvals API would
            // otherwise show an approval no waiter will ever honor for
            // ~1h (until `sweep_stale` reaps it), and a late decision
            // must not resolve a call that has already failed closed.
            let mut hitl = self.hitl.lock().await;
            hitl.remove_pending(action_id);
            None
        } else {
            let mut hitl = self.hitl.lock().await;
            hitl.pop_decision(action_id)
        };

        let resolved_event = SSEEvent {
            event_type: SSEEventType::HitlResolved,
            tool_name: Some(tool_name.to_string()),
            session_id: Some(session_id.to_string()),
            action_id: Some(action_id.to_string()),
            content: resolved.as_ref().map(|(d, _)| d.clone()),
            // The user's message with a `revise` or `reject`.
            reason: resolved.as_ref().and_then(|(_, m)| m.clone()),
            // Lets a client that is showing this approval tell "answered
            // elsewhere" from "nobody answered in time".
            error_type: timed_out.then(|| "approval_timeout".to_string()),
            ..Default::default()
        };
        if let Some(hub) = &self.app_events {
            hub.publish(caller_app, resolved_event.clone());
        }
        let _ = event_tx.send(resolved_event);
        (resolved, wait)
    }

    /// Put a question about Google to the user.
    #[allow(clippy::too_many_arguments)]
    async fn ask_about_google(
        &self,
        session_id: &str,
        caller_app: &str,
        tool_name: &str,
        tool_args: &Value,
        question: crate::google::actions::Question,
        timed_out: &std::sync::atomic::AtomicBool,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
    ) -> crate::google::actions::Answered {
        use crate::google::actions::Answered;
        use std::sync::atomic::Ordering;
        if timed_out.load(Ordering::SeqCst) {
            // Nobody was there for the question before this one either.
            return Answered::Nobody;
        }
        let scope = self.access.as_ref().and_then(|p| p.scope.as_deref());
        // With nobody to save the answer for, offer no saving.
        let once = scope.is_none() || question.rules.is_empty();
        let card = (!question.card.is_null()).then_some(question.card);
        let action_id = {
            let mut hitl = self.hitl.lock().await;
            let decision = hitl.ask_for_access(
                session_id,
                tool_name,
                tool_args,
                crate::google::SERVER,
                &question.reason,
                once,
            );
            let id = decision.pending_action_id.unwrap_or_default();
            hitl.set_pending_scope(&id, scope.map(String::from));
            hitl.set_pending_rules(&id, question.rules);
            if let Some(card) = &card {
                hitl.set_pending_card(&id, card.clone());
            }
            id
        };
        let (answer, _) = self
            .ask_person(
                session_id,
                caller_app,
                tool_name,
                tool_args,
                &action_id,
                Pause {
                    reason: Some(question.reason),
                    escalated: once,
                    access: Some(crate::google::SERVER.to_string()),
                    card,
                },
                event_tx,
            )
            .await;
        match answer {
            Some((d, _)) if ["allow", "proceed", "always_allow"].contains(&d.as_str()) => {
                Answered::Yes
            }
            Some((d, Some(wish))) if d == "revise" => Answered::Revise(wish),
            Some((_, why)) => Answered::No(why),
            None => {
                timed_out.store(true, Ordering::SeqCst);
                Answered::Nobody
            }
        }
    }

    /// The names of the "always allow" answers about Google that count for
    /// this chat's provider.
    async fn saved_for_google(&self, caller_app: &str) -> HashSet<String> {
        let scope = self.access.as_ref().and_then(|p| p.scope.as_deref());
        if scope.is_none() {
            return HashSet::new();
        }
        hitl_rules::list_rules(&self.pool, caller_app)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| {
                r.decision == "always_allow"
                    && r.scope.is_some()
                    // One for some arguments only says nothing about these.
                    && r.args_pattern.is_none()
                    && crate::agent::access::rule_applies(r.scope.as_deref(), scope)
            })
            .map(|r| r.tool_name)
            .collect()
    }

    /// Run one of Google's tools: judge each account and service it touches,
    /// ask about those at Ask in one question, then do what is allowed.
    #[allow(clippy::too_many_arguments)]
    async fn run_google_tool(
        &self,
        hub: &crate::google::GoogleHub,
        session_id: &str,
        caller_app: &str,
        tool_name: &str,
        tool_args: &Value,
        allowed_dirs: &[String],
        semaphore: Arc<Semaphore>,
        timed_out: &std::sync::atomic::AtomicBool,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
    ) -> Result<String, String> {
        use crate::google::actions::{self, Answered};
        use std::sync::atomic::Ordering;
        let came = std::time::Instant::now();
        let ask = |q: actions::Question| -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Answered> + Send + '_>,
        > {
            Box::pin(self.ask_about_google(
                session_id, caller_app, tool_name, tool_args, q, timed_out, event_tx,
            ))
        };

        if actions::TOOLS.contains(&tool_name) {
            let mut alone = self.google_change.lock().await;
            if alone.is_some_and(|at| at > came) {
                timed_out.store(true, Ordering::SeqCst);
            }
            // As they are now, not before an earlier change was asked about.
            let accounts = hub.accounts(caller_app).await;
            let saved = self.saved_for_google(caller_app).await;
            let desk = actions::Desk {
                hub,
                saved: &saved,
                session: session_id,
                policy: self.access.as_ref(),
                accounts: &accounts,
                files: actions::Files {
                    allowed: allowed_dirs,
                    anywhere: self.access.as_ref().is_some_and(|p| {
                        p.level(bigtiny2_protocol::access::READ_FILES)
                            == Some(bigtiny2_protocol::access::Level::On)
                    }),
                    protected: self.shell_scope.as_ref(),
                },
            };
            // Not held while the user thinks, and that can be at any point
            // from here on: the calls are few and small.
            let action = {
                let _permit = semaphore.acquire_owned().await;
                actions::prepare(&desk, tool_name, tool_args).await?
            };
            let model = {
                let asker = self.google_asker.lock();
                asker.unwrap_or_else(|e| e.into_inner()).clone()
            };
            let done = action
                .carry_out(&actions::Run {
                    desk: &desk,
                    unattended: self.hitl_auto_reject,
                    ask: &ask,
                    reached_others: &self.google_reached_others,
                    model,
                })
                .await;
            if timed_out.load(Ordering::SeqCst) {
                *alone = Some(std::time::Instant::now());
            }
            return done;
        }

        let accounts = hub.accounts(caller_app).await;
        let mut job =
            crate::google::tools::Job::plan(tool_name, tool_args, self.access.as_ref(), &accounts)?;
        let mut unanswered = None;
        if job.question().is_some() {
            unanswered = Some(self.google_question.lock().await);
            job.allow_saved(&self.saved_for_google(caller_app).await);
        }
        if let Some(reason) = job.question() {
            if self.hitl_auto_reject {
                job.leave_out_asked("It needs the user's approval, and nobody is here to give it.")?;
            } else if unanswered
                .as_ref()
                .is_some_and(|u| u.is_some_and(|at| at > came))
            {
                // Nobody was there for the question before this one either.
                timed_out.store(true, Ordering::SeqCst);
                job.leave_out_asked("Nobody approved it in time.")?;
            } else {
                let rules = job.rules();
                let card = Value::Null;
                match ask(actions::Question {
                    reason,
                    card,
                    rules,
                })
                .await
                {
                    Answered::Yes => job.allow_asked(),
                    Answered::No(Some(why)) => {
                        job.leave_out_asked(&format!("The user said no: {why}"))?
                    }
                    Answered::No(None) => job.leave_out_asked("The user said no.")?,
                    Answered::Revise(wish) => return Ok(actions::to_revise(&wish)),
                    Answered::Nobody => {
                        if let Some(u) = unanswered.as_mut() {
                            **u = Some(std::time::Instant::now());
                        }
                        job.leave_out_asked("Nobody approved it in time.")?
                    }
                }
            }
        }
        drop(unanswered);
        let _permit = semaphore.acquire_owned().await;
        let chat = self
            .chat_scopes
            .get(session_id)
            .map(|s| s.value().clone())
            .unwrap_or_else(|| crate::agent::sandbox::safe_scope(session_id));
        let downloads = self
            .mcp
            .chat_store_dirs(caller_app, &chat)
            .into_iter()
            .min()
            .map(|d| std::path::PathBuf::from(d).join("downloads"));
        // Before anything is read: what comes back is saved to disk too, and an
        // error can quote it as well as a result can.
        hub.mark(session_id).await.map_err(|e| {
            tracing::error!(session_id, "could not mark a chat with Google content: {e}");
            "nothing was read: this chat could not be marked as holding Google content".to_string()
        })?;
        job.run(hub, downloads).await
    }

    /// Whether something from Google is in `session_id`.
    fn holds_google(&self, session_id: &str) -> bool {
        self.google_marked
            || self
                .google
                .as_ref()
                .is_some_and(|hub| hub.is_marked(session_id))
    }

    /// Sandbox + HITL + execution for a single tool call. Never panics or
    /// returns an `Err` — every outcome is folded into the returned result
    /// string, since this runs inside a `join_all` alongside sibling calls.
    ///
    /// Ordering matches the Python reference: HITL is checked *first*; only
    /// if HITL would allow the call does a sandbox-containment failure come
    /// into play, and even then it force-escalates to human approval
    /// (`hitl.force_approval`) rather than denying outright — a containment
    /// failure alone should never be an unrecoverable dead end for the user.
    ///
    /// One deliberate exception: a *write-class* tool that resolves to a path
    /// outside the session's allowed directories is hard-denied instead of
    /// escalated (`is_write_tool`). The user is the security boundary, but
    /// writes escaping the chat/`cache_dir`/temp working set are a policy
    /// violation, not an ask-the-human question — modeling that with a prompt
    /// would just train the model to attempt out-of-scope writes more often.
    /// Read-class tools keep the old behavior (force-approval).
    #[allow(clippy::too_many_arguments)]
    async fn execute_one_tool_call(
        &self,
        session_id: &str,
        tool_call_id: String,
        tool_name: String,
        tool_args: Value,
        allowed_dirs: &[String],
        semaphore: Arc<Semaphore>,
        event_tx: &mpsc::UnboundedSender<SSEEvent>,
        // Concurrent sink for any image parts a tool returns, keyed by
        // tool_call_id. Text results flow back through the return value; images
        // can't (a `tool`-role message is text), so they go here and the caller
        // drains them into a synthesized user turn after the fan-out (item 5).
        image_sink: &dashmap::DashMap<String, Vec<crate::models::mcp::ToolResultImage>>,
    ) -> String {
        // The old read-only shell's name: run as `lean_shell`, for reads only.
        let reads_only_alias = tool_name == crate::agent::shell_scope::SHELL_READ_GRANT;
        let tool_name = if reads_only_alias {
            crate::agent::shell_scope::SHELL_TOOL.to_string()
        } else {
            tool_name
        };
        let _ = event_tx.send(SSEEvent {
            event_type: SSEEventType::ToolStart,
            tool_name: Some(tool_name.clone()),
            tool_args: Some(tool_args.clone()),
            tool_call_id: Some(tool_call_id.clone()),
            session_id: Some(session_id.to_string()),
            ..Default::default()
        });

        // The provider stream substitutes `{"__error": "..."}` for arguments
        // it couldn't parse (truncated/malformed streamed JSON) rather than
        // silently defaulting to `{}` — see `openai_compat.rs`/`anthropic.rs`
        // `flush_tool_call_buf`. That sentinel must short-circuit here,
        // BEFORE HITL/containment/execution: passing it through to the real
        // tool runs it with a garbage args object (e.g. `read_file(path:
        // undefined)`), and whether that "coincidentally" fails depends on
        // the tool's own schema validation, not on anything this loop
        // enforces. Fail the call outright and surface why.
        if let Some(msg) = tool_args.get("__error").and_then(|v| v.as_str()) {
            let err = format!("Tool {tool_name} call failed: {msg}");
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::ToolFinish,
                tool_name: Some(tool_name),
                tool_result: Some(err.clone()),
                tool_call_id: Some(tool_call_id.clone()),
                session_id: Some(session_id.to_string()),
                is_error: Some(self.mark_failed(&tool_call_id)),
                ..Default::default()
            });
            return err;
        }

        if self.gate.is_some() && tool_name == tool_gate::USE_TOOL {
            let err = format!(
                "{} needs `tool` (the tool's name) and `arguments` (an object).",
                tool_gate::USE_TOOL
            );
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::ToolFinish,
                tool_name: Some(tool_name),
                tool_result: Some(err.clone()),
                tool_call_id: Some(tool_call_id.clone()),
                session_id: Some(session_id.to_string()),
                is_error: Some(self.mark_failed(&tool_call_id)),
                ..Default::default()
            });
            return err;
        }

        // The tool gate. Its safety valve is answered here, and a call to a
        // tool the gate withheld (named from an older prompt, or guessed) still
        // runs — the gate shapes what is offered, it is not a permission — but
        // loads its group, so the chat is offered it from now on.
        if let Some(gate) = self.gate.as_ref() {
            if tool_name == tool_gate::LOAD_GROUP_TOOL {
                let group = tool_args
                    .get("group")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let loaded = gate.load(&group);
                if let GroupLoad::Joins(state) | GroupLoad::Called(state) = &loaded {
                    persist_gate_state(&self.pool, session_id, state).await;
                    if let Some(hub) = self.decider.as_ref() {
                        hub.note_acted(&gate.app_id, crate::decider::Feature::ToolGating);
                    }
                }
                let result = match loaded {
                    GroupLoad::Joins(_) => {
                        let names: Vec<&str> =
                            gate.tools_of(&group).map(|t| t.name.as_str()).collect();
                        format!(
                            "Loaded the `{group}` tools: {}. They are available from your next step.",
                            names.join(", ")
                        )
                    }
                    GroupLoad::Called(_) => tool_gate::definitions(&group, gate.tools_of(&group)),
                    GroupLoad::Listed => format!("The `{group}` tools are already loaded."),
                    GroupLoad::Unknown => format!("There is no tool group named `{group}`."),
                };
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::ToolFinish,
                    tool_name: Some(tool_name),
                    tool_result: Some(result.clone()),
                    tool_call_id: Some(tool_call_id.clone()),
                    session_id: Some(session_id.to_string()),
                    ..Default::default()
                });
                return result;
            }
            if let Some(group) = tool_gate::group_of(&gate.catalog, &tool_name) {
                let known = {
                    let st = gate.state.lock().unwrap_or_else(|p| p.into_inner());
                    st.called.contains(&group.name) || st.groups.contains(&group.name)
                };
                if !known {
                    if let GroupLoad::Joins(state) | GroupLoad::Called(state) =
                        gate.load(&group.name)
                    {
                        persist_gate_state(&self.pool, session_id, &state).await;
                    }
                }
            }
        }

        // Enforce the per-run allow-list. The advertised tool set was already
        // narrowed to it in `run_inner`, but a model can call a tool it was
        // never offered — from a stale prompt prefix, a cached tool block, or
        // plain invention — so the restriction is re-checked here, where it is
        // load-bearing. A specialist's tool list is a boundary, not a hint.
        //
        // Denied before containment and HITL for the same reason the write
        // hard-deny below runs first: this is a policy violation, not a
        // question to put to a human, and reaching the approval path would let
        // an approval grant what the definition forbids.
        // The same for a chat whose user switched specialists off: the tools
        // were never offered, so a call to one is invention, and running it
        // would start paid delegate work the user said no to.
        if self.specialists_off && is_specialist_tool(&tool_name) {
            let err = format!(
                "Tool {tool_name} is not available: specialists are switched off for this chat. \
                 Do the work directly."
            );
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::ToolFinish,
                tool_name: Some(tool_name),
                tool_result: Some(err.clone()),
                tool_call_id: Some(tool_call_id.clone()),
                session_id: Some(session_id.to_string()),
                is_error: Some(self.mark_failed(&tool_call_id)),
                ..Default::default()
            });
            return err;
        }
        if let Some(allow) = self.tool_allow.as_ref() {
            if !allow.contains(&tool_name) && tool_name != BUDGET_TOOL {
                let err = format!(
                    "Tool {tool_name} is not available to this run. Available: {}.",
                    {
                        let mut names: Vec<&str> = allow.iter().map(|s| s.as_str()).collect();
                        names.sort_unstable();
                        names.join(", ")
                    }
                );
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::ToolFinish,
                    tool_name: Some(tool_name),
                    tool_result: Some(err.clone()),
                    tool_call_id: Some(tool_call_id.clone()),
                    session_id: Some(session_id.to_string()),
                    is_error: Some(self.mark_failed(&tool_call_id)),
                    ..Default::default()
                });
                return err;
            }
        }

        // Hard-deny any tool, read or write, aimed at the engine's own state
        // under its data root (key, handshake, databases, grant files). The
        // data root is an allowed directory, so containment below would let
        // these through; see `sandbox::daemon_internal_path`.
        if let Some(path) = crate::agent::sandbox::daemon_internal_path(&tool_args, &self.cache_dir)
        {
            tracing::warn!(session_id, tool_name, path, "denied a tool call on the engine's own state");
            let err = format!(
                "Tool {tool_name} denied: {path} is the engine's internal state, which no tool \
                 may read or change"
            );
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::ToolFinish,
                tool_name: Some(tool_name),
                tool_result: Some(err.clone()),
                tool_call_id: Some(tool_call_id.clone()),
                session_id: Some(session_id.to_string()),
                is_error: Some(self.mark_failed(&tool_call_id)),
                ..Default::default()
            });
            return err;
        }

        // `lean_shell` is judged per call instead of by name (`agent::
        // shell_scope`): a read or a write, and whether it reaches anywhere a
        // person must agree to.
        let shell_judgement = (tool_name == crate::agent::shell_scope::SHELL_TOOL).then(|| {
            let empty = shell_policy::Scope::default();
            crate::agent::shell_scope::judge(
                &tool_args,
                self.shell_scope.as_ref().unwrap_or(&empty),
            )
        });
        if let Some(j) = &shell_judgement {
            if (self.shell_reads_only || reads_only_alias) && crate::agent::shell_scope::is_write(j)
            {
                let err = crate::agent::shell_scope::reads_only_refusal(j);
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::ToolFinish,
                    tool_name: Some(tool_name),
                    tool_result: Some(err.clone()),
                    tool_call_id: Some(tool_call_id.clone()),
                    session_id: Some(session_id.to_string()),
                    is_error: Some(self.mark_failed(&tool_call_id)),
                    ..Default::default()
                });
                return err;
            }
        }

        // Which app owns this session, resolved once for the rest of the call:
        // it scopes the permission check, the HITL rules consulted below and
        // the tool registry dispatched into. A primary-key lookup against a
        // WAL database, next to a tool call that will take orders of magnitude
        // longer.
        //
        // An unresolvable owner falls through to `""`, which matches no app's
        // private rules and no app's private servers -- so such a call gets
        // the shared pool and full approval prompts, rather than either
        // failing outright or inheriting someone else's consent.
        let caller_app = self.app_scope(session_id).await.0.unwrap_or_default();

        // Google's tools are judged and run on their own: one call can touch
        // several accounts at different levels (`crate::google::tools`).
        if crate::google::tools::is_ours(&tool_name)
            && self
                .mcp
                .tool_is_builtin(&caller_app, &tool_name, crate::google::SERVER)
        {
            let started = std::time::Instant::now();
            let timed_out = std::sync::atomic::AtomicBool::new(false);
            let outcome = match &self.google {
                Some(hub) => {
                    // Boxed: the compiler cannot otherwise tell that so deep
                    // a future may move between threads.
                    let run: futures::future::BoxFuture<'_, Result<String, String>> =
                        Box::pin(self.run_google_tool(
                            hub,
                            session_id,
                            &caller_app,
                            &tool_name,
                            &tool_args,
                            allowed_dirs,
                            semaphore,
                            &timed_out,
                            event_tx,
                        ));
                    run.await
                }
                None => Err("Google is not available".to_string()),
            };
            let is_error = outcome.is_err() && self.mark_failed(&tool_call_id);
            let output = outcome.unwrap_or_else(|e| format!("[Tool '{tool_name}' error: {e}]"));
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::ToolFinish,
                tool_name: Some(tool_name),
                tool_result: Some(output.clone()),
                duration_ms: Some(started.elapsed().as_millis() as i64),
                tool_call_id: Some(tool_call_id),
                session_id: Some(session_id.to_string()),
                is_error: Some(is_error),
                error_type: timed_out
                    .into_inner()
                    .then(|| "approval_timeout".to_string()),
                ..Default::default()
            });
            return output;
        }

        // What the provider's permissions say about this call
        // (`agent::access`). `NotGoverned`, always when the app set none,
        // leaves every rule below as it was.
        let outside = if self.access.is_some() {
            crate::agent::sandbox::outside_paths(&tool_args, allowed_dirs)
        } else {
            Vec::new()
        };
        let verdict = match &self.access {
            None => crate::agent::access::Verdict::NotGoverned,
            Some(policy) => {
                let os = shell_policy::Os::current();
                let command = tool_args.get("command").and_then(Value::as_str);
                crate::agent::access::judge(
                    policy,
                    &crate::agent::access::Call {
                        tool: &tool_name,
                        origin: &self.mcp.origin_for_app(&caller_app, &tool_name),
                        // The shell's paths are in its judgement.
                        outside: shell_judgement.is_none() && !outside.is_empty(),
                        protected: self.shell_scope.as_ref().is_some_and(|scope| {
                            crate::agent::sandbox::reaches_protected(&outside, scope)
                        }),
                        writes: is_write_call(&tool_name, &tool_args),
                        shell: shell_judgement
                            .as_ref()
                            .map(|j| (j, crate::agent::shell_scope::effect(&tool_args, j))),
                        compound: shell_judgement.is_some()
                            && command.is_some_and(|c| shell_policy::is_compound(c, os)),
                    },
                )
            }
        };
        if let crate::agent::access::Verdict::Refused { message } = &verdict {
            let err = message.clone();
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::ToolFinish,
                tool_name: Some(tool_name),
                tool_result: Some(err.clone()),
                tool_call_id: Some(tool_call_id.clone()),
                session_id: Some(session_id.to_string()),
                is_error: Some(self.mark_failed(&tool_call_id)),
                ..Default::default()
            });
            return err;
        }
        let governed = !matches!(verdict, crate::agent::access::Verdict::NotGoverned);
        // A chat with something from Google in it: what could carry it out is
        // asked about each time (`crate::google::guard`).
        let verdict = if self.holds_google(session_id) {
            if crate::mcp::builtin::PATHWAY_TOOLS.contains(&tool_name.as_str())
                && self.mcp.tool_is_builtin(&caller_app, &tool_name, "pathway")
                && tool_name != "forget"
            {
                let err = "Nothing was remembered: this chat holds content from the user's \
                           Google account, which is never learned from."
                    .to_string();
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::ToolFinish,
                    tool_name: Some(tool_name),
                    tool_result: Some(err.clone()),
                    tool_call_id: Some(tool_call_id.clone()),
                    session_id: Some(session_id.to_string()),
                    is_error: Some(self.mark_failed(&tool_call_id)),
                    ..Default::default()
                });
                return err;
            }
            let call = crate::google::guard::Call {
                tool: &tool_name,
                args: &tool_args,
                origin: &self.mcp.origin_for_app(&caller_app, &tool_name),
                runs_program: shell_judgement.as_ref().is_some_and(|j| {
                    crate::agent::shell_scope::effect(&tool_args, j)
                        == shell_policy::Effect::Execute
                }),
            };
            match crate::google::guard::question(&self.pool, session_id, &call).await {
                Some(why) => crate::agent::access::Verdict::Ask {
                    capability: crate::google::META_MARK.to_string(),
                    reason: match &verdict {
                        crate::agent::access::Verdict::Ask { reason, .. } => {
                            format!("{reason}; it {why}")
                        }
                        _ => why,
                    },
                    once: true,
                },
                None => verdict,
            }
        } else {
            verdict
        };
        let cleared = matches!(verdict, crate::agent::access::Verdict::Allowed);

        // Hard-deny a *write-class* tool that resolves to a path outside the
        // session's allowed directories — checked unconditionally, BEFORE the
        // HITL decision below. It only needs tool_name/args/allowed_dirs,
        // and running it first means an out-of-scope write can neither slip
        // through when HITL would decide `needs_approval` (the common
        // `always_ask` case previously reached the approval path, letting a
        // user approve a write that escapes chat_dir/current dir despite the
        // module docs declaring such writes "hard-denied ... not
        // escalated"), nor leave a phantom pending action behind:
        // `check_tool_call_with_rules`'s `always_ask` side effect REGISTERS
        // a pending action, which a post-hoc deny then orphaned in the
        // pending-approvals API for ~1h with no HitlPause ever emitted. This
        // is a policy violation, not an ask-the-human question.
        // Not `lean_shell`: its paths are guessed from text, so outside the
        // folders it asks (below) rather than being refused. Nor a call the
        // provider's permissions speak to: they allow it, or a person is
        // asked.
        if is_write_call(&tool_name, &tool_args)
            && !governed
            && shell_judgement.is_none()
            && !check_containment(&tool_args, allowed_dirs, self.sandbox_strict)
        {
            // Name the directories. The old message said only that the path
            // was "outside this session's allowed directories" without saying
            // where the model *could* write, which left it guessing — and a
            // guessing model retries, so an unhelpful denial costs a round
            // trip per attempt. `allowed_dirs` also carries scratch/cache
            // entries that are true but useless to suggest, so list the first
            // few (chat_dir and cwd lead, see `allowed_dirs_for_session`).
            let suggestions = allowed_dirs
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" or ");
            let err = if suggestions.is_empty() {
                format!(
                    "Tool {tool_name} denied: it would write to a path outside this \
                     session's allowed directories"
                )
            } else {
                format!(
                    "Tool {tool_name} denied: it would write outside this session's \
                     allowed directories. Write to {suggestions} instead."
                )
            };
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::ToolFinish,
                tool_name: Some(tool_name),
                tool_result: Some(err.clone()),
                tool_call_id: Some(tool_call_id.clone()),
                session_id: Some(session_id.to_string()),
                is_error: Some(self.mark_failed(&tool_call_id)),
                ..Default::default()
            });
            return err;
        }

        // A sandbox tool mounting a folder read-write is a write to that
        // folder, and held to the same rule (`sandbox::SANDBOX_TOOLS`).
        // Exclude read-only `chat_stores` so Python cannot mount `downloads/`
        // read-write at `/work` (bypassing read-only `/cache`).
        let workspace_dirs: &[String] = match &self.shell_scope {
            Some(s) => &s.write,
            None => allowed_dirs,
        };
        if workspace_outside(&tool_name, &tool_args, workspace_dirs) {
            let suggestions = workspace_dirs
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" or ");
            let err = format!(
                "Tool {tool_name} denied: its workspace is outside this session's allowed \
                 directories. Leave workspace out to use the chat's folder{}.",
                if suggestions.is_empty() {
                    String::new()
                } else {
                    format!(", or use {suggestions}")
                }
            );
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::ToolFinish,
                tool_name: Some(tool_name),
                tool_result: Some(err.clone()),
                tool_call_id: Some(tool_call_id.clone()),
                session_id: Some(session_id.to_string()),
                is_error: Some(self.mark_failed(&tool_call_id)),
                ..Default::default()
            });
            return err;
        }

        // Resolve the HITL decision without holding the shared mutex across
        // `check_tool_call`'s DB rule query: `check_tool_call_with_rules` is
        // synchronous, but the rule lookup itself is an `.await` on the pool —
        // holding the lock across it previously serialized every concurrent
        // tool call in a session (and could stall the loop behind a slow DB).
        // The pool handle is cloned out under a brief lock (clone, not await),
        // the query runs lock-free, then the decision is applied under a
        // short-lived lock.
        // The plan tool writes nothing but this session's own plan: there is
        // nothing for a person to approve. Only the engine's own: a server
        // that shadows the name with a tool of its own is asked about as usual.
        let own_plan_tool = crate::plan::PLAN_TOOLS.contains(&tool_name.as_str())
            && self
                .mcp
                .tool_is_builtin(&caller_app, &tool_name, crate::plan::PLAN_TOOL);
        let mut decision = if own_plan_tool {
            crate::hitl::manager::HITLDecision {
                action: "proceed".to_string(),
                reason: None,
                pending_action_id: None,
                from_default_policy: false,
            }
        } else {
            let rules = {
                let hitl = self.hitl.lock().await;
                hitl.pool().clone()
            };
            let mut rules = hitl_rules::list_rules_by_tool(&rules, &caller_app, &tool_name)
                .await
                .unwrap_or_default();
            // An answer saved for one provider's model is not another's. And
            // where this one must ask, only an answer given for it will do,
            // and none for a call that goes somewhere new each time.
            let scope = self.access.as_ref().and_then(|p| p.scope.as_deref());
            rules.retain(|r| {
                crate::agent::access::rule_applies(r.scope.as_deref(), scope)
                    && match &verdict {
                        crate::agent::access::Verdict::Ask { once, .. } => {
                            r.decision == "reject" || (r.scope.is_some() && !once)
                        }
                        _ => true,
                    }
            });
            let mut hitl = self.hitl.lock().await;
            hitl.check_tool_call_with_rules(session_id, &tool_name, &tool_args, &rules)
        };

        // A command the app calls security-sensitive is asked about each time,
        // whatever else is said about it below.
        let sensitive = match (&self.approval_policies, &shell_judgement) {
            (Some(policies), Some(_)) => policies
                .for_app(&caller_app)
                .await
                .is_some_and(|p| p.is_sensitive_shell(&tool_args)),
            _ => false,
        };
        let mut escalated_by_containment = false;
        let mut asked_for: Option<String> = None;
        if let crate::agent::access::Verdict::Ask {
            capability,
            reason,
            once,
        } = &verdict
        {
            let answered = decision.action == "proceed" && !decision.from_default_policy;
            if decision.action != "rejected" && !answered {
                let once = *once || sensitive;
                let reason = if sensitive {
                    format!("{reason}, and it looks security-sensitive")
                } else {
                    reason.clone()
                };
                escalated_by_containment = once;
                asked_for = Some(capability.clone());
                let mut hitl = self.hitl.lock().await;
                if let Some(old) = decision.pending_action_id.as_deref() {
                    hitl.remove_pending(old);
                }
                decision = hitl.ask_for_access(
                    session_id, &tool_name, &tool_args, capability, &reason, once,
                );
            }
        } else if cleared {
            // The permissions allow it outside the chat's folders too.
        } else if let Some(reason) = shell_judgement.as_ref().and_then(|j| j.reason()) {
            // Whatever a rule or the default said, short of a rejection: a
            // person sees why, and nothing approves it on their behalf.
            if decision.action != "rejected" {
                escalated_by_containment = true;
                let mut hitl = self.hitl.lock().await;
                if let Some(old) = decision.pending_action_id.as_deref() {
                    hitl.remove_pending(old);
                }
                decision = hitl.force_approval_because(
                    session_id,
                    &tool_name,
                    &tool_args,
                    &format!("needs your say-so: {reason}"),
                );
            }
        } else if shell_judgement.is_none()
            && decision.action != "rejected"
            && (!check_containment(&tool_args, allowed_dirs, self.sandbox_strict)
                || module_outside(&tool_name, &tool_args, allowed_dirs))
        {
            // Evaluate containment for BOTH `proceed`/`always_allow` AND
            // `needs_approval`: unattended cartridge runs otherwise bypass
            // read-tool containment when default policy is `always_ask`.
            escalated_by_containment = true;
            let mut hitl = self.hitl.lock().await;
            if let Some(old) = decision.pending_action_id.as_deref() {
                hitl.remove_pending(old);
            }
            decision = hitl.force_approval(session_id, &tool_name, &tool_args);
        }

        // Still apply `shell_sensitive_pattern` when a stored `always_allow`
        // rule matched a shell command (so an "always allow `git status`" rule
        // cannot silently wave through `git status && ssh box`).
        if decision.action == "proceed" && sensitive {
            escalated_by_containment = true;
            let mut hitl = self.hitl.lock().await;
            decision = hitl.force_approval_because(
                session_id,
                &tool_name,
                &tool_args,
                "looks security-sensitive and needs your say-so before it runs",
            );
        }
        // An "always allow" to this prompt is saved for this provider only.
        if let (Some(id), Some(policy)) = (decision.pending_action_id.as_deref(), &self.access) {
            self.hitl
                .lock()
                .await
                .set_pending_scope(id, policy.scope.clone());
        }

        if decision.action == "rejected" {
            let err = format!("Tool {} denied by HITL policy", tool_name);
            let _ = event_tx.send(SSEEvent {
                event_type: SSEEventType::ToolFinish,
                tool_name: Some(tool_name.clone()),
                tool_result: Some(err.clone()),
                tool_call_id: Some(tool_call_id.clone()),
                session_id: Some(session_id.to_string()),
                is_error: Some(self.mark_failed(&tool_call_id)),
                ..Default::default()
            });
            return err;
        }

        // An unattended run whose definition already named this tool, on a call
        // nobody has otherwise decided anything about, proceeds.
        //
        // Without this every specialist that uses a tool fails, always. The
        // shipped default policy is `always_ask` and a delegate has no
        // approver, so `needs_approval` became a refusal on the first call of
        // every run -- the researcher could not search, the summarizer could
        // not read. Worse than failing: a model handed "the tool is blocked"
        // mid-task does not reliably stop, and one observed run answered a
        // literature-search request out of its own memory, fabricating the
        // citations it had been unable to look up.
        //
        // `tool_allow` is not a hint here -- it is a decision the user made
        // when they wrote the specialist, in advance and in writing, which is
        // exactly what the approval prompt would have asked them for. It has
        // already been enforced twice by this point (the advertised tool set
        // was narrowed to it in `run_inner`, and the dispatch check above
        // re-tested it), so reaching here means the call is on the list. The
        // delegate also inherits the parent's grants and nothing more, so it
        // can reach nothing its parent could not.
        //
        // Deliberately narrow. `from_default_policy` is true only when no
        // pattern and no stored rule matched, so a user's explicit `reject`
        // rule still rejects, a rule this code cannot parse still fails closed,
        // and a path outside the session's allowed directories still refuses
        // (`escalated_by_containment`). Those are decisions; this covers only
        // the absence of one.
        // For unattended runs with `lean_shell` in `tool_allow`, also check
        // `shell_sensitive_pattern` and the decider's `shell_screen` so a
        // prompt-injected command inside `cwd` cannot run unchecked.
        let unattended_shell_safe = if self.hitl_auto_reject
            && decision.action == "needs_approval"
            && decision.from_default_policy
            && !escalated_by_containment
            && crate::agent::approval_policy::ApprovalPolicy::command(&tool_args).is_some()
        {
            let mut ok = true;
            if let Some(policies) = &self.approval_policies {
                if let Some(policy) = policies.for_app(&caller_app).await {
                    if policy.is_sensitive_shell(&tool_args) {
                        ok = false;
                    }
                }
            }
            if ok
                && !shell_judgement
                    .as_ref()
                    .is_some_and(|j| j.kind == shell_policy::Kind::Read && !j.needs_person())
            {
                if let Some(cmd) =
                    crate::agent::approval_policy::ApprovalPolicy::command(&tool_args)
                {
                    if self.screened(session_id, &caller_app, cmd).await {
                        ok = false;
                    }
                }
            }
            ok
        } else {
            true
        };
        let preauthorized_for_unattended_run = decision.action == "needs_approval"
            && self.hitl_auto_reject
            && decision.from_default_policy
            && !escalated_by_containment
            && unattended_shell_safe
            && self
                .tool_allow
                .as_ref()
                .is_some_and(|allow| allow.contains(&tool_name));
        if preauthorized_for_unattended_run {
            // Drop the pending record the decision registered as a side effect;
            // nothing will ever approve it, and leaving it behind advertises an
            // approval that no waiter will honor until `sweep_stale` reaps it.
            if let Some(action_id) = decision.pending_action_id.as_deref() {
                let mut hitl = self.hitl.lock().await;
                hitl.remove_pending(action_id);
            }
            tracing::debug!(
                session_id,
                tool_name,
                "unattended run: proceeding on a tool its definition allows"
            );
        }

        // The app's own "safe call" rule, applied here rather than by a round
        // trip through the app (see `agent::approval_policy`). Same narrow
        // eligibility as above: only the absence of any decision.
        let auto_approved = decision.action == "needs_approval"
            && !preauthorized_for_unattended_run
            && decision.from_default_policy
            && !escalated_by_containment
            && !module_outside(&tool_name, &tool_args, allowed_dirs)
            && if cleared {
                self.command_is_safe(
                    session_id,
                    &caller_app,
                    &tool_args,
                    shell_judgement.as_ref(),
                )
                .await
            } else {
                self.auto_approved(
                    session_id,
                    &caller_app,
                    &tool_args,
                    allowed_dirs,
                    shell_judgement.as_ref(),
                )
                .await
            };
        if auto_approved {
            if let Some(action_id) = decision.pending_action_id.as_deref() {
                let mut hitl = self.hitl.lock().await;
                hitl.remove_pending(action_id);
            }
            tracing::debug!(session_id, tool_name, "approved by the app's policy");
        }

        if decision.action == "needs_approval" && !preauthorized_for_unattended_run && !auto_approved {
            let action_id = decision.pending_action_id.clone().unwrap_or_default();

            // No approver exists for this run, so there is nothing to wait for.
            // Refuse now and say why: the refusal reaches the model as this
            // call's result, which is what lets a specialist report what it was
            // blocked from doing rather than quietly returning a thinner answer
            // than its caller thinks it got.
            //
            // The pending record is dropped as well. `check_tool_call_with_rules`
            // registers one as a side effect of deciding `needs_approval`, and
            // leaving it behind would advertise an approval no waiter will ever
            // honor in the pending-approvals API until `sweep_stale` reaps it.
            if self.hitl_auto_reject {
                {
                    let mut hitl = self.hitl.lock().await;
                    hitl.remove_pending(&action_id);
                }
                let why = if escalated_by_containment || asked_for.is_some() {
                    decision
                        .reason
                        .as_deref()
                        .map(|r| format!(" ({r})"))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let err = format!(
                    "Tool {tool_name} requires human approval{why}, which is unavailable in an \
                     unattended run. It was not executed; report this in your answer."
                );
                let _ = event_tx.send(SSEEvent {
                    event_type: SSEEventType::ToolFinish,
                    tool_name: Some(tool_name.clone()),
                    tool_result: Some(err.clone()),
                    tool_call_id: Some(tool_call_id.clone()),
                    session_id: Some(session_id.to_string()),
                    is_error: Some(self.mark_failed(&tool_call_id)),
                    ..Default::default()
                });
                return err;
            }

            let (resolved, wait) = self
                .ask_person(
                    session_id,
                    &caller_app,
                    &tool_name,
                    &tool_args,
                    &action_id,
                    Pause {
                        reason: decision.reason.clone(),
                        escalated: escalated_by_containment,
                        access: asked_for.clone(),
                        card: None,
                    },
                    event_tx,
                )
                .await;
            let timed_out = resolved.is_none();

            let (resolved, message) = match resolved {
                Some((d, m)) => (Some(d), m),
                None => (None, None),
            };
            match resolved.as_deref() {
                Some("allow") | Some("always_allow") => {}
                // Not run. The user's message is the result, so the model
                // changes what it proposed and calls again. Not an error: the
                // call did what it was for, which was to ask.
                Some("revise") => {
                    let text = format!(
                        "Not accepted yet. The user asked for revisions: {}\n\nRevise what you \
                         proposed accordingly and call {tool_name} again.",
                        message.as_deref().unwrap_or("(no details given)")
                    );
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ToolFinish,
                        tool_name: Some(tool_name.clone()),
                        tool_result: Some(text.clone()),
                        tool_call_id: Some(tool_call_id.clone()),
                        session_id: Some(session_id.to_string()),
                        is_error: Some(false),
                        ..Default::default()
                    });
                    return text;
                }
                _ if timed_out => {
                    // Said plainly, so the model can finish the task without
                    // the tool (or report what it couldn't do) rather than
                    // treating an unanswered prompt as a refusal to retry.
                    let err = format!(
                        "Tool {tool_name} was not run: nobody approved it within {} minute(s) \
                         (the user was not available). Continue without it, and say what \
                         was skipped.",
                        wait.as_secs().div_ceil(60)
                    );
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ToolFinish,
                        tool_name: Some(tool_name.clone()),
                        tool_result: Some(err.clone()),
                        tool_call_id: Some(tool_call_id.clone()),
                        session_id: Some(session_id.to_string()),
                        is_error: Some(self.mark_failed(&tool_call_id)),
                        error_type: Some("approval_timeout".to_string()),
                        ..Default::default()
                    });
                    return err;
                }
                _ => {
                    let err = match message.as_deref() {
                        Some(why) => format!("Tool {tool_name} was denied by the user: {why}"),
                        None => format!("Tool {} denied by HITL policy", tool_name),
                    };
                    let _ = event_tx.send(SSEEvent {
                        event_type: SSEEventType::ToolFinish,
                        tool_name: Some(tool_name.clone()),
                        tool_result: Some(err.clone()),
                        tool_call_id: Some(tool_call_id.clone()),
                        session_id: Some(session_id.to_string()),
                        is_error: Some(self.mark_failed(&tool_call_id)),
                        ..Default::default()
                    });
                    return err;
                }
            }
        }

        let _permit = semaphore.acquire_owned().await;

        // Allowed or agreed to outside the session's folders: the file tools
        // check paths themselves, and would refuse one on another drive. For
        // this call only. Not the shell, which has no check of its own, nor a
        // server the user added, which Kitty's grants say nothing to.
        let admitted = if governed
            && !outside.is_empty()
            && !self.cache_dir.is_empty()
            && shell_judgement.is_none()
            && self.mcp.origin_for_app(&caller_app, &tool_name)
                == crate::agent::access::Origin::Bundled
        {
            let (dir, app, call, paths) = (
                self.cache_dir.clone(),
                caller_app.clone(),
                format!("{session_id}+{tool_call_id}"),
                outside.clone(),
            );
            tokio::task::spawn_blocking(move || {
                crate::mcp::kitty_grants::admit(std::path::Path::new(&dir), &app, &call, &paths)
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };

        // The pathway MCP server's `record`/`forget` need to know which
        // session they're acting on, but an in-process MCP connection is
        // daemon-lifetime while sessions rotate and stream concurrently --
        // so the server cannot hold a single "current session" without
        // racing. Inject it here instead, where the executing session is
        // unambiguous. `session_id` is hidden from the tool's advertised
        // schema (`#[schemars(skip)]`), so the model never sees or supplies
        // it; this is the only writer.
        //
        // `specialists`' two tools need the same injection for the same reason,
        // and one more besides: the session they are told about becomes the
        // *parent* of whatever delegate they start. A model-supplied id there
        // would let a turn graft its subagents onto another session's tree, so
        // this is the only writer for those as well.
        let needs_session = crate::mcp::builtin::PATHWAY_TOOLS.contains(&tool_name.as_str())
            || crate::specialists::server::SESSION_SCOPED_TOOLS.contains(&tool_name.as_str())
            || crate::tidy::server::TIDY_TOOLS.contains(&tool_name.as_str())
            || crate::schedule_draft::SCHEDULE_TOOLS.contains(&tool_name.as_str())
            || crate::ssh_draft::SSH_TOOLS.contains(&tool_name.as_str())
            || own_plan_tool;
        let tool_args = if needs_session {
            let mut args = tool_args.clone();
            if let Some(obj) = args.as_object_mut() {
                obj.insert("session_id".to_string(), json!(session_id));
            }
            args
        } else {
            tool_args
        };
        let chat_scope = self
            .chat_scopes
            .get(session_id)
            .map(|s| s.value().clone())
            .unwrap_or_else(|| crate::agent::sandbox::safe_scope(session_id));
        // Dispatch through the caller's own view of the registry, so a tool
        // name shadowed across apps resolves to *this* app's server -- and a
        // name only another app has resolves to nothing.
        let result = self
            .mcp
            .execute_tool_for_app(
                &caller_app,
                &tool_name,
                &tool_args,
                // A shell command may ask for longer than the server's limit.
                if tool_name == crate::agent::shell_scope::SHELL_TOOL {
                    crate::agent::shell_scope::call_timeout(&tool_args)
                } else {
                    None
                },
                crate::agent::sandbox::CallScope {
                    chat: Some(&chat_scope),
                    docs: self.offers_docs,
                },
            )
            .await;
        if let Some(admitted) = admitted {
            // Dropping it rewrites the grants file.
            let _ = tokio::task::spawn_blocking(move || drop(admitted)).await;
        }

        let output = if result.is_error {
            format!("[Tool '{}' error: {}]", tool_name, result.content)
        } else {
            result.content.clone()
        };

        // Stash any image parts (e.g. from `lean_read_image`) for the caller to
        // inject into the conversation as `image_url` blocks — never on an
        // error result. The tool message itself still carries `output` (a short
        // text ack), keeping the assistant/tool pairing intact.
        if !result.is_error && !result.images.is_empty() {
            image_sink.insert(tool_call_id.clone(), result.images.clone());
        }

        let failed = result.is_error || reports_tool_error(&result.content);
        if failed {
            self.mark_failed(&tool_call_id);
        }
        let _ = event_tx.send(SSEEvent {
            event_type: SSEEventType::ToolFinish,
            tool_name: Some(tool_name.clone()),
            tool_result: Some(output.clone()),
            duration_ms: Some(result.duration_ms as i64),
            tool_call_id: Some(tool_call_id.clone()),
            session_id: Some(session_id.to_string()),
            is_error: Some(failed),
            ..Default::default()
        });

        output
    }
}

/// Shortest approval wait a session may ask for, so a typo can't make every
/// prompt fail instantly. The longest is the default, [`HITL_APPROVAL_TIMEOUT`],
/// since `sweep_stale` reaps pending actions older than that anyway.
const HITL_TIMEOUT_FLOOR: Duration = Duration::from_secs(10);

/// The approval wait for a session: `metadata.hitl_timeout_secs`, clamped to
/// [`HITL_TIMEOUT_FLOOR`]..=[`HITL_APPROVAL_TIMEOUT`], or the default.
fn hitl_timeout_from(metadata: &Value) -> Duration {
    metadata
        .get("hitl_timeout_secs")
        .and_then(|v| v.as_u64())
        .map(|s| Duration::from_secs(s).clamp(HITL_TIMEOUT_FLOOR, HITL_APPROVAL_TIMEOUT))
        .unwrap_or(HITL_APPROVAL_TIMEOUT)
}

/// Whether a tool result *reports* a failure in its own content even though
/// the call succeeded at the MCP level.
///
/// The bundled kitty-* tools answer every request with a JSON envelope and
/// signal failure inside it (`{"status": "error", "error_code": ...}`) rather
/// than through MCP's `isError`, so without this their failures reach clients
/// looking like successful calls. Only the `is_error` flag uses it; the text
/// the model sees is unchanged.
fn reports_tool_error(content: &str) -> bool {
    let trimmed = content.trim_start();
    if !trimmed.starts_with('{') || !trimmed.contains("\"error\"") {
        return false;
    }
    // Only `status` is wanted: no tree of a 100 KB result is built.
    #[derive(serde::Deserialize)]
    struct StatusProbe<'a> {
        #[serde(borrow)]
        status: Option<std::borrow::Cow<'a, str>>,
    }
    serde_json::from_str::<StatusProbe>(trimmed)
        .ok()
        .and_then(|p| p.status)
        .is_some_and(|s| s == "error")
}

#[cfg(test)]
mod hold_to_start_tests {
    use super::hold_to_start;
    use bigtiny2_protocol::{access::Level, AccessPolicy};

    #[test]
    fn a_turn_keeps_the_provider_whose_limits_it_was_set_up_for() {
        let access = |p: &str| match p {
            "free" | "free2" => None,
            "open" | "open2" => Some(AccessPolicy {
                scope: Some(p.into()),
                ..AccessPolicy::uniform(Level::On)
            }),
            _ => Some(AccessPolicy::uniform(Level::Off)),
        };
        let held =
            |started: Option<&str>, now: &str| hold_to_start(started, now.into(), false, access);
        assert_eq!(held(Some("open"), "open").as_deref(), Some("open"));
        // The same limits under another name: the switch goes ahead.
        assert_eq!(held(Some("open"), "open2").as_deref(), Some("open2"));
        assert_eq!(held(Some("free"), "free2").as_deref(), Some("free2"));
        assert_eq!(held(Some("open"), "strict").as_deref(), Some("open"));
        assert_eq!(held(Some("strict"), "free").as_deref(), Some("strict"));
        assert_eq!(held(None, "free").as_deref(), Some("free"));
        assert_eq!(held(None, "strict"), None);
        // What was read at Google stays where it may be read.
        let marked = |now: &str| hold_to_start(Some("free"), now.into(), true, access);
        assert_eq!(marked("free2").as_deref(), Some("free"));
    }
}

#[cfg(test)]
mod research_note_tests {
    use super::{research_note, ToolCall, WebBudget};
    use crate::agent::checkpoint::OutputsWatch;
    use serde_json::json;

    fn scrape(args: serde_json::Value) -> ToolCall {
        serde_json::from_value(json!({
            "id": "c", "type": "function",
            "function": {"name": "lean_web_scrape", "arguments": args.to_string()}
        }))
        .unwrap()
    }

    #[test]
    fn closes_research_once_at_30_pages_with_nothing_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let outputs = OutputsWatch::new(Some(tmp.path().to_str().unwrap()));
        let n = WebBudget::begin("research-note-test", None, false);
        let one = scrape(json!({"url": "https://a"}));
        for _ in 0..26 {
            assert!(research_note(&n, &outputs, &one, "{}").is_none());
        }
        let five = scrape(json!({"url": "https://a", "urls": ["b", "c", "d", "e"]}));
        let note = research_note(&n, &outputs, &five, "{}").unwrap();
        assert!(note.contains("31 web pages"), "{note}");
        assert!(research_note(&n, &outputs, &five, "{}").is_none());
        // A refused read is not a page read.
        let before = n.pages();
        research_note(
            &n,
            &outputs,
            &one,
            "Not run: web reading is closed for now.",
        );
        assert_eq!(n.pages(), before);
    }
}

#[cfg(test)]
mod repeated_failure_tests {
    use super::repeated_failure;
    use crate::provider::base::ToolCall;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn the_same_call_failing_twice_gets_a_note() {
        let call = |cmd: &str| -> ToolCall {
            serde_json::from_value(json!({
                "id": "c1", "type": "function",
                "function": {"name": "lean_shell", "arguments": {"command": cmd}}
            }))
            .unwrap()
        };
        let err = r#"{"status": "error", "error_code": "SHELL_NONZERO"}"#;
        let mut failed = HashMap::new();
        assert!(repeated_failure(&mut failed, &call("python a.py"), err).is_none());
        assert!(repeated_failure(&mut failed, &call("python b.py"), err).is_none());
        assert!(repeated_failure(&mut failed, &call("python a.py"), "ok").is_none());
        let note = repeated_failure(&mut failed, &call("python a.py"), err).unwrap();
        assert!(note.contains("failed 2 times"), "{note}");
    }
}

#[cfg(test)]
mod tool_error_tests {
    use super::{hitl_timeout_from, reports_tool_error, HITL_APPROVAL_TIMEOUT};
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn a_session_can_shorten_its_approval_wait_within_bounds() {
        assert_eq!(hitl_timeout_from(&json!({})), HITL_APPROVAL_TIMEOUT);
        assert_eq!(
            hitl_timeout_from(&json!({"hitl_timeout_secs": 600})),
            Duration::from_secs(600)
        );
        assert_eq!(
            hitl_timeout_from(&json!({"hitl_timeout_secs": 0})),
            Duration::from_secs(10)
        );
        assert_eq!(
            hitl_timeout_from(&json!({"hitl_timeout_secs": 999_999})),
            HITL_APPROVAL_TIMEOUT
        );
        assert_eq!(
            hitl_timeout_from(&json!({"hitl_timeout_secs": "600"})),
            HITL_APPROVAL_TIMEOUT
        );
    }

    #[test]
    fn a_json_error_envelope_counts_as_a_tool_error() {
        assert!(reports_tool_error(
            r#"{"status": "error", "error_code": "NOT_FOUND"}"#
        ));
        assert!(reports_tool_error(
            "  
{\"status\":\"error\"}"
        ));
        assert!(!reports_tool_error(r#"{"status": "ok", "data": 1}"#));
        assert!(!reports_tool_error(
            "plain text that mentions status: error"
        ));
        assert!(!reports_tool_error(r#"[{"status":"error"}]"#));
    }
}

#[cfg(test)]
mod backoff_tests {
    use super::backoff_ms;

    #[test]
    fn backoff_doubles_the_cap_each_attempt() {
        // Partial jitter: sleep is in [cap/2, cap). Bounds must double per
        // attempt from the base (1000ms).
        for attempt in 1..=4u32 {
            let b = backoff_ms(1000, attempt);
            assert!(b >= 500, "attempt {attempt}: got {b}");
            assert!(b < 1000 << (attempt - 1), "attempt {attempt}: got {b}");
        }
    }

    #[test]
    fn backoff_caps_at_the_ceiling() {
        // Attempt 30 would be 2^29 * base — far past the 60s cap; the sleep
        // must stay under MAX_BACKOFF_MS.
        for attempt in [20u32, 30, 50] {
            let b = backoff_ms(1000, attempt);
            assert!(b < 60_000, "attempt {attempt}: got {b}");
        }
    }

    #[test]
    fn backoff_is_always_within_its_own_cap() {
        for delay in [1u64, 250, 1000, 10_000] {
            for attempt in 1..=10u32 {
                let b = backoff_ms(delay, attempt);
                let cap = (delay.max(1) << (attempt - 1).min(16)).min(60_000);
                assert!(b <= cap, "delay {delay} attempt {attempt}: {b} > cap {cap}");
            }
        }
    }
}

#[cfg(test)]
mod fnv1a64_tests {
    use super::fnv1a64;

    #[test]
    fn same_input_produces_same_hash() {
        assert_eq!(fnv1a64("session-abc"), fnv1a64("session-abc"));
    }

    #[test]
    fn different_inputs_produce_different_hashes() {
        assert_ne!(fnv1a64("session-abc"), fnv1a64("session-xyz"));
    }

    #[test]
    fn known_vector_matches_fnv1a_spec() {
        // Standard FNV-1a test vector: hashing the empty string yields the
        // offset basis unchanged.
        assert_eq!(fnv1a64(""), 0xcbf29ce484222325);
    }
}

#[cfg(test)]
mod schema_sanitizer_tests {
    use super::{sanitize_boolean_subschemas, tools_to_openai_format};
    use crate::models::mcp::ToolDefinition;
    use serde_json::json;

    fn tool(input_schema: serde_json::Value) -> ToolDefinition {
        ToolDefinition {
            name: "t".into(),
            description: "d".into(),
            input_schema,
            server_id: "s".into(),
        }
    }

    /// The exact shape `kitty-tools`' `generate_accessible_table` emitted:
    /// `Vec<Vec<serde_json::Value>>` becomes `"items": true` two levels down,
    /// which is what llama-server rejected with `Unrecognized schema: true`.
    #[test]
    fn drops_a_boolean_items_keyword_nested_under_properties() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "rows": { "type": "array", "items": { "type": "array", "items": true } }
            }
        });
        sanitize_boolean_subschemas(&mut schema);
        assert_eq!(
            schema,
            json!({
                "type": "object",
                "properties": {
                    "rows": { "type": "array", "items": { "type": "array" } }
                }
            })
        );
    }

    /// The `wasm-math-mcp` shape: Pydantic's `dict[str, Any] | None`.
    #[test]
    fn drops_additional_properties_true_inside_an_anyof_branch() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "variables": {
                    "anyOf": [
                        { "type": "object", "additionalProperties": true },
                        { "type": "null" }
                    ]
                }
            }
        });
        sanitize_boolean_subschemas(&mut schema);
        assert_eq!(
            schema["properties"]["variables"]["anyOf"][0],
            json!({ "type": "object" })
        );
    }

    /// `additionalProperties: false` means "don't invent parameters" — it is
    /// ubiquitous, understood everywhere, and must survive untouched.
    #[test]
    fn keeps_additional_properties_false() {
        let mut schema = json!({ "type": "object", "additionalProperties": false });
        sanitize_boolean_subschemas(&mut schema);
        assert_eq!(
            schema,
            json!({ "type": "object", "additionalProperties": false })
        );
    }

    /// A boolean sitting where a schema is *required* can't be deleted, so it
    /// becomes `{}` instead.
    #[test]
    fn replaces_a_required_schema_position_with_an_empty_object() {
        let mut schema = json!({
            "type": "object",
            "properties": { "anything": true },
            "oneOf": [true, { "type": "string" }]
        });
        sanitize_boolean_subschemas(&mut schema);
        assert_eq!(schema["properties"]["anything"], json!({}));
        assert_eq!(schema["oneOf"][0], json!({}));
        assert_eq!(schema["oneOf"][1], json!({ "type": "string" }));
    }

    #[test]
    fn leaves_a_boolean_free_schema_untouched() {
        let original = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        });
        let mut schema = original.clone();
        sanitize_boolean_subschemas(&mut schema);
        assert_eq!(schema, original);
    }

    #[test]
    fn tools_to_openai_format_sanitizes_and_replaces_non_object_schemas() {
        let out = tools_to_openai_format(&[
            tool(json!({ "type": "object", "properties": { "x": true } })),
            tool(json!(true)),
        ]);
        assert_eq!(
            out[0]["function"]["parameters"]["properties"]["x"],
            json!({})
        );
        assert_eq!(
            out[1]["function"]["parameters"],
            json!({ "type": "object", "properties": {} })
        );
    }
}

#[cfg(test)]
mod write_tool_tests {
    use super::{is_write_tool, WRITE_TOOL_NAMES};

    #[test]
    fn classifies_every_known_write_tool() {
        for name in WRITE_TOOL_NAMES {
            assert!(
                is_write_tool(name),
                "{name} should be classified as a write tool"
            );
        }
    }

    #[test]
    fn read_tools_are_not_write_tools() {
        for name in [
            "lean_file_read",
            "lean_excel_inspect",
            "lean_pdf_read_text",
            "lean_analyze_workspace",
            "lean_web_search",
            "decide",
        ] {
            assert!(!is_write_tool(name), "{name} should NOT be a write tool");
        }
    }
}

#[cfg(test)]
mod output_token_tests {
    use super::*;
    use serde_json::json;

    /// OpenAI's spec counts reasoning tokens *inside* `completion_tokens` and
    /// reports the breakdown for information only. Summing would double count.
    #[test]
    fn reasoning_already_inside_the_total_is_not_added_again() {
        let usage = json!({"output_tokens": 300, "reasoning_tokens": 200});
        assert_eq!(output_tokens_including_reasoning(&usage), Some(300));
    }

    /// Servers that report `completion_tokens` as the visible completion alone
    /// give themselves away: reasoning cannot exceed a total it is part of.
    /// This is the shape that made a reasoning model read a third of its real
    /// speed.
    #[test]
    fn reasoning_reported_outside_the_total_is_added() {
        let usage = json!({"output_tokens": 100, "reasoning_tokens": 200});
        assert_eq!(output_tokens_including_reasoning(&usage), Some(300));
        // Equal counts are also impossible for a subset of a non-zero total.
        let usage = json!({"output_tokens": 50, "reasoning_tokens": 50});
        assert_eq!(output_tokens_including_reasoning(&usage), Some(100));
    }

    #[test]
    fn a_non_reasoning_response_is_unaffected() {
        let usage = json!({"output_tokens": 42});
        assert_eq!(output_tokens_including_reasoning(&usage), Some(42));
        let usage = json!({"output_tokens": 42, "reasoning_tokens": 0});
        assert_eq!(output_tokens_including_reasoning(&usage), Some(42));
    }

    /// No reported output tokens at all means the caller must fall back to its
    /// own delta count, not to zero.
    #[test]
    fn missing_usage_reports_nothing_rather_than_zero() {
        assert_eq!(output_tokens_including_reasoning(&json!({})), None);
        assert_eq!(
            output_tokens_including_reasoning(&json!({"input_tokens": 10})),
            None
        );
    }

    /// An absurd reported value must clamp, not wrap negative.
    #[test]
    fn an_absurd_reported_count_saturates() {
        let usage = json!({"output_tokens": i64::MAX, "reasoning_tokens": i64::MAX});
        assert_eq!(output_tokens_including_reasoning(&usage), Some(i32::MAX));
    }
}

#[cfg(test)]
mod content_ceiling_tests {
    use super::{exceeds_content_ceiling, MAX_TURN_CONTENT_CHARS};

    #[test]
    fn a_reply_far_under_the_ceiling_does_not_trip_it() {
        assert!(!exceeds_content_ceiling(20_000));
    }

    #[test]
    fn exactly_at_the_ceiling_does_not_trip_it() {
        assert!(!exceeds_content_ceiling(MAX_TURN_CONTENT_CHARS));
    }

    #[test]
    fn one_char_over_the_ceiling_trips_it() {
        assert!(exceeds_content_ceiling(MAX_TURN_CONTENT_CHARS + 1));
    }
}

#[cfg(test)]
mod budget_abort_tests {
    use super::{build_aborted_tool_results, ToolCall, ABORTED_FOR_STEP_BUDGET};
    use serde_json::json;

    fn pending_call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            r#type: "function".into(),
            function: json!({"name": name, "arguments": {}}),
        }
    }

    /// The budget-abort branch persists an assistant message carrying
    /// tool_calls that are never executed — without synthetic `tool` results,
    /// the next provider request has dangling tool_calls (HTTP 400 on
    /// OpenAI-compatible endpoints). `build_aborted_tool_results` must emit
    /// exactly one error result per pending call, keyed by `tool_call_id`.
    #[test]
    fn one_error_result_per_pending_call_keyed_by_tool_call_id() {
        let calls = vec![
            pending_call("call_1", "read_file"),
            pending_call("call_2", "shell_run"),
        ];
        let results = build_aborted_tool_results(&calls, ABORTED_FOR_STEP_BUDGET);

        assert_eq!(results.len(), 2);
        for (call, result) in calls.iter().zip(&results) {
            assert_eq!(result["role"], "tool");
            assert_eq!(result["tool_call_id"], call.id);
            assert!(
                result["content"].as_str().unwrap().contains("cancelled"),
                "each call should carry an explanatory error result"
            );
        }
    }

    /// The reason is a parameter now — the wrap-up valve aborts for a
    /// different cause than the step budget, and telling the model the wrong
    /// one is worse than saying nothing.
    #[test]
    fn the_reason_is_carried_through_verbatim() {
        let calls = vec![pending_call("call_1", "read_file")];
        let results = build_aborted_tool_results(&calls, "[custom reason]");
        assert_eq!(results[0]["content"], "[custom reason]");
    }

    #[test]
    fn no_tool_calls_means_no_tool_results() {
        assert!(build_aborted_tool_results(&[], ABORTED_FOR_STEP_BUDGET).is_empty());
    }
}

#[cfg(test)]
mod wrapup_valve_tests {
    use super::{
        deadline_reserve, decide_turn_mode, wrapup_persist_shape, ToolCall, TurnMode, WrapUpReason,
        DEADLINE_WRAPUP_RESERVE,
    };
    use serde_json::json;
    use std::time::Duration;

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            r#type: "function".into(),
            function: json!({"name": "read_file", "arguments": {}}),
        }
    }

    #[test]
    fn an_ordinary_step_gets_no_intervention() {
        assert_eq!(
            decide_turn_mode(0, false, false, false, false),
            TurnMode::Normal
        );
        assert_eq!(
            decide_turn_mode(7, false, false, false, false),
            TurnMode::Normal
        );
        // Step 0 never trips the step nudge, whatever the modulus says.
        assert_eq!(
            decide_turn_mode(0, true, false, false, false),
            TurnMode::Normal
        );
    }

    #[test]
    fn the_step_nudge_still_fires_on_multiples_of_twenty() {
        assert_eq!(
            decide_turn_mode(20, false, false, false, false),
            TurnMode::StepNudge
        );
        assert_eq!(
            decide_turn_mode(40, false, false, false, false),
            TurnMode::StepNudge
        );
    }

    #[test]
    fn a_pending_budget_check_stays_active_on_the_next_step() {
        // After step 20 bounced other tool calls back, step 21 must still offer
        // `request_more_steps` rather than dropping back to Normal.
        assert_eq!(
            decide_turn_mode(21, false, false, false, true),
            TurnMode::StepNudge
        );
        // Context and deadline exhaustion still outrank a pending step check.
        assert_eq!(
            decide_turn_mode(21, false, true, false, true),
            TurnMode::WrapUp(WrapUpReason::Context)
        );
        assert_eq!(
            decide_turn_mode(21, false, false, true, true),
            TurnMode::WrapUp(WrapUpReason::Deadline)
        );
    }

    /// The collision case, and the reason this is a function rather than an
    /// `if/else if`: offering `request_more_steps` on the same request that
    /// withdraws every tool is incoherent, and granting 20 more *steps* is a
    /// non-answer when the exhausted resource is *context*.
    #[test]
    fn context_exhaustion_outranks_the_step_nudge() {
        assert_eq!(
            decide_turn_mode(20, false, true, false, false),
            TurnMode::WrapUp(WrapUpReason::Context)
        );
    }

    /// No `step > 0` guard: a provider whose real window is smaller than the
    /// daemon-wide budget can be over the reserve before any tool has run, and
    /// suppressing the valve there would hand the provider the request that
    /// 400s instead.
    #[test]
    fn the_valve_can_fire_before_any_tool_has_run() {
        assert_eq!(
            decide_turn_mode(0, false, true, false, false),
            TurnMode::WrapUp(WrapUpReason::Context)
        );
    }

    /// Once issued, it never re-issues — the latch behind the unconditional
    /// `break`. (Dead in practice because the break ends the turn; it pins the
    /// latch's meaning against a later refactor that removes the break.)
    #[test]
    fn the_latch_prevents_a_second_wrap_up() {
        assert_eq!(
            decide_turn_mode(7, true, true, false, false),
            TurnMode::Normal
        );
        assert_eq!(
            decide_turn_mode(20, true, true, false, false),
            TurnMode::StepNudge
        );
    }

    /// Running out of time outranks running out of context, which outranks the
    /// step nudge. The ordering is the point: a turn out of context can be
    /// continued in a fresh one, but a delegate out of time is about to be
    /// killed by the orchestrator, so the context valve's "send another
    /// message to continue" is advice it cannot take.
    #[test]
    fn the_deadline_outranks_every_other_intervention() {
        assert_eq!(
            decide_turn_mode(20, false, true, true, false),
            TurnMode::WrapUp(WrapUpReason::Deadline)
        );
        assert_eq!(
            decide_turn_mode(20, false, false, true, false),
            TurnMode::WrapUp(WrapUpReason::Deadline)
        );
        // And, like the context valve, it is reachable before any tool has
        // run: a fan-out element picked up at the tail of a spent batch has
        // essentially no budget and should write what it can rather than open
        // a tool it will be killed in the middle of.
        assert_eq!(
            decide_turn_mode(0, false, false, true, false),
            TurnMode::WrapUp(WrapUpReason::Deadline)
        );
    }

    /// A turn with no deadline at all -- every ordinary chat turn -- must be
    /// completely unaffected. The valve is for delegates, which are bounded
    /// because nobody is watching them; cutting a user off mid-answer is a
    /// worse failure than a slow one.
    #[test]
    fn a_turn_without_a_deadline_is_untouched() {
        assert_eq!(
            decide_turn_mode(5, false, false, false, false),
            TurnMode::Normal
        );
        assert_eq!(
            decide_turn_mode(20, false, false, false, false),
            TurnMode::StepNudge
        );
    }

    /// The latch covers the deadline arm too: having withdrawn every tool once
    /// and been answered, a second pass must not do it again.
    #[test]
    fn the_latch_covers_the_deadline_arm() {
        assert_eq!(
            decide_turn_mode(7, true, false, true, false),
            TurnMode::Normal
        );
    }

    /// At the 300s default the reserve is the flat two minutes -- a wrap-up
    /// reply plus both `finalize_structured` passes at the 8k-token floor.
    #[test]
    fn a_normal_budget_reserves_the_flat_figure() {
        assert_eq!(
            deadline_reserve(Duration::from_secs(300)),
            DEADLINE_WRAPUP_RESERVE
        );
        assert_eq!(
            deadline_reserve(Duration::from_secs(600)),
            DEADLINE_WRAPUP_RESERVE
        );
    }

    /// A short budget reserves a fraction instead, or the reserve would eat
    /// the run: a flat minute against a 60s delegate leaves it no time to work
    /// at all, so it would wrap up on its very first step and report nothing.
    #[test]
    fn a_short_budget_reserves_a_fraction_so_work_still_happens() {
        assert_eq!(
            deadline_reserve(Duration::from_secs(60)),
            Duration::from_secs(24)
        );
        assert_eq!(
            deadline_reserve(Duration::from_secs(30)),
            Duration::from_secs(12)
        );
        // Degenerate, but it must not panic or reserve more than exists.
        assert_eq!(deadline_reserve(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn prose_is_persisted_as_written() {
        let msg = wrapup_persist_shape("Here is the answer.", &[]);
        assert_eq!(msg["role"], "assistant");
        assert_eq!(msg["content"], "Here is the answer.");
    }

    /// A model can emit a tool call despite being offered none. Persisting it
    /// would leave `tool_calls` with no `tool` role following, which is a hard
    /// 400 on the *next* turn's first request — and this branch breaks, so
    /// there is no later iteration that could ever supply the results.
    #[test]
    fn tool_calls_are_stripped_rather_than_persisted_dangling() {
        let msg = wrapup_persist_shape("Wrapping up.", &[call("c1"), call("c2")]);
        assert!(
            msg.get("tool_calls").is_none(),
            "a wrap-up reply must never persist dangling tool_calls: {msg}"
        );
        assert_eq!(msg["content"], "Wrapping up.");
    }

    /// The case stripping makes reachable: a reply that was *only* a tool call
    /// becomes `{"content": ""}` with no `tool_calls`, which several backends
    /// reject outright on the next request.
    #[test]
    fn an_empty_reply_still_carries_content() {
        for text in ["", "   "] {
            let msg = wrapup_persist_shape(text, &[call("c1")]);
            assert!(
                !msg["content"].as_str().unwrap().trim().is_empty(),
                "empty content is rejected by several backends: {msg}"
            );
            assert!(msg.get("tool_calls").is_none());
        }
        // ...and with no tool calls either, which is the "model said nothing
        // at all" case.
        let msg = wrapup_persist_shape("", &[]);
        assert!(!msg["content"].as_str().unwrap().trim().is_empty());
    }
}

#[cfg(test)]
mod containment_order_tests {
    use super::*;
    use crate::agent::context::builder::ContextBuilder;
    use crate::agent::context::stats::SessionStats;
    use crate::agent::summarizer_chain::SummarizerChain;
    use crate::config::BigTinyConfig;
    use crate::mcp::MCPManager;

    /// Builds a real `AgentLoop` against an in-memory, migrated DB (same
    /// shape as `agent::mod::tests::test_agent`), so the full
    /// sandbox→HITL→execution ordering in `execute_one_tool_call` runs for
    /// real. Default HITL policy is `always_ask` — exactly the configuration
    /// that registered phantom pending actions before the fix.
    async fn test_loop() -> (AgentLoop, Arc<Mutex<HITLManager>>) {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        let config = BigTinyConfig::default();
        let router = Arc::new(ProviderRouter::new(config.cache.clone()));
        let mcp = Arc::new(MCPManager::new(pool.clone(), None));
        let hitl = Arc::new(Mutex::new(HITLManager::new(
            pool.clone(),
            config.hitl.clone(),
        )));
        let summarizer = Arc::new(SummarizerChain::new(
            None,
            router.clone(),
            config.summarizer.clone(),
        ));
        let context = ContextBuilder::new(
            pool.clone(),
            config.token_management.clone(),
            config.summarizer.reserve_exchanges,
        );
        let stats = SessionStats::new(pool.clone());
        let agent_loop = AgentLoop::new(
            router,
            hitl.clone(),
            mcp,
            Arc::new(DashMap::new()),
            context,
            stats,
            summarizer,
            config.summarizer.clone(),
            config.memory.clone(),
            Arc::new(PreflightCounters::new()),
            4,
            std::env::temp_dir().to_string_lossy().into_owned(),
            config.fallback.clone(),
            false,
            crate::plugins::test_plugin_host(&pool),
            config.pathway.clone(),
            crate::plugins::test_memorabilia_host(&pool),
            Arc::new(DashMap::new()),
            Arc::new(DashMap::new()),
            Arc::new(DashMap::new()),
            pool.clone(),
        );
        (agent_loop, hitl)
    }

    fn gate_catalog_config(on: bool) -> crate::decider::DeciderConfig {
        serde_json::from_value(json!({
            "url": "http://127.0.0.1:1",
            "features": {"tool_gating": on},
            "tool_groups": [
                {"name": "core", "description": "files", "tools": ["lean_file_*"], "always": true},
                {"name": "office", "description": "documents", "tools": ["lean_pdf_*"],
                 "file_types": [".pdf"]},
                {"name": "web", "description": "the web", "tools": ["lean_web_*"]},
            ],
        }))
        .unwrap()
    }

    fn gate_tools() -> Vec<ToolDefinition> {
        [
            "lean_file_read",
            "lean_pdf_read_text",
            "lean_web_search",
            "record",
        ]
        .iter()
        .map(|n| ToolDefinition {
            name: n.to_string(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
            server_id: String::new(),
        })
        .collect()
    }

    async fn gated_loop(
        p_yes: impl Fn(&str, &str) -> f32 + Send + Sync + 'static,
        fail: bool,
    ) -> (AgentLoop, sessions::SessionRow) {
        let (agent_loop, _) = test_loop().await;
        let hub = Arc::new(crate::decider::DeciderHub::new(agent_loop.pool.clone()));
        let mut backend = crate::decider::hub::testing::Scripted::yes(p_yes);
        backend.fail = fail;
        hub.install_for_test("kitty", gate_catalog_config(true), Arc::new(backend));
        let session = sessions::create_session_for_app(&agent_loop.pool, "s1", "t", "kitty")
            .await
            .unwrap();
        (agent_loop.with_decider(hub), session)
    }

    /// A new chat is offered only the groups its first message needs, plus
    /// the safety valve; ungated tools always pass; the set is recorded.
    #[tokio::test]
    async fn a_new_chat_gets_only_the_groups_it_needs() {
        let (agent_loop, session) =
            gated_loop(|group, _| if group == "office" { 0.9 } else { 0.05 }, false).await;
        let gate = agent_loop
            .compute_tool_gate(
                "s1",
                &session,
                &json!({}),
                "summarize this pdf",
                "p1",
                None,
                "kitty",
                &gate_tools(),
            )
            .await
            .expect("gating is on");
        let names: Vec<String> = gate.offered().into_iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            [
                "lean_file_read",
                "lean_pdf_read_text",
                tool_gate::LOAD_GROUP_TOOL,
                "record",
                tool_gate::USE_TOOL,
            ]
        );
        let meta = serde_json::from_str::<Value>(
            &sessions::get_session_metadata(&agent_loop.pool, "s1")
                .await
                .unwrap()
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "{}".into()),
        )
        .unwrap();
        let stored = tool_gate::GateState::read(&meta).unwrap();
        assert_eq!(stored.groups.iter().collect::<Vec<_>>(), ["office"]);
        assert_eq!(stored.provider, "p1");
    }

    /// An attached file's type loads its group even when the model says no.
    #[tokio::test]
    async fn an_attached_file_loads_its_group_whatever_the_model_says() {
        let (agent_loop, session) = gated_loop(|_, _| 0.0, false).await;
        let msg = "Files provided by the user:\n- C:\\Users\\a\\Report.PDF\n\nWhat does it conclude?";
        let gate = agent_loop
            .compute_tool_gate(
                "s1",
                &session,
                &json!({}),
                msg,
                "p1",
                None,
                "kitty",
                &gate_tools(),
            )
            .await
            .unwrap();
        let groups = gate.state.lock().unwrap().groups.clone();
        assert_eq!(groups.into_iter().collect::<Vec<_>>(), ["office"]);
    }

    /// With the decision model down, a new chat is offered everything and
    /// nothing is recorded.
    #[tokio::test]
    async fn an_unreachable_model_offers_everything_and_records_nothing() {
        let (agent_loop, session) = gated_loop(|_, _| 0.0, true).await;
        let gate = agent_loop
            .compute_tool_gate(
                "s1",
                &session,
                &json!({}),
                "hi",
                "p1",
                None,
                "kitty",
                &gate_tools(),
            )
            .await;
        assert!(gate.is_none());
        let meta = serde_json::from_str::<Value>(
            &sessions::get_session_metadata(&agent_loop.pool, "s1")
                .await
                .unwrap()
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "{}".into()),
        )
        .unwrap();
        assert!(tool_gate::GateState::read(&meta).is_none());
    }

    /// The safety valve loads a group mid-turn and marks the list for a
    /// rebuild; calling a withheld tool directly loads its group too.
    #[tokio::test]
    async fn the_safety_valve_and_hidden_calls_load_groups() {
        let (mut agent_loop, session) = gated_loop(|_, _| 0.0, false).await;
        let gate = agent_loop
            .compute_tool_gate(
                "s1",
                &session,
                &json!({}),
                "hi",
                "p1",
                None,
                "kitty",
                &gate_tools(),
            )
            .await
            .unwrap();
        assert!(gate.state.lock().unwrap().groups.is_empty());
        agent_loop.gate = Some(Arc::new(gate));
        let (tx, _rx) = mpsc::unbounded_channel::<SSEEvent>();
        let sink = dashmap::DashMap::new();
        let out = agent_loop
            .execute_one_tool_call(
                "s1",
                "c1".into(),
                tool_gate::LOAD_GROUP_TOOL.into(),
                json!({"group": "web"}),
                &[],
                Arc::new(Semaphore::new(1)),
                &tx,
                &sink,
            )
            .await;
        assert!(out.contains("lean_web_search"), "{out}");
        let gate = agent_loop.gate.as_ref().unwrap();
        assert!(gate.dirty.load(std::sync::atomic::Ordering::SeqCst));
        assert!(gate.offered().iter().any(|t| t.name == "lean_web_search"));
        let meta = serde_json::from_str::<Value>(
            &sessions::get_session_metadata(&agent_loop.pool, "s1")
                .await
                .unwrap()
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "{}".into()),
        )
        .unwrap();
        assert!(tool_gate::GateState::read(&meta)
            .unwrap()
            .groups
            .contains("web"));
    }

    /// On a server that re-reads slowly, a chat under way keeps its tool list:
    /// the group's definitions come back as text, its tools run through
    /// `use_tool`, and it joins the list once the chat is compacted.
    #[tokio::test]
    async fn a_slow_server_gets_the_definitions_instead_of_a_new_list() {
        use crate::config::ProviderConfig;
        use crate::storage::usage;
        let (mut agent_loop, session) = gated_loop(|_, _| 0.0, false).await;
        let config = ProviderConfig {
            hosted: Some(false),
            ..Default::default()
        };
        agent_loop.router.register_openai("p1", config);
        let pool = agent_loop.pool.clone();
        for role in ["user", "assistant"] {
            sqlx::query("INSERT INTO messages (session_id, role, content) VALUES ('s1', ?, 'x')")
                .bind(role)
                .execute(&pool)
                .await
                .unwrap();
        }
        let row = usage::UsageRow {
            provider_id: "p1".into(),
            prompt_tokens: 60_000,
            ..Default::default()
        };
        usage::insert(&pool, "s1", &row).await.unwrap();
        let state = tool_gate::GateState {
            provider: "p1".into(),
            ..Default::default()
        };
        let meta = |s: &tool_gate::GateState| json!({ tool_gate::META_KEY: s.to_value() });
        let gate = agent_loop
            .compute_tool_gate(
                "s1",
                &session,
                &meta(&state),
                "hi",
                "p1",
                None,
                "kitty",
                &gate_tools(),
            )
            .await
            .unwrap();
        let listed =
            |g: &TurnGate| -> Vec<String> { g.offered().into_iter().map(|t| t.name).collect() };
        let before = listed(&gate);
        agent_loop.gate = Some(Arc::new(gate));
        let (tx, _rx) = mpsc::unbounded_channel::<SSEEvent>();
        let sink = dashmap::DashMap::new();
        let out = agent_loop
            .execute_one_tool_call(
                "s1",
                "c1".into(),
                tool_gate::LOAD_GROUP_TOOL.into(),
                json!({"group": "web"}),
                &[],
                Arc::new(Semaphore::new(1)),
                &tx,
                &sink,
            )
            .await;
        assert!(out.contains(r#""tool":"lean_web_search""#), "{out}");
        assert!(out.contains(tool_gate::USE_TOOL), "{out}");
        let gate = agent_loop.gate.clone().unwrap();
        assert!(!gate.dirty.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(listed(&gate), before);
        let called = [json!({"role": "assistant", "tool_calls": [
            {"id": "1", "function": {"name": "lean_web_search", "arguments": {}}}
        ]})];
        let sent = gate.as_written(&called).unwrap();
        assert_eq!(
            sent[0]["tool_calls"][0]["function"]["name"],
            tool_gate::USE_TOOL
        );

        // Compacted since: the prompt is new anyway, so the group is listed.
        let state = gate.state.lock().unwrap().clone();
        assert!(state.called.contains("web") && !state.groups.contains("web"));
        let mut session = session;
        session.compacted_through_rowid = 5;
        let gate = agent_loop
            .compute_tool_gate(
                "s1",
                &session,
                &meta(&state),
                "hi",
                "p1",
                None,
                "kitty",
                &gate_tools(),
            )
            .await
            .unwrap();
        assert!(listed(&gate).contains(&"lean_web_search".to_string()));
        assert!(gate.state.lock().unwrap().called.is_empty());
    }

    /// Regression: the write-class containment hard-deny used to run AFTER
    /// `check_tool_call_with_rules`, whose `always_ask` side effect had
    /// already registered a pending action — the call was then denied
    /// without a HitlPause, leaving a phantom entry in the
    /// pending-approvals API for ~1h. The containment check now runs first,
    /// so no pending action is ever created for a denied write.
    #[tokio::test]
    async fn write_tool_containment_deny_creates_no_pending_action() {
        let (agent_loop, hitl) = test_loop().await;
        let (tx, _rx) = mpsc::unbounded_channel::<SSEEvent>();
        let sink = dashmap::DashMap::new();
        let result = agent_loop
            .execute_one_tool_call(
                "sess-1",
                "tc-1".to_string(),
                "lean_file_write".to_string(),
                json!({"path": "/etc/evil.txt", "content": "x"}),
                &["/allowed".to_string()],
                Arc::new(Semaphore::new(1)),
                &tx,
                &sink,
            )
            .await;
        assert!(
            result.contains("denied"),
            "the out-of-dir write is hard-denied: {result}"
        );
        assert!(
            hitl.lock().await.get_pending_approvals("sess-1").is_empty(),
            "no phantom pending action may be registered"
        );
    }

    /// The mirror case: an in-dir write still reaches the HITL layer
    /// (always_ask → a real pending action with a HitlPause event).
    #[tokio::test]
    async fn write_tool_inside_allowed_dirs_still_goes_through_hitl() {
        let (agent_loop, hitl) = test_loop().await;
        let (tx, mut rx) = mpsc::unbounded_channel::<SSEEvent>();
        let agent_loop = Arc::new(agent_loop);
        let al = agent_loop.clone();
        let handle = tokio::spawn(async move {
            let sink = dashmap::DashMap::new();
            al.execute_one_tool_call(
                "sess-1",
                "tc-1".to_string(),
                "lean_file_write".to_string(),
                json!({"path": "/allowed/ok.txt", "content": "x"}),
                &["/allowed".to_string()],
                Arc::new(Semaphore::new(1)),
                &tx,
                &sink,
            )
            .await
        });
        // Wait for the HitlPause, then approve via the manager directly.
        let mut action_id = None;
        while let Some(ev) = rx.recv().await {
            if ev.event_type == SSEEventType::HitlPause {
                action_id = ev.action_id;
                break;
            }
        }
        let action_id = action_id.expect("a HitlPause with an action_id must arrive");
        {
            let mut hitl = hitl.lock().await;
            hitl.record_decision(&action_id, "allow", None);
        }
        // Wake the paused call the way `Agent::resolve_approval` would.
        if let Some((_, notify)) = agent_loop.hitl_notifies.remove(&action_id) {
            notify.notify_one();
        }
        let result = handle.await.unwrap();
        // The tool itself doesn't exist (no MCP servers registered), but the
        // call must have gotten PAST the HITL gate — an "unknown tool"
        // execution error, not a denial.
        assert!(
            !result.contains("denied"),
            "an approved in-dir write must not be denied: {result}"
        );
    }

    /// What one call came to under a policy: the pause it raised, or its
    /// result. The session's only folder is `ours`.
    async fn call_under(
        agent_loop: &AgentLoop,
        tool: &str,
        args: Value,
    ) -> Result<String, Box<SSEEvent>> {
        let (tx, mut rx) = mpsc::unbounded_channel::<SSEEvent>();
        let sink = dashmap::DashMap::new();
        let dirs = [access_ours()];
        let call = agent_loop.execute_one_tool_call(
            "s1",
            "tc-1".to_string(),
            tool.to_string(),
            args,
            &dirs,
            Arc::new(Semaphore::new(1)),
            &tx,
            &sink,
        );
        let paused = async {
            loop {
                match rx.recv().await {
                    Some(ev) if ev.event_type == SSEEventType::HitlPause => return ev,
                    Some(_) => {}
                    None => std::future::pending::<()>().await,
                }
            }
        };
        tokio::select! {
            result = call => Ok(result),
            ev = paused => Err(Box::new(ev)),
        }
    }

    fn access_ours() -> String {
        if cfg!(windows) { "C:/chat" } else { "/chat" }.to_string()
    }

    /// A loop whose app (`kitty`) approves safe calls itself, with `levels`.
    async fn loop_with_access(levels: Value) -> AgentLoop {
        let (mut agent_loop, _) = test_loop().await;
        sessions::create_session_for_app(&agent_loop.pool, "s1", "t", "kitty")
            .await
            .unwrap();
        let policies = Arc::new(crate::agent::approval_policy::ApprovalPolicies::new(
            agent_loop.pool.clone(),
        ));
        policies
            .set(
                "kitty",
                Some(crate::agent::approval_policy::ApprovalPolicyConfig {
                    auto_allow: true,
                    shell_sensitive_pattern: Some(r"\bshutdown\b".into()),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        agent_loop.approval_policies = Some(policies);
        agent_loop.shell_scope = Some(shell_policy::Scope {
            write: vec![access_ours()],
            protected: vec![format!("{}-secret", access_ours())],
            ..Default::default()
        });
        agent_loop.access = bigtiny2_protocol::AccessPolicy::from_value(&json!({
            "levels": levels, "servers_default": "off", "servers": {"ext-ask": "ask"},
            "scope": "prov",
        }));
        agent_loop
    }

    fn elsewhere(name: &str) -> String {
        if cfg!(windows) {
            format!("C:/elsewhere/{name}")
        } else {
            format!("/elsewhere/{name}")
        }
    }

    /// Off refuses and registers nothing; ask pauses with the capability
    /// named; on runs, and none of it needs the write hard-deny to have been
    /// met first.
    #[tokio::test]
    async fn a_file_outside_follows_the_provider_s_level() {
        let args = json!({"path": elsewhere("a.txt"), "content": "x"});
        for (level, tool) in [("off", "lean_file_write"), ("off", "lean_file_read")] {
            let l = loop_with_access(json!({"read_files": level, "write_files": level})).await;
            let out = call_under(&l, tool, args.clone()).await.unwrap();
            assert!(out.contains("switched") && out.contains("off"), "{out}");
            assert!(l.hitl.lock().await.get_pending_approvals("s1").is_empty());
        }
        let l = loop_with_access(json!({"read_files": "off", "write_files": "ask"})).await;
        let ev = call_under(&l, "lean_file_write", args.clone())
            .await
            .unwrap_err();
        assert_eq!(ev.access.as_deref(), Some("write_files"));
        assert!(
            ev.escalated,
            "a path outside is agreed to one call at a time"
        );
        let l = loop_with_access(json!({"write_files": "on"})).await;
        let out = call_under(&l, "lean_file_write", args).await.unwrap();
        assert!(out.contains("Unknown tool"), "it ran: {out}");
        // The protected folder asks all the same.
        let args = json!({"path": format!("{}-secret/k", access_ours()), "content": "x"});
        let ev = call_under(&l, "lean_file_write", args).await.unwrap_err();
        assert!(ev.escalated && ev.reason.unwrap().contains("protected"));
    }

    /// `~/x` is not a folder named `~` inside the chat's.
    #[tokio::test]
    async fn a_home_relative_path_is_outside() {
        let l = loop_with_access(json!({"read_files": "off"})).await;
        let out = call_under(&l, "lean_file_read", json!({"path": "~/.ssh/id_rsa"}))
            .await
            .unwrap();
        assert!(out.contains("switched"), "{out}");
    }

    #[tokio::test]
    async fn running_a_script_in_the_folder_follows_its_own_level() {
        let shell = |c: &str| json!({"command": c, "cwd": access_ours()});
        let l = loop_with_access(json!({"change_files": "off", "read_files": "on"})).await;
        let out = call_under(&l, "lean_shell", shell("python a.py"))
            .await
            .unwrap();
        assert!(out.contains("Move / delete / execute"), "{out}");
        // A plain write in the folder is not what the level is about.
        let out = call_under(&l, "lean_shell", shell("mkdir out"))
            .await
            .unwrap();
        assert!(out.contains("Unknown tool"), "{out}");

        let l = loop_with_access(json!({"change_files": "ask"})).await;
        let ev = call_under(&l, "lean_shell", shell("python a.py"))
            .await
            .unwrap_err();
        assert_eq!(ev.access.as_deref(), Some("change_files"));
        assert!(!ev.escalated, "the answer may be saved");
        // Saved for every provider before there were levels, or for another
        // provider: neither is this one's answer.
        for scope in [None, Some("other")] {
            hitl_rules::upsert_rule(&l.pool, "kitty", "lean_shell", None, "always_allow", scope)
                .await
                .unwrap();
            assert!(call_under(&l, "lean_shell", shell("python a.py"))
                .await
                .is_err());
        }
        hitl_rules::upsert_rule(
            &l.pool,
            "kitty",
            "lean_shell",
            Some(r#""command":\s*"python a"#),
            "always_allow",
            Some("prov"),
        )
        .await
        .unwrap();
        let out = call_under(&l, "lean_shell", shell("python a.py"))
            .await
            .unwrap();
        assert!(out.contains("Unknown tool"), "{out}");
        assert!(
            call_under(&l, "lean_shell", shell("python a.py & del b.txt"))
                .await
                .is_err(),
            "the saved answer is for the command alone"
        );
    }

    /// On clears the folder check, not the app's list of dangerous commands.
    #[tokio::test]
    async fn a_dangerous_command_asks_even_when_everything_is_on() {
        let mut l = loop_with_access(json!({})).await;
        l.access = Some(bigtiny2_protocol::AccessPolicy::uniform(
            bigtiny2_protocol::Level::On,
        ));
        let shell = |c: &str| json!({"command": c, "cwd": access_ours()});
        let out = call_under(&l, "lean_shell", shell("python a.py"))
            .await
            .unwrap();
        assert!(out.contains("Unknown tool"), "{out}");
        assert!(call_under(&l, "lean_shell", shell("shutdown /s"))
            .await
            .is_err());
        assert!(
            call_under(&l, "propose_schedule", json!({"title": "x"}))
                .await
                .is_err(),
            "a plan is always the user's to approve"
        );
    }

    #[tokio::test]
    async fn an_external_server_follows_its_own_level() {
        let l = loop_with_access(json!({"read_files": "on"})).await;
        l.mcp
            .register_for_test("ext-ask", Some("kitty"), &["ask_tool"]);
        l.mcp
            .register_for_test("ext-new", Some("kitty"), &["new_tool"]);
        l.mcp.register_for_test("own", Some("kitty"), &["own_tool"]);
        l.mcp.mark_bundled_for_test("own");
        let ev = call_under(&l, "ask_tool", json!({})).await.unwrap_err();
        assert_eq!(ev.access.as_deref(), Some("server:ext-ask"));
        let out = call_under(&l, "new_tool", json!({})).await.unwrap();
        assert!(out.contains("MCP server"), "{out}");
        assert!(call_under(&l, "own_tool", json!({})).await.is_ok());
    }

    /// Nobody can answer for a specialist, so ask is off.
    #[tokio::test]
    async fn an_unattended_run_is_refused_what_must_be_asked() {
        let mut l = loop_with_access(json!({"change_files": "ask"})).await;
        l.hitl_auto_reject = true;
        l.tool_allow = Some(["lean_shell".to_string()].into());
        let args = json!({"command": "python a.py", "cwd": access_ours()});
        let out = call_under(&l, "lean_shell", args).await.unwrap();
        assert!(out.contains("requires human approval"), "{out}");
    }

    /// Run one call to `tool`, answer its HitlPause with `decision` and
    /// `message`, and return the call's result.
    async fn answer_pause(tool: &str, decision: &str, message: Option<&str>) -> String {
        let (agent_loop, hitl) = test_loop().await;
        let (tx, mut rx) = mpsc::unbounded_channel::<SSEEvent>();
        let agent_loop = Arc::new(agent_loop);
        let al = agent_loop.clone();
        let tool = tool.to_string();
        let handle = tokio::spawn(async move {
            let sink = dashmap::DashMap::new();
            al.execute_one_tool_call(
                "sess-1",
                "tc-1".to_string(),
                tool,
                json!({"title": "plan"}),
                &[],
                Arc::new(Semaphore::new(1)),
                &tx,
                &sink,
            )
            .await
        });
        let mut action_id = None;
        while let Some(ev) = rx.recv().await {
            if ev.event_type == SSEEventType::HitlPause {
                action_id = ev.action_id;
                break;
            }
        }
        let action_id = action_id.expect("a HitlPause must arrive");
        hitl.lock().await.record_decision(&action_id, decision, message);
        if let Some((_, notify)) = agent_loop.hitl_notifies.remove(&action_id) {
            notify.notify_one();
        }
        let result = handle.await.unwrap();
        // The resolution carries the message for clients.
        let mut resolved_reason = None;
        while let Ok(ev) = rx.try_recv() {
            if ev.event_type == SSEEventType::HitlResolved {
                resolved_reason = ev.reason;
            }
        }
        assert_eq!(resolved_reason.as_deref(), message.map(str::trim));
        result
    }

    /// `revise` does not run the tool: the user's words come back as the
    /// result, not as an error, so the model revises and calls again.
    #[tokio::test]
    async fn a_revise_answer_returns_the_users_words_without_running_the_tool() {
        let result =
            answer_pause("propose_schedule", "revise", Some(" every weekday instead ")).await;
        assert!(result.contains("every weekday instead"), "{result}");
        assert!(result.contains("call propose_schedule again"), "{result}");
        assert!(!result.contains("error"), "the tool must not have run: {result}");
    }

    #[tokio::test]
    async fn a_reject_with_a_reason_passes_the_reason_on() {
        let result = answer_pause("propose_schedule", "reject", Some("not now")).await;
        assert!(result.contains("denied by the user: not now"), "{result}");
    }

    /// An always-ask tool is a question for the user, so an unattended run
    /// whose `tool_allow` names it still cannot answer it for them.
    #[tokio::test]
    async fn an_unattended_run_cannot_answer_an_always_ask_tool() {
        let (mut agent_loop, hitl) = test_loop().await;
        agent_loop.hitl_auto_reject = true;
        agent_loop.tool_allow = Some(["propose_schedule".to_string()].into_iter().collect());
        let (tx, _rx) = mpsc::unbounded_channel::<SSEEvent>();
        let sink = dashmap::DashMap::new();
        let result = agent_loop
            .execute_one_tool_call(
                "sess-1",
                "tc-1".to_string(),
                "propose_schedule".to_string(),
                json!({}),
                &[],
                Arc::new(Semaphore::new(1)),
                &tx,
                &sink,
            )
            .await;
        assert!(result.contains("requires human approval"), "{result}");
        assert!(hitl.lock().await.get_pending_approvals("sess-1").is_empty());
    }

    /// #1 regression: a mid-stream transient-error delta (`error_type ==
    /// "request"`, the shape the parsers emit on a dropped connection, idle
    /// timeout, or SSE `error` event) must fail the attempt as a
    /// `ProviderError::Request` so the caller's retry/failover block handles
    /// it — not fall through as an empty `finish_reason:"error"` that
    /// triggered unbounded step-retries.
    #[tokio::test]
    async fn process_stream_surfaces_a_mid_stream_error_delta_as_a_provider_error() {
        let (agent_loop, _hitl) = test_loop().await;
        let (tx, _rx) = mpsc::unbounded_channel::<SSEEvent>();
        let stream: Pin<Box<dyn Stream<Item = Delta> + Send>> =
            Box::pin(futures::stream::iter(vec![Delta {
                reasoning_blocks: None,
                role: "assistant".into(),
                content: None,
                reasoning: None,
                tool_calls: None,
                finish_reason: Some("error".into()),
                usage: None,
                error_type: Some("request".into()),
            }]));
        let result = agent_loop.process_stream(stream, &tx).await;
        match result {
            Err(ProviderError::Request { .. }) => {}
            other => panic!("expected ProviderError::Request, got {other:?}"),
        }
    }

    /// #1 regression (mirror): even after content was already streamed, a
    /// trailing transient-error delta must still fail the attempt — partial
    /// content must never be persisted as if the turn succeeded.
    #[tokio::test]
    async fn process_stream_errors_out_even_after_partial_content() {
        let (agent_loop, _hitl) = test_loop().await;
        let (tx, _rx) = mpsc::unbounded_channel::<SSEEvent>();
        let stream: Pin<Box<dyn Stream<Item = Delta> + Send>> =
            Box::pin(futures::stream::iter(vec![
                Delta {
                    reasoning_blocks: None,
                    role: "assistant".into(),
                    content: Some("partial reply".into()),
                    reasoning: None,
                    tool_calls: None,
                    finish_reason: None,
                    usage: None,
                    error_type: None,
                },
                Delta {
                    reasoning_blocks: None,
                    role: "assistant".into(),
                    content: None,
                    reasoning: None,
                    tool_calls: None,
                    finish_reason: Some("error".into()),
                    usage: None,
                    error_type: Some("request".into()),
                },
            ]));
        let result = agent_loop.process_stream(stream, &tx).await;
        assert!(result.is_err(), "a mid-stream error must fail the attempt");
    }

    /// A clean stream still succeeds and returns the accumulated chunks.
    #[tokio::test]
    async fn process_stream_returns_ok_for_a_clean_stream() {
        let (agent_loop, _hitl) = test_loop().await;
        let (tx, _rx) = mpsc::unbounded_channel::<SSEEvent>();
        let stream: Pin<Box<dyn Stream<Item = Delta> + Send>> =
            Box::pin(futures::stream::iter(vec![Delta {
                reasoning_blocks: None,
                role: "assistant".into(),
                content: Some("hello".into()),
                reasoning: None,
                tool_calls: None,
                finish_reason: Some("stop".into()),
                usage: None,
                error_type: None,
            }]));
        let (content_buf, tool_calls, finish_reason, _usage, _timing) = agent_loop
            .process_stream(stream, &tx)
            .await
            .expect("a clean stream must succeed");
        assert_eq!(content_buf, "hello");
        assert!(tool_calls.is_empty());
        assert_eq!(finish_reason.as_deref(), Some("stop"));
    }
}

#[cfg(test)]
mod specialists_toggle_tests {
    use super::*;

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.to_string(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
            server_id: "s".to_string(),
        }
    }

    fn names(tools: &[ToolDefinition]) -> Vec<&str> {
        tools.iter().map(|t| t.name.as_str()).collect()
    }

    /// The per-chat switch, off: the three delegate tools are not offered at
    /// all, and nothing else is touched.
    #[test]
    fn a_chat_with_specialists_off_is_never_offered_the_delegate_tools() {
        let mut tools = vec![
            tool("lean_file_read"),
            tool("call_specialist"),
            tool("await_specialists"),
            tool("list_specialists"),
            tool("lean_web_search"),
        ];
        let off = json!({"specialists_disabled": true});
        assert_eq!(withhold_specialist_tools(&mut tools, &off), 3);
        assert_eq!(names(&tools), ["lean_file_read", "lean_web_search"]);
        assert!(specialists_disabled(&off));
    }

    /// `debate_order` appears only once the chat has armed a debate, and then
    /// stays (the tool list only grows).
    #[test]
    fn the_debate_tool_waits_for_a_chats_first_debate() {
        let fresh = || vec![tool("call_specialist"), tool("debate_order")];
        let mut tools = fresh();
        assert_eq!(withhold_debate_tool(&mut tools, &json!({})), 1);
        assert_eq!(names(&tools), ["call_specialist"]);

        let mut tools = fresh();
        assert_eq!(
            withhold_debate_tool(&mut tools, &json!({"debate_used": true})),
            0
        );
        assert_eq!(tools.len(), 2);

        // Specialists off for the chat outranks it: the debate tool is one of
        // the specialist tools.
        let mut tools = fresh();
        let off = json!({"debate_used": true, "specialists_disabled": true});
        withhold_debate_tool(&mut tools, &off);
        assert_eq!(withhold_specialist_tools(&mut tools, &off), 2);
    }

    /// Default on: absent, `false`, or anything that is not literally `true`
    /// leaves the tool list alone.
    #[test]
    fn specialists_stay_on_unless_the_chat_switched_them_off() {
        for meta in [
            json!({}),
            json!({"specialists_disabled": false}),
            json!({"specialists_disabled": "true"}),
            json!({"specialists_disabled": null}),
        ] {
            let mut tools = vec![tool("call_specialist"), tool("lean_file_read")];
            assert_eq!(withhold_specialist_tools(&mut tools, &meta), 0, "{meta}");
            assert_eq!(tools.len(), 2);
        }
    }

    #[test]
    fn shown_item_ids_are_read_back_from_stored_blocks() {
        let block = "## Relevant memory\nIndex:\n- [p_7cf53b5a0652802d7807bb9f] A — conf 0.34\n\
                     - [p_dec788b1e5a5a44ca3f9c4fa] B\n[A documented counter-view]\n[p_short] x";
        assert_eq!(
            memorabilia_item_ids(block),
            ["p_7cf53b5a0652802d7807bb9f", "p_dec788b1e5a5a44ca3f9c4fa"]
        );
    }

    #[test]
    fn engagement_needs_the_move_and_the_topic() {
        let signal = adaptive_pathway::engine::FiredSignal {
            kind: "challenge",
            about: "Thinks remote work beats the office.".into(),
        };
        assert!(detect_signal_engagement(
            &signal,
            "Here is the plan. On the other hand, the case against remote work is that office \
             collaboration catches problems early."
        ));
        // The move without the topic, or the topic without the move.
        assert!(!detect_signal_engagement(&signal, "On the other hand, the recipe needs salt."));
        assert!(!detect_signal_engagement(&signal, "Remote work suits you; the office is optional."));
        // A stray question mark is not engaging a tension.
        let tension = adaptive_pathway::engine::FiredSignal {
            kind: "tension",
            about: "Earlier: \"likes short answers\". Also: \"asks for detail\".".into(),
        };
        assert!(!detect_signal_engagement(&tension, "Shall I continue?"));
    }
}

#[cfg(test)]
mod tool_cap_tests {
    use super::{tool_cap_refusal, tool_cap_refusals};

    #[test]
    fn no_cap_refuses_nothing_but_still_counts() {
        let mut used = 0;
        assert_eq!(
            tool_cap_refusals(&[true, true, true], None, &mut used),
            [false; 3]
        );
        assert_eq!(used, 3);
    }

    #[test]
    fn a_parallel_batch_runs_its_first_calls_and_refuses_the_rest() {
        let mut used = 0;
        assert_eq!(
            tool_cap_refusals(&[true, true, true], Some(2), &mut used),
            [false, false, true]
        );
        assert_eq!(used, 2);
    }

    #[test]
    fn the_count_carries_across_steps_of_a_turn() {
        let mut used = 0;
        assert_eq!(tool_cap_refusals(&[true], Some(2), &mut used), [false]);
        assert_eq!(
            tool_cap_refusals(&[true, true], Some(2), &mut used),
            [false, true]
        );
        assert_eq!(tool_cap_refusals(&[true], Some(2), &mut used), [true]);
    }

    #[test]
    fn a_cap_of_zero_refuses_every_call() {
        let mut used = 0;
        assert_eq!(
            tool_cap_refusals(&[true, true], Some(0), &mut used),
            [true, true]
        );
        assert_eq!(used, 0);
    }

    #[test]
    fn calls_that_cannot_reach_a_tool_neither_count_nor_are_refused() {
        let mut used = 0;
        assert_eq!(
            tool_cap_refusals(&[false, true, false, true], Some(1), &mut used),
            [false, false, false, true]
        );
        assert_eq!(used, 1);
    }

    /// The exact words the Harness's refusal reached the model with
    /// (`trainer/bigtiny.py` denial message behind the engine's denial prefix).
    #[test]
    fn the_refusal_matches_the_harness_word_for_word() {
        assert_eq!(
            tool_cap_refusal("lean_web_search", 5),
            "Tool lean_web_search was denied by the user: Tool-call budget reached (5/5). \
             Stop searching and complete your response now using the evidence already retrieved."
        );
    }
}

//! Per-chat tool sets that keep the prompt cache warm.
//!
//! An app with a decision model and `tool_gating` on supplies a catalog of
//! tool groups (`decider::ToolGroup`). Each chat is offered only the groups it
//! needs — fewer schemas is what lets a small model pick the right tool — but
//! the tool list sits at the very front of the prompt, so changing it costs a
//! full prompt-cache miss. Hence the rules (see `prompt_determinism.md`):
//!
//! 1. **Decide once, then only grow.** A new chat's set is decided from its
//!    first message. Later turns ask only about groups not yet loaded, at a
//!    higher bar, and never remove one. Each addition is one miss.
//! 2. **Shrink only when the cache is already cold**: the chat has been
//!    compacted since the set was decided (the prompt head was rewritten
//!    anyway), it has been idle past the cache lifetime, or it moved to
//!    another provider.
//!
//! 3. **On a server that re-reads slowly, do not grow at all**
//!    (`provider::cache_cost`: measured, not configured). There a group loads
//!    by returning its tools' definitions as the loader's result, at the end
//!    of the prompt, and they are called through `use_tool`, which is always
//!    listed. The engine turns such a call into the real one before anything
//!    looks at it, and back again only in what the model is sent. The group
//!    joins the list at the next cold moment. An idle chat is not a cold one
//!    on a server the user runs, whose cache has no time limit.
//!
//! When the decision model can't answer, nothing changes: a chat with a set
//! keeps it, and a chat without one gets every tool and records nothing — so
//! the first real decision for a chat already under way waits for a cold
//! moment instead of shrinking a warm prefix.
//!
//! This module is the policy, pure; the loop does the I/O.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::decider::{Answers, Question, ToolGroup};
use crate::models::mcp::ToolDefinition;

/// Session-metadata key holding a chat's [`GateState`].
pub const META_KEY: &str = "tool_gate";

/// The loop-only tool a model calls to load a group it was not offered.
pub const LOAD_GROUP_TOOL: &str = "load_tool_group";

/// Calls a tool of a group that was loaded without changing the tool list.
pub const USE_TOOL: &str = "use_tool";

/// What the gate decided for a chat, kept in its metadata.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GateState {
    /// Loaded groups, sorted.
    pub groups: BTreeSet<String>,
    /// Groups the model may call through [`USE_TOOL`], which are not in the
    /// tool list. They join `groups` at the next cold moment.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub called: BTreeSet<String>,
    /// `compacted_through_rowid` when the set was last decided from scratch.
    pub compacted: i64,
    /// The provider the set was decided on.
    pub provider: String,
    /// Bumped whenever the set is re-decided (and so may shrink).
    pub epoch: u32,
}

impl GateState {
    pub fn read(metadata: &Value) -> Option<Self> {
        serde_json::from_value(metadata.get(META_KEY)?.clone()).ok()
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Why a decision runs from scratch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColdReason {
    NewChat,
    Compacted,
    Idle,
    ProviderChanged,
}

/// What this turn may do with the tool set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moment {
    /// Decide the whole set; it may shrink.
    Cold(ColdReason),
    /// Only add groups.
    Warm,
    /// A chat already under way with no recorded set (the decision model was
    /// unavailable when it started): offer everything, ask nothing, until a
    /// cold moment comes.
    Waiting,
}

/// The facts about a chat this turn that decide its [`Moment`].
#[derive(Debug, Clone)]
pub struct Situation<'a> {
    pub state: Option<&'a GateState>,
    /// Whether the chat has any messages before this turn's.
    pub has_history: bool,
    pub compacted_now: i64,
    pub provider_now: &'a str,
    /// Time since the chat's last stored message, if known.
    pub idle: Option<Duration>,
    pub cache_ttl: Duration,
    /// The provider's cache does not expire, and losing it is costly.
    pub keeps_cache: bool,
}

pub fn moment(s: &Situation<'_>) -> Moment {
    let idle_past_ttl = !s.keeps_cache && s.idle.is_some_and(|i| i >= s.cache_ttl);
    match s.state {
        None if !s.has_history => Moment::Cold(ColdReason::NewChat),
        None if idle_past_ttl => Moment::Cold(ColdReason::Idle),
        None => Moment::Waiting,
        Some(st) if st.provider != s.provider_now => Moment::Cold(ColdReason::ProviderChanged),
        Some(st) if s.compacted_now > st.compacted => Moment::Cold(ColdReason::Compacted),
        Some(_) if idle_past_ttl => Moment::Cold(ColdReason::Idle),
        Some(_) => Moment::Warm,
    }
}

/// The groups the gate may leave out (not `always`).
pub fn gateable(catalog: &[ToolGroup]) -> Vec<&ToolGroup> {
    catalog.iter().filter(|g| !g.always).collect()
}

/// The gated group a tool belongs to, if any. A tool also matched by an
/// `always` group is never gated.
pub fn group_of<'a>(catalog: &'a [ToolGroup], tool: &str) -> Option<&'a ToolGroup> {
    if catalog.iter().any(|g| g.always && g.matches(tool)) {
        return None;
    }
    catalog.iter().find(|g| !g.always && g.matches(tool))
}

/// The gateable groups an attached file's type loads outright, whatever the
/// decision model says. `files` are paths or file names.
pub fn groups_for_files<'a>(
    catalog: &[ToolGroup],
    files: impl IntoIterator<Item = &'a str> + Clone,
) -> BTreeSet<String> {
    gateable(catalog)
        .into_iter()
        .filter(|g| files.clone().into_iter().any(|f| g.takes_file(f)))
        .map(|g| g.name.clone())
        .collect()
}

/// One yes/no question per group, named by the group.
pub fn questions<'a>(groups: impl IntoIterator<Item = &'a ToolGroup>) -> Vec<(String, Question)> {
    groups
        .into_iter()
        .map(|g| {
            (
                g.name.clone(),
                Question::yes_no(format!(
                    "Will answering this request need tools for {}?",
                    g.description
                )),
            )
        })
        .collect()
}

/// A from-scratch decision: every gateable group the model rates at or above
/// `threshold`. A group it gave no answer for is loaded — a missing tool costs
/// more than an extra one.
pub fn decide_cold(catalog: &[ToolGroup], answers: &Answers, threshold: f32) -> BTreeSet<String> {
    gateable(catalog)
        .into_iter()
        .filter(|g| {
            answers
                .get(&g.name)
                .and_then(|a| a.yes)
                .is_none_or(|p| p >= threshold)
        })
        .map(|g| g.name.clone())
        .collect()
}

/// A warm turn: the current set plus any unloaded group rated at or above
/// `threshold`. Never removes. Here a missing answer adds nothing, because
/// adding costs a cache miss and the safety valve covers a wrong "no".
pub fn decide_warm(
    current: &BTreeSet<String>,
    answers: &Answers,
    threshold: f32,
) -> BTreeSet<String> {
    let mut next = current.clone();
    for (name, a) in answers {
        if a.yes.is_some_and(|p| p >= threshold) {
            next.insert(name.clone());
        }
    }
    next
}

/// Keep the tools that are ungated or in a loaded group. Order is preserved
/// (the registry's sorted order), so the result is a stable prefix for any
/// given set. Returns how many were withheld.
pub fn filter(
    tools: &mut Vec<ToolDefinition>,
    catalog: &[ToolGroup],
    loaded: &BTreeSet<String>,
) -> usize {
    let before = tools.len();
    tools.retain(|t| group_of(catalog, &t.name).is_none_or(|g| loaded.contains(&g.name)));
    before - tools.len()
}

/// The safety valve's definition. Its description lists **every** gateable
/// group, loaded or not, so it never changes as groups load — a description
/// that tracked the set would itself break the cache.
pub fn load_group_tool(catalog: &[ToolGroup]) -> ToolDefinition {
    let groups: Vec<String> = gateable(catalog)
        .iter()
        .map(|g| format!("`{}` ({})", g.name, g.description))
        .collect();
    let names: Vec<&str> = gateable(catalog).iter().map(|g| g.name.as_str()).collect();
    ToolDefinition {
        name: LOAD_GROUP_TOOL.to_string(),
        description: format!(
            "Use for: loading a group of tools you were not given, when this request needs \
             them. Groups: {}.\n\
             Not for: a group already loaded (a no-op), or a tool you already have.\n\
             How: pass the `group` by name; the reply says how to call its tools.",
            groups.join("; ")
        ),
        input_schema: json!({
            "type": "object",
            "properties": {"group": {"type": "string", "enum": names}},
            "required": ["group"],
        }),
        server_id: String::new(),
    }
}

/// The always-listed way to call a tool that is not in the list. It never
/// changes, so it never costs a cache miss.
pub fn use_tool() -> ToolDefinition {
    ToolDefinition {
        name: USE_TOOL.to_string(),
        description: format!(
            "Use for: calling a tool whose definition {LOAD_GROUP_TOOL} returned to you.\n\
             Not for: a tool in your own list (call it directly), or one you have no \
             definition of (load its group first).\n\
             How: pass the `tool` by name and its `arguments` as that definition describes."
        ),
        input_schema: json!({
            "type": "object",
            "properties": {
                "tool": {"type": "string"},
                "arguments": {"type": "object"},
            },
            "required": ["tool", "arguments"],
        }),
        server_id: String::new(),
    }
}

/// The loader's reply when a group's tools are to be called through
/// [`USE_TOOL`]: their definitions, one JSON object a line.
pub fn definitions<'a>(group: &str, tools: impl IntoIterator<Item = &'a ToolDefinition>) -> String {
    let lines: Vec<String> = tools
        .into_iter()
        .map(|t| {
            json!({"tool": t.name, "description": t.description, "arguments": t.input_schema})
                .to_string()
        })
        .collect();
    format!(
        "Loaded the `{group}` tools, defined below. Call each through `{USE_TOOL}`: \
         {{\"tool\": name, \"arguments\": {{...}}}}.\n{}",
        lines.join("\n")
    )
}

/// A [`USE_TOOL`] call as the call it stands for. Everything past the reply's
/// own parsing sees only the real tool: approvals, folder checks, history and
/// the user's screen. A call that names no tool is left for the model to be
/// told about.
pub fn unwrap_call(function: &mut Value) {
    if function["name"].as_str().map(str::trim) != Some(USE_TOOL) {
        return;
    }
    let Some(tool) = function["arguments"]["tool"].as_str().map(str::trim) else {
        return;
    };
    if tool.is_empty() || tool == USE_TOOL {
        return;
    }
    let tool = tool.to_string();
    let arguments = match function["arguments"]["arguments"].take() {
        // An object sent as JSON text, as small models do.
        Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
        Value::Null => json!({}),
        other => other,
    };
    function["name"] = Value::String(tool);
    function["arguments"] = arguments;
}

/// The history as the model wrote it: calls to tools for which `listed` is
/// false go back into [`USE_TOOL`] calls, so the prompt matches what the
/// server has cached and never shows a call the list does not allow. `None`
/// when there are none.
pub fn rewrap_calls(messages: &[Value], listed: impl Fn(&str) -> bool) -> Option<Vec<Value>> {
    let hidden = |call: &Value| {
        call["function"]["name"]
            .as_str()
            .is_some_and(|name| !listed(name))
    };
    let affected = |m: &Value| {
        m["tool_calls"]
            .as_array()
            .is_some_and(|calls| calls.iter().any(hidden))
    };
    if !messages.iter().any(affected) {
        return None;
    }
    let mut out = messages.to_vec();
    for message in out.iter_mut().filter(|m| affected(m)) {
        for call in message["tool_calls"].as_array_mut().into_iter().flatten() {
            if hidden(call) {
                let function = &mut call["function"];
                let arguments = json!({"tool": function["name"].take(), "arguments": function["arguments"].take()});
                function["name"] = USE_TOOL.into();
                function["arguments"] = arguments;
            }
        }
    }
    Some(out)
}

/// The state text for a cold decision mid-chat: the last few exchanges, each
/// message trimmed, then the new message. Recent context is what a tool set
/// should fit, not the whole history.
pub fn recent_state(recent: &[(String, String)], user_message: &str) -> String {
    const PER_MESSAGE: usize = 500;
    let mut out = String::new();
    for (role, content) in recent {
        let c: String = content.chars().take(PER_MESSAGE).collect();
        out.push_str(&format!("{role}: {c}\n"));
    }
    out.push_str(&format!("user: {user_message}"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decider::Answer;

    fn catalog() -> Vec<ToolGroup> {
        let g = |name: &str, tools: &[&str], always: bool| ToolGroup {
            name: name.into(),
            description: format!("{name} work"),
            tools: tools.iter().map(|s| s.to_string()).collect(),
            always,
            file_types: vec![],
        };
        vec![
            g("core", &["lean_file_*"], true),
            g("office", &["lean_word_*", "lean_pdf_*"], false),
            g("web", &["lean_web_*"], false),
            g("viz", &["generate_*"], false),
        ]
    }

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: String::new(),
            input_schema: json!({}),
            server_id: String::new(),
        }
    }

    fn answers(ps: &[(&str, f32)]) -> Answers {
        ps.iter()
            .map(|(n, p)| {
                (
                    n.to_string(),
                    Answer {
                        yes: Some(*p),
                        ..Answer::default()
                    },
                )
            })
            .collect()
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn situation<'a>(state: Option<&'a GateState>, history: bool) -> Situation<'a> {
        Situation {
            state,
            has_history: history,
            compacted_now: 0,
            provider_now: "p1",
            idle: Some(Duration::from_secs(10)),
            cache_ttl: Duration::from_secs(300),
            keeps_cache: false,
        }
    }

    #[test]
    fn a_new_chat_decides_from_scratch() {
        assert_eq!(
            moment(&situation(None, false)),
            Moment::Cold(ColdReason::NewChat)
        );
        let picked = decide_cold(
            &catalog(),
            &answers(&[("office", 0.9), ("web", 0.1), ("viz", 0.35)]),
            0.3,
        );
        assert_eq!(picked, set(&["office", "viz"]));
    }

    #[test]
    fn a_cold_decision_loads_a_group_it_got_no_answer_for() {
        let picked = decide_cold(&catalog(), &answers(&[("office", 0.05)]), 0.3);
        assert_eq!(picked, set(&["viz", "web"]));
    }

    #[test]
    fn a_warm_turn_only_ever_adds() {
        let st = GateState {
            groups: set(&["office"]),
            provider: "p1".into(),
            ..GateState::default()
        };
        assert_eq!(moment(&situation(Some(&st), true)), Moment::Warm);
        let next = decide_warm(&st.groups, &answers(&[("web", 0.7), ("viz", 0.4)]), 0.6);
        assert_eq!(next, set(&["office", "web"]));
        // A low score for a loaded group never removes it.
        let next = decide_warm(&st.groups, &answers(&[("office", 0.0)]), 0.6);
        assert_eq!(next, set(&["office"]));
    }

    #[test]
    fn cold_moments_are_compaction_idleness_and_a_provider_change() {
        let st = GateState {
            groups: set(&["office"]),
            compacted: 10,
            provider: "p1".into(),
            ..GateState::default()
        };
        let mut s = situation(Some(&st), true);
        s.compacted_now = 42;
        assert_eq!(moment(&s), Moment::Cold(ColdReason::Compacted));
        let mut s = situation(Some(&st), true);
        s.idle = Some(Duration::from_secs(301));
        assert_eq!(moment(&s), Moment::Cold(ColdReason::Idle));
        s.keeps_cache = true;
        assert_eq!(moment(&s), Moment::Warm);
        let mut s = situation(Some(&st), true);
        s.provider_now = "p2";
        assert_eq!(moment(&s), Moment::Cold(ColdReason::ProviderChanged));
    }

    #[test]
    fn a_chat_under_way_without_a_set_waits_for_a_cold_moment() {
        assert_eq!(moment(&situation(None, true)), Moment::Waiting);
        let mut s = situation(None, true);
        s.idle = Some(Duration::from_secs(900));
        assert_eq!(moment(&s), Moment::Cold(ColdReason::Idle));
    }

    #[test]
    fn filtering_keeps_ungated_and_loaded_tools_in_order() {
        let mut tools = vec![
            tool("generate_chart"),
            tool("lean_file_read"),
            tool("lean_pdf_read_text"),
            tool("lean_web_search"),
            tool("record"),
        ];
        let withheld = filter(&mut tools, &catalog(), &set(&["office"]));
        assert_eq!(withheld, 2);
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["lean_file_read", "lean_pdf_read_text", "record"]);
    }

    #[test]
    fn the_safety_valve_description_does_not_depend_on_what_is_loaded() {
        let a = load_group_tool(&catalog());
        assert!(a.description.contains("`web`"));
        assert!(!a.description.contains("`core`"));
        assert_eq!(
            a.input_schema["properties"]["group"]["enum"],
            json!(["office", "web", "viz"])
        );
    }

    #[test]
    fn attached_file_types_load_their_group() {
        let mut cat = catalog();
        cat[1].file_types = vec![".pdf".into(), ".DOCX".into()];
        let files = ["C:\\Users\\a\\Report.Docx", "notes.txt"];
        assert_eq!(groups_for_files(&cat, files), set(&["office"]));
        assert!(groups_for_files(&cat, ["a.txt"]).is_empty());
        // An `always` group is never "loaded" by a file: it is always on.
        cat[0].file_types = vec![".txt".into()];
        assert_eq!(groups_for_files(&cat, ["a.txt"]), BTreeSet::new());
    }

    #[test]
    fn a_use_tool_call_becomes_the_real_one_and_back() {
        let wrapped = json!({
            "name": USE_TOOL,
            "arguments": {"tool": "lean_web_search", "arguments": {"query": "tea"}},
        });
        let mut call = wrapped.clone();
        unwrap_call(&mut call);
        assert_eq!(
            call,
            json!({"name": "lean_web_search", "arguments": {"query": "tea"}})
        );

        let history = [
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "tool_calls": [
                {"id": "1", "function": call},
                {"id": "2", "function": {"name": "lean_file_read", "arguments": {}}},
            ]}),
        ];
        let sent = rewrap_calls(&history, |name| name != "lean_web_search").unwrap();
        // Byte for byte what the model wrote, so the cached prompt matches.
        assert_eq!(
            sent[1]["tool_calls"][0]["function"].to_string(),
            wrapped.to_string()
        );
        assert_eq!(sent[1]["tool_calls"][1], history[1]["tool_calls"][1]);
        assert!(rewrap_calls(&history, |_| true).is_none());
    }

    #[test]
    fn a_use_tool_call_is_read_leniently_and_a_nameless_one_left_alone() {
        let mut call = json!({
            "name": USE_TOOL,
            "arguments": {"tool": " record ", "arguments": "{\"a\": 1}"},
        });
        unwrap_call(&mut call);
        assert_eq!(call, json!({"name": "record", "arguments": {"a": 1}}));
        let mut call = json!({"name": USE_TOOL, "arguments": {"tool": "record"}});
        unwrap_call(&mut call);
        assert_eq!(call, json!({"name": "record", "arguments": {}}));
        for args in [
            json!({}),
            json!({"__error": "cut off"}),
            json!({"tool": USE_TOOL}),
        ] {
            let mut call = json!({"name": USE_TOOL, "arguments": args});
            let before = call.clone();
            unwrap_call(&mut call);
            assert_eq!(call, before);
        }
    }

    #[test]
    fn state_round_trips_through_metadata() {
        let st = GateState {
            groups: set(&["web"]),
            compacted: 3,
            provider: "p".into(),
            epoch: 2,
            called: set(&["viz"]),
        };
        let meta = json!({ META_KEY: st.to_value() });
        assert_eq!(GateState::read(&meta), Some(st));
        assert_eq!(GateState::read(&json!({})), None);
    }
}

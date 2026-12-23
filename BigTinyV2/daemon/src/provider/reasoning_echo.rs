//! Sending a model its own reasoning back.
//!
//! A model that thinks between tool calls plans in its reasoning. Drop that
//! from the history and at each step it sees a call it made without the
//! thought behind it, so it works the plan out again. Three wire forms:
//!
//! * **Claude**: signed `thinking` / `redacted_thinking` content blocks, which
//!   must go back unmodified and in their place among the message's own blocks.
//! * **OpenRouter**: the `reasoning_details` array, unchanged.
//! * **Plain**: the `reasoning_content` (or `reasoning`) text of a server that
//!   keeps the reasoning of earlier turns in its prompt (DeepSeek).
//!
//! One list of blocks per assistant message travels from the stream parser,
//! under [`KEY`] on the in-memory message and in `messages.reasoning_blocks`,
//! back to the provider that wrote it. `provider::wire` offers it only to the
//! same provider and model ([`WIRE_KEY`]); another could not read it, and the
//! signed kinds would be refused.
//!
//! A self-hosted server gets it when the chat template it reports keeps it
//! ([`template_keeps`]). Many drop the reasoning of every turn before the last
//! user message, so echoing it would change the prompt's middle on each new
//! message and cost the server its cached prefix; one whose template is unknown
//! gets none, and neither does a cartridge run. On a 50-call turn, a server that keeps it thought half as much
//! (`docs/HARNESS_FOCUS_PLAN.md`). `ProviderConfig::echo_reasoning` overrides.

use serde_json::{json, Value};

/// In-memory key (daemon-internal, never sent).
pub const KEY: &str = "_reasoning_blocks";
/// Key a provider receives them under; it must translate or drop it.
pub const WIRE_KEY: &str = "reasoning_blocks";
/// `type` of the block that carries plain reasoning text.
const PLAIN: &str = "plain_reasoning";

/// Rough token cost of echoed blocks, for budgets: characters over four.
/// Encrypted data and signatures are not billed by their length, so a
/// signature counts only when it is all there is (the text was withheld).
pub fn estimated_tokens(blocks: &Value) -> i32 {
    let Some(blocks) = blocks.as_array() else {
        return 0;
    };
    let len = |b: &Value, k: &str| b.get(k).and_then(Value::as_str).map_or(0, str::len);
    let chars: usize = blocks
        .iter()
        .map(|b| {
            let text = len(b, "thinking") + len(b, "text") + len(b, "summary") + len(b, "data");
            if text > 0 {
                text
            } else {
                len(b, "signature")
            }
        })
        .sum();
    i32::try_from(chars / 4).unwrap_or(i32::MAX)
}

/// Whether an OpenAI-compatible endpoint should get plain reasoning text back.
pub fn wants_plain(provider_type: &str, model: &str, hosted: bool, setting: Option<bool>) -> bool {
    if let Some(on) = setting {
        return on;
    }
    provider_type == "openrouter" || (hosted && model.to_ascii_lowercase().contains("deepseek"))
}

/// Whether a chat template writes the reasoning of every earlier reply into the
/// prompt: it reads the field we send, and has none of the markers by which
/// templates cut reasoning off at the last user message.
pub fn template_keeps(template: &str) -> bool {
    const CUTS: [&str; 7] = [
        "last_query",
        "last_user",
        "last_real_user",
        "clear_thinking",
        "preserve_thinking",
        "truncate_history",
        "</think>')[-1]",
    ];
    template.contains("reasoning_content") && !CUTS.iter().any(|c| template.contains(c))
}

/// Append streamed plain reasoning text to `acc`.
pub fn push_plain(acc: &mut Vec<Value>, field: &str, text: &str) {
    if let Some(last) = acc
        .last_mut()
        .filter(|b| b["type"] == PLAIN && b["field"] == field)
    {
        if let Some(Value::String(s)) = last.get_mut("text") {
            s.push_str(text);
            return;
        }
    }
    acc.push(json!({"type": PLAIN, "field": field, "text": text}));
}

/// Merge one chunk's `reasoning_details` into `acc`: fragments of the same
/// block (same `type` and `index`) join; everything else is kept as sent.
pub fn push_details(acc: &mut Vec<Value>, chunk: &[Value]) {
    for part in chunk {
        let same = acc.last().is_some_and(|prev| {
            prev["type"] == part["type"]
                && prev.get("index") == part.get("index")
                && part["type"] != "reasoning.encrypted"
        });
        if !same {
            acc.push(part.clone());
            continue;
        }
        let (Some(prev), Some(new)) = (
            acc.last_mut().and_then(Value::as_object_mut),
            part.as_object(),
        ) else {
            continue;
        };
        for (k, v) in new {
            match (k.as_str(), prev.get_mut(k), v) {
                ("text" | "summary", Some(Value::String(old)), Value::String(more)) => {
                    old.push_str(more)
                }
                (_, _, Value::Null) => {}
                _ => {
                    prev.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

/// Turn [`WIRE_KEY`] into the fields an OpenAI-compatible server reads.
/// Returns whether any message carried reasoning.
pub fn apply_openai(messages: &mut [Value], openrouter: bool, allowed: bool) -> bool {
    let mut any = false;
    for msg in messages {
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        let Some(Value::Array(blocks)) = obj.remove(WIRE_KEY) else {
            continue;
        };
        if !allowed || blocks.is_empty() {
            continue;
        }
        if blocks.iter().all(|b| b["type"] == PLAIN) {
            let field = blocks[0]["field"].as_str().unwrap_or("reasoning_content");
            let text: String = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
            obj.insert(field.to_string(), Value::String(text));
            any = true;
        } else if openrouter {
            obj.insert("reasoning_details".into(), Value::Array(blocks));
            any = true;
        }
    }
    any
}

/// Remove what [`apply_openai`] added.
pub fn strip_openai(messages: &mut Value) {
    for msg in messages.as_array_mut().into_iter().flatten() {
        if let Some(obj) = msg.as_object_mut() {
            for k in ["reasoning_content", "reasoning", "reasoning_details"] {
                obj.remove(k);
            }
        }
    }
}

fn is_thinking(b: &Value) -> bool {
    b["type"] == "thinking" || b["type"] == "redacted_thinking"
}

/// The order of one Claude reply's blocks, recorded as it streams: thinking
/// blocks whole, text and tool calls as markers (their content is already
/// stored on the message).
#[derive(Debug, Default)]
pub struct ClaudeLayout {
    blocks: Vec<Value>,
}

impl ClaudeLayout {
    pub fn text_started(&mut self) {
        self.blocks.push(json!({"type": "text_marker", "len": 0}));
    }

    pub fn text_grew(&mut self, bytes: usize) {
        if !self
            .blocks
            .last()
            .is_some_and(|b| b["type"] == "text_marker")
        {
            self.text_started();
        }
        if let Some(b) = self.blocks.last_mut() {
            b["len"] = json!(b["len"].as_u64().unwrap_or(0) + bytes as u64);
        }
    }

    pub fn tool(&mut self, id: &str) {
        self.blocks
            .push(json!({"type": "tool_marker", "tool_id": id}));
    }

    pub fn thinking(&mut self, block: Value) {
        self.blocks.push(block);
    }

    /// What to store: up to the last thinking block (nothing after it needs
    /// recording), or `None` for a reply that had none.
    pub fn take(&mut self) -> Option<Vec<Value>> {
        let mut blocks = std::mem::take(&mut self.blocks);
        let last = blocks.iter().rposition(is_thinking)?;
        blocks.truncate(last + 1);
        Some(blocks)
    }
}

/// Rebuild a Claude assistant message's content with its thinking blocks where
/// they were. `None` when the message no longer matches what was recorded (a
/// call dropped, the text cut): thinking may not be moved or left out in the
/// middle, so then the caller sends none of it.
pub fn claude_content(blocks: &[Value], text: &str, tool_uses: &[Value]) -> Option<Vec<Value>> {
    let mut out = Vec::with_capacity(blocks.len() + tool_uses.len() + 1);
    let push_text = |out: &mut Vec<Value>, t: &str| {
        if !t.is_empty() {
            out.push(json!({"type": "text", "text": t}));
        }
    };
    let (mut at, mut calls) = (0usize, tool_uses.iter());
    for b in blocks {
        match b["type"].as_str()? {
            "thinking" | "redacted_thinking" => out.push(b.clone()),
            "text_marker" => {
                let end = at + b["len"].as_u64()? as usize;
                push_text(&mut out, text.get(at..end)?);
                at = end;
            }
            "tool_marker" => {
                let call = calls.next()?;
                if call["id"] != b["tool_id"] {
                    return None;
                }
                out.push(call.clone());
            }
            _ => return None,
        }
    }
    push_text(&mut out, text.get(at..)?);
    out.extend(calls.cloned());
    // Nothing but thinking is not a message Claude accepts back.
    out.iter().any(|b| !is_thinking(b)).then_some(out)
}

/// Remove every thinking block from a Claude request body's messages. Returns
/// whether there were any.
pub fn strip_claude(messages: &mut Value) -> bool {
    let mut any = false;
    for msg in messages.as_array_mut().into_iter().flatten() {
        if let Some(content) = msg.get_mut("content").and_then(Value::as_array_mut) {
            let before = content.len();
            content.retain(|b| !is_thinking(b));
            any |= content.len() != before;
        }
    }
    any
}

/// Whether the turn in progress can carry extended thinking on a model that
/// takes a token budget: once it has called a tool, the reply that did must go
/// back with the thinking it started from. `messages` are the converted ones,
/// before tool results are grouped (so a `user` message is a real one).
pub fn claude_turn_allows_thinking(messages: &[Value]) -> bool {
    let start = messages
        .iter()
        .rposition(|m| m["role"] == "user")
        .map_or(0, |i| i + 1);
    messages[start..]
        .iter()
        .find(|m| m["role"] == "assistant")
        .is_none_or(|m| {
            m["content"]
                .as_array()
                .and_then(|c| c.first())
                .is_some_and(is_thinking)
        })
}

/// Put a prompt-cache breakpoint on the last block of `msg` that can carry
/// one. Returns whether it did.
pub fn mark_cache(msg: &mut Value) -> bool {
    let marker = json!({"type": "ephemeral"});
    match msg.get_mut("content") {
        Some(Value::String(s)) if !s.is_empty() => {
            let text = std::mem::take(s);
            msg["content"] = json!([{"type": "text", "text": text, "cache_control": marker}]);
            true
        }
        Some(Value::Array(blocks)) => blocks
            .iter_mut()
            .rev()
            .find(|b| !is_thinking(b) && !(b["type"] == "text" && b["text"].as_str() == Some("")))
            .and_then(Value::as_object_mut)
            .map(|b| b.insert("cache_control".into(), marker))
            .is_some(),
        _ => false,
    }
}

/// Mark the end of the prompt: the last message that is not a reply the model
/// is asked to continue. Every later request extends this one, so what is
/// written here is what the next step, and the next turn, read.
pub fn mark_prompt_end(messages: &mut [Value]) {
    for msg in messages.iter_mut().rev() {
        if msg["role"] != "assistant" && mark_cache(msg) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claude_reply_is_rebuilt_in_its_own_order() {
        let mut l = ClaudeLayout::default();
        l.thinking(json!({"type": "thinking", "thinking": "a", "signature": "s1"}));
        l.text_started();
        l.text_grew(5);
        l.tool("t1");
        l.thinking(json!({"type": "redacted_thinking", "data": "x"}));
        l.tool("t2");
        let blocks = l.take().unwrap();
        assert_eq!(blocks.len(), 4, "nothing after the last thinking block");
        let calls = [
            json!({"type": "tool_use", "id": "t1"}),
            json!({"type": "tool_use", "id": "t2"}),
        ];
        let types = |v: &[Value]| -> Vec<String> {
            v.iter()
                .map(|b| b["type"].as_str().unwrap().into())
                .collect()
        };
        let out = claude_content(&blocks, "Hello", &calls).unwrap();
        assert_eq!(
            types(&out),
            [
                "thinking",
                "text",
                "tool_use",
                "redacted_thinking",
                "tool_use"
            ]
        );
        // A dropped call or a cut text no longer matches.
        assert!(claude_content(&blocks, "Hello", &calls[1..]).is_none());
        assert!(claude_content(&blocks, "He", &calls).is_none());
        assert!(ClaudeLayout::default().take().is_none());
    }

    #[test]
    fn streamed_details_join_by_block() {
        let mut acc = Vec::new();
        push_details(
            &mut acc,
            &[json!({"type": "reasoning.text", "index": 0, "text": "Let "})],
        );
        push_details(
            &mut acc,
            &[json!({"type": "reasoning.text", "index": 0, "text": "me"})],
        );
        push_details(
            &mut acc,
            &[json!({"type": "reasoning.text", "index": 0, "signature": "sig", "text": null})],
        );
        push_details(
            &mut acc,
            &[json!({"type": "reasoning.encrypted", "index": 1, "data": "e"})],
        );
        assert_eq!(acc.len(), 2);
        assert_eq!(acc[0]["text"], "Let me");
        assert_eq!(acc[0]["signature"], "sig");
    }

    #[test]
    fn plain_reasoning_goes_back_under_the_name_it_came_with() {
        let mut acc = Vec::new();
        push_plain(&mut acc, "reasoning_content", "a");
        push_plain(&mut acc, "reasoning_content", "b");
        let mut msgs = vec![json!({"role": "assistant", "content": "x", WIRE_KEY: acc})];
        let mut off = msgs.clone();
        assert!(apply_openai(&mut msgs, false, true));
        assert_eq!(msgs[0]["reasoning_content"], "ab");
        assert!(msgs[0].get(WIRE_KEY).is_none());
        assert!(!apply_openai(&mut off, false, false));
        assert!(off[0].get(WIRE_KEY).is_none() && off[0].get("reasoning_content").is_none());
    }

    #[test]
    fn only_servers_that_keep_reasoning_get_it() {
        assert!(wants_plain("openrouter", "x/y", true, None));
        assert!(wants_plain(
            "custom_openai",
            "deepseek-v4.1-flash",
            true,
            None
        ));
        assert!(!wants_plain(
            "custom_openai",
            "deepseek-v4.1-flash",
            false,
            None
        ));
        assert!(!wants_plain("custom_openai", "qwen4-max", true, None));
        assert!(wants_plain("custom_openai", "local", false, Some(true)));
        assert!(!wants_plain("openrouter", "x/y", true, Some(false)));
    }

    #[test]
    fn a_template_that_drops_old_reasoning_is_told_apart() {
        assert!(template_keeps(
            "{%- set r = msg['reasoning_content'] if 'reasoning_content' in msg else none %}[THINK]"
        ));
        // Qwen's cuts at the last question; the others never read the field,
        // or strip it from the text.
        assert!(!template_keeps(
            "{%- if loop.index0 > ns.last_query_index %}{{ message.reasoning_content }}"
        ));
        assert!(!template_keeps(
            "{% set content = content.split('</think>')[-1] %}{{ m.reasoning_content }}"
        ));
        assert!(!template_keeps("{{ message.content }}"));
    }

    #[test]
    fn the_prompt_end_mark_skips_a_reply_to_continue() {
        let mut m = vec![
            json!({"role": "user", "content": "q"}),
            json!({"role": "assistant", "content": "partial"}),
        ];
        mark_prompt_end(&mut m);
        assert!(m[0]["content"][0].get("cache_control").is_some());
        assert_eq!(m[1]["content"], "partial");
    }
}

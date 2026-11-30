use std::collections::{HashMap, HashSet};

use regex::Regex;
use serde_json::Map;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::agent::summarizer_chain::SummarizerChain;
use crate::agent::tokens::{count_message_tokens, count_messages_tokens, count_text_tokens};
use crate::config::{MemoryConfig, SummarizerConfig, TokenManagementConfig};
use crate::storage::sessions;

/// Sub-lists (dotted paths into the memory-slot JSON) that grow append-only and
/// are deduped on merge and capped on consolidation.
const LIST_SLOT_PATHS: &[&str] = &[
    "decision_rationale",
    "exact_identifiers.files_and_paths",
    "exact_identifiers.symbols_and_types",
    "user_facts_and_entities.personal_details",
    "user_facts_and_entities.named_entities",
];

/// Hard cap on `decision_rationale` regardless of the general list cap — the
/// draft's 10-item budget for decisions, applied deterministically (never by
/// asking the summarizer to hold back).
const DECISION_RATIONALE_CAP: usize = 10;

/// The slot schema. Its limits are in the grammar, not only in prose: a local
/// model decoding under it (llguidance) cannot exceed them, so a pass cannot
/// run into the output cap copying a whole draft (LFM3 did, before). For a
/// provider the schema is shown in the prompt, where the limits read as
/// instructions. They sit well above what a good pass writes: per pass, not
/// for the whole memory (`consolidate_slot_if_needed` caps that).
static MEMORY_SLOTS_SCHEMA: once_cell::sync::Lazy<Value> = once_cell::sync::Lazy::new(|| {
    let list = |max_items: u64, max_len: u64| {
        json!({"type": "array", "maxItems": max_items, "items": {"type": "string", "maxLength": max_len}})
    };
    json!({
        "type": "object",
        "properties": {
            "active_artifacts": {
                "type": "object",
                "maxProperties": 3,
                "additionalProperties": {"type": "string", "maxLength": 1500},
                "description": "Named deliverables (drafts, rubrics, specs) as short verbatim excerpts, at most about 250 words each, never a whole document. Key = short name. At most 3."
            },
            "decision_rationale": {
                "type": "array",
                "maxItems": 10,
                "items": {"type": "string", "maxLength": 300},
                "description": "Distinct decisions with their why, not already covered by existing memory. At most 10."
            },
            "exact_identifiers": {
                "type": "object",
                "properties": {
                    "files_and_paths": list(12, 200),
                    "symbols_and_types": list(12, 120)
                }
            },
            "user_facts_and_entities": {
                "type": "object",
                "properties": {
                    "personal_details": list(12, 200),
                    "named_entities": list(12, 120)
                }
            },
            "current_task_state": {"type": "string", "maxLength": 600}
        },
        "required": ["active_artifacts", "decision_rationale", "exact_identifiers", "user_facts_and_entities", "current_task_state"]
    })
});

/// Read a (possibly dotted) path out of a slot `Value`, returning `None` for
/// a missing or malformed segment rather than panicking on a non-object hop.
fn path_value<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = root;
    for part in path.split('.') {
        cur = cur.get(part)?;
    }
    Some(cur)
}

fn path_strings(root: &Value, path: &str) -> Vec<String> {
    path_value(root, path)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Like [`path_strings`] but reads from a `Map` root without cloning it into a
/// `Value` first (`merge_memory_slots` walks several dotted sub-lists per pass,
/// and `Value::Object(root.clone())` allocated the whole map once per path).
fn map_path_strings(root: &Map<String, Value>, path: &str) -> Vec<String> {
    let mut parts = path.split('.');
    let Some(first) = parts.next() else {
        return Vec::new();
    };
    let Some(mut cur) = root.get(first) else {
        return Vec::new();
    };
    for part in parts {
        match cur.get(part) {
            Some(v) => cur = v,
            None => return Vec::new(),
        }
    }
    cur.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Write a list at a (possibly dotted) path, creating intermediate objects.
fn set_path_strings(map: &mut Map<String, Value>, path: &str, items: Vec<String>) {
    let value = Value::Array(items.into_iter().map(|s| json!(s)).collect());
    let parts: Vec<&str> = path.split('.').collect();
    if parts.len() == 1 {
        map.insert(parts[0].to_string(), value);
        return;
    }
    let last = parts[parts.len() - 1];
    let mut cur = map;
    for part in &parts[..parts.len() - 1] {
        let entry = cur
            .entry((*part).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        match entry.as_object_mut() {
            Some(obj) => cur = obj,
            None => return,
        }
    }
    cur.insert(last.to_string(), value);
}

fn array_obj(obj: &Map<String, Value>, key: &str) -> Value {
    obj.get(key)
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()))
}

/// Map a legacy (pre-3-tier) memory-slot shape (`new_constraints` /
/// `new_decisions` / `new_completions` / `current_state`) onto the new shape so
/// existing databases normalize on the next compaction pass, and so the renderer
/// and merge only ever have to reason about the new shape. Approximate by
/// design — the legacy keys were coarser buckets — and lossy (`new_completions`,
/// "tasks done", has no new-shape home; those exchanges remain searchable in
/// FTS5). Anything already in the new shape is passed through untouched.
fn normalize_slots(input: &Value) -> Value {
    let Some(obj) = input.as_object() else {
        return Value::Object(Map::new());
    };
    if !(obj.contains_key("new_decisions")
        || obj.contains_key("new_constraints")
        || obj.contains_key("new_completions"))
    {
        return input.clone();
    }

    let mut user_facts = Map::new();
    user_facts.insert(
        "personal_details".to_string(),
        array_obj(obj, "new_constraints"),
    );
    user_facts.insert("named_entities".to_string(), Value::Array(Vec::new()));
    let mut exact = Map::new();
    exact.insert("files_and_paths".to_string(), Value::Array(Vec::new()));
    exact.insert("symbols_and_types".to_string(), Value::Array(Vec::new()));

    let mut out = Map::new();
    out.insert(
        "decision_rationale".to_string(),
        array_obj(obj, "new_decisions"),
    );
    out.insert(
        "user_facts_and_entities".to_string(),
        Value::Object(user_facts),
    );
    out.insert("exact_identifiers".to_string(), Value::Object(exact));
    out.insert("active_artifacts".to_string(), Value::Object(Map::new()));
    out.insert(
        "current_task_state".to_string(),
        obj.get("current_state")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    Value::Object(out)
}

fn append_unique(existing: &[String], incoming: &[String]) -> Vec<String> {
    let mut seen: HashSet<String> = existing.iter().map(|s| s.trim().to_lowercase()).collect();
    let mut out = existing.to_vec();
    for s in incoming {
        let t = s.trim().to_string();
        let lower = t.to_lowercase();
        if !t.is_empty() && !seen.contains(&lower) {
            seen.insert(lower);
            out.push(t);
        }
    }
    out
}

/// Renders persisted memory slots as the `[CONSOLIDATED PROJECT MEMORY]` system
/// block — a *deterministic* JSON->markdown conversion (the summarizer writes
/// the predefined `MEMORY_SLOTS_SCHEMA` template; this function does the
/// rendering, never the model). Legacy-shaped slots are normalized first so the
/// renderer only handles the current shape.
/// The largest share of a model's context window the verbatim live tail may
/// claim, before the system head, memory block, workspace snapshot, tool
/// schemas and the reply itself are accounted for.
///
/// `max_live_tail_tokens` is a flat token count (24000 by default): a
/// reasonable reserve against a 128k window and a catastrophic one against a
/// small model. On a 36k window it hands 67% of the context to trailing history
/// before anything else is counted, so the window blew before compaction could
/// fire and the chat became unusable inside three turns.
pub const LIVE_TAIL_WINDOW_SHARE: f64 = 0.35;

/// Room left for the summarizer's own JSON reply. The same figure
/// `via_router` asks for as `max_tokens`, so the budget and the request agree.
const SUMMARIZER_REPLY_RESERVE: i32 = super::summarizer_chain::SUMMARIZER_MAX_TOKENS;

/// Slack between the computed fold budget and the real window, covering the
/// difference between this crate's token estimate and the provider's own
/// tokenizer. Being a little under is free; being over is a 400 and a
/// compaction that silently does nothing.
const SUMMARIZER_PROMPT_MARGIN: i32 = 512;

/// Summarizer requests one compaction pass may make.
///
/// A very long uncompacted history can need several window-sized folds. Each
/// costs a real model call, so they are bounded per turn — the watermark
/// advances with every successful pass, so the remainder is simply folded by
/// the next compaction rather than lost.
const MAX_FOLD_PASSES: usize = 4;

/// How many tokens of verbatim trailing history a turn may keep.
///
/// The smaller of the configured `max_live_tail_tokens` and
/// [`LIVE_TAIL_WINDOW_SHARE`] of the session's real window — so this only ever
/// *lowers* the configured value, leaving the large windows it was tuned for
/// untouched. Falls back to the configured value when the provider advertises
/// no window at all.
///
/// Floored at 1024: a nonsensically small window must not yield a zero or
/// negative budget, which every downstream shrink step would read as "drop
/// everything".
pub fn live_tail_budget(token_cfg: &TokenManagementConfig, context_length: Option<i32>) -> i32 {
    match context_length {
        Some(window) if window > 0 => {
            let scaled = (window as f64 * LIVE_TAIL_WINDOW_SHARE) as i32;
            token_cfg.max_live_tail_tokens.min(scaled).max(1024)
        }
        _ => token_cfg.max_live_tail_tokens,
    }
}

/// The foldable-region size at which automatic compaction fires.
///
/// The configured ratio (with `min_compaction_tokens` as a floor for short
/// sessions on roomy models), then capped by what the window can actually
/// hold alongside everything compaction cannot fold: the reserved live tail
/// and the wrap-up reply reserve.
///
/// That cap is the fix. Without it the schedule was internally inconsistent on
/// a small window — a 36k model triggered at 21600 foldable tokens while
/// simultaneously reserving 12600 for the live tail and 9000 for the reply,
/// which is 43200 tokens of intent inside a 36000-token window. The wrap-up
/// valve therefore always fired first, compaction never ran, and the session
/// died with "send your message again" advice that could not work.
pub fn compaction_high_water(token_cfg: &TokenManagementConfig, context_length: i32) -> i32 {
    let window = context_length.max(0);
    let from_ratio = (window as f64 * token_cfg.compaction_threshold) as i32;
    let desired = token_cfg.min_compaction_tokens.max(from_ratio);

    let tail = live_tail_budget(token_cfg, Some(window));
    let reply = crate::agent::tokens::context_reserve_tokens(
        window,
        token_cfg.wrapup_reserve_ratio,
        token_cfg.wrapup_reserve_cap,
    );
    let headroom = window.saturating_sub(tail).saturating_sub(reply);

    // Floored rather than allowed to reach zero: a window so small that the
    // tail and reply reserve consume all of it would otherwise compact on
    // every single turn, which is its own kind of unusable.
    desired.min(headroom).max(2048)
}

pub fn render_memory_block(slots: Option<&Value>) -> Option<String> {
    let slots = normalize_slots(slots?);
    let obj = slots.as_object()?;
    let mut lines = vec!["[CONSOLIDATED PROJECT MEMORY]".to_string()];
    let mut has_content = false;

    if let Some(art) = obj.get("active_artifacts").and_then(|v| v.as_object()) {
        for (k, v) in art {
            if v.as_str().map(|s| s.trim().is_empty()).unwrap_or(true) {
                continue;
            }
            has_content = true;
            lines.push(format!("## Active Artifact: {k}"));
            lines.push(v.as_str().unwrap_or("").to_string());
        }
    }

    let mut list_block = |label: &str, items: &[String]| {
        if items.is_empty() {
            return Vec::new();
        }
        has_content = true;
        let mut out = vec![format!("## {label}")];
        for it in items {
            out.push(format!("- {it}"));
        }
        out
    };

    lines.extend(list_block(
        "Decision Rationale",
        &path_strings(&slots, "decision_rationale"),
    ));

    let ident = vec![
        (
            "files_and_paths",
            path_strings(&slots, "exact_identifiers.files_and_paths"),
        ),
        (
            "symbols_and_types",
            path_strings(&slots, "exact_identifiers.symbols_and_types"),
        ),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .collect::<Vec<_>>();
    if !ident.is_empty() {
        has_content = true;
        lines.push("## Exact Identifiers".to_string());
        for (sub, v) in ident {
            lines.push(format!("- {sub}: {}", v.join(", ")));
        }
    }

    let facts = vec![
        (
            "personal",
            path_strings(&slots, "user_facts_and_entities.personal_details"),
        ),
        (
            "entities",
            path_strings(&slots, "user_facts_and_entities.named_entities"),
        ),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .collect::<Vec<_>>();
    if !facts.is_empty() {
        has_content = true;
        lines.push("## User Facts & Entities".to_string());
        for (sub, v) in facts {
            lines.push(format!("- {sub}: {}", v.join(", ")));
        }
    }

    if let Some(state) = path_value(&slots, "current_task_state").and_then(|v| v.as_str()) {
        if !state.trim().is_empty() {
            has_content = true;
            lines.push(format!("## Current Task State\n{state}"));
        }
    }

    if !has_content {
        return None;
    }

    Some(lines.join("\n"))
}

/// Append-only merge of a summarizer pass into existing memory slots. Emits
/// the *current* (3-tier) shape: legacy inputs are normalized first. List slots
/// grow deduped (never rewritten); `active_artifacts` merges keyed maps
/// newest-wins-per-key; `current_task_state` is last-write-wins.
pub fn merge_memory_slots(existing: Option<&Value>, new: &Value) -> Value {
    // Defensive: a misbehaving/older model can return a valid-but-wrong-shaped
    // JSON value (bare string, array, null...). Treating that as "no new slots
    // this pass" (falls through to what `existing` had) is the safe
    // degradation — see the pre-existing guard this preserves.
    let old = existing
        .map(normalize_slots)
        .unwrap_or_else(|| Value::Object(Map::new()));
    let new_norm = normalize_slots(new);
    let mut out = match old.as_object() {
        Some(m) => m.clone(),
        None => Map::new(),
    };
    let new_obj = match new_norm.as_object() {
        Some(m) => m.clone(),
        None => return Value::Object(out),
    };

    for path in LIST_SLOT_PATHS {
        let merged = append_unique(
            &map_path_strings(&out, path),
            &path_strings(&new_norm, path),
        );
        set_path_strings(&mut out, path, merged);
    }

    if let Some(new_art) = new_obj.get("active_artifacts").and_then(|v| v.as_object()) {
        let entry = out
            .entry("active_artifacts".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(art) = entry.as_object_mut() {
            for (k, v) in new_art {
                art.insert(k.clone(), v.clone());
            }
        }
    }

    if let Some(state) = new_obj.get("current_task_state").and_then(|v| v.as_str()) {
        if !state.trim().is_empty() {
            out.insert("current_task_state".to_string(), json!(state));
        }
    }

    Value::Object(out)
}

/// Phrases a small model's scratchpad starts with. A slot value that opens
/// with one is reasoning that leaked into the JSON (seen with LFM3 and
/// thinking off: "Let's parse. We need to produce JSON matching…"), not
/// memory. Kept short and literal: a false positive drops one item.
const SCRATCHPAD_OPENINGS: &[&str] = &[
    "we need to",
    "let's ",
    "let me ",
    "i need to",
    "i should ",
    "the instruction",
    "the user says",
    "the schema",
    "now we",
    "okay, so",
    "ok, so",
];

fn ground_norm(s: &str) -> String {
    s.replace('\\', "/")
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_scratchpad(value: &str) -> bool {
    let v = value.trim_start().to_lowercase();
    SCRATCHPAD_OPENINGS.iter().any(|p| v.starts_with(p))
        || v.contains("matching the schema")
        || v.contains("we need to produce")
}

/// Whether an identifier is in the source: verbatim (case, slashes and
/// spacing aside), or by its last path segment when the model shortened a
/// path.
fn identifier_in(item: &str, source: &str) -> bool {
    let n = ground_norm(item);
    let n = n.trim_end_matches(['.', ',', ';', ':']);
    if n.is_empty() || source.contains(n) {
        return true;
    }
    let tail = n.rsplit('/').next().unwrap_or(n);
    if tail.chars().count() > 3 && source.contains(tail) {
        return true;
    }
    // Reworded around its distinctive parts ("arXiv 2102.09692v1" for an
    // `arxiv.org/abs/2102.09692v1` link): kept when every distinctive token
    // (a number, a dotted or underscored name, six characters or more)
    // occurs in the source.
    let distinctive: Vec<&str> = n
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '(' || c == ')')
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|t| {
            t.chars().count() >= 6
                && t.chars().any(|c| c.is_ascii_digit() || matches!(c, '.' | '_' | '/' | '-'))
        })
        .collect();
    !distinctive.is_empty() && distinctive.iter().all(|t| source.contains(t))
}

/// Whether an artifact's text came from the source. Short values pass; a
/// longer one needs a quarter of its four-word runs to occur there, which a
/// trimmed excerpt of a real deliverable clears and an invented or
/// paraphrased one does not.
fn artifact_in(value: &str, source: &str) -> bool {
    let words: Vec<&str> = value.split_whitespace().collect();
    if words.len() < 8 {
        return true;
    }
    let runs: Vec<String> = words.windows(4).map(|w| ground_norm(&w.join(" "))).collect();
    let found = runs.iter().filter(|r| source.contains(r.as_str())).count();
    found * 4 >= runs.len()
}

/// Keep only what the summarizer's source supports, before it is merged
/// into memory. `source` is what the summarizer was shown: the existing
/// memory and the new chunk.
///
/// - an exact identifier (file, path, symbol) must occur in the source:
///   one that does not was invented;
/// - an artifact must be text from the source, not a paraphrase or a
///   made-up deliverable;
/// - any value that opens like a scratchpad ("We need to…", "Let's…") is
///   reasoning that leaked into the JSON, and is dropped.
///
/// Facts, entities and decisions are summaries by design and are only
/// checked for leaked reasoning. Applied to every summarizer, local or
/// provider.
pub fn ground_slots(new: &Value, source: &str) -> Value {
    let mut out = normalize_slots(new);
    let source = ground_norm(source);
    let mut dropped = 0usize;
    for path in LIST_SLOT_PATHS {
        let is_identifier = path.starts_with("exact_identifiers.");
        if let Some(Value::Array(items)) = path_mut(&mut out, path) {
            let before = items.len();
            items.retain(|v| match v.as_str() {
                Some(s) => !is_scratchpad(s) && (!is_identifier || identifier_in(s, &source)),
                None => false,
            });
            dropped += before - items.len();
        }
    }
    if let Some(art) = out
        .get_mut("active_artifacts")
        .and_then(|v| v.as_object_mut())
    {
        let before = art.len();
        art.retain(|_, v| {
            v.as_str()
                .is_some_and(|s| !is_scratchpad(s) && artifact_in(s, &source))
        });
        dropped += before - art.len();
    }
    if let Some(state) = out.get("current_task_state").and_then(|v| v.as_str()) {
        if is_scratchpad(state) {
            out["current_task_state"] = json!("");
            dropped += 1;
        }
    }
    if dropped > 0 {
        tracing::debug!(dropped, "compaction: dropped slot items the chunk does not support");
    }
    out
}

/// Bounded, deterministic shrink. `decision_rationale` is hard-capped at 10;
/// the identifier/fact sub-lists at `max_items`; `active_artifacts` is kept
/// under `artifacts_max_tokens` by dropping keys oldest-first (insertion order,
/// courtesy of serde_json `preserve_order`). Survivors are kept verbatim — the
/// full evicted text remains searchable in FTS5.
pub fn consolidate_slot_if_needed(
    mut slots: Value,
    max_items: i32,
    artifacts_max_tokens: i32,
) -> Value {
    let max_items = max_items.max(0) as usize;

    if let Some(obj) = slots.as_object_mut() {
        if let Some(arr) = obj
            .get_mut("decision_rationale")
            .and_then(|v| v.as_array_mut())
        {
            if arr.len() > DECISION_RATIONALE_CAP {
                *arr = arr.split_off(arr.len() - DECISION_RATIONALE_CAP);
            }
        }
    }

    for path in &LIST_SLOT_PATHS[1..] {
        if let Some(Value::Array(arr)) = path_mut(&mut slots, path) {
            if arr.len() > max_items {
                *arr = arr.split_off(arr.len() - max_items);
            }
        }
    }

    if let Some(art) = slots
        .as_object_mut()
        .and_then(|o| o.get_mut("active_artifacts"))
        .and_then(|v| v.as_object_mut())
    {
        if artifacts_max_tokens > 0 {
            // Each artifact is counted once; evicting one subtracts its count
            // rather than re-tokenizing everything that remains.
            let mut total: i32 = art
                .values()
                .map(|v| count_text_tokens(v.as_str().unwrap_or("")))
                .sum();
            loop {
                if total <= artifacts_max_tokens || art.is_empty() {
                    break;
                }
                // Drop the oldest (first-inserted) key.
                let oldest = art.keys().next().cloned();
                if let Some(k) = oldest {
                    if let Some(v) = art.shift_remove(&k) {
                        total -= count_text_tokens(v.as_str().unwrap_or(""));
                    }
                } else {
                    break;
                }
            }
        }
    }

    slots
}

fn path_mut<'a>(root: &'a mut Value, path: &str) -> Option<&'a mut Value> {
    let mut cur = root;
    for part in path.split('.') {
        cur = cur.get_mut(part)?;
    }
    Some(cur)
}

// `(?s)` (DOTALL) so `.` crosses newlines — without it this only ever
// matched a fenced block whose body was a single line, since Rust's regex
// crate (like most engines) doesn't match `\n` with `.` by default.
// `[^\n]*` after the opening fence allows an optional language tag
// (` ```rust`, ` ```python`, …) — real code blocks are almost always
// tagged, so the untagged-only version this replaced silently no-op'd on
// exactly the content it exists to elide.
static FENCE_RE: once_cell::sync::Lazy<Regex> =
    once_cell::sync::Lazy::new(|| Regex::new(r"(?s)```[^\n]*\n.*?\n```").unwrap());

fn mask_code_block(fence_block: &str, head_lines: i32, tail_lines: i32) -> String {
    // Clamp to >= 0 at the use site too (config sanitization at load in
    // `config.rs` is the first line of defense): a negative `head_lines`/
    // `tail_lines` used to become a huge `usize` index via `as usize`
    // (`body[..huge..]` panics on a slice out of bounds), and each is
    // additionally clamped to the body length so `body.len() - tail` can
    // never underflow.
    let head = head_lines.max(0) as usize;
    let tail = tail_lines.max(0) as usize;

    let lines: Vec<&str> = fence_block.lines().collect();
    if lines.len() < 2 {
        return fence_block.to_string();
    }
    let opening = lines[0];
    let closing = lines[lines.len() - 1];
    let body = &lines[1..lines.len() - 1];

    let head = head.min(body.len());
    let tail = tail.min(body.len());

    if body.len() <= (head + tail) {
        return fence_block.to_string();
    }

    let elided = body.len() - (head + tail);
    let mut kept: Vec<String> = Vec::new();
    kept.extend(body[..head].iter().map(|s| s.to_string()));
    kept.push(format!("[...{elided} lines elided...]"));
    if tail > 0 {
        kept.extend(body[body.len() - tail..].iter().map(|s| s.to_string()));
    }

    format!("{opening}\n{}\n{closing}", kept.join("\n"))
}

/// Tier 1: deterministic tool-output elision.
/// Nearest char boundary at or before `idx` — `content.is_char_boundary`
/// makes this stable-Rust-safe (no need for the nightly
/// `floor_char_boundary` API).
fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Nearest char boundary at or after `idx`.
fn ceil_char_boundary(s: &str, idx: usize) -> usize {
    let mut idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Mask the middle out of one tool result, keeping `head`/`tail` bytes.
///
/// `None` when the content is already short enough to leave alone, or when
/// the thresholds overlap so there is nothing in the middle to elide — the
/// caller then keeps the message as-is.
///
/// Factored out of `apply_tool_mask` so the in-turn shrink
/// (`shrink_live_turn`) masks tool output by exactly the same rule. That path
/// works on messages appended during the current turn, which have no `rowid`
/// yet and so cannot use the rowid-keyed entry point.
pub fn mask_tool_content(content: &str, head: usize, tail: usize) -> Option<String> {
    if content.len() <= head + tail {
        return None;
    }
    // `&content[..head]`/`&content[content.len()-tail..]` would slice at raw
    // byte offsets and panic whenever a multi-byte UTF-8 character straddles
    // the boundary — near-guaranteed for any tool output containing non-ASCII
    // text at these default 400-byte thresholds. Round to the nearest valid
    // char boundary instead.
    let head_idx = floor_char_boundary(content, head);
    let tail_idx = ceil_char_boundary(content, content.len() - tail);
    if head_idx >= tail_idx {
        return None;
    }
    Some(format!(
        "{}\n[...{} bytes elided; re-run the tool if you need the full output...]\n{}",
        &content[..head_idx],
        tail_idx - head_idx,
        &content[tail_idx..]
    ))
}

pub fn apply_tool_mask(
    messages: &[Value],
    reserve_floor_rowid: i64,
    cfg: &TokenManagementConfig,
) -> Vec<Value> {
    // Same `.max(0)` clamps `mask_code_block` has: a negative config value
    // (possible via env overrides) becomes a huge `usize` via `as usize`,
    // panicking the slice arithmetic below.
    let head = cfg.tool_mask_head.max(0) as usize;
    let tail = cfg.tool_mask_tail.max(0) as usize;
    let mut out = Vec::new();

    for msg in messages {
        let role = msg.get("role").and_then(|v| v.as_str());
        let rowid = msg.get("rowid").and_then(|v| v.as_i64());

        if role == Some("tool") && rowid.is_some() && rowid.unwrap() < reserve_floor_rowid {
            if let Some(content) = msg.get("content").and_then(|v| v.as_str()) {
                if let Some(masked_content) = mask_tool_content(content, head, tail) {
                    let mut masked = msg.clone();
                    if let Some(obj) = masked.as_object_mut() {
                        obj.insert("content".to_string(), json!(masked_content));
                    }
                    // The content just changed, so the stored count no longer
                    // describes it. Clearing forces a recount -- which is what
                    // V1 always did, so forgetting this would cost accuracy,
                    // not correctness. See `tokens::clear_token_hint`.
                    crate::agent::tokens::clear_token_hint(&mut masked);
                    out.push(masked);
                    continue;
                }
            }
        }
        out.push(msg.clone());
    }

    out
}

/// Tier 1: deterministic masking of large fenced code blocks.
pub fn apply_content_mask(
    messages: &[Value],
    reserve_floor_rowid: i64,
    cfg: &TokenManagementConfig,
) -> Vec<Value> {
    let head = cfg.message_mask_head_lines;
    let tail = cfg.message_mask_tail_lines;
    let mut out = Vec::new();

    for msg in messages {
        let role = msg.get("role").and_then(|v| v.as_str());
        let rowid = msg.get("rowid").and_then(|v| v.as_i64());

        if role != Some("user") && role != Some("assistant") {
            out.push(msg.clone());
            continue;
        }
        if rowid.is_none() || rowid.unwrap() >= reserve_floor_rowid {
            out.push(msg.clone());
            continue;
        }

        let content = match msg.get("content").and_then(|v| v.as_str()) {
            Some(c) => c,
            None => {
                out.push(msg.clone());
                continue;
            }
        };

        if !content.contains("```") {
            out.push(msg.clone());
            continue;
        }

        let masked_content = FENCE_RE
            .replace_all(content, |caps: &regex::Captures| {
                mask_code_block(&caps[0], head, tail)
            })
            .to_string();

        if masked_content == content {
            out.push(msg.clone());
        } else {
            let mut masked = msg.clone();
            if let Some(obj) = masked.as_object_mut() {
                obj.insert("content".to_string(), json!(masked_content));
            }
            crate::agent::tokens::clear_token_hint(&mut masked);
            out.push(masked);
        }
    }

    out
}

/// Groups rows into exchanges: each exchange starts at a `role="user"` message.
pub fn group_into_exchanges(rows: &[Value]) -> Vec<Vec<Value>> {
    let mut exchanges: Vec<Vec<Value>> = Vec::new();
    let mut current = Vec::new();

    for row in rows {
        if row.get("role").and_then(|v| v.as_str()) == Some("user") && !current.is_empty() {
            exchanges.push(current);
            current = Vec::new();
        }
        current.push(row.clone());
    }
    if !current.is_empty() {
        exchanges.push(current);
    }

    exchanges
}

/// Returns the rowid of the first message in the reserved live tail.
///
/// A `reserve_exchanges <= 0` or one that covers every exchange historically
/// fell into `&exchanges[len - reserve..]`, which is an empty slice for
/// `reserve == 0` and panicked on `reserved[0][0]` — a `SummarizerConfig`
/// with `reserve_exchanges: 0` (or a session with very few exchanges) could
/// kill an otherwise-healthy compaction pass. Both degenerate cases now
/// return the earliest rowid (nothing is excluded from folding).
pub fn find_reserve_floor_rowid(rows: &[Value], reserve_exchanges: i32) -> i64 {
    find_reserve_floor_rowid_budgeted(rows, reserve_exchanges, 0)
}

/// `find_reserve_floor_rowid`, but the reserved live tail must also *fit* in
/// `budget_tokens`. Pass `0` (or less) to disable the budget and get the
/// historical exchange-only behaviour.
///
/// This exists because the exchange-only rule made long agentic turns
/// structurally uncompactable. `group_into_exchanges` starts an exchange at
/// each `role:"user"` message, so a fifty-step research turn is **one**
/// exchange. With `reserve_exchanges = 3`, any session with three or fewer
/// user turns hit the `exchanges.len() <= reserve` arm, got the earliest
/// rowid, and every shrink path keyed off that floor then had nothing to work
/// on: `run_compaction_inner` found no candidate rows and bailed,
/// `emergency_trim` returned its input untouched, and the tool/content masks
/// masked nothing. Even `/compact` with `force = true` could not help — force
/// bypasses the high-water gate, not an empty candidate set. The session was
/// unrecoverable except by starting a new chat.
///
/// So the reserve now *yields* under pressure instead of disabling folding:
/// drop to fewer exchanges, and when even a single exchange is too big to
/// reserve, fall back to reserving a number of trailing **messages** that
/// fits. Reserving less is always safe — it only ever makes more history
/// eligible for folding.
pub fn find_reserve_floor_rowid_budgeted(
    rows: &[Value],
    reserve_exchanges: i32,
    budget_tokens: i32,
) -> i64 {
    let exchanges = group_into_exchanges(rows);
    let earliest = || {
        rows.first()
            .and_then(|r| r.get("rowid").and_then(|v| v.as_i64()))
            .unwrap_or(0)
    };
    let rowid_of = |v: &Value| v.get("rowid").and_then(|r| r.as_i64()).unwrap_or(0);

    if reserve_exchanges <= 0 {
        return earliest();
    }
    if budget_tokens <= 0 {
        // Unbudgeted: historical behaviour, verbatim.
        if exchanges.len() <= reserve_exchanges as usize {
            return earliest();
        }
        let reserved = &exchanges[exchanges.len() - reserve_exchanges as usize..];
        return rowid_of(&reserved[0][0]);
    }

    // Widest reserve that fits, narrowing toward one exchange.
    let max_n = (reserve_exchanges as usize).min(exchanges.len());
    for n in (1..=max_n).rev() {
        let reserved = &exchanges[exchanges.len() - n..];
        let tokens: i32 = reserved
            .iter()
            .map(|ex| count_messages_tokens(ex))
            .sum::<i32>();
        if tokens <= budget_tokens {
            let floor = rowid_of(&reserved[0][0]);
            // Reserving every exchange means nothing is foldable, which is
            // the state we are trying to escape — only accept it when there
            // genuinely is nothing older to fold.
            if n < exchanges.len() || exchanges.len() == 1 {
                return floor;
            }
            return earliest();
        }
    }

    // Even the final exchange is over budget: reserve trailing *messages*.
    reserve_floor_by_messages(rows, budget_tokens).unwrap_or_else(earliest)
}

/// Walk backwards accumulating tokens until `budget_tokens` is spent, then
/// return the rowid of the first message to keep.
///
/// The boundary is snapped so it can never orphan a `role:"tool"` message
/// from the assistant `tool_calls` message that produced it — an
/// OpenAI-compatible endpoint rejects a `tool_call_id` with no matching call,
/// so a "smaller" history that splits a pair is not smaller, it is a 400.
/// Snapping forward (dropping the orphaned results too) is always safe;
/// snapping backwards would grow the reserved region past its budget.
///
/// Returns `None` when the region cannot be split usefully — a single message
/// over budget has nothing to give, and the caller falls back to the earliest
/// rowid.
fn reserve_floor_by_messages(rows: &[Value], budget_tokens: i32) -> Option<i64> {
    if rows.len() < 2 {
        return None;
    }
    let mut spent = 0i32;
    // Never reserve the whole region: index 0 must stay foldable.
    let mut first_kept = rows.len() - 1;
    for idx in (1..rows.len()).rev() {
        spent = spent.saturating_add(count_message_tokens(&rows[idx]));
        if spent > budget_tokens {
            break;
        }
        first_kept = idx;
    }
    let is_tool = |i: usize| rows[i].get("role").and_then(|r| r.as_str()) == Some("tool");

    // Snap the boundary off an orphaned tool result. Forward first (drop the
    // orphans too, staying within budget); if that runs off the end there is
    // nothing left to retain, so snap backwards instead and reserve the
    // assistant message that owns them. Going slightly over budget beats
    // returning an empty tail — and beats reserving the entire history, which
    // is what the caller falls back to.
    let mut forward = first_kept;
    while forward < rows.len() && is_tool(forward) {
        forward += 1;
    }
    if forward < rows.len() {
        first_kept = forward;
    } else {
        while first_kept > 0 && is_tool(first_kept) {
            first_kept -= 1;
        }
    }
    if first_kept == 0 || first_kept >= rows.len() {
        return None;
    }
    rows[first_kept].get("rowid").and_then(|r| r.as_i64())
}

/// Synchronous emergency trim: drop whole exchanges from eligible region.
pub fn emergency_trim(
    messages: &[Value],
    reserve_floor_rowid: i64,
    target_tokens: i32,
) -> Vec<Value> {
    let eligible: Vec<Value> = messages
        .iter()
        .filter(|m| {
            m.get("rowid")
                .and_then(|v| v.as_i64())
                .map(|r| r < reserve_floor_rowid)
                .unwrap_or(false)
        })
        .cloned()
        .collect();

    let reserved: Vec<Value> = messages
        .iter()
        .filter(|m| {
            !m.get("rowid")
                .and_then(|v| v.as_i64())
                .map(|r| r < reserve_floor_rowid)
                .unwrap_or(false)
        })
        .cloned()
        .collect();

    if eligible.is_empty() {
        return messages.to_vec();
    }

    let mut exchanges = group_into_exchanges(&eligible);
    let mut total = count_messages_tokens(messages);
    let mut dropped_count = 0;

    while total > target_tokens && !exchanges.is_empty() {
        let victim = exchanges.remove(0);
        total -= count_messages_tokens(&victim);
        dropped_count += victim.len();
    }

    let mut result: Vec<Value> = Vec::new();
    if dropped_count > 0 {
        result.push(json!({
            "role": "system",
            "content": format!("[{} earlier tool interactions elided to fit context]", dropped_count)
        }));
    }

    for exchange in exchanges {
        result.extend(exchange);
    }
    result.extend(reserved);

    result
}

/// Split messages into tool-call groups: every `role:"tool"` message joins
/// the group opened by the message before it. Splitting anywhere other than a
/// group boundary orphans a `tool_call_id` from the assistant `tool_calls`
/// that produced it, which an OpenAI-compatible endpoint rejects with a 400.
fn group_by_tool_calls(messages: &[Value]) -> Vec<std::ops::Range<usize>> {
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    for (i, msg) in messages.iter().enumerate() {
        let is_tool = msg.get("role").and_then(|r| r.as_str()) == Some("tool");
        match groups.last_mut() {
            Some(last) if is_tool => last.end = i + 1,
            _ => groups.push(i..i + 1),
        }
    }
    groups
}

/// Number of trailing groups the in-turn shrink will never touch: the model's
/// most recent call and its results, plus the one before it. Below that the
/// model loses the thread of what it was just doing.
const LIVE_SHRINK_PROTECTED_TAIL_GROUPS: usize = 2;

/// Shrink the messages of a turn *in flight* so the next provider request
/// fits, returning `None` when nothing could be given up.
///
/// This is the piece the wrap-up valve was missing. The valve can stop a turn
/// from growing — it withdraws tools and clamps `max_tokens` — but it then
/// sends the same oversized history one more time, so once the history alone
/// exceeds the window the valve's own request is the one that 400s. Nothing
/// here calls the summarizer or touches the database: it is synchronous
/// arithmetic and slicing on the outgoing array, cheap enough to sit directly
/// in front of `chat_completion`.
///
/// It cannot reuse the rowid-keyed `apply_tool_mask`/`emergency_trim` path,
/// because the messages that actually blow the window are the ones this turn
/// just appended — assistant replies and tool results that have no `rowid`
/// until they are persisted, and which those functions therefore treat as
/// permanently reserved. Eligibility here is positional instead.
///
/// Escalates in two phases, both oldest-first and both stopping the moment the
/// budget is met: mask the tool output in eligible groups, then drop eligible
/// groups whole, leaving a note in their place. `role:"system"` messages, the
/// first group (the anchored user message), and the last
/// `LIVE_SHRINK_PROTECTED_TAIL_GROUPS` groups are never touched.
pub fn shrink_live_turn(
    messages: &[Value],
    budget_tokens: i32,
    cfg: &TokenManagementConfig,
) -> Option<Vec<Value>> {
    if budget_tokens <= 0 || count_messages_tokens(messages) <= budget_tokens {
        return None;
    }
    let groups = group_by_tool_calls(messages);
    if groups.len() <= LIVE_SHRINK_PROTECTED_TAIL_GROUPS + 1 {
        return None;
    }
    // `system` messages are injected instructions (persona, the wrap-up
    // notice) and are small; `user` messages are what the turn is *for*.
    // Neither is ever dropped — only assistant replies and tool results.
    let droppable = |g: &std::ops::Range<usize>| {
        !matches!(
            messages[g.start].get("role").and_then(|r| r.as_str()),
            Some("system") | Some("user")
        )
    };
    let eligible: Vec<std::ops::Range<usize>> = groups
        [1..groups.len() - LIVE_SHRINK_PROTECTED_TAIL_GROUPS]
        .iter()
        .filter(|g| droppable(g))
        .cloned()
        .collect();

    let head = cfg.tool_mask_head.max(0) as usize;
    let tail = cfg.tool_mask_tail.max(0) as usize;
    let mut out = messages.to_vec();
    let mut changed = false;

    // Phase 1 — mask tool output in place. Preserves the shape of the turn
    // (every call still has its result), just not the bulk.
    for group in &eligible {
        if count_messages_tokens(&out) <= budget_tokens {
            break;
        }
        for idx in group.clone() {
            if out[idx].get("role").and_then(|r| r.as_str()) != Some("tool") {
                continue;
            }
            let Some(content) = out[idx].get("content").and_then(|c| c.as_str()) else {
                continue;
            };
            if let Some(masked) = mask_tool_content(content, head, tail) {
                if let Some(obj) = out[idx].as_object_mut() {
                    obj.insert("content".to_string(), json!(masked));
                }
                crate::agent::tokens::clear_token_hint(&mut out[idx]);
                changed = true;
            }
        }
    }

    // Phase 2 — drop whole groups. Only reached when masking every eligible
    // result still left the request over budget, which means the assistant's
    // own replies are the bulk.
    if count_messages_tokens(&out) > budget_tokens {
        let mut dropped: Vec<usize> = Vec::new();
        for group in &eligible {
            if count_messages_tokens(&out) <= budget_tokens {
                break;
            }
            for idx in group.clone() {
                // A tombstone rather than a removal, so the indices in
                // `eligible` stay valid for the rest of the walk; the nulls
                // are filtered out once at the end.
                out[idx] = Value::Null;
                dropped.push(idx);
            }
            changed = true;
        }
        if !dropped.is_empty() {
            let notice = json!({
                "role": "system",
                "content": format!(
                    "[{} earlier steps of this turn were elided to stay within the \
                     context window. Re-run a tool if you need its output again.]",
                    dropped.len()
                )
            });
            out[dropped[0]] = notice;
            out.retain(|m| !m.is_null());
        }
    }

    // Phase 3 — mask the protected tail too. Reached only when giving up
    // every eligible group still was not enough, which means the most recent
    // results are themselves bigger than the whole window. Masking keeps the
    // turn structurally valid (each call still has its result) where dropping
    // the tail would strand the model with no idea what it just did, so this
    // is the last thing tried and the first thing that is still safe.
    if count_messages_tokens(&out) > budget_tokens {
        for idx in 0..out.len() {
            if out[idx].get("role").and_then(|r| r.as_str()) != Some("tool") {
                continue;
            }
            let masked = out[idx]
                .get("content")
                .and_then(|c| c.as_str())
                .and_then(|c| mask_tool_content(c, head, tail));
            if let Some(masked) = masked {
                if let Some(obj) = out[idx].as_object_mut() {
                    obj.insert("content".to_string(), json!(masked));
                }
                crate::agent::tokens::clear_token_hint(&mut out[idx]);
                changed = true;
            }
            if count_messages_tokens(&out) <= budget_tokens {
                break;
            }
        }
    }

    changed.then_some(out)
}

#[derive(Debug, Clone)]
pub struct CompactionResult {
    pub messages_compacted: usize,
    pub tokens_before: i32,
    pub tokens_after: i32,
}

/// Why a compaction pass did nothing.
///
/// Compaction used to return a bare `Option`, so all nine of its failure paths
/// — no candidates, summarizer error, lock held, write failure — arrived at the
/// caller indistinguishable from "nothing needed folding". That was invisible
/// in the one place it mattered most: when a turn overflows the window, the
/// agent tells the user "It is being compacted — send your message again", and
/// if the compaction it just spawned silently did nothing, sending again
/// produces exactly the same error. Forever. The advice was unfalsifiable from
/// the user's side and simply wrong.
///
/// Carrying a reason lets that message tell the truth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionSkip {
    /// Summarization is switched off in config.
    Disabled,
    /// Another compaction for this session is already running.
    LockHeld,
    /// Nothing old enough to fold — the normal, healthy "no-op".
    NothingToFold,
    /// The foldable region has not yet reached the trigger threshold.
    BelowThreshold,
    /// The summarizer model itself failed or was unreachable.
    SummarizerFailed(String),
    /// Reading or writing session state failed.
    StorageFailed(String),
}

impl CompactionSkip {
    /// A stable machine-readable code, so a client can act on the reason
    /// (wait for a pass in progress, reopen a chat with nothing left to fold)
    /// without matching the user-facing text.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::LockHeld => "lock_held",
            Self::NothingToFold => "nothing_to_fold",
            Self::BelowThreshold => "below_threshold",
            Self::SummarizerFailed(_) => "summarizer_failed",
            Self::StorageFailed(_) => "storage_failed",
        }
    }

    /// A short, user-facing explanation. Deliberately plain: this reaches the
    /// chat UI, where "check the backend is healthy" was the entire vocabulary
    /// before.
    pub fn message(&self) -> String {
        match self {
            Self::Disabled => "Automatic summarization is turned off in settings.".into(),
            Self::LockHeld => "Another compaction for this chat is already running.".into(),
            Self::NothingToFold => "Nothing old enough to compact yet.".into(),
            Self::BelowThreshold => {
                "Not enough older history to compact yet — the recent turns are what is \
                 filling the window."
                    .into()
            }
            Self::SummarizerFailed(e) => {
                format!("The summarizer model could not be reached or failed: {e}")
            }
            Self::StorageFailed(e) => format!("Saving the compacted history failed: {e}"),
        }
    }
}

/// Guidance for the summarizer model. The actual schema (`MEMORY_SLOTS_SCHEMA`)
/// constrains the output shape; this prose steers *content* (only new items,
/// no restatement) and describes what each field is for.
const SUMMARIZER_INSTRUCTIONS: &str =
    "You are compacting the history of a conversation between a user and an AI \
     assistant (research, writing, planning or code). You are given EXISTING \
     PROJECT MEMORY (already known) and a NEW CHUNK of the conversation. \
     Extract ONLY items from the new chunk that existing memory does not \
     already cover: do not repeat existing items or restate the history. \
     active_artifacts holds up to 3 named deliverables as short verbatim \
     excerpts (at most about 250 words each), never a whole document; \
     decision_rationale holds distinct decisions with their why (at most 10, \
     only new ones); exact_identifiers holds exact file names, paths, URLs and \
     symbols exactly as written; user_facts_and_entities holds facts about the \
     user and the named people, works and organizations involved. Set \
     current_task_state to the immediate focus or next step as of the end of \
     the new chunk. Write only the JSON values, with no notes to yourself, and \
     respond with JSON matching the given schema only.";

/// Added to the instructions when the decision model marked key exchanges.
const KEY_INSTRUCTION: &str = "Lines marked [KEY] carry decisions, requirements, results or \
     facts the user stated: make sure their substance is kept in memory.";

/// A message's mark from the decision model (`judge_exchanges`), carried on
/// the message itself until the summarizer prompt is built.
const MARK_KEY: &str = "_compaction";
/// Pure filler: left out of the summarizer prompt, still folded past.
const MARK_DROP: &str = "drop";
/// Must survive into memory: marked `[KEY]` for the summarizer.
const MARK_KEY_EXCHANGE: &str = "key";

/// Asked of the whole exchange, one exchange per call: rating several
/// exchanges in one shared state did not work — the model could not tell
/// which exchange a question was about.
const FILLER_QUESTION: &str = "Is this exchange only filler — thanks, okay, greetings or small \
     talk — with nothing worth remembering?";

/// The key mark: three questions asked of the user's message alone, combined
/// as `max(P(rule), P(fact)) × (1 − P(one-off))`.
///
/// Measured against Qwen-labelled exchanges from 146 turns of real chats, the
/// earlier single question ("a decision, requirement, deadline or constraint
/// the user stated, or a result that was produced", over the whole exchange)
/// ranked key exchanges no better than chance (AUC 0.51): any reply carrying a
/// result counted. This combination reached AUC 0.78; the one-off penalty is
/// what does most of the work (0.63 without it).
const RULE_QUESTION: &str = "Does the user set a lasting rule, decision, constraint or preference \
     for the rest of the work (not a one-off request)?";
const FACT_QUESTION: &str =
    "Does the user state a fact about themselves, their project, their setup or their situation?";
const ONE_OFF_QUESTION: &str = "Is the user's message only a new one-off request, a question, \
     'continue' or 'try again', with no lasting rule, decision or fact in it?";
/// The most exchanges rated per pass (two calls each).
const JUDGE_MAX: usize = 40;
/// Each call's budget. Compaction runs in the background.
const JUDGE_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);
/// Characters of each message shown to the filler question.
const JUDGE_MESSAGE_CHARS: usize = 600;
/// Characters of the user's message shown to the key questions.
const JUDGE_USER_CHARS: usize = 1_200;

/// The user's message in an exchange, as the key questions see it.
fn user_text(exchange: &[Value]) -> Option<String> {
    let m = exchange
        .iter()
        .find(|m| m.get("role").and_then(|v| v.as_str()) == Some("user"))?;
    let content = m.get("content").map(render_content_as_text).unwrap_or_default();
    let short: String = content.chars().take(JUDGE_USER_CHARS).collect();
    Some(format!("user: {short}"))
}

/// The key score from the three answers.
fn key_score(p_rule: f32, p_fact: f32, p_one_off: f32) -> f32 {
    p_rule.max(p_fact) * (1.0 - p_one_off)
}

/// One exchange as the judge sees it.
fn exchange_text(exchange: &[Value]) -> String {
    exchange
        .iter()
        .map(|m| {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("unknown");
            if role == "tool" {
                return "tool: [tool result]".to_string();
            }
            let content = m.get("content").map(render_content_as_text).unwrap_or_default();
            let short: String = content.chars().take(JUDGE_MESSAGE_CHARS).collect();
            format!("{role}: {short}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Rate the oldest exchanges with the app's decision model (the `compaction`
/// feature): `(P(filler), key score)` per exchange, or `None` where no answer
/// came back. Two calls per exchange — filler over the whole exchange, the key
/// questions over the user's message — since they look at different text. The
/// first failure stops the rating — the rest stay unrated, which leaves them
/// exactly as they would have been.
async fn judge_exchanges(
    hub: &crate::decider::DeciderHub,
    app_id: &str,
    exchanges: &[Vec<Value>],
) -> Vec<Option<(f32, f32)>> {
    use crate::decider::{Feature, Question};
    let mut out = vec![None; exchanges.len()];
    let filler_q = vec![("filler".to_string(), Question::yes_no(FILLER_QUESTION))];
    let key_q = vec![
        ("rule".to_string(), Question::yes_no(RULE_QUESTION)),
        ("fact".to_string(), Question::yes_no(FACT_QUESTION)),
        ("one_off".to_string(), Question::yes_no(ONE_OFF_QUESTION)),
    ];
    for (slot, ex) in out.iter_mut().zip(exchanges).take(JUDGE_MAX) {
        let Some(filler) = hub
            .ask(app_id, Feature::Compaction, &exchange_text(ex), &filler_q, JUDGE_BUDGET)
            .await
        else {
            break;
        };
        let Some(p_filler) = filler.get("filler").and_then(|a| a.yes) else {
            break;
        };
        // An exchange with no user message (a run that starts mid-turn) can
        // only be judged for filler.
        let key = match user_text(ex) {
            Some(text) => {
                let Some(answers) = hub
                    .ask(app_id, Feature::Compaction, &text, &key_q, JUDGE_BUDGET)
                    .await
                else {
                    break;
                };
                let p = |name: &str| answers.get(name).and_then(|a| a.yes);
                match (p("rule"), p("fact"), p("one_off")) {
                    (Some(r), Some(f), Some(o)) => key_score(r, f, o),
                    _ => 0.0,
                }
            }
            None => 0.0,
        };
        *slot = Some((p_filler, key));
    }
    out
}

/// Put the judge's verdict on an exchange's messages. Returns whether it was
/// dropped (left out of the summarizer prompt).
fn mark_exchange(
    exchange: &mut [Value],
    rating: Option<(f32, f32)>,
    drop_min: f32,
    key_min: f32,
) -> bool {
    let mark = match rating {
        Some((p_filler, _)) if p_filler >= drop_min => MARK_DROP,
        Some((_, key)) if key >= key_min => MARK_KEY_EXCHANGE,
        _ => return false,
    };
    for m in exchange.iter_mut() {
        if let Some(obj) = m.as_object_mut() {
            obj.insert(MARK_KEY.to_string(), json!(mark));
        }
    }
    mark == MARK_DROP
}

/// Render a message `content` value as plain prompt text. Text blocks pass
/// through; every non-text block (base64 image payloads, etc.) collapses
/// into a single `[N image(s) attached]` placeholder so structured content
/// never inlines megabytes of base64 into a prompt.
pub fn render_content_as_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => render_blocks_as_text(blocks),
        other => other.to_string(),
    }
}

/// The stored-row form of `render_content_as_text`: `content_format ==
/// "blocks"` rows carry their block array as a JSON *string* (see
/// `context::builder::save_messages`); anything else is plain text already.
/// An unparseable blocks payload passes through unchanged rather than
/// dropping content.
pub fn stored_content_as_text(content: &str, content_format: Option<&str>) -> String {
    if content_format == Some("blocks") {
        if let Ok(Value::Array(blocks)) = serde_json::from_str::<Value>(content) {
            return render_blocks_as_text(&blocks);
        }
    }
    content.to_string()
}

fn render_blocks_as_text(blocks: &[Value]) -> String {
    let mut texts: Vec<&str> = Vec::new();
    let mut images = 0usize;
    for block in blocks {
        match block.get("type").and_then(|t| t.as_str()) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                    texts.push(t);
                }
            }
            _ => images += 1,
        }
    }
    let mut out = texts.join("\n");
    if images > 0 {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("[{images} image(s) attached]"));
    }
    out
}

/// Build the prompt for the summarizer to extract memory from a chunk.
pub fn build_summarizer_prompt(existing_slots: Option<&Value>, chunk: &[Value]) -> Vec<Value> {
    let existing_block = existing_slots
        .map(|v| v.to_string())
        .unwrap_or_else(|| "(none yet)".to_string());

    let mut chunk_lines = Vec::new();
    let mut any_key = false;
    for msg in chunk {
        let mark = msg.get(MARK_KEY).and_then(|v| v.as_str());
        if mark == Some(MARK_DROP) {
            continue;
        }
        let role = msg
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        // Blocks content (image attachments) collapses to a placeholder —
        // never inline base64 payloads into the summarizer prompt.
        let content_str = msg
            .get("content")
            .map(render_content_as_text)
            .unwrap_or_default();

        let content_with_tools = if let Some(tc) = msg.get("tool_calls") {
            format!("{content_str} [tool_calls: {}]", tc)
        } else {
            content_str
        };

        if mark == Some(MARK_KEY_EXCHANGE) {
            any_key = true;
            chunk_lines.push(format!("[KEY] {role}: {content_with_tools}"));
        } else {
            chunk_lines.push(format!("{role}: {content_with_tools}"));
        }
    }

    let instructions = if any_key {
        format!("{SUMMARIZER_INSTRUCTIONS} {KEY_INSTRUCTION}")
    } else {
        SUMMARIZER_INSTRUCTIONS.to_string()
    };
    vec![
        json!({
            "role": "system",
            "content": instructions
        }),
        json!({
            "role": "user",
            "content": format!(
                "EXISTING PROJECT MEMORY:\n{}\n\nNEW CHUNK:\n{}",
                existing_block,
                chunk_lines.join("\n")
            )
        }),
    ]
}

/// Full compaction pass for one session. Wraps the actual work
/// (`run_compaction_inner`) in a compare-and-swap lock so overlapping
/// triggers for the same session (compaction fires fire-and-forget after
/// every turn) can't race on `compacted_through_rowid`/`memory_slots`;
/// stale locks (left behind by a crashed pass) are reclaimed after
/// `2 * summarizer_cfg.timeout_s`.
///
/// `force` bypasses the automatic token threshold (`total_tokens <=
/// high_water` early-return in `run_compaction_inner`): the manual `/compact`
/// command sets it so a short-but-live session still folds into memory, while
/// the post-turn automatic call always passes `false` and keeps the old
/// budget-gated behavior.
#[allow(clippy::too_many_arguments)]
pub async fn run_compaction(
    pool: &SqlitePool,
    session_id: &str,
    summarizer: &SummarizerChain,
    provider_id: Option<&str>,
    provider_model: Option<String>,
    token_cfg: &TokenManagementConfig,
    summarizer_cfg: &SummarizerConfig,
    memory_cfg: &MemoryConfig,
    context_length: i32,
    force: bool,
    decider: Option<&crate::decider::DeciderHub>,
) -> Result<CompactionResult, CompactionSkip> {
    if !summarizer_cfg.enabled {
        return Err(CompactionSkip::Disabled);
    }

    // Cheap pre-check before the lock and the history load: the foldable
    // region can never hold more than every stored count after the
    // watermark, so when that sum is under the trigger there is nothing to
    // do. Only trusted when every row carries a count; a row without one is
    // counted properly by the full pass.
    if !force {
        if let Ok(Some(session)) = sessions::get_session(pool, session_id).await {
            if let Ok((sum, uncounted)) = sessions::uncompacted_token_sum(
                pool,
                session_id,
                session.compacted_through_rowid,
            )
            .await
            {
                if uncounted == 0 && sum <= compaction_high_water(token_cfg, context_length) as i64 {
                    return Err(CompactionSkip::BelowThreshold);
                }
            }
        }
    }

    // A pass commits after every chunk and refreshes the lock each time (see
    // `commit_compaction_step`), so the lock is only stale once a single
    // summarizer call has overrun: the local leg's wait plus the provider
    // leg's overall cap, with a margin. Sized from the old `2 x timeout_s`,
    // the lock went "stale" in the middle of a healthy pass and a second pass
    // joined it.
    let one_call = super::summarizer_chain::SUMMARIZER_OVERALL_TIMEOUT.as_secs_f64() * 2.0 + 60.0;
    let stale_after =
        chrono::Duration::seconds((summarizer_cfg.timeout_s * 2.0).max(one_call).ceil() as i64);
    match sessions::try_acquire_compaction_lock(pool, session_id, stale_after).await {
        Ok(true) => {}
        _ => return Err(CompactionSkip::LockHeld),
    }
    // Released however the pass ends, including when its task is aborted (a
    // new turn cancels the session's background work). Released in ordinary
    // code, an aborted pass left the lock held until it went stale, and the
    // pass the next overflow started was refused meanwhile.
    let _lock = CompactionLock {
        pool: pool.clone(),
        session_id: session_id.to_string(),
    };

    run_compaction_inner(
        pool,
        session_id,
        summarizer,
        provider_id,
        provider_model,
        token_cfg,
        summarizer_cfg,
        memory_cfg,
        context_length,
        force,
        decider,
    )
    .await
}

/// Holds a session's compaction lock; releases it on drop.
struct CompactionLock {
    pool: SqlitePool,
    session_id: String,
}

impl Drop for CompactionLock {
    fn drop(&mut self) {
        let pool = self.pool.clone();
        let session_id = std::mem::take(&mut self.session_id);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = sessions::release_compaction_lock(&pool, &session_id).await;
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_compaction_inner(
    pool: &SqlitePool,
    session_id: &str,
    summarizer: &SummarizerChain,
    provider_id: Option<&str>,
    provider_model: Option<String>,
    token_cfg: &TokenManagementConfig,
    summarizer_cfg: &SummarizerConfig,
    memory_cfg: &MemoryConfig,
    context_length: i32,
    force: bool,
    decider: Option<&crate::decider::DeciderHub>,
) -> Result<CompactionResult, CompactionSkip> {
    let session = match sessions::get_session(pool, session_id).await.ok().flatten() {
        Some(s) => s,
        None => return Err(CompactionSkip::StorageFailed("session not found".into())),
    };

    let compacted_through = session.compacted_through_rowid;
    let existing_slots = session
        .memory_slots
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok());

    // Fetch messages after compacted_through
    let rows = match crate::storage::messages::get_messages_after_rowid(
        pool,
        session_id,
        compacted_through,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return Err(CompactionSkip::StorageFailed(e.to_string())),
    };

    if rows.is_empty() {
        return Err(CompactionSkip::NothingToFold);
    }

    // Convert to Value format
    let mut values: Vec<Value> = Vec::new();
    for row in &rows {
        let mut msg = serde_json::Map::new();
        msg.insert("rowid".to_string(), json!(row.rowid));
        msg.insert("role".to_string(), json!(row.role));
        if let Some(ref c) = row.content {
            // `blocks` rows (image attachments) store base64 payloads —
            // collapse them to a placeholder or the summarizer prompt
            // inherits megabytes of base64 (billed at 256 tokens/image).
            msg.insert(
                "content".to_string(),
                json!(stored_content_as_text(c, row.content_format.as_deref())),
            );
        }
        if let Some(ref tc) = row.tool_calls {
            if let Ok(parsed) = serde_json::from_str(tc) {
                msg.insert("tool_calls".to_string(), parsed);
            }
        }
        if let Some(ref tcid) = row.tool_call_id {
            msg.insert("tool_call_id".to_string(), json!(tcid));
        }
        values.push(Value::Object(msg));
    }

    // Remove system messages
    let values: Vec<Value> = values
        .into_iter()
        .filter(|v| v.get("role").and_then(|r| r.as_str()) != Some("system"))
        .collect();

    if values.is_empty() {
        return Err(CompactionSkip::NothingToFold);
    }

    // Budgeted by the fold target: if the reserved tail alone is larger than
    // what compaction is trying to get the whole region down to, reserving it
    // in full makes the pass unable to succeed by construction. Letting the
    // reserve narrow instead is what makes a single long agentic turn
    // compactable at all.
    let reserve_floor = find_reserve_floor_rowid_budgeted(
        &values,
        summarizer_cfg.reserve_exchanges,
        (context_length as f64 * token_cfg.compaction_target_ratio) as i32,
    );
    // Rows come in rowid order, so the candidates are a prefix: borrowed,
    // not copied (the region can hold large tool outputs).
    let candidate_len = values
        .iter()
        .take_while(|v| {
            v.get("rowid")
                .and_then(|r| r.as_i64())
                .map(|r| r < reserve_floor)
                .unwrap_or(false)
        })
        .count();
    let candidate_rows: &[Value] = &values[..candidate_len];

    if candidate_rows.is_empty() {
        // Everything still live is inside the reserve floor: the recent turns
        // themselves are what fills the window, and there is nothing older to
        // fold. `force` cannot help — it bypasses the high-water gate, not an
        // empty candidate set.
        return Err(CompactionSkip::NothingToFold);
    }

    let high_water = compaction_high_water(token_cfg, context_length);
    let low_water = (context_length as f64 * token_cfg.compaction_target_ratio) as i32;

    // Sum only the FOLDABLE rows' tokens, not `rows.iter()` as a whole. The
    // old `total_tokens` included the reserved live tail (never foldable) and
    // the system rows already dropped from `values`, inflating the fold
    // region's real size — the trigger fired earlier than the foldable
    // region warranted and the fold loop started from that inflated total,
    // stopping high above low-water. Base both the trigger and the fold
    // budget on the candidate region only.
    // Indexed once rather than a linear `rows.iter().find(...)` per lookup.
    // This closure is called once per candidate row for the trigger sum and
    // then again per row per exchange in the fold loop below, so the scan made
    // the whole pass O(n²) over the uncompacted region.
    // A row without a stored count is counted here, as the prompt builder
    // does: treated as free, it hid a whole history (imported chats) from the
    // trigger while the real prompt overflowed.
    let tokens_by_rowid: HashMap<i64, i64> = rows
        .iter()
        .map(|r| {
            let stored = r.token_count.unwrap_or(0) as i64;
            let n = if stored > 0 {
                stored
            } else {
                let text = r
                    .content
                    .as_deref()
                    .map(|c| stored_content_as_text(c, r.content_format.as_deref()))
                    .unwrap_or_default();
                count_text_tokens(&text) as i64
                    + r.tool_calls.as_deref().map_or(0, |t| count_text_tokens(t) as i64)
            };
            (r.rowid, n)
        })
        .collect();
    let token_of = |rowid: i64| -> i64 { tokens_by_rowid.get(&rowid).copied().unwrap_or(0) };
    let foldable_tokens: i64 = candidate_rows
        .iter()
        .filter_map(|v| v.get("rowid").and_then(|r| r.as_i64()))
        .map(&token_of)
        .sum();

    if !force && foldable_tokens <= high_water as i64 {
        return Err(CompactionSkip::BelowThreshold);
    }

    let mut candidate_exchanges = group_into_exchanges(candidate_rows);

    // The decision model, when the app has one with `compaction` on, rates
    // each exchange: confident filler is left out of the summarizer prompt
    // (still folded past, so it is gone from the live tail either way) and
    // key exchanges are marked so their substance survives. No judge, or no
    // answer, leaves every exchange as it was.
    let mut dropped = vec![false; candidate_exchanges.len()];
    if let Some(hub) = decider {
        let app_id = sessions::owner_of(pool, session_id).await.ok().flatten();
        if let Some(app_id) = app_id {
            if let Some(judge) = hub
                .enabled(&app_id, crate::decider::Feature::Compaction)
                .await
            {
                let drop_min = judge.config.thresholds.compaction_drop_min;
                let key_min = judge.config.thresholds.compaction_key_min;
                let ratings = judge_exchanges(hub, &app_id, &candidate_exchanges).await;
                for (i, ex) in candidate_exchanges.iter_mut().enumerate() {
                    dropped[i] = mark_exchange(ex, ratings[i], drop_min, key_min);
                }
                let n_dropped = dropped.iter().filter(|d| **d).count();
                if n_dropped > 0 || ratings.iter().any(|r| r.is_some_and(|(_, k)| k >= key_min)) {
                    hub.note_acted(&app_id, crate::decider::Feature::Compaction);
                }
                if n_dropped > 0 {
                    tracing::info!(session_id, n_dropped, "compaction: left filler exchanges out");
                }
            }
        }
    }

    // How much conversation one summarizer request may carry.
    //
    // Nothing used to bound this. The fold chunk grew until the *remaining*
    // history was under low-water, then went out in a single request together
    // with the whole existing memory-slot JSON — and on every platform but
    // Windows that request goes to the session's own chat model
    // (`SummarizerChain::via_router`). So the prompt sent to relieve a full
    // context window was routinely larger than the window itself: it 400'd, the
    // error was logged and swallowed, and the user was told to send their
    // message again, forever.
    //
    // The budget is the window less the instructions, the existing slots, the
    // reply and a margin. Anything that does not fit is folded by a later pass
    // below rather than dropped.
    let fold_budget = {
        let overhead =
            count_messages_tokens(&build_summarizer_prompt(existing_slots.as_ref(), &[]));
        // With a local summarizer (Windows), chunks are sized to its own
        // window, which is usually smaller than the chat model's: sized to
        // the chat model's, a chunk never fit and the local leg was skipped.
        let window = summarizer
            .local_window()
            .map_or(context_length, |w| w.min(context_length));
        let budget = window
            .saturating_sub(overhead)
            .saturating_sub(SUMMARIZER_REPLY_RESERVE)
            .saturating_sub(SUMMARIZER_PROMPT_MARGIN);
        // A window too small to hold even the overhead still gets a usable
        // floor: a chunk this size may overflow, but refusing to compact at all
        // guarantees the session stays broken, and one exchange is folded per
        // pass regardless (see the `is_empty` guard in the chunk loop).
        budget.max(1024) as i64
    };

    // Split the fold region into window-sized chunks, oldest first, stopping
    // once enough has been folded to bring the rest under low-water.
    let mut chunks: Vec<Vec<Value>> = Vec::new();
    let mut current: Vec<Value> = Vec::new();
    let mut current_tokens: i64 = 0;
    let mut remaining_tokens = foldable_tokens;

    // Exchanges are moved into chunks, not copied again.
    for (i, exchange) in candidate_exchanges.into_iter().enumerate() {
        let exchange_tokens: i64 = exchange
            .iter()
            .map(|v| token_of(v.get("rowid").and_then(|r| r.as_i64()).unwrap_or(0)))
            .sum();
        // A dropped exchange rides along so the watermark passes it, but adds
        // nothing to the prompt, so it costs the chunk nothing.
        if dropped[i] {
            current.extend(exchange);
            remaining_tokens -= exchange_tokens;
            if remaining_tokens <= low_water as i64 {
                break;
            }
            continue;
        }

        // Start a new chunk when this exchange would overflow the current one.
        // Never on an empty chunk: a single exchange larger than the whole
        // budget still has to go somewhere, and one oversized request that may
        // fail beats an infinite loop that certainly does nothing.
        if !current.is_empty() && current_tokens + exchange_tokens > fold_budget {
            chunks.push(std::mem::take(&mut current));
            current_tokens = 0;
        }
        current.extend(exchange);
        current_tokens += exchange_tokens;
        remaining_tokens -= exchange_tokens;

        if remaining_tokens <= low_water as i64 {
            break;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    if chunks.is_empty() {
        return Err(CompactionSkip::NothingToFold);
    }
    // Bound the work one turn can do. The watermark advances with each
    // successful pass, so whatever is left is folded by the next compaction
    // rather than lost.
    chunks.truncate(MAX_FOLD_PASSES);

    // Each successful chunk is committed at once: an aborted pass keeps what
    // it already paid for, and the next pass starts after it instead of
    // summarizing the same chunks again.
    let mut merged = existing_slots.clone().unwrap_or_else(|| json!({}));
    let mut watermark = compacted_through;
    // The owning app's choice of summarizer, read once per compaction.
    let choice = crate::agent::summarizer_model::for_session(pool, session_id).await;
    let mut folded_rows = 0usize;
    let mut tokens_folded: i64 = 0;
    let mut last_error: Option<String> = None;

    for chunk in &chunks {
        // A chunk of nothing but dropped filler has nothing to summarize; it
        // is folded past without a summarizer call.
        let all_dropped = chunk
            .iter()
            .all(|m| m.get(MARK_KEY).and_then(|v| v.as_str()) == Some(MARK_DROP));
        if !all_dropped {
            let masked = apply_tool_mask(chunk, reserve_floor, token_cfg);
            let prompt = build_summarizer_prompt(Some(&merged), &masked);
            // What the reply is checked against (`ground_slots`): the
            // existing memory and the chunk, as the summarizer saw them.
            let source = prompt
                .get(1)
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_string();
            match summarizer
                // A forced pass (the chat overflowed) never yields its slot:
                // it is what lets the chat's next message fit.
                .structured_chat_summarize(
                    &choice,
                    provider_id,
                    provider_model.clone(),
                    prompt,
                    &MEMORY_SLOTS_SCHEMA,
                    !force,
                )
                .await
            {
                Ok(new_slots) => {
                    let new_slots = ground_slots(&new_slots, &source);
                    merged = consolidate_slot_if_needed(
                        merge_memory_slots(Some(&merged), &new_slots),
                        summarizer_cfg.max_slot_items,
                        memory_cfg.artifacts_max_tokens,
                    );
                }
                Err(e) => {
                    // Never fail the turn or corrupt state on a bad summarizer
                    // pass. Earlier chunks are already committed: partial
                    // progress is what lets a session that only just
                    // overflowed recover on the next turn instead of getting
                    // stuck at exactly the same point every time.
                    tracing::warn!(
                        "compaction: summarizer call failed for session {session_id}: {e}"
                    );
                    last_error = Some(e.to_string());
                    break;
                }
            }
        }

        let Some(new_watermark) = chunk
            .last()
            .and_then(|v| v.get("rowid").and_then(|r| r.as_i64()))
        else {
            continue;
        };
        let slots_json = match serde_json::to_string(&merged) {
            Ok(j) => j,
            Err(e) => return Err(CompactionSkip::StorageFailed(e.to_string())),
        };
        match sessions::commit_compaction_step(
            pool,
            session_id,
            &slots_json,
            new_watermark,
            watermark,
        )
        .await
        {
            Ok(true) => {}
            // Another pass moved the watermark: its result stands, and this
            // one's is discarded rather than written over it.
            Ok(false) => {
                tracing::warn!(
                    "compaction: another pass committed first for session {session_id}"
                );
                break;
            }
            Err(e) => {
                tracing::error!("compaction: failed to update session: {}", e);
                return Err(CompactionSkip::StorageFailed(e.to_string()));
            }
        }
        watermark = new_watermark;
        folded_rows += chunk.len();
        tokens_folded += chunk
            .iter()
            .map(|v| token_of(v.get("rowid").and_then(|r| r.as_i64()).unwrap_or(0)))
            .sum::<i64>();
    }

    if folded_rows == 0 {
        return Err(CompactionSkip::SummarizerFailed(
            last_error.unwrap_or_else(|| "no summarizer response".into()),
        ));
    }

    Ok(CompactionResult {
        messages_compacted: folded_rows,
        tokens_before: foldable_tokens as i32,
        tokens_after: (foldable_tokens - tokens_folded) as i32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(user: &str, assistant: &str) -> Vec<Value> {
        vec![
            json!({"rowid": 1, "role": "user", "content": user}),
            json!({"rowid": 2, "role": "assistant", "content": assistant}),
        ]
    }

    #[test]
    fn confident_filler_is_dropped_and_key_exchanges_are_marked() {
        let mut filler = ex("thanks!", "You're welcome.");
        assert!(mark_exchange(&mut filler, Some((0.95, 0.02)), 0.65, 0.15));
        let mut unsure = ex("ok", "Sure.");
        assert!(!mark_exchange(&mut unsure, Some((0.5, 0.1)), 0.65, 0.15));
        let mut key = ex("Use Postgres 16, not MySQL.", "Noted.");
        assert!(!mark_exchange(&mut key, Some((0.1, 0.97)), 0.65, 0.15));
        let mut unrated = ex("hm", "yes");
        assert!(!mark_exchange(&mut unrated, None, 0.65, 0.15));

        let chunk: Vec<Value> = [filler, unsure, key, unrated].concat();
        let prompt = build_summarizer_prompt(None, &chunk);
        let body = prompt[1]["content"].as_str().unwrap();
        assert!(!body.contains("thanks!"));
        assert!(body.contains("user: ok"));
        assert!(body.contains("[KEY] user: Use Postgres 16"));
        assert!(prompt[0]["content"].as_str().unwrap().contains("[KEY]"));
    }

    #[test]
    fn an_unjudged_prompt_is_unchanged() {
        let chunk = ex("hello", "hi");
        let prompt = build_summarizer_prompt(None, &chunk);
        assert_eq!(prompt[0]["content"], SUMMARIZER_INSTRUCTIONS);
    }

    #[test]
    fn a_one_off_request_cancels_the_key_mark() {
        // "Use Postgres 16" — a lasting decision, not a one-off.
        assert!(key_score(0.9, 0.1, 0.05) >= 0.15);
        // "find me 10 articles" — a fact-ish request, but plainly one-off.
        assert!(key_score(0.3, 0.4, 0.9) < 0.15);
        assert_eq!(
            user_text(&ex("Use Postgres 16.", "Noted.")).as_deref(),
            Some("user: Use Postgres 16.")
        );
        assert_eq!(user_text(&[json!({"role": "assistant", "content": "x"})]), None);
    }

    #[tokio::test]
    async fn each_exchange_is_rated_and_failures_leave_them_unrated() {
        use crate::decider::hub::testing::Scripted;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let hub = crate::decider::DeciderHub::new(pool);
        let config: crate::decider::DeciderConfig = serde_json::from_value(json!({
            "url": "http://127.0.0.1:1", "features": {"compaction": true},
        }))
        .unwrap();
        let backend = Scripted::yes(|name, _| match name {
            "filler" => 0.1,
            "rule" => 0.8,
            "fact" => 0.2,
            "one_off" => 0.25,
            _ => 0.0,
        });
        hub.install_for_test("kitty", config.clone(), std::sync::Arc::new(backend));
        let exchanges: Vec<Vec<Value>> = (0..12).map(|_| ex("a", "b")).collect();
        let ratings = judge_exchanges(&hub, "kitty", &exchanges).await;
        assert_eq!(ratings.len(), 12);
        // key = max(0.8, 0.2) × (1 − 0.25)
        assert!(ratings
            .iter()
            .all(|r| r.is_some_and(|(f, k)| (f - 0.1).abs() < 1e-6 && (k - 0.6).abs() < 1e-6)));

        let mut failing = Scripted::yes(|_, _| 0.0);
        failing.fail = true;
        hub.install_for_test("kitty", config, std::sync::Arc::new(failing));
        assert!(judge_exchanges(&hub, "kitty", &exchanges).await.iter().all(|r| r.is_none()));
    }

    /// The small-context regression this schedule was rebuilt for.
    ///
    /// A 36k window used to trigger compaction at 21600 foldable tokens while
    /// simultaneously reserving 24000 for the verbatim live tail and 9000 for
    /// the reply — 54600 tokens of intent inside a 36000-token window. The
    /// wrap-up valve therefore always fired first, automatic compaction never
    /// ran, and the chat died within about three turns with advice ("send your
    /// message again") that could not possibly work.
    ///
    /// The invariant that has to hold: whatever compaction waits for must
    /// actually fit alongside what it cannot fold.
    #[test]
    fn the_context_schedule_is_self_consistent_on_a_small_window() {
        let cfg = TokenManagementConfig::default();
        for window in [8_192, 16_384, 36_000, 65_536, 128_000, 200_000] {
            let tail = live_tail_budget(&cfg, Some(window));
            let reply = crate::agent::tokens::context_reserve_tokens(
                window,
                cfg.wrapup_reserve_ratio,
                cfg.wrapup_reserve_cap,
            );
            let high_water = compaction_high_water(&cfg, window);
            assert!(
                high_water + tail + reply <= window,
                "window {window}: high_water {high_water} + tail {tail} + reply {reply} \
                 exceeds the window, so compaction can never fire before it overflows"
            );
        }
    }

    /// The live tail must scale with the window, not sit at a flat constant.
    #[test]
    fn the_live_tail_is_a_share_of_a_small_window_and_the_constant_on_a_large_one() {
        let cfg = TokenManagementConfig::default();
        // Small: the share binds, well under the 24000 default.
        let small = live_tail_budget(&cfg, Some(36_000));
        assert!(
            small < cfg.max_live_tail_tokens,
            "a 36k window must not hand {small} tokens to the live tail"
        );
        assert_eq!(small, (36_000.0 * LIVE_TAIL_WINDOW_SHARE) as i32);

        // Large: the configured ceiling binds, so nothing changes for the
        // windows this value was tuned against.
        assert_eq!(
            live_tail_budget(&cfg, Some(200_000)),
            cfg.max_live_tail_tokens
        );
        // Unknown window: the configured value, exactly as before.
        assert_eq!(live_tail_budget(&cfg, None), cfg.max_live_tail_tokens);
    }

    /// Never zero or negative, however absurd the window — every downstream
    /// shrink step reads a non-positive budget as "drop everything".
    #[test]
    fn budgets_stay_positive_for_any_window() {
        let cfg = TokenManagementConfig::default();
        for window in [-1, 0, 1, 512, 2_048] {
            assert!(live_tail_budget(&cfg, Some(window)) >= 1024);
            assert!(compaction_high_water(&cfg, window) >= 2048);
        }
    }

    /// A large window keeps the behaviour it had: the configured ratio decides,
    /// not the new cap.
    #[test]
    fn a_large_window_still_triggers_on_the_configured_ratio() {
        let cfg = TokenManagementConfig::default();
        let window = 200_000;
        assert_eq!(
            compaction_high_water(&cfg, window),
            (window as f64 * cfg.compaction_threshold) as i32
        );
    }

    /// Every skip reason must say something specific. The whole point of
    /// `CompactionSkip` is that "nothing old enough to fold" and "the
    /// summarizer is unreachable" stop looking identical to the user.
    #[test]
    fn every_skip_reason_carries_a_distinct_message() {
        let skips = [
            CompactionSkip::Disabled,
            CompactionSkip::LockHeld,
            CompactionSkip::NothingToFold,
            CompactionSkip::BelowThreshold,
            CompactionSkip::SummarizerFailed("connection refused".into()),
            CompactionSkip::StorageFailed("disk full".into()),
        ];
        let messages: Vec<String> = skips.iter().map(|s| s.message()).collect();
        for m in &messages {
            assert!(!m.trim().is_empty());
        }
        let mut unique = messages.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), messages.len(), "skip messages must differ");
        // The two that name a cause must include it — that string is the only
        // diagnostic the user gets.
        assert!(messages[4].contains("connection refused"));
        assert!(messages[5].contains("disk full"));
    }

    #[test]
    fn test_render_memory_block_empty() {
        assert!(render_memory_block(None).is_none());
    }

    #[test]
    fn fence_re_matches_language_tagged_multiline_blocks() {
        // Regression for the two compounding bugs in the old
        // ```\n.*?\n``` pattern: no DOTALL (so `.` never crossed the
        // newlines inside a real multi-line body) and no allowance for a
        // language tag after the opening fence (```rust, ```python, …).
        let body: String = (0..20).map(|i| format!("line {i}\n")).collect();
        let content = format!("before\n```rust\n{body}```\nafter");
        let cfg = TokenManagementConfig {
            message_mask_head_lines: 2,
            message_mask_tail_lines: 2,
            ..Default::default()
        };
        let messages = vec![json!({
            "role": "assistant",
            "content": content,
            "rowid": 1,
        })];
        let masked = apply_content_mask(&messages, 100, &cfg);
        let masked_content = masked[0]["content"].as_str().unwrap();
        assert!(masked_content.contains("elided"));
        assert!(masked_content.contains("```rust"));
        assert!(masked_content.starts_with("before\n"));
        assert!(masked_content.ends_with("after"));
    }

    #[test]
    fn test_render_memory_block_with_content() {
        let slots = json!({
            "active_artifacts": {"assignment_description": "3-part digital cultures essay."},
            "decision_rationale": ["Use SQLite FTS5 for latency"],
            "exact_identifiers": {"files_and_paths": ["src/db.rs"], "symbols_and_types": ["run_compaction_inner"]},
            "user_facts_and_entities": {"personal_details": ["Instructor in Philadelphia"], "named_entities": ["Haverford"]},
            "current_task_state": "Setting up peer review rubric"
        });
        let block = render_memory_block(Some(&slots));
        assert!(block.is_some());
        let block = block.unwrap();
        assert!(block.contains("CONSOLIDATED PROJECT MEMORY"));
        assert!(block.contains("assignment_description"));
        assert!(block.contains("digital cultures essay"));
        assert!(block.contains("Use SQLite FTS5"));
        assert!(block.contains("src/db.rs"));
        assert!(block.contains("Instructor in Philadelphia"));
        assert!(block.contains("peer review rubric"));
    }

    /// Existing databases carry the *legacy* (pre-3-tier) memory slot shape.
    /// The renderer must normalize it rather than render nothing, until the
    /// next compaction pass rewrites it into the new shape.
    #[test]
    fn test_render_memory_block_normalizes_legacy_shape() {
        let slots = json!({
            "new_constraints": ["Use Rust"],
            "new_decisions": ["Use async"],
            "new_completions": ["Wrote main.rs"],
            "current_state": "Implementing tests"
        });
        let block = render_memory_block(Some(&slots));
        assert!(block.is_some());
        let block = block.unwrap();
        assert!(block.contains("Use Rust"));
        assert!(block.contains("Use async"));
        assert!(block.contains("Implementing tests"));
    }

    #[test]
    fn test_merge_memory_slots_append_only() {
        let existing = json!({
            "active_artifacts": {"draft": "v1"},
            "decision_rationale": ["Use async"],
            "exact_identifiers": {"files_and_paths": ["a.rs"]},
            "user_facts_and_entities": {"named_entities": ["Kitty"]},
            "current_task_state": "steady"
        });
        let new = json!({
            "active_artifacts": {"draft": "v2", "rubric": "R"},
            "decision_rationale": ["Use async", "Use sync"],
            "exact_identifiers": {"files_and_paths": ["b.rs"]},
            "user_facts_and_entities": {"named_entities": ["Kitty", "BigTiny"]},
            "current_task_state": "new focus"
        });
        let merged = merge_memory_slots(Some(&existing), &new);
        // decision_rationale dedups, keeps order.
        let decisions = merged
            .get("decision_rationale")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0], "Use async");
        assert_eq!(decisions[1], "Use sync");
        // named_entities dedup set.
        let entities = merged
            .get("user_facts_and_entities")
            .unwrap()
            .get("named_entities")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(entities.len(), 2);
        // active_artifacts: draft newest-wins, rubric appended.
        let artifacts = merged.get("active_artifacts").unwrap();
        assert_eq!(artifacts.get("draft").unwrap(), "v2");
        assert_eq!(artifacts.get("rubric").unwrap(), "R");
        // current_task_state last-write-wins.
        assert_eq!(merged.get("current_task_state").unwrap(), "new focus");
    }

    /// Legacy input normalizes on merge (so a DB the summarizer last wrote
    /// to pre-upgrade still folds forward into the new shape).
    #[test]
    fn test_merge_normalizes_legacy_input() {
        let existing = json!({"new_decisions": ["Use async"], "current_state": "x"});
        let new = json!({
            "decision_rationale": ["Use sync"],
            "active_artifacts": {},
            "exact_identifiers": {},
            "user_facts_and_entities": {},
            "current_task_state": "y"
        });
        let merged = merge_memory_slots(Some(&existing), &new);
        assert_eq!(merged.get("current_task_state").unwrap(), "y");
        assert_eq!(
            merged
                .get("active_artifacts")
                .unwrap()
                .as_object()
                .unwrap()
                .len(),
            0
        );
        // legacy decisions folded into the new list, then appended.
        let decisions = merged
            .get("decision_rationale")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(decisions.len(), 2);
    }

    #[test]
    fn test_merge_memory_slots_non_object_new_does_not_panic() {
        let existing = json!({
            "decision_rationale": ["Use async"],
            "active_artifacts": {},
            "exact_identifiers": {},
            "user_facts_and_entities": {},
            "current_task_state": "steady"
        });
        // A misbehaving summarizer returning something JSON-valid but not
        // the expected object shape must not panic — it should just
        // contribute nothing this pass, leaving `existing` intact.
        for malformed in [json!("oops"), json!([1, 2, 3]), json!(null), json!(42)] {
            let merged = merge_memory_slots(Some(&existing), &malformed);
            let decisions = merged
                .get("decision_rationale")
                .unwrap()
                .as_array()
                .unwrap();
            assert_eq!(decisions.len(), 1);
            assert_eq!(decisions[0], "Use async");
        }
    }

    #[test]
    fn test_group_into_exchanges() {
        let rows = vec![
            json!({"role": "user", "content": "Hello", "rowid": 1}),
            json!({"role": "assistant", "content": "Hi", "rowid": 2}),
            json!({"role": "user", "content": "How are you?", "rowid": 3}),
            json!({"role": "assistant", "content": "Fine", "rowid": 4}),
        ];
        let exchanges = group_into_exchanges(&rows);
        assert_eq!(exchanges.len(), 2);
        assert_eq!(exchanges[0].len(), 2);
        assert_eq!(exchanges[1].len(), 2);
    }

    #[test]
    fn test_find_reserve_floor_rowid() {
        let rows = vec![
            json!({"role": "user", "content": "1", "rowid": 1}),
            json!({"role": "assistant", "content": "a", "rowid": 2}),
            json!({"role": "user", "content": "2", "rowid": 3}),
            json!({"role": "assistant", "content": "b", "rowid": 4}),
            json!({"role": "user", "content": "3", "rowid": 5}),
            json!({"role": "assistant", "content": "c", "rowid": 6}),
            json!({"role": "user", "content": "4", "rowid": 7}),
            json!({"role": "assistant", "content": "d", "rowid": 8}),
        ];
        let floor = find_reserve_floor_rowid(&rows, 2);
        assert_eq!(floor, 5); // Reserve last 2 exchanges (rowids 5,6,7,8)
    }

    #[test]
    fn grounding_drops_invented_identifiers_and_leaked_reasoning() {
        let source = "NEW CHUNK:\nuser: write it to C:\\Users\\me\\Downloads\\ai_bibliography_1890-1929.md \
                      and see https://sf-encyclopedia.com/entry/robots\nassistant: Stage 1 of the \
                      bibliography covers 1890 to 1910 with eight entries for the 1890s and seven for the 1900s.";
        let new = json!({
            "active_artifacts": {
                "stage 1": "Stage 1 of the bibliography covers 1890 to 1910 with eight entries for the 1890s",
                "invented": "A completely different deliverable that nobody in this conversation ever wrote down anywhere",
                "leak": "Let's parse the chunk and produce JSON matching the schema."
            },
            "decision_rationale": ["Start at 1890 because the user asked", "We need to produce JSON now"],
            "exact_identifiers": {
                "files_and_paths": [
                    "c:/users/me/downloads/ai_bibliography_1890-1929.md",
                    "ai_bibliography_1890-1929.md",
                    "https://sf-encyclopedia.com/entry/robots",
                    "D:/made/up/notes.md"
                ],
                "symbols_and_types": []
            },
            "user_facts_and_entities": {"personal_details": [], "named_entities": ["Gustave Le Rouge"]},
            "current_task_state": "Let me think about the next decade."
        });
        let g = ground_slots(&new, source);
        let art = g["active_artifacts"].as_object().unwrap();
        assert!(art.contains_key("stage 1"), "{g}");
        assert!(!art.contains_key("invented") && !art.contains_key("leak"), "{g}");
        assert_eq!(g["decision_rationale"], json!(["Start at 1890 because the user asked"]));
        let paths = path_strings(&g, "exact_identifiers.files_and_paths");
        assert_eq!(paths.len(), 3, "{paths:?}");
        assert!(!paths.iter().any(|p| p.contains("made/up")));
        // Entities are summaries: kept unchecked.
        assert_eq!(g["user_facts_and_entities"]["named_entities"], json!(["Gustave Le Rouge"]));
        assert_eq!(g["current_task_state"], "");

        // A reworded identifier is kept by its distinctive parts.
        let src = ground_norm("see https://arxiv.org/abs/2102.09692v1 for the method");
        assert!(identifier_in("arXiv 2102.09692v1", &src));
        assert!(!identifier_in("arXiv 2999.00001v1", &src));
        assert!(!identifier_in("a paper about forcing functions", &src));
    }

    #[test]
    fn test_consolidate_slot_if_needed() {
        let mut slots = serde_json::Map::new();
        slots.insert(
            "decision_rationale".to_string(),
            json!(["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k"]),
        );
        let slots = Value::Object(slots);
        // Hard 10-cap regardless of the general max_items (which is higher).
        let consolidated = consolidate_slot_if_needed(slots.clone(), 20, 1000);
        let decisions = consolidated
            .get("decision_rationale")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(decisions.len(), 10);
        assert_eq!(decisions[0].as_str().unwrap(), "b");
    }

    #[test]
    fn test_consolidate_evicts_oldest_artifacts_to_budget() {
        let mut slots = serde_json::Map::new();
        // Two long artifacts (many tokens) + one short one (a few tokens).
        // Budget 5 keeps only the short one; insertion order (serde_json
        // `preserve_order`) makes "oldest" the first eviction candidate.
        let mut arts = serde_json::Map::new();
        arts.insert("oldest".to_string(), json!("a".repeat(500)));
        arts.insert("middle".to_string(), json!("b".repeat(500)));
        arts.insert("newest".to_string(), json!("short"));
        slots.insert("active_artifacts".to_string(), Value::Object(arts));
        slots.insert("decision_rationale".to_string(), json!([]));
        slots.insert("exact_identifiers".to_string(), json!({}));
        slots.insert("user_facts_and_entities".to_string(), json!({}));
        slots.insert("current_task_state".to_string(), json!(""));
        let consolidated = consolidate_slot_if_needed(Value::Object(slots), 20, 5);
        let arts = consolidated
            .get("active_artifacts")
            .unwrap()
            .as_object()
            .unwrap();
        assert!(
            arts.contains_key("newest"),
            "budget must keep the small newest artifact"
        );
        assert!(
            !arts.contains_key("oldest"),
            "oldest artifact must be evicted first"
        );
        assert!(!arts.contains_key("middle"));
    }

    #[test]
    fn test_apply_tool_mask_basic() {
        let messages = vec![
            json!({"role": "tool", "content": "short output", "rowid": 1}),
            json!({
                "role": "tool",
                "content": "x".repeat(1000),
                "rowid": 1
            }),
        ];
        let cfg = TokenManagementConfig::default();
        let masked = apply_tool_mask(&messages, 100, &cfg);
        assert_eq!(masked.len(), 2);
        // Short message unchanged
        assert_eq!(
            masked[0].get("content").and_then(|v| v.as_str()),
            Some("short output")
        );
        // Long message masked
        let masked_content = masked[1].get("content").and_then(|v| v.as_str()).unwrap();
        assert!(masked_content.contains("elided"));
    }

    #[test]
    fn test_emergency_trim() {
        let messages = vec![
            json!({"role": "user", "content": "x".repeat(100), "rowid": 1}),
            json!({"role": "assistant", "content": "x".repeat(100), "rowid": 2}),
            json!({"role": "user", "content": "current", "rowid": 9}),
            json!({"role": "assistant", "content": "reply", "rowid": 10}),
        ];
        let trimmed = emergency_trim(&messages, 5, 50);
        assert!(!trimmed.is_empty());
    }

    /// Regression: `reserve_exchanges == 0` used to panic on the empty
    /// `&exchanges[len..]` slice; it must return the earliest rowid instead.
    /// The failure that made long research sessions unrecoverable: a
    /// fifty-step agentic turn is ONE exchange (exchanges start at each
    /// `role:"user"` message), so with `reserve_exchanges = 3` the old rule
    /// hit `exchanges.len() <= reserve`, reserved the entire history, and left
    /// every shrink path with nothing eligible — including `/compact
    /// --force`, since force bypasses the high-water gate, not an empty
    /// candidate set. Budgeted, the reserve narrows and the turn folds.
    #[test]
    fn a_single_long_agentic_turn_is_foldable_when_budgeted() {
        let big = "x ".repeat(4000);
        let mut rows = vec![json!({"rowid": 1, "role": "user", "content": "go research this"})];
        for i in 0..8 {
            rows.push(json!({"rowid": 2 + i * 2, "role": "assistant", "content": big}));
            rows.push(json!({"rowid": 3 + i * 2, "role": "tool", "content": big}));
        }
        let earliest = 1;

        // Unbudgeted: the whole thing is reserved, nothing folds.
        assert_eq!(find_reserve_floor_rowid(&rows, 3), earliest);

        // Budgeted: the floor moves up, leaving real candidates below it.
        let floor = find_reserve_floor_rowid_budgeted(&rows, 3, 2000);
        assert!(
            floor > earliest,
            "budgeted floor must leave something foldable, got {floor}"
        );
        let candidates = rows
            .iter()
            .filter(|r| r["rowid"].as_i64().unwrap() < floor)
            .count();
        assert!(candidates > 0, "expected foldable rows below {floor}");
    }

    /// A floor that starts the retained region on a `role:"tool"` message
    /// orphans its `tool_call_id` from the assistant `tool_calls` message that
    /// produced it, and an OpenAI-compatible endpoint 400s on that. A history
    /// that splits a pair is not smaller, it is broken — so the boundary snaps
    /// forward past the orphans.
    #[test]
    fn the_reserve_floor_never_orphans_a_tool_result() {
        let big = "y ".repeat(4000);
        let rows = vec![
            json!({"rowid": 1, "role": "user", "content": "start"}),
            json!({"rowid": 2, "role": "assistant", "content": big}),
            json!({"rowid": 3, "role": "tool", "content": big}),
            json!({"rowid": 4, "role": "tool", "content": big}),
            json!({"rowid": 5, "role": "assistant", "content": "done"}),
        ];
        for budget in [200, 800, 2000, 6000] {
            let floor = find_reserve_floor_rowid_budgeted(&rows, 3, budget);
            let first_kept = rows
                .iter()
                .find(|r| r["rowid"].as_i64().unwrap() >= floor)
                .expect("something must be retained");
            assert_ne!(
                first_kept["role"].as_str(),
                Some("tool"),
                "budget {budget}: retained region starts on an orphaned tool result"
            );
        }
    }

    /// The budget must not make things *worse* than the unbudgeted rule for
    /// ordinary sessions that already fit — a generous budget is a no-op.
    #[test]
    fn a_reserve_that_already_fits_is_left_alone() {
        let rows = vec![
            json!({"rowid": 1, "role": "user", "content": "one"}),
            json!({"rowid": 2, "role": "assistant", "content": "a"}),
            json!({"rowid": 3, "role": "user", "content": "two"}),
            json!({"rowid": 4, "role": "assistant", "content": "b"}),
            json!({"rowid": 5, "role": "user", "content": "three"}),
            json!({"rowid": 6, "role": "assistant", "content": "c"}),
        ];
        assert_eq!(
            find_reserve_floor_rowid_budgeted(&rows, 2, 100_000),
            find_reserve_floor_rowid(&rows, 2),
        );
    }

    /// The gap the wrap-up valve could not close: messages appended during
    /// the current turn have no `rowid` yet, so the rowid-keyed
    /// `apply_tool_mask`/`emergency_trim` treat them as permanently reserved
    /// — and those are exactly the messages that blow the window. The valve
    /// would withdraw tools and then send the same oversized array anyway.
    #[test]
    fn a_turn_over_budget_shrinks_even_with_no_rowids() {
        let cfg = TokenManagementConfig::default();
        let big = "z ".repeat(6000);
        let mut messages = vec![
            json!({"role": "system", "content": "persona"}),
            json!({"role": "user", "content": "research this"}),
        ];
        for i in 0..6 {
            messages.push(json!({
                "role": "assistant",
                "tool_calls": [{"id": format!("c{i}"), "type": "function"}]
            }));
            messages.push(json!({"role": "tool", "content": big, "tool_call_id": format!("c{i}")}));
        }
        let before = count_messages_tokens(&messages);
        let budget = before / 4;

        let shrunk = shrink_live_turn(&messages, budget, &cfg).expect("must shrink");
        let after = count_messages_tokens(&shrunk);
        assert!(after < before, "expected a reduction, {before} -> {after}");
        assert!(
            after <= budget,
            "expected to reach the budget of {budget}, got {after}"
        );
    }

    /// Whatever it gives up, the result must still be a *valid* request: every
    /// surviving `tool_call_id` needs the assistant `tool_calls` message that
    /// produced it, or an OpenAI-compatible endpoint 400s on the orphan — and
    /// a request that 400s is not a smaller request, it is a broken one.
    #[test]
    fn shrinking_never_orphans_a_tool_result() {
        let cfg = TokenManagementConfig::default();
        let big = "q ".repeat(6000);
        let mut messages = vec![json!({"role": "user", "content": "start"})];
        for i in 0..8 {
            messages.push(json!({
                "role": "assistant",
                "tool_calls": [{"id": format!("call{i}"), "type": "function"}]
            }));
            messages.push(json!({
                "role": "tool", "content": big, "tool_call_id": format!("call{i}")
            }));
        }
        for divisor in [2, 4, 8, 20] {
            let budget = count_messages_tokens(&messages) / divisor;
            let Some(shrunk) = shrink_live_turn(&messages, budget, &cfg) else {
                continue;
            };
            let issued: HashSet<String> = shrunk
                .iter()
                .filter_map(|m| m.get("tool_calls").and_then(|t| t.as_array()))
                .flatten()
                .filter_map(|c| c.get("id").and_then(|i| i.as_str()).map(str::to_string))
                .collect();
            for m in &shrunk {
                if let Some(id) = m.get("tool_call_id").and_then(|i| i.as_str()) {
                    assert!(
                        issued.contains(id),
                        "budget 1/{divisor}: tool result {id} lost its call"
                    );
                }
            }
        }
    }

    /// A turn that already fits must be left exactly alone — the shrink is a
    /// last resort, not a routine pass, and `None` is what tells the caller
    /// nothing happened.
    #[test]
    fn a_turn_within_budget_is_not_touched() {
        let cfg = TokenManagementConfig::default();
        let messages = vec![
            json!({"role": "user", "content": "hello"}),
            json!({"role": "assistant", "content": "hi"}),
        ];
        assert!(shrink_live_turn(&messages, 100_000, &cfg).is_none());
        // Nothing eligible (too few groups) is also `None`, not a panic.
        assert!(shrink_live_turn(&messages, 1, &cfg).is_none());
    }

    #[test]
    fn test_find_reserve_floor_rowid_zero_reserve_does_not_panic() {
        let rows = vec![
            json!({"role": "user", "content": "1", "rowid": 10}),
            json!({"role": "assistant", "content": "a", "rowid": 20}),
            json!({"role": "user", "content": "2", "rowid": 30}),
            json!({"role": "assistant", "content": "b", "rowid": 40}),
        ];
        assert_eq!(find_reserve_floor_rowid(&rows, 0), 10);
        assert_eq!(find_reserve_floor_rowid(&rows, -1), 10);
        // Reserving more exchanges than exist is also safe (earliest rowid).
        assert_eq!(find_reserve_floor_rowid(&rows, 99), 10);
    }

    /// Regression: negative `message_mask_head_lines`/`tail_lines` became a
    /// huge `usize` slice index and panicked; `mask_code_block` must clamp.
    #[test]
    fn test_mask_code_block_negative_thresholds_do_not_panic() {
        let block = "```rust\nline1\nline2\nline3\nline4\n```";
        for head in [-10, -1, 0] {
            for tail in [-10, -1, 0] {
                let masked = mask_code_block(block, head, tail);
                assert!(
                    masked.contains("rust"),
                    "opening fence lost for head={head} tail={tail}: {masked}"
                );
                assert!(masked.contains("```"));
            }
        }
    }

    /// Regression: a small body with a huge (positive) tail threshold must
    /// not underflow `body.len() - tail`.
    #[test]
    fn test_mask_code_block_tail_larger_than_body_is_safe() {
        let block = "```\nabc\n```";
        let masked = mask_code_block(block, 0, i32::MAX);
        assert_eq!(masked, block);
    }

    /// Regression: negative `tool_mask_head`/`tool_mask_tail` (reachable via
    /// env overrides, which bypass config sanitization) became huge `usize`
    /// values via `as usize` — `apply_tool_mask` must clamp like
    /// `mask_code_block` does.
    #[test]
    fn test_apply_tool_mask_negative_thresholds_do_not_panic() {
        let messages = vec![json!({
            "role": "tool",
            "content": "x".repeat(1000),
            "rowid": 1
        })];
        let cfg = TokenManagementConfig {
            tool_mask_head: -5,
            tool_mask_tail: -5,
            ..Default::default()
        };
        let masked = apply_tool_mask(&messages, 100, &cfg);
        assert_eq!(masked.len(), 1);
    }

    /// Regression: blocks content (image attachments) used to be stringified
    /// into the summarizer prompt verbatim — megabytes of base64 per image.
    /// Non-text blocks must collapse to a `[N image(s) attached]`
    /// placeholder in both the array and stored-string forms.
    #[test]
    fn test_build_summarizer_prompt_collapses_image_blocks() {
        let base64_payload = "QUJD".repeat(1000);
        let chunk = vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "describe this"},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{base64_payload}")}},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            ]
        })];
        let prompt = build_summarizer_prompt(None, &chunk);
        let text = prompt[1]["content"].as_str().unwrap();
        assert!(text.contains("describe this"));
        assert!(text.contains("[2 image(s) attached]"));
        assert!(
            !text.contains(&base64_payload[..64]),
            "no base64 in the summarizer prompt"
        );
    }

    #[test]
    fn test_stored_content_as_text_handles_blocks_rows() {
        let stored = serde_json::to_string(&json!([
            {"type": "text", "text": "look"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}},
        ]))
        .unwrap();
        assert_eq!(
            stored_content_as_text(&stored, Some("blocks")),
            "look\n[1 image(s) attached]"
        );
        // Plain text rows pass through untouched, as does an unparseable
        // blocks payload (never drop content).
        assert_eq!(stored_content_as_text("hello", Some("text")), "hello");
        assert_eq!(
            stored_content_as_text("not json", Some("blocks")),
            "not json"
        );
    }
}

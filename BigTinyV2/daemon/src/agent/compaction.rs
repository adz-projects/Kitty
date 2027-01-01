use std::collections::{HashMap, HashSet};

use regex::Regex;
use serde_json::Map;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::agent::exchange_notes;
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

    let list_block = |label: &str, items: &[String]| {
        if items.is_empty() {
            return Vec::new();
        }
        let mut out = vec![format!("## {label}")];
        for it in items {
            out.push(format!("- {it}"));
        }
        out
    };

    let decisions_new = exchange_notes::render_ledger(&slots, "decision");
    if !decisions_new.is_empty() {
        lines.extend(list_block("Decisions", &decisions_new));
    } else {
        lines.extend(list_block(
            "Decision Rationale",
            &path_strings(&slots, "decision_rationale"),
        ));
    }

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

    lines.extend(list_block(
        "Files Written",
        &exchange_notes::render_files(&slots),
    ));

    let facts_new = exchange_notes::render_ledger(&slots, "fact");
    if !facts_new.is_empty() {
        lines.extend(list_block("About the User", &facts_new));
    } else {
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
    }
    lines.extend(list_block(
        "How This Chat Got Here",
        &exchange_notes::render_timeline(&slots),
    ));

    if let Some(state) = path_value(&slots, "current_task_state").and_then(|v| v.as_str()) {
        if !state.trim().is_empty() {
            has_content = true;
            lines.push(format!("## Current Task State\n{state}"));
        }
    }

    if !has_content && lines.len() <= 1 {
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

pub(crate) fn ground_norm(s: &str) -> String {
    s.replace('\\', "/")
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn is_scratchpad(value: &str) -> bool {
    let v = value.trim_start().to_lowercase();
    SCRATCHPAD_OPENINGS.iter().any(|p| v.starts_with(p))
        || v.contains("matching the schema")
        || v.contains("we need to produce")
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
        "{}\n[...{} bytes set aside to save room. You have read this: work from what you \
         noted, and re-read only a part you still need...]\n{}",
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
    let mut out = messages.to_vec();
    tool_mask_in_place(&mut out, reserve_floor_rowid, cfg);
    out
}

/// Take the reasoning a reply would send back (`reasoning_echo`) off it, once
/// the tool output it reasoned about has been masked.
fn drop_reasoning(msg: &mut Value) -> bool {
    let dropped = msg
        .as_object_mut()
        .is_some_and(|o| o.remove(crate::provider::reasoning_echo::KEY).is_some());
    if dropped {
        crate::agent::tokens::clear_token_hint(msg);
    }
    dropped
}

/// [`apply_tool_mask`] on messages the caller owns: only the masked ones are
/// touched, where the copying version cloned every message of the tail.
pub fn tool_mask_in_place(messages: &mut [Value], reserve_floor_rowid: i64, cfg: &TokenManagementConfig) {
    // Same `.max(0)` clamps `mask_code_block` has: a negative config value
    // (possible via env overrides) becomes a huge `usize` via `as usize`,
    // panicking the slice arithmetic below.
    let head = cfg.tool_mask_head.max(0) as usize;
    let tail = cfg.tool_mask_tail.max(0) as usize;
    for i in 0..messages.len() {
        let msg = &messages[i];
        let role = msg.get("role").and_then(|v| v.as_str());
        let rowid = msg.get("rowid").and_then(|v| v.as_i64());
        if !rowid.is_some_and(|r| r < reserve_floor_rowid) {
            continue;
        }
        if role == Some("assistant") {
            drop_reasoning(&mut messages[i]);
            continue;
        }
        if role != Some("tool") {
            continue;
        }
        let Some(masked_content) = msg
            .get("content")
            .and_then(|v| v.as_str())
            .and_then(|content| mask_tool_content(content, head, tail))
        else {
            continue;
        };
        let masked_content = labelled(call_label(messages, i), masked_content);
        let msg = &mut messages[i];
        if let Some(obj) = msg.as_object_mut() {
            obj.insert("content".to_string(), json!(masked_content));
        }
        // The content just changed, so the stored count no longer
        // describes it. Clearing forces a recount -- which is what
        // V1 always did, so forgetting this would cost accuracy,
        // not correctness. See `tokens::clear_token_hint`.
        crate::agent::tokens::clear_token_hint(msg);
    }
}

/// Tier 1: deterministic masking of large fenced code blocks.
pub fn apply_content_mask(
    messages: &[Value],
    reserve_floor_rowid: i64,
    cfg: &TokenManagementConfig,
) -> Vec<Value> {
    let mut out = messages.to_vec();
    content_mask_in_place(&mut out, reserve_floor_rowid, cfg);
    out
}

/// [`apply_content_mask`] on messages the caller owns.
pub fn content_mask_in_place(
    messages: &mut [Value],
    reserve_floor_rowid: i64,
    cfg: &TokenManagementConfig,
) {
    let head = cfg.message_mask_head_lines;
    let tail = cfg.message_mask_tail_lines;
    for msg in messages.iter_mut() {
        let role = msg.get("role").and_then(|v| v.as_str());
        let rowid = msg.get("rowid").and_then(|v| v.as_i64());
        if role != Some("user") && role != Some("assistant") {
            continue;
        }
        if !rowid.is_some_and(|r| r < reserve_floor_rowid) {
            continue;
        }
        let Some(content) = msg.get("content").and_then(|v| v.as_str()) else {
            continue;
        };
        if !content.contains("```") {
            continue;
        }
        let masked_content = FENCE_RE.replace_all(content, |caps: &regex::Captures| {
            mask_code_block(&caps[0], head, tail)
        });
        if masked_content == content {
            continue;
        }
        let masked_content = masked_content.into_owned();
        if let Some(obj) = msg.as_object_mut() {
            obj.insert("content".to_string(), json!(masked_content));
        }
        crate::agent::tokens::clear_token_hint(msg);
    }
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
    // Exchange start indices, the same split `group_into_exchanges` makes,
    // without cloning every row to find them.
    let starts: Vec<usize> = (0..rows.len())
        .filter(|&i| i == 0 || rows[i].get("role").and_then(|v| v.as_str()) == Some("user"))
        .collect();
    let earliest = || {
        rows.first()
            .and_then(|r| r.get("rowid").and_then(|v| v.as_i64()))
            .unwrap_or(0)
    };
    let rowid_of = |v: &Value| v.get("rowid").and_then(|r| r.as_i64()).unwrap_or(0);

    if reserve_exchanges <= 0 || rows.is_empty() {
        return earliest();
    }
    if budget_tokens <= 0 {
        // Unbudgeted: historical behaviour, verbatim.
        if starts.len() <= reserve_exchanges as usize {
            return earliest();
        }
        return rowid_of(&rows[starts[starts.len() - reserve_exchanges as usize]]);
    }

    // Widest reserve that fits, narrowing toward one exchange. Each message
    // is counted once; a reserve of `n` exchanges is the suffix from the
    // n-th last start.
    let max_n = (reserve_exchanges as usize).min(starts.len());
    let first = starts[starts.len() - max_n];
    let mut suffix = vec![0i32; rows.len() + 1];
    for i in (first..rows.len()).rev() {
        suffix[i] = suffix[i + 1].saturating_add(count_message_tokens(&rows[i]));
    }
    for n in (1..=max_n).rev() {
        let at = starts[starts.len() - n];
        if suffix[at] <= budget_tokens {
            let floor = rowid_of(&rows[at]);
            // Reserving every exchange means nothing is foldable, which is
            // the state we are trying to escape — only accept it when there
            // genuinely is nothing older to fold.
            if n < starts.len() || starts.len() == 1 {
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
///
/// `note`, when given, is added to the elision notice: where the model is in
/// its plan (`crate::plan::Plan::position`), which is what it most needs once
/// the steps that showed it are gone.
/// Phase 1 of [`shrink_live_turn`] alone: mask older tool output, oldest
/// first, until the turn fits `budget_tokens`, and never drop a step. For
/// the checkpoint trim (`agent::checkpoint`), which is about cost rather than
/// fit: the model's own replies, its earlier checkpoint summaries among
/// them, are what it works from afterwards.
pub fn mask_live_turn(
    messages: &[Value],
    budget_tokens: i32,
    cfg: &TokenManagementConfig,
) -> Option<Vec<Value>> {
    mask_live_turn_counted(messages, budget_tokens, cfg).map(|(out, _)| out)
}

/// [`mask_live_turn`], also returning the token count of what it returns,
/// so the caller need not encode the whole turn again.
pub fn mask_live_turn_counted(
    messages: &[Value],
    budget_tokens: i32,
    cfg: &TokenManagementConfig,
) -> Option<(Vec<Value>, i32)> {
    if budget_tokens <= 0 {
        return None;
    }
    let mut sizes: Vec<i32> = messages.iter().map(count_message_tokens).collect();
    let mut current: i32 = sizes.iter().sum();
    if current <= budget_tokens {
        return None;
    }
    let eligible = live_turn_eligible(messages)?;
    let mut out = messages.to_vec();
    let head = cfg.tool_mask_head.max(0) as usize;
    let tail = cfg.tool_mask_tail.max(0) as usize;
    let changed = mask_groups(
        &mut out,
        &mut sizes,
        &mut current,
        &eligible,
        budget_tokens,
        head,
        tail,
    );
    changed.then_some((out, current))
}

/// The groups of a live turn that may be masked or dropped: not the first
/// (the anchored user message), not the protected tail, and never a
/// `system` or `user` group. `None` when the turn is too short to have any.
fn live_turn_eligible(messages: &[Value]) -> Option<Vec<std::ops::Range<usize>>> {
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
    Some(
        groups[1..groups.len() - LIVE_SHRINK_PROTECTED_TAIL_GROUPS]
            .iter()
            .filter(|g| droppable(g))
            .cloned()
            .collect(),
    )
}

/// Mask one tool result in place, keeping `sizes` and `current` in step.
/// Only the masked message is counted again (it is small by then); the
/// unmasked result's count comes from `sizes`, never a fresh encode.
fn mask_one(
    out: &mut [Value],
    sizes: &mut [i32],
    current: &mut i32,
    idx: usize,
    head: usize,
    tail: usize,
) -> bool {
    if out[idx].get("role").and_then(|r| r.as_str()) != Some("tool") {
        return false;
    }
    let Some(masked) = out[idx]
        .get("content")
        .and_then(|c| c.as_str())
        .and_then(|c| mask_tool_content(c, head, tail))
    else {
        return false;
    };
    let masked = labelled(call_label(out, idx), masked);
    if let Some(obj) = out[idx].as_object_mut() {
        obj.insert("content".to_string(), json!(masked));
    }
    crate::agent::tokens::clear_token_hint(&mut out[idx]);
    let after = count_message_tokens(&out[idx]);
    *current = current.saturating_sub(sizes[idx]).saturating_add(after);
    sizes[idx] = after;
    true
}

/// Deterministic, bounded summary of files already read/inspected/written and
/// key sandbox facts discovered earlier in the turn, so live-turn trimming
/// does not cause small models to re-read the same inputs or re-probe WASM.
///
/// Each read keeps the part it covered (`lines 484-640`, `query "def x"`):
/// a code review that lost its tool output used to see only "Already read:
/// chain.py" and read the whole file again, 16 times in one chat.
pub fn workspace_facts_note(messages: &[Value]) -> Option<String> {
    let reads = read_ledger(messages, FACTS_READ_FILES);
    let mut written_paths: Vec<String> = Vec::new();
    let mut wasm_stdlib_note = false;
    for msg in messages {
        match msg.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                for (name, args) in assistant_calls(msg) {
                    if matches!(
                        name.as_str(),
                        "lean_excel_write"
                            | "lean_word_write_doc"
                            | "lean_file_write"
                            | "lean_file_append"
                    ) {
                        if let Some(p) = args.get("path").and_then(Value::as_str) {
                            let short = short_path(p);
                            if !short.is_empty()
                                && written_paths.len() < 8
                                && !written_paths.contains(&short)
                            {
                                written_paths.push(short);
                            }
                        }
                    }
                }
            }
            Some("tool") => {
                if let Some(c) = msg.get("content").and_then(Value::as_str) {
                    if !wasm_stdlib_note
                        && (c.contains("ModuleNotFoundError")
                            || c.contains("wasi does not support")
                            || c.contains("openpyxl MISSING"))
                    {
                        wasm_stdlib_note = true;
                    }
                }
            }
            _ => {}
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(r) = reads {
        parts.push(format!(
            "Already read (work from what you noted; re-read only a part not listed): {r}."
        ));
    }
    if !written_paths.is_empty() {
        parts.push(format!("Already written: {}.", written_paths.join(", ")));
    }
    if wasm_stdlib_note {
        parts.push(
            "execute_math_python is stdlib-only WASM (no openpyxl/pandas/pip/network)."
                .to_string(),
        );
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// How many files [`workspace_facts_note`] lists.
const FACTS_READ_FILES: usize = 24;
/// How many parts of one file a ledger entry lists before "and N more".
const LEDGER_PARTS_PER_FILE: usize = 6;

/// The tools whose reads the ledger records.
const READ_TOOLS: &[&str] = &[
    "lean_excel_inspect",
    "lean_excel_read_rows",
    "lean_file_read",
    "lean_word_read_text",
    "lean_word_read_outline",
    "lean_pdf_read_text",
    "lean_pdf_read_outline",
    "lean_file_search",
    "doc_open",
    "doc_find",
    "doc_read",
];

/// What a call reads: its `path`, or for the document tools `document` (an id
/// or a path).
fn read_subject(args: &Value) -> Option<&str> {
    ["path", "document"]
        .iter()
        .find_map(|k| args.get(*k).and_then(Value::as_str))
        .filter(|p| !p.trim().is_empty())
}

/// A masked result headed by the call that produced it, so the model knows
/// which read it already did without doing it again.
fn labelled(label: Option<String>, masked: String) -> String {
    match label {
        Some(l) => format!("[{l}]\n{masked}"),
        None => masked,
    }
}

/// Every tool call of one assistant message, as (name, parsed arguments).
fn assistant_calls(msg: &Value) -> Vec<(String, Value)> {
    let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) else {
        return Vec::new();
    };
    tcs.iter()
        .map(|tc| {
            let f = tc.get("function");
            let name = f
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let args = match f.and_then(|f| f.get("arguments")) {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
                Some(other) => other.clone(),
                None => Value::Null,
            };
            (name, args)
        })
        .collect()
}

/// The last two segments of a path, `/`-separated, so a note stays small.
fn short_path(p: &str) -> String {
    let norm = p.trim().replace('\\', "/");
    let segs: Vec<&str> = norm.rsplit('/').take(2).collect();
    segs.into_iter().rev().collect::<Vec<_>>().join("/")
}

/// Which part of a file one read call covered, in words.
fn read_part(name: &str, args: &Value) -> String {
    let num = |k: &str| args.get(k).and_then(Value::as_i64);
    if let Some(q) = args
        .get("query")
        .or_else(|| args.get("pattern"))
        .and_then(Value::as_str)
    {
        let q: String = q.chars().take(40).collect();
        return format!("search \"{q}\"");
    }
    if let Some(sh) = args.get("sheet").and_then(Value::as_str) {
        return format!("sheet {sh}");
    }
    let text = |k: &str| args.get(k).and_then(Value::as_str);
    match name {
        "doc_open" => return format!("map of {}", text("section").unwrap_or("the sections")),
        "doc_find" => return format!("index of {}", text("kind").unwrap_or("text")),
        "doc_read" => {
            return text("target")
                .unwrap_or("a part")
                .chars()
                .take(40)
                .collect()
        }
        _ => {}
    }
    match (num("start_line"), num("end_line")) {
        (Some(a), Some(b)) => format!("lines {a}-{b}"),
        (Some(a), None) => format!("from line {a}"),
        (None, Some(b)) => format!("lines 1-{b}"),
        _ if name.ends_with("_outline") => "outline".to_string(),
        _ => match (num("offset"), num("page")) {
            (Some(o), _) => format!("from offset {o}"),
            (_, Some(p)) => format!("page {p}"),
            _ => "first page".to_string(),
        },
    }
}

/// The files the model read in `messages`, each with the parts it read:
/// `core/chain.py (lines 1-220, lines 484-640), output/html.py (first page)`.
/// At most `max_files` files, in the order first read; `None` when none.
pub fn read_ledger(messages: &[Value], max_files: usize) -> Option<String> {
    let mut files: Vec<(String, Vec<String>)> = Vec::new();
    let mut more_files = 0usize;
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        for (name, args) in assistant_calls(msg) {
            if !READ_TOOLS.contains(&name.as_str()) {
                continue;
            }
            let Some(p) = read_subject(&args) else {
                continue;
            };
            let short = short_path(p);
            let part = read_part(&name, &args);
            if let Some((_, parts)) = files.iter_mut().find(|(f, _)| *f == short) {
                if !parts.contains(&part) {
                    parts.push(part);
                }
            } else if files.len() < max_files {
                files.push((short, vec![part]));
            } else {
                more_files += 1;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    let mut out = files
        .iter()
        .map(|(f, parts)| {
            let shown = parts.len().min(LEDGER_PARTS_PER_FILE);
            let mut list = parts[..shown].join(", ");
            if parts.len() > shown {
                list.push_str(&format!(", {} more", parts.len() - shown));
            }
            format!("{f} ({list})")
        })
        .collect::<Vec<_>>()
        .join("; ");
    if more_files > 0 {
        out.push_str(&format!("; and {more_files} more reads of other files"));
    }
    Some(out)
}

/// A short label for the call that produced the tool result at `idx`:
/// `lean_file_read core/chain.py, lines 484-640`. Found by the result's
/// `tool_call_id` among the assistant messages before it.
fn call_label(messages: &[Value], idx: usize) -> Option<String> {
    let id = messages[idx].get("tool_call_id").and_then(Value::as_str)?;
    for msg in messages[..idx].iter().rev() {
        let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        let Some(pos) = tcs
            .iter()
            .position(|tc| tc.get("id").and_then(Value::as_str) == Some(id))
        else {
            continue;
        };
        let (name, args) = assistant_calls(msg).into_iter().nth(pos)?;
        return Some(match read_subject(&args) {
            Some(p) if READ_TOOLS.contains(&name.as_str()) => {
                format!("{name} {}, {}", short_path(p), read_part(&name, &args))
            }
            Some(p) => format!("{name} {}", short_path(p)),
            None => name,
        });
    }
    None
}

/// Mask the tool output of `eligible` groups, oldest first, stopping once
/// `out` fits `budget_tokens`. Returns whether anything changed; `current`
/// is kept as the running total of `sizes`.
fn mask_groups(
    out: &mut [Value],
    sizes: &mut [i32],
    current: &mut i32,
    eligible: &[std::ops::Range<usize>],
    budget_tokens: i32,
    head: usize,
    tail: usize,
) -> bool {
    let mut changed = false;
    for group in eligible {
        if *current <= budget_tokens {
            break;
        }
        for idx in group.clone() {
            changed |= mask_one(out, sizes, current, idx, head, tail);
        }
    }
    changed
}

pub fn shrink_live_turn(
    messages: &[Value],
    budget_tokens: i32,
    cfg: &TokenManagementConfig,
    note: Option<&str>,
) -> Option<Vec<Value>> {
    shrink_live_turn_counted(messages, budget_tokens, cfg, note).map(|(out, _)| out)
}

/// [`shrink_live_turn`], also returning the token count of what it returns.
///
/// Every message is counted once (a saved one from its stamped count); after
/// that the total is kept as a running sum, where it used to be re-encoded
/// once per group and once per tool message.
pub fn shrink_live_turn_counted(
    messages: &[Value],
    budget_tokens: i32,
    cfg: &TokenManagementConfig,
    note: Option<&str>,
) -> Option<(Vec<Value>, i32)> {
    if budget_tokens <= 0 {
        return None;
    }
    let mut sizes: Vec<i32> = messages.iter().map(count_message_tokens).collect();
    let mut current: i32 = sizes.iter().sum();
    if current <= budget_tokens {
        return None;
    }
    let eligible = live_turn_eligible(messages)?;
    let head = cfg.tool_mask_head.max(0) as usize;
    let tail = cfg.tool_mask_tail.max(0) as usize;
    let mut out = messages.to_vec();

    // Phase 1 — mask tool output in place. Preserves the shape of the turn
    // (every call still has its result), just not the bulk.
    let mut changed = mask_groups(
        &mut out,
        &mut sizes,
        &mut current,
        &eligible,
        budget_tokens,
        head,
        tail,
    );

    // Phase 2 — drop whole groups. Only reached when masking every eligible
    // result still left the request over budget, which means the assistant's
    // own replies are the bulk.
    if current > budget_tokens {
        let mut dropped: Vec<usize> = Vec::new();
        for group in &eligible {
            if current <= budget_tokens {
                break;
            }
            for idx in group.clone() {
                // A tombstone rather than a removal, so the indices in
                // `eligible` stay valid for the rest of the walk; the nulls
                // are filtered out once at the end.
                out[idx] = Value::Null;
                current = current.saturating_sub(sizes[idx]);
                sizes[idx] = 0;
                dropped.push(idx);
            }
            changed = true;
        }
        if !dropped.is_empty() {
            let facts = workspace_facts_note(
                &dropped
                    .iter()
                    .map(|&idx| messages[idx].clone())
                    .collect::<Vec<_>>(),
            );
            let mut extra = String::new();
            if let Some(f) = facts {
                extra.push(' ');
                extra.push_str(&f);
            }
            if let Some(n) = note {
                extra.push(' ');
                extra.push_str(n);
            }
            let notice = json!({
                "role": "system",
                "content": format!(
                    "[{} earlier steps of this turn were elided to stay within the \
                     context window. Work from what you noted; re-read only a part you still \
                     need.{extra}]",
                    dropped.len(),
                )
            });
            let notice_tokens = count_message_tokens(&notice);
            current = current.saturating_add(notice_tokens);
            sizes[dropped[0]] = notice_tokens;
            out[dropped[0]] = notice;
            let mut i = 0;
            sizes.retain(|_| {
                let keep = !out[i].is_null();
                i += 1;
                keep
            });
            out.retain(|m| !m.is_null());
        }
    }

    // Phase 3 — mask the protected tail too. Reached only when giving up
    // every eligible group still was not enough, which means the most recent
    // results are themselves bigger than the whole window. Masking keeps the
    // turn structurally valid (each call still has its result) where dropping
    // the tail would strand the model with no idea what it just did, so this
    // is the last thing tried and the first thing that is still safe.
    if current > budget_tokens {
        for idx in 0..out.len() {
            changed |= mask_one(&mut out, &mut sizes, &mut current, idx, head, tail);
            if current <= budget_tokens {
                break;
            }
        }
    }

    changed.then_some((out, current))
}

/// The most of the window one step's tool results may take together.
pub const STEP_OUTPUT_MAX_SHARE: f64 = 0.25;
/// What one step's results may always take, however full the turn is.
pub const STEP_OUTPUT_MIN_SHARE: f64 = 0.10;

/// How many tokens this step's tool results may add: the room left before the
/// wrap-up reserve, kept between [`STEP_OUTPUT_MIN_SHARE`] and
/// [`STEP_OUTPUT_MAX_SHARE`] of the window.
pub fn step_output_budget(context_length: i32, projected_input: i32, reserve: i32) -> i32 {
    let window = context_length.max(0) as f64;
    let room = context_length
        .saturating_sub(reserve)
        .saturating_sub(projected_input)
        .max(0) as f64;
    room.clamp(window * STEP_OUTPUT_MIN_SHARE, window * STEP_OUTPUT_MAX_SHARE) as i32
}

/// Cut one step's tool results so together they fit `budget_tokens`.
///
/// A model that reads 40 files at once can carry a turn from half full to
/// past the window in one step, before any shrink can run; a code review
/// lost two answers that way. The budget is shared out evenly: results
/// smaller than their share keep all of it, and what they leave goes to the
/// bigger ones, which are cut at a line end with a note saying how to read the
/// rest. `keep` marks results never cut (a specialist's report, the plan);
/// they still count. Returns how many results were cut.
pub fn fit_step_results(results: &mut [String], keep: &[bool], budget_tokens: i32) -> usize {
    let sizes: Vec<i32> = results
        .iter()
        .map(|r| crate::agent::tokens::count_text_tokens(r))
        .collect();
    let total: i32 = sizes.iter().sum();
    if total <= budget_tokens.max(0) {
        return 0;
    }
    let fixed: i32 = sizes
        .iter()
        .zip(keep)
        .filter(|(_, k)| **k)
        .map(|(s, _)| *s)
        .sum();
    let mut open: Vec<usize> = (0..results.len())
        .filter(|&i| !keep.get(i).copied().unwrap_or(false))
        .collect();
    let mut left = budget_tokens.saturating_sub(fixed).max(0);
    // Water-filling: settle every result under the even share, then share
    // what remains among the rest, until the share stops moving.
    let share = loop {
        if open.is_empty() {
            return 0;
        }
        let share = left / open.len() as i32;
        let (small, big): (Vec<usize>, Vec<usize>) =
            open.iter().partition(|&&i| sizes[i] <= share);
        if small.is_empty() {
            break share;
        }
        left -= small.iter().map(|&i| sizes[i]).sum::<i32>();
        open = big;
    };
    let n = results.len();
    let mut cut = 0;
    for i in open {
        let r = &results[i];
        let keep_bytes = (r.len() as f64 * (share.max(0) as f64 / sizes[i].max(1) as f64)) as usize;
        let mut end = floor_char_boundary(r, keep_bytes.min(r.len()));
        if let Some(nl) = r[..end].rfind('\n').filter(|&nl| nl > end / 2) {
            end = nl;
        }
        let dropped = r.len() - end;
        results[i] = format!(
            "{}\n[...{dropped} more bytes cut: this step's {n} results together were more than \
             the room left in the context window. Read the rest in smaller parts \
             (start_line/end_line, or query to find a definition) and only if you need it.]",
            &r[..end]
        );
        cut += 1;
    }
    cut
}

/// Rebuild a turn that no longer fits its window as the smallest request
/// that can still answer, instead of ending the turn with an error.
///
/// Keeps the system prompt, the earlier exchanges' own words (user messages
/// and the assistant's text, newest first while they fit), and this turn's
/// request; this turn's tool output is replaced by one closing note holding
/// the model's own interim notes, the specialist reports it collected, the
/// files it read, and where it is in its plan. The note is tagged `wrapup`,
/// like the wrap-up valve's, so the reply that follows ends the turn.
/// Returns the messages and their token count.
pub fn salvage_turn(
    messages: &[Value],
    budget_tokens: i32,
    plan_position: Option<&str>,
    instruction: &str,
) -> (Vec<Value>, i32) {
    let role = |m: &Value| m.get("role").and_then(Value::as_str).map(str::to_string);
    let is_ephemeral = |m: &Value| m.get("_ephemeral").and_then(Value::as_bool) == Some(true);
    let is_image_return = |m: &Value| {
        m.get("content")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .is_some_and(|t| t.starts_with("Image(s) returned by the tool call"))
    };
    let anchor = messages
        .iter()
        .rposition(|m| role(m).as_deref() == Some("user") && !is_ephemeral(m) && !is_image_return(m))
        .unwrap_or(messages.len());
    let text_of = |m: &Value| -> Option<String> {
        match m.get("content") {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
            Some(Value::Array(parts)) => {
                let t: Vec<&str> = parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect();
                (!t.is_empty()).then(|| t.join("\n"))
            }
            _ => None,
        }
    };

    // This turn: the model's notes and the specialist reports.
    let turn = if anchor < messages.len() { &messages[anchor + 1..] } else { &[][..] };
    let mut notes: Vec<String> = Vec::new();
    let mut reports: Vec<String> = Vec::new();
    for (i, m) in turn.iter().enumerate() {
        match role(m).as_deref() {
            Some("assistant") => {
                if let Some(t) = m.get("content").and_then(Value::as_str) {
                    let t = t.trim();
                    if !t.is_empty() {
                        notes.push(t.to_string());
                    }
                }
            }
            Some("tool") => {
                let label = call_label(turn, i).unwrap_or_default();
                if label.starts_with("await_specialists") || label.starts_with("call_specialist") {
                    if let Some(t) = text_of(m) {
                        reports.push(t);
                    }
                }
            }
            _ => {}
        }
    }
    let reads = read_ledger(turn, 60);

    // Fixed part: system messages before the anchor, and the anchor.
    let mut head: Vec<Value> = messages[..anchor.min(messages.len())]
        .iter()
        .filter(|m| role(m).as_deref() == Some("system"))
        .cloned()
        .collect();
    let anchor_msg = messages.get(anchor).cloned();
    let fixed_tokens: i32 = head.iter().map(count_message_tokens).sum::<i32>()
        + anchor_msg.as_ref().map(count_message_tokens).unwrap_or(0);
    // The closing note gets up to 60% of what is left, the history the rest.
    let room = budget_tokens.saturating_sub(fixed_tokens).max(0);
    let note_budget = room * 3 / 5;
    let note = salvage_note(&notes, &reports, reads.as_deref(), plan_position, instruction, note_budget);
    let note_msg = json!({
        "role": "user",
        "content": note,
        "_ephemeral": true,
        "_ephemeral_tag": "wrapup",
    });
    let mut used = fixed_tokens + count_message_tokens(&note_msg);

    // Earlier exchanges, their words only, newest first while they fit.
    let mut history: Vec<Value> = Vec::new();
    for m in messages[..anchor.min(messages.len())].iter().rev() {
        let r = role(m);
        if !matches!(r.as_deref(), Some("user") | Some("assistant")) || is_ephemeral(m) {
            continue;
        }
        let Some(t) = text_of(m) else { continue };
        let mut kept = json!({ "role": r, "content": t });
        // Its saved identity, so `save_messages` does not store it again.
        for k in ["id", "rowid"] {
            if let Some(v) = m.get(k) {
                kept[k] = v.clone();
            }
        }
        let n = count_message_tokens(&kept);
        if used + n > budget_tokens {
            break;
        }
        used += n;
        history.push(kept);
    }
    history.reverse();
    // A conversation may not open on the assistant's side.
    while history.first().and_then(|m| m.get("role")).and_then(Value::as_str) == Some("assistant") {
        used -= count_message_tokens(&history[0]);
        history.remove(0);
    }
    head.extend(history);
    head.extend(anchor_msg);
    head.push(note_msg);
    (head, used)
}

/// The closing note of [`salvage_turn`], kept to `budget` tokens: the
/// instruction, the plan and the read list always; then the notes and reports,
/// the newest notes first, each report cut to its share.
fn salvage_note(
    notes: &[String],
    reports: &[String],
    reads: Option<&str>,
    plan: Option<&str>,
    instruction: &str,
    budget: i32,
) -> String {
    use crate::agent::tokens::count_text_tokens;
    let mut tail = String::new();
    if let Some(r) = reads {
        tail.push_str(&format!("\n\nFiles you read this turn: {r}."));
    }
    if let Some(p) = plan {
        tail.push_str(&format!("\n\n{p}"));
    }
    tail.push_str(&format!("\n\n{instruction}]"));
    let opening = "[System: This turn's tool output no longer fits the context window, so \
                   it has been set aside.";
    let mut left = budget
        .saturating_sub(count_text_tokens(opening))
        .saturating_sub(count_text_tokens(&tail))
        .max(0);
    let mut body = String::new();
    if !reports.is_empty() {
        let each = (left / 2) / reports.len() as i32;
        body.push_str("\n\nReports from the specialists you asked:");
        for r in reports {
            let cut = cut_to_tokens(r, each);
            left -= count_text_tokens(&cut);
            body.push_str("\n\n");
            body.push_str(&cut);
        }
    }
    let mut kept: Vec<&str> = Vec::new();
    for n in notes.iter().rev() {
        let t = count_text_tokens(n) + 2;
        if t > left {
            break;
        }
        left -= t;
        kept.push(n);
    }
    if !kept.is_empty() {
        kept.reverse();
        body.push_str("\n\nYour own notes this turn, in order:\n- ");
        body.push_str(&kept.join("\n- "));
    }
    format!("{opening}{body}{tail}")
}

/// `text` cut to about `tokens` tokens at a line end, marked when cut.
fn cut_to_tokens(text: &str, tokens: i32) -> String {
    let have = crate::agent::tokens::count_text_tokens(text);
    if have <= tokens {
        return text.to_string();
    }
    let keep = (text.len() as f64 * tokens.max(0) as f64 / have.max(1) as f64) as usize;
    let mut end = floor_char_boundary(text, keep.min(text.len()));
    if let Some(nl) = text[..end].rfind('\n').filter(|&nl| nl > end / 2) {
        end = nl;
    }
    format!("{}\n[...cut for room]", &text[..end])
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
#[allow(dead_code)]
const RULE_QUESTION: &str = "Does the user set a lasting rule, decision, constraint or preference \
     for the rest of the work (not a one-off request)?";
#[allow(dead_code)]
const FACT_QUESTION: &str =
    "Does the user state a fact about themselves, their project, their setup or their situation?";
#[allow(dead_code)]
const ONE_OFF_QUESTION: &str = "Is the user's message only a new one-off request, a question, \
     'continue' or 'try again', with no lasting rule, decision or fact in it?";
/// The most exchanges rated per pass (two calls each).
const JUDGE_MAX: usize = 40;
/// Each call's budget. Compaction runs in the background.
const JUDGE_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);
/// Characters of each message shown to the filler question.
const JUDGE_MESSAGE_CHARS: usize = 600;
/// Characters of the user's message shown to the key questions.
#[cfg(test)]
const JUDGE_USER_CHARS: usize = 1_200;

/// The user's message in an exchange, as the key questions see it.
#[cfg(test)]
fn user_text(exchange: &[Value]) -> Option<String> {
    let m = exchange
        .iter()
        .find(|m| m.get("role").and_then(|v| v.as_str()) == Some("user"))?;
    let content = m.get("content").map(render_content_as_text).unwrap_or_default();
    let short: String = content.chars().take(JUDGE_USER_CHARS).collect();
    Some(format!("user: {short}"))
}

/// The key score from the three answers.
#[cfg(test)]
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
        // `key_q` decider calls are skipped because nothing consumes
        // `MARK_KEY_EXCHANGE`. Keep `p_filler` to filter filler exchanges.
        *slot = Some((p_filler, 0.0));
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

/// Stored rows as the message values compaction works on: rowid, role, text
/// content (image blocks collapsed to a placeholder), tool calls and the
/// tool call a result answers.
pub fn rows_to_values(rows: &[crate::storage::messages::MessageRow]) -> Vec<Value> {
    let mut values: Vec<Value> = Vec::new();
    for row in rows {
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
    values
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
    let acquired_at = sessions::compaction_lock_stamp(pool, session_id).await;
    let _lock = CompactionLock {
        pool: pool.clone(),
        session_id: session_id.to_string(),
        acquired_at,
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

/// Holds a session's compaction lock; releases it on drop (checked against
/// `acquired_at` so a stale pass cannot release a newer pass's live lock).
struct CompactionLock {
    pool: SqlitePool,
    session_id: String,
    acquired_at: Option<String>,
}

impl Drop for CompactionLock {
    fn drop(&mut self) {
        let pool = self.pool.clone();
        let session_id = std::mem::take(&mut self.session_id);
        let acquired_at = self.acquired_at.take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = sessions::release_compaction_lock_checked(
                    &pool,
                    &session_id,
                    acquired_at.as_deref(),
                )
                .await;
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

    let values = rows_to_values(&rows);
    // Remove system messages
    let mut values: Vec<Value> = values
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
    // Notes are made from what the user wrote, not from the prompt an app
    // wrapped it in. Only after the reserve floor, which is about real sizes.
    if let Some(tag) = crate::agent::user_text::tag_of(session.metadata.as_deref()) {
        crate::agent::user_text::keep_own_words(&mut values[..candidate_len], &tag);
    }
    let candidate_rows: &[Value] = &values[..candidate_len];

    if candidate_rows.is_empty() {
        // Everything still live is inside the reserve floor: the recent turns
        // themselves are what fills the window, and there is nothing older to
        // fold. `force` cannot help — it bypasses the high-water gate, not an
        // empty candidate set.
        return Err(CompactionSkip::NothingToFold);
    }

    let high_water = compaction_high_water(token_cfg, context_length);
    // Guarantee hysteresis so small windows do not have `high_water == low_water`
    // and thrash the KV prefix cache, without forcing large windows well below
    // their configured `compaction_target_ratio`.
    let target = (context_length as f64 * token_cfg.compaction_target_ratio) as i32;
    let min_gap = (high_water / 8).max(1_000).min(high_water);
    let low_water = target.min(high_water.saturating_sub(min_gap)).max(0);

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
        // What came from Google stays with the chat's own provider.
        let app_id = if crate::google::session_is_marked(pool, session_id).await {
            None
        } else {
            sessions::owner_of(pool, session_id).await.ok().flatten()
        };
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

    // How much conversation one notes request may carry.
    //
    // A provider writes the notes several exchanges at a time
    // (`exchange_notes::batch_prompt`); the local model writes them one
    // exchange at a time, so its requests are small whatever the chunk. The
    // budget is the window less the instructions, the schema, the reply and
    // a margin. Anything that does not fit is folded by a later pass below
    // rather than dropped.
    // The owning app's choice of summarizer, read before sizing chunks so
    // `fold_budget` reflects the model that actually writes the notes.
    let choice = crate::agent::summarizer_model::for_session(pool, session_id).await;
    let uses_local_summarizer =
        matches!(choice, crate::agent::summarizer_model::SummarizerModel::Local);
    let fold_budget = {
        let overhead = count_messages_tokens(&exchange_notes::batch_prompt(&[]))
            + count_text_tokens(&exchange_notes::batch_schema(1).to_string()) * 2;
        let window = if uses_local_summarizer {
            summarizer
                .local_window()
                .map_or(context_length, |w| w.min(context_length))
        } else {
            context_length
        };
        let budget = window
            .saturating_sub(overhead)
            .saturating_sub(SUMMARIZER_REPLY_RESERVE)
            .saturating_sub(SUMMARIZER_PROMPT_MARGIN);
        budget.max(1024) as i64
    };
    // Split the fold region into window-sized chunks of whole exchanges,
    // oldest first, stopping once enough raw tokens have been folded to bring
    // the rest under low-water. Chunk *packing* uses the rendered exchange
    // token count (tool outputs are dropped by `render_exchange`), so
    // tool-heavy exchanges pack into one batch instead of 4 single calls.
    let mut chunks: Vec<Vec<(Vec<Value>, bool)>> = Vec::new();
    let mut current: Vec<(Vec<Value>, bool)> = Vec::new();
    let mut current_rendered_tokens: i64 = 0;
    let mut remaining_tokens = foldable_tokens;
    for (i, exchange) in candidate_exchanges.into_iter().enumerate() {
        let exchange_tokens: i64 = exchange
            .iter()
            .map(|v| token_of(v.get("rowid").and_then(|r| r.as_i64()).unwrap_or(0)))
            .sum();
        let rendered_tokens =
            count_text_tokens(&exchange_notes::render_exchange(&exchange)) as i64;
        // A dropped exchange rides along so the watermark passes it, but
        // gets no note, so it costs the chunk nothing.
        if dropped[i] {
            current.push((exchange, true));
            remaining_tokens -= exchange_tokens;
            if remaining_tokens <= low_water as i64 {
                break;
            }
            continue;
        }
        // Never a new chunk on an empty one: a single exchange larger than
        // the whole budget still has to go somewhere.
        if !current.is_empty() && current_rendered_tokens + rendered_tokens > fold_budget {
            chunks.push(std::mem::take(&mut current));
            current_rendered_tokens = 0;
        }
        current.push((exchange, false));
        current_rendered_tokens += rendered_tokens;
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
    // Each chunk is committed at once: an aborted pass keeps what it already
    // paid for, and the next pass starts after it.
    let mut merged = existing_slots.clone().unwrap_or_else(|| json!({}));
    let mut watermark = compacted_through;
    let user_rowids = exchange_notes::turn_numbers(pool, session_id).await;
    let plan = crate::plan::load(pool, session_id).await;
    let mut folded_rows = 0usize;
    let mut tokens_folded: i64 = 0;
    let mut last_error: Option<String> = None;
    for chunk in &chunks {
        let exchanges: Vec<&[Value]> = chunk.iter().map(|(e, _)| e.as_slice()).collect();
        let skip: Vec<bool> = chunk.iter().map(|(_, d)| *d).collect();
        // Never fails for a model's sake: a note no model wrote is built by
        // code. It stops only when a call yielded to a chat, and a forced
        // pass (the chat overflowed) never yields.
        let notes = match exchange_notes::ensure_notes(
            pool,
            session_id,
            summarizer,
            &choice,
            provider_id,
            provider_model.clone(),
            &exchanges,
            &skip,
            !force,
        )
        .await
        {
            Ok(n) => n,
            Err(e) => {
                tracing::debug!("compaction: notes for session {session_id} yielded: {e}");
                last_error = Some(e);
                break;
            }
        };
        let folded: Vec<exchange_notes::Folded<'_>> = exchanges
            .iter()
            .zip(notes)
            .filter_map(|(rows, note)| {
                let first = rows.first()?.get("rowid")?.as_i64()?;
                Some(exchange_notes::Folded {
                    turn: exchange_notes::turn_of(&user_rowids, first),
                    note: note?,
                    rows,
                })
            })
            .collect();
        merged = normalize_slots(&merged);
        merged = exchange_notes::fold(merged, &folded);
        exchange_notes::set_task_state(&mut merged, plan.as_ref(), folded.last());
        merged = consolidate_slot_if_needed(
            merged,
            summarizer_cfg.max_slot_items,
            memory_cfg.artifacts_max_tokens,
        );

        let Some(new_watermark) = chunk
            .last()
            .and_then(|(e, _)| e.last())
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
        for (rows, _) in chunk {
            folded_rows += rows.len();
            tokens_folded += rows
                .iter()
                .map(|v| token_of(v.get("rowid").and_then(|r| r.as_i64()).unwrap_or(0)))
                .sum::<i64>();
        }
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

        assert_eq!(key[0][MARK_KEY], MARK_KEY_EXCHANGE);
        assert_eq!(filler[0][MARK_KEY], MARK_DROP);
        assert!(unsure[0].get(MARK_KEY).is_none());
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
        // `key_q` decider calls are skipped because nothing consumes
        // `MARK_KEY_EXCHANGE`, so key score stays 0.0 while filler is rated.
        assert!(ratings
            .iter()
            .all(|r| r.is_some_and(|(f, k)| (f - 0.1).abs() < 1e-6 && k.abs() < 1e-6)));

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
        assert!(masked_content.contains("bytes set aside"));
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

        let shrunk = shrink_live_turn(&messages, budget, &cfg, None).expect("must shrink");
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
            let Some(shrunk) = shrink_live_turn(&messages, budget, &cfg, None) else {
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

    /// When steps are dropped, the notice says where the model is in its
    /// plan: the steps that showed it are the ones that went.
    #[test]
    fn the_elision_notice_names_the_plan_step() {
        let cfg = TokenManagementConfig::default();
        let mut messages = vec![json!({"role": "user", "content": "start"})];
        for i in 0..8 {
            messages.push(json!({"role": "assistant", "content": "w ".repeat(3000),
                "tool_calls": [{"id": format!("call{i}"), "type": "function"}]}));
            messages
                .push(json!({"role": "tool", "content": "ok", "tool_call_id": format!("call{i}")}));
        }
        let budget = count_messages_tokens(&messages) / 4;
        let note = "You are on step 4 of 7 of your plan: Draft the summary.";
        let shrunk = shrink_live_turn(&messages, budget, &cfg, Some(note)).expect("must shrink");
        let notice = shrunk
            .iter()
            .find_map(|m| m["content"].as_str().filter(|c| c.contains("were elided")))
            .expect("a notice");
        assert!(notice.ends_with(&format!(" {note}]")), "{notice}");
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
        assert!(shrink_live_turn(&messages, 100_000, &cfg, None).is_none());
        // Nothing eligible (too few groups) is also `None`, not a panic.
        assert!(shrink_live_turn(&messages, 1, &cfg, None).is_none());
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
    fn the_notes_prompt_collapses_image_blocks() {
        let base64_payload = "QUJD".repeat(1000);
        let content = json!([
            {"type": "text", "text": "describe this"},
            {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{base64_payload}")}},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
        ]);
        let rows = vec![json!({"role": "user", "content": render_content_as_text(&content)})];
        let prompt = exchange_notes::note_prompt(&rows);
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

#[cfg(test)]
mod step_and_salvage_tests {
    use super::*;
    use serde_json::json;

    fn read_call(id: &str, path: &str, args: Value) -> Value {
        let mut a = args;
        a["path"] = json!(path);
        json!({"role": "assistant", "content": "", "tool_calls": [{
            "id": id, "type": "function",
            "function": {"name": "lean_file_read", "arguments": a.to_string()}
        }]})
    }

    fn result(id: &str, text: &str) -> Value {
        json!({"role": "tool", "tool_call_id": id, "content": text})
    }

    #[test]
    fn the_ledger_names_the_parts_read_of_a_document() {
        let call = |name: &str, args: Value| {
            json!({"role": "assistant", "tool_calls": [{"id": "x", "function":
                {"name": name, "arguments": args.to_string()}}]})
        };
        let msgs = vec![
            call("doc_open", json!({"path": "C:/chat/downloads/page-1.md"})),
            call("doc_find", json!({"document": "d1a2b3", "query": "tides"})),
            call("doc_read", json!({"document": "d1a2b3", "target": "s2-s3"})),
        ];
        let ledger = read_ledger(&msgs, 10).unwrap();
        for part in [
            "downloads/page-1.md (map of the sections)",
            "search \"tides\"",
            "s2-s3",
        ] {
            assert!(ledger.contains(part), "{ledger}");
        }
    }

    #[test]
    fn the_ledger_names_each_part_read_and_does_not_repeat_one() {
        let msgs = vec![
            read_call("a", "C:\\proj\\core\\chain.py", json!({"start_line": 1, "end_line": 220})),
            read_call("b", "C:\\proj\\core\\chain.py", json!({"start_line": 484, "end_line": 640})),
            read_call("c", "C:\\proj\\core\\chain.py", json!({"start_line": 1, "end_line": 220})),
            read_call("d", "C:\\proj\\output\\html.py", json!({"query": "def render"})),
            read_call("e", "C:\\proj\\output\\writer.py", json!({})),
        ];
        let l = read_ledger(&msgs, 10).unwrap();
        assert_eq!(
            l,
            "core/chain.py (lines 1-220, lines 484-640); output/html.py (search \"def render\"); \
             output/writer.py (first page)"
        );
        assert!(read_ledger(&msgs, 1).unwrap().ends_with("and 2 more reads of other files"));
    }

    #[test]
    fn a_masked_result_is_headed_by_the_read_that_made_it() {
        let big = "x\n".repeat(4000);
        let mut msgs = vec![
            json!({"role": "user", "content": "review"}),
            read_call("a", "src/chain.py", json!({"start_line": 10, "end_line": 900})),
            result("a", &big),
            read_call("b", "src/html.py", json!({})),
            result("b", "small"),
            read_call("c", "src/w.py", json!({})),
            result("c", "small"),
        ];
        let cfg = TokenManagementConfig::default();
        let (out, _) = mask_live_turn_counted(&msgs, 200, &cfg).unwrap();
        let masked = out[2]["content"].as_str().unwrap();
        assert!(masked.starts_with("[lean_file_read src/chain.py, lines 10-900]\n"), "{masked}");
        assert!(masked.contains("You have read this"));
        // The builder's mask labels the same way.
        msgs[2]["rowid"] = json!(1);
        tool_mask_in_place(&mut msgs, 99, &cfg);
        assert!(msgs[2]["content"].as_str().unwrap().starts_with("[lean_file_read src/chain.py"));
    }

    #[test]
    fn the_step_budget_stays_between_its_shares() {
        assert_eq!(step_output_budget(100_000, 0, 10_000), 25_000);
        assert_eq!(step_output_budget(100_000, 80_000, 10_000), 10_000);
        assert_eq!(step_output_budget(100_000, 70_000, 10_000), 20_000);
    }

    #[test]
    fn a_step_too_big_for_its_budget_cuts_the_big_results_only() {
        let big = "line of code here\n".repeat(3000);
        let mut results = vec![big.clone(), "short".to_string(), big.clone(), big];
        let keep = vec![false, false, false, true];
        let before = count_text_tokens(&results[3]);
        let budget = before + 4000;
        let cut = fit_step_results(&mut results, &keep, budget);
        assert_eq!(cut, 2);
        assert_eq!(results[1], "short");
        assert_eq!(count_text_tokens(&results[3]), before, "a kept result is never cut");
        assert!(results[0].contains("more bytes cut"));
        let total: i32 = results.iter().map(|r| count_text_tokens(r)).sum();
        assert!(total <= budget + 300, "{total} vs {budget}");
        // Under budget: nothing changes.
        let mut small = vec!["a".to_string(), "b".to_string()];
        assert_eq!(fit_step_results(&mut small, &[false, false], 1000), 0);
    }

    #[test]
    fn a_salvaged_turn_keeps_the_notes_reports_and_request_and_fits() {
        let page = "def f():\n    pass\n".repeat(5000);
        let msgs = vec![
            json!({"role": "system", "content": "persona"}),
            json!({"role": "user", "content": "earlier question", "id": "u1", "rowid": 1}),
            json!({"role": "assistant", "content": "earlier answer", "id": "a1", "rowid": 2}),
            json!({"role": "user", "content": "review the pipeline", "id": "u2", "rowid": 3}),
            json!({"role": "assistant", "content": "Tracing the chain first.", "tool_calls": [
                {"id": "s", "type": "function", "function": {"name": "await_specialists", "arguments": "{}"}},
                {"id": "r", "type": "function", "function": {"name": "lean_file_read",
                    "arguments": "{\"path\": \"core/chain.py\", \"start_line\": 1, \"end_line\": 400}"}}
            ]}),
            result("s", "REPORT: heading levels are dropped at the adapter"),
            result("r", &page),
            json!({"role": "assistant", "content": "Two structural losses are clear.", "tool_calls": [
                {"id": "r2", "type": "function", "function": {"name": "lean_file_read",
                    "arguments": "{\"path\": \"output/html.py\"}"}}
            ]}),
            result("r2", &page),
        ];
        let (out, n) = salvage_turn(&msgs, 2_000, Some("Plan: step 3 of 4"), "Answer now.");
        assert!(n <= 2_000, "{n}");
        assert_eq!(out.iter().filter(|m| m["role"] == "tool").count(), 0);
        let note = out.last().unwrap();
        assert_eq!(note["_ephemeral_tag"], "wrapup");
        let t = note["content"].as_str().unwrap();
        for want in [
            "Tracing the chain first.",
            "Two structural losses are clear.",
            "heading levels are dropped",
            "core/chain.py (lines 1-400)",
            "Plan: step 3 of 4",
            "Answer now.",
        ] {
            assert!(t.contains(want), "missing {want:?} in {t}");
        }
        assert_eq!(out[0]["content"], "persona");
        assert_eq!(out[out.len() - 2]["content"], "review the pipeline");
        assert!(out.iter().any(|m| m["content"] == "earlier answer" && m["id"] == "a1"));
    }
}

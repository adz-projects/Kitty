//! Compaction built for a very small summarizer: notes on one exchange at a
//! time, checked, and folded into memory by code.
//!
//! The summarizer that used to fold a chunk was handed ~12K tokens of
//! conversation and the whole existing memory, and asked for five kinds of
//! item at once, *only the new ones*. A 1.7B model does that unevenly: the
//! task state described a request a few turns before the end (the end of a
//! long prompt is the hardest place for it to attend to), "only new items"
//! needs a comparison it does badly, and nothing could check its decisions
//! or facts. So the work is split by who does it best:
//!
//! - **Code** takes the exact identifiers (paths and URLs from tool calls and
//!   text), the files written, the deliverable's verbatim excerpt, the turn
//!   numbers and the task state (the plan's, `crate::plan`, else the last
//!   exchange's), and does every comparison: deduplication, which decision
//!   replaces which, what fits the budget.
//! - **The model** answers a few small questions about a single exchange
//!   ([`NOTE_SCHEMA`]): what was asked, what came of it, decisions and facts
//!   about the user (each with a word-for-word quote), a deliverable's name,
//!   and what is left open. It never sees the existing memory.
//! - **Checks**: a decision or fact whose quote is not in the exchange is
//!   dropped ([`ground_note`]); a field that is missing or leaked reasoning is
//!   replaced by a code-built one ([`fallback_note`]), so a failed call leaves
//!   less detail, never nothing.
//!
//! Notes are written between turns when the summarizer is the local model
//! ([`write_when_away`], one short exchange at a time, once the user has left
//! the machine), and stored (`exchange_notes`), so compaction is mostly code
//! merging notes that exist. With a provider summarizer they are written at
//! compaction instead, several exchanges per call ([`batch_schema`]), so
//! nothing is billed per turn.
//!
//! Memory then holds, besides the older slot shape (still rendered): a
//! **ledger** of decisions and facts (kind, text, quote, the turn it came
//! from and the turn it was last relevant), kept within its budget by
//! recency of relevance rather than by dropping the oldest; a **timeline**,
//! one line per exchange, merged into ranges by code as it grows; and the
//! files written.

use std::collections::HashMap;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::SqlitePool;

use crate::agent::compaction::{ground_norm, is_scratchpad, render_content_as_text};
use crate::agent::summarizer_chain::SummarizerChain;
use crate::agent::summarizer_model::SummarizerModel;

/// Longest text of a message shown to the note writer, in characters; the
/// middle of a longer one is left out.
const EXCHANGE_TEXT_CHARS: usize = 2_400;
/// Most tool calls listed for one exchange.
const TOOL_CALLS_SHOWN: usize = 10;
/// Local note calls one compaction pass may make; the rest go in one batch.
const MAX_LOCAL_NOTES_PER_PASS: usize = 8;
/// Most exchanges in one batch call.
const BATCH_MAX: usize = 12;
/// Newest exchanges one pass between turns writes notes for.
const PENDING_NOTES: usize = 8;
/// Exchanges a compaction writes notes for on the local model, one call each,
/// while the user is at the machine. They share its GPU, so the rest go to
/// the provider in one batch.
const LOCAL_NOTES_USER_PRESENT: usize = 2;
/// How often a waiting pass looks whether the user has left.
#[cfg(not(test))]
const AWAY_POLL: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(test)]
const AWAY_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// Timeline lines kept before the oldest are merged into a range.
pub const TIMELINE_MAX: usize = 16;
/// How many of the oldest lines one merge takes.
const TIMELINE_MERGE: usize = 6;
/// Decisions kept in the ledger.
pub const LEDGER_DECISIONS: usize = 10;
/// Facts about the user kept in the ledger.
pub const LEDGER_FACTS: usize = 12;
/// Files-written entries kept.
const FILES_WRITTEN_MAX: usize = 12;
/// Identifiers taken from one exchange, per kind.
const IDENTIFIERS_PER_EXCHANGE: usize = 8;
/// Word overlap at which two ledger entries of one kind are the same item
/// (the newer wording replaces the older).
const SAME_ITEM_OVERLAP: f64 = 0.6;

const ASKED_MAX: usize = 200;
const OUTCOME_MAX: usize = 240;
const ITEM_MAX: usize = 200;
const QUOTE_MAX: usize = 160;
const QUOTE_MIN: usize = 8;
const ABOUT_MAX: usize = 40;
const DELIVERABLE_MAX: usize = 60;
const OPEN_MAX: usize = 200;
/// Longest deliverable excerpt stored, in characters (the artifact limit).
const EXCERPT_MAX: usize = 1_500;

fn note_properties() -> Value {
    let quoted = |item: &str, what: &str| {
        json!({
            "type": "array",
            "maxItems": 4,
            "description": what,
            "items": {
                "type": "object",
                "properties": {
                    item: {"type": "string", "maxLength": ITEM_MAX},
                    "about": {"type": "string", "maxLength": ABOUT_MAX},
                    "quote": {"type": "string", "maxLength": QUOTE_MAX}
                },
                "required": [item, "about", "quote"]
            }
        })
    };
    json!({
        "asked": {"type": "string", "maxLength": ASKED_MAX,
                  "description": "What the user asked for, in one plain sentence."},
        "outcome": {"type": "string", "maxLength": OUTCOME_MAX,
                    "description": "What came of it, in one plain sentence."},
        "decisions": quoted("decision", "Choices the user made or agreed to that hold from now on, each with a word-for-word quote. Usually none."),
        "user_facts": quoted("fact", "Facts about the user themselves, each with a word-for-word quote. Usually none."),
        "deliverable": {"type": "string", "maxLength": DELIVERABLE_MAX,
                        "description": "A short name for a finished document, draft, list or plan the reply contains; else empty."},
        "open": {"type": "string", "maxLength": OPEN_MAX,
                 "description": "What is still to do or unanswered; else empty."}
    })
}

const NOTE_FIELDS: [&str; 6] = [
    "asked",
    "outcome",
    "decisions",
    "user_facts",
    "deliverable",
    "open",
];

/// One exchange's note. Its limits are in the grammar, not only in prose, so
/// a local model decoding under it cannot exceed them.
pub static NOTE_SCHEMA: once_cell::sync::Lazy<Value> = once_cell::sync::Lazy::new(
    || json!({"type": "object", "properties": note_properties(), "required": NOTE_FIELDS}),
);

/// `n` notes at once, in order, for a provider summarizer.
pub fn batch_schema(n: usize) -> Value {
    json!({
        "type": "object",
        "properties": {
            "notes": {
                "type": "array",
                "minItems": n,
                "maxItems": n,
                "items": NOTE_SCHEMA.clone()
            }
        },
        "required": ["notes"]
    })
}

const NOTE_INSTRUCTIONS: &str = "You take notes on an exchange between a user and an AI \
assistant, for the assistant's memory. Fill every field from the exchange alone.\n\
- asked: what the user asked for, in one plain sentence.\n\
- outcome: what came of it (the answer, the result, or what was made), in one plain sentence.\n\
- decisions: choices the user made or agreed to that should hold from now on (requirements, \
constraints, preferences about this work). Each needs `about`, the thing it is about in one to \
three words (\"spelling\", \"database\", \"length\"), and a quote copied word for word from the \
exchange that shows it. Most exchanges have none: then leave the list empty.\n\
- user_facts: what the user says about themselves (their job, where they work, their situation, \
what they use or need: \"I'm a nurse\", \"we're both vegetarian\"), each with `about` (\"job\", \
\"diet\") and a word-for-word quote. Usually none.\n\
- deliverable: if the assistant's reply contains a finished document, draft, list or plan, a \
short name for it; otherwise empty.\n\
- open: what is still to do or unanswered after this exchange; otherwise empty.\n\
Write only the values, with no notes to yourself.";

const BATCH_INSTRUCTIONS: &str = "You are given several exchanges, numbered. Write one note per \
exchange, in the same order, in `notes`; each note uses that exchange alone.";

/// A decision or fact with the words it rests on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quoted {
    pub text: String,
    /// What it is about, in a word or three: a newer item about the same
    /// thing replaces the older one.
    #[serde(default)]
    pub about: String,
    pub quote: String,
}

/// One exchange's note, as stored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub asked: String,
    pub outcome: String,
    #[serde(default)]
    pub decisions: Vec<Quoted>,
    #[serde(default)]
    pub user_facts: Vec<Quoted>,
    #[serde(default)]
    pub deliverable: String,
    #[serde(default)]
    pub open: String,
    /// `model` or `fallback`.
    #[serde(default)]
    pub source: String,
}

// ---------------------------------------------------------------------------
// Reading an exchange

fn role(m: &Value) -> &str {
    m.get("role").and_then(|v| v.as_str()).unwrap_or("")
}

fn text_of(m: &Value) -> String {
    m.get("content")
        .map(render_content_as_text)
        .unwrap_or_default()
}

/// The user's message, if the exchange starts with one.
/// Boilerplate appended on "Regenerate" turns (same constant as
/// `memorabilia_harvest::REGENERATE_NOTE`).
const REGENERATE_NOTE: &str =
    "\n\n(Please reconsider your previous answer above and provide an improved response.)";

fn user_message(rows: &[Value]) -> Option<String> {
    rows.first()
        .filter(|m| role(m) == "user")
        .map(|m| {
            let t = text_of(m);
            t.strip_suffix(REGENERATE_NOTE).unwrap_or(&t).to_string()
        })
}

/// The assistant's last message with text: its reply.
fn final_reply(rows: &[Value]) -> Option<String> {
    rows.iter()
        .rev()
        .filter(|m| role(m) == "assistant")
        .map(text_of)
        .find(|t| !t.trim().is_empty())
}

/// Each tool call in the exchange as (name, arguments).
fn tool_calls(rows: &[Value]) -> Vec<(String, Value, String)> {
    let mut out = Vec::new();
    for m in rows.iter().filter(|m| role(m) == "assistant") {
        let Some(calls) = m.get("tool_calls").and_then(|v| v.as_array()) else {
            continue;
        };
        for c in calls {
            let f = c.get("function").unwrap_or(c);
            let name = f
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = match f.get("arguments") {
                Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
                Some(v) => v.clone(),
                None => Value::Null,
            };
            let id = c
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !name.is_empty() {
                out.push((name, args, id));
            }
        }
    }
    out
}

fn elide(s: &str, max: usize) -> String {
    let s = s.trim();
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let head = max * 3 / 4;
    let tail = max - head;
    let h: String = s.chars().take(head).collect();
    let t: String = s.chars().skip(n - tail).collect();
    format!("{h}\n[\u{2026}]\n{t}")
}

fn cut(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

fn first_sentence(s: &str, max: usize) -> String {
    let flat = s
        .lines()
        .map(|l| l.trim().trim_start_matches(['#', '*', '-', '>', ' ']))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let end = flat
        .char_indices()
        .find(|(i, c)| {
            matches!(c, '.' | '!' | '?')
                && flat[i + c.len_utf8()..].starts_with(char::is_whitespace)
        })
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(flat.len());
    cut(&flat[..end], max)
}

fn short_args(args: &Value) -> String {
    let Some(obj) = args.as_object() else {
        return String::new();
    };
    obj.iter()
        .filter(|(k, _)| !k.starts_with('_') && k.as_str() != "session_id")
        .filter_map(|(k, v)| v.as_str().map(|s| format!("{k}=\"{}\"", cut(s, 80))))
        .take(2)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The exchange as the note writer sees it: the user's message, the tools
/// called (names and a couple of arguments, never their output) and the
/// reply, each long text with its middle left out.
pub fn render_exchange(rows: &[Value]) -> String {
    let mut out = String::new();
    match user_message(rows) {
        Some(u) => out.push_str(&format!("USER:\n{}\n", elide(&u, EXCHANGE_TEXT_CHARS))),
        None => out.push_str("USER: (an earlier message; this continues its work)\n"),
    }
    let calls = tool_calls(rows);
    if !calls.is_empty() {
        let shown: Vec<String> = calls
            .iter()
            .take(TOOL_CALLS_SHOWN)
            .map(|(n, a, _)| format!("{n}({})", short_args(a)))
            .collect();
        let more = calls.len().saturating_sub(TOOL_CALLS_SHOWN);
        out.push_str(&format!(
            "\nASSISTANT used tools: {}{}\n",
            shown.join("; "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        ));
    }
    if let Some(r) = final_reply(rows) {
        out.push_str(&format!(
            "\nASSISTANT:\n{}\n",
            elide(&r, EXCHANGE_TEXT_CHARS)
        ));
    }
    out
}

/// What a quote is checked against: every word the user and the assistant
/// wrote in the exchange (tool output aside), normalized.
fn grounding_source(rows: &[Value]) -> String {
    let text = rows
        .iter()
        .filter(|m| matches!(role(m), "user" | "assistant"))
        .map(text_of)
        .collect::<Vec<_>>()
        .join("\n");
    norm(&text)
}

fn norm(s: &str) -> String {
    let s = s
        .replace(['\u{2018}', '\u{2019}'], "'")
        .replace(['\u{201c}', '\u{201d}'], "\"");
    ground_norm(&s)
}

/// The prompt for one exchange's note.
pub fn note_prompt(rows: &[Value]) -> Vec<Value> {
    vec![
        json!({"role": "system", "content": NOTE_INSTRUCTIONS}),
        json!({"role": "user", "content": format!("EXCHANGE:\n{}", render_exchange(rows))}),
    ]
}

/// The prompt for several exchanges' notes at once.
pub fn batch_prompt(exchanges: &[&[Value]]) -> Vec<Value> {
    let body = exchanges
        .iter()
        .enumerate()
        .map(|(i, rows)| format!("EXCHANGE {}:\n{}", i + 1, render_exchange(rows)))
        .collect::<Vec<_>>()
        .join("\n---\n");
    vec![
        json!({"role": "system", "content": format!("{NOTE_INSTRUCTIONS}\n{BATCH_INSTRUCTIONS}")}),
        json!({"role": "user", "content": body}),
    ]
}

// ---------------------------------------------------------------------------
// Checking a note

fn clean_field(v: Option<&Value>, max: usize) -> String {
    let s = v.and_then(|v| v.as_str()).unwrap_or("").trim();
    if s.is_empty() || is_scratchpad(s) || echoes_instructions(s) {
        return String::new();
    }
    cut(s, max)
}

/// A field that repeats the instructions ("what the user asked for, in one
/// plain sentence") instead of answering them.
fn echoes_instructions(s: &str) -> bool {
    let s = norm(s);
    let s = s.trim_end_matches(['.', ' ']);
    s.chars().count() >= 12
        && [NOTE_INSTRUCTIONS, BATCH_INSTRUCTIONS]
            .iter()
            .any(|i| norm(i).contains(s))
}

/// Whether `quote` is in the exchange: word for word (case, spacing and
/// curly quotes aside), each part of it when the model left a gap (`…`).
fn quote_in(quote: &str, source: &str) -> bool {
    let q = norm(quote);
    let q = q.trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace());
    if q.chars().count() < QUOTE_MIN {
        return false;
    }
    let parts: Vec<&str> = q
        .split("...")
        .flat_map(|p| p.split('\u{2026}'))
        .map(|p| p.trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\''))
        .filter(|p| !p.is_empty())
        .collect();
    !parts.is_empty()
        && parts
            .iter()
            .all(|p| p.chars().count() >= 4 && source.contains(p))
}

fn quoted_items(v: Option<&Value>, key: &str, source: &str) -> Vec<Quoted> {
    let Some(items) = v.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out: Vec<Quoted> = Vec::new();
    for item in items {
        let text = clean_field(item.get(key), ITEM_MAX);
        let quote = item.get("quote").and_then(|v| v.as_str()).unwrap_or("");
        // A question ("Shall we start with an outline?") decides nothing.
        if text.is_empty() || !quote_in(quote, source) || is_question(quote) {
            continue;
        }
        if out.iter().any(|q| norm(&q.text) == norm(&text)) {
            continue;
        }
        out.push(Quoted {
            text,
            about: clean_field(item.get("about"), ABOUT_MAX),
            quote: cut(quote, QUOTE_MAX),
        });
    }
    out
}

/// Keep what the exchange supports: a decision or fact only when its quote
/// is in the exchange, a field only when it is not leaked reasoning. A
/// missing `asked` or `outcome` is filled from [`fallback_note`].
pub fn ground_note(raw: &Value, rows: &[Value]) -> Note {
    let source = grounding_source(rows);
    let fallback = fallback_note(rows);
    let mut note = Note {
        asked: clean_field(raw.get("asked"), ASKED_MAX),
        outcome: clean_field(raw.get("outcome"), OUTCOME_MAX),
        decisions: quoted_items(raw.get("decisions"), "decision", &source),
        user_facts: quoted_items(raw.get("user_facts"), "fact", &source),
        deliverable: clean_field(raw.get("deliverable"), DELIVERABLE_MAX),
        open: clean_field(raw.get("open"), OPEN_MAX),
        source: "model".to_string(),
    };
    if is_filler(&note.open) {
        note.open.clear();
    }
    // What the user says about themselves, which a small model often skips.
    for fact in fallback.user_facts {
        if !note
            .user_facts
            .iter()
            .any(|f| overlap(&f.quote, &fact.quote) >= SAME_ITEM_OVERLAP)
        {
            note.user_facts.push(fact);
        }
    }
    if note.asked.is_empty() {
        note.asked = fallback.asked;
    }
    if note.outcome.is_empty() {
        note.outcome = fallback.outcome;
    }
    // A deliverable is only named when the reply is long enough to hold one.
    if final_reply(rows).is_none_or(|r| r.split_whitespace().count() < 60) {
        note.deliverable.clear();
    }
    note
}

/// A note built by code alone: the start of the user's message and the
/// reply's first sentence (or the tools it called).
pub fn fallback_note(rows: &[Value]) -> Note {
    let asked = match user_message(rows) {
        Some(u) if !u.trim().is_empty() => first_sentence(&u, 160),
        Some(_) => "(an attachment)".to_string(),
        None => "(continuing the previous request)".to_string(),
    };
    let outcome = match final_reply(rows) {
        Some(r) => first_sentence(&r, 200),
        None => {
            let mut names: Vec<String> = tool_calls(rows).into_iter().map(|(n, _, _)| n).collect();
            names.dedup();
            if names.is_empty() {
                "No reply yet.".to_string()
            } else {
                cut(&format!("Worked with {}.", names.join(", ")), 200)
            }
        }
    };
    Note {
        asked,
        outcome,
        user_facts: user_message(rows)
            .map(|u| self_descriptions(&u))
            .unwrap_or_default(),
        source: "fallback".to_string(),
        ..Default::default()
    }
}

static SELF_RE: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:I'm an?|I am an?|I work (?:at|as|in|for)|I run (?:an?|my|our|the|IT\b)|I live in|I'm based in|my name is|we're both|we are both)\b[^.!?;
]{2,100}",
    )
    .unwrap()
});
static CLAUSE_END_RE: once_cell::sync::Lazy<Regex> =
    once_cell::sync::Lazy::new(|| Regex::new(r"(?i),| and (?:I|we)\b| but | so ").unwrap());

/// Sentences in which the user describes themselves ("I run IT at a small
/// clinic", "we're both vegetarian"), cut at the clause's end, as facts
/// quoted from their own words. No topic: each stands on its own.
fn self_descriptions(user: &str) -> Vec<Quoted> {
    let mut out: Vec<Quoted> = Vec::new();
    for m in SELF_RE.find_iter(user).take(3) {
        let text = m.as_str();
        let text = match CLAUSE_END_RE.find(text) {
            Some(end) => &text[..end.start()],
            None => text,
        }
        .trim();
        if text.split_whitespace().count() < 3 || out.iter().any(|q| q.quote == text) {
            continue;
        }
        out.push(Quoted {
            text: cut(text, ITEM_MAX),
            about: String::new(),
            quote: cut(text, QUOTE_MAX),
        });
    }
    out
}

fn is_question(quote: &str) -> bool {
    quote
        .trim()
        .trim_end_matches(['"', '\'', ')', ' '])
        .ends_with('?')
}

static FILLER_RE: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| {
    Regex::new(
        r"(?i)^(?:none|n/?a|nothing|no(?:thing)?\.?)$|^(?:none|nothing)\b|no further (?:action|steps?|work)|nothing (?:else|more|further)|(?:is|are) (?:complete|done|finished)\b|has (?:been )?provided",
    )
    .unwrap()
});

/// An `open` that says nothing is open.
fn is_filler(open: &str) -> bool {
    FILLER_RE.is_match(open.trim())
}

// ---------------------------------------------------------------------------
// What code takes from an exchange

static URL_RE: once_cell::sync::Lazy<Regex> =
    once_cell::sync::Lazy::new(|| Regex::new(r#"https?://[^\s)\]>"'<`]+"#).unwrap());
static PATH_RE: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| {
    Regex::new(r#"(?:[A-Za-z]:[\\/]|~/|/)[^\s"'<>|*?`()]+\.[A-Za-z0-9]{1,6}\b"#).unwrap()
});

const PATH_KEYS: &[&str] = &[
    "path",
    "file_path",
    "file",
    "paths",
    "files",
    "filename",
    "workspace",
    "module_path",
    "output_path",
    "dest",
    "destination",
    "source",
    "target",
    "directory",
    "dir",
    "folder",
    "cwd",
    "cached_path",
];

fn trim_url(u: &str) -> String {
    u.trim_end_matches(['.', ',', ';', ':', '!', '?'])
        .to_string()
}

fn collect_arg_strings(
    v: &Value,
    key: Option<&str>,
    paths: &mut Vec<String>,
    urls: &mut Vec<String>,
) {
    match v {
        Value::String(s) => {
            let s = s.trim();
            if s.starts_with("http://") || s.starts_with("https://") {
                urls.push(trim_url(s));
            } else if key.is_some_and(|k| PATH_KEYS.contains(&k))
                && !s.is_empty()
                && s.len() <= 300
                && !s.contains('\n')
            {
                paths.push(s.to_string());
            }
        }
        Value::Array(items) => {
            for i in items {
                collect_arg_strings(i, key, paths, urls);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if !k.starts_with('_') {
                    collect_arg_strings(v, Some(k.as_str()), paths, urls);
                }
            }
        }
        _ => {}
    }
}

fn push_unique(out: &mut Vec<String>, item: String, cap: usize) {
    if out.len() < cap && !out.iter().any(|o| o.eq_ignore_ascii_case(&item)) {
        out.push(item);
    }
}

/// Exact paths and URLs the exchange names: from tool-call arguments, and
/// from what the user and the assistant wrote. Exact by construction.
pub fn identifiers(rows: &[Value]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut urls = Vec::new();
    for (_, args, _) in tool_calls(rows) {
        collect_arg_strings(&args, None, &mut paths, &mut urls);
    }
    for m in rows
        .iter()
        .filter(|m| matches!(role(m), "user" | "assistant"))
    {
        let t = text_of(m);
        urls.extend(URL_RE.find_iter(&t).map(|u| trim_url(u.as_str())));
        // A path that is part of a URL is not one ("s://host/x.html", where
        // the scheme's last letter looks like a drive): only a match that
        // starts a word counts.
        paths.extend(
            PATH_RE
                .find_iter(&t)
                .filter(|p| {
                    !t[..p.start()]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_alphanumeric() || c == '/' || c == ':')
                })
                .map(|p| p.as_str().to_string())
                .filter(|p| !p.starts_with("//")),
        );
    }
    let mut out = Vec::new();
    for p in paths {
        push_unique(&mut out, p, IDENTIFIERS_PER_EXCHANGE);
    }
    let mut url_out = Vec::new();
    for u in urls {
        push_unique(&mut url_out, u, IDENTIFIERS_PER_EXCHANGE);
    }
    out.extend(url_out);
    out
}

fn is_file_write(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    !n.contains("scratchpad")
        && !n.contains("cache")
        && ["write", "append", "replace", "save", "create", "export"]
            .iter()
            .any(|w| n.contains(w))
}

/// Files the exchange wrote, by the tool calls that did not fail.
pub fn files_written(rows: &[Value]) -> Vec<String> {
    let failed: std::collections::HashSet<&str> = rows
        .iter()
        .filter(|m| role(m) == "tool")
        .filter(|m| {
            let t = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
            t.starts_with("[Tool '")
                || (t.starts_with("Tool ") && t.contains(" call failed:"))
                || t.contains(" denied")
                || t.contains("\"ok\":false")
                || t.contains("\"ok\": false")
                || t.contains("\"status\":\"error\"")
                || t.contains("\"status\": \"error\"")
        })
        .filter_map(|m| m.get("tool_call_id").and_then(|v| v.as_str()))
        .collect();
    let mut out = Vec::new();
    for (name, args, id) in tool_calls(rows) {
        if !is_file_write(&name) || failed.contains(id.as_str()) {
            continue;
        }
        let path = [
            "path",
            "file_path",
            "output_path",
            "dest",
            "destination",
            "filename",
        ]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()));
        if let Some(p) = path.filter(|p| !p.trim().is_empty()) {
            push_unique(&mut out, p.trim().to_string(), FILES_WRITTEN_MAX);
        }
    }
    out
}

/// A deliverable's text, verbatim (preserving Markdown line breaks and
/// headings): the reply's head, and its tail when it is long.
pub fn deliverable_excerpt(rows: &[Value]) -> Option<String> {
    let reply = final_reply(rows)?;
    let word_count = reply.split_whitespace().count();
    if word_count < 60 {
        return None;
    }
    let text = if reply.chars().count() > EXCERPT_MAX {
        let head_budget = (EXCERPT_MAX * 4) / 5;
        let tail_budget = EXCERPT_MAX.saturating_sub(head_budget + 8);
        let head_end = reply
            .char_indices()
            .nth(head_budget)
            .map(|(i, _)| i)
            .unwrap_or(reply.len());
        let tail_start = reply
            .char_indices()
            .rev()
            .nth(tail_budget)
            .map(|(i, _)| i)
            .unwrap_or(0);
        format!("{}\n\u{2026}\n{}", reply[..head_end].trim_end(), reply[tail_start..].trim_start())
    } else {
        reply.trim().to_string()
    };
    Some(cut(&text, EXCERPT_MAX))
}

// ---------------------------------------------------------------------------
// Folding notes into memory

/// One exchange ready to fold: its turn number, note and rows.
pub struct Folded<'a> {
    pub turn: i64,
    pub note: Note,
    pub rows: &'a [Value],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    /// `decision` or `fact`.
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub about: String,
    #[serde(default)]
    pub quote: String,
    /// The turn it came from.
    pub first: i64,
    /// The turn it was last relevant (stated again, or reworded).
    pub last: i64,
}

/// Words too common to tell two items apart.
const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "use", "using", "uses", "that", "this", "from", "into", "should",
    "will", "are", "was", "not", "all", "any", "its", "our", "their", "user", "wants", "prefers",
];

fn words(s: &str) -> std::collections::HashSet<String> {
    norm(s)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2 && !STOPWORDS.contains(w))
        .map(str::to_string)
        .collect()
}

/// Shared words over all words (Jaccard), stopwords aside.
fn overlap(a: &str, b: &str) -> f64 {
    let (a, b) = (words(a), words(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(&b).count() as f64;
    inter / (a.union(&b).count() as f64)
}

fn ledger(slots: &Map<String, Value>) -> Vec<LedgerEntry> {
    slots
        .get("ledger")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

/// Whether two items' `about` name the same thing.
/// Whether two topics name the same thing. A topic may list several
/// ("spelling, word limit"); two match when a part of one equals a part of
/// the other (exact equality avoids generic single words like "formatting"
/// wiping out unrelated "output formatting" entries).
fn same_topic(a: &str, b: &str) -> bool {
    let parts = |t: &str| -> Vec<std::collections::HashSet<String>> {
        t.split([',', ';', '/', '&'])
            .flat_map(|p| p.split(" and "))
            .map(words)
            .filter(|w| !w.is_empty())
            .collect()
    };
    let (a, b) = (parts(a), parts(b));
    a.iter().any(|x| b.iter().any(|y| x == y))
}

/// Add an item. The same item said again (most of its words), or a newer one
/// about the same thing (a changed choice), replaces the older wording and
/// counts as relevant now.
fn ledger_add(entries: &mut Vec<LedgerEntry>, kind: &str, item: &Quoted, turn: i64) {
    // Every entry it repeats or replaces goes, not just the first: an older
    // choice said twice must not survive its change.
    let mut first = turn;
    let mut about = item.about.clone();
    let mut at: Option<usize> = None;
    let mut index = 0;
    entries.retain(|e| {
        let same = e.kind == kind
            && (overlap(&e.text, &item.text) >= SAME_ITEM_OVERLAP
                || same_topic(&e.about, &item.about));
        if same {
            first = first.min(e.first);
            if about.is_empty() {
                about = e.about.clone();
            }
            at.get_or_insert(index);
        } else {
            index += 1;
        }
        !same
    });
    // In the place of the first entry it replaces.
    entries.insert(
        at.unwrap_or(entries.len()),
        LedgerEntry {
            kind: kind.to_string(),
            text: item.text.clone(),
            about,
            quote: item.quote.clone(),
            first,
            last: turn,
        },
    );
}

/// Keep each kind within its budget, by how recently each item was relevant,
/// in the order the items first appeared.
fn ledger_cap(entries: Vec<LedgerEntry>) -> Vec<LedgerEntry> {
    let mut keep = Vec::new();
    for (kind, cap) in [("decision", LEDGER_DECISIONS), ("fact", LEDGER_FACTS)] {
        let mut of_kind: Vec<LedgerEntry> =
            entries.iter().filter(|e| e.kind == kind).cloned().collect();
        of_kind.sort_by(|a, b| b.last.cmp(&a.last).then(b.first.cmp(&a.first)));
        of_kind.truncate(cap);
        keep.extend(of_kind);
    }
    keep.sort_by(|a, b| a.first.cmp(&b.first).then(a.kind.cmp(&b.kind)));
    keep
}

fn timeline(slots: &Map<String, Value>) -> Vec<String> {
    slots
        .get("timeline")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

static RANGE_RE: once_cell::sync::Lazy<Regex> =
    once_cell::sync::Lazy::new(|| Regex::new(r"^T(\d+)(?:\u{2013}(\d+))?: (.*)$").unwrap());

/// Merge the oldest lines into ranges until the timeline fits.
fn compress_timeline(mut lines: Vec<String>) -> Vec<String> {
    while lines.len() > TIMELINE_MAX {
        let take = TIMELINE_MERGE.min(lines.len());
        let old: Vec<String> = lines.drain(..take).collect();
        let parse = |l: &str| -> Option<(i64, i64, String)> {
            let c = RANGE_RE.captures(l)?;
            let a: i64 = c.get(1)?.as_str().parse().ok()?;
            let b: i64 = c.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(a);
            let asked = c
                .get(3)?
                .as_str()
                .split(" \u{2192} ")
                .next()
                .unwrap_or("")
                .to_string();
            Some((a, b, asked))
        };
        let parsed: Vec<(i64, i64, String)> = old.iter().filter_map(|l| parse(l)).collect();
        let merged = match (parsed.first(), parsed.last()) {
            (Some(f), Some(l)) => format!(
                "T{}\u{2013}{}: {} \u{2026} {}",
                f.0,
                l.1,
                cut(f.2.split(" \u{2026} ").next().unwrap_or(&f.2), 90),
                cut(l.2.rsplit(" \u{2026} ").next().unwrap_or(&l.2), 90)
            ),
            _ => cut(&old.join(" / "), 200),
        };
        lines.insert(0, merged);
    }
    lines
}

fn files_list(slots: &Map<String, Value>) -> Vec<(String, i64)> {
    slots
        .get("files_written")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| {
                    Some((
                        v.get("path")?.as_str()?.to_string(),
                        v.get("turn")?.as_i64()?,
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn list_strings(slots: &Map<String, Value>, outer: &str, inner: &str) -> Vec<String> {
    slots
        .get(outer)
        .and_then(|v| v.get(inner))
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Fold exchanges, oldest first, into memory: a timeline line each, their
/// decisions and facts into the ledger, the identifiers, files and
/// deliverables code took from them.
pub fn fold(slots: Value, folded: &[Folded<'_>]) -> Value {
    let mut out = match slots {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let mut lines = timeline(&out);
    let mut entries = ledger(&out);
    let mut files = files_list(&out);
    let mut idents = list_strings(&out, "exact_identifiers", "files_and_paths");
    let mut artifacts = out
        .get("active_artifacts")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    for f in folded {
        lines.push(format!(
            "T{}: {} \u{2192} {}",
            f.turn,
            cut(&f.note.asked, 140),
            cut(&f.note.outcome, 160)
        ));
        for d in &f.note.decisions {
            ledger_add(&mut entries, "decision", d, f.turn);
        }
        for u in &f.note.user_facts {
            ledger_add(&mut entries, "fact", u, f.turn);
        }
        for id in identifiers(f.rows) {
            idents.retain(|i| !i.eq_ignore_ascii_case(&id));
            idents.push(id);
        }
        for p in files_written(f.rows) {
            files.retain(|(q, _)| !q.eq_ignore_ascii_case(&p));
            files.push((p, f.turn));
        }
        if !f.note.deliverable.is_empty() {
            if let Some(excerpt) = deliverable_excerpt(f.rows) {
                artifacts.shift_remove(&f.note.deliverable);
                artifacts.insert(f.note.deliverable.clone(), json!(excerpt));
            }
        }
    }

    let skip = files.len().saturating_sub(FILES_WRITTEN_MAX);
    let files: Vec<Value> = files
        .into_iter()
        .skip(skip)
        .map(|(p, t)| json!({"path": p, "turn": t}))
        .collect();
    out.insert("timeline".into(), json!(compress_timeline(lines)));
    out.insert("ledger".into(), json!(ledger_cap(entries)));
    out.insert("files_written".into(), json!(files));
    out.insert("active_artifacts".into(), Value::Object(artifacts));
    let ident_obj = out
        .entry("exact_identifiers".to_string())
        .or_insert_with(|| json!({}));
    if !ident_obj.is_object() {
        *ident_obj = json!({});
    }
    ident_obj["files_and_paths"] = json!(idents);
    Value::Object(out)
}

/// The task state, from the plan while one is open, else from the last
/// folded exchange: always the newest, never a summarizer's guess.
pub fn set_task_state(
    slots: &mut Value,
    plan: Option<&crate::plan::Plan>,
    last: Option<&Folded<'_>>,
) {
    let state = match plan.filter(|p| p.is_open()).and_then(|p| p.task_state()) {
        Some(s) => s,
        None => match last {
            Some(f) => {
                let mut s = format!(
                    "Last request (T{}): {} Outcome: {}",
                    f.turn,
                    end_dot(&f.note.asked),
                    end_dot(&f.note.outcome)
                );
                if !f.note.open.is_empty() {
                    s.push_str(&format!(" Still open: {}", end_dot(&f.note.open)));
                }
                s
            }
            None => return,
        },
    };
    if let Some(obj) = slots.as_object_mut() {
        obj.insert("current_task_state".into(), json!(state));
    }
}

fn end_dot(s: &str) -> String {
    let t = s.trim();
    if t.ends_with(['.', '!', '?', '\u{2026}']) {
        t.to_string()
    } else {
        format!("{t}.")
    }
}

/// The memory block's sections for the ledger, files and timeline, in the
/// order `compaction::render_memory_block` places them.
pub fn render_ledger(slots: &Value, kind: &str) -> Vec<String> {
    slots
        .as_object()
        .map(ledger)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.kind == kind)
        .map(|e| e.text)
        .collect()
}

pub fn render_files(slots: &Value) -> Vec<String> {
    slots
        .as_object()
        .map(files_list)
        .unwrap_or_default()
        .into_iter()
        .map(|(p, t)| format!("{p} (T{t})"))
        .collect()
}

pub fn render_timeline(slots: &Value) -> Vec<String> {
    slots.as_object().map(timeline).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Storage

/// The stored notes for these exchanges, by their first rowid, with the last
/// rowid each covered.
pub async fn load_notes(
    pool: &SqlitePool,
    session_id: &str,
    starts: &[i64],
) -> HashMap<i64, (i64, Note)> {
    let mut out = HashMap::new();
    if starts.is_empty() {
        return out;
    }
    let lo = *starts.iter().min().unwrap_or(&0);
    let hi = *starts.iter().max().unwrap_or(&0);
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT user_rowid, end_rowid, note FROM exchange_notes \
         WHERE session_id = ? AND user_rowid BETWEEN ? AND ?",
    )
    .bind(session_id)
    .bind(lo)
    .bind(hi)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for (start, end, note) in rows {
        if let Ok(n) = serde_json::from_str::<Note>(&note) {
            out.insert(start, (end, n));
        }
    }
    out
}

pub async fn save_note(pool: &SqlitePool, session_id: &str, start: i64, end: i64, note: &Note) {
    let Ok(json) = serde_json::to_string(note) else {
        return;
    };
    let r = sqlx::query(
        "INSERT INTO exchange_notes (session_id, user_rowid, end_rowid, note, source) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(session_id, user_rowid) DO UPDATE SET \
         end_rowid = excluded.end_rowid, note = excluded.note, source = excluded.source, \
         created_at = CURRENT_TIMESTAMP",
    )
    .bind(session_id)
    .bind(start)
    .bind(end)
    .bind(json)
    .bind(&note.source)
    .execute(pool)
    .await;
    if let Err(e) = r {
        tracing::warn!("could not save an exchange note for {session_id}: {e}");
    }
}

/// Each user message's turn number (1 for the first), by rowid.
pub async fn turn_numbers(pool: &SqlitePool, session_id: &str) -> Vec<i64> {
    sqlx::query_scalar::<_, i64>(
        "SELECT rowid FROM messages WHERE session_id = ? AND role = 'user' ORDER BY rowid",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

/// The turn an exchange belongs to: that of the latest user message at or
/// before its first row.
pub fn turn_of(user_rowids: &[i64], first_rowid: i64) -> i64 {
    user_rowids.partition_point(|r| *r <= first_rowid) as i64
}

fn rowid(m: &Value) -> Option<i64> {
    m.get("rowid").and_then(|v| v.as_i64())
}

// ---------------------------------------------------------------------------
// Writing notes

fn note_from_batch(reply: &Value, i: usize) -> Option<&Value> {
    reply
        .get("notes")
        .and_then(|n| n.as_array())
        .and_then(|a| a.get(i))
}

/// The note for every exchange that is not skipped: stored, or written now.
///
/// With the local model as the summarizer, missing notes are written one
/// exchange at a time (up to [`MAX_LOCAL_NOTES_PER_PASS`]); the rest, and
/// any that failed, go to the chat's provider several at a time. With a
/// provider summarizer they all go several at a time. A note no model wrote
/// is built by code. `Err` only when a call yielded to a chat: the pass
/// stops there and the next one carries on.
#[allow(clippy::too_many_arguments)]
pub async fn ensure_notes(
    pool: &SqlitePool,
    session_id: &str,
    summarizer: &SummarizerChain,
    choice: &SummarizerModel,
    provider_id: Option<&str>,
    provider_model: Option<String>,
    exchanges: &[&[Value]],
    skip: &[bool],
    preemptible: bool,
) -> Result<Vec<Option<Note>>, String> {
    let starts: Vec<Option<i64>> = exchanges
        .iter()
        .map(|e| e.first().and_then(rowid))
        .collect();
    let ends: Vec<Option<i64>> = exchanges.iter().map(|e| e.last().and_then(rowid)).collect();
    let stored = load_notes(
        pool,
        session_id,
        &starts.iter().flatten().copied().collect::<Vec<_>>(),
    )
    .await;
    let mut notes: Vec<Option<Note>> = vec![None; exchanges.len()];
    let mut missing: Vec<usize> = Vec::new();
    for i in 0..exchanges.len() {
        if skip.get(i).copied().unwrap_or(false) {
            continue;
        }
        match starts[i].and_then(|s| stored.get(&s)) {
            // Written before the exchange was finished (a turn paused for
            // an approval): written again.
            Some((end, note)) if Some(*end) >= ends[i] => notes[i] = Some(note.clone()),
            _ => missing.push(i),
        }
    }

    let local_first =
        matches!(choice, SummarizerModel::Local) && summarizer.local_window().is_some();
    let mut for_batch: Vec<usize> = Vec::new();
    if local_first {
        let local_max = if summarizer.user_present() == Some(true) {
            LOCAL_NOTES_USER_PRESENT
        } else {
            MAX_LOCAL_NOTES_PER_PASS
        };
        for (n, &i) in missing.iter().enumerate() {
            if n >= local_max {
                for_batch.push(i);
                continue;
            }
            match summarizer
                .local_only(&note_prompt(exchanges[i]), &NOTE_SCHEMA)
                .await
            {
                Some(raw) => {
                    let note = ground_note(&raw, exchanges[i]);
                    if let (Some(s), Some(e)) = (starts[i], ends[i]) {
                        save_note(pool, session_id, s, e, &note).await;
                    }
                    notes[i] = Some(note);
                }
                None => for_batch.push(i),
            }
        }
    } else {
        for_batch = missing.clone();
    }

    for group in for_batch.chunks(BATCH_MAX) {
        let rows: Vec<&[Value]> = group.iter().map(|&i| exchanges[i]).collect();
        let prompt = batch_prompt(&rows);
        let schema = batch_schema(group.len());
        let reply = if local_first {
            match provider_id {
                Some(pid) => {
                    summarizer
                        .provider_only(pid, provider_model.clone(), prompt, &schema, preemptible)
                        .await
                }
                None => Err("no provider for the notes".into()),
            }
        } else {
            summarizer
                .structured_chat_summarize(
                    choice,
                    provider_id,
                    provider_model.clone(),
                    prompt,
                    &schema,
                    preemptible,
                )
                .await
        };
        match reply {
            Ok(reply) => {
                for (k, &i) in group.iter().enumerate() {
                    if let Some(raw) = note_from_batch(&reply, k) {
                        let note = ground_note(raw, exchanges[i]);
                        if let (Some(s), Some(e)) = (starts[i], ends[i]) {
                            save_note(pool, session_id, s, e, &note).await;
                        }
                        notes[i] = Some(note);
                    }
                }
            }
            Err(e) if e.contains("yielded its slot") => {
                // Notes already produced by `local_only` or earlier chunks were
                // saved immediately as they completed.
                return Err(e);
            }
            Err(e) => tracing::warn!(
                "compaction: notes call failed for {session_id}: {e}; code writes them"
            ),
        }
    }

    for &i in &missing {
        if notes[i].is_none() {
            let note = fallback_note(exchanges[i]);
            if let (Some(s), Some(e)) = (starts[i], ends[i]) {
                save_note(pool, session_id, s, e, &note).await;
            }
            notes[i] = Some(note);
        }
    }
    Ok(notes)
}

/// Whether `session_id`'s notes are the local model's to write between turns.
/// Provider summarizers write theirs at compaction instead.
async fn writes_locally(pool: &SqlitePool, session_id: &str, summarizer: &SummarizerChain) -> bool {
    summarizer.local_window().is_some()
        && matches!(
            crate::agent::summarizer_model::for_session(pool, session_id).await,
            SummarizerModel::Local
        )
}

/// Chats with a pass waiting in [`write_when_away`].
static WAITING: once_cell::sync::Lazy<std::sync::Mutex<std::collections::HashSet<String>>> =
    once_cell::sync::Lazy::new(Default::default);

/// Takes a chat off [`WAITING`], also when the waiting task is aborted.
struct Waiting(String);

impl Waiting {
    /// `None` when a pass is already waiting for this chat.
    fn enter(session_id: &str) -> Option<Self> {
        let mut set = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        set.insert(session_id.to_string())
            .then(|| Self(session_id.to_string()))
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        WAITING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// After a turn: wait until the user has left the machine, then write the
/// notes for the newest exchanges that have none ([`PENDING_NOTES`]). Returns
/// how many were written. The local model runs on the GPU that draws the screen,
/// and writing notes while the user read the reply made the whole machine
/// stutter. A pass the user interrupts by coming back waits again. One pass
/// waits per chat, and it reads the chat when it starts, so later turns are
/// covered. Notes not written by the time the chat is compacted are written
/// then (`ensure_notes`).
pub async fn write_when_away(
    pool: &SqlitePool,
    session_id: &str,
    summarizer: &SummarizerChain,
) -> usize {
    if !writes_locally(pool, session_id, summarizer).await {
        return 0;
    }
    let Some(_waiting) = Waiting::enter(session_id) else {
        return 0;
    };
    let mut written = 0;
    loop {
        while summarizer.user_present() == Some(true) {
            tokio::time::sleep(AWAY_POLL).await;
        }
        let (n, interrupted) = write_newest(pool, session_id, summarizer).await;
        written += n;
        if !interrupted {
            return written;
        }
    }
}

/// One pass of [`write_when_away`]: how many notes were written, and whether
/// it stopped because the user came back.
async fn write_newest(
    pool: &SqlitePool,
    session_id: &str,
    summarizer: &SummarizerChain,
) -> (usize, bool) {
    let Ok(Some(session)) = crate::storage::sessions::get_session(pool, session_id).await else {
        return (0, false);
    };
    let Ok(rows) = crate::storage::messages::get_messages_after_rowid(
        pool,
        session_id,
        session.compacted_through_rowid,
    )
    .await
    else {
        return (0, false);
    };
    let mut values = crate::agent::compaction::rows_to_values(&rows);
    if let Some(tag) = crate::agent::user_text::tag_of(session.metadata.as_deref()) {
        crate::agent::user_text::keep_own_words(&mut values, &tag);
    }
    let exchanges = crate::agent::compaction::group_into_exchanges(&values);
    let starts: Vec<i64> = exchanges
        .iter()
        .filter_map(|e| e.first().and_then(rowid))
        .collect();
    let stored = load_notes(pool, session_id, &starts).await;
    let mut written = 0;
    for ex in exchanges.iter().rev().take(PENDING_NOTES) {
        let (Some(start), Some(end)) = (ex.first().and_then(rowid), ex.last().and_then(rowid))
        else {
            continue;
        };
        if role(&ex[0]) != "user" || stored.get(&start).is_some_and(|(e, _)| *e >= end) {
            continue;
        }
        match summarizer
            .local_only_yielding(&note_prompt(ex), &NOTE_SCHEMA)
            .await
        {
            Ok(Some(raw)) => {
                save_note(pool, session_id, start, end, &ground_note(&raw, ex)).await;
                written += 1;
            }
            Ok(None) => break,
            Err(_) => return (written, true),
        }
    }
    (written, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(user: &str, calls: Value, tool_result: &str, reply: &str) -> Vec<Value> {
        let mut rows = vec![json!({"rowid": 10, "role": "user", "content": user})];
        if !calls.is_null() {
            rows.push(
                json!({"rowid": 11, "role": "assistant", "content": "", "tool_calls": calls}),
            );
            rows.push(
                json!({"rowid": 12, "role": "tool", "tool_call_id": "c1", "content": tool_result}),
            );
        }
        rows.push(json!({"rowid": 13, "role": "assistant", "content": reply}));
        rows
    }

    fn write_call(path: &str) -> Value {
        json!([{"id": "c1", "type": "function", "function": {
            "name": "lean_file_write",
            "arguments": json!({"path": path, "content": "x"}).to_string()
        }}])
    }

    #[test]
    fn a_decision_stays_only_with_its_quote() {
        let rows = ex(
            "Let's keep it under 800 words and use British spelling throughout, please.",
            Value::Null,
            "",
            "Understood. I'll keep the essay under 800 words in British spelling.",
        );
        let raw = json!({
            "asked": "Set the essay's length and spelling.",
            "outcome": "The assistant agreed.",
            "decisions": [
                {"decision": "Under 800 words", "about": "length", "quote": "keep it under 800 words"},
                {"decision": "Use APA citations", "about": "citations", "quote": "use APA citations"},
                {"decision": "British spelling", "about": "spelling", "quote": "\u{201c}use British spelling \u{2026} please\u{201d}"},
                {"decision": "Too short", "about": "", "quote": "ok"}
            ],
            "user_facts": [],
            "deliverable": "",
            "open": "We need to produce JSON matching the schema"
        });
        let note = ground_note(&raw, &rows);
        let kept: Vec<&str> = note.decisions.iter().map(|d| d.text.as_str()).collect();
        assert_eq!(kept, ["Under 800 words", "British spelling"]);
        assert!(note.open.is_empty(), "leaked reasoning is dropped");
        assert_eq!(note.source, "model");
    }

    #[test]
    fn a_missing_field_is_filled_by_code() {
        let rows = ex(
            "Summarize the report. Then list the risks.",
            Value::Null,
            "",
            "The report finds three risks. First, cost.",
        );
        let note = ground_note(
            &json!({"asked": "", "outcome": "Let me think about this"}),
            &rows,
        );
        assert_eq!(note.asked, "Summarize the report.");
        assert_eq!(note.outcome, "The report finds three risks.");
        let fb = fallback_note(&ex("", write_call("C:/a/b.md"), "ok", ""));
        assert_eq!(fb.asked, "(an attachment)");
        assert_eq!(fb.outcome, "Worked with lean_file_write.");
    }

    #[test]
    fn code_takes_identifiers_and_files() {
        let rows = ex(
            "Read https://example.org/paper.pdf and save notes to C:\\work\\notes.md.",
            write_call("C:/work/notes.md"),
            "{\"ok\":true}",
            "Saved. See also https://example.org/data.csv.",
        );
        let ids = identifiers(&rows);
        assert!(ids.contains(&"C:/work/notes.md".to_string()), "{ids:?}");
        assert!(
            ids.contains(&"https://example.org/paper.pdf".to_string()),
            "{ids:?}"
        );
        assert!(
            ids.contains(&"https://example.org/data.csv".to_string()),
            "{ids:?}"
        );
        assert_eq!(files_written(&rows), ["C:/work/notes.md"]);
        let failed = ex(
            "save",
            write_call("C:/x.md"),
            "[Tool 'lean_file_write' error: denied]",
            "Could not.",
        );
        assert!(
            files_written(&failed).is_empty(),
            "a failed write wrote nothing"
        );
    }

    #[test]
    fn the_ledger_keeps_the_newest_wording_and_what_stays_relevant() {
        let q = |t: &str| Quoted {
            text: t.into(),
            about: String::new(),
            quote: "q".into(),
        };
        let mut e = Vec::new();
        ledger_add(
            &mut e,
            "decision",
            &q("Use Postgres 16 for the database"),
            1,
        );
        ledger_add(
            &mut e,
            "decision",
            &q("Use Postgres 16 for the main database"),
            7,
        );
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].text, "Use Postgres 16 for the main database");
        assert_eq!((e[0].first, e[0].last), (1, 7));
        let others = [
            "Write in British spelling",
            "Cite sources in APA style",
            "Keep each chapter under 3000 words",
            "Deploy on Fridays only",
            "Name branches after tickets",
            "Store secrets in the vault",
            "Run tests before each commit",
            "Target Python 3.12",
            "Log errors to Sentry",
            "Translate the abstract into French",
            "Charts get alt text",
        ];
        for (t, text) in (2..).zip(others) {
            ledger_add(&mut e, "decision", &q(text), t);
        }
        assert_eq!(e.len(), 12, "no false merges: {e:?}");
        let kept = ledger_cap(e);
        assert_eq!(kept.len(), LEDGER_DECISIONS);
        assert!(
            kept.iter().any(|k| k.text.contains("Postgres")),
            "relevant at T7, so kept"
        );
        assert!(
            !kept.iter().any(|k| k.text.contains("British")),
            "the stalest goes"
        );
        assert!(
            !kept.iter().any(|k| k.text.contains("APA")),
            "the stalest goes"
        );
        // A changed choice about the same thing replaces the old one.
        let mut f = Vec::new();
        ledger_add(&mut f, "decision", &q("Spelling: British English"), 1);
        ledger_add(&mut f, "decision", &q("Spelling: American English"), 4);
        assert_eq!(
            f.len(),
            2,
            "different key words stay apart: overlap is 2 of 4"
        );
        // Unless they say they are about the same thing.
        let on = |t: &str, a: &str| Quoted {
            text: t.into(),
            about: a.into(),
            quote: "q".into(),
        };
        let mut g = Vec::new();
        ledger_add(
            &mut g,
            "decision",
            &on("Write in British English", "spelling"),
            1,
        );
        ledger_add(
            &mut g,
            "decision",
            &on("Keep it under 800 words", "length"),
            2,
        );
        ledger_add(
            &mut g,
            "decision",
            &on("Switch to American English", "Spelling"),
            5,
        );
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].text, "Switch to American English");
        assert_eq!((g[0].first, g[0].last), (1, 5));
    }

    #[test]
    fn the_timeline_merges_its_oldest_lines_into_ranges() {
        let lines: Vec<String> = (1..=30)
            .map(|t| format!("T{t}: ask {t} \u{2192} did {t}"))
            .collect();
        let out = compress_timeline(lines);
        assert!(out.len() <= TIMELINE_MAX);
        assert!(out[0].starts_with("T1\u{2013}"), "{out:?}");
        assert!(out.last().unwrap().starts_with("T30: "));
        let again = compress_timeline(
            out.clone()
                .into_iter()
                .chain((31..=40).map(|t| format!("T{t}: a \u{2192} b")))
                .collect(),
        );
        assert!(
            again[0].starts_with("T1\u{2013}"),
            "ranges merge again: {again:?}"
        );
    }

    #[test]
    fn folding_builds_every_section_and_the_task_state_is_the_newest() {
        let a = ex(
            "Draft an outline for the grant, keep it to five sections please.",
            Value::Null,
            "",
            &"Outline: 1. Aims 2. Background 3. Methods 4. Impact 5. Budget. ".repeat(8),
        );
        let b = ex(
            "Save it to C:/grant/outline.md",
            write_call("C:/grant/outline.md"),
            "ok",
            "Saved to C:/grant/outline.md.",
        );
        let na = Note {
            asked: "Draft a grant outline.".into(),
            outcome: "A five-section outline.".into(),
            decisions: vec![Quoted {
                text: "Five sections".into(),
                about: "length".into(),
                quote: "keep it to five sections".into(),
            }],
            deliverable: "Grant outline".into(),
            ..Default::default()
        };
        let nb = Note {
            asked: "Save the outline.".into(),
            outcome: "Saved.".into(),
            open: "Write the aims".into(),
            ..Default::default()
        };
        let folded = [
            Folded {
                turn: 1,
                note: na,
                rows: &a,
            },
            Folded {
                turn: 2,
                note: nb,
                rows: &b,
            },
        ];
        let mut slots = fold(json!({}), &folded);
        set_task_state(&mut slots, None, folded.last());
        assert_eq!(render_timeline(&slots).len(), 2);
        assert_eq!(render_ledger(&slots, "decision"), ["Five sections"]);
        assert_eq!(render_files(&slots), ["C:/grant/outline.md (T2)"]);
        assert!(slots["active_artifacts"]["Grant outline"]
            .as_str()
            .unwrap()
            .starts_with("Outline: 1. Aims"));
        assert_eq!(
            slots["current_task_state"],
            "Last request (T2): Save the outline. Outcome: Saved. Still open: Write the aims."
        );
        let plan = crate::plan::Plan {
            steps: vec![crate::plan::Step {
                text: "Write the aims".into(),
                done: false,
                finding: None,
            }],
            ..Default::default()
        };
        set_task_state(&mut slots, Some(&plan), folded.last());
        assert!(slots["current_task_state"]
            .as_str()
            .unwrap()
            .starts_with("Following a 1-step plan"));
        let block = crate::agent::compaction::render_memory_block(Some(&slots)).unwrap();
        for section in [
            "## Decisions",
            "## Files Written",
            "## How This Chat Got Here",
            "## Current Task State",
        ] {
            assert!(block.contains(section), "{section} in {block}");
        }
        assert!(block.find("## How This Chat Got Here") < block.find("## Current Task State"));
    }

    #[test]
    fn turn_numbers_follow_user_messages() {
        let users = [5, 9, 20];
        assert_eq!(turn_of(&users, 5), 1);
        assert_eq!(
            turn_of(&users, 12),
            2,
            "a continuation belongs to its request"
        );
        assert_eq!(turn_of(&users, 20), 3);
    }

    /// A local model that answers from the exchange it is shown, and
    /// leaks its reasoning on one of them.
    struct Scripted {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl adaptive_pathway::traits::StructuredChat for Scripted {
        async fn structured_chat(
            &self,
            messages: Vec<Value>,
            _schema: &Value,
        ) -> Result<Value, String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let prompt = messages[1]["content"].as_str().unwrap_or("").to_string();
            if prompt.contains("Postgres") {
                return Ok(json!({
                    "asked": "Pick the database.", "outcome": "Postgres 16 chosen.",
                    "decisions": [{"decision": "Use Postgres 16", "about": "database", "quote": "go with Postgres 16"},
                                  {"decision": "Use Oracle", "about": "database", "quote": "Oracle is fine"}],
                    "user_facts": [{"fact": "Works at a clinic", "about": "job", "quote": "I run IT at a small clinic"}],
                    "deliverable": "", "open": ""
                }));
            }
            if prompt.contains("schema draft") {
                return Ok(
                    json!({"asked": "We need to produce JSON matching the schema", "outcome": "",
                    "decisions": [], "user_facts": [], "deliverable": "", "open": ""}),
                );
            }
            Ok(
                json!({"asked": "Write the migration.", "outcome": "Saved it.", "decisions": [],
                "user_facts": [], "deliverable": "", "open": "Run it on staging"}),
            )
        }
    }

    async fn insert(
        pool: &SqlitePool,
        role: &str,
        content: &str,
        calls: Option<&Value>,
        call_id: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, tool_calls, tool_call_id, token_count) \
             VALUES (?, 's', ?, ?, ?, ?, 1500)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(role)
        .bind(content)
        .bind(calls.map(|c| c.to_string()))
        .bind(call_id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_pass_folds_notes_into_every_section() {
        use std::sync::Arc;
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        crate::storage::apps::register_app(&pool, "kitty", "Kitty", "k1")
            .await
            .unwrap();
        crate::storage::sessions::create_session_for_app(&pool, "s", "s", "kitty")
            .await
            .unwrap();

        insert(
            &pool,
            "user",
            "I run IT at a small clinic. Let's go with Postgres 16; Oracle is out.",
            None,
            None,
        )
        .await;
        insert(&pool, "assistant", "Postgres 16 it is.", None, None).await;
        insert(
            &pool,
            "user",
            "Here is the schema draft. Write the migration to C:/clinic/001.sql",
            None,
            None,
        )
        .await;
        insert(
            &pool,
            "assistant",
            "",
            Some(&write_call("C:/clinic/001.sql")),
            None,
        )
        .await;
        insert(&pool, "tool", "{\"ok\":true}", None, Some("c1")).await;
        insert(
            &pool,
            "assistant",
            "Saved the migration to C:/clinic/001.sql.",
            None,
            None,
        )
        .await;
        for i in 0..4 {
            insert(&pool, "user", &format!("Next small change {i}"), None, None).await;
            insert(
                &pool,
                "assistant",
                &format!("Done with change {i}."),
                None,
                None,
            )
            .await;
        }
        // A plan in progress.
        crate::storage::sessions::update_metadata_with(&pool, "s", |_| {
            json!({"task_plan": {"steps": [{"text": "Write the migration", "done": true},
                                           {"text": "Run it on staging", "done": false}]}})
        })
        .await
        .unwrap();

        let model = Arc::new(Scripted {
            calls: Default::default(),
        });
        let chain = SummarizerChain::new(
            Some(model.clone()),
            Arc::new(crate::provider::router::ProviderRouter::default()),
            Default::default(),
        )
        .with_local_window(Some(32_768));

        // After a turn: the exchanges get their notes once the user has left
        // the machine, and the model is not called before that.
        let looks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (seen, calls) = (looks.clone(), model.clone());
        let chain = chain.with_idle_clock(move || {
            use std::sync::atomic::Ordering::SeqCst;
            Some(if seen.fetch_add(1, SeqCst) < 3 {
                assert_eq!(calls.calls.load(SeqCst), 0, "ran with the user present");
                std::time::Duration::from_secs(1)
            } else {
                std::time::Duration::from_secs(3600)
            })
        });
        assert_eq!(write_when_away(&pool, "s", &chain).await, 6);
        assert!(looks.load(std::sync::atomic::Ordering::SeqCst) > 3);
        let after_turn = model.calls.load(std::sync::atomic::Ordering::SeqCst);

        let token_cfg = crate::config::TokenManagementConfig::default();
        let result = crate::agent::compaction::run_compaction(
            &pool,
            "s",
            &chain,
            None,
            None,
            &token_cfg,
            &Default::default(),
            &Default::default(),
            8_000,
            true,
            None,
        )
        .await
        .expect("the pass folds");
        assert!(
            result.messages_compacted >= 6,
            "{}",
            result.messages_compacted
        );

        let session = crate::storage::sessions::get_session(&pool, "s")
            .await
            .unwrap()
            .unwrap();
        let slots: Value = serde_json::from_str(session.memory_slots.as_deref().unwrap()).unwrap();
        assert_eq!(
            render_ledger(&slots, "decision"),
            ["Use Postgres 16"],
            "Oracle had no real quote"
        );
        assert_eq!(render_ledger(&slots, "fact"), ["Works at a clinic"]);
        assert_eq!(render_files(&slots), ["C:/clinic/001.sql (T2)"]);
        let timeline = render_timeline(&slots);
        assert!(
            timeline[0].starts_with("T1: Pick the database."),
            "{timeline:?}"
        );
        // The leaked reasoning was replaced by the start of the message.
        assert!(
            timeline[1].starts_with("T2: Here is the schema draft."),
            "{timeline:?}"
        );
        assert!(slots["exact_identifiers"]["files_and_paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "C:/clinic/001.sql"));
        assert_eq!(
            slots["current_task_state"],
            "Following a 2-step plan; now on step 2: Run it on staging. Done: 1. Write the migration. Left: 2. Run it on staging."
        );
        // Notes written after the turn were not written again.
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM exchange_notes")
            .fetch_one(&pool)
            .await
            .unwrap();
        let total_calls = model.calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            total_calls as i64, stored,
            "one call per note, none repeated (after the turn: {after_turn})"
        );
    }

    /// An app that wraps the typed text in a larger prompt names the tag
    /// around it (`user_text_tag`); its summaries are then made from the typed
    /// text alone, and without the key from the whole message, as before.
    #[tokio::test]
    async fn a_pass_reads_only_the_users_own_words_when_the_session_names_the_tag() {
        use std::sync::Arc;

        struct Seen(std::sync::Mutex<Vec<String>>);
        #[async_trait::async_trait]
        impl adaptive_pathway::traits::StructuredChat for Seen {
            async fn structured_chat(
                &self,
                messages: Vec<Value>,
                _schema: &Value,
            ) -> Result<Value, String> {
                let prompt = messages[1]["content"].as_str().unwrap_or("").to_string();
                self.0.lock().unwrap().push(prompt);
                Err("no model".into())
            }
        }

        async fn folded(tag: Option<&str>) -> (String, String) {
            let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
            sqlx::migrate!("./migrations").run(&pool).await.unwrap();
            crate::storage::apps::register_app(&pool, "notes", "Notes", "k1")
                .await
                .unwrap();
            crate::storage::sessions::create_session_for_app(&pool, "s", "s", "notes")
                .await
                .unwrap();
            if let Some(tag) = tag {
                let tag = tag.to_string();
                crate::storage::sessions::update_metadata_with(&pool, "s", move |_| {
                    json!({ "user_text_tag": tag })
                })
                .await
                .unwrap();
            }
            for i in 0..6 {
                let prompt = format!(
                    "Follow the sourcing rules.\n<note>My name is Captain Nemo and I live in a \
                     submarine.</note>\n<user_message>\nTighten paragraph {i}. I work as a \
                     translator.\n</user_message>"
                );
                insert(&pool, "user", &prompt, None, None).await;
                insert(&pool, "assistant", "Tightened.", None, None).await;
            }
            let seen = Arc::new(Seen(Default::default()));
            let chain = SummarizerChain::new(
                Some(seen.clone()),
                Arc::new(crate::provider::router::ProviderRouter::default()),
                Default::default(),
            )
            .with_local_window(Some(32_768));
            crate::agent::compaction::run_compaction(
                &pool,
                "s",
                &chain,
                None,
                None,
                &crate::config::TokenManagementConfig::default(),
                &Default::default(),
                &Default::default(),
                8_000,
                true,
                None,
            )
            .await
            .expect("the pass folds");
            let session = crate::storage::sessions::get_session(&pool, "s")
                .await
                .unwrap()
                .unwrap();
            let asked = seen.0.lock().unwrap().join("\n");
            (session.memory_slots.unwrap(), asked)
        }

        let (slots, asked) = folded(Some("user_message")).await;
        assert!(slots.contains("Tighten paragraph 0"), "{slots}");
        assert!(slots.contains("translator"), "{slots}");
        for text in [&slots, &asked] {
            assert!(!text.contains("Nemo"), "the note is not the user: {text}");
            assert!(!text.contains("sourcing rules"), "{text}");
        }
        assert!(asked.contains("Tighten paragraph 0"), "{asked}");

        let (slots, asked) = folded(None).await;
        assert!(slots.contains("Nemo"), "unchanged without the key: {slots}");
        assert!(asked.contains("sourcing rules"), "{asked}");
    }

    #[test]
    fn one_pass_waits_per_chat() {
        let first = Waiting::enter("waits-once");
        assert!(first.is_some());
        assert!(Waiting::enter("waits-once").is_none());
        assert!(Waiting::enter("another").is_some());
        drop(first);
        assert!(Waiting::enter("waits-once").is_some());
    }

    #[test]
    fn the_schemas_hold_their_limits() {
        let s = &*NOTE_SCHEMA;
        assert_eq!(s["properties"]["decisions"]["maxItems"], 4);
        assert_eq!(batch_schema(3)["properties"]["notes"]["minItems"], 3);
        let p = note_prompt(&ex("hi", Value::Null, "", "hello"));
        assert!(p[1]["content"].as_str().unwrap().contains("USER:\nhi"));
    }
}

/// The compaction test set (`tests/fixtures/compaction/`): chats with the
/// memory a good pass should produce. The code half is checked on every run;
/// the model half needs the real runtime and model.
#[cfg(test)]
mod fixtures {
    use super::*;

    pub const FIXTURES: [&str; 3] = [
        include_str!("../../tests/fixtures/compaction/grant.json"),
        include_str!("../../tests/fixtures/compaction/migration.json"),
        include_str!("../../tests/fixtures/compaction/trip.json"),
    ];

    /// A fixture's exchanges as stored rows.
    pub fn exchanges(fixture: &Value) -> Vec<Vec<Value>> {
        let mut rowid = 0i64;
        let mut next = || {
            rowid += 1;
            rowid
        };
        let mut out = Vec::new();
        for (n, ex) in fixture["exchanges"].as_array().unwrap().iter().enumerate() {
            let mut rows = vec![json!({"rowid": next(), "role": "user", "content": ex["user"]})];
            if let Some(tools) = ex.get("tools").and_then(|t| t.as_array()) {
                let calls: Vec<Value> = tools
                    .iter()
                    .enumerate()
                    .map(|(k, t)| {
                        json!({"id": format!("c{n}-{k}"), "type": "function", "function": {
                            "name": t["name"], "arguments": t["args"].to_string()}})
                    })
                    .collect();
                rows.push(json!({"rowid": next(), "role": "assistant", "content": "", "tool_calls": calls}));
                for (k, t) in tools.iter().enumerate() {
                    rows.push(json!({"rowid": next(), "role": "tool",
                        "tool_call_id": format!("c{n}-{k}"), "content": t["result"]}));
                }
            }
            rows.push(json!({"rowid": next(), "role": "assistant", "content": ex["reply"]}));
            out.push(rows);
        }
        out
    }

    fn any_in(haystack: &[String], words: &[Value]) -> bool {
        haystack.iter().any(|h| {
            let h = h.to_lowercase();
            words
                .iter()
                .filter_map(|w| w.as_str())
                .any(|w| h.contains(&w.to_lowercase()))
        })
    }

    /// (found, expected) for each check, and the checks that failed.
    /// Only the live test reads every field: code alone cannot judge a
    /// model's decisions.
    #[derive(Debug, Default)]
    #[cfg_attr(not(feature = "litert-embed"), allow(dead_code))]
    pub struct Score {
        pub decisions: (usize, usize),
        pub superseded_gone: (usize, usize),
        pub facts: (usize, usize),
        pub identifiers: (usize, usize),
        pub files: (usize, usize),
        pub task: bool,
    }

    pub fn score(slots: &Value, expect: &Value) -> Score {
        let decisions = render_ledger(slots, "decision");
        let facts = render_ledger(slots, "fact");
        let ids: Vec<String> = slots["exact_identifiers"]["files_and_paths"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let files: Vec<String> = slots["files_written"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v["path"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let groups = |k: &str| expect[k].as_array().cloned().unwrap_or_default();
        let count = |have: &[String], k: &str| {
            let g = groups(k);
            (
                g.iter()
                    .filter(|w| any_in(have, w.as_array().unwrap()))
                    .count(),
                g.len(),
            )
        };
        let exact = |have: &[String], k: &str| {
            let g = groups(k);
            (
                g.iter()
                    .filter(|w| have.iter().any(|h| Some(h.as_str()) == w.as_str()))
                    .count(),
                g.len(),
            )
        };
        let gone = groups("superseded");
        let task = slots["current_task_state"]
            .as_str()
            .unwrap_or("")
            .to_lowercase();
        Score {
            decisions: count(&decisions, "decisions"),
            superseded_gone: (
                gone.iter()
                    .filter(|w| {
                        !decisions.iter().any(|d| {
                            d.to_lowercase()
                                .contains(&w.as_str().unwrap().to_lowercase())
                        })
                    })
                    .count(),
                gone.len(),
            ),
            facts: count(&facts, "facts"),
            identifiers: exact(&ids, "identifiers"),
            files: exact(&files, "files"),
            task: groups("task")
                .iter()
                .any(|w| task.contains(&w.as_str().unwrap().to_lowercase())),
        }
    }

    pub fn fold_all(exchanges: &[Vec<Value>], notes: Vec<Note>) -> Value {
        let folded: Vec<Folded<'_>> = exchanges
            .iter()
            .zip(notes)
            .enumerate()
            .map(|(i, (rows, note))| Folded {
                turn: i as i64 + 1,
                note,
                rows,
            })
            .collect();
        let mut slots = fold(json!({}), &folded);
        set_task_state(&mut slots, None, folded.last());
        slots
    }

    #[test]
    fn code_rules_for_what_a_model_writes() {
        assert!(is_question(
            "Shall we start with an outline of the sections?"
        ));
        let ids = identifiers(&[json!({"role": "assistant", "content":
            "See https://www.example-travel.com/guide.html and C:/trip/plan.md."})]);
        assert_eq!(
            ids,
            [
                "C:/trip/plan.md",
                "https://www.example-travel.com/guide.html"
            ]
        );
        assert!(echoes_instructions(
            "What the user asked for, in one plain sentence."
        ));
        assert!(!echoes_instructions(
            "A grant outline for urban pollinators."
        ));
        assert!(!is_question("Use British spelling."));
        for filler in [
            "None.",
            "nothing",
            "No further action is needed.",
            "The draft is complete.",
            "The user's request was to draft it; the assistant has provided it.",
        ] {
            assert!(is_filler(filler), "{filler}");
        }
        assert!(!is_filler(
            "Start the Postgres service, then rerun the migration."
        ));
        assert!(same_topic("spelling, word limit", "spelling"));
        // Exact parts only (see `same_topic`): a generic word must not
        // replace an unrelated entry that merely contains it.
        assert!(!same_topic("length limit", "length"));
        assert!(!same_topic("output formatting", "formatting"));
        assert!(same_topic("tone; length limit", "length limit"));
        assert!(!same_topic("database", "spelling"));
        assert!(!same_topic("", "spelling"));
        let facts = self_descriptions(
            "I'm a postdoc at a university ecology lab and I'm writing a grant. We are both vegetarian, and hate cars.",
        );
        let quotes: Vec<&str> = facts.iter().map(|f| f.quote.as_str()).collect();
        assert_eq!(
            quotes,
            [
                "I'm a postdoc at a university ecology lab",
                "We are both vegetarian"
            ]
        );
        // A changed choice replaces every older wording of it.
        let mut ledger = Vec::new();
        let q = |t: &str, a: &str| Quoted {
            text: t.into(),
            about: a.into(),
            quote: t.into(),
        };
        ledger_add(
            &mut ledger,
            "decision",
            &q(
                "Use British spelling, under 1500 words",
                "spelling, word limit",
            ),
            1,
        );
        ledger_add(
            &mut ledger,
            "decision",
            &q("Write in British English", "spelling"),
            2,
        );
        ledger_add(
            &mut ledger,
            "decision",
            &q("Use American spelling", "spelling"),
            4,
        );
        let texts: Vec<&str> = ledger.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, ["Use American spelling"]);
        assert_eq!((ledger[0].first, ledger[0].last), (1, 4));
    }

    /// What code alone takes from each fixture holds whatever the model
    /// does: every identifier and file, and a task state about the last
    /// request.
    #[test]
    fn the_code_half_of_every_fixture_holds() {
        for raw in FIXTURES {
            let fixture: Value = serde_json::from_str(raw).unwrap();
            let ex = exchanges(&fixture);
            let notes = ex.iter().map(|r| fallback_note(r)).collect();
            let slots = fold_all(&ex, notes);
            let s = score(&slots, &fixture["expect"]);
            let name = fixture["name"].as_str().unwrap();
            assert_eq!(s.identifiers.0, s.identifiers.1, "{name}: {s:?} {slots:#}");
            assert_eq!(s.files.0, s.files.1, "{name}: {s:?}");
            // What the user says about themselves, found by code alone.
            assert_eq!(s.facts.0, s.facts.1, "{name}: {s:?}");
            assert!(s.task, "{name}: {}", slots["current_task_state"]);
        }
    }
}

/// The model half, on the real runtime and model. Opt-in: set
/// `KITTY_LITERT_LM_EMBED_LIB` and `KITTY_TEST_LITERTLM` (an LFM3
/// `.litertlm`) and run with `--ignored --nocapture`. With
/// `KITTY_BENCH_CHATS` set to a folder of exported chats (`.chatml`), it
/// also writes notes for their first `KITTY_BENCH_MAX` (default 12)
/// exchanges and prints counts only, never their content.
#[cfg(all(test, feature = "litert-embed"))]
mod live_model {
    use super::fixtures::*;
    use super::*;
    use adaptive_pathway::traits::StructuredChat;

    fn env() -> Option<(String, String)> {
        Some((
            std::env::var("KITTY_LITERT_LM_EMBED_LIB").ok()?,
            std::env::var("KITTY_TEST_LITERTLM").ok()?,
        ))
    }

    #[derive(Default, Debug)]
    struct Tally {
        notes: usize,
        replies: usize,
        same_twice: usize,
        filled_by_code: usize,
        items_proposed: usize,
        items_kept: usize,
        secs: f64,
    }

    impl Tally {
        fn line(&self, label: &str) -> String {
            format!(
                "{label:<14} notes {:>3} | answered {:>3} | same on a rerun {:>3} | asked/outcome as code had them {:>2} | quoted items kept {}/{} | {:.1} s/note",
                self.notes,
                self.replies,
                self.same_twice,
                self.filled_by_code,
                self.items_kept,
                self.items_proposed,
                self.secs / self.notes.max(1) as f64,
            )
        }
    }

    async fn note_for(
        model: &crate::litert::LiteRtSummarizer,
        rows: &[Value],
        twice: bool,
        tally: &mut Tally,
    ) -> Note {
        let prompt = note_prompt(rows);
        let started = std::time::Instant::now();
        let first = model.structured_chat(prompt.clone(), &NOTE_SCHEMA).await;
        tally.secs += started.elapsed().as_secs_f64();
        tally.notes += 1;
        let Ok(raw) = first else {
            tally.filled_by_code += 1;
            return fallback_note(rows);
        };
        tally.replies += 1;
        if twice {
            if let Ok(again) = model.structured_chat(prompt, &NOTE_SCHEMA).await {
                if again == raw {
                    tally.same_twice += 1;
                }
            }
        }
        let proposed = ["decisions", "user_facts"]
            .iter()
            .map(|k| raw[*k].as_array().map_or(0, |a| a.len()))
            .sum::<usize>();
        let note = ground_note(&raw, rows);
        tally.items_proposed += proposed;
        tally.items_kept += note.decisions.len() + note.user_facts.len();
        let fb = fallback_note(rows);
        if note.asked == fb.asked || note.outcome == fb.outcome {
            tally.filled_by_code += 1;
        }
        note
    }

    #[tokio::test]
    #[ignore]
    async fn the_test_set_on_the_local_model() {
        let Some((lib, path)) = env() else { return };
        let model = crate::litert::LiteRtSummarizer::spawn(lib, path);
        let mut all = Tally::default();
        for raw in FIXTURES {
            let fixture: Value = serde_json::from_str(raw).unwrap();
            let name = fixture["name"].as_str().unwrap().to_string();
            let ex = exchanges(&fixture);
            let mut tally = Tally::default();
            let mut notes = Vec::new();
            for rows in &ex {
                notes.push(note_for(&model, rows, true, &mut tally).await);
            }
            eprintln!("--- {name}: notes");
            for (i, n) in notes.iter().enumerate() {
                eprintln!("T{}: {}", i + 1, serde_json::to_string(n).unwrap());
            }
            let slots = fold_all(&ex, notes);
            let s = score(&slots, &fixture["expect"]);
            eprintln!(
                "{}",
                crate::agent::compaction::render_memory_block(Some(&slots)).unwrap_or_default()
            );
            eprintln!("{}", tally.line(&name));
            eprintln!(
                "{name:<14} decisions {}/{} | superseded gone {}/{} | facts {}/{} | identifiers {}/{} | files {}/{} | task {}",
                s.decisions.0, s.decisions.1, s.superseded_gone.0, s.superseded_gone.1, s.facts.0, s.facts.1,
                s.identifiers.0, s.identifiers.1, s.files.0, s.files.1, s.task
            );
            all.notes += tally.notes;
            all.replies += tally.replies;
            all.same_twice += tally.same_twice;
            all.filled_by_code += tally.filled_by_code;
            all.items_proposed += tally.items_proposed;
            all.items_kept += tally.items_kept;
            all.secs += tally.secs;
        }
        // Repeatability is measured, not required: this runtime has no
        // working greedy sampler (docs/PLAN_AND_COMPACTION.md), and the code
        // checks are what keep a varying note sound.
        eprintln!("{}", all.line("all fixtures"));

        let Ok(dir) = std::env::var("KITTY_BENCH_CHATS") else {
            return;
        };
        let max: usize = std::env::var("KITTY_BENCH_MAX")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(12);
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "chatml"))
            .collect();
        files.sort();
        let think = regex::Regex::new(r"(?s)<think>.*?</think>").unwrap();
        let marker = regex::Regex::new(r"\[tool_call: [^\]]*\]").unwrap();
        let mut real = Tally::default();
        for (k, f) in files.iter().enumerate() {
            let text = std::fs::read_to_string(f).unwrap();
            let mut rows: Vec<Value> = Vec::new();
            for (i, seg) in text.split("<|im_start|>").skip(1).enumerate() {
                let body = seg.split("<|im_end|>").next().unwrap_or("");
                let (role, content) = body.split_once('\n').unwrap_or((body, ""));
                if !matches!(role.trim(), "user" | "assistant") {
                    continue;
                }
                let content = marker
                    .replace_all(&think.replace_all(content, ""), "")
                    .trim()
                    .to_string();
                rows.push(json!({"rowid": i as i64 + 1, "role": role.trim(), "content": content}));
            }
            let mut tally = Tally::default();
            for ex in crate::agent::compaction::group_into_exchanges(&rows)
                .iter()
                .take(max)
            {
                note_for(&model, ex, false, &mut tally).await;
            }
            // Counts only: these are real chats.
            eprintln!("{}", tally.line(&format!("chat {}", k + 1)));
            real.notes += tally.notes;
            real.replies += tally.replies;
            real.filled_by_code += tally.filled_by_code;
            real.items_proposed += tally.items_proposed;
            real.items_kept += tally.items_kept;
            real.secs += tally.secs;
        }
        eprintln!("{}", real.line("all chats"));
    }
}

//! Turn-end document harvest for the memorabilia factual-memory plugin.
//!
//! Replaces the old "ingest the latest user+assistant pair" behavior. Message
//! pairs are weak evidence — user and model are both frequently wrong — so
//! instead we ingest the *documents* a turn actually brought in:
//!   1. **Pasted text** and inlined text-file attachments — the
//!      `--- <label> ---\n<body>` blocks the client prepends to the user
//!      message (see `chatStore.ts`'s inlined-attachment prompt building).
//!   2. **Files attached by path** — the `Files provided by the user:` block;
//!      each file's text is extracted with `kitty_tools::extract`
//!      (reusing the same PDF/Word/Excel/text extractors the MCP tools use).
//!   3. **Successfully scraped pages** — harvested from this turn's persisted
//!      `lean_web_scrape` tool results (no re-scrape). A scrape that downloaded
//!      a document (pdf/docx/…) is extracted from its `cached_path`.
//!
//! Everything is scoped to the just-completed turn (this session's latest user
//! message and the rows after it) and is idempotent: memorabilia dedups by
//! document hash, so re-running a turn writes nothing new. Soft-fail
//! throughout — a bad file or envelope is logged and skipped.

use std::collections::HashSet;
use std::path::PathBuf;

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;
use sqlx::SqlitePool;

use memorabilia::engine::Engine;
use memorabilia::learn::capture::CaptureInput;
use memorabilia::learn::{AttachmentIntent, IngestInput};

/// The kitty-web scrape tool name, matched against assistant `tool_calls` to
/// find scraped pages among this turn's tool results.
const SCRAPE_TOOL: &str = "lean_web_scrape";

/// The kitty-web search tool, whose `query` arguments are the demand signal.
const SEARCH_TOOL: &str = "lean_web_search";

/// The client's inlined-attachment path-list header (see `chatStore.ts`).
const FILES_HEADER: &str = "Files provided by the user:";

/// Appended on "Regenerate" turns (kept in sync with `bigtiny::turn_text::REGENERATE_NOTE`).
const REGENERATE_NOTE: &str =
    "\n\n(Please reconsider your previous answer above and provide an improved response.)";

/// Strip inlined documents (`--- <label> ---`), dropped file path lists, and
/// regenerate boilerplate from a user message before embedding it as a memory
/// recall query. Falls back to the first 500 chars of `text` if the user sent
/// only attachments with no typed prompt.
pub(crate) fn strip_turn_attachments(text: &str) -> String {
    let mut rest = text.strip_suffix(REGENERATE_NOTE).unwrap_or(text).trim();

    // Strip leading `--- <label> --- ... --- end of <label> ---` blocks.
    while let Some(first_nl) = rest.find('\n') {
        let open_line = rest[..first_nl].trim_end();
        let Some(inner) = open_line
            .strip_prefix("--- ")
            .and_then(|s| s.strip_suffix(" ---"))
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("end of "))
        else {
            break;
        };
        let (clean_label, _) = split_pinned(inner);
        let after_open = &rest[first_nl + 1..];
        let close = format!("\n--- end of {clean_label} ---");
        if let Some(end) = after_open.find(&close) {
            rest = after_open[end + close.len()..].trim_start_matches('\n');
        } else {
            // Legacy unclosed marker block: skip to file list or last paragraph.
            let files_marker = format!("\n\n{FILES_HEADER}\n");
            let boundary = rest.find(&files_marker).or_else(|| rest.rfind("\n\n"));
            if let Some(b) = boundary {
                rest = rest[b..].trim_start_matches('\n');
            }
            break;
        }
    }

    // Strip leading `Files provided by the user:\n- ...` list.
    if let Some(after) = rest.strip_prefix(FILES_HEADER) {
        let after = after.strip_prefix('\n').unwrap_or(after);
        let mut lines = after.lines();
        let mut consumed = 0usize;
        let mut saw_item = false;
        for line in &mut lines {
            let t = line.trim();
            if t.starts_with("- ") {
                saw_item = true;
                consumed += line.len() + 1;
            } else if t.is_empty() {
                consumed += line.len() + 1;
                if saw_item {
                    break;
                }
            } else {
                break;
            }
        }
        if saw_item {
            rest = after.get(consumed..).unwrap_or("").trim();
        }
    }

    let cleaned = rest.trim();
    if !cleaned.is_empty() {
        return cleaned.to_string();
    }
    text.trim().chars().take(500).collect()
}

/// Words that say what to *do* ("read", "summarize", "give me a paragraph")
/// rather than what the message is about. Factual recall keys on the topic:
/// "summarize these documents" matched a stored fact about LLMs summarizing
/// documents, on the instruction words alone.
const REQUEST_WORDS: &[&str] = &[
    "a", "about", "again", "all", "also", "an", "and", "any", "are", "as", "at", "attached",
    "attachment", "attachments", "be", "bit", "but", "by", "can", "check", "close", "closely",
    "consider", "could", "did", "do", "doc", "docs", "document", "documents", "does", "draft",
    "each", "enough", "every", "explain", "file", "files", "first", "for", "four", "from", "full",
    "fully", "get", "give", "had", "has", "have", "help", "here", "how", "i", "i'd", "i'll", "i'm",
    "if", "in", "into", "is", "it", "it's", "its", "just", "keep", "kind", "last", "less", "let",
    "let's", "like", "list", "little", "look", "make", "many", "may", "me", "might", "more",
    "much", "must", "my", "need", "no", "not", "now", "of", "ok", "okay", "on", "one", "or",
    "our", "out", "over", "own", "page", "pages", "paragraph", "paragraphs", "please",
    "possible", "read", "really", "reread", "second", "see", "sentence", "sentences", "should",
    "show", "so", "some", "something", "sort", "summaries", "summarise", "summarize", "summary",
    "tell", "than", "thank", "thanks", "that", "the", "their", "them", "then", "there", "these",
    "they", "thing", "things", "think", "this", "those", "three", "through", "to", "too", "try",
    "two", "up", "us", "use", "using", "very", "want", "was", "way", "we", "were", "what",
    "when", "where", "which", "who", "whole", "why", "will", "with", "word", "words", "would",
    "write", "yes", "you", "your",
];

/// The topic of a user message, for factual recall: the message with its
/// request words and bare numbers removed. `None` when fewer than three
/// words of substance remain ("Please read the attached documents and
/// summarize each"), since such a message is about nothing memory could
/// hold.
pub(crate) fn topic_query(text: &str) -> Option<String> {
    let mut kept: Vec<&str> = Vec::new();
    let mut substantive = 0usize;
    for raw in text.split_whitespace() {
        let word = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '-');
        if word.is_empty() {
            continue;
        }
        let lower = word.to_lowercase();
        if REQUEST_WORDS.contains(&lower.as_str()) {
            continue;
        }
        // Bare numbers and measures ("2500", "1-paragraph") say nothing
        // about the topic; mixed tokens ("B550M", "gpt-4") do.
        let letters = word.chars().filter(|c| c.is_alphabetic()).count();
        if letters == 0 || (word.chars().any(|c| c.is_ascii_digit()) && word.contains('-') && REQUEST_WORDS.iter().any(|w| lower.ends_with(w))) {
            continue;
        }
        if letters >= 3 {
            substantive += 1;
        }
        kept.push(word);
    }
    (substantive >= 3).then(|| kept.join(" "))
}

/// Harvest and ingest this turn's documents. Called fire-and-forget from the
/// agent loop's turn-end hook, after the pause check. Without `from_web` only
/// what the user brought in counts.
pub async fn harvest_turn(engine: &Engine, pool: &SqlitePool, session_id: &str, from_web: bool) {
    let Some((user_rowid, user_content)) = latest_user_message(pool, session_id).await else {
        return;
    };
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let turn = Turn {
        session_id,
        turn_id: user_rowid,
        now: &now,
    };
    let mut ingested_any = false;

    // The demand signal: what the model searched for this turn.
    let queries = if from_web {
        search_queries(pool, session_id, user_rowid).await
    } else {
        Vec::new()
    };
    if !queries.is_empty() {
        engine.record_demand(session_id, user_rowid, &queries, &now).await;
    }

    // Source 1 — pasted text & inlined documents (already text). Parse only the
    // region before the `Files provided by the user:` list, so a paths block or
    // trailing typed text can't be swallowed into the last marker body.
    for (label, pinned, body) in parse_marker_blocks(docs_region(&user_content)) {
        let is_paste = label.starts_with("Pasted text");
        let (source_type, source_entity) = if is_paste {
            // One source per pasted document, keyed by its content. A single
            // shared `user:paste` entity folded every paste into one source,
            // so two independent pastes asserting the same fact could never
            // corroborate it (confidence combines over *distinct* sources).
            ("UserNote", paste_source_entity(&body))
        } else {
            ("Attachment", format!("inlined:{label}"))
        };
        ingest(
            engine,
            &turn,
            source_type,
            &label,
            &source_entity,
            Some(AttachmentIntent::Evidence),
            body,
            pinned,
        )
        .await;
        ingested_any = true;
    }

    // Source 2 — attached files by path; extract text via kitty-tools.
    for path in parse_file_paths(&user_content) {
        let p = PathBuf::from(&path);
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(path.as_str())
            .to_string();
        if let Some(text) = extract_file(p).await {
            ingest(
                engine,
                &turn,
                "Attachment",
                &name,
                &path,
                Some(AttachmentIntent::Evidence),
                text,
                false,
            )
            .await;
            ingested_any = true;
        }
    }

    // Source 3 — successfully scraped pages from this turn's tool results.
    let scraped = if from_web {
        scraped_items(pool, session_id, user_rowid).await
    } else {
        Vec::new()
    };
    for item in scraped {
        let content = match item.body {
            // A converted web page: strip site chrome (nav, promo cards, image
            // and link markup) so it doesn't become "evidence".
            ScrapeBody::Text(t) => {
                let cleaned = clean_scraped_page(&t);
                if cleaned.is_none() {
                    tracing::debug!("memorabilia harvest: {} had no substantive text", item.url);
                }
                cleaned
            }
            // A downloaded document (PDF, DOCX, …) is real content: untouched.
            ScrapeBody::CachedDoc(path) => extract_file(PathBuf::from(path)).await,
        };
        if let Some(content) = content {
            // Web scrapes carry no attachment intent; memorabilia tiers them by
            // domain (`source_type == "Scraped"` + `source_name == host`).
            ingest(engine, &turn, "Scraped", &item.host, &item.url, None, content, false).await;
            ingested_any = true;
        }
    }

    // Everything after the paragraph screen — chunking, embedding,
    // recurrence, extraction — is the overnight pass's job
    // (`memorabilia_host::sweep`, docs/MEMORY_OVERNIGHT.md).
    if ingested_any {
        tracing::debug!(session_id, "memorabilia: turn documents captured");
    }
}

/// Minimum non-whitespace characters of prose a cleaned page must keep to be
/// worth ingesting at all (a page that reduces to "Return to example.com" or a
/// cookie notice is skipped).
const MIN_PAGE_PROSE: usize = 200;

/// A short block that is mostly link/image markup, or that carried an image,
/// is navigation, a promo card, a banner or a caption — not content — when it
/// leaves less than this much prose. Real paragraphs clear it easily, even
/// with inline links.
const LINK_BLOCK_MAX_PROSE: usize = 120;

/// Button/link labels that carry no content ("Learn more", "See all", …),
/// matched case-insensitively as a whole line or at the end of one.
const CALLS_TO_ACTION: &[&str] = &[
    "learn more",
    "see all",
    "see more",
    "view all",
    "view more",
    "read more",
    "continue reading",
    "shop now",
    "buy now",
    "visit now",
    "find out more",
    "sign up",
    "sign in",
    "log in",
    "subscribe",
];

/// Reduce a scraped page's markdown to its substantive text before ingesting
/// it as evidence: images and link URLs removed (link labels kept), calls to
/// action dropped, and navigation/promo blocks — short, and mostly markup or
/// image-bearing — dropped. Fenced code is kept verbatim. `None` when too
/// little prose remains to be worth remembering.
fn clean_scraped_page(markdown: &str) -> Option<String> {
    static IMAGE: Lazy<Regex> = Lazy::new(|| Regex::new(r"!\[[^\]]*\]\([^)]*\)").unwrap());
    static EMPTY_LINK: Lazy<Regex> = Lazy::new(|| Regex::new(r"\[\s*\]\([^)]*\)").unwrap());

    let mut kept: Vec<String> = Vec::new();
    for block in kitty_web::scrape::split_markdown_blocks(markdown) {
        if block.trim_start().starts_with("```") {
            kept.push(block);
            continue;
        }
        let had_image = IMAGE.is_match(&block);
        // Images first: that also empties `[![](img)](url)` card wrappers,
        // which `strip_markdown_links` can't match (it needs a label).
        let no_images = IMAGE.replace_all(&block, "");
        let no_empty = EMPTY_LINK.replace_all(&no_images, "");
        let text = kitty_web::scrape::strip_markdown_links(&no_empty);
        let cleaned = text
            .lines()
            .map(strip_trailing_call_to_action)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let prose = non_whitespace_len(&cleaned);
        if prose == 0 {
            continue;
        }
        let markup_share = 1.0 - cleaned.len() as f64 / block.len().max(1) as f64;
        if prose < LINK_BLOCK_MAX_PROSE && (had_image || markup_share >= 0.5) {
            continue;
        }
        kept.push(cleaned);
    }

    let page = kept.join("\n\n");
    (non_whitespace_len(&page) >= MIN_PAGE_PROSE).then_some(page)
}

fn non_whitespace_len(s: &str) -> usize {
    s.chars().filter(|c| !c.is_whitespace()).count()
}

/// Trim `line` and drop a call to action that is the whole line or its tail
/// ("…for Modern Business. Learn more" → "…for Modern Business.").
fn strip_trailing_call_to_action(line: &str) -> String {
    let mut rest = line.trim();
    loop {
        let core = rest.trim_end_matches(|c: char| !c.is_alphanumeric());
        let lower = core.to_ascii_lowercase();
        let Some(cta) = CALLS_TO_ACTION.iter().find(|c| lower.ends_with(*c)) else {
            break;
        };
        let head = &core[..core.len() - cta.len()];
        // Only a whole trailing phrase: "Read more" yes, "Spread more" no.
        if head.chars().last().is_some_and(|c| c.is_alphanumeric()) {
            break;
        }
        rest = head.trim_end();
    }
    rest.to_string()
}

/// Ingest one document, skipping empties. Errors are swallowed by the engine
/// (soft-fail); the returned outcome is not needed here.
/// The turn being harvested.
struct Turn<'a> {
    session_id: &'a str,
    /// The user message's rowid: identifies the turn.
    turn_id: i64,
    now: &'a str,
}

/// Capture one document: the paragraph screen runs now, everything else
/// overnight.
#[allow(clippy::too_many_arguments)]
async fn ingest(
    engine: &Engine,
    turn: &Turn<'_>,
    source_type: &str,
    source_name: &str,
    source_entity: &str,
    intent: Option<AttachmentIntent>,
    content: String,
    pinned: bool,
) {
    if content.trim().is_empty() {
        return;
    }
    engine
        .capture(&CaptureInput {
            ingest: IngestInput {
                content,
                source_type: source_type.to_string(),
                source_name: source_name.to_string(),
                source_entity: source_entity.to_string(),
                captured_at: turn.now.to_string(),
                intent,
            },
            session_id: Some(turn.session_id.to_string()),
            turn_id: Some(turn.turn_id),
            pinned,
        })
        .await;
}

/// Extract a file's text on the blocking pool (PDF/Excel parsing is CPU-bound).
/// `None` on an unsupported type, empty text, or any error — all logged+skipped.
async fn extract_file(path: PathBuf) -> Option<String> {
    let path_str = path.display().to_string();
    let result = tokio::task::spawn_blocking(move || {
        kitty_tools::extract::extract_document_text(&path)
    })
    .await;
    match result {
        Ok(Ok(text)) if !text.trim().is_empty() => Some(text),
        Ok(Ok(_)) => None,
        Ok(Err(e)) => {
            tracing::debug!("memorabilia harvest: skipped {path_str}: {e}");
            None
        }
        Err(e) => {
            tracing::warn!("memorabilia harvest: extraction task failed for {path_str}: {e}");
            None
        }
    }
}

async fn latest_user_message(pool: &SqlitePool, session_id: &str) -> Option<(i64, String)> {
    sqlx::query_as::<_, (i64, String)>(
        "SELECT rowid, COALESCE(content, '') FROM messages \
         WHERE session_id = ? AND role = 'user' \
           AND NOT (COALESCE(content_format, '') = 'blocks' \
                    AND instr(substr(content, 1, 200), ?) > 0) \
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(session_id)
    // A message the turn added itself, for what its tools returned.
    .bind(crate::agent::user_text::TOOL_IMAGES)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

/// The message region before the `Files provided by the user:` list (or the
/// whole message when there is none) — where the `--- label ---` blocks live.
fn docs_region(content: &str) -> &str {
    match content.find(FILES_HEADER) {
        Some(idx) => &content[..idx],
        None => content,
    }
}

/// Token the composer appends to an attachment's open marker when the user
/// marked it "Remember this". Kept in sync with `bigtiny::turn_text::PINNED_TOKEN`
/// on the Kitty side (a different crate, so the literal is mirrored, not shared).
const PINNED_TOKEN: &str = "[remember]";

/// Strip a trailing [`PINNED_TOKEN`] from a marker label, returning the clean
/// label and whether it was pinned.
fn split_pinned(label: &str) -> (String, bool) {
    match label.strip_suffix(PINNED_TOKEN) {
        Some(clean) => (clean.trim_end().to_string(), true),
        None => (label.to_string(), false),
    }
}

/// Split leading `--- <label> ---\n<body>` blocks into `(label, pinned, body)`.
/// Each marker line starts a block whose body runs until the next marker (or
/// the end of `region`). A `[remember]` token on the open line marks the
/// attachment pinned and is stripped from the label. When no file-path list is
/// present, the final block may include the user's trailing typed text —
/// accepted: capturing the whole pasted document matters more than excluding a
/// short trailing prompt, and the PII gate + dedup still apply.
fn parse_marker_blocks(region: &str) -> Vec<(String, bool, String)> {
    static MARKER: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"^--- (.+) ---$").unwrap());
    let mut blocks: Vec<(String, Vec<&str>)> = Vec::new();
    let mut current: Option<(String, Vec<&str>)> = None;
    for line in region.lines() {
        if let Some(cap) = MARKER.captures(line.trim_end()) {
            if let Some((label, body)) = current.take() {
                blocks.push((label, body));
            }
            current = Some((cap[1].trim().to_string(), Vec::new()));
        } else if let Some((_, body)) = current.as_mut() {
            body.push(line);
        }
        // Lines before the first marker are ignored.
    }
    if let Some((label, body)) = current.take() {
        blocks.push((label, body));
    }
    blocks
        .into_iter()
        .map(|(l, b)| {
            let (label, pinned) = split_pinned(&l);
            (label, pinned, b.join("\n").trim().to_string())
        })
        .filter(|(_, _, b)| !b.is_empty())
        .collect()
}

/// Absolute paths from the `Files provided by the user:\n- <path>` block.
/// Also read by the tool gate, whose attachment rule needs the same list.
pub(crate) fn parse_file_paths(content: &str) -> Vec<String> {
    let Some(idx) = content.find(FILES_HEADER) else {
        return Vec::new();
    };
    let region = &content[idx + FILES_HEADER.len()..];
    let mut paths = Vec::new();
    let mut started = false;
    for line in region.lines() {
        let t = line.trim();
        if let Some(p) = t.strip_prefix("- ") {
            started = true;
            let p = p.trim();
            if !p.is_empty() {
                paths.push(p.to_string());
            }
        } else if started {
            break; // list ended (typed text follows)
        } else if t.is_empty() {
            continue; // the newline right after the header
        } else {
            break;
        }
    }
    paths
}

enum ScrapeBody {
    /// An HTML page scrape — the extracted markdown/text.
    Text(String),
    /// A scrape that downloaded a document; extract from this cached path.
    CachedDoc(String),
}

struct ScrapedItem {
    url: String,
    host: String,
    body: ScrapeBody,
}

/// Successful `lean_web_scrape` results from this turn (rows after the user
/// message). The tool name is only on the assistant row's `tool_calls`, so we
/// first collect the scrape `tool_call_id`s, then match the `role='tool'` rows.
async fn scraped_items(pool: &SqlitePool, session_id: &str, user_rowid: i64) -> Vec<ScrapedItem> {
    let assistant_rows: Vec<(String,)> = sqlx::query_as(
        "SELECT tool_calls FROM messages \
         WHERE session_id = ? AND rowid > ? AND role = 'assistant' AND tool_calls IS NOT NULL",
    )
    .bind(session_id)
    .bind(user_rowid)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let mut scrape_ids: HashSet<String> = HashSet::new();
    for (tc_json,) in assistant_rows {
        collect_scrape_ids(&tc_json, &mut scrape_ids);
    }
    if scrape_ids.is_empty() {
        return Vec::new();
    }

    let tool_rows: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT tool_call_id, COALESCE(content, '') FROM messages \
         WHERE session_id = ? AND rowid > ? AND role = 'tool'",
    )
    .bind(session_id)
    .bind(user_rowid)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let mut out = Vec::new();
    for (tcid, content) in tool_rows {
        match tcid {
            Some(id) if scrape_ids.contains(&id) => {
                out.extend(parse_scrape_success(&content));
            }
            _ => {}
        }
    }
    out
}

/// The `query` of every `lean_web_search` call this turn (rows after the user
/// message), in order, without duplicates.
async fn search_queries(pool: &SqlitePool, session_id: &str, user_rowid: i64) -> Vec<String> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT tool_calls FROM messages          WHERE session_id = ? AND rowid > ? AND role = 'assistant' AND tool_calls IS NOT NULL",
    )
    .bind(session_id)
    .bind(user_rowid)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for (tc_json,) in rows {
        for q in collect_search_queries(&tc_json) {
            if !out.contains(&q) {
                out.push(q);
            }
        }
    }
    out
}

/// The `query` arguments of the `lean_web_search` calls in one assistant
/// row's `tool_calls` JSON.
fn collect_search_queries(tool_calls_json: &str) -> Vec<String> {
    let Ok(Value::Array(calls)) = serde_json::from_str::<Value>(tool_calls_json) else {
        return Vec::new();
    };
    calls
        .iter()
        .filter_map(|call| {
            let f = call.get("function")?;
            if f.get("name")?.as_str()? != SEARCH_TOOL {
                return None;
            }
            // Arguments arrive as a JSON string (OpenAI shape) or an object.
            let args = f.get("arguments")?;
            let args: Value = match args {
                Value::String(s) => serde_json::from_str(s).ok()?,
                v => v.clone(),
            };
            let q = args.get("query")?.as_str()?.trim();
            (!q.is_empty()).then(|| q.to_string())
        })
        .collect()
}

/// Add the `tool_call_id`s of any `lean_web_scrape` calls in one assistant
/// row's `tool_calls` JSON to `ids`.
fn collect_scrape_ids(tool_calls_json: &str, ids: &mut HashSet<String>) {
    let Ok(Value::Array(calls)) = serde_json::from_str::<Value>(tool_calls_json) else {
        return;
    };
    for call in calls {
        let name = call
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(|v| v.as_str());
        let id = call.get("id").and_then(|v| v.as_str());
        if let (Some(id), Some(name)) = (id, name) {
            if name == SCRAPE_TOOL {
                ids.insert(id.to_string());
            }
        }
    }
}

/// The pages a `lean_web_scrape` result holds: one for `url`, several for
/// `urls` (under `data.pages`, each with its own status), none for a failure.
/// The engine appends its notes (the plan's step, a budget line) after the
/// JSON, so only the first value is read.
fn parse_scrape_success(result: &str) -> Vec<ScrapedItem> {
    let Some(Ok(v)) = serde_json::Deserializer::from_str(result)
        .into_iter::<Value>()
        .next()
    else {
        return Vec::new();
    };
    match v["data"]["pages"].as_array() {
        Some(pages) => pages.iter().filter_map(scraped_page).collect(),
        None => scraped_page(&v).into_iter().collect(),
    }
}

/// One page's reply; `Some` only for `status == "success"` with usable
/// content. `data` is a string for an HTML page, or an object with
/// `cached_path` for a downloaded document.
fn scraped_page(v: &Value) -> Option<ScrapedItem> {
    if v.get("status").and_then(|s| s.as_str()) != Some("success") {
        return None;
    }
    let data = v.get("data")?;
    // A page read together with others carries its `url` on itself, and a
    // download carries it in `data`.
    let url = [
        &v["metadata"]["final_url"],
        &v["metadata"]["url"],
        &v["url"],
        &data["url"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .unwrap_or_default()
    .to_string();
    let body = if let Some(text) = data.as_str() {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        ScrapeBody::Text(text.to_string())
    } else {
        ScrapeBody::CachedDoc(data.get("cached_path")?.as_str()?.to_string())
    };
    Some(ScrapedItem {
        host: host_of(&url),
        url,
        body,
    })
}

/// Bare host of a URL (for the `Scraped` source's domain tiering), no scheme,
/// userinfo, port, path, or query. Falls back to the whole string.
/// The memorabilia `source_entity` of one pasted document: stable for the
/// same text (a re-paste is the same source), distinct across different
/// pastes.
fn paste_source_entity(body: &str) -> String {
    let hash = memorabilia::text::sha256_hex(body.trim());
    format!("user:paste:{}", &hash[..16])
}

fn host_of(url: &str) -> String {
    let after_scheme = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    host.split(':').next().unwrap_or(host).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pictures_a_tool_returned_are_nobodys_message() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions (id, name) VALUES ('s', 's')")
            .execute(&pool)
            .await
            .unwrap();
        let pictures = serde_json::json!([
            {"type": "text", "text": crate::agent::user_text::TOOL_IMAGES},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
        ])
        .to_string();
        assert!(crate::agent::user_text::is_tool_images(&pictures));
        for (id, content, format) in [("1", "what I said", "text"), ("2", &pictures, "blocks")] {
            sqlx::query(
                "INSERT INTO messages (id, session_id, role, content, content_format) \
                 VALUES (?, 's', 'user', ?, ?)",
            )
            .bind(id)
            .bind(content)
            .bind(format)
            .execute(&pool)
            .await
            .unwrap();
        }
        let (_, said) = latest_user_message(&pool, "s").await.unwrap();
        assert_eq!(said, "what I said");
    }

    #[test]
    fn each_paste_is_its_own_source() {
        let a = paste_source_entity("The bridge reopened in March.");
        let b = paste_source_entity("A different note entirely.");
        assert_ne!(a, b, "independent pastes must be distinct sources");
        assert_eq!(a, paste_source_entity("  The bridge reopened in March.\n"), "a re-paste is the same source");
        assert!(a.starts_with("user:paste:"));
    }

    #[test]
    fn marker_blocks_capture_paste_and_inlined_file() {
        let msg = "--- Pasted text — 3 words ---\nalpha beta gamma\n\n\
                   --- notes.txt ---\nfile body line one\nfile body line two";
        let blocks = parse_marker_blocks(docs_region(msg));
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].0, "Pasted text — 3 words");
        assert!(!blocks[0].1, "not pinned");
        assert_eq!(blocks[0].2, "alpha beta gamma");
        assert_eq!(blocks[1].0, "notes.txt");
        assert_eq!(blocks[1].2, "file body line one\nfile body line two");
    }

    #[test]
    fn a_remember_token_sets_pinned_and_is_stripped_from_the_label() {
        let msg = "--- report.pdf [remember] ---\nkeep this document around";
        let blocks = parse_marker_blocks(docs_region(msg));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].0, "report.pdf", "the token is stripped from the label");
        assert!(blocks[0].1, "the attachment is pinned");
        assert_eq!(blocks[0].2, "keep this document around");
    }

    #[test]
    fn docs_region_excludes_the_files_list_and_typed_text() {
        let msg = "--- doc.md ---\nreal document content\n\n\
                   Files provided by the user:\n- C:\\a\\report.pdf\n\nSummarize these.";
        let blocks = parse_marker_blocks(docs_region(msg));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].2, "real document content");
        let paths = parse_file_paths(msg);
        assert_eq!(paths, vec!["C:\\a\\report.pdf".to_string()]);
    }

    #[test]
    fn plain_message_yields_no_documents() {
        let msg = "just a normal question with no attachments";
        assert!(parse_marker_blocks(docs_region(msg)).is_empty());
        assert!(parse_file_paths(msg).is_empty());
    }

    #[test]
    fn scrape_success_string_is_parsed_error_is_skipped() {
        let ok = r#"{"status":"success","data":"Title body","metadata":{"final_url":"https://sub.example.com:443/p?x=1","title":"T"}}"#;
        let item = parse_scrape_success(ok).pop().expect("success parses");
        assert_eq!(item.host, "sub.example.com");
        assert_eq!(item.url, "https://sub.example.com:443/p?x=1");
        assert!(matches!(item.body, ScrapeBody::Text(_)));

        let err = r#"{"status":"error","error_code":"SCRAPE_EMPTY","message":"no content"}"#;
        assert!(parse_scrape_success(err).is_empty());
    }

    #[test]
    fn scrape_downloaded_document_becomes_a_cached_doc() {
        let dl = r#"{"status":"success","data":{"cached_path":"/c/cache/doc.pdf","url":"https://example.org/f.pdf","file_type":"pdf"}}"#;
        let item = parse_scrape_success(dl).pop().expect("download parses");
        assert_eq!(item.host, "example.org");
        match item.body {
            ScrapeBody::CachedDoc(p) => assert_eq!(p, "/c/cache/doc.pdf"),
            _ => panic!("expected CachedDoc"),
        }
    }

    #[test]
    fn pages_read_together_are_each_harvested() {
        let reply = r#"{"status":"success","data":{"pages":[
            {"url":"https://a.org/1","status":"success","data":"First page","metadata":{"title":"A"}},
            {"url":"https://b.org/2","status":"error","error_code":"SCRAPE_EMPTY"},
            {"url":"https://c.org/3","status":"success","data":"Moved","metadata":{"final_url":"https://d.org/3"}},
            {"url":"https://e.org/f.pdf","status":"success","data":{"cached_path":"/c/f.pdf"}}
        ]},"message":"Read 3 of 4 pages."}"#;
        let items = parse_scrape_success(reply);
        let urls: Vec<&str> = items.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(
            urls,
            ["https://a.org/1", "https://d.org/3", "https://e.org/f.pdf"]
        );
        assert_eq!(items[0].host, "a.org");
        assert!(matches!(&items[2].body, ScrapeBody::CachedDoc(p) if p == "/c/f.pdf"));
    }

    #[test]
    fn a_note_after_the_reply_does_not_hide_the_page() {
        let noted = "{\"status\":\"success\",\"data\":\"Body\",\"metadata\":{\"url\":\"https://a.org\"}}\n\n[Plan 2/4: Read the sources]";
        assert_eq!(parse_scrape_success(noted).len(), 1);
        assert!(parse_scrape_success("[Tool 'lean_web_scrape' timed out]").is_empty());
    }

    #[test]
    fn search_queries_are_read_from_either_argument_shape() {
        let tc = r#"[
            {"id":"a","type":"function","function":{"name":"lean_web_search","arguments":"{\"query\":\"breakwater design\"}"}},
            {"id":"b","type":"function","function":{"name":"lean_web_search","arguments":{"query":"  rock armour  "}}},
            {"id":"c","type":"function","function":{"name":"lean_web_scrape","arguments":"{\"url\":\"https://x\"}"}}
        ]"#;
        assert_eq!(
            collect_search_queries(tc),
            vec!["breakwater design".to_string(), "rock armour".to_string()]
        );
        assert!(collect_search_queries("not json").is_empty());
    }

    #[test]
    fn collect_scrape_ids_matches_only_the_scrape_tool() {
        let json = r#"[
            {"id":"call_1","type":"function","function":{"name":"lean_web_scrape","arguments":"{}"}},
            {"id":"call_2","type":"function","function":{"name":"lean_web_search","arguments":"{}"}}
        ]"#;
        let mut ids = HashSet::new();
        collect_scrape_ids(json, &mut ids);
        assert!(ids.contains("call_1"));
        assert!(!ids.contains("call_2"));
        assert_eq!(ids.len(), 1);
    }

    /// A paragraph of real content with inline links (well over the prose bars).
    const ARTICLE: &str = "The [harbor wall](https://example.org/wall) was rebuilt in 1987 after \
        the storm surge of that winter undermined its foundations. Engineers from the \
        [county works department](https://example.org/works) replaced the timber piles with \
        reinforced concrete and raised the crest by one and a half metres.";

    #[test]
    fn scraped_page_keeps_prose_and_drops_link_urls() {
        let out = clean_scraped_page(ARTICLE).expect("a real paragraph is kept");
        assert!(out.contains("The harbor wall was rebuilt in 1987"), "labels kept: {out}");
        assert!(out.contains("county works department"));
        assert!(!out.contains("https://"), "urls stripped: {out}");
    }

    #[test]
    fn scraped_page_drops_nav_menus_promo_cards_and_calls_to_action() {
        // Shapes taken from a real asus.com scrape that became "evidence".
        let page = format!(
            "[Home](https://www.asus.com/) [Laptops](https://www.asus.com/laptops/) \
             [Displays](https://www.asus.com/displays/) [Support](https://www.asus.com/support/)\n\n\
             [![](https://dlcdnwebimgs.asus.com/gain/nuc16.png)](https://www.asus.com/nuc-16/) \
             ASUS NUC 16 Mini PC Smart. Versatile. Scaled for Modern Business. Learn more\n\n\
             See all\n\n{ARTICLE}"
        );
        let out = clean_scraped_page(&page).expect("the article survives");
        for gone in ["Laptops", "NUC 16", "Learn more", "See all", "https://"] {
            assert!(!out.contains(gone), "{gone:?} should be gone: {out}");
        }
        assert!(out.contains("The harbor wall was rebuilt in 1987"));
    }

    #[test]
    fn scraped_page_with_no_substance_is_skipped() {
        // The real level1techs scrape reduced to exactly this.
        assert_eq!(
            clean_scraped_page("[Return to Level1Techs.com](https://level1techs.com/)"),
            None
        );
        assert_eq!(clean_scraped_page("![](https://x/banner.png)\n\nLearn more"), None);
    }

    #[test]
    fn scraped_page_leaves_fenced_code_untouched() {
        let code = "```\ncurl [x](https://example.org/api) ![](y)\n```";
        let out = clean_scraped_page(&format!("{ARTICLE}\n\n{code}")).unwrap();
        assert!(out.contains(code), "fence verbatim: {out}");
    }

    #[test]
    fn call_to_action_stripping_is_whole_phrase_only() {
        assert_eq!(
            strip_trailing_call_to_action("Scaled for Modern Business. Learn more »"),
            "Scaled for Modern Business."
        );
        assert_eq!(strip_trailing_call_to_action("  Read more  "), "");
        // A sentence merely ending in the same letters is left alone.
        assert_eq!(strip_trailing_call_to_action("We spread more"), "We spread more");
    }

    #[test]
    fn strip_turn_attachments_isolates_user_question() {
        let msg = "--- paper.pdf [remember] ---\nLong PDF body about transformers\n--- end of paper.pdf ---\n\n\
                   Files provided by the user:\n- C:\\tmp\\notes.md\n\n\
                   What does section 3 argue?";
        assert_eq!(strip_turn_attachments(msg), "What does section 3 argue?");
    }

    #[test]
    fn strip_turn_attachments_handles_regenerate_and_attachment_only() {
        let regen = "Explain attention\n\n(Please reconsider your previous answer above and provide an improved response.)";
        assert_eq!(strip_turn_attachments(regen), "Explain attention");

        let only_doc = format!("--- big.txt ---\n{}\n--- end of big.txt ---", "a".repeat(800));
        let out = strip_turn_attachments(&only_doc);
        assert_eq!(out.chars().count(), 500);
    }

    #[test]
    fn topic_query_keeps_the_subject_and_drops_the_request() {
        assert_eq!(
            topic_query(
                "Please read the four attached documents and give me a 1-paragraph summary of each. \
                 Read them all the way through, please -- not just enough to summarize."
            ),
            None
        );
        let t = topic_query(
            "I'd like to present a fuller picture of how AI companies speak to institutions vs. investors",
        )
        .unwrap();
        assert!(t.contains("companies") && t.contains("institutions") && t.contains("investors"), "{t}");
        assert!(!t.contains("like") && !t.contains("please"));
        assert!(topic_query("What socket does the B550M use on the Gigabyte board?").is_some());
    }
}

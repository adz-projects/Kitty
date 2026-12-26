//! What a chat is called in the sidebar.
//!
//! A chat with no name is titled after its first turn, in the background, by
//! the helper model chosen for the app (`summarizer_model`), or from the first
//! line the user typed when that fails. A first message often says little
//! ("Are you able to read …?"), so an automatic title gets one second look
//! after the third user message: kept, or replaced once.
//!
//! A name anyone chose is never touched. An automatic title is recorded in the
//! session's metadata ([`META_AUTO_TITLE`]); a rename removes the record, and
//! a chat without one (named before this existed, by an app, by the user) is
//! left alone.

use std::sync::Arc;

use once_cell::sync::Lazy;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::mpsc;

use crate::agent::summarizer_chain::SummarizerChain;
use crate::server::events::{SSEEvent, SSEEventType};
use crate::storage::sessions;

/// The metadata key an automatic title is recorded under:
/// `{"title": "…", "final": false}`. `final` once it has had its second look.
pub const META_AUTO_TITLE: &str = "auto_title";

/// Words asked for are three to six; a title a little over is kept whole
/// rather than cut mid-phrase.
const MAX_TITLE_WORDS: usize = 8;
const MAX_TITLE_CHARS: usize = 60;

/// User messages at which an automatic title is looked at again, and after
/// which a second look that keeps failing is given up.
const SECOND_LOOK_AT: usize = 3;
const SECOND_LOOK_UNTIL: usize = 6;

/// Characters of each part the titler reads.
const TYPED_CHARS: usize = 1500;
const PASTE_CHARS: usize = 600;
const REPLY_CHARS: usize = 400;
const LATER_TYPED_CHARS: usize = 500;

/// Heads the list of dropped file paths (Kitty's `turn_text::FILES_HEADER`).
const FILES_HEADER: &str = "Files provided by the user:";

/// Documents an app adds to a turn as instructions to the model: not what the
/// chat is about.
const INSTRUCTION_LABELS: [&str; 4] = [
    "Scheduling instructions",
    "Server instructions",
    "Tidy candidates",
    "Debate brief",
];

/// Words a cut title must not end on.
const DANGLING: [&str; 38] = [
    "a", "an", "the", "on", "for", "of", "to", "in", "at", "by", "and", "or", "with", "from",
    "into", "is", "are", "as", "that", "which", "via", "vs", "vs.", "&", "between", "about",
    "other", "more", "its", "their", "his", "her", "your", "my", "our", "this", "these", "those",
];

/// A user message taken apart.
#[derive(Debug, Default, PartialEq, Eq)]
struct Message {
    typed: String,
    /// Names, without their folders.
    files: Vec<String>,
    /// The opening of the first pasted or attached text.
    paste: String,
}

impl Message {
    fn is_empty(&self) -> bool {
        self.typed.is_empty() && self.files.is_empty() && self.paste.is_empty()
    }
}

fn head(s: &str, chars: usize) -> String {
    s.trim()
        .chars()
        .take(chars)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// A stored message's text: its text blocks when it is stored as a list of
/// content blocks (a message with an image), else the text itself.
fn stored_text(content: &str, format: Option<&str>) -> String {
    if format != Some("blocks") {
        return content.to_string();
    }
    let Ok(Value::Array(blocks)) = serde_json::from_str::<Value>(content) else {
        return String::new();
    };
    blocks
        .iter()
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Strip prompt preamble wrappers. The `<recipe>` one is historical: nothing
/// writes it now, but old sessions carry it.
fn strip_prompt_wrappers(text: &str) -> String {
    static RE_SYSTEM: Lazy<regex::Regex> =
        Lazy::new(|| regex::Regex::new(r"^<system>\n.*?\n</system>\n\n").unwrap());
    static RE_RECIPE: Lazy<regex::Regex> =
        Lazy::new(|| regex::Regex::new(r"^<recipe\b[^>]*>\n.*?\n</recipe>\n\n[^\n]*\n\n").unwrap());

    let text = RE_RECIPE.replace(text, "").to_string();
    RE_SYSTEM.replace(&text, "").to_string()
}

/// The label of a `--- label ---` line, with any `[remember]` mark removed.
fn block_label(line: &str) -> Option<&str> {
    let label = line
        .trim_end()
        .strip_prefix("--- ")?
        .strip_suffix(" ---")?
        .trim();
    let label = label.strip_suffix("[remember]").unwrap_or(label).trim_end();
    (!label.is_empty()).then_some(label)
}

/// Take a message apart: leading `--- label ---` blocks (a pasted text or a
/// file sent inline, closed by `--- end of label ---`, or in older messages
/// by the next blank line), the list of dropped files, and what was typed.
/// Never the label of a paste, which says how text arrived, not what it is.
fn take_apart(text: &str) -> Message {
    let text = strip_prompt_wrappers(text);
    let mut out = Message::default();
    let mut rest = text.trim_start();
    loop {
        let (first, after) = rest.split_once('\n').unwrap_or((rest, ""));
        let Some(label) = block_label(first) else {
            break;
        };
        let close = format!("--- end of {label} ---");
        let (body, tail) = match after.find(&close) {
            Some(i) => (&after[..i], &after[i + close.len()..]),
            None => after.split_once("\n\n").unwrap_or((after, "")),
        };
        if !INSTRUCTION_LABELS.contains(&label) {
            if label.contains('.') && !label.contains(' ') {
                out.files.push(label.to_string());
            }
            if out.paste.is_empty() {
                out.paste = head(body, PASTE_CHARS);
            }
        }
        rest = tail.trim_start();
    }
    if let Some(after) = rest.strip_prefix(FILES_HEADER) {
        let after = after.trim_start_matches('\n');
        let list_end = after
            .split_inclusive('\n')
            .take_while(|l| l.starts_with("- "))
            .map(str::len)
            .sum::<usize>();
        for path in after[..list_end]
            .lines()
            .filter_map(|l| l.strip_prefix("- "))
        {
            if let Some(name) = path.trim().rsplit(['/', '\\']).find(|n| !n.is_empty()) {
                out.files.push(name.to_string());
            }
        }
        rest = &after[list_end..];
    }
    out.typed = rest.trim().to_string();
    out
}

/// Drop words a cut left hanging: "Fix URL line breaks on".
fn drop_dangling(words: &mut Vec<&str>) {
    while words.len() > 1
        && words
            .last()
            .is_some_and(|w| DANGLING.contains(&w.to_lowercase().as_str()))
    {
        words.pop();
    }
}

/// At most [`MAX_TITLE_WORDS`] words and [`MAX_TITLE_CHARS`] characters, cut
/// between words and never after a word that needs another. No ellipsis: a
/// short title reads as one.
fn cap(title: &str) -> String {
    let all: Vec<&str> = title.split_whitespace().collect();
    let mut words: Vec<&str> = all.iter().copied().take(MAX_TITLE_WORDS).collect();
    let chars = |w: &[&str]| w.join(" ").chars().count();
    while words.len() > 1 && chars(&words) > MAX_TITLE_CHARS {
        words.pop();
    }
    if words.len() < all.len() {
        drop_dangling(&mut words);
        let mut out: String = words.join(" ").chars().take(MAX_TITLE_CHARS).collect();
        out.truncate(
            out.trim_end_matches([',', ';', ':', '-', '–', '—', ' '])
                .len(),
        );
        return out;
    }
    words.join(" ").chars().take(MAX_TITLE_CHARS).collect()
}

/// A title as a model gave it, made fit to show: quotes and a full stop off,
/// an echoed attachment marker dropped, capped.
fn sanitize(raw: &str) -> String {
    let line = raw
        .trim()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>();
    if line.first().is_some_and(|l| block_label(l).is_some()) {
        return String::new();
    }
    let joined = line.join(" ");
    let bare = joined.trim_matches(['"', '\'', '“', '”', '*', '`']).trim();
    cap(bare.strip_suffix('.').unwrap_or(bare))
}

/// The title when no model gives one: the first line the user typed.
fn fallback(text: &str) -> String {
    cap(take_apart(text).typed.lines().next().unwrap_or("").trim())
}

/// A question for the titler, and what to do with the answer.
#[derive(Debug)]
struct Request {
    prompt: String,
    schema: Value,
    /// The name the session had when this was drawn up; it is only replaced
    /// if it still has it.
    replaces: String,
    /// What to use if no model answers (a first title only).
    fallback: Option<String>,
    /// No further look after this one.
    last: bool,
}

const RULES: &str = "Rules: 3 to 6 words, a complete phrase. No quotes, no trailing punctuation, \
no preamble. Name the subject, not how any file or pasted text arrived. Never copy a message \
verbatim.\n";

fn first_request(text: &str, reply: Option<&str>, last: bool) -> Option<Request> {
    let m = take_apart(text);
    if m.is_empty() {
        return None;
    }
    let mut prompt = format!(
        "Below is how a new chat began. Write a title for the chat saying what the user is \
         asking about.\n{RULES}"
    );
    let mut part = |name: &str, body: &str| {
        if !body.is_empty() {
            prompt.push_str(&format!("\n--- {name} ---\n{body}\n"));
        }
    };
    part("what the user typed", &head(&m.typed, TYPED_CHARS));
    part("files the user attached", &m.files.join("\n"));
    part("start of the text the user pasted", &m.paste);
    // Only when nothing was typed: beside a question, a small model titles the
    // answer ("… not found in documents") instead.
    if m.typed.is_empty() {
        part(
            "start of the reply",
            &head(reply.unwrap_or(""), REPLY_CHARS),
        );
    }
    Some(Request {
        prompt,
        schema: json!({
            "type": "object",
            "properties": { "title": { "type": "string" } },
            "required": ["title"],
        }),
        replaces: String::new(),
        fallback: Some(fallback(text)),
        last,
    })
}

fn second_request(current: &str, messages: &[Message]) -> Request {
    let mut prompt = format!(
        "A chat is titled \"{current}\", from its first message. Below are the user's messages \
         so far. Does the title say what the chat turned out to be about? If it does, answer \
         that it fits. If it is vague, or names only a first question, write a better one.\n\
         {RULES}"
    );
    for (i, m) in messages.iter().enumerate() {
        prompt.push_str(&format!("\n--- message {} ---\n", i + 1));
        prompt.push_str(&head(&m.typed, LATER_TYPED_CHARS));
        if !m.files.is_empty() {
            prompt.push_str(&format!("\n(attached: {})", m.files.join(", ")));
        } else if m.typed.is_empty() {
            prompt.push_str(&head(&m.paste, LATER_TYPED_CHARS));
        }
        prompt.push('\n');
    }
    Request {
        prompt,
        schema: json!({
            "type": "object",
            "properties": { "fits": { "type": "boolean" }, "title": { "type": "string" } },
            "required": ["fits", "title"],
        }),
        replaces: current.to_string(),
        fallback: None,
        last: true,
    }
}

/// The text of the chat's messages of one role, oldest first.
async fn texts(pool: &SqlitePool, session_id: &str, role: &str) -> Vec<String> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT content, content_format FROM messages \
         WHERE session_id = ? AND role = ? AND TRIM(COALESCE(content, '')) != '' \
         ORDER BY rowid ASC LIMIT 200",
    )
    .bind(session_id)
    .bind(role)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|(c, f)| stored_text(&c, f.as_deref()))
        // Pictures a tool returned are stored as a user message
        // (`agent::loop_`); nobody typed that.
        .filter(|t| !t.trim().is_empty() && !t.starts_with("Image(s) returned by the tool"))
        .collect()
}

/// What to ask about this chat's title now, if anything.
async fn prepare(pool: &SqlitePool, session_id: &str, source: Option<&str>) -> Option<Request> {
    let row = sessions::get_session(pool, session_id).await.ok()??;
    let tag = crate::agent::user_text::tag_of(row.metadata.as_deref());
    let own = |t: String| match &tag {
        Some(tag) => crate::agent::user_text::own_words(&t, tag).to_string(),
        None => t,
    };
    let name = row.name.unwrap_or_default();
    if name.is_empty() {
        if let Some(s) = source {
            // A cartridge run's: drawn from what the run is about, for good.
            return first_request(s, None, true);
        }
        let first = own(texts(pool, session_id, "user").await.into_iter().next()?);
        let reply = texts(pool, session_id, "assistant").await.pop();
        return first_request(&first, reply.as_deref(), false);
    }
    if source.is_some() {
        return None;
    }
    let meta: Value = serde_json::from_str(row.metadata.as_deref()?).ok()?;
    let auto = meta.get(META_AUTO_TITLE)?;
    let same = auto.get("title").and_then(Value::as_str) == Some(name.as_str());
    if !same || auto.get("final").and_then(Value::as_bool).unwrap_or(true) {
        return None;
    }
    let messages: Vec<Message> = texts(pool, session_id, "user")
        .await
        .into_iter()
        .map(|t| take_apart(&own(t)))
        .collect();
    (SECOND_LOOK_AT..=SECOND_LOOK_UNTIL)
        .contains(&messages.len())
        .then(|| second_request(&name, &messages))
}

/// Act on the titler's `answer` (`None`: it failed). Returns a new title when
/// the session got one.
async fn settle(
    pool: &SqlitePool,
    session_id: &str,
    req: &Request,
    answer: Option<Value>,
) -> Option<String> {
    let given = answer
        .as_ref()
        .and_then(|a| a.get("title"))
        .and_then(Value::as_str)
        .map(sanitize)
        .filter(|t| !t.is_empty());
    let fits = answer
        .as_ref()
        .and_then(|a| a.get("fits"))
        .and_then(Value::as_bool)
        == Some(true);
    let title = match (given, &req.fallback) {
        _ if fits => req.replaces.clone(),
        (Some(t), _) => t,
        (None, Some(f)) if !f.is_empty() => f.clone(),
        _ => return None,
    };
    match sessions::set_auto_title(pool, session_id, &req.replaces, &title, req.last).await {
        Ok(true) => (title != req.replaces).then_some(title),
        Ok(false) => None,
        Err(e) => {
            tracing::warn!("could not save a title for session {session_id}: {e}");
            None
        }
    }
}

/// Title the chat if it has no name, or give an automatic title its second
/// look. Runs detached after a turn, so it reads the stored messages.
///
/// `source` stands in for the first message when the chat's own says little
/// (a cartridge run's is often just its command).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn derive_and_set_title(
    pool: &SqlitePool,
    session_id: &str,
    summarizer: &SummarizerChain,
    provider_id: Option<&str>,
    model: Option<String>,
    event_tx: &mpsc::UnboundedSender<SSEEvent>,
    app_events: Option<Arc<crate::server::app_events::AppEvents>>,
    source: Option<&str>,
) {
    let Some(req) = prepare(pool, session_id, source).await else {
        return;
    };
    let choice = crate::agent::summarizer_model::for_session(pool, session_id).await;
    let prompt = vec![json!({ "role": "user", "content": req.prompt })];
    let answer = summarizer
        .structured_chat_summarize(&choice, provider_id, model, prompt, &req.schema, true)
        .await
        .ok();
    let Some(title) = settle(pool, session_id, &req, answer).await else {
        return;
    };
    let event = SSEEvent {
        event_type: SSEEventType::SessionTitle,
        content: Some(title),
        session_id: Some(session_id.to_string()),
        ..Default::default()
    };
    // Also on the owning app's event stream: the title comes after the turn's
    // last frame, so the turn stream's reader has usually gone.
    if let Some(hub) = app_events {
        if let Ok(Some(app_id)) = sessions::owner_of(pool, session_id).await {
            hub.publish(&app_id, event.clone());
        }
    }
    let _ = event_tx.send(event);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_over_the_cap_ends_on_a_whole_phrase() {
        assert_eq!(
            cap("Debugging a login redirect loop in staging"),
            "Debugging a login redirect loop in staging"
        );
        assert_eq!(
            cap("Finding the nearest late opening pharmacy near the old town hall"),
            "Finding the nearest late opening pharmacy near"
        );
        assert_eq!(
            cap("Fix line breaks in long web addresses on the page"),
            "Fix line breaks in long web addresses"
        );
        assert_eq!(
            cap("Comparing notes, drafts, sources, quotes, dates, places, and the people"),
            "Comparing notes, drafts, sources, quotes, dates, places"
        );
        // One unbroken word, and text without spaces, are cut by character.
        assert_eq!(cap(&"文".repeat(80)).chars().count(), MAX_TITLE_CHARS);
        assert_eq!(
            cap("日本語 🎉 テスト です ね よ"),
            "日本語 🎉 テスト です ね よ"
        );
        assert_eq!(
            cap("What is it for"),
            "What is it for",
            "only a cut drops words"
        );
    }

    #[test]
    fn a_model_title_is_cleaned() {
        assert_eq!(
            sanitize("\"Debugging a login redirect loop.\""),
            "Debugging a login redirect loop"
        );
        assert_eq!(
            sanitize("  Fixing   a   flaky\ntest "),
            "Fixing a flaky test"
        );
        assert_eq!(sanitize("--- Pasted text — 130 words ---"), "");
    }

    #[test]
    fn a_message_is_taken_apart() {
        let m = take_apart(
            "--- Pasted text — 83 words ---\nFirst paragraph.\n\nSecond.\n--- end of Pasted text — 83 words ---\n\n\
             Files provided by the user:\n- C:\\Users\\pat\\Essays\\draft two.docx\n- /home/pat/notes.md\n\nCheck the dates",
        );
        assert_eq!(m.typed, "Check the dates");
        assert_eq!(m.files, ["draft two.docx", "notes.md"]);
        assert_eq!(m.paste, "First paragraph.\n\nSecond.");
        // Older messages: a block ends at the blank line.
        let old = take_apart("--- a.txt ---\ncontent a\n\n--- b.txt [remember] ---\ncontent b\n\nWhat do these share?");
        assert_eq!(
            (old.typed.as_str(), old.files.len()),
            ("What do these share?", 2)
        );
        // An app's own instructions are not what the chat is about.
        let ssh = take_apart("--- Server instructions ---\nYou manage servers.\n--- end of Server instructions ---\n\nUpdate the wiki");
        assert_eq!(
            (ssh.typed.as_str(), ssh.paste.as_str()),
            ("Update the wiki", "")
        );
        // Not markers.
        assert_eq!(
            take_apart("--- a rule\nand more").typed,
            "--- a rule\nand more"
        );
        let files = take_apart("Files provided by the user:\n- C:/x/report.pdf");
        assert_eq!(
            (files.typed.as_str(), files.files[0].as_str()),
            ("", "report.pdf")
        );
    }

    #[test]
    fn a_message_with_an_image_is_read_as_its_text() {
        let blocks = json!([{"type": "text", "text": "Name this bird"},
                            {"type": "image_url", "image_url": {"url": "data:..."}}])
        .to_string();
        assert_eq!(stored_text(&blocks, Some("blocks")), "Name this bird");
        assert_eq!(stored_text("[1] plain", Some("text")), "[1] plain");
    }

    #[test]
    fn the_titler_reads_what_was_typed_after_a_long_paste() {
        let text = format!(
            "--- Pasted text — 9000 words ---\n{}\n--- end of Pasted text — 9000 words ---\n\nTighten the ending",
            "Once upon a time. ".repeat(3000)
        );
        let r = first_request(&text, Some("Here is a tighter ending."), false).unwrap();
        assert!(
            r.prompt.contains("Tighten the ending") && r.prompt.len() < 2500,
            "{}",
            r.prompt.len()
        );
        assert!(r.prompt.find("Tighten").unwrap() < r.prompt.find("Once upon").unwrap());
        assert!(
            !r.prompt.contains("a tighter ending"),
            "the question, not the answer"
        );
        let scan = "Files provided by the user:\n- /x/scan.pdf";
        let bare = first_request(scan, Some("A lease."), false).unwrap();
        assert!(bare.prompt.contains("A lease."));
        assert_eq!(r.fallback.as_deref(), Some("Tighten the ending"));
        assert!(first_request("  ", None, false).is_none());
    }

    async fn chat(messages: &[&str]) -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, app_id, metadata) VALUES ('s', 'a', '{\"cwd\": \"/x\"}')",
        )
        .execute(&pool)
        .await
        .unwrap();
        for m in messages {
            say(&pool, m).await;
        }
        pool
    }

    async fn say(pool: &SqlitePool, text: &str) {
        for (role, content) in [("user", text), ("assistant", "A reply.")] {
            sqlx::query(
                "INSERT INTO messages (id, session_id, role, content) VALUES (?, 's', ?, ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(role)
            .bind(content)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn name(pool: &SqlitePool) -> String {
        sessions::get_session(pool, "s")
            .await
            .unwrap()
            .unwrap()
            .name
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn an_automatic_title_gets_one_second_look() {
        let pool = chat(&["Are you able to read this?"]).await;
        let req = prepare(&pool, "s", None).await.unwrap();
        let t = settle(&pool, "s", &req, Some(json!({"title": "Reading a File"}))).await;
        assert_eq!(t.as_deref(), Some("Reading a File"));
        assert!(
            prepare(&pool, "s", None).await.is_none(),
            "not before the third message"
        );
        say(&pool, "It is a will").await;
        say(&pool, "Who inherits the house?").await;
        let req = prepare(&pool, "s", None).await.unwrap();
        assert!(req.prompt.contains("Reading a File") && req.prompt.contains("Who inherits"));
        // The titler fails: tried again after the next message.
        assert!(settle(&pool, "s", &req, None).await.is_none());
        let req = prepare(&pool, "s", None).await.unwrap();
        let answer = json!({"fits": false, "title": "House Inheritance in a Will"});
        let t = settle(&pool, "s", &req, Some(answer)).await;
        assert_eq!(t.as_deref(), Some("House Inheritance in a Will"));
        assert_eq!(name(&pool).await, "House Inheritance in a Will");
        assert!(prepare(&pool, "s", None).await.is_none(), "once per chat");
        let meta = sessions::get_session_metadata(&pool, "s")
            .await
            .unwrap()
            .unwrap();
        assert!(
            meta.contains("/x"),
            "the rest of the metadata stays: {meta}"
        );
    }

    #[tokio::test]
    async fn a_second_look_can_keep_the_title() {
        let pool = chat(&["Plan a trip to the lake"]).await;
        let req = prepare(&pool, "s", None).await.unwrap();
        settle(&pool, "s", &req, None).await;
        assert_eq!(name(&pool).await, "Plan a trip to the lake", "the fallback");
        say(&pool, "In May").await;
        say(&pool, "By train").await;
        let req = prepare(&pool, "s", None).await.unwrap();
        let t = settle(
            &pool,
            "s",
            &req,
            Some(json!({"fits": true, "title": "Something else"})),
        )
        .await;
        assert_eq!(
            (t, name(&pool).await.as_str()),
            (None, "Plan a trip to the lake")
        );
        assert!(prepare(&pool, "s", None).await.is_none());
    }

    #[tokio::test]
    async fn a_name_someone_chose_is_never_replaced() {
        // Renamed to anything, even while a second look was under way.
        let pool = chat(&["One", "Two", "Three"]).await;
        let req = prepare(&pool, "s", None).await.unwrap();
        settle(&pool, "s", &req, Some(json!({"title": "Counting"}))).await;
        let look = prepare(&pool, "s", None).await.unwrap();
        sessions::update_session_name_for_app(&pool, "s", "My chat", "a")
            .await
            .unwrap();
        let answer = json!({"fits": false, "title": "Counting to Three"});
        assert!(settle(&pool, "s", &look, Some(answer.clone()))
            .await
            .is_none());
        assert_eq!(name(&pool).await, "My chat");
        assert!(prepare(&pool, "s", None).await.is_none());
        // Renamed to the very same words: still the user's from then on.
        let pool = chat(&["One", "Two", "Three"]).await;
        let req = prepare(&pool, "s", None).await.unwrap();
        settle(&pool, "s", &req, Some(json!({"title": "Counting"}))).await;
        sessions::update_session_name_for_app(&pool, "s", "Counting", "a")
            .await
            .unwrap();
        assert!(prepare(&pool, "s", None).await.is_none());
        // Named before any record existed.
        let pool = chat(&["One", "Two", "Three"]).await;
        sqlx::query("UPDATE sessions SET name = 'Old'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(prepare(&pool, "s", None).await.is_none());
    }

    #[tokio::test]
    async fn a_run_is_titled_from_its_source_and_left_alone() {
        let pool = chat(&["/critique", "Thanks", "And the ending?"]).await;
        let req = prepare(&pool, "s", Some("An essay on tides"))
            .await
            .unwrap();
        settle(
            &pool,
            "s",
            &req,
            Some(json!({"title": "Critique of a Tides Essay"})),
        )
        .await;
        assert_eq!(name(&pool).await, "Critique of a Tides Essay");
        assert!(prepare(&pool, "s", None).await.is_none());
    }
}

//! Searching and reading, one service and one account at a time.
//!
//! Google's replies are large (five files came to 40 KB in the trial), so
//! what leaves here is a short [`Item`] or the text of one thing. Which
//! accounts and services a model may use is decided before this is called.

use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use base64::Engine;
use serde_json::{json, Value};

use crate::client::{Call, Client, Error, Failure, Reply, Service};
use crate::write::DRAFT;
use crate::Secret;

/// The most results one service gives for one account.
pub const MAX_RESULTS: usize = 5;
const MAX_AGENDA: usize = 50;
/// Tasks have no search of their own: this many open ones are looked through.
const TASKS_LOOKED_THROUGH: usize = 100;
const EXTRACT_CHARS: usize = 220;

/// One result: enough to choose by.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Item {
    /// Google's id, for [`read`]. Empty for a contact, which is all here.
    pub id: String,
    pub title: String,
    pub who: String,
    pub when: String,
    pub extract: String,
    pub link: String,
}

/// One thing in full.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Document {
    pub title: String,
    pub text: String,
    pub link: String,
}

/// What a file turned out to be.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Text(Document),
    /// Not one Google turns into text: the file itself.
    File {
        name: String,
        bytes: Vec<u8>,
        link: String,
    },
}

/// A day, `YYYY-MM-DD`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Day(String);

impl Day {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let parts: Vec<&str> = text.split('-').collect();
        let [y, m, d] = parts[..] else { return None };
        let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
        let fits = digits(y, 4)
            && digits(m, 2)
            && digits(d, 2)
            && (1..=12).contains(&m.parse::<u32>().ok()?)
            && (1..=31).contains(&d.parse::<u32>().ok()?);
        fits.then(|| Self(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub words: String,
    /// From this day on.
    pub after: Option<Day>,
    /// Up to, and not with, this day.
    pub before: Option<Day>,
}

/// Why there is no answer from one service.
#[derive(Debug, thiserror::Error)]
pub enum Problem {
    #[error(transparent)]
    Call(#[from] Error),
    /// Google's own sentence.
    #[error("{0}")]
    Refused(String),
    #[error("Google wants to ask first, which it should not for reading")]
    Asks,
}

pub(crate) async fn call(
    client: &Client,
    token: &Secret,
    service: Service,
    tool: &str,
    args: Value,
    timeout: Duration,
) -> Result<(Value, String), Problem> {
    match client
        .call(token, &Call::new(service, tool, args), timeout)
        .await?
    {
        Reply::Done(r) => match r.failure {
            None => Ok((r.data(), r.text)),
            Some(Failure::Denied | Failure::BlockedByAdmin | Failure::Other) => {
                Err(Problem::Refused(r.text))
            }
        },
        Reply::Asks(_) | Reply::AsksSomethingElse => Err(Problem::Asks),
    }
}

/// Search one service.
pub async fn search(
    client: &Client,
    token: &Secret,
    service: Service,
    query: &Query,
    timeout: Duration,
) -> Result<Vec<Item>, Problem> {
    let (tool, args) = search_call(service, query);
    let (data, _) = call(client, token, service, tool, args, timeout).await?;
    Ok(items(service, &data, query))
}

/// One small call, to learn whether a service really answers: it may be
/// switched off in the client's Google project, or by an administrator.
pub async fn check(
    client: &Client,
    token: &Secret,
    service: Service,
    timeout: Duration,
) -> Result<(), Problem> {
    let (tool, args) = match service {
        Service::Gmail => (
            "search_threads",
            json!({"pageSize": 1, "view": "THREAD_VIEW_IDS_ONLY"}),
        ),
        Service::Drive => (
            "list_recent_files",
            json!({"pageSize": 1, "excludeContentSnippets": true}),
        ),
        Service::Calendar => ("list_events", json!({"pageSize": 1})),
        Service::Tasks => ("list_tasks", json!({"pageSize": 1})),
        Service::Contacts => ("search_contacts", json!({"query": "a", "maxResults": 1})),
    };
    call(client, token, service, tool, args, timeout)
        .await
        .map(|_| ())
}

fn search_call(service: Service, q: &Query) -> (&'static str, Value) {
    let words = q.words.trim();
    match service {
        Service::Gmail => {
            let mut text = if words.contains(" OR ") && (q.after.is_some() || q.before.is_some()) {
                format!("({words})")
            } else {
                words.to_string()
            };
            for (name, day) in [("after", &q.after), ("before", &q.before)] {
                if let Some(d) = day {
                    text.push_str(&format!(" {name}:{}", d.0.replace('-', "/")));
                }
            }
            (
                "search_threads",
                json!({
                    "query": text.trim(),
                    "pageSize": MAX_RESULTS,
                    "view": "THREAD_VIEW_SUMMARY",
                }),
            )
        }
        Service::Drive => {
            let mut parts = Vec::new();
            if !words.is_empty() {
                let quoted = words.replace('\\', "\\\\").replace('\'', "\\'");
                parts.push(format!("fullText contains '{quoted}'"));
            }
            for (op, day) in [(">=", &q.after), ("<", &q.before)] {
                if let Some(d) = day {
                    parts.push(format!("modifiedTime {op} '{}T00:00:00Z'", d.0));
                }
            }
            (
                "search_files",
                json!({
                    "query": parts.join(" and "),
                    "pageSize": MAX_RESULTS,
                    "snippetVerbosity": "BRIEF",
                }),
            )
        }
        // Google's own search knows meanings but no dates; the list knows
        // dates but only exact words.
        Service::Calendar if q.after.is_none() && q.before.is_none() && !words.is_empty() => (
            "search_events",
            json!({"query": words, "pageSize": MAX_RESULTS}),
        ),
        Service::Calendar => {
            let mut args = json!({"pageSize": MAX_RESULTS, "orderBy": "startTime"});
            if !words.is_empty() {
                args["fullText"] = json!(words);
            }
            for (name, day) in [("startTime", &q.after), ("endTime", &q.before)] {
                if let Some(d) = day {
                    args[name] = json!(format!("{}T00:00:00", d.0));
                }
            }
            ("list_events", args)
        }
        Service::Tasks => (
            "list_tasks",
            json!({"pageSize": TASKS_LOOKED_THROUGH, "filter": {"state": "ALL"}}),
        ),
        Service::Contacts => (
            "search_contacts",
            json!({"query": words, "maxResults": MAX_RESULTS}),
        ),
    }
}

fn items(service: Service, data: &Value, query: &Query) -> Vec<Item> {
    let list = |name: &str| data[name].as_array().cloned().unwrap_or_default();
    let all: Vec<Item> = match service {
        Service::Gmail => list("threads").iter().map(mail_item).collect(),
        Service::Drive => list("files").iter().map(file_item).collect(),
        Service::Calendar => list("events").iter().map(event_item).collect(),
        Service::Tasks => list("tasks")
            .iter()
            .filter(|t| task_matches(t, query))
            .map(task_item)
            .collect(),
        Service::Contacts => list("results")
            .iter()
            .map(|c| Item {
                title: text(c, "name"),
                who: text(c, "email"),
                ..Item::default()
            })
            .collect(),
    };
    all.into_iter().take(MAX_RESULTS).collect()
}

/// Events and dated tasks between two moments, for an agenda. Each with the
/// text it is sorted by.
pub async fn events(
    client: &Client,
    token: &Secret,
    from: &str,
    to: &str,
    timeout: Duration,
) -> Result<Vec<(String, Item)>, Problem> {
    let args = json!({
        "startTime": from, "endTime": to, "orderBy": "startTime", "pageSize": MAX_AGENDA,
    });
    let (data, _) = call(
        client,
        token,
        Service::Calendar,
        "list_events",
        args,
        timeout,
    )
    .await?;
    Ok(data["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| (moment(&e["start"]), event_item(e)))
        .collect())
}

/// Open tasks scheduled from `first` to `last`, both included.
pub async fn tasks(
    client: &Client,
    token: &Secret,
    first: &Day,
    last: &Day,
    timeout: Duration,
) -> Result<Vec<(String, Item)>, Problem> {
    let args = json!({
        "pageSize": MAX_AGENDA,
        "filter": {"timeFilter": {
            "property": "SCHEDULED_TIME", "startDate": first.0, "endDate": last.0,
        }},
    });
    let (data, _) = call(client, token, Service::Tasks, "list_tasks", args, timeout).await?;
    Ok(data["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| (task_when(t), task_item(t)))
        .collect())
}

/// One thing in full, by the id a search gave.
pub async fn read(
    client: &Client,
    token: &Secret,
    service: Service,
    id: &str,
    timeout: Duration,
) -> Result<Content, Problem> {
    let run = |tool: &'static str, args: Value| call(client, token, service, tool, args, timeout);
    Ok(Content::Text(match service {
        Service::Gmail if id.starts_with(DRAFT) => {
            let args = json!({"draftId": &id[DRAFT.len()..], "messageFormat": "PLAIN_TEXT"});
            let draft = run("get_draft", args).await?.0;
            thread(&json!({"messages": [draft], "viewUrl": draft["viewUrl"]}))
        }
        Service::Gmail => thread(
            &run(
                "get_thread",
                json!({"threadId": id, "messageFormat": "PLAIN_TEXT"}),
            )
            .await?
            .0,
        ),
        Service::Calendar => event(&run("get_event", json!({"eventId": id})).await?.0),
        Service::Tasks => task(&run("get_task", json!({"taskId": id})).await?.0),
        Service::Drive => return file(client, token, id, timeout).await,
        Service::Contacts => {
            return Err(Problem::Refused(
                "a contact is complete in the search result".into(),
            ))
        }
    }))
}

async fn file(
    client: &Client,
    token: &Secret,
    id: &str,
    timeout: Duration,
) -> Result<Content, Problem> {
    let run =
        |tool: &'static str, args: Value| call(client, token, Service::Drive, tool, args, timeout);
    match run("read_file_content", json!({"fileId": id})).await {
        Ok((v, _)) if !text(&v, "fileContent").trim().is_empty() => {
            return Ok(Content::Text(Document {
                title: text(&v, "title"),
                text: text(&v, "fileContent"),
                link: text(&v, "viewUrl"),
            }))
        }
        // No text for this kind of file: fetch the file itself.
        Ok(_) | Err(Problem::Refused(_)) => {}
        Err(e) => return Err(e),
    }
    let (about, _) = run(
        "get_file_metadata",
        json!({"fileId": id, "excludeContentSnippets": true}),
    )
    .await?;
    let (data, plain) = run("download_file_content", json!({"fileId": id})).await?;
    let bytes = encoded(&data, &plain)
        .ok_or_else(|| Problem::Refused("the file's contents did not arrive".into()))?;
    Ok(Content::File {
        name: text(&about, "title"),
        bytes,
        link: text(&about, "viewUrl"),
    })
}

/// The Base64 in a download. Google publishes no format for this reply, so it
/// is found by what it is: the longest text in it that decodes.
fn encoded(data: &Value, plain: &str) -> Option<Vec<u8>> {
    fn strings<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
        match v {
            Value::String(s) => out.push(s),
            Value::Array(l) => l.iter().for_each(|v| strings(v, out)),
            Value::Object(m) => m.values().for_each(|v| strings(v, out)),
            _ => {}
        }
    }
    let mut all = Vec::new();
    strings(data, &mut all);
    if data.is_null() {
        all.push(plain.trim());
    }
    all.sort_by_key(|s| std::cmp::Reverse(s.len()));
    all.into_iter()
        .filter(|s| s.len() >= 8)
        .find_map(|s| STANDARD.decode(s).or_else(|_| URL_SAFE.decode(s)).ok())
}

// ---------------------------------------------------------------------------
// Google's shapes

pub(crate) fn text(v: &Value, name: &str) -> String {
    v[name].as_str().unwrap_or_default().to_string()
}

/// One line, entities decoded, cut at a word.
fn extract(raw: &str) -> String {
    let line = plain(raw).split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= EXTRACT_CHARS {
        return line;
    }
    let cut: String = line.chars().take(EXTRACT_CHARS).collect();
    format!("{}…", cut.rsplit_once(' ').map_or(cut.as_str(), |(a, _)| a))
}

/// Text from what may be HTML: tags dropped, the usual entities decoded.
fn plain(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        // Neither `a < b` nor `<ana@example.com>` is a tag.
        let name: String = tail[1..]
            .trim_start_matches(['/', '!'])
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_lowercase();
        let after = tail[1..].trim_start_matches(['/', '!'])[name.len()..]
            .chars()
            .next();
        let is_tag = !name.is_empty() && after.is_some_and(|c| " \t\r\n/>".contains(c));
        match tail.find('>').filter(|_| is_tag) {
            Some(end) => {
                if ["br", "p", "div", "li", "tr"].contains(&name.as_str()) {
                    out.push('\n');
                }
                rest = &tail[end + 1..];
            }
            None => {
                out.push('<');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    for (code, c) in [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&nbsp;", " "),
        ("&amp;", "&"),
    ] {
        out = out.replace(code, c);
    }
    out
}

/// "Ana Li <ana@example.com>", with the name the message gives.
fn person(message: &Value, address: &str) -> String {
    let name = message["addressDisplayNames"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|n| n["emailAddress"].as_str() == Some(address))
        .and_then(|n| n["displayName"].as_str())
        .filter(|n| !n.is_empty() && *n != address);
    match name {
        Some(n) => format!("{n} <{address}>"),
        None => address.to_string(),
    }
}

fn people(message: &Value, field: &str) -> String {
    message[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|a| person(message, a))
        .collect::<Vec<_>>()
        .join(", ")
}

fn mail_item(thread: &Value) -> Item {
    // The newest message stands for the thread.
    let last = thread["messages"]
        .as_array()
        .and_then(|m| m.last())
        .cloned()
        .unwrap_or(Value::Null);
    let count = thread["messageCount"].as_u64().unwrap_or(1);
    let subject = match text(&last, "subject") {
        s if s.trim().is_empty() => "(no subject)".to_string(),
        s => s,
    };
    Item {
        id: text(thread, "id"),
        title: if count > 1 {
            format!("{subject} ({count} messages)")
        } else {
            subject
        },
        who: person(&last, last["sender"].as_str().unwrap_or_default()),
        when: text(&last, "date"),
        extract: extract(&text(&last, "snippet")),
        link: [thread, &last]
            .iter()
            .map(|v| text(v, "viewUrl"))
            .find(|u| !u.is_empty())
            .unwrap_or_default(),
    }
}

fn thread(v: &Value) -> Document {
    let messages = v["messages"].as_array().cloned().unwrap_or_default();
    let mut out = String::new();
    for m in &messages {
        let mut head = vec![format!(
            "From: {}",
            person(m, m["sender"].as_str().unwrap_or_default())
        )];
        for (label, field) in [("To", "toRecipients"), ("Cc", "ccRecipients")] {
            let list = people(m, field);
            if !list.is_empty() {
                head.push(format!("{label}: {list}"));
            }
        }
        head.push(format!("Date: {}", text(m, "date")));
        let files: Vec<&str> = m["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["filename"].as_str())
            .filter(|n| !n.is_empty())
            .collect();
        if !files.is_empty() {
            head.push(format!(
                "Attachments (not readable here): {}",
                files.join(", ")
            ));
        }
        let body = match text(m, "plaintextBody") {
            b if b.trim().is_empty() => plain(&text(m, "snippet")),
            b => b,
        };
        if !out.is_empty() {
            out.push_str("\n\n---\n\n");
        }
        out.push_str(&head.join("\n"));
        out.push_str("\n\n");
        out.push_str(body.trim());
    }
    Document {
        title: messages
            .first()
            .map(|m| text(m, "subject"))
            .unwrap_or_default(),
        text: out,
        link: text(v, "viewUrl"),
    }
}

fn file_item(f: &Value) -> Item {
    Item {
        id: text(f, "id"),
        title: format!("{} ({})", text(f, "title"), file_kind(&text(f, "mimeType"))),
        who: text(f, "owner"),
        when: text(f, "modifiedTime"),
        extract: extract(&text(f, "contentSnippet")),
        link: text(f, "viewUrl"),
    }
}

fn file_kind(mime: &str) -> String {
    if let Some(own) = mime.strip_prefix("application/vnd.google-apps.") {
        return match own {
            "document" => "Google Doc",
            "spreadsheet" => "Google Sheet",
            "presentation" => "Google Slides",
            other => other,
        }
        .to_string();
    }
    match mime {
        "application/pdf" => "PDF".into(),
        m if m.contains("wordprocessingml") || m == "application/msword" => "Word".into(),
        m if m.contains("spreadsheetml") || m == "application/vnd.ms-excel" => "Excel".into(),
        m if m.contains("presentationml") => "PowerPoint".into(),
        "" => "file".into(),
        m => m.to_string(),
    }
}

fn moment(v: &Value) -> String {
    match text(v, "dateTime") {
        t if t.is_empty() => text(v, "date"),
        t => t,
    }
}

pub(crate) fn event_when(e: &Value) -> String {
    let (start, end) = (moment(&e["start"]), moment(&e["end"]));
    match e["start"]["date"].as_str() {
        // The end day of an all-day event is the day after.
        Some(day) if text(&e["start"], "dateTime").is_empty() => {
            format!("{day}, all day (until {end}, not included)")
        }
        _ if end.is_empty() => start,
        _ => format!("{start} to {end}"),
    }
}

fn guests(e: &Value) -> String {
    e["attendees"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["self"] != true && a["resource"] != true)
        .map(
            |a| match a["displayName"].as_str().filter(|n| !n.is_empty()) {
                Some(n) => format!("{n} <{}>", text(a, "email")),
                None => text(a, "email"),
            },
        )
        .collect::<Vec<_>>()
        .join(", ")
}

fn event_item(e: &Value) -> Item {
    let mut extract_of = text(e, "location");
    let about = text(e, "description");
    if !about.is_empty() {
        if !extract_of.is_empty() {
            extract_of.push_str(". ");
        }
        extract_of.push_str(&about);
    }
    Item {
        id: text(e, "id"),
        title: match text(e, "summary") {
            s if s.is_empty() => "(no title)".into(),
            s => s,
        },
        who: extract(&guests(e)),
        when: event_when(e),
        extract: extract(&extract_of),
        link: text(e, "htmlLink"),
    }
}

fn event(e: &Value) -> Document {
    let mut lines = vec![format!("When: {}", event_when(e))];
    for (label, value) in [
        ("Where", text(e, "location")),
        ("Organizer", text(&e["organizer"], "email")),
        ("Guests", guests(e)),
        (
            "Video call",
            text(&e["conferenceData"]["videoEntryPoint"], "uri"),
        ),
        ("Status", text(e, "status")),
        (
            "Repeats",
            e["recurrence"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("; "),
        ),
    ] {
        if !value.is_empty() {
            lines.push(format!("{label}: {value}"));
        }
    }
    let about = plain(&text(e, "description"));
    if !about.trim().is_empty() {
        lines.push(format!("\n{}", about.trim()));
    }
    Document {
        title: text(e, "summary"),
        text: lines.join("\n"),
        link: text(e, "htmlLink"),
    }
}

fn task_when(t: &Value) -> String {
    match (text(t, "scheduledDate"), text(t, "scheduledTime")) {
        (d, time) if !d.is_empty() && !time.is_empty() => format!("{d}T{time}"),
        (d, _) => d,
    }
}

fn task_title(t: &Value) -> String {
    let title = match text(t, "title") {
        s if s.is_empty() => "(no title)".to_string(),
        s => s,
    };
    if t["completed"] == true {
        format!("{title} (done)")
    } else {
        title
    }
}

fn task_item(t: &Value) -> Item {
    let due = text(t, "deadlineDate");
    let when = match (task_when(t), due.is_empty()) {
        (w, true) => w,
        (w, false) if w.is_empty() => format!("due {due}"),
        (w, false) => format!("{w}, due {due}"),
    };
    Item {
        id: text(t, "id"),
        title: task_title(t),
        who: String::new(),
        when,
        extract: extract(&text(t, "description")),
        link: text(t, "link"),
    }
}

fn task(t: &Value) -> Document {
    let item = task_item(t);
    let mut out = String::new();
    if !item.when.is_empty() {
        out.push_str(&format!("When: {}\n", item.when));
    }
    out.push_str(&text(t, "description"));
    Document {
        title: item.title,
        text: out.trim().to_string(),
        link: item.link,
    }
}

/// Every word is in the title or the notes, and the day fits.
fn task_matches(t: &Value, q: &Query) -> bool {
    let hay = format!("{} {}", text(t, "title"), text(t, "description")).to_lowercase();
    if !q
        .words
        .to_lowercase()
        .split_whitespace()
        .all(|w| hay.contains(w))
    {
        return false;
    }
    if q.after.is_none() && q.before.is_none() {
        return true;
    }
    [text(t, "scheduledDate"), text(t, "deadlineDate")]
        .iter()
        .filter(|d| !d.is_empty())
        .any(|d| {
            q.after.as_ref().is_none_or(|a| d.as_str() >= a.as_str())
                && q.before.as_ref().is_none_or(|b| d.as_str() < b.as_str())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Canned, FakeServer};

    const SECOND: Duration = Duration::from_secs(5);

    fn query(words: &str, after: Option<&str>, before: Option<&str>) -> Query {
        Query {
            words: words.into(),
            after: after.and_then(Day::parse),
            before: before.and_then(Day::parse),
        }
    }

    fn done(data: Value) -> Canned {
        Canned::json(
            200,
            json!({"jsonrpc": "2.0", "id": 1, "result": {
                "resultType": "complete", "structuredContent": data,
                "content": [{"type": "text", "text": "…"}],
            }}),
        )
    }

    fn refused(why: &str) -> Canned {
        Canned::json(
            200,
            json!({"jsonrpc": "2.0", "id": 1, "result": {
                "resultType": "complete", "isError": true,
                "content": [{"type": "text", "text": why}],
            }}),
        )
    }

    fn client(server: &FakeServer) -> Client {
        let mut c = Client::new("Kitty", "1", None).unwrap();
        c.endpoint = Some(server.url("/mcp/v1"));
        c
    }

    #[test]
    fn days_are_days() {
        assert!(Day::parse(" 2026-12-31 ").is_some());
        for bad in [
            "2026-13-01",
            "2026-1-1",
            "tomorrow",
            "2026-12-31' or '1'='1",
            "",
        ] {
            assert!(Day::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn each_service_gets_its_own_query() {
        let q = query("budget", Some("2026-12-01"), Some("2027-01-01"));
        let args = |s, q: &Query| search_call(s, q).1;
        assert_eq!(
            args(Service::Gmail, &q)["query"],
            "budget after:2026/12/01 before:2027/01/01"
        );
        assert_eq!(
            args(
                Service::Gmail,
                &query("from:a OR from:b", Some("2026-12-01"), None)
            )["query"],
            "(from:a OR from:b) after:2026/12/01"
        );
        assert_eq!(
            args(Service::Drive, &q)["query"],
            "fullText contains 'budget' and modifiedTime >= '2026-12-01T00:00:00Z' \
             and modifiedTime < '2027-01-01T00:00:00Z'"
        );
        // A quote in the words cannot end the text it is in.
        assert_eq!(
            args(Service::Drive, &query(r"Ana's \ plan", None, None))["query"],
            r"fullText contains 'Ana\'s \\ plan'"
        );
        assert_eq!(search_call(Service::Calendar, &q).0, "list_events");
        assert_eq!(
            args(Service::Calendar, &q)["startTime"],
            "2026-12-01T00:00:00"
        );
        assert_eq!(
            search_call(Service::Calendar, &query("budget", None, None)).0,
            "search_events"
        );
    }

    #[tokio::test]
    async fn a_mail_search_comes_back_short() {
        let server = FakeServer::start(vec![done(json!({"threads": [{
            "id": "t1", "messageCount": 3, "viewUrl": "https://mail/t1",
            "messages": [{
                "subject": "Plans", "sender": "ana@example.com", "date": "2026-12-30T10:00:00Z",
                "snippet": "Let&#39;s   meet &amp; talk ".to_string() + &"word ".repeat(100),
                "addressDisplayNames": [{"emailAddress": "ana@example.com", "displayName": "Ana"}],
            }],
        }]}))])
        .await;
        let found = search(
            &client(&server),
            &Secret::new("t"),
            Service::Gmail,
            &query("plans", None, None),
            SECOND,
        )
        .await
        .unwrap();
        let item = &found[0];
        assert_eq!(item.id, "t1");
        assert_eq!(item.title, "Plans (3 messages)");
        assert_eq!(item.who, "Ana <ana@example.com>");
        assert!(item.extract.starts_with("Let's meet & talk word"));
        assert!(item.extract.chars().count() <= EXTRACT_CHARS + 1);
    }

    #[test]
    fn tasks_are_searched_here() {
        let data = json!({"tasks": [
            {"id": "1", "title": "Call the Bank", "scheduledDate": "2026-12-31"},
            {"id": "2", "title": "Call Ana", "description": "about the bank", "completed": true},
            {"id": "3", "title": "Shop"},
        ]});
        let ids = |q: &Query| -> Vec<String> {
            items(Service::Tasks, &data, q)
                .into_iter()
                .map(|i| i.id)
                .collect()
        };
        assert_eq!(ids(&query("bank call", None, None)), ["1", "2"]);
        assert_eq!(ids(&query("", Some("2026-12-31"), None)), ["1"]);
        assert!(ids(&query("", None, Some("2026-12-31"))).is_empty());
        assert_eq!(
            items(Service::Tasks, &data, &query("ana", None, None))[0].title,
            "Call Ana (done)"
        );
    }

    #[tokio::test]
    async fn a_thread_reads_in_order_with_its_people() {
        let server = FakeServer::start(vec![done(json!({
            "id": "t1", "viewUrl": "https://mail/t1", "messages": [
                {"subject": "Plans", "sender": "ana@example.com", "toRecipients": ["me@example.com"],
                 "date": "d1", "plaintextBody": "First.\n",
                 "attachments": [{"filename": "a.pdf"}]},
                {"subject": "Re: Plans", "sender": "me@example.com", "date": "d2", "plaintextBody": "Second."},
            ],
        }))])
        .await;
        let Content::Text(doc) = read(
            &client(&server),
            &Secret::new("t"),
            Service::Gmail,
            "t1",
            SECOND,
        )
        .await
        .unwrap() else {
            panic!("expected text");
        };
        assert_eq!(doc.title, "Plans");
        assert!(doc.text.contains("To: me@example.com"));
        assert!(doc.text.contains("Attachments (not readable here): a.pdf"));
        assert!(doc.text.find("First.").unwrap() < doc.text.find("Second.").unwrap());
    }

    #[tokio::test]
    async fn a_file_google_cannot_read_is_fetched() {
        let bytes = b"hello, this is a file".to_vec();
        for download in [
            json!({"content": STANDARD.encode(&bytes), "mimeType": "text/x-log"}),
            json!({"file": {"data": STANDARD.encode(&bytes)}}),
        ] {
            let server = FakeServer::start(vec![
                refused("unsupported mime type"),
                done(json!({"title": "notes.log", "viewUrl": "https://drive/1"})),
                done(download),
            ])
            .await;
            let got = read(
                &client(&server),
                &Secret::new("t"),
                Service::Drive,
                "1",
                SECOND,
            )
            .await
            .unwrap();
            assert_eq!(
                got,
                Content::File {
                    name: "notes.log".into(),
                    bytes: bytes.clone(),
                    link: "https://drive/1".into()
                }
            );
        }
    }

    #[tokio::test]
    async fn googles_reason_is_kept() {
        let server = FakeServer::start(vec![refused("Calendar is off for you.")]).await;
        let e = search(
            &client(&server),
            &Secret::new("t"),
            Service::Calendar,
            &query("x", None, None),
            SECOND,
        )
        .await
        .unwrap_err();
        assert_eq!(e.to_string(), "Calendar is off for you.");
    }

    #[test]
    fn an_event_says_when_and_with_whom() {
        let e = json!({
            "id": "e", "summary": "Review", "location": "Room 1",
            "description": "<p>Bring <b>notes</b></p>if a < b",
            "start": {"dateTime": "2027-01-04T10:00:00-05:00"},
            "end": {"dateTime": "2027-01-04T11:00:00-05:00"},
            "attendees": [
                {"email": "me@example.com", "self": true},
                {"email": "ana@example.com", "displayName": "Ana"},
            ],
        });
        let item = event_item(&e);
        assert_eq!(
            item.when,
            "2027-01-04T10:00:00-05:00 to 2027-01-04T11:00:00-05:00"
        );
        assert_eq!(item.who, "Ana <ana@example.com>");
        assert_eq!(item.extract, "Room 1. Bring notes if a < b");
        assert!(event(&e).text.contains("Where: Room 1"));
        let day = json!({"start": {"date": "2027-01-04"}, "end": {"date": "2027-01-05"}});
        assert!(event_when(&day).starts_with("2027-01-04, all day"));
    }
}

//! Searching and reading, one service and one account at a time.
//!
//! Google's replies are large (five files came to 40 KB in the trial), so
//! what leaves here is a short [`Item`] or the text of one thing. Which
//! accounts and services a model may use is decided before this is called.

use std::time::Duration;

use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::{json, Value};

use crate::client::{Call, Client, Error, Failure, Reply, Service};
use crate::write::{one_line, DRAFT};
use crate::Secret;

/// The most results one service gives for one account.
pub const MAX_RESULTS: usize = 5;
/// The most events, or tasks, an agenda takes from one account.
pub const MAX_AGENDA: usize = 50;
/// Tasks have no search of their own: this many open ones are looked through,
/// and as many of all.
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
            && (1..=days_in(y.parse().ok()?, m.parse().ok()?)).contains(&d.parse::<u32>().ok()?);
        fits.then(|| Self(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The same day `years` later, or earlier; 28 February for a leap day.
    fn years_on(&self, years: i32) -> Self {
        let number = |r: std::ops::Range<usize>| self.0[r].parse::<u32>().unwrap_or(1);
        let (y, m, d) = (number(0..4), number(5..7), number(8..10));
        let y = y.saturating_add_signed(years).min(9999);
        Self(format!("{y:04}-{m:02}-{:02}", d.min(days_in(y, m))))
    }
}

fn day_before(day: &str) -> Option<String> {
    let day = Day::parse(day)?.0;
    let part = |r: std::ops::Range<usize>| day[r].parse::<u32>().ok();
    let (y, m, d) = (part(0..4)?, part(5..7)?, part(8..10)?);
    let (y, m, d) = match (m, d) {
        (1, 1) => (y.checked_sub(1)?, 12, 31),
        (m, 1) => (y, m - 1, days_in(y, m - 1)),
        (m, d) => (y, m, d - 1),
    };
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

/// None for a month there is not.
fn days_in(year: u32, month: u32) -> u32 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => 0,
    }
}

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub words: String,
    /// From this day on.
    pub after: Option<Day>,
    /// Up to, and not with, this day.
    pub before: Option<Day>,
    /// Mail outside the inbox too: archived and sent, never spam or trash.
    pub all_mail: bool,
    /// Drive files by when they last changed, not by how well they match.
    pub newest_first: bool,
    /// The day it is, for a calendar search with one end left open.
    pub today: Option<Day>,
}

impl Query {
    /// Whether mail is looked for in the inbox alone: so, unless the query
    /// itself says where.
    fn inbox_only(&self) -> bool {
        !self.all_mail && !names_a_place(&self.words)
    }

    /// The days a calendar search covers. Google fills in an end left open
    /// with now, or with a week after the start, so both are always given: a
    /// year past the day that was named, or past today if that is further.
    fn calendar_days(&self) -> Option<(Day, Day)> {
        let today = self.today.as_ref();
        match (&self.after, &self.before) {
            (Some(a), Some(b)) => Some((a.clone(), b.clone())),
            (Some(a), None) => Some((a.clone(), today.map_or(a, |t| t.max(a)).years_on(1))),
            (None, Some(b)) => Some((today.map_or(b, |t| t.min(b)).years_on(-1), b.clone())),
            (None, None) => None,
        }
    }

    /// What a search of `service` that found nothing did not cover.
    pub fn left_out(&self, service: Service) -> Option<String> {
        match service {
            Service::Gmail if self.inbox_only() => Some(
                "Only the inbox was searched: set `all_mail` for archived and sent mail too."
                    .into(),
            ),
            Service::Calendar => Some(match self.calendar_days() {
                Some((from, to)) => format!(
                    "Only the main calendar was searched, from {} up to {}.",
                    from.0, to.0
                ),
                None => "Only the main calendar was searched.".into(),
            }),
            _ => None,
        }
    }
}

/// Whether a Gmail query says where to look. `from:me` does: what the user
/// sent is not in the inbox.
fn names_a_place(words: &str) -> bool {
    // What is in quotes is text to find.
    let outside: String = words.split('"').step_by(2).collect::<Vec<_>>().join(" ");
    outside
        .to_lowercase()
        .split(|c: char| c.is_whitespace() || "(){}".contains(c))
        .map(|w| w.trim_start_matches(['-', '+']))
        .any(|w| {
            w == "from:me"
                || ["in:", "label:", "rfc822msgid:", "is:snoozed"]
                    .iter()
                    .any(|p| w.starts_with(p))
        })
}

/// The id in the web address of a Drive file or a Google Doc, Sheet or the
/// like. `None` for any other text.
pub fn drive_id(link: &str) -> Option<String> {
    let link = link.trim();
    let url = match url::Url::parse(link) {
        Ok(u) => u,
        Err(_) => url::Url::parse(&format!("https://{link}")).ok()?,
    };
    if !matches!(url.scheme(), "https" | "http")
        || !matches!(url.host_str(), Some("docs.google.com" | "drive.google.com"))
    {
        return None;
    }
    let parts: Vec<&str> = url.path_segments()?.collect();
    let in_path = parts
        .windows(2)
        .find(|w| matches!(w[0], "d" | "folders"))
        .map(|w| w[1].to_string());
    in_path
        .or_else(|| {
            url.query_pairs()
                .find(|(k, _)| k == "id")
                .map(|(_, v)| v.into_owned())
        })
        // `/d/e/…` is a published copy, which has no id of the file.
        .filter(|id| {
            id.len() >= 10
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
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
            None => Ok(r.into_data()),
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
    let all = call(client, token, service, tool, args, timeout);
    if service != Service::Tasks {
        return Ok(items(service, &all.await?.0, query));
    }
    // The open ones by themselves too: many done ones would hide them.
    let args = json!({"pageSize": TASKS_LOOKED_THROUGH});
    let open = call(client, token, service, tool, args, timeout);
    let (open, all) = tokio::join!(open, all);
    let mut found = items(service, &open?.0, query);
    for item in items(service, &all?.0, query) {
        if !found.iter().any(|f| f.id == item.id) {
            found.push(item);
        }
    }
    found.truncate(MAX_RESULTS);
    Ok(found)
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
            let inbox = q.inbox_only();
            let more = inbox || q.after.is_some() || q.before.is_some();
            let mut text = if words.contains(" OR ") && more {
                format!("({words})")
            } else {
                words.to_string()
            };
            if inbox {
                text.push_str(" in:inbox");
            }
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
            if parts.is_empty() {
                parts.push("trashed = false".to_string());
            }
            let mut args = json!({
                "query": parts.join(" and "),
                "pageSize": MAX_RESULTS,
                "snippetVerbosity": "BRIEF",
            });
            // With no words there is nothing for a file to match well.
            if q.newest_first || words.is_empty() {
                args["orderBy"] = json!("modifiedTime desc");
            }
            ("search_files", args)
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
            if let Some((from, to)) = q.calendar_days() {
                args["startTime"] = json!(format!("{}T00:00:00", from.0));
                args["endTime"] = json!(format!("{}T00:00:00", to.0));
            }
            // Before a day: those nearest to it, not the oldest.
            if q.after.is_none() && q.before.is_some() {
                args["orderBy"] = json!("startTimeDesc");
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
    all.into_iter().take(MAX_RESULTS).map(clean).collect()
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
        .map(|e| (moment(&e["start"]), clean(event_item(e))))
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
        .map(|t| (task_when(t), clean(task_item(t))))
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
    let no_text = match run("read_file_content", json!({"fileId": id})).await {
        Ok((v, _)) if !text(&v, "fileContent").trim().is_empty() => {
            return Ok(Content::Text(Document {
                title: text(&v, "title"),
                text: text(&v, "fileContent"),
                link: text(&v, "viewUrl"),
            }))
        }
        Ok(_) => None,
        Err(Problem::Refused(why)) => Some(why),
        Err(e) => return Err(e),
    };
    let (about, _) = run(
        "get_file_metadata",
        json!({"fileId": id, "excludeContentSnippets": true}),
    )
    .await?;
    // Google's own kinds are no files to fetch: this one is empty, or a form,
    // a folder or the like.
    if text(&about, "mimeType").starts_with("application/vnd.google-apps.") {
        return match no_text {
            Some(why) => Err(Problem::Refused(why)),
            None => Ok(Content::Text(Document {
                title: text(&about, "title"),
                text: "(there is no text in it)".into(),
                link: text(&about, "viewUrl"),
            })),
        };
    }
    // No text for this kind of file: fetch the file itself.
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
/// is found by what it is: a field named for contents, else the longest text
/// that decodes and is not named as something else.
fn encoded(data: &Value, plain: &str) -> Option<Vec<u8>> {
    fn strings<'a>(name: &str, v: &'a Value, out: &mut Vec<(bool, &'a str)>) {
        let name = name.to_ascii_lowercase();
        let is = |parts: &[&str]| parts.iter().any(|p| name.contains(p));
        match v {
            // What a file is called or known by can be Base64 by accident.
            Value::String(_)
                if name == "id"
                    || is(&[
                        "fileid", "driveid", "mime", "title", "name", "url", "link", "hash",
                        "checksum", "md5", "sha1", "sha256", "token", "type", "encoding", "size",
                        "length", "snippet",
                    ]) => {}
            Value::String(s) => out.push((is(&["content", "data", "base64", "blob", "bytes"]), s)),
            Value::Array(l) => l.iter().for_each(|v| strings(&name, v, out)),
            Value::Object(m) => m.iter().for_each(|(k, v)| strings(k, v, out)),
            _ => {}
        }
    }
    let mut all = Vec::new();
    strings("", data, &mut all);
    let empty = all.iter().any(|(named, s)| *named && s.is_empty());
    if data.is_null() {
        all.push((true, plain));
    }
    all.sort_by_key(|(named, s)| std::cmp::Reverse((*named, s.len())));
    all.into_iter()
        .find_map(|(named, s)| {
            let s: String = s.split_whitespace().collect();
            let s = s.trim_end_matches('=');
            // A short one counts only where contents are said to be.
            if s.is_empty() || (!named && s.len() < 8) {
                return None;
            }
            STANDARD_NO_PAD
                .decode(s)
                .or_else(|_| URL_SAFE_NO_PAD.decode(s))
                .ok()
        })
        // A file with nothing in it is a file.
        .or_else(|| empty.then(Vec::new))
}

// ---------------------------------------------------------------------------
// Google's shapes

pub(crate) fn text(v: &Value, name: &str) -> String {
    v[name].as_str().unwrap_or_default().to_string()
}

/// One line, entities decoded, cut at a word.
fn extract(raw: &str) -> String {
    shortened(one_line(&plain(raw)))
}

fn shortened(line: String) -> String {
    if line.chars().count() <= EXTRACT_CHARS {
        return line;
    }
    let cut: String = line.chars().take(EXTRACT_CHARS).collect();
    let whole_words = cut
        .rsplit_once(' ')
        .map(|(a, _)| a)
        // One long address at the end is worth more cut than left out.
        .filter(|a| a.len() * 2 > cut.len());
    format!("{}…", whole_words.unwrap_or(&cut))
}

/// Text from what may be HTML: tags dropped, the usual entities decoded.
fn plain(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        if tail.starts_with("<!--") {
            rest = tail.find("-->").map_or("", |end| &tail[end + 3..]);
            continue;
        }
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
        match tag_end(tail).filter(|_| is_tag) {
            // What is in these is for the browser, not for a reader.
            Some(end)
                if !tail.starts_with("</") && ["style", "script"].contains(&name.as_str()) =>
            {
                rest = tail
                    .match_indices("</")
                    .map(|(at, _)| &tail[at..])
                    .find(|t| {
                        t[2..]
                            .get(..name.len())
                            .is_some_and(|n| n.eq_ignore_ascii_case(&name))
                    })
                    // Never closed: then only the tag goes.
                    .unwrap_or(&tail[end + 1..]);
            }
            Some(end) => {
                match name.as_str() {
                    "br" | "p" | "div" | "li" | "tr" | "table" | "h1" | "h2" | "h3" | "h4"
                    | "h5" | "h6" | "blockquote" => out.push('\n'),
                    "td" | "th" => out.push(' '),
                    _ => {}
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
    entities(&out)
}

/// A longer one is no tag worth reading to its end.
const MAX_TAG_CHARS: usize = 8 * 1024;

/// Where the tag `text` starts with ends: a `>` inside quotes does not end it.
fn tag_end(text: &str) -> Option<usize> {
    let (mut quote, mut first) = (None, None);
    for (i, c) in text.char_indices().take(MAX_TAG_CHARS) {
        if c == '>' {
            first = first.or(Some(i));
        }
        match (quote, c) {
            (None, '>') => return Some(i),
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if q == c => quote = None,
            _ => {}
        }
    }
    // A quote nobody closed.
    first
}

/// `&amp;`, `&#39;`, `&#x27;` and the like, each decoded once.
fn entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let name = rest
            .find(';')
            .filter(|end| *end <= 10)
            .map(|end| &rest[1..end]);
        let c = name.and_then(|n| match n {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            "amp" => Some('&'),
            "mdash" => Some('\u{2014}'),
            "ndash" => Some('\u{2013}'),
            "hellip" => Some('\u{2026}'),
            "lsquo" => Some('\u{2018}'),
            "rsquo" => Some('\u{2019}'),
            "ldquo" => Some('\u{201C}'),
            "rdquo" => Some('\u{201D}'),
            "bull" => Some('\u{2022}'),
            n => {
                let n = n.strip_prefix('#')?;
                let code = match n.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => n.parse().ok()?,
                };
                char::from_u32(code)
            }
        });
        match (c, name) {
            (Some(c), Some(n)) => {
                out.push(c);
                rest = &rest[n.len() + 2..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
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

/// What a result is called, and by whom: others choose these, so nothing in
/// them may be hidden or start a line of its own.
fn clean(item: Item) -> Item {
    Item {
        title: one_line(&item.title),
        who: one_line(&item.who),
        ..item
    }
}

fn mail_item(thread: &Value) -> Item {
    // The newest message stands for the thread.
    let last = thread["messages"]
        .as_array()
        .and_then(|m| m.last())
        .cloned()
        .unwrap_or(Value::Null);
    // Google writes its larger numbers as text.
    let count = thread["messageCount"]
        .as_u64()
        .or_else(|| thread["messageCount"].as_str()?.parse().ok())
        .unwrap_or(1);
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
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "(no subject)".to_string()),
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
        m if m.contains("presentationml") || m == "application/vnd.ms-powerpoint" => {
            "PowerPoint".into()
        }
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
        // The end day of an all-day event is the day after its last.
        Some(day) if text(&e["start"], "dateTime").is_empty() => match day_before(&end) {
            Some(last) if last.as_str() > day => format!("{day} to {last}, all day"),
            _ => format!("{day}, all day"),
        },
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
        .map(named)
        .collect::<Vec<_>>()
        .join(", ")
}

fn named(person: &Value) -> String {
    let email = text(person, "email");
    match person["displayName"].as_str().filter(|n| !n.is_empty()) {
        Some(n) if *n != email => format!("{n} <{email}>"),
        _ => email,
    }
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
        // Names and addresses, no HTML.
        who: shortened(one_line(&guests(e))),
        when: event_when(e),
        extract: extract(&extract_of),
        link: text(e, "htmlLink"),
    }
}

fn event(e: &Value) -> Document {
    let mut lines = vec![format!("When: {}", event_when(e))];
    for (label, value) in [
        ("Where", text(e, "location")),
        ("Organizer", named(&e["organizer"])),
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
    use base64::engine::general_purpose::STANDARD;

    const SECOND: Duration = Duration::from_secs(5);

    fn query(words: &str, after: Option<&str>, before: Option<&str>) -> Query {
        Query {
            words: words.into(),
            after: after.and_then(Day::parse),
            before: before.and_then(Day::parse),
            today: Day::parse("2027-01-01"),
            ..Query::default()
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
        assert!(Day::parse("2028-02-29").is_some());
        for bad in [
            "2026-13-01",
            "2027-02-29",
            "2026-04-31",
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
            "budget in:inbox after:2026/12/01 before:2027/01/01"
        );
        assert_eq!(
            args(
                Service::Gmail,
                &query("from:a OR from:b", Some("2026-12-01"), None)
            )["query"],
            "(from:a OR from:b) in:inbox after:2026/12/01"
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

    #[test]
    fn mail_is_the_inbox_unless_the_query_says_where() {
        let sent = |q: &Query| search_call(Service::Gmail, q).1["query"].clone();
        for (words, whole) in [
            ("budget", "budget in:inbox"),
            ("a OR b", "(a OR b) in:inbox"),
            (
                "is:unread category:social",
                "is:unread category:social in:inbox",
            ),
            // Text to find, not a place.
            (r#""check in: noon""#, r#""check in: noon" in:inbox"#),
            ("plugin:x", "plugin:x in:inbox"),
            ("budget in:sent", "budget in:sent"),
            ("(In:Anywhere budget)", "(In:Anywhere budget)"),
            ("budget -in:archive", "budget -in:archive"),
            (r#"label:"Board Prep""#, r#"label:"Board Prep""#),
            ("from:me budget", "from:me budget"),
            ("from:melissa", "from:melissa in:inbox"),
        ] {
            assert_eq!(sent(&query(words, None, None)), whole);
        }
        let all = Query {
            all_mail: true,
            ..query("budget", None, None)
        };
        assert_eq!(sent(&all), "budget");
        assert!(all.left_out(Service::Gmail).is_none());
        let inbox = query("budget", None, None).left_out(Service::Gmail);
        assert!(inbox.unwrap().contains("all_mail"));
    }

    #[test]
    fn drive_files_come_by_match_or_newest_first() {
        let args = |q: &Query| search_call(Service::Drive, q).1;
        assert!(args(&query("budget", None, None)).get("orderBy").is_none());
        let newest = |words: &str| {
            args(&Query {
                newest_first: true,
                ..query(words, None, None)
            })
        };
        assert_eq!(newest("budget")["query"], "fullText contains 'budget'");
        assert_eq!(newest("budget")["orderBy"], "modifiedTime desc");
        assert_eq!(newest("")["query"], "trashed = false");
        let dated = args(&query("", Some("2026-12-01"), None));
        assert_eq!(dated["orderBy"], "modifiedTime desc");
    }

    #[test]
    fn a_calendar_search_has_both_ends() {
        let days = |after, before| {
            let args = search_call(Service::Calendar, &query("x", after, before)).1;
            let day = |n: &str| args[n].as_str().unwrap()[..10].to_string();
            let order = args["orderBy"].as_str().unwrap().to_string();
            (day("startTime"), day("endTime"), order)
        };
        let is = |a: &str, b: &str, o: &str| (a.to_string(), b.to_string(), o.to_string());
        assert_eq!(
            days(Some("2026-12-01"), Some("2026-12-05")),
            is("2026-12-01", "2026-12-05", "startTime")
        );
        // Long past: up to now and beyond. To come: a year from there.
        assert_eq!(
            days(Some("2020-03-01"), None),
            is("2020-03-01", "2028-01-01", "startTime")
        );
        assert_eq!(
            days(Some("2028-02-29"), None),
            is("2028-02-29", "2029-02-28", "startTime")
        );
        assert_eq!(
            days(None, Some("2026-06-01")),
            is("2025-06-01", "2026-06-01", "startTimeDesc")
        );
        assert_eq!(
            days(None, Some("2027-06-01")),
            is("2026-01-01", "2027-06-01", "startTimeDesc")
        );
    }

    #[test]
    fn a_drive_address_names_its_file() {
        const ID: &str = "1AbC-dEf_gHiJkLmNoP";
        for link in [
            "https://docs.google.com/document/d/1AbC-dEf_gHiJkLmNoP/edit?tab=t.0#heading=h.1",
            "https://docs.google.com/spreadsheets/u/1/d/1AbC-dEf_gHiJkLmNoP/edit#gid=0",
            "https://drive.google.com/file/d/1AbC-dEf_gHiJkLmNoP/view?usp=sharing",
            "https://drive.google.com/open?id=1AbC-dEf_gHiJkLmNoP",
            " docs.google.com/presentation/d/1AbC-dEf_gHiJkLmNoP ",
        ] {
            assert_eq!(drive_id(link).as_deref(), Some(ID), "{link}");
        }
        for other in [
            "drive/me/1AbC-dEf_gHiJkLmNoP",
            "gmail/me/docs.google.com/d/1AbC-dEf_gHiJkLmNoP",
            "https://docs.google.com/document/d/e/2PACX-1vQabcdef/pub",
            "https://docs.google.com.evil.example/document/d/1AbC-dEf_gHiJkLmNoP",
            "https://evil.example/d/1AbC-dEf_gHiJkLmNoP",
            "https://drive.google.com/open?id=1AbC'dEf%20gHiJkLmNoP",
            "1AbC-dEf_gHiJkLmNoP",
            "",
        ] {
            assert_eq!(drive_id(other), None, "{other}");
        }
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

    #[test]
    fn a_download_is_found_by_its_name() {
        let found = |v: Value| encoded(&v, "");
        // A tiny file next to an id and a checksum that decode too.
        assert_eq!(
            found(json!({
                "id": "1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcdefg",
                "md5Checksum": "d41d8cd98f00b204e9800998ecf8427e",
                "content": "aGk=",
            })),
            Some(b"hi".to_vec())
        );
        // Broken into lines, and without its padding.
        assert_eq!(
            found(json!({"blob": "aGVsbG8g\r\nd29ybGQ"})),
            Some(b"hello world".to_vec())
        );
        assert_eq!(found(json!({"id": "aGVsbG8gd29ybGQ="})), None);
        // What is said about the contents is not the contents.
        assert_eq!(
            found(json!({
                "content": "aGk=",
                "contentType": "application/json",
                "contentEncoding": "base64",
                "sizeBytes": "1024",
            })),
            Some(b"hi".to_vec())
        );
        // A file can be empty.
        assert_eq!(
            found(json!({"content": "", "contentType": "text/plain"})),
            Some(Vec::new())
        );
    }

    #[tokio::test]
    async fn an_empty_google_document_is_not_downloaded() {
        let server = FakeServer::start(vec![
            done(json!({"fileContent": ""})),
            done(json!({"title": "Notes", "mimeType": "application/vnd.google-apps.document"})),
        ])
        .await;
        let got = read(
            &client(&server),
            &Secret::new("t"),
            Service::Drive,
            "1",
            SECOND,
        )
        .await;
        assert!(matches!(got.unwrap(), Content::Text(d) if d.title == "Notes"));
        assert_eq!(server.requests().len(), 2);
    }

    #[test]
    fn html_becomes_what_a_reader_sees() {
        for (html, text) in [
            ("a<!-- hidden <b>note</b> -->b", "ab"),
            (
                "<style>p { color: red }</style>Hi<script>x()</script> there",
                "Hi there",
            ),
            (r#"<a title="1 > 2">link</a>"#, "link"),
            (
                "don&#8217;t &amp;lt; &#x27;now&#x27; &bogus; AT&T",
                "don\u{2019}t &lt; 'now' &bogus; AT&T",
            ),
            ("a < b <ana@example.com>", "a < b <ana@example.com>"),
            ("<STYLE>x</Style>Hi<script/> there", "Hi there"),
            (
                "<h1>Plan</h1><td>a</td><td>b</td> 1&ndash;2",
                "\nPlan\n a  b  1\u{2013}2",
            ),
        ] {
            assert_eq!(plain(html), text);
        }
        let long = format!("See https://example.com/{}", "a".repeat(600));
        assert!(extract(&long).starts_with("See https://example.com/aaa"));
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

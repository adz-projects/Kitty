//! What has to be known before something is changed: the thing as Google has it
//! now, its real name, and whether anybody but the user would notice.
//!
//! That last question is answered from Google's data alone. Neither the
//! model's arguments nor Google's own tool labels say it: `create_event` is
//! not labelled as reaching anyone, though it can invite people. Whatever
//! cannot be told counts as "others would notice".

use std::time::Duration;

use serde_json::{json, Value};

use crate::client::{Client, Error, Service};
use crate::read::{call, event_when, text, Problem};
use crate::Secret;

/// In front of a draft's id, which is not the id of its thread.
pub const DRAFT: &str = "draft:";

/// One question to Google, which changes nothing.
pub async fn look(
    client: &Client,
    token: &Secret,
    service: Service,
    tool: &'static str,
    args: Value,
    timeout: Duration,
) -> Result<Value, Problem> {
    call(client, token, service, tool, args, timeout)
        .await
        .map(|(data, _)| data)
}

/// A file with who can see it: `{"file": .., "people": ..}`.
pub async fn file(
    client: &Client,
    token: &Secret,
    id: &str,
    timeout: Duration,
) -> Result<Value, Problem> {
    let drive = |tool, args| look(client, token, Service::Drive, tool, args, timeout);
    let (file, people) = tokio::join!(
        drive(
            "get_file_metadata",
            json!({"fileId": id, "excludeContentSnippets": true, "includeRichMetadata": true}),
        ),
        drive("get_file_permissions", json!({"fileId": id})),
    );
    let file = file?;
    // Not everybody may list a file's people. Then it is not private, and
    // neither is one with more people than came.
    let people = match people {
        Ok(v) if !text(&v, "nextPageToken").is_empty() => Value::Null,
        Ok(mut v) => v["permissions"].take(),
        Err(Problem::Refused(_) | Problem::Call(Error::Forbidden(_))) => Value::Null,
        Err(e) => return Err(e),
    };
    Ok(json!({"file": file, "people": people}))
}

/// The draft of a thread, when the thread is all that is known of it.
pub async fn draft_of_thread(
    client: &Client,
    token: &Secret,
    thread: &str,
    timeout: Duration,
) -> Result<Option<String>, Problem> {
    let args = json!({"pageSize": 50});
    let found = look(client, token, Service::Gmail, "list_drafts", args, timeout).await?;
    Ok(found["drafts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["threadId"] == thread || d["id"] == thread)
        .map(|d| text(d, "id")))
}

/// Only the user has this file or folder: theirs, in no shared drive, not
/// open by link, and with nobody else on it.
pub fn file_is_private(found: &Value, me: &str) -> bool {
    let file = &found["file"];
    let Some(people) = found["people"].as_array() else {
        return false;
    };
    file["visibility"] == "PRIVATE"
        && text(file, "sharedDriveId").is_empty()
        && !people.is_empty()
        && people.iter().all(|p| {
            p["type"] == "user"
                && p["role"] == "owner"
                && same_address(&text(p, "emailAddress"), me)
        })
}

/// The user's own event with nobody else on it. A booked room counts as
/// somebody else.
pub fn event_is_private(event: &Value) -> bool {
    let alone = match &event["attendees"] {
        Value::Null => true,
        Value::Array(all) => all.iter().all(|a| a["self"] == true),
        _ => false,
    };
    alone
        // Some guests were left out of the list.
        && event["attendeesOmitted"] != true
        // Anyone who can see the calendar reads it.
        && !text(event, "visibility").eq_ignore_ascii_case("public")
        && event["organizer"]["self"] == true
}

/// A task nobody else sees: shared ones say how they are shared.
pub fn task_is_private(task: &Value) -> bool {
    !text(task, "id").is_empty() && task["assignmentInfo"].is_null()
}

pub fn same_address(a: &str, b: &str) -> bool {
    !a.trim().is_empty() && a.trim().eq_ignore_ascii_case(b.trim())
}

/// The last message of a thread somebody sent: what a reply answers.
pub fn last_message(thread: &Value) -> Option<&Value> {
    thread["messages"].as_array()?.iter().rev().find(|m| {
        !m["labelIds"]
            .as_array()
            .is_some_and(|l| l.iter().any(|l| l == "DRAFT"))
    })
}

/// Who a reply to `message` goes to: `to` and `cc`. To the sender, or, for a
/// message of the user's own, to the people it went to.
pub fn reply_to(message: &Value, me: &str, all: bool) -> (Vec<String>, Vec<String>) {
    let list = |field: &str| -> Vec<String> {
        message[field]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(bare_address)
            .filter(|a| !a.is_empty())
            .collect()
    };
    let once = |l: Vec<String>| {
        let mut out: Vec<String> = Vec::new();
        for a in l {
            if !out.iter().any(|o| same_address(o, &a)) {
                out.push(a);
            }
        }
        out
    };
    let sender = bare_address(&text(message, "sender"));
    let others = |l: Vec<String>, skip: &[String]| -> Vec<String> {
        l.into_iter()
            .filter(|a| !same_address(a, me) && !skip.iter().any(|s| same_address(s, a)))
            .collect()
    };
    let mut to = if same_address(&sender, me) {
        let all = list("toRecipients");
        match others(all.clone(), &[]) {
            // Only to the user: then the answer is too.
            l if l.is_empty() => all,
            l => l,
        }
    } else {
        // Nobody, when Google does not say who it is from.
        once(
            vec![sender.clone()]
                .into_iter()
                .filter(|a| !a.is_empty())
                .collect(),
        )
    };
    if all && !same_address(&sender, me) {
        to.extend(others(list("toRecipients"), &to));
    }
    let cc = if all {
        others(list("ccRecipients"), &to)
    } else {
        Vec::new()
    };
    (once(to), once(cc))
}

/// "ana@example.com" from "Ana Li <ana@example.com>".
pub fn bare_address(text: &str) -> String {
    let text = text.trim();
    text.rfind('<')
        .map(|a| &text[a + 1..])
        .and_then(|rest| rest.split_once('>'))
        .map_or(text, |(address, _)| address.trim())
        .to_string()
}

/// "Lunch, 2027-01-04T12:00:00-05:00 to ...", for a card and for the model.
pub fn event_name(event: &Value) -> String {
    let title = match one_line(&text(event, "summary")) {
        t if t.is_empty() => "(no title)".to_string(),
        t => t,
    };
    match event_when(event) {
        when if when.is_empty() => title,
        when => format!("{title}, {when}"),
    }
}

pub fn subject(message: &Value) -> String {
    match one_line(&text(message, "subject")) {
        s if s.is_empty() => "(no subject)".to_string(),
        s => s,
    }
}

/// `text` on one line, with nothing in it that could not be seen.
pub fn one_line(text: &str) -> String {
    visible(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Without characters that show nothing or turn the writing direction, except
/// a line's end and a tab. Google
/// puts some into the addresses in its questions, with a full-width "@", so
/// that nothing makes links of them; a sender could put them into a subject
/// to make it read as another.
pub fn visible(text: &str) -> String {
    const JOINER: char = '\u{200D}';
    let hidden = |c: char| match c {
        '\u{00AD}'
        | '\u{034F}'
        | '\u{061C}'
        // Letters that are drawn as nothing.
        | '\u{115F}'
        | '\u{1160}'
        | '\u{3164}'
        | '\u{FFA0}'
        | '\u{180E}'
        | '\u{200B}'
        | '\u{200C}'
        | '\u{200E}'
        | '\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2069}'
        | '\u{FEFF}'
        | '\u{FFF9}'..='\u{FFFB}'
        // Invisible copies of the ASCII letters, and marks that can carry any
        // text.
        | '\u{E0000}'..='\u{E007F}'
        | '\u{E0100}'..='\u{E01EF}' => true,
        c => c.is_control() && !['\n', '\r', '\t'].contains(&c),
    };
    let chars: Vec<char> = text
        .chars()
        .filter(|c| !hidden(*c))
        .map(|c| if c == '\u{FF20}' { '@' } else { c })
        .collect();
    // It joins the parts of one emoji, and has no business elsewhere.
    let part = |c: Option<&char>| c.is_some_and(|c| !c.is_ascii() && *c != JOINER);
    (0..chars.len())
        .filter(|&i| {
            chars[i] != JOINER
                || (part(i.checked_sub(1).and_then(|b| chars.get(b))) && part(chars.get(i + 1)))
        })
        .map(|i| chars[i])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "me@example.com";

    #[test]
    fn a_file_is_private_only_when_that_is_certain() {
        let owner = json!({"type": "user", "role": "owner", "emailAddress": "Me@example.com"});
        let of = |file: Value, people: Value| json!({"file": file, "people": people});
        let private = json!({"id": "f", "visibility": "PRIVATE"});
        assert!(file_is_private(&of(private.clone(), json!([owner])), ME));
        for (why, found) in [
            (
                "someone else may read it",
                of(
                    private.clone(),
                    json!([owner, {"type": "user", "role": "reader", "emailAddress": "ana@example.com"}]),
                ),
            ),
            (
                "anyone with the link",
                of(
                    private.clone(),
                    json!([owner, {"type": "anyone", "role": "reader"}]),
                ),
            ),
            (
                "open by link",
                of(json!({"id": "f", "visibility": "UNLISTED"}), json!([owner])),
            ),
            (
                "in a shared drive",
                of(
                    json!({"id": "f", "visibility": "PRIVATE", "sharedDriveId": "d"}),
                    json!([owner]),
                ),
            ),
            (
                "someone else's",
                of(
                    private.clone(),
                    json!([{"type": "user", "role": "owner", "emailAddress": "ana@example.com"}]),
                ),
            ),
            ("people not known", of(private.clone(), Value::Null)),
            ("nobody listed", of(private, json!([]))),
            (
                "visibility not said",
                of(json!({"id": "f"}), json!([owner])),
            ),
            ("nothing known", json!({})),
        ] {
            assert!(!file_is_private(&found, ME), "{why}");
        }
    }

    #[test]
    fn an_event_is_private_only_when_that_is_certain() {
        let mine = json!({"self": true});
        assert!(event_is_private(&json!({"organizer": mine})));
        assert!(event_is_private(
            &json!({"organizer": mine, "attendees": [{"self": true}]})
        ));
        for event in [
            json!({"organizer": mine, "attendees": [{"self": true}, {"email": "ana@example.com"}]}),
            json!({"organizer": mine, "attendees": [{"email": "room@example.com", "resource": true}]}),
            // Guests may be hidden from an invited person.
            json!({"organizer": {"email": "ana@example.com"}}),
            json!({"attendees": []}),
            json!({"organizer": mine, "attendeesOmitted": true}),
            json!({"organizer": mine, "visibility": "public"}),
            json!({}),
        ] {
            assert!(!event_is_private(&event), "{event}");
        }
    }

    #[test]
    fn a_shared_task_is_not_private() {
        assert!(task_is_private(&json!({"id": "t"})));
        assert!(!task_is_private(
            &json!({"id": "t", "assignmentInfo": {"surfaceType": "DOCUMENT"}})
        ));
        assert!(!task_is_private(&json!({})));
        assert!(!task_is_private(&json!({"id": ""})));
    }

    #[test]
    fn a_reply_goes_to_the_right_people() {
        let message = json!({
            "sender": "Ana <ana@example.com>",
            "toRecipients": ["me@example.com", "bo@example.com"],
            "ccRecipients": ["cy@example.com", "ana@example.com"],
        });
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            reply_to(&message, ME, false),
            (list(&["ana@example.com"]), vec![])
        );
        assert_eq!(
            reply_to(&message, ME, true),
            (
                list(&["ana@example.com", "bo@example.com"]),
                list(&["cy@example.com"])
            )
        );
        // The user's own message: on to the same people, not to themself.
        let mine = json!({"sender": "ME@example.com", "toRecipients": ["bo@example.com"]});
        assert_eq!(reply_to(&mine, ME, false).0, list(&["bo@example.com"]));
        let also_me = json!({
            "sender": ME, "toRecipients": ["me@example.com", "bo@example.com"],
        });
        assert_eq!(reply_to(&also_me, ME, false).0, list(&["bo@example.com"]));
        let only_me = json!({"sender": ME, "toRecipients": [ME]});
        assert_eq!(reply_to(&only_me, ME, false).0, list(&[ME]));
        // Nobody twice, and nobody at all when Google does not say.
        let twice = json!({
            "sender": "ana@example.com",
            "toRecipients": ["bo@example.com", "Bo <BO@example.com>"],
        });
        assert_eq!(
            reply_to(&twice, ME, true).0,
            list(&["ana@example.com", "bo@example.com"])
        );
        assert!(reply_to(&json!({}), ME, false).0.is_empty());
        assert_eq!(
            bare_address("Ana <ana@example.com> (x>y)"),
            "ana@example.com"
        );
    }

    #[test]
    fn a_draft_in_a_thread_is_not_answered() {
        let thread = json!({"messages": [
            {"id": "1", "labelIds": ["INBOX"]}, {"id": "2", "labelIds": ["DRAFT"]},
        ]});
        assert_eq!(last_message(&thread).unwrap()["id"], "1");
        assert!(last_message(&json!({"messages": []})).is_none());
    }

    #[test]
    fn nothing_hidden_is_left_in_a_name() {
        assert_eq!(
            visible("ana\u{2060}\u{FF20}\u{200B}example.com"),
            "ana@example.com"
        );
        assert_eq!(visible("a\u{E0041}b\u{1}c\n"), "abc\n");
        assert_eq!(one_line("Invoice\u{202E}fdp\n\n now "), "Invoicefdp now");
        let family = "\u{1F468}\u{200D}\u{1F467}";
        assert_eq!(visible(family), family);
        // Joining nothing that is left.
        assert_eq!(
            visible("\u{E9}\u{200D}\u{200B}\u{200D}\u{3164}\u{E0101}b"),
            "\u{E9}b"
        );
    }
}

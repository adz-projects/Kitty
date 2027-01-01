//! Changing things at Google, against a fake one that asks: whom each call is
//! put to, and that nothing happens without the yes it needs.

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

use bigtiny2::google::actions::{self, Answered, Desk, Files, Question, Run};
use bigtiny2_protocol::AccessPolicy;

use super::*;

const ME: &str = "me@gmail.com";

/// One call as Google saw it.
#[derive(Debug, Clone)]
struct Made {
    tool: String,
    args: Value,
    /// The user's choice and the state it was given with, on a repeated call.
    choice: Option<String>,
    state: Value,
}

/// How the fake treats a call that changes something.
#[derive(Clone, Default)]
struct Ways {
    /// Tools it asks about first, and how many forms in a row.
    asks: Vec<(&'static str, usize)>,
    /// Tools that fail, for arguments containing the text.
    fails: Vec<(&'static str, &'static str)>,
    /// Ask for a password instead of a yes.
    odd: bool,
}

struct World {
    server: mockito::ServerGuard,
    pool: SqlitePool,
    hub: GoogleHub,
    made: Arc<Mutex<Vec<Made>>>,
    dir: tempfile::TempDir,
}

fn person(email: &str) -> Value {
    json!({"email": email, "self": email == ME})
}

/// What is at Google. An id says what the thing is like.
fn look(tool: &str, args: &Value) -> Option<Value> {
    let id = |f: &str| args[f].as_str().unwrap_or_default().to_string();
    Some(match tool {
        "get_thread" => json!({"id": id("threadId"), "messages": [
            {"id": "m1", "subject": "Lunch", "sender": "Ana <ana@example.com>",
             "toRecipients": [ME, "bo@example.com"], "labelIds": ["INBOX"]},
            {"id": "m2", "subject": "Re: Lunch", "sender": ME, "labelIds": ["DRAFT"]},
        ]}),
        "get_draft" => json!({
            "id": id("draftId"), "messageId": "m2", "subject": "Hello",
            "toRecipients": ["ana@example.com"], "plaintextBody": "Hi Ana",
        }),
        "get_message" => {
            // Only the one from Ana has any.
            let files = match id("messageId").as_str() {
                "m1" => json!([{"filename": "menu.pdf"}, {"filename": "map\u{202E}.png"}]),
                _ => json!([]),
            };
            json!({"id": id("messageId"), "attachments": files})
        }
        "list_drafts" => json!({"drafts": [{"id": "d9", "threadId": "t9"}]}),
        "list_labels" => json!({"labels": [
            {"labelId": "L1", "name": "Bills", "labelType": "USER"}]}),
        "get_file_metadata" => {
            let id = id("fileId");
            json!({
                "id": id, "title": format!("{id}.md"), "visibility": "PRIVATE",
                "mimeType": if id.contains("folder") {
                    "application/vnd.google-apps.folder"
                } else {
                    "text/markdown"
                },
            })
        }
        "get_file_permissions" => {
            let mut people = vec![json!({"type": "user", "role": "owner", "emailAddress": ME})];
            if id("fileId").starts_with("shared") {
                people.push(
                    json!({"type": "user", "role": "reader", "emailAddress": "ana@example.com"}),
                );
            }
            json!({"permissions": people})
        }
        "get_event" => {
            let id = id("eventId");
            let guests = if id == "alone" {
                vec![]
            } else {
                vec![person(ME), person("ana@example.com")]
            };
            let host = if id == "theirs" {
                "ana@example.com"
            } else {
                ME
            };
            json!({
                "id": id, "summary": "Dentist\u{202E}", "organizer": person(host),
                "attendees": guests, "start": {"dateTime": "2027-01-04T09:00:00-05:00"},
            })
        }
        "get_task" => json!({"id": id("taskId"), "title": "Water the plants"}),
        "list_task_lists" => json!({"taskLists": [{"id": "l1", "title": "Home"}]}),
        _ => return None,
    })
}

fn answer(body: &Value, ways: &Ways, made: &Mutex<Vec<Made>>) -> Value {
    let params = &body["params"];
    let tool = params["name"].as_str().unwrap_or_default().to_string();
    let args = params["arguments"].clone();
    let done = |data: Value, error: bool| {
        json!({"jsonrpc": "2.0", "id": body["id"], "result": {
            "resultType": "complete", "isError": error, "structuredContent": data,
            "content": [{"type": "text", "text": if error { "Google says no." } else { "ok" }}],
        }})
    };
    if let Some(found) = look(&tool, &args) {
        made.lock().unwrap().push(Made {
            tool,
            args,
            choice: None,
            state: Value::Null,
        });
        return done(found, false);
    }
    let choice = params["inputResponses"]["approval_choice"]["content"]["approval_choice"]
        .as_str()
        .map(str::to_string);
    let mut made = made.lock().unwrap();
    made.push(Made {
        tool: tool.clone(),
        args: args.clone(),
        choice: choice.clone(),
        state: params["requestState"].clone(),
    });
    if choice.as_deref() == Some("DENY_ONCE") {
        return done(Value::Null, true);
    }
    let forms = ways
        .asks
        .iter()
        .find(|(t, _)| *t == tool)
        .map_or(0, |(_, n)| *n);
    let given = made
        .iter()
        .filter(|m| m.tool == tool && m.args == args && m.choice.as_deref() == Some("ALLOW_ONCE"))
        .count();
    if given < forms {
        let mut field = json!({
            "type": "string", "title": format!("Allow Kitty to use {tool}?"),
            "enum": ["ALLOW_ONCE", "ALLOW_TOOL_ALWAYS", "DENY_ONCE"],
            "enumNames": ["Allow once", "Always allow", "Don't allow"],
        });
        if ways.odd {
            field = json!({"type": "string", "title": "Your password"});
        }
        return json!({"jsonrpc": "2.0", "id": body["id"], "result": {
            "resultType": "input_required",
            "inputRequests": {"approval_choice": {"method": "elicitation/create", "params": {
                "mode": "form",
                "message": format!("**Form {}** to ana\u{2060}\u{FF20}example.com", given + 1),
                "requestedSchema": {"type": "object", "properties": {"approval_choice": field}},
            }}},
            "requestState": format!("{tool}-{given}-{}", args["threadId"].as_str().unwrap_or("")),
        }});
    }
    if ways
        .fails
        .iter()
        .any(|(t, with)| *t == tool && args.to_string().contains(with))
    {
        return done(Value::Null, true);
    }
    done(
        match tool.as_str() {
            "create_label" => json!({"labelId": "L-new"}),
            _ => json!({"id": "new1", "viewUrl": "https://google.example/new1"}),
        },
        false,
    )
}

impl World {
    async fn new(ways: Ways) -> Self {
        let pool = pool().await;
        let mut server = mockito::Server::new_async().await;
        tokens(&mut server, ME, vec![]).await;
        let made = Arc::new(Mutex::new(Vec::new()));
        let seen = made.clone();
        server
            .mock("POST", "/mcp")
            .with_header("content-type", "application/json")
            .with_body_from_request(move |req| {
                let body: Value = serde_json::from_str(&body_of(req)).unwrap_or_default();
                answer(&body, &ways, &seen).to_string().into_bytes()
            })
            .expect_at_least(0)
            .create_async()
            .await;
        // A reply that does not arrive whole.
        server
            .mock("POST", "/mcp")
            .match_body(mockito::Matcher::Regex("lost on the way".into()))
            .with_status(503)
            .expect_at_least(0)
            .create_async()
            .await;
        let hub = hub(&pool, &server.url());
        let w = Self {
            server,
            pool,
            hub,
            made,
            dir: tempfile::tempdir().unwrap(),
        };
        w.account("me", ME, true).await;
        w
    }

    async fn account(&self, id: &str, email: &str, write: bool) {
        let services = Service::ALL;
        let mut row = add_account(&self.pool, id).await;
        row.email = email.into();
        row.services = json!(services.iter().map(|s| s.id()).collect::<Vec<_>>()).to_string();
        row.can_write = write;
        let access = Access {
            write,
            all_files: false,
        };
        row.scopes = json!(wanted(&services, access)).to_string();
        google_accounts::put(&self.pool, &row).await.unwrap();
    }

    async fn run(&self, with: With<'_>, tool: &str, args: Value) -> Outcome {
        let accounts = google_accounts::list(&self.pool, APP).await.unwrap();
        let policy = policy(with.level, &accounts);
        let allowed = [self.dir.path().to_string_lossy().into_owned()];
        let saved: HashSet<String> = with.saved.iter().map(|s| s.to_string()).collect();
        let desk = Desk {
            hub: &self.hub,
            saved: &saved,
            session: "chat",
            policy: Some(&policy),
            accounts: &accounts,
            files: Files {
                allowed: &allowed,
                anywhere: false,
                protected: None,
            },
        };
        let asked: Mutex<Vec<Question>> = Mutex::new(Vec::new());
        let ask = |q: Question| -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Answered> + Send + '_>,
        > {
            let mut asked = asked.lock().unwrap();
            let n = asked.len();
            asked.push(q);
            let yes = with.answers.get(n).copied().unwrap_or("allow");
            Box::pin(async move {
                match yes {
                    "allow" => Answered::Yes,
                    "nobody" => Answered::Nobody,
                    "wait" => std::future::pending().await,
                    "revise" => Answered::Revise("make it shorter".into()),
                    why => Answered::No((why != "no").then(|| why.to_string())),
                }
            })
        };
        let reached = AtomicBool::new(false);
        self.made.lock().unwrap().clear();
        let result = match actions::prepare(&desk, tool, &args).await {
            Err(e) => Err(e),
            Ok(action) => {
                let run = Run {
                    desk: &desk,
                    unattended: with.unattended,
                    ask: &ask,
                    reached_others: &reached,
                    model: "the-model".into(),
                };
                match tokio::time::timeout(with.patience, action.carry_out(&run)).await {
                    Ok(r) => r,
                    Err(_) => Err("stopped".into()),
                }
            }
        };
        let made = self.made.lock().unwrap().clone();
        Outcome {
            result,
            asked: asked.into_inner().unwrap(),
            looked: made.iter().any(|m| look(&m.tool, &m.args).is_some()),
            did: made
                .into_iter()
                .filter(|m| look(&m.tool, &m.args).is_none())
                .collect(),
            reached: reached.into_inner(),
        }
    }
}

/// Every account on, every service read, and written at `level`.
fn policy(level: &str, accounts: &[google_accounts::Row]) -> AccessPolicy {
    let mut levels = serde_json::Map::new();
    for a in accounts {
        levels.insert(format!("google_account:{}", a.id), json!("on"));
    }
    for s in ["gmail", "drive", "calendar", "tasks"] {
        levels.insert(format!("google_{s}_read"), json!("on"));
        levels.insert(format!("google_{s}_write"), json!(level));
    }
    AccessPolicy::from_value(&json!({"levels": levels})).unwrap()
}

#[derive(Clone)]
struct With<'a> {
    level: &'a str,
    /// The user's answers, in order; after the last, yes.
    answers: &'a [&'a str],
    saved: &'a [&'a str],
    unattended: bool,
    patience: Duration,
}

fn with(level: &str) -> With<'_> {
    With {
        level,
        answers: &[],
        saved: &[],
        unattended: false,
        patience: Duration::from_secs(20),
    }
}

struct Outcome {
    result: Result<String, String>,
    asked: Vec<Question>,
    looked: bool,
    /// The calls that change something, as Google got them.
    did: Vec<Made>,
    reached: bool,
}

impl Outcome {
    fn tools(&self) -> Vec<&str> {
        self.did.iter().map(|m| m.tool.as_str()).collect()
    }

    fn text(&self) -> &str {
        match &self.result {
            Ok(t) | Err(t) => t,
        }
    }

    fn by(&self) -> Vec<&str> {
        self.asked
            .iter()
            .map(|q| q.card["by"].as_str().unwrap_or_default())
            .collect()
    }

    fn card(&self) -> String {
        self.asked[0].card.to_string()
    }
}

fn mail(to: &str) -> Value {
    json!({"to": to, "subject": "Hi", "body": "Hello there"})
}

// ---------------------------------------------------------------------------
// Private things

#[tokio::test]
async fn private_changes_follow_the_level() {
    let w = World::new(Ways::default()).await;
    let calls = [
        (
            actions::MAIL_DRAFT,
            mail("ana@example.com"),
            "create_draft",
            "gmail",
        ),
        (
            actions::MAIL_DRAFT,
            json!({"ref": "gmail/me/t9", "body": "New"}),
            "update_draft",
            "gmail",
        ),
        (
            actions::MAIL_ORGANIZE,
            json!({"refs": ["gmail/me/t1"], "archive": true}),
            "unlabel_thread",
            "gmail",
        ),
        (
            actions::DRIVE_SAVE,
            json!({"name": "a.md", "text": "x"}),
            "create_file",
            "drive",
        ),
        (
            actions::DRIVE_SAVE,
            json!({"ref": "drive/me/mine", "text": "x"}),
            "upload_file_revision",
            "drive",
        ),
        (
            actions::EVENT_SAVE,
            json!({"title": "Dentist", "start": "2027-01-04T09:00"}),
            "create_event",
            "calendar",
        ),
        (
            actions::EVENT_SAVE,
            json!({"ref": "calendar/me/alone", "title": "Later"}),
            "update_event",
            "calendar",
        ),
        (
            actions::TASK_SAVE,
            json!({"title": "Water", "date": "2027-01-04"}),
            "create_task",
            "tasks",
        ),
        (
            actions::TASK_SAVE,
            json!({"ref": "tasks/me/k1", "done": true}),
            "complete_task",
            "tasks",
        ),
        // Only to oneself.
        (
            actions::MAIL_SEND,
            mail("ME@gmail.com"),
            "send_message",
            "gmail",
        ),
    ];
    for (tool, args, google, service) in calls {
        let t = w.run(with("on"), tool, args.clone()).await;
        assert!(t.result.is_ok(), "{tool} {args}: {}", t.text());
        assert!(t.asked.is_empty(), "{tool} {args}");
        assert_eq!(t.tools(), [google]);
        assert!(!t.reached, "{tool}");

        // Ask: once, in words, and the answer can be kept.
        let rule = format!("google:me:{service}_write");
        let t = w.run(with("ask"), tool, args.clone()).await;
        assert_eq!(t.by(), ["kitty"], "{tool} {args}: {}", t.text());
        assert_eq!(t.asked[0].rules, std::slice::from_ref(&rule));
        assert!(t.card().contains("Me (me@gmail.com)"), "{}", t.card());
        assert_eq!(t.tools(), [google]);

        let mut kept = with("ask");
        let saved = [rule.as_str()];
        kept.saved = &saved;
        let t = w.run(kept, tool, args.clone()).await;
        assert!(t.asked.is_empty() && t.result.is_ok(), "{tool}");

        // No, and nobody there: nothing happens.
        let mut no = with("ask");
        no.answers = &["not now"];
        let t = w.run(no, tool, args.clone()).await;
        assert!(
            t.did.is_empty() && t.text().contains("not now"),
            "{}",
            t.text()
        );
        let mut alone = with("ask");
        alone.unattended = true;
        let t = w.run(alone, tool, args.clone()).await;
        assert!(t.did.is_empty() && t.asked.is_empty() && t.result.is_err());

        // Off: Google is not even looked at.
        let t = w.run(with("off"), tool, args.clone()).await;
        assert!(t.did.is_empty() && !t.looked && t.result.is_err(), "{tool}");
        assert!(t.text().contains("switched off"), "{}", t.text());
    }
}

#[tokio::test]
async fn what_others_have_is_not_private_whatever_the_model_says() {
    let w = World::new(Ways::default()).await;
    for (tool, args) in [
        // The guests are on the event, not in the call.
        (
            actions::EVENT_SAVE,
            json!({"ref": "calendar/me/guests", "title": "Later"}),
        ),
        (
            actions::EVENT_SAVE,
            json!({"ref": "calendar/me/theirs", "notes": "x"}),
        ),
        (
            actions::EVENT_SAVE,
            json!({"title": "Lunch", "start": "2027-01-04", "add_guests": "ana@example.com"}),
        ),
        (
            actions::DRIVE_SAVE,
            json!({"ref": "drive/me/shared", "text": "x"}),
        ),
        // Into a shared folder: a new file, and one that was private.
        (
            actions::DRIVE_SAVE,
            json!({"name": "a.md", "text": "x", "folder": "drive/me/shared-folder"}),
        ),
        (
            actions::DRIVE_SAVE,
            json!({"ref": "drive/me/mine", "folder": "drive/me/shared-folder"}),
        ),
    ] {
        let mut alone = with("on");
        alone.unattended = true;
        let t = w.run(alone, tool, args.clone()).await;
        assert!(t.did.is_empty() && t.result.is_err(), "{tool} {args}");

        // On is not enough, and nothing is kept.
        let mut no = with("on");
        no.answers = &["no"];
        no.saved = &["google:me:calendar_write", "google:me:drive_write"];
        let t = w.run(no, tool, args.clone()).await;
        assert_eq!(t.by(), ["kitty"], "{tool} {args}");
        assert!(t.asked[0].rules.is_empty());
        assert!(
            t.did.is_empty() && t.text().contains("Stop here"),
            "{}",
            t.text()
        );
    }
    // A private folder is private.
    let args = json!({"name": "a.md", "text": "x", "folder": "drive/me/folder"});
    let t = w.run(with("on"), actions::DRIVE_SAVE, args).await;
    assert!(t.asked.is_empty() && t.result.is_ok(), "{}", t.text());
    assert_eq!(t.did[0].args["parentId"], "folder");
}

#[tokio::test]
async fn a_new_thing_needs_an_account_when_there_are_two() {
    let w = World::new(Ways::default()).await;
    // One that cannot be written to still makes "which one?" a question.
    w.account("work", "me@work.example", false).await;
    for (tool, args) in [
        (actions::MAIL_DRAFT, mail("ana@example.com")),
        (actions::MAIL_SEND, mail("ana@example.com")),
        (actions::DRIVE_SAVE, json!({"name": "a.md", "text": "x"})),
        (
            actions::EVENT_SAVE,
            json!({"title": "x", "start": "2027-01-04"}),
        ),
        (actions::TASK_SAVE, json!({"title": "x"})),
    ] {
        let t = w.run(with("on"), tool, args.clone()).await;
        assert!(t.did.is_empty(), "{tool}");
        assert!(
            t.text().contains("me@gmail.com") && t.text().contains("me@work.example"),
            "{}",
            t.text()
        );
        let mut named = args;
        named["account"] = json!("me@work.example");
        let t = w.run(with("on"), tool, named).await;
        assert!(
            t.did.is_empty() && t.text().contains("reading only"),
            "{}",
            t.text()
        );
    }
    // A ref says it already.
    let args = json!({"reply_to": "gmail/me/t1", "body": "Yes!"});
    let t = w.run(with("on"), actions::MAIL_DRAFT, args).await;
    assert!(t.result.is_ok(), "{}", t.text());
}

#[tokio::test]
async fn fifty_emails_some_failing() {
    let w = World::new(Ways {
        fails: vec![("unlabel_thread", "bad")],
        ..Ways::default()
    })
    .await;
    let refs: Vec<String> = (0..50)
        .map(|i| format!("gmail/me/{}{i}", if i % 10 == 0 { "bad" } else { "t" }))
        .collect();
    let args = json!({"refs": refs, "read": true, "add_labels": ["bills", "Trips"]});
    let t = w.run(with("ask"), actions::MAIL_ORGANIZE, args).await;
    // The card names them as Google does, and the label to be made.
    assert_eq!(t.by(), ["kitty"]);
    assert_eq!(t.card().matches("Lunch").count(), 50);
    assert!(t.card().contains("Trips"));
    assert_eq!(
        t.tools().iter().filter(|n| **n == "create_label").count(),
        1
    );
    let labels = &t
        .did
        .iter()
        .find(|m| m.tool == "label_thread")
        .unwrap()
        .args["labelIds"];
    assert_eq!(*labels, json!(["L1", "L-new"]));
    assert_eq!(t.text().matches("Not done").count(), 5, "{}", t.text());
    assert!(t.result.is_ok());

    let t = w
        .run(
            with("on"),
            actions::MAIL_ORGANIZE,
            json!({"refs": vec!["gmail/me/t1"; 51], "read": true}),
        )
        .await;
    assert!(
        t.did.is_empty() && t.text().contains("at most 50"),
        "{}",
        t.text()
    );
}

#[tokio::test]
async fn files_come_from_the_chat_and_keep_their_bytes() {
    let w = World::new(Ways::default()).await;
    let path = w.dir.path().join("photo.png");
    std::fs::write(&path, [0x89, b'P', b'N', b'G', 0xFF]).unwrap();
    let args = json!({"path": path.to_string_lossy()});
    let t = w.run(with("on"), actions::DRIVE_SAVE, args).await;
    assert!(t.text().contains("ref: drive/me/new1"), "{}", t.text());
    let sent = &t.did[0].args;
    assert_eq!(sent["title"], "photo.png");
    assert_eq!(sent["contentMimeType"], "image/png");
    assert_eq!(sent["base64Content"], "iVBORw==".replace("Rw==", "R/8="));
    assert_eq!(sent["disableConversionToGoogleType"], true);

    // A PDF that is all ASCII is a PDF.
    let path = w.dir.path().join("small.pdf");
    std::fs::write(&path, "%PDF-1.4").unwrap();
    let args = json!({"path": path.to_string_lossy(), "as_google_file": true});
    let t = w.run(with("ask"), actions::DRIVE_SAVE, args).await;
    let sent = &t.did[0].args;
    assert_eq!(sent["contentMimeType"], "application/pdf");
    assert_eq!(sent["base64Content"], "JVBERi0xLjQ=");
    assert!(sent["textContent"].is_null());
    assert!(t.card().contains("converted"), "{}", t.card());

    let other = tempfile::NamedTempFile::new().unwrap();
    let args = json!({"path": other.path().to_string_lossy()});
    let t = w.run(with("on"), actions::DRIVE_SAVE, args).await;
    assert!(t.did.is_empty() && t.text().contains("not one of this chat's files"));
}

#[tokio::test]
async fn a_forward_says_what_goes_along() {
    let w = World::new(Ways::default()).await;
    let args = json!({"forward": "gmail/me/t1", "cc": "ana@example.com"});
    let t = w.run(with("on"), actions::MAIL_SEND, args).await;
    assert_eq!(t.by(), ["kitty"], "{}", t.text());
    assert!(t.card().contains("menu.pdf, map.png"), "{}", t.card());
    assert!(t.result.is_ok() && t.reached, "{}", t.text());
    assert!(t.text().contains("ana@example.com"), "{}", t.text());
}

#[tokio::test]
async fn a_draft_is_not_answered_or_passed_on() {
    let w = World::new(Ways::default()).await;
    for way in ["reply_to", "forward"] {
        let args = json!({way: "gmail/me/draft:d1", "to": "ana@example.com", "body": "x"});
        let t = w.run(with("on"), actions::MAIL_SEND, args).await;
        assert!(t.text().contains("is a draft"), "{}", t.text());
        assert!(t.did.is_empty() && t.asked.is_empty());
    }
}

// ---------------------------------------------------------------------------
// What reaches others

#[tokio::test]
async fn kittys_question_is_the_only_one_and_answers_googles() {
    let w = World::new(Ways {
        asks: vec![("send_message", 1)],
        ..Ways::default()
    })
    .await;
    w.account("work", "me@work.example", true).await;
    // At On as at Ask, in a personal account as in one of an organization.
    for (level, account) in [("on", ME), ("ask", ME), ("on", "me@work.example")] {
        let mut args = mail("ana@example.com");
        args["account"] = json!(account);
        let t = w.run(with(level), actions::MAIL_SEND, args).await;
        assert!(t.result.is_ok() && t.reached, "{}", t.text());
        assert_eq!(t.by(), ["kitty"]);
        let card = &t.asked[0].card;
        for shown in ["ana@example.com", "Hello there", account] {
            assert!(t.card().contains(shown), "{card}");
        }
        assert_eq!(card["model"], "the-model");
        assert!(t.asked[0].rules.is_empty(), "no answer is kept");
        // The same call again, with Google's state and nothing else new.
        let [first, second] = &t.did[..] else {
            panic!("{:?}", t.did)
        };
        assert_eq!(first.args, second.args);
        assert_eq!(second.choice.as_deref(), Some("ALLOW_ONCE"));
        assert_eq!(second.state, "send_message-0-");
    }
    // Off is off.
    let mut args = mail("ana@example.com");
    args["account"] = json!(ME);
    let t = w.run(with("off"), actions::MAIL_SEND, args).await;
    assert!(t.did.is_empty() && t.asked.is_empty());
}

#[tokio::test]
async fn a_call_google_lets_through_was_asked_about() {
    let w = World::new(Ways::default()).await;
    for (answer, goes) in [("allow", true), ("no", false), ("nobody", false)] {
        let mut one = with("on");
        let answers = [answer];
        one.answers = &answers;
        let t = w
            .run(one, actions::MAIL_SEND, mail("ana@example.com"))
            .await;
        assert_eq!(t.by(), ["kitty"]);
        assert_eq!(t.reached, goes);
        assert_eq!(t.did.len(), goes as usize);
        assert_eq!(t.text().contains("Stop here"), !goes, "{}", t.text());
    }
}

#[tokio::test]
async fn changes_asked_for_are_not_a_no() {
    let w = World::new(Ways {
        asks: vec![("send_message", 2)],
        ..Ways::default()
    })
    .await;
    for answers in [&["revise"][..], &["allow", "revise"]] {
        let mut one = with("on");
        one.answers = answers;
        let t = w
            .run(one, actions::MAIL_SEND, mail("ana@example.com"))
            .await;
        // Not a failed call: it did ask.
        assert!(t.result.is_ok() && !t.reached);
        assert!(t.text().contains("make it shorter"), "{}", t.text());
        assert!(!t.text().contains("Stop here"), "{}", t.text());
    }
}

#[tokio::test]
async fn googles_question_about_a_private_change_is_shown() {
    let w = World::new(Ways {
        asks: vec![("create_draft", 1)],
        ..Ways::default()
    })
    .await;
    // Nobody was asked yet.
    let t = w
        .run(with("on"), actions::MAIL_DRAFT, mail("ana@example.com"))
        .await;
    assert_eq!(t.by(), ["google"]);
    let card = &t.asked[0].card;
    assert_eq!(card["message"], "**Form 1** to ana@example.com");
    assert_eq!(card["allow"], "Allow once");
    assert!(!card.to_string().contains("Always"), "{card}");
    // Here they were.
    let t = w
        .run(with("ask"), actions::MAIL_DRAFT, mail("ana@example.com"))
        .await;
    assert_eq!(t.by(), ["kitty"]);
    assert!(t.result.is_ok(), "{}", t.text());
}

#[tokio::test]
async fn a_no_to_google_reaches_it_and_ends_it() {
    let w = World::new(Ways {
        asks: vec![("send_message", 2)],
        ..Ways::default()
    })
    .await;
    for (answer, says) in [
        ("no", "said no"),
        ("wrong address", "wrong address"),
        ("nobody", "not answered"),
    ] {
        let mut w1 = with("on");
        let answers = ["allow", answer];
        w1.answers = &answers;
        let t = w.run(w1, actions::MAIL_SEND, mail("ana@example.com")).await;
        assert!(
            t.text().contains(says) && t.text().contains("Stop here"),
            "{}",
            t.text()
        );
        assert!(t.result.is_err() && !t.reached);
        assert_eq!(t.did.last().unwrap().choice.as_deref(), Some("DENY_ONCE"));
    }
}

#[tokio::test]
async fn after_a_no_nothing_more_is_asked() {
    let w = World::new(Ways {
        asks: vec![("trash_thread", 2)],
        ..Ways::default()
    })
    .await;
    let mut no = with("on");
    no.answers = &["allow", "no"];
    let refs: Vec<String> = (0..8).map(|i| format!("gmail/me/t{i}")).collect();
    let t = w.run(no, actions::TRASH, json!({"refs": refs})).await;
    // Kitty's, and one of Google's second ones.
    assert_eq!(t.by(), ["kitty", "google"]);
    assert!(t.result.is_err() && !t.reached, "{}", t.text());
}

#[tokio::test]
async fn what_was_done_in_part_is_said() {
    let w = World::new(Ways {
        fails: vec![("move_task", "k1"), ("unlabel_thread", "t1")],
        ..Ways::default()
    })
    .await;
    for (tool, args, made) in [
        (
            actions::TASK_SAVE,
            json!({"ref": "tasks/me/k1", "title": "New", "list": "home", "done": true}),
            "details changed",
        ),
        (
            actions::MAIL_ORGANIZE,
            json!({"refs": ["gmail/me/t1"], "archive": true, "star": true}),
            "labels put on",
        ),
    ] {
        let t = w.run(with("on"), tool, args).await;
        assert!(t.result.is_ok(), "{}", t.text());
        assert!(
            t.text().contains("Only partly done") && t.text().contains(made),
            "{}",
            t.text()
        );
        assert!(!t.tools().contains(&"complete_task"));
    }
}

#[tokio::test]
async fn a_moved_event_keeps_its_length_and_the_card_says_so() {
    let w = World::new(Ways::default()).await;
    let args = json!({"ref": "calendar/me/guests", "start": "2027-01-05T10:00"});
    let t = w.run(with("on"), actions::EVENT_SAVE, args).await;
    assert!(t.did[0].args["endTime"].is_null(), "{:?}", t.did);
    let card = t.card();
    assert!(
        card.contains("as long as it was") && !card.contains("11:00"),
        "{card}"
    );
}

#[tokio::test]
async fn a_second_form_is_a_second_question() {
    let w = World::new(Ways {
        asks: vec![("send_message", 2), ("reply", 9)],
        ..Ways::default()
    })
    .await;
    let t = w
        .run(with("on"), actions::MAIL_SEND, mail("ana@example.com"))
        .await;
    assert_eq!(t.by(), ["kitty", "google"]);
    assert!(t.result.is_ok(), "{}", t.text());
    let mut no = with("on");
    no.answers = &["allow", "no"];
    let t = w.run(no, actions::MAIL_SEND, mail("bo@example.com")).await;
    assert!(t.result.is_err() && t.asked.len() == 2, "{}", t.text());

    // Not for ever.
    let args = json!({"reply_to": "gmail/me/t1", "body": "Yes!"});
    let t = w.run(with("on"), actions::MAIL_SEND, args).await;
    assert_eq!(t.asked.len(), 3);
    assert!(t.result.is_err(), "{}", t.text());
}

#[tokio::test]
async fn any_other_question_is_declined() {
    let w = World::new(Ways {
        asks: vec![("send_message", 1)],
        odd: true,
        ..Ways::default()
    })
    .await;
    let t = w
        .run(with("on"), actions::MAIL_SEND, mail("ana@example.com"))
        .await;
    assert_eq!(t.by(), ["kitty"]);
    assert_eq!(t.did.len(), 1);
    assert!(t.text().contains("cannot show"), "{}", t.text());
}

#[tokio::test]
async fn sharing_and_answering_always_ask() {
    let w = World::new(Ways {
        asks: vec![("share_file", 1)],
        ..Ways::default()
    })
    .await;
    let args = json!({"ref": "drive/me/mine", "with": "anyone with the link", "may": "edit"});
    let t = w.run(with("on"), actions::DRIVE_SHARE, args).await;
    assert_eq!(t.by(), ["kitty"]);
    assert!(t.card().contains("mine.md") && t.card().contains("read and change it"));
    assert_eq!(t.did[0].args["permissionId"], "anyoneWithLink");
    let args = json!({"ref": "drive/me/mine", "with": "anyone at work"});
    let t = w.run(with("on"), actions::DRIVE_SHARE, args).await;
    assert!(t.asked.is_empty() && t.result.is_err());

    let args = json!({"ref": "calendar/me/theirs", "answer": "maybe"});
    for _ in 0..2 {
        let t = w
            .run(with("on"), actions::EVENT_RESPOND, args.clone())
            .await;
        assert_eq!(t.by(), ["kitty"]);
        assert_eq!(t.did[0].args["responseStatus"], "tentative");
        // The name without the character that turns its direction.
        assert!(t.card().contains("Dentist, 2027"), "{}", t.card());
    }
}

#[tokio::test]
async fn one_list_covers_every_form_of_a_clear_out() {
    let w = World::new(Ways {
        asks: vec![
            ("trash_thread", 1),
            ("trash_file", 1),
            ("delete_event", 2),
            ("delete_task", 1),
        ],
        fails: vec![("trash_file", "shared")],
        ..Ways::default()
    })
    .await;
    let refs = json!({"refs": [
        "gmail/me/t1", "drive/me/mine", "drive/me/shared", "calendar/me/guests", "tasks/me/k1",
        "tasks/me/k1",
    ]});
    let t = w.run(with("on"), actions::TRASH, refs.clone()).await;
    // The list, and the event's second form, which the list did not show.
    assert_eq!(t.by(), ["kitty", "google"]);
    for name in [
        "Lunch",
        "mine.md",
        "shared.md (others",
        "Dentist",
        "other people",
        "Water the plants",
    ] {
        assert!(t.card().contains(name), "{name}: {}", t.card());
    }
    assert!(t.text().contains("Not done: shared.md"), "{}", t.text());
    assert_eq!(t.text().matches("Deleted:").count(), 4, "{}", t.text());

    let mut no = with("on");
    no.answers = &["no"];
    let t = w.run(no, actions::TRASH, refs).await;
    assert!(t.did.is_empty());

    // One thing is asked about once too.
    let t = w
        .run(with("on"), actions::TRASH, json!({"refs": "gmail/me/t1"}))
        .await;
    assert_eq!(t.by(), ["kitty"]);
}

#[tokio::test]
async fn with_nobody_there_nothing_goes_out() {
    let w = World::new(Ways {
        asks: vec![("send_message", 1), ("create_draft", 1)],
        ..Ways::default()
    })
    .await;
    let mut alone = with("on");
    alone.unattended = true;
    for (tool, args) in [
        (actions::MAIL_SEND, mail("ana@example.com")),
        (actions::TRASH, json!({"refs": ["gmail/me/t1"]})),
        (
            actions::DRIVE_SHARE,
            json!({"ref": "drive/me/mine", "with": "ana@example.com"}),
        ),
    ] {
        let t = w.run(alone.clone(), tool, args).await;
        assert!(t.did.is_empty() && t.asked.is_empty(), "{tool}");
        assert!(t.text().contains("nobody is here"), "{}", t.text());
    }
    // Private, but Google asks after all: declined, not waited for.
    let t = w
        .run(alone, actions::MAIL_DRAFT, mail("ana@example.com"))
        .await;
    assert_eq!(t.did.last().unwrap().choice.as_deref(), Some("DENY_ONCE"));
    assert!(t.result.is_err() && t.asked.is_empty());
}

#[tokio::test]
async fn a_lost_answer_is_not_sent_twice() {
    let w = World::new(Ways::default()).await;
    let mut args = mail("ana@example.com");
    args["body"] = json!("lost on the way");
    let t = w.run(with("on"), actions::MAIL_SEND, args).await;
    assert!(t.result.is_err() && t.reached, "{}", t.text());
    assert!(
        t.text().contains("Do NOT do it again") && t.text().contains("in:sent"),
        "{}",
        t.text()
    );
    // It was sent once: the fake that answers never saw it again.
    assert!(t.did.is_empty());
}

#[tokio::test]
async fn stopping_with_a_form_open_sends_nothing() {
    let w = World::new(Ways {
        asks: vec![("send_message", 1)],
        ..Ways::default()
    })
    .await;
    let mut wait = with("on");
    wait.answers = &["wait"];
    wait.patience = Duration::from_millis(700);
    let t = w
        .run(wait, actions::MAIL_SEND, mail("ana@example.com"))
        .await;
    assert_eq!(t.text(), "stopped");
    assert_eq!(t.asked.len(), 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let made = w.made.lock().unwrap();
    assert!(made.iter().all(|m| m.tool != "send_message"), "{made:?}");
}

#[tokio::test]
async fn two_at_once_keep_their_own_answers() {
    let w = World::new(Ways {
        asks: vec![("trash_thread", 1)],
        ..Ways::default()
    })
    .await;
    let mut no = with("on");
    no.answers = &["no"];
    let (a, b) = tokio::join!(
        w.run(with("on"), actions::TRASH, json!({"refs": "gmail/me/keep"})),
        w.run(no, actions::TRASH, json!({"refs": "gmail/me/leave"})),
    );
    assert!(a.result.is_ok() && b.result.is_err());
    let made = w.made.lock().unwrap();
    for m in made
        .iter()
        .filter(|m| m.tool == "trash_thread" && m.choice.is_some())
    {
        let id = m.args["threadId"].as_str().unwrap();
        assert_eq!((id, m.choice.as_deref()), ("keep", Some("ALLOW_ONCE")));
        // Google's state for that call, not the other's.
        assert_eq!(m.state, format!("trash_thread-0-{id}"));
    }
    drop(made);
    drop(w.server);
}

#[tokio::test]
async fn a_reply_goes_to_who_wrote_and_says_so() {
    let w = World::new(Ways {
        asks: vec![("reply", 1), ("forward", 1), ("send_message", 1)],
        ..Ways::default()
    })
    .await;
    let args = json!({"reply_to": "gmail/me/t1", "reply_all": true, "body": "Yes!"});
    let t = w.run(with("on"), actions::MAIL_SEND, args).await;
    // Answers what was received, not the draft after it.
    assert_eq!(t.did[0].args["messageId"], "m1");
    assert_eq!(
        t.did[0].args["to"],
        json!(["ana@example.com", "bo@example.com"])
    );
    // A draft's own people decide whether it is private.
    let t = w
        .run(
            with("on"),
            actions::MAIL_SEND,
            json!({"ref": "gmail/me/draft:d1"}),
        )
        .await;
    assert_eq!(t.did[0].args, json!({"draftId": "d1"}));
    assert_eq!(t.by(), ["kitty"]);
    let args = json!({"forward": "gmail/me/t1", "to": "ana@example.com"});
    let t = w.run(with("on"), actions::MAIL_SEND, args).await;
    assert!(t.result.is_ok(), "{}", t.text());
    assert!(t.card().contains("the email from Ana"), "{}", t.card());
    let args = json!({"reply_to": "gmail/me/t1", "subject": "Other", "body": "Yes!"});
    let t = w.run(with("on"), actions::MAIL_SEND, args).await;
    assert!(t.did.is_empty() && t.text().contains("keeps its subject"));
}

// ---------------------------------------------------------------------------
// In a turn

#[tokio::test]
async fn a_question_reaches_the_person_in_a_turn() {
    let pool = pool().await;
    let mut row = add_account(&pool, "me").await;
    row.email = ME.into();
    row.can_write = true;
    let access = Access {
        write: true,
        all_files: false,
    };
    row.scopes = json!(wanted(&[Service::Gmail, Service::Drive], access)).to_string();
    google_accounts::put(&pool, &row).await.unwrap();
    let levels = json!({
        "google_account:me": "on", "google_gmail_read": "on", "google_gmail_write": "on",
        "google_drive_write": "off",
    });
    let steps = || vec![vec![("google_mail_send", mail("ana@example.com"))]];
    let t = turn(&pool, levels.clone(), json!({}), steps(), "always_allow").await;
    assert!(
        t.offered.contains(&"google_mail_send".to_string()),
        "{:?}",
        t.offered
    );
    assert!(
        !t.offered.contains(&"google_drive_save".to_string()),
        "{:?}",
        t.offered
    );
    let (_, can_save) = &t.asked["google_mail_send"];
    assert!(!can_save, "no answer is kept");
    assert_eq!(t.cards[0]["by"], "kitty");
    assert_eq!(t.cards[0]["model"], "gpt-test");
    assert_eq!(t.google, ["send_message", "send_message ALLOW_ONCE"]);
    assert!(t.results[0].starts_with("Sent:"), "{}", t.results[0]);
    assert!(bigtiny2::google::session_is_marked(&pool, "chat").await);

    let t = turn(&pool, levels.clone(), json!({}), steps(), "reject").await;
    assert!(t.google.is_empty(), "{:?}", t.google);
    // The chat's history holds the first turn's result as well.
    let last = t.results.last().unwrap();
    assert!(last.contains("said no"), "{last}");

    // A specialist is not offered it, and refused if it calls it anyway.
    let t = turn(
        &pool,
        levels,
        json!({"hitl_policy": "auto_reject"}),
        steps(),
        "allow",
    )
    .await;
    assert!(!t.offered.contains(&"google_mail_send".to_string()));
    assert!(t.offered.contains(&"google_mail_draft".to_string()));
    assert!(t.google.is_empty() && t.asked.is_empty(), "{:?}", t.google);
}

#[tokio::test]
async fn nothing_changes_while_the_user_reads() {
    let pool = pool().await;
    let mut row = add_account(&pool, "me").await;
    row.email = ME.into();
    row.can_write = true;
    let access = Access {
        write: true,
        all_files: false,
    };
    row.scopes = json!(wanted(&[Service::Gmail, Service::Drive], access)).to_string();
    google_accounts::put(&pool, &row).await.unwrap();
    let levels = json!({"google_account:me": "on", "google_gmail_write": "on"});
    // Both in one step, which runs its calls at once.
    let steps = vec![vec![
        ("google_mail_send", mail("ana@example.com")),
        ("google_mail_send", mail("bo@example.com")),
    ]];
    let t = turn(&pool, levels, json!({}), steps, "allow").await;
    assert_eq!(t.cards.len(), 2);
    let once = ["send_message", "send_message ALLOW_ONCE"];
    assert_eq!(t.google, [once, once].concat());
}

#[tokio::test]
async fn a_turn_that_sent_something_stays_with_its_model() {
    let send = ("google_mail_send", mail("ana@example.com"));
    // Having only read, or been refused, another may take it from there.
    for (call, answer, moves) in [
        (search(), "allow", true),
        (send.clone(), "allow", false),
        (send, "reject", true),
    ] {
        // Each in a chat of its own: the provider breaks once a tool has run.
        let pool = pool().await;
        let mut row = add_account(&pool, "me").await;
        row.email = ME.into();
        row.can_write = true;
        let access = Access {
            write: true,
            all_files: false,
        };
        row.scopes = json!(wanted(&[Service::Gmail, Service::Drive], access)).to_string();
        google_accounts::put(&pool, &row).await.unwrap();
        let levels = json!({
            "google_account:me": "on", "google_gmail_read": "ask", "google_gmail_write": "on",
        });
        let tool = call.0;
        let t = turn(
            &pool,
            levels,
            json!({"breaks": true}),
            vec![vec![call]],
            answer,
        )
        .await;
        assert_eq!(t.cards.len(), usize::from(tool == "google_mail_send"));
        assert!(t.asked.contains_key(tool));
        assert_eq!(t.moved, moves, "{tool}, {answer}");
    }
}

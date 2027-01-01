//! Phase 0 of `docs/GOOGLE_PLAN.md`: does this work with a real account?
//!
//! Run it yourself, in a terminal. It walks through signing in, reading a
//! little from each service, and sending two test emails, and asks
//! you before anything leaves for someone else.
//!
//! ```text
//! cargo run --example trial            the whole trial
//! cargo run --example trial -- web     the same with a "Web application" client,
//!                                      if Google won't take a "Desktop app" one
//! cargo run --example trial -- again   a week later: is the sign-in still good?
//! cargo run --example trial -- forget  take the access away and forget it
//! ```
//!
//! The sign-in is kept in the Windows Credential Manager. What happened goes to
//! `target/trial-results.json`: which steps worked, how long they took and how
//! large the replies were, never an address or anything that was read.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kitty_google::client::{Answer, Call, Client, Failure, Reply, Service};
use kitty_google::oauth::{ClientKey, ClientKind, OAuth, SignIn, Tokens, WEB_REDIRECT};
use kitty_google::Secret;
use serde_json::{json, Value};

const SETUP_PAGE: &str = "https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&isAgent=true&clientType=";
const KEEP: &str = "kitty-google-trial";
const TIMEOUT: Duration = Duration::from_secs(40);
const SIGN_IN_WAIT: Duration = Duration::from_secs(600);

/// One permission per service, the narrowest that covers the calls below.
const SCOPES: [&str; 7] = [
    "openid",
    "email",
    "https://www.googleapis.com/auth/gmail.modify",
    "https://www.googleapis.com/auth/drive.readonly",
    "https://www.googleapis.com/auth/calendar.events",
    "https://www.googleapis.com/auth/tasks",
    "https://www.googleapis.com/auth/contacts.readonly",
];

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// ---------------------------------------------------------------------------
// Talking to the person

fn ask(question: &str) -> Result<String> {
    print!("{question} ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line)? == 0 {
        return Err("the terminal was closed".into());
    }
    Ok(line.trim().to_string())
}

fn yes(question: &str) -> Result<bool> {
    loop {
        match ask(&format!("{question} [y/n]"))?.to_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => {}
        }
    }
}

fn open_in_browser(url: &str) {
    #[cfg(windows)]
    let opened = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
    #[cfg(not(windows))]
    let opened = std::process::Command::new("xdg-open").arg(url).spawn();
    if opened.is_err() {
        println!("Open this address in your browser:");
    } else {
        println!("Opening your browser. If nothing opens, use this address:");
    }
    println!("{url}\n");
}

// ---------------------------------------------------------------------------
// What is kept, and what is written down

fn entry(name: &str) -> Result<keyring::Entry> {
    Ok(keyring::Entry::new(KEEP, name)?)
}

fn keep(key: &ClientKey, refresh: &Secret, email: &str) -> Result<()> {
    let kind = match key.kind {
        ClientKind::Desktop => "desktop",
        ClientKind::Web => "web",
    };
    let client = json!({
        "id": key.id,
        "secret": key.secret.as_ref().map(Secret::expose),
        "kind": kind,
        "email": email,
        "since": chrono::Local::now().to_rfc3339(),
    });
    entry("client")?.set_password(&client.to_string())?;
    entry("refresh")?.set_password(refresh.expose())?;
    Ok(())
}

struct Kept {
    key: ClientKey,
    refresh: Secret,
    email: String,
    since: String,
}

fn kept() -> Option<Kept> {
    let v: Value = serde_json::from_str(&entry("client").ok()?.get_password().ok()?).ok()?;
    Some(Kept {
        key: ClientKey {
            id: v["id"].as_str()?.to_string(),
            secret: v["secret"].as_str().map(Secret::new),
            kind: if v["kind"] == "web" {
                ClientKind::Web
            } else {
                ClientKind::Desktop
            },
        },
        refresh: Secret::new(entry("refresh").ok()?.get_password().ok()?),
        email: v["email"].as_str()?.to_string(),
        since: v["since"].as_str()?.to_string(),
    })
}

fn results_file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("target/trial-results.json")
}

/// The steps so far, written after each one so a crash loses nothing.
struct Results(Vec<Value>);

impl Results {
    fn open() -> Self {
        let old = std::fs::read_to_string(results_file())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        Self(old.unwrap_or_default())
    }

    fn add(&mut self, step: &str, mut facts: Value) {
        facts["step"] = json!(step);
        facts["at"] = json!(chrono::Local::now().to_rfc3339());
        self.0.push(facts);
        let text = serde_json::to_string_pretty(&self.0).unwrap_or_default();
        if let Err(e) = std::fs::write(results_file(), text) {
            println!("(could not write the results: {e})");
        }
    }
}

// ---------------------------------------------------------------------------
// Calls

struct Trial {
    client: Client,
    token: Secret,
    results: Results,
}

/// What came of one step.
struct Step {
    /// Google showed a form, and this was the answer.
    answered: Option<Answer>,
    /// The tool ran and did its job.
    worked: bool,
    data: Value,
}

impl Trial {
    async fn step(&mut self, name: &str, service: Service, tool: &str, args: Value) -> Step {
        let started = Instant::now();
        let call = Call::new(service, tool, args);
        let mut reply = self.client.call(&self.token, &call, TIMEOUT).await;
        let mut ms = started.elapsed().as_millis();
        let mut answered = None;
        let mut forms = Vec::new();
        while let Ok(Reply::Asks(form)) = reply {
            forms.push(json!(form.offered));
            println!("\n  ---- {} asks ----", service.label());
            for line in form.message.lines() {
                println!("  {line}");
            }
            println!("  {}", form.question);
            let answer = loop {
                let prompt = format!("  a = {}, d = {}:", form.allow_label, form.deny_label);
                match ask(&prompt).as_deref() {
                    Ok("a") => break Answer::AllowOnce,
                    // A closed terminal is a no.
                    Ok("d") | Err(_) => break Answer::Deny,
                    _ => {}
                }
            };
            answered = Some(answer);
            let again = Instant::now();
            reply = self
                .client
                .answer(&self.token, *form, answer, TIMEOUT)
                .await;
            ms += again.elapsed().as_millis();
        }
        let mut facts = json!({"tool": tool, "ms": ms as u64, "forms": forms});
        if let Some(a) = answered {
            facts["answer"] = json!(format!("{a:?}"));
        }
        let (worked, data) = match reply {
            Ok(Reply::Done(r)) => {
                facts["bytes"] = json!(r.bytes);
                facts["failure"] = json!(r.failure.map(|f| format!("{f:?}")));
                match r.failure {
                    None => println!("  {name}: done in {ms} ms, {} bytes", r.bytes),
                    Some(Failure::Denied) => println!("  {name}: not done, as you said"),
                    Some(_) => println!("  {name}: FAILED: {}", r.text),
                }
                (r.failure.is_none(), r.data())
            }
            Ok(_) => {
                facts["failure"] = json!("asked for something else");
                println!("  {name}: Google asked for something this trial can't answer");
                (false, Value::Null)
            }
            Err(e) => {
                facts["failure"] = json!(kind_of(&e));
                facts["may_have_run"] = json!(e.may_have_run());
                println!("  {name}: FAILED: {e}");
                (false, Value::Null)
            }
        };
        facts["worked"] = json!(worked);
        self.results.add(name, facts);
        Step {
            answered,
            worked,
            data,
        }
    }

    /// How many sent emails have this subject. Google's search lags a little,
    /// and a second copy could turn up late, so it always looks for 20 seconds.
    async fn count_sent(&mut self, subject: &str) -> Option<u64> {
        let call = Call::new(
            Service::Gmail,
            "search_threads",
            json!({"query": format!("in:sent subject:\"{subject}\""), "pageSize": 20}),
        );
        let mut found = None;
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_secs(4)).await;
            if let Ok(Reply::Done(r)) = self.client.call(&self.token, &call, TIMEOUT).await {
                if r.failure.is_none() {
                    // Emails, not threads: two alike share one thread.
                    let data = r.data();
                    let threads = data["threads"].as_array().into_iter().flatten();
                    found = Some(threads.map(emails_in).sum());
                }
            }
        }
        found
    }
}

/// An error without Google's words, which may name the account.
fn kind_of(e: &kitty_google::client::Error) -> String {
    use kitty_google::client::Error::*;
    match e {
        Http { status, .. } => format!("http {status}"),
        Rpc { code, .. } => format!("rpc {code}"),
        Unauthorized => "unauthorized".into(),
        Forbidden(_) => "forbidden".into(),
        NotSent(_) => "not sent".into(),
        Busy { .. } => "busy".into(),
        Unreachable(_) => "unreachable".into(),
        NoReply(_) => "no reply".into(),
        Unreadable(_) => "unreadable".into(),
    }
}

fn emails_in(thread: &Value) -> u64 {
    let listed = thread["messages"].as_array().map_or(0, Vec::len) as u64;
    let count = &thread["messageCount"];
    count
        .as_u64()
        .or_else(|| count.as_str()?.parse().ok())
        .unwrap_or(0)
        .max(listed)
        .max(1)
}

fn first_id(data: &Value, list: &str) -> Option<String> {
    data[list][0]["id"].as_str().map(str::to_string)
}

// ---------------------------------------------------------------------------
// The trial

/// The newest client file in Downloads, if the user agrees that it is the one.
fn client_file() -> Result<PathBuf> {
    let downloads = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|h| Path::new(&h).join("Downloads"));
    let newest = downloads
        .and_then(|d| std::fs::read_dir(d).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.starts_with("client_secret") && name.ends_with(".json")
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path());
    if let Some(path) = newest {
        if yes(&format!("Use {}?", path.display()))? {
            return Ok(path);
        }
    }
    let typed = ask("Path of the file Google downloaded:")?;
    Ok(PathBuf::from(typed.trim_matches('"')))
}

async fn sign_in(results: &mut Results, kind: ClientKind) -> Result<(ClientKey, Tokens)> {
    let (kind, page) = match kind {
        ClientKind::Desktop => ("Desktop app", "desktop"),
        ClientKind::Web => ("Web application", "web"),
    };
    println!(
        "\n1. Make a sign-in client\n\
         \n   On Google's page: keep \"Create a new project\", check that the type is\n   \
         \"{kind}\" and that \"Use this client for an AI-powered agent\" is on,\n   \
         agree to the policy if you do, and press Continue. Then press Download JSON.\n"
    );
    if page == "web" {
        println!("   Under \"Authorized redirect URIs\" add exactly this:\n   {WEB_REDIRECT}\n");
    }
    open_in_browser(&format!("{SETUP_PAGE}{page}"));
    ask("Press Enter when the file is downloaded.")?;
    let (path, key) = loop {
        let path = client_file()?;
        let read = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|t| ClientKey::from_file_text(&t).map_err(|e| e.to_string()));
        match read {
            Ok(key) => break (path, key),
            Err(e) => println!("   That didn't work: {e}\n"),
        }
    };

    println!(
        "\n2. Sign in\n\n   Leave every permission ticked except Contacts: untick that one, so the\n   trial shows what a missing permission looks like.\n"
    );
    let sign_in = SignIn::start(&key, &SCOPES, None).await?;
    open_in_browser(&sign_in.url);
    println!("Waiting for the browser...");
    let outcome = sign_in.finish(&OAuth::new()?, SIGN_IN_WAIT).await;
    let kind = format!("{:?}", key.kind);
    let tokens = match outcome {
        Ok(t) => t,
        Err(e) => {
            results.add(
                "sign in",
                json!({"worked": false, "client": kind, "why": e.to_string()}),
            );
            return Err(e.into());
        }
    };
    let missing: Vec<&str> = SCOPES
        .into_iter()
        // Google returns `email` under its long name.
        .filter(|s| *s != "email" && !tokens.granted.contains(*s))
        .collect();
    results.add(
        "sign in",
        json!({"worked": true, "client": kind, "not_granted": missing}),
    );
    if !missing.is_empty() {
        println!("   Not granted: {}", missing.join(", "));
    }
    let refresh = tokens.refresh.as_ref().ok_or("no lasting sign-in")?;
    let email = tokens
        .email
        .clone()
        .ok_or("Google did not say which account")?;
    println!("   Signed in as {email}.");
    keep(&key, refresh, &email)?;
    println!("   Kept in the Windows Credential Manager.");
    if yes("   Delete the downloaded file? It holds the client's secret, and is no longer needed.")?
    {
        std::fs::remove_file(&path)?;
    }
    Ok((key, tokens))
}

async fn reads(t: &mut Trial) {
    println!("\n3. Read a little from each service. Nothing read is shown or saved.\n");
    let day = |n: i64| {
        (chrono::Local::now() + chrono::Duration::days(n))
            .format("%Y-%m-%dT00:00:00")
            .to_string()
    };
    let mail = t
        .step(
            "search mail",
            Service::Gmail,
            "search_threads",
            json!({"query": "newer_than:60d", "pageSize": 5}),
        )
        .await;
    if let Some(id) = first_id(&mail.data, "threads") {
        t.step(
            "read mail",
            Service::Gmail,
            "get_thread",
            json!({"threadId": id}),
        )
        .await;
    }
    t.step(
        "search files",
        Service::Drive,
        "search_files",
        json!({"query": "fullText contains 'the'", "pageSize": 5}),
    )
    .await;
    let files = t
        .step(
            "recent files",
            Service::Drive,
            "list_recent_files",
            json!({"pageSize": 5}),
        )
        .await;
    if let Some(id) = first_id(&files.data, "files") {
        t.step(
            "read a file",
            Service::Drive,
            "read_file_content",
            json!({"fileId": id}),
        )
        .await;
    }
    t.step(
        "search events",
        Service::Calendar,
        "search_events",
        json!({"query": "meeting", "pageSize": 5}),
    )
    .await;
    t.step(
        "list events",
        Service::Calendar,
        "list_events",
        json!({"startTime": day(0), "endTime": day(7), "pageSize": 20}),
    )
    .await;
    t.step(
        "list tasks",
        Service::Tasks,
        "list_tasks",
        json!({"pageSize": 20}),
    )
    .await;
    t.step(
        "search contacts",
        Service::Contacts,
        "search_contacts",
        json!({"query": "a", "maxResults": 5}),
    )
    .await;
}

async fn own_things(t: &mut Trial, email: &str, subject: &str) -> Result<()> {
    println!(
        "\n4. Make three things only you see, then remove them: an email to yourself, an\n   \
         event and a task, all named \"{subject}\". Google should ask about removing,\n   \
         not about making. Allow the removals.\n"
    );
    if !yes("   Go on?")? {
        t.results.add("own things", json!({"skipped": true}));
        return Ok(());
    }
    let mail = t
        .step(
            "send to myself",
            Service::Gmail,
            "send_message",
            json!({
                "to": [email],
                "subject": format!("{subject} (to myself)"),
                "body": "A test of Kitty's Google connection. You can delete this.",
            }),
        )
        .await;
    if let Some(id) = mail.data["id"].as_str() {
        t.step(
            "trash that email",
            Service::Gmail,
            "trash_message",
            json!({"messageId": id}),
        )
        .await;
    }
    let tomorrow = (chrono::Local::now() + chrono::Duration::days(1)).format("%Y-%m-%d");
    let event = t
        .step(
            "create an event",
            Service::Calendar,
            "create_event",
            json!({
                "summary": subject,
                "startTime": format!("{tomorrow}T12:00:00"),
                "endTime": format!("{tomorrow}T12:15:00"),
            }),
        )
        .await;
    if let Some(id) = event.data["id"].as_str() {
        t.step(
            "delete that event",
            Service::Calendar,
            "delete_event",
            json!({"eventId": id}),
        )
        .await;
    }
    let task = t
        .step(
            "create a task",
            Service::Tasks,
            "create_task",
            json!({"title": subject}),
        )
        .await;
    if let Some(id) = task.data["id"].as_str() {
        t.step(
            "delete that task",
            Service::Tasks,
            "delete_task",
            json!({"taskId": id}),
        )
        .await;
    }
    Ok(())
}

async fn outside(t: &mut Trial, email: &str, subject: &str) -> Result<()> {
    println!(
        "\n5. The one that matters: an email to someone else. Use another address of yours,\n   \
         or someone who doesn't mind one test email.\n"
    );
    let to = ask("   Address (leave empty to skip):")?;
    if to.is_empty() || !to.contains('@') || to.eq_ignore_ascii_case(email) {
        println!("   Skipped.");
        t.results.add("send outside", json!({"skipped": true}));
        return Ok(());
    }
    if !yes(&format!(
        "   Try two sends to {to}, refusing the first and allowing the second?"
    ))? {
        t.results.add("send outside", json!({"skipped": true}));
        return Ok(());
    }
    for (name, choose) in [
        ("send outside, refused", "Choose d (don't allow) this time."),
        ("send outside, allowed", "Choose a (allow once) this time."),
    ] {
        // A subject each, so one attempt's email is never counted as the other's.
        let subject = format!("{subject} ({name})");
        let args = json!({
            "to": [to],
            "subject": subject,
            "body": "A test of Kitty's Google connection. Nothing to do.",
        });
        println!("\n   {choose}");
        let step = t.step(name, Service::Gmail, "send_message", args).await;
        if step.answered.is_none() && step.worked {
            println!("   Google sent it WITHOUT asking. Stopping here.");
        }
        let expect = u64::from(step.worked);
        println!("   Checking your Sent mail (about 20 seconds)...");
        let found = t.count_sent(&subject).await;
        match found {
            Some(n) => println!("   Emails there: {n}. Expected: {expect}."),
            None => println!("   Could not look. Please check Sent yourself."),
        }
        t.results.add(
            &format!("{name}: in Sent"),
            json!({"found": found, "expected": expect, "worked": found == Some(expect)}),
        );
        if step.answered.is_none() {
            break;
        }
    }
    Ok(())
}

fn new_client() -> Result<Client> {
    Ok(Client::new("Kitty", env!("CARGO_PKG_VERSION"), Some("en"))?)
}

async fn whole_trial(kind: ClientKind) -> Result<()> {
    println!("Kitty's Google trial. Press Ctrl+C at any point to stop.");
    let mut results = Results::open();
    let (key, refresh, email) = match kept() {
        Some(k) if yes(&format!("Already signed in as {}. Use that?", k.email))? => {
            (k.key, k.refresh, k.email)
        }
        _ => {
            let (key, tokens) = sign_in(&mut results, kind).await?;
            let refresh = tokens.refresh.ok_or("no lasting sign-in")?;
            (key, refresh, tokens.email.unwrap_or_default())
        }
    };
    // Through a refresh from the start: it is what everything later relies on.
    let fresh = OAuth::new()?.refresh(&key, &refresh).await;
    results.add("refresh", json!({"worked": fresh.is_ok()}));
    let mut trial = Trial {
        client: new_client()?,
        token: fresh?.access,
        results,
    };
    let subject = format!("Kitty trial {}", chrono::Local::now().format("%m%d%H%M%S"));
    reads(&mut trial).await;
    own_things(&mut trial, &email, &subject).await?;
    outside(&mut trial, &email, &subject).await?;
    println!(
        "\nDone. The results, without anything personal, are in\n  {}\n\
         In eight days or more, run this again with `-- again`. It shows whether the\n\
         sign-in lasts. To end the trial and take the access away: `-- forget`.",
        results_file().display()
    );
    Ok(())
}

async fn again() -> Result<()> {
    let k = kept().ok_or("nothing is signed in; run the trial first")?;
    let since = chrono::DateTime::parse_from_rfc3339(&k.since)?;
    let days = (chrono::Local::now().fixed_offset() - since).num_days();
    println!("Signed in as {} for {days} days.", k.email);
    let mut results = Results::open();
    let fresh = OAuth::new()?.refresh(&k.key, &k.refresh).await;
    results.add(
        "refresh later",
        json!({"worked": fresh.is_ok(), "days": days}),
    );
    let mut trial = Trial {
        client: new_client()?,
        token: fresh?.access,
        results,
    };
    trial
        .step(
            "search mail later",
            Service::Gmail,
            "search_threads",
            json!({"query": "newer_than:7d", "pageSize": 1}),
        )
        .await;
    Ok(())
}

async fn forget() -> Result<()> {
    let k = kept().ok_or("nothing is signed in")?;
    if !yes(&format!("Take Kitty's access to {} away?", k.email))? {
        return Ok(());
    }
    match OAuth::new()?.revoke(&k.refresh).await {
        Ok(()) => println!("Google has ended the access."),
        Err(e) => println!("{e}. Remove it yourself at https://myaccount.google.com/connections"),
    }
    entry("client")?.delete_credential()?;
    entry("refresh")?.delete_credential()?;
    println!(
        "Forgotten here. The Google Cloud project you made is still there; delete it at\n\
         https://console.cloud.google.com/cloud-resource-manager if you don't want it."
    );
    Ok(())
}

#[tokio::main]
async fn main() {
    let outcome = match std::env::args().nth(1).as_deref() {
        None => whole_trial(ClientKind::Desktop).await,
        Some("web") => whole_trial(ClientKind::Web).await,
        Some("again") => again().await,
        Some("forget") => forget().await,
        Some(other) => {
            Err(format!("unknown: {other} (use nothing, `web`, `again` or `forget`)").into())
        }
    };
    if let Err(e) = outcome {
        println!("\nStopped: {e}");
        std::process::exit(1);
    }
}

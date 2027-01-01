//! Changing things at Google: what a call would do, who would notice, whom it
//! has to ask, and doing it.
//!
//! [`prepare`] reads the things a call names as Google has them now, and
//! sorts it:
//!
//! - **Private**: only the user sees it. It follows the provider's Write
//!   level, like a file on this computer.
//! - **Reaching others**: sending, inviting, sharing, changing what others
//!   have too, and every trashing. A person agrees to each one, whatever the
//!   level, and no answer is saved. In a run with nobody to ask it is refused.
//!
//! For the second kind Kitty always asks first, with what it read at Google.
//! Google often asks too, with a form that comes back instead of a result, but
//! not for every account and tool, so nothing may count on it. The yes to
//! Kitty's question answers Google's first form as well, which is about the
//! same call. Any further form, and one about a change Kitty did not ask
//! about, is a new question and is shown in Google's words.
//!
//! The answer never passes through the model: it goes from the approval to
//! [`Action::carry_out`].

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine;
use bigtiny2_protocol::access::{AccessPolicy, Level};
use futures::StreamExt;
use kitty_google::client::{Answer, Call, Failure, Form, Reply, Service};
use kitty_google::write::{self, event_name, one_line, same_address, subject, visible, DRAFT};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};

use super::tools::{allowed_accounts, choose, parse_ref, Target};
use super::GoogleHub;
use crate::storage::google_accounts::Row;

pub const MAIL_DRAFT: &str = "google_mail_draft";
pub const MAIL_SEND: &str = "google_mail_send";
pub const MAIL_ORGANIZE: &str = "google_mail_organize";
pub const DRIVE_SAVE: &str = "google_drive_save";
pub const DRIVE_SHARE: &str = "google_drive_share";
pub const EVENT_SAVE: &str = "google_event_save";
pub const EVENT_RESPOND: &str = "google_event_respond";
pub const TASK_SAVE: &str = "google_task_save";
pub const TRASH: &str = "google_trash";
pub const TOOLS: [&str; 9] = [
    MAIL_DRAFT,
    MAIL_SEND,
    MAIL_ORGANIZE,
    DRIVE_SAVE,
    DRIVE_SHARE,
    EVENT_SAVE,
    EVENT_RESPOND,
    TASK_SAVE,
    TRASH,
];

/// The services a tool changes.
pub fn services(tool: &str) -> &'static [Service] {
    match tool {
        MAIL_DRAFT | MAIL_SEND | MAIL_ORGANIZE => &[Service::Gmail],
        DRIVE_SAVE | DRIVE_SHARE => &[Service::Drive],
        EVENT_SAVE | EVENT_RESPOND => &[Service::Calendar],
        TASK_SAVE => &[Service::Tasks],
        TRASH => &[
            Service::Gmail,
            Service::Drive,
            Service::Calendar,
            Service::Tasks,
        ],
        _ => &[],
    }
}

/// Whether every use of a tool needs a person. (Mail only to oneself does not,
/// but a run with nobody to ask has no use for that.)
pub fn always_reaches_others(tool: &str) -> bool {
    [MAIL_SEND, DRIVE_SHARE, EVENT_RESPOND, TRASH].contains(&tool)
}

const MOST_ITEMS: usize = 50;
/// Items worked on at once.
const AT_ONCE: usize = 5;
const LOOK_TIMEOUT: Duration = Duration::from_secs(15);
/// A call that changes something, which may carry a file.
const CALL_TIMEOUT: Duration = Duration::from_secs(90);
/// The largest file saved to Drive.
const MOST_BYTES: u64 = 10 * 1024 * 1024;
/// Google may ask again about the same call; not without end.
const MOST_FORMS: usize = 3;
/// A label that has to be made first, in place of its id.
const NEW_LABEL: &str = "new label:";

// ---------------------------------------------------------------------------
// What the model passes

/// Models send one address as a text as often as a list of one.
fn list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Either {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<Either>::deserialize(d)? {
        None => Vec::new(),
        Some(Either::One(s)) => s.split([',', ';']).map(str::to_string).collect(),
        Some(Either::Many(l)) => l,
    }
    .into_iter()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
    .collect())
}

/// An empty text is the same as none.
fn some<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(d)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct DraftArgs {
    /// The draft to change: its `ref`. Left out: a new draft.
    #[serde(default, rename = "ref", deserialize_with = "some")]
    pub item: Option<String>,
    /// The `ref` of the email this answers.
    #[serde(default, deserialize_with = "some")]
    pub reply_to: Option<String>,
    /// With `reply_to`: answer everyone on it, not only the sender.
    #[serde(default)]
    pub reply_all: Option<bool>,
    /// Email addresses. Left out in a reply: who it came from.
    #[serde(default, deserialize_with = "list")]
    pub to: Vec<String>,
    #[serde(default, deserialize_with = "list")]
    pub cc: Vec<String>,
    #[serde(default, deserialize_with = "list")]
    pub bcc: Vec<String>,
    #[serde(default, deserialize_with = "some")]
    pub subject: Option<String>,
    /// The whole text, plain, without Markdown.
    #[serde(default, deserialize_with = "some")]
    pub body: Option<String>,
    /// For a new draft: name or address of the account. Needed when there are
    /// several.
    #[serde(default, deserialize_with = "some")]
    pub account: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SendArgs {
    /// A draft to send as it is: its `ref`. Nothing else is needed then.
    #[serde(default, rename = "ref", deserialize_with = "some")]
    pub item: Option<String>,
    /// The `ref` of the email this answers.
    #[serde(default, deserialize_with = "some")]
    pub reply_to: Option<String>,
    /// With `reply_to`: answer everyone on it, not only the sender.
    #[serde(default)]
    pub reply_all: Option<bool>,
    /// The `ref` of an email to pass on. `body` goes above it.
    #[serde(default, deserialize_with = "some")]
    pub forward: Option<String>,
    /// Email addresses. Left out in a reply: who it came from.
    #[serde(default, deserialize_with = "list")]
    pub to: Vec<String>,
    #[serde(default, deserialize_with = "list")]
    pub cc: Vec<String>,
    #[serde(default, deserialize_with = "list")]
    pub bcc: Vec<String>,
    /// For a new email.
    #[serde(default, deserialize_with = "some")]
    pub subject: Option<String>,
    /// The whole text, plain, without Markdown.
    #[serde(default, deserialize_with = "some")]
    pub body: Option<String>,
    /// For a new email: name or address of the account to send from. Needed
    /// when there are several.
    #[serde(default, deserialize_with = "some")]
    pub account: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct OrganizeArgs {
    /// The `ref`s of up to 50 emails.
    #[serde(default, deserialize_with = "list")]
    pub refs: Vec<String>,
    /// true: out of the inbox. false: back into it.
    #[serde(default)]
    pub archive: Option<bool>,
    /// true: mark as read. false: as unread.
    #[serde(default)]
    pub read: Option<bool>,
    #[serde(default)]
    pub star: Option<bool>,
    /// Names of labels to put on. One that does not exist is made.
    #[serde(default, deserialize_with = "list")]
    pub add_labels: Vec<String>,
    /// Names of labels to take off.
    #[serde(default, deserialize_with = "list")]
    pub remove_labels: Vec<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct DriveSaveArgs {
    /// The name in Drive, with its ending: "notes.md". Left out with `path`:
    /// the file's own name.
    #[serde(default, deserialize_with = "some")]
    pub name: Option<String>,
    /// The text to save. Or use `path`.
    #[serde(default)]
    pub text: Option<String>,
    /// A file of this chat to save.
    #[serde(default, deserialize_with = "some")]
    pub path: Option<String>,
    /// true: turn it into a Google Doc, Sheet or Slides file.
    #[serde(default)]
    pub as_google_file: Option<bool>,
    /// The `ref` of a Drive folder to put it in. Left out: the top of Drive.
    #[serde(default, deserialize_with = "some")]
    pub folder: Option<String>,
    /// The `ref` of a Drive file to change: new contents, a new `name` or
    /// another `folder`. Left out: a new file.
    #[serde(default, rename = "ref", deserialize_with = "some")]
    pub item: Option<String>,
    /// For a new file: name or address of the account. Needed when there are
    /// several.
    #[serde(default, deserialize_with = "some")]
    pub account: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ShareArgs {
    /// The `ref` of the Drive file or folder.
    #[serde(rename = "ref")]
    pub item: String,
    /// One email address, or "anyone with the link".
    pub with: String,
    /// "read", "comment" or "edit". Left out: read.
    #[serde(default, deserialize_with = "some")]
    pub may: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct EventArgs {
    /// The event to change: its `ref`. Left out: a new event.
    #[serde(default, rename = "ref", deserialize_with = "some")]
    pub item: Option<String>,
    #[serde(default, deserialize_with = "some")]
    pub title: Option<String>,
    /// Local time as 2027-01-31T14:00, or a day as 2027-01-31 for all day.
    #[serde(default, deserialize_with = "some")]
    pub start: Option<String>,
    /// Like `start`. Left out: an hour later, or the same day. For days, the
    /// last day, included.
    #[serde(default, deserialize_with = "some")]
    pub end: Option<String>,
    /// Like "Europe/Paris", only when the user named another time zone.
    #[serde(default, deserialize_with = "some")]
    pub time_zone: Option<String>,
    #[serde(default, deserialize_with = "some")]
    pub location: Option<String>,
    #[serde(default, deserialize_with = "some")]
    pub notes: Option<String>,
    /// An iCalendar rule for a new event that repeats:
    /// "RRULE:FREQ=WEEKLY;BYDAY=MO".
    #[serde(default, deserialize_with = "some")]
    pub repeat: Option<String>,
    /// Email addresses to invite. Google writes to them.
    #[serde(default, deserialize_with = "list")]
    pub add_guests: Vec<String>,
    #[serde(default, deserialize_with = "list")]
    pub remove_guests: Vec<String>,
    /// For a new event: name or address of the account. Needed when there are
    /// several.
    #[serde(default, deserialize_with = "some")]
    pub account: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct RespondArgs {
    /// The `ref` of the event the user is invited to.
    #[serde(rename = "ref")]
    pub item: String,
    /// "yes", "no" or "maybe".
    pub answer: String,
    /// A line for the organizer.
    #[serde(default, deserialize_with = "some")]
    pub comment: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TaskArgs {
    /// The task to change: its `ref`. Left out: a new task.
    #[serde(default, rename = "ref", deserialize_with = "some")]
    pub item: Option<String>,
    #[serde(default, deserialize_with = "some")]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "some")]
    pub notes: Option<String>,
    /// The day to do it, YYYY-MM-DD.
    #[serde(default, deserialize_with = "some")]
    pub date: Option<String>,
    /// With `date`: the time, HH:MM.
    #[serde(default, deserialize_with = "some")]
    pub time: Option<String>,
    /// The day it must be done by, YYYY-MM-DD, only when the user gave one.
    #[serde(default, deserialize_with = "some")]
    pub deadline: Option<String>,
    /// Name of the task list to put it in.
    #[serde(default, deserialize_with = "some")]
    pub list: Option<String>,
    /// true: check it off. false: open it again.
    #[serde(default)]
    pub done: Option<bool>,
    /// For a new task: name or address of the account. Needed when there are
    /// several.
    #[serde(default, deserialize_with = "some")]
    pub account: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TrashArgs {
    /// The `ref`s of up to 50 emails, Drive files, events or tasks.
    #[serde(default, deserialize_with = "list")]
    pub refs: Vec<String>,
}

// ---------------------------------------------------------------------------
// The question

/// What to put to the user.
pub struct Question {
    /// One sentence: "wants to send an email from Work (ana@example.com)".
    pub reason: String,
    /// The card: either Kitty's own lines or Google's message.
    pub card: Value,
    /// What an "always allow" would be saved as. Empty: not offered.
    pub rules: Vec<String>,
}

pub enum Answered {
    Yes,
    No(Option<String>),
    /// Not like this: what the user wants changed.
    Revise(String),
    Nobody,
}

pub type Ask<'a> =
    dyn Fn(Question) -> Pin<Box<dyn Future<Output = Answered> + Send + 'a>> + Send + Sync + 'a;

// ---------------------------------------------------------------------------
// Files of the chat

/// Which files of this computer a call may take.
pub struct Files<'a> {
    pub allowed: &'a [String],
    /// The provider may read anywhere without asking.
    pub anywhere: bool,
    pub protected: Option<&'a shell_policy::Scope>,
}

impl Files<'_> {
    async fn open(&self, path: &str) -> Result<(String, Vec<u8>), String> {
        let (allowed, scope) = (self.allowed.to_vec(), self.protected.cloned());
        let (anywhere, asked) = (self.anywhere, path.to_string());
        tokio::task::spawn_blocking(move || {
            open_allowed(&asked, &allowed, anywhere, scope.as_ref())
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

fn open_allowed(
    path: &str,
    allowed: &[String],
    anywhere: bool,
    protected: Option<&shell_policy::Scope>,
) -> Result<(String, Vec<u8>), String> {
    use crate::agent::sandbox;
    use std::io::Read;
    let given = std::path::Path::new(path);
    // The loop has made it whole already where the chat has a folder. What is
    // judged and what is read must be one place.
    if !given.is_absolute() {
        return Err(format!("{path}: give the file's whole path"));
    }
    let name = given
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("{path} is not a file"))?;
    // "notes.txt:hidden" is a second file inside the first.
    if cfg!(windows) && name.contains(':') {
        return Err(format!("{path} is not a file's path"));
    }
    // A share's path loses its two slashes when it is judged, and would be
    // looked for on this computer: open what it is, and judge that.
    let share = cfg!(windows) && {
        let p = path.replace('\\', "/");
        p.starts_with("//") && !p.starts_with("//?/") && !p.starts_with("//./")
    };
    let (at, real) = if share {
        let at =
            std::fs::canonicalize(given).map_err(|e| format!("{path} could not be read: {e}"))?;
        let real = sandbox::real_path(&at.to_string_lossy());
        (at, real)
    } else {
        let real = sandbox::real_path(path);
        (std::path::PathBuf::from(&real), real)
    };
    let inside = sandbox::path_within_any(allowed, &real);
    let free = anywhere
        && protected
            .is_some_and(|scope| !sandbox::reaches_protected(std::slice::from_ref(&real), scope));
    if !inside && !free {
        return Err(format!(
            "{path} is not one of this chat's files, so it was not read. Copy it into the \
             chat's folder first if the user wants it in Drive."
        ));
    }
    let read = || -> std::io::Result<Vec<u8>> {
        // Before opening: some things that are no files wait forever.
        if !std::fs::metadata(&at)?.is_file() {
            return Err(std::io::Error::other("it is not a file"));
        }
        let mut bytes = Vec::new();
        std::fs::File::open(&at)?
            .take(MOST_BYTES + 1)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = read().map_err(|e| format!("{path} could not be read: {e}"))?;
    small_enough(bytes.len()).map_err(|e| format!("{path}: {e}"))?;
    Ok((name, bytes))
}

fn small_enough(bytes: usize) -> Result<(), String> {
    if bytes as u64 > MOST_BYTES {
        return Err("it is larger than 10 MB, the most that can be saved from here".into());
    }
    Ok(())
}

/// From a name's ending, or without one from whether it is text.
fn kind_of(name: &str, is_text: bool) -> &'static str {
    let ending = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ending.as_deref() {
        None if is_text => "text/plain",
        Some("txt" | "log") => "text/plain",
        Some("md") => "text/markdown",
        Some("csv") => "text/csv",
        Some("tsv") => "text/tab-separated-values",
        Some("html" | "htm") => "text/html",
        Some("json") => "application/json",
        Some("xml") => "application/xml",
        Some("pdf") => "application/pdf",
        Some("rtf") => "application/rtf",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("webp") => "image/webp",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

/// A small PDF can be all ASCII, and is no text all the same.
fn never_text(kind: &str) -> bool {
    kind == "application/pdf"
        || kind == "application/zip"
        || kind.contains("openxmlformats")
        || (kind.starts_with("image/") && kind != "image/svg+xml")
}

// ---------------------------------------------------------------------------
// Working out a call

/// One thing to change, with the calls it takes, in order.
struct Step {
    account: Row,
    /// The thing, as the user knows it.
    what: String,
    calls: Vec<Call>,
    /// Google's reply names a new thing; its id goes after this.
    makes: Option<&'static str>,
}

/// A call that is understood and has not been made.
pub struct Action {
    tool: &'static str,
    steps: Vec<Step>,
    targets: Vec<Target>,
    others: bool,
    /// "send an email", for "wants to ..." and the card's heading.
    verb: String,
    /// "Sent", for the result.
    did: &'static str,
    /// What the card shows, label and text.
    lines: Vec<(String, String)>,
    level: Level,
    notes: Vec<String>,
    /// For the model, when something did not work.
    hint: Option<&'static str>,
    /// Labels to make first, per account.
    new_labels: Vec<(Row, String)>,
}

/// Everything a call is worked out from.
pub struct Desk<'a> {
    pub hub: &'a GoogleHub,
    /// Names of the saved "always allow" answers that count here.
    pub saved: &'a HashSet<String>,
    pub session: &'a str,
    pub policy: Option<&'a AccessPolicy>,
    pub accounts: &'a [Row],
    pub files: Files<'a>,
}

impl Desk<'_> {
    /// Read something at Google. From here on the chat carries the mark: an
    /// error can quote what was found as well as a result can.
    async fn look(
        &self,
        account: &Row,
        service: Service,
        tool: &'static str,
        args: Value,
    ) -> Result<Value, String> {
        self.mark().await?;
        self.hub
            .with_token(account, |token| {
                let args = args.clone();
                async move {
                    write::look(self.hub.client(), &token, service, tool, args, LOOK_TIMEOUT).await
                }
            })
            .await
    }

    async fn mark(&self) -> Result<(), String> {
        self.hub.mark(self.session).await.map_err(|e| {
            tracing::error!("could not mark a chat with Google content: {e}");
            "nothing was done: this chat could not be marked as holding Google content".to_string()
        })
    }

    async fn file(&self, account: &Row, id: &str) -> Result<Value, String> {
        self.mark().await?;
        self.hub
            .with_token(account, |token| async move {
                write::file(self.hub.client(), &token, id, LOOK_TIMEOUT).await
            })
            .await
    }

    async fn thread(&self, account: &Row, id: &str) -> Result<Value, String> {
        let args = json!({"threadId": id, "messageFormat": "MINIMAL"});
        self.look(account, Service::Gmail, "get_thread", args).await
    }

    async fn event(&self, account: &Row, id: &str) -> Result<Value, String> {
        let args = json!({"eventId": id});
        self.look(account, Service::Calendar, "get_event", args)
            .await
    }

    async fn task(&self, account: &Row, id: &str) -> Result<Value, String> {
        let args = json!({"taskId": id});
        self.look(account, Service::Tasks, "get_task", args).await
    }

    /// The draft a ref means: its own id, or the one in the thread it names.
    async fn draft(&self, account: &Row, id: &str) -> Result<(String, Value), String> {
        let id = match id.strip_prefix(DRAFT) {
            Some(id) => id.to_string(),
            None => {
                self.mark().await?;
                self.hub
                    .with_token(account, |token| async move {
                        write::draft_of_thread(self.hub.client(), &token, id, LOOK_TIMEOUT).await
                    })
                    .await?
                    .ok_or(
                        "no draft was found in that email conversation, among the newest 50. \
                         The user can look in Gmail.",
                    )?
            }
        };
        let args = json!({"draftId": id, "messageFormat": "PLAIN_TEXT"});
        let draft = self
            .look(account, Service::Gmail, "get_draft", args)
            .await?;
        Ok((id, draft))
    }

    /// The names of a draft's attachments, which the draft itself leaves out.
    async fn attachments(&self, account: &Row, draft: &Value) -> Result<Vec<String>, String> {
        let args = json!({"messageId": draft["messageId"], "messageFormat": "PLAIN_TEXT"});
        let message = self
            .look(account, Service::Gmail, "get_message", args)
            .await?;
        Ok(["attachments", "attachmentIds"]
            .iter()
            .find_map(|f| message[f].as_array().filter(|l| !l.is_empty()))
            .into_iter()
            .flatten()
            .map(|a| match one_line(&text(a, "filename")) {
                n if n.is_empty() => "a file".to_string(),
                n => n,
            })
            .collect())
    }

    /// One service of one account, to be changed.
    fn target(&self, account: &Row, service: Service) -> Result<(Target, Level), String> {
        let target = Target {
            account: account.clone(),
            service,
            write: true,
        };
        let level = target.level(self.policy);
        if level == Level::Off {
            return Err(format!(
                "Changing {} is switched off for this chat's model. Do not try another way; the \
                 user can allow it in Settings \u{2192} Providers.",
                service.label()
            ));
        }
        match target.obstacle() {
            Some(why) => Err(format!("{} {why}.", account.label())),
            None => Ok((target, level)),
        }
    }

    /// Where a new thing goes. Never guessed: with several accounts the model
    /// has to say.
    fn account_for<'r>(
        &self,
        allowed: &[&'r Row],
        given: Option<&str>,
        service: Service,
    ) -> Result<&'r Row, String> {
        let account = match (given, allowed) {
            (Some(name), _) => choose(allowed, Some(&[name.to_string()]))?[0],
            (None, [one]) => one,
            (None, several) => {
                return Err(format!(
                    "say which `account`, asking the user if you do not know: {}",
                    several
                        .iter()
                        .map(|a| a.label())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            }
        };
        if !account.services().contains(&service) {
            return Err(format!(
                "{} is not switched on for {}",
                service.label(),
                account.label()
            ));
        }
        Ok(account)
    }
}

fn understood<T: serde::de::DeserializeOwned>(args: &Value) -> Result<T, String> {
    serde_json::from_value(args.clone()).map_err(|e| format!("arguments not understood: {e}"))
}

/// Email addresses from what the model wrote.
fn addresses(field: &str, given: &[String]) -> Result<Vec<String>, String> {
    given
        .iter()
        .map(|g| {
            let a = write::bare_address(g);
            let good = a.split_once('@').is_some_and(|(name, host)| {
                !name.is_empty() && host.contains('.') && !host.contains('@')
            }) && !a
                .contains(|c: char| c.is_whitespace() || c.is_control() || ",;<>\"".contains(c))
                && visible(&a) == a;
            good.then_some(a)
                .ok_or_else(|| format!("`{field}`: {g:?} is not an email address"))
        })
        .collect()
}

fn one_ref<'r>(
    raw: &str,
    allowed: &[&'r Row],
    service: Service,
) -> Result<(&'r Row, String), String> {
    let (found, account, id) = parse_ref(raw, allowed)?;
    if found != service {
        return Err(format!(
            "that `ref` is from {}, and this needs one from {}",
            found.label(),
            service.label()
        ));
    }
    Ok((account, id))
}

/// The lines of a card, without the empty ones.
fn lines<const N: usize>(all: [(&str, String); N]) -> Vec<(String, String)> {
    all.into_iter()
        .map(|(l, v)| (l.to_string(), visible(v.trim())))
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

fn text(v: &Value, name: &str) -> String {
    v[name].as_str().unwrap_or_default().to_string()
}

/// Put `value` into `args` when there is one.
fn put(args: &mut Value, name: &str, value: Option<impl Into<Value>>) {
    if let Some(v) = value {
        args[name] = v.into();
    }
}

fn full(list: Vec<String>) -> Option<Vec<String>> {
    (!list.is_empty()).then_some(list)
}

fn day(name: &str, given: &str) -> Result<chrono::NaiveDate, String> {
    chrono::NaiveDate::parse_from_str(given, "%Y-%m-%d")
        .map_err(|_| format!("`{name}` must be a day as YYYY-MM-DD, not {given:?}"))
}

enum When {
    Day(chrono::NaiveDate),
    /// With whatever offset it was written with.
    Time(chrono::NaiveDateTime, String),
}

impl When {
    fn parse(name: &str, given: &str) -> Result<Self, String> {
        if let Ok(d) = chrono::NaiveDate::parse_from_str(given, "%Y-%m-%d") {
            return Ok(Self::Day(d));
        }
        let t = given.replacen(' ', "T", 1);
        // An offset after the time of day, which is kept.
        let at = t
            .char_indices()
            .skip(11)
            .find(|(_, c)| "Zz+-".contains(*c))
            .map_or(t.len(), |(i, _)| i);
        let (local, offset) = t.split_at(at);
        let offset = offset.to_ascii_uppercase();
        let real = ["", "Z"].contains(&offset.as_str())
            || chrono::DateTime::parse_from_rfc3339(&format!("2027-01-01T00:00:00{offset}"))
                .is_ok();
        // `%.f` is a part of a second, or nothing.
        ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
            .iter()
            .filter(|_| real)
            .find_map(|f| chrono::NaiveDateTime::parse_from_str(local, f).ok())
            .map(|l| Self::Time(l, offset))
            .ok_or_else(|| {
                format!(
                    "`{name}` must be a time as 2027-01-31T14:00 or a day as 2027-01-31, \
                     not {given:?}"
                )
            })
    }

    fn shown(&self) -> String {
        match self {
            Self::Day(d) => d.to_string(),
            Self::Time(t, offset) => format!("{}{offset}", t.format("%Y-%m-%d %H:%M")),
        }
    }

    fn for_google(&self) -> String {
        match self {
            Self::Day(d) => d.format("%Y-%m-%dT00:00:00").to_string(),
            Self::Time(t, offset) => format!("{}{offset}", t.format("%Y-%m-%dT%H:%M:%S")),
        }
    }
}

/// Work out what `tool` with `args` would do. Nothing is changed. `Err` is the
/// answer for the model.
pub async fn prepare(desk: &Desk<'_>, tool: &str, args: &Value) -> Result<Action, String> {
    let allowed = allowed_accounts(desk.policy, desk.accounts)?;
    match tool {
        MAIL_DRAFT => draft(desk, &allowed, understood(args)?).await,
        MAIL_SEND => send(desk, &allowed, understood(args)?).await,
        MAIL_ORGANIZE => organize(desk, &allowed, understood(args)?).await,
        DRIVE_SAVE => drive_save(desk, &allowed, understood(args)?).await,
        DRIVE_SHARE => share(desk, &allowed, understood(args)?).await,
        EVENT_SAVE => event_save(desk, &allowed, understood(args)?).await,
        EVENT_RESPOND => respond(desk, &allowed, understood(args)?).await,
        TASK_SAVE => task_save(desk, &allowed, understood(args)?).await,
        TRASH => trash(desk, &allowed, understood(args)?).await,
        other => Err(format!("there is no tool {other}")),
    }
}

/// Takes the futures ready made: given a closure that makes them, the compiler
/// loses track of what may move between threads.
async fn a_few_at_once<T>(all: Vec<impl Future<Output = T>>) -> Vec<T> {
    futures::stream::iter(all).buffered(AT_ONCE).collect().await
}

/// An action on one thing of one service.
#[allow(clippy::too_many_arguments)]
fn single(
    tool: &'static str,
    (target, level): (Target, Level),
    others: bool,
    verb: &str,
    did: &'static str,
    what: String,
    calls: Vec<Call>,
    makes: Option<&'static str>,
    lines: Vec<(String, String)>,
) -> Action {
    Action {
        tool,
        steps: vec![Step {
            account: target.account.clone(),
            what,
            calls,
            makes,
        }],
        targets: vec![target],
        others,
        verb: verb.to_string(),
        did,
        lines,
        level,
        notes: Vec::new(),
        hint: None,
        new_labels: Vec::new(),
    }
}

/// The message a reply answers, and who the reply goes to.
struct Answering {
    message: String,
    from: String,
    subject: String,
    to: Vec<String>,
    cc: Vec<String>,
}

async fn answering(
    desk: &Desk<'_>,
    account: &Row,
    thread: &str,
    all: bool,
) -> Result<Answering, String> {
    if thread.starts_with(DRAFT) {
        return Err(
            "that `ref` is a draft: give the one of an email that was sent or received".into(),
        );
    }
    let thread = desk.thread(account, thread).await?;
    let message = write::last_message(&thread).ok_or("there is no email in that conversation")?;
    let (to, cc) = write::reply_to(message, &account.email, all);
    Ok(Answering {
        message: text(message, "id"),
        from: one_line(&text(message, "sender")),
        subject: subject(message),
        to,
        cc,
    })
}

/// Who a reply goes to. With "everyone", the addresses the model names come on
/// top; otherwise they are instead of the sender.
fn recipients(
    on: &Answering,
    all: bool,
    to: Vec<String>,
    cc: Vec<String>,
) -> (Vec<String>, Vec<String>) {
    if !all {
        return if to.is_empty() {
            (
                on.to.clone(),
                if cc.is_empty() { on.cc.clone() } else { cc },
            )
        } else {
            (to, cc)
        };
    }
    let add = |have: &mut Vec<String>, more: Vec<String>, besides: &[String]| {
        for a in more {
            if !have.iter().chain(besides).any(|h| same_address(h, &a)) {
                have.push(a);
            }
        }
    };
    let (mut all_to, mut all_cc) = (on.to.clone(), Vec::new());
    add(&mut all_to, to, &[]);
    add(&mut all_cc, on.cc.clone(), &all_to);
    add(&mut all_cc, cc, &all_to);
    (all_to, all_cc)
}

fn re(subject: &str) -> String {
    if subject
        .get(..3)
        .is_some_and(|s| s.eq_ignore_ascii_case("re:"))
    {
        subject.to_string()
    } else {
        format!("Re: {subject}")
    }
}

async fn draft(desk: &Desk<'_>, allowed: &[&Row], a: DraftArgs) -> Result<Action, String> {
    let (to, cc, bcc) = (
        addresses("to", &a.to)?,
        addresses("cc", &a.cc)?,
        addresses("bcc", &a.bcc)?,
    );
    let gmail = Service::Gmail;
    if let Some(item) = &a.item {
        if a.reply_to.is_some() {
            return Err(
                "give `ref` to change a draft, or `reply_to` for a new one, not both".into(),
            );
        }
        let (account, id) = one_ref(item, allowed, gmail)?;
        let at = desk.target(account, gmail)?;
        let (id, now) = desk.draft(account, &id).await?;
        // Google drops a draft's attachments when it is changed.
        if !desk.attachments(account, &now).await?.is_empty() {
            return Err(
                "this draft has attachments, which changing it here would remove. The user can \
                 change it in Gmail."
                    .into(),
            );
        }
        let mut args = json!({"draftId": id});
        put(&mut args, "to", full(to.clone()));
        put(&mut args, "cc", full(cc.clone()));
        put(&mut args, "bcc", full(bcc.clone()));
        put(&mut args, "subject", a.subject.clone());
        put(&mut args, "body", a.body.clone());
        if args.as_object().is_some_and(|o| o.len() == 1) {
            return Err("say what to change: `to`, `subject`, `body`, ...".into());
        }
        let name = subject(&now);
        return Ok(single(
            MAIL_DRAFT,
            at,
            false,
            "change a draft",
            "Changed the draft",
            name.clone(),
            vec![Call::new(gmail, "update_draft", args)],
            Some(DRAFT),
            lines([
                ("Draft", name),
                ("To", to.join(", ")),
                ("Cc", cc.join(", ")),
                ("Bcc", bcc.join(", ")),
                ("Subject", a.subject.unwrap_or_default()),
                ("Text", a.body.unwrap_or_default()),
            ]),
        ));
    }
    let (account, reply) = match &a.reply_to {
        Some(r) => {
            let (account, id) = one_ref(r, allowed, gmail)?;
            desk.target(account, gmail)?;
            let all = a.reply_all == Some(true);
            (account, Some(answering(desk, account, &id, all).await?))
        }
        None => (
            desk.account_for(allowed, a.account.as_deref(), gmail)?,
            None,
        ),
    };
    let at = desk.target(account, gmail)?;
    let subject = a
        .subject
        .or_else(|| reply.as_ref().map(|r| re(&r.subject)))
        .unwrap_or_default();
    let (to, cc) = match &reply {
        Some(r) => recipients(r, a.reply_all == Some(true), to, cc),
        None => (to, cc),
    };
    let body = a.body.ok_or("a draft needs a `body`")?;
    let mut args = json!({"to": to, "cc": cc, "bcc": bcc, "subject": subject, "body": body});
    put(&mut args, "replyToMessageId", reply.map(|r| r.message));
    let what = if subject.is_empty() {
        "(no subject)".to_string()
    } else {
        one_line(&subject)
    };
    Ok(single(
        MAIL_DRAFT,
        at,
        false,
        "save a draft",
        "Saved the draft",
        what,
        vec![Call::new(gmail, "create_draft", args)],
        Some(DRAFT),
        mail_lines(&to, &cc, &bcc, &subject, &body),
    ))
}

fn mail_lines(
    to: &[String],
    cc: &[String],
    bcc: &[String],
    subject: &str,
    body: &str,
) -> Vec<(String, String)> {
    lines([
        ("To", to.join(", ")),
        ("Cc", cc.join(", ")),
        ("Bcc", bcc.join(", ")),
        ("Subject", subject.to_string()),
        ("Text", body.to_string()),
    ])
}

async fn send(desk: &Desk<'_>, allowed: &[&Row], a: SendArgs) -> Result<Action, String> {
    let gmail = Service::Gmail;
    let ways = [&a.item, &a.reply_to, &a.forward];
    if ways.iter().filter(|w| w.is_some()).count() > 1 {
        return Err("use only one of `ref`, `reply_to` and `forward`".into());
    }
    let (mut to, mut cc, bcc) = (
        addresses("to", &a.to)?,
        addresses("cc", &a.cc)?,
        addresses("bcc", &a.bcc)?,
    );
    let account = match ways.iter().find_map(|w| w.as_ref()) {
        Some(r) => one_ref(r, allowed, gmail)?.0,
        None => desk.account_for(allowed, a.account.as_deref(), gmail)?,
    };
    let at = desk.target(account, gmail)?;
    let id = |r: &str| one_ref(r, allowed, gmail).map(|(_, id)| id);
    if a.subject.is_some() && (a.reply_to.is_some() || a.forward.is_some()) {
        return Err(
            "a reply or a forwarded email keeps its subject: leave `subject` out, or send a new \
             email"
                .into(),
        );
    }
    let mut more = Vec::new();

    let (verb, subject_line, body, call) = if let Some(r) = &a.item {
        if a.subject.is_some()
            || a.body.is_some()
            || !(to.is_empty() && cc.is_empty() && bcc.is_empty())
        {
            return Err("a draft is sent as it is. Change it with google_mail_draft first.".into());
        }
        let (id, now) = desk.draft(account, &id(r)?).await?;
        let list = |f: &str| -> Vec<String> {
            now[f]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(write::bare_address)
                .collect()
        };
        let (to, cc, bcc) = (
            list("toRecipients"),
            list("ccRecipients"),
            list("bccRecipients"),
        );
        let args = json!({"draftId": id});
        let files = names_of(desk.attachments(account, &now).await);
        let body = match text(&now, "plaintextBody") {
            b if b.trim().is_empty() => {
                "(no plain text to show; look in Gmail first if it matters)".to_string()
            }
            b => b,
        };
        return finish_send(
            at,
            "send a draft",
            (to, cc, bcc),
            subject(&now),
            body,
            lines([("Attachments", files)]),
            Call::new(gmail, "send_message", args),
        );
    } else if let Some(r) = &a.reply_to {
        let body = a.body.ok_or("a reply needs a `body`")?;
        let all = a.reply_all == Some(true);
        let on = answering(desk, account, &id(r)?, all).await?;
        (to, cc) = recipients(&on, all, to, cc);
        // Everybody is named, so that what was checked is what is sent.
        let args = json!({"messageId": on.message, "to": to, "cc": cc, "bcc": bcc, "body": body});
        (
            "send a reply",
            re(&on.subject),
            body,
            Call::new(gmail, "reply", args),
        )
    } else if let Some(r) = &a.forward {
        let on = answering(desk, account, &id(r)?, false).await?;
        let files = desk
            .attachments(account, &json!({"messageId": on.message}))
            .await;
        more = lines([
            ("Passes on", format!("the email from {}", on.from)),
            ("Attachments", names_of(files)),
        ]);
        let mut args = json!({"messageId": on.message, "to": to, "cc": cc, "bcc": bcc});
        put(&mut args, "forwardText", a.body.clone());
        (
            "forward an email",
            on.subject,
            a.body.unwrap_or_default(),
            Call::new(gmail, "forward", args),
        )
    } else {
        let subject = a.subject.ok_or("an email needs a `subject`")?;
        let body = a.body.ok_or("an email needs a `body`")?;
        let args = json!({"to": to, "cc": cc, "bcc": bcc, "subject": subject, "body": body});
        (
            "send an email",
            subject,
            body,
            Call::new(gmail, "send_message", args),
        )
    };
    finish_send(at, verb, (to, cc, bcc), subject_line, body, more, call)
}

/// A card's line about attachments.
fn names_of(files: Result<Vec<String>, String>) -> String {
    match files {
        Ok(files) => files.join(", "),
        Err(_) => "could not be checked; look in Gmail first if it matters".to_string(),
    }
}

fn finish_send(
    at: (Target, Level),
    verb: &str,
    (to, cc, bcc): (Vec<String>, Vec<String>, Vec<String>),
    subject: String,
    body: String,
    more: Vec<(String, String)>,
    call: Call,
) -> Result<Action, String> {
    let everyone: Vec<&String> = to.iter().chain(&cc).chain(&bcc).collect();
    if everyone.is_empty() {
        return Err("nobody to send it to: give `to`".into());
    }
    let me = at.0.account.email.clone();
    let others = !everyone.iter().all(|a| same_address(a, &me));
    let names: Vec<&str> = everyone.iter().map(|a| a.as_str()).collect();
    let what = format!("{} (to {})", one_line(&subject), names.join(", "));
    Ok(single(
        MAIL_SEND,
        at,
        others,
        verb,
        "Sent",
        what,
        vec![call],
        None,
        [mail_lines(&to, &cc, &bcc, &subject, &body), more].concat(),
    ))
}

/// The refs of a call over many things, each once.
fn many<'r>(
    refs: &[String],
    allowed: &[&'r Row],
) -> Result<Vec<(Service, &'r Row, String)>, String> {
    if refs.is_empty() {
        return Err("give `refs`: one or more, copied from a search result".into());
    }
    if refs.len() > MOST_ITEMS {
        return Err(format!("at most {MOST_ITEMS} at a time"));
    }
    let mut seen = HashSet::new();
    refs.iter()
        .filter(|r| seen.insert(r.trim().to_string()))
        .map(|r| parse_ref(r, allowed).map_err(|e| format!("{r}: {e}")))
        .collect()
}

async fn organize(desk: &Desk<'_>, allowed: &[&Row], a: OrganizeArgs) -> Result<Action, String> {
    let items = many(&a.refs, allowed)?;
    if items
        .iter()
        .any(|(s, _, id)| *s != Service::Gmail || id.starts_with(DRAFT))
    {
        return Err("this is for emails only".into());
    }
    let mut add: Vec<String> = Vec::new();
    let mut remove: Vec<String> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    for (given, label, on, off, adds) in [
        (a.archive, "INBOX", "archive", "move to the inbox", false),
        (a.read, "UNREAD", "mark as read", "mark as unread", false),
        (a.star, "STARRED", "star", "take the star off", true),
    ] {
        if let Some(yes) = given {
            if yes == adds { &mut add } else { &mut remove }.push(label.to_string());
            words.push(if yes { on } else { off }.to_string());
        }
    }
    for (names, word) in [
        (&a.add_labels, "label"),
        (&a.remove_labels, "take off the label"),
    ] {
        if !names.is_empty() {
            words.push(format!("{word} {}", names.join(", ")));
        }
    }
    if words.is_empty() {
        return Err(
            "say what to do: `archive`, `read`, `star`, `add_labels` or `remove_labels`".into(),
        );
    }

    let mut by_account: BTreeMap<&str, (&Row, Vec<String>)> = BTreeMap::new();
    for (_, account, id) in items {
        by_account
            .entry(&account.id)
            .or_insert_with(|| (account, Vec::new()))
            .1
            .push(id);
    }
    let (mut steps, mut targets, mut new_labels) = (Vec::new(), Vec::new(), Vec::new());
    let mut level = Level::On;
    for (account, ids) in by_account.into_values() {
        let (target, l) = desk.target(account, Service::Gmail)?;
        level = level.min(l);
        targets.push(target);
        let (mut add, mut remove) = (add.clone(), remove.clone());
        if !(a.add_labels.is_empty() && a.remove_labels.is_empty()) {
            let have = desk
                .look(account, Service::Gmail, "list_labels", json!({}))
                .await?;
            for name in &a.add_labels {
                let label = match label_id(&have, name)? {
                    Some(id) => id,
                    // The name as first written stands for every spelling.
                    None => format!(
                        "{NEW_LABEL}{}",
                        a.add_labels
                            .iter()
                            .find(|n| n.to_lowercase() == name.to_lowercase())
                            .unwrap_or(name)
                    ),
                };
                if add.contains(&label) {
                    continue;
                }
                if let Some(new) = label.strip_prefix(NEW_LABEL) {
                    new_labels.push((account.clone(), new.to_string()));
                }
                add.push(label);
            }
            for name in &a.remove_labels {
                let label = label_id(&have, name)?
                    .ok_or_else(|| format!("there is no label {name:?} in {}", account.label()))?;
                if !remove.contains(&label) {
                    remove.push(label);
                }
            }
        }
        for id in ids {
            let mut calls = Vec::new();
            for (tool, labels) in [("label_thread", &add), ("unlabel_thread", &remove)] {
                if !labels.is_empty() {
                    let args = json!({"threadId": id, "labelIds": labels});
                    calls.push(Call::new(Service::Gmail, tool, args));
                }
            }
            steps.push(Step {
                account: account.clone(),
                what: format!("gmail/{}/{id}", account.id),
                calls,
                makes: None,
            });
        }
    }
    let mut shown = lines([("Do", words.join("; "))]);
    for (_, name) in &new_labels {
        shown.push(("New label".into(), visible(name)));
    }
    if level == Level::Ask && !targets.iter().all(|t| desk.saved.contains(&t.rule())) {
        // The card names each one as Google has it.
        let looks = steps.iter().map(|s| {
            let id = s.calls[0].args["threadId"].as_str().unwrap_or_default();
            async move {
                let thread = desk.thread(&s.account, id).await?;
                Ok::<_, String>(
                    write::last_message(&thread)
                        .map(subject)
                        .unwrap_or_default(),
                )
            }
        });
        let names = a_few_at_once(looks.collect()).await;
        for (step, name) in steps.iter_mut().zip(names) {
            match name {
                Ok(name) => {
                    shown.push(("Email".into(), name.clone()));
                    step.what = name;
                }
                Err(e) => shown.push(("Email".into(), format!("(could not be read: {e})"))),
            }
        }
    }
    let count = steps.len();
    Ok(Action {
        tool: MAIL_ORGANIZE,
        steps,
        targets,
        others: false,
        verb: format!("sort {count} email{}", if count == 1 { "" } else { "s" }),
        did: "Done",
        lines: shown,
        level,
        notes: Vec::new(),
        hint: None,
        new_labels,
    })
}

/// A label's id by its name, if it exists. Gmail's own labels move mail about,
/// so only the harmless ones are taken by name.
fn label_id(have: &Value, name: &str) -> Result<Option<String>, String> {
    let name = name.trim();
    let own = ["important", "starred"];
    let reserved = [
        "inbox", "sent", "draft", "drafts", "trash", "spam", "unread", "chat", "all mail",
    ];
    if own.iter().any(|o| name.eq_ignore_ascii_case(o)) {
        return Ok(Some(name.to_ascii_uppercase()));
    }
    if reserved.iter().any(|r| name.eq_ignore_ascii_case(r)) {
        return Err(format!(
            "{name:?} is one of Gmail's own: use `archive`, `read` or `star`, or google_trash"
        ));
    }
    Ok(have["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["labelType"] != "SYSTEM")
        .find(|l| {
            l["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
        .map(|l| text(l, "labelId")))
}

const GOOGLE_FILE: &str = "application/vnd.google-apps.";
const FOLDER: &str = "application/vnd.google-apps.folder";
const ONLY_OWN_FILES: &str = "(This account lets Kitty change only the files Kitty made. The \
                              user can widen that in Settings \u{2192} Google.)";

/// What to tell a model when Drive refuses a change.
fn drive_hint(account: &Row) -> Option<&'static str> {
    (!account.all_files).then_some(ONLY_OWN_FILES)
}

async fn drive_save(desk: &Desk<'_>, allowed: &[&Row], a: DriveSaveArgs) -> Result<Action, String> {
    let drive = Service::Drive;
    let existing = a
        .item
        .as_deref()
        .map(|r| one_ref(r, allowed, drive))
        .transpose()?;
    let folder = a
        .folder
        .as_deref()
        .map(|r| one_ref(r, allowed, drive))
        .transpose()?;
    let account = match (&existing, &folder) {
        (Some((e, _)), Some((f, _))) if e.id != f.id => {
            return Err("the file and the folder are in different accounts".into())
        }
        (Some((r, _)), _) | (None, Some((r, _))) => r,
        (None, None) => desk.account_for(allowed, a.account.as_deref(), drive)?,
    };
    let at = desk.target(account, drive)?;
    let (own_name, bytes) = match (a.text, &a.path) {
        (Some(_), Some(_)) => return Err("give `text` or `path`, not both".into()),
        (Some(text), None) => {
            small_enough(text.len())?;
            (None, Some(text.into_bytes()))
        }
        (None, Some(path)) => {
            let (name, bytes) = desk.files.open(path).await?;
            (Some(name), Some(bytes))
        }
        (None, None) => (None, None),
    };

    let mut others = false;
    let mut folder_name = String::new();
    let parent = match &folder {
        Some((_, id)) => {
            let found = desk.file(account, id).await?;
            if found["file"]["mimeType"] != FOLDER {
                return Err("`folder` is not a folder".into());
            }
            others |= !write::file_is_private(&found, &account.email);
            folder_name = one_line(&text(&found["file"], "title"));
            if others {
                folder_name.push_str(" (others can see what is in it)");
            }
            Some(id.clone())
        }
        None => None,
    };
    let content = |args: &mut Value, bytes: Vec<u8>, name: &str| {
        let kind = kind_of(name, std::str::from_utf8(&bytes).is_ok());
        args["contentMimeType"] = json!(kind);
        match String::from_utf8(bytes) {
            Ok(text) if !never_text(kind) => args["textContent"] = json!(text),
            other => {
                let bytes = other.map_or_else(|e| e.into_bytes(), String::into_bytes);
                let all = base64::engine::general_purpose::STANDARD.encode(bytes);
                args["base64Content"] = json!(all);
            }
        }
    };
    let size = |n: usize| match n {
        n if n < 1024 => format!("{n} bytes"),
        n if n < 1024 * 1024 => format!("{} KB", n / 1024),
        n => format!("{:.1} MB", n as f64 / (1024.0 * 1024.0)),
    };

    if let Some((_, id)) = &existing {
        if a.as_google_file.is_some() {
            return Err("`as_google_file` is for a new file".into());
        }
        let found = desk.file(account, id).await?;
        let file = &found["file"];
        let now = one_line(&text(file, "title"));
        others |= !write::file_is_private(&found, &account.email);
        let mut calls = Vec::new();
        let mut shown = lines([("File", now.clone())]);
        if let Some(bytes) = bytes {
            let kind = text(file, "mimeType");
            if kind.starts_with(GOOGLE_FILE) {
                return Err(format!(
                    "{now} is a Google file, whose contents cannot be replaced from here. Save \
                     a new file instead."
                ));
            }
            shown.push(("New contents".into(), size(bytes.len())));
            let mut args = json!({"fileId": id});
            content(&mut args, bytes, a.name.as_deref().unwrap_or(&now));
            calls.push(Call::new(drive, "upload_file_revision", args));
        }
        if a.name.is_some() || parent.is_some() {
            let mut args = json!({"fileId": id});
            put(&mut args, "title", a.name.clone());
            put(&mut args, "parentId", parent);
            calls.push(Call::new(drive, "update_file", args));
            shown.extend(lines([
                ("New name", a.name.unwrap_or_default()),
                ("Move to", folder_name),
            ]));
        }
        if calls.is_empty() {
            return Err("say what to change: `text` or `path`, `name`, or `folder`".into());
        }
        if !write::file_is_private(&found, &account.email) {
            shown.push(("Note".into(), "Other people can see this file.".into()));
        }
        let mut action = single(
            DRIVE_SAVE,
            at,
            others,
            "change a file in Google Drive",
            "Changed",
            now,
            calls,
            Some(""),
            shown,
        );
        action.hint = drive_hint(account);
        return Ok(action);
    }

    let bytes = bytes.ok_or("give `text` or `path`: there is nothing to save")?;
    let name = a
        .name
        .or(own_name)
        .ok_or("the file needs a `name`, like \"notes.md\"")?;
    let mut args = json!({
        "title": name,
        "disableConversionToGoogleType": a.as_google_file != Some(true),
    });
    put(&mut args, "parentId", parent);
    let length = bytes.len();
    content(&mut args, bytes, &name);
    Ok(single(
        DRIVE_SAVE,
        at,
        others,
        "save a file to Google Drive",
        "Saved",
        one_line(&name),
        vec![Call::new(drive, "create_file", args)],
        Some(""),
        lines([
            ("File", name.clone()),
            ("Size", size(length)),
            ("From", a.path.unwrap_or_default()),
            ("Folder", folder_name),
            (
                "Saved as",
                if a.as_google_file == Some(true) {
                    "a Google file, converted".to_string()
                } else {
                    String::new()
                },
            ),
        ]),
    ))
}

async fn share(desk: &Desk<'_>, allowed: &[&Row], a: ShareArgs) -> Result<Action, String> {
    let (account, id) = one_ref(&a.item, allowed, Service::Drive)?;
    let at = desk.target(account, Service::Drive)?;
    let (role, may) = match a.may.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None | Some("read" | "reader" | "view") => ("reader", "read it"),
        Some("comment" | "commenter") => ("commenter", "read it and comment"),
        Some("edit" | "writer" | "write") => ("writer", "read and change it"),
        Some(other) => return Err(format!("`may` is read, comment or edit, not {other:?}")),
    };
    let mut args = json!({"fileId": id, "role": role});
    let with = if a.with.contains('@') {
        let who = addresses("with", std::slice::from_ref(&a.with))?.remove(0);
        args["emailAddress"] = json!(who);
        who
    } else if [
        "anyone",
        "anyone with link",
        "anyone with the link",
        "anyone who has the link",
    ]
    .contains(&a.with.trim().to_ascii_lowercase().as_str())
    {
        args["permissionId"] = json!("anyoneWithLink");
        "anyone who has the link".to_string()
    } else {
        return Err("`with` is one email address, or \"anyone with the link\"".into());
    };
    let found = desk.file(account, &id).await?;
    let name = one_line(&text(&found["file"], "title"));
    let folder = found["file"]["mimeType"] == FOLDER;
    let mut action = single(
        DRIVE_SHARE,
        at,
        true,
        if folder {
            "share a folder"
        } else {
            "share a file"
        },
        "Shared",
        format!("{name} with {with}"),
        vec![Call::new(Service::Drive, "share_file", args)],
        None,
        lines([
            (if folder { "Folder" } else { "File" }, name),
            ("With", with),
            (
                "They can",
                if folder {
                    format!("{may}, and everything in it")
                } else {
                    may.to_string()
                },
            ),
        ]),
    );
    action.hint = drive_hint(account);
    Ok(action)
}

async fn event_save(desk: &Desk<'_>, allowed: &[&Row], a: EventArgs) -> Result<Action, String> {
    let calendar = Service::Calendar;
    let add = addresses("add_guests", &a.add_guests)?;
    let remove = addresses("remove_guests", &a.remove_guests)?;
    let start = a
        .start
        .as_deref()
        .map(|s| When::parse("start", s))
        .transpose()?;
    let end = a
        .end
        .as_deref()
        .map(|s| When::parse("end", s))
        .transpose()?;
    let guests: Vec<Value> = add.iter().map(|g| json!({"email": g})).collect();
    let mut args = json!({});
    put(&mut args, "summary", a.title.clone());
    put(&mut args, "location", a.location.clone());
    put(&mut args, "description", a.notes.clone());
    put(&mut args, "timeZone", a.time_zone.clone());

    let mut when = String::new();
    if let Some(start) = &start {
        let (from, to, shown) = span(start, end.as_ref())?;
        args["startTime"] = json!(from);
        // Without an end, a changed event keeps its length.
        if end.is_some() || a.item.is_none() {
            args["endTime"] = json!(to);
        }
        if matches!(start, When::Day(_)) {
            args["allDay"] = json!(true);
            args["endTime"] = json!(to);
        }
        when = shown;
    } else if let Some(end) = &end {
        if a.item.is_some() && matches!(end, When::Time(..)) {
            args["endTime"] = json!(end.for_google());
            when = format!("until {}", end.shown());
        } else {
            return Err("give `start` too".into());
        }
    }
    let zone = a.time_zone.map(|z| format!(" ({z})")).unwrap_or_default();

    if let Some(item) = &a.item {
        if a.repeat.is_some() {
            return Err("`repeat` is for a new event".into());
        }
        let (account, id) = one_ref(item, allowed, calendar)?;
        let at = desk.target(account, calendar)?;
        put(
            &mut args,
            "addedAttendees",
            (!guests.is_empty()).then_some(guests),
        );
        put(&mut args, "removedAttendeeEmails", full(remove.clone()));
        if args.as_object().is_some_and(|o| o.is_empty()) {
            return Err("say what to change".into());
        }
        args["eventId"] = json!(id);
        let now = desk.event(account, &id).await?;
        let all_day = now["start"]["date"].is_string() && now["start"]["dateTime"].is_null();
        if all_day && start.is_none() && end.is_some() {
            return Err("this event is all day: give `start` too".into());
        }
        if let Some(from @ When::Time(..)) = &start {
            if all_day {
                // It had no length in hours to keep.
                args["allDay"] = json!(false);
                args["endTime"] = json!(span(from, end.as_ref())?.1);
            } else if end.is_none() {
                when = format!("{}, as long as it was", from.shown());
            }
        }
        let private = write::event_is_private(&now);
        let name = event_name(&now);
        let mut shown = lines([
            ("Event", name.clone()),
            ("New title", a.title.unwrap_or_default()),
            (
                "New time",
                if when.is_empty() {
                    when
                } else {
                    format!("{when}{zone}")
                },
            ),
            ("Where", a.location.unwrap_or_default()),
            ("Notes", a.notes.unwrap_or_default()),
            ("Invite", add.join(", ")),
            ("Take off", remove.join(", ")),
        ]);
        if !private {
            shown.push((
                "Note".into(),
                "Other people are on this event and may be told.".into(),
            ));
        }
        return Ok(single(
            EVENT_SAVE,
            at,
            !private || !add.is_empty() || !remove.is_empty(),
            "change an event",
            "Changed the event",
            name,
            vec![Call::new(calendar, "update_event", args)],
            Some(""),
            shown,
        ));
    }

    let account = desk.account_for(allowed, a.account.as_deref(), calendar)?;
    let at = desk.target(account, calendar)?;
    if start.is_none() {
        return Err("a new event needs a `start`".into());
    }
    if !remove.is_empty() {
        return Err("`remove_guests` is for an event that exists".into());
    }
    let title = a.title.ok_or("a new event needs a `title`")?;
    put(
        &mut args,
        "attendees",
        (!guests.is_empty()).then_some(guests),
    );
    if let Some(rule) = &a.repeat {
        let rule = rule.trim();
        let rule = if rule.to_ascii_uppercase().starts_with("RRULE:") {
            rule.to_string()
        } else {
            format!("RRULE:{rule}")
        };
        args["recurrenceData"] = json!([rule]);
    }
    Ok(single(
        EVENT_SAVE,
        at,
        !add.is_empty(),
        if add.is_empty() {
            "add an event"
        } else {
            "add an event and invite people"
        },
        "Added the event",
        format!("{}, {when}", one_line(&title)),
        vec![Call::new(calendar, "create_event", args)],
        Some(""),
        lines([
            ("Event", title),
            ("When", format!("{when}{zone}")),
            ("Repeats", a.repeat.unwrap_or_default()),
            ("Where", a.location.unwrap_or_default()),
            ("Notes", a.notes.unwrap_or_default()),
            ("Invite", add.join(", ")),
        ]),
    ))
}

/// Google's start and end for a span, and the span in words.
fn span(start: &When, end: Option<&When>) -> Result<(String, String, String), String> {
    match (start, end) {
        (When::Day(a), None) => span(start, Some(&When::Day(*a))),
        (When::Day(a), Some(When::Day(b))) => {
            if b < a {
                return Err("`end` is before `start`".into());
            }
            // Google's last day is not included; ours is.
            let after = b.succ_opt().ok_or("`end` is not a real day")?;
            let shown = if a == b {
                format!("{a}, all day")
            } else {
                format!("{a} to {b}, all day")
            };
            Ok((start.for_google(), When::Day(after).for_google(), shown))
        }
        (When::Time(a, offset), end) => {
            let to = match end {
                None => When::Time(*a + chrono::Duration::hours(1), offset.clone()),
                Some(When::Time(b, o)) => {
                    if o == offset && b <= a {
                        return Err("`end` is not after `start`".into());
                    }
                    When::Time(*b, o.clone())
                }
                Some(When::Day(_)) => {
                    return Err("give `start` and `end` both as times or both as days".into())
                }
            };
            let shown = format!("{} to {}", start.shown(), to.shown());
            Ok((start.for_google(), to.for_google(), shown))
        }
        (When::Day(_), Some(When::Time(..))) => {
            Err("give `start` and `end` both as times or both as days".into())
        }
    }
}

async fn respond(desk: &Desk<'_>, allowed: &[&Row], a: RespondArgs) -> Result<Action, String> {
    let calendar = Service::Calendar;
    let (account, id) = one_ref(&a.item, allowed, calendar)?;
    let at = desk.target(account, calendar)?;
    let (status, words) = match a.answer.trim().to_ascii_lowercase().as_str() {
        "yes" | "accept" | "accepted" => ("accepted", "Yes, coming"),
        "no" | "decline" | "declined" => ("declined", "No, not coming"),
        "maybe" | "tentative" => ("tentative", "Maybe"),
        other => return Err(format!("`answer` is yes, no or maybe, not {other:?}")),
    };
    let now = desk.event(account, &id).await?;
    let name = event_name(&now);
    let organizer = text(&now["organizer"], "email");
    let mut args = json!({"eventId": id, "responseStatus": status});
    put(&mut args, "responseComment", a.comment.clone());
    Ok(single(
        EVENT_RESPOND,
        at,
        true,
        "answer an invitation",
        "Answered",
        format!("{words}: {name}"),
        vec![Call::new(calendar, "respond_to_event", args)],
        None,
        lines([
            ("Event", name),
            ("From", organizer),
            ("Answer", words.to_string()),
            ("Comment", a.comment.unwrap_or_default()),
        ]),
    ))
}

async fn task_save(desk: &Desk<'_>, allowed: &[&Row], a: TaskArgs) -> Result<Action, String> {
    let service = Service::Tasks;
    let existing = a
        .item
        .as_deref()
        .map(|r| one_ref(r, allowed, service))
        .transpose()?;
    let account = match &existing {
        Some((r, _)) => r,
        None => desk.account_for(allowed, a.account.as_deref(), service)?,
    };
    let at = desk.target(account, service)?;
    let mut args = json!({});
    put(&mut args, "title", a.title.clone());
    put(&mut args, "description", a.notes.clone());
    for (name, field, given) in [
        ("date", "scheduledDate", &a.date),
        ("deadline", "deadlineDate", &a.deadline),
    ] {
        if let Some(d) = given {
            args[field] = json!(day(name, d)?.to_string());
        }
    }
    if let Some(t) = &a.time {
        let time = ["%H:%M", "%H:%M:%S"]
            .iter()
            .find_map(|f| chrono::NaiveTime::parse_from_str(t, f).ok())
            .ok_or_else(|| format!("`time` must be HH:MM, not {t:?}"))?;
        if a.date.is_none() && existing.is_none() {
            return Err("`time` needs a `date`".into());
        }
        args["scheduledTime"] = json!(time.format("%H:%M:%S").to_string());
    }
    if a.date.is_some() || a.time.is_some() || a.deadline.is_some() {
        // Google reads the days in UTC unless told.
        put(&mut args, "timeZone", iana_time_zone::get_timezone().ok());
    }
    let list = match &a.list {
        None => None,
        Some(name) => {
            let have = desk
                .look(account, service, "list_task_lists", json!({}))
                .await?;
            let all: Vec<&Value> = have["taskLists"].as_array().into_iter().flatten().collect();
            let hit = all
                .iter()
                .find(|l| {
                    l["title"]
                        .as_str()
                        .is_some_and(|t| t.eq_ignore_ascii_case(name))
                })
                .ok_or_else(|| {
                    let names: Vec<String> = all.iter().map(|l| text(l, "title")).collect();
                    format!(
                        "there is no task list {name:?}. There is: {}",
                        names.join(", ")
                    )
                })?;
            Some(text(hit, "id"))
        }
    };
    let time = a.time.map(|t| format!(" {t}")).unwrap_or_default();
    let on = format!("{}{time}", a.date.clone().unwrap_or_default());

    if let Some((_, id)) = &existing {
        let now = desk.task(account, id).await?;
        let name = match one_line(&text(&now, "title")) {
            n if n.is_empty() => "(no title)".to_string(),
            n => n,
        };
        let mut calls = Vec::new();
        if args.as_object().is_some_and(|o| !o.is_empty()) {
            args["taskId"] = json!(id);
            calls.push(Call::new(service, "update_task", args));
        }
        if let Some(list) = list {
            let args = json!({"taskId": id, "destinationTaskListId": list});
            calls.push(Call::new(service, "move_task", args));
        }
        if let Some(done) = a.done {
            let tool = if done {
                "complete_task"
            } else {
                "uncomplete_task"
            };
            calls.push(Call::new(service, tool, json!({"taskId": id})));
        }
        if calls.is_empty() {
            return Err("say what to change".into());
        }
        let private = write::task_is_private(&now);
        let mut shown = lines([
            ("Task", name.clone()),
            ("New title", a.title.unwrap_or_default()),
            ("When", on),
            ("Deadline", a.deadline.unwrap_or_default()),
            ("Notes", a.notes.unwrap_or_default()),
            ("Move to", a.list.unwrap_or_default()),
            (
                "Mark as",
                match a.done {
                    Some(true) => "done".into(),
                    Some(false) => "not done".into(),
                    None => String::new(),
                },
            ),
        ]);
        if !private {
            shown.push((
                "Note".into(),
                "This task is shared with other people.".into(),
            ));
        }
        return Ok(single(
            TASK_SAVE,
            at,
            !private,
            "change a task",
            "Changed the task",
            name,
            calls,
            Some(""),
            shown,
        ));
    }
    if a.done.is_some() {
        return Err("`done` needs the `ref` of a task".into());
    }
    let title = a.title.ok_or("a new task needs a `title`")?;
    put(&mut args, "taskListId", list);
    Ok(single(
        TASK_SAVE,
        at,
        false,
        "add a task",
        "Added the task",
        one_line(&title),
        vec![Call::new(service, "create_task", args)],
        Some(""),
        lines([
            ("Task", title),
            ("When", on),
            ("Deadline", a.deadline.unwrap_or_default()),
            ("Notes", a.notes.unwrap_or_default()),
            ("List", a.list.unwrap_or_default()),
        ]),
    ))
}

async fn trash(desk: &Desk<'_>, allowed: &[&Row], a: TrashArgs) -> Result<Action, String> {
    let items = many(&a.refs, allowed)?;
    let (mut targets, mut usable, mut notes) = (Vec::<Target>::new(), Vec::new(), Vec::new());
    let mut level = Level::On;
    for (service, account, id) in items {
        if service == Service::Contacts || id.starts_with(DRAFT) {
            notes.push(format!(
                "{} cannot be deleted from here.",
                if service == Service::Contacts {
                    "A contact"
                } else {
                    "A draft"
                }
            ));
            continue;
        }
        let known = targets
            .iter()
            .any(|t| t.account.id == account.id && t.service == service);
        if !known {
            match desk.target(account, service) {
                Ok((t, l)) => {
                    targets.push(t);
                    level = level.min(l);
                }
                Err(e) => {
                    if !notes.contains(&e) {
                        notes.push(e);
                    }
                    continue;
                }
            }
        }
        usable.push((service, account, id));
    }
    let looks = usable.into_iter().map(|(service, account, id)| async move {
        let mut folder = false;
        let (name, call) = match service {
            Service::Gmail => {
                let thread = desk.thread(account, &id).await;
                (
                    thread.map(|t| {
                        let n = t["messages"].as_array().map_or(0, Vec::len);
                        let name = t["messages"][0].clone();
                        match n {
                            0 | 1 => subject(&name),
                            n => format!("{} ({n} messages)", subject(&name)),
                        }
                    }),
                    Call::new(service, "trash_thread", json!({"threadId": id})),
                )
            }
            Service::Drive => (
                desk.file(account, &id).await.map(|f| {
                    let mut name = one_line(&text(&f["file"], "title"));
                    folder = f["file"]["mimeType"] == FOLDER;
                    if folder {
                        name.push_str(" (with everything in it)");
                    }
                    if !write::file_is_private(&f, &account.email) {
                        name.push_str(" (others can see it)");
                    }
                    name
                }),
                Call::new(service, "trash_file", json!({"fileId": id})),
            ),
            Service::Calendar => (
                desk.event(account, &id).await.map(|e| {
                    let name = event_name(&e);
                    if write::event_is_private(&e) {
                        name
                    } else {
                        format!("{name} (other people are on it and may be told)")
                    }
                }),
                Call::new(service, "delete_event", json!({"eventId": id})),
            ),
            _ => (
                desk.task(account, &id).await.map(|t| {
                    let name = match one_line(&text(&t, "title")) {
                        n if n.is_empty() => "(no title)".to_string(),
                        n => n,
                    };
                    if write::task_is_private(&t) {
                        name
                    } else {
                        format!("{name} (other people may see it)")
                    }
                }),
                Call::new(service, "delete_task", json!({"taskId": id})),
            ),
        };
        (service, account, id, name, folder, call)
    });
    let found = a_few_at_once(looks.collect()).await;

    let (mut steps, mut shown) = (Vec::new(), Vec::new());
    let accounts: HashSet<&str> = found.iter().map(|(_, a, ..)| a.id.as_str()).collect();
    let several = accounts.len() > 1;
    // What could not be looked at is not deleted, and not in the question.
    targets.retain(|t| {
        found
            .iter()
            .any(|(s, a, _, name, ..)| name.is_ok() && *s == t.service && a.id == t.account.id)
    });
    let hint = found
        .iter()
        .find_map(|(s, a, ..)| (*s == Service::Drive).then(|| drive_hint(a)).flatten());
    for (service, account, id, name, folder, call) in found {
        match name {
            Ok(name) => {
                let label = match service {
                    Service::Gmail => "Email",
                    Service::Drive if folder => "Folder",
                    Service::Drive => "File",
                    Service::Calendar => "Event",
                    _ => "Task",
                };
                shown.push((
                    label.to_string(),
                    if several {
                        format!("{name} [{}]", account.label())
                    } else {
                        name.clone()
                    },
                ));
                steps.push(Step {
                    account: account.clone(),
                    what: name,
                    calls: vec![call],
                    makes: None,
                });
            }
            Err(e) => notes.push(format!("{}/{}/{id}: {e}", service.id(), account.id)),
        }
    }
    if steps.is_empty() {
        return Err(notes.join("\n"));
    }
    let verb = match (&shown[..], steps.len()) {
        ([(label, _)], _) => format!("delete this {}", label.to_lowercase()),
        (_, n) => format!("delete {n} things"),
    };
    Ok(Action {
        tool: TRASH,
        steps,
        targets,
        others: true,
        verb,
        did: "Deleted",
        lines: shown,
        level,
        notes,
        hint,
        new_labels: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// Asking and doing

/// How one step ended.
enum Ended {
    Done(Value),
    /// The user said no, perhaps why.
    No(Option<String>),
    Revise(String),
    Nobody,
    Failed(String),
    /// The calls that were made, and how the next one ended.
    Part(Vec<&'static str>, Box<Ended>),
    /// Google's answer was lost after the call was sent.
    Unknown(String),
    /// Not begun: an earlier one was refused.
    Skipped,
}

/// What a call did, for a thing that takes several.
fn did(call: &Call) -> &'static str {
    match call.tool.as_str() {
        "label_thread" => "labels put on",
        "unlabel_thread" => "labels taken off",
        "upload_file_revision" => "new contents saved",
        "update_file" => "name or folder changed",
        "update_task" => "details changed",
        "move_task" => "moved to the list",
        "complete_task" => "checked off",
        "uncomplete_task" => "opened again",
        _ => "one part done",
    }
}

const STOP: &str = "Stop here. Do not try to do the same thing another way; ask the user what \
                    they want instead.";

/// What a running action needs besides itself.
pub struct Run<'a> {
    pub desk: &'a Desk<'a>,
    /// Nobody is there to ask.
    pub unattended: bool,
    pub ask: &'a Ask<'a>,
    /// Set once something has reached others, or may have.
    pub reached_others: &'a AtomicBool,
    pub model: String,
}

/// How the questions of one action stand.
struct Asking {
    /// The user said yes to all of it, in Kitty's words.
    covered: bool,
    /// They said no to a later question: nothing more is begun.
    stopped: AtomicBool,
    one_at_a_time: tokio::sync::Mutex<()>,
}

impl Action {
    fn place(&self) -> String {
        super::tools::describe(&self.targets)
    }

    /// What an "always allow" would be saved for: the services at Ask.
    fn rules(&self, policy: Option<&AccessPolicy>) -> Vec<String> {
        self.targets
            .iter()
            .filter(|t| t.level(policy) == Level::Ask)
            .map(Target::rule)
            .collect()
    }

    /// Kitty's own question about all of it.
    fn question(&self, run: &Run<'_>) -> Question {
        Question {
            reason: format!("wants to {} ({})", self.verb, self.place()),
            card: json!({
                "by": "kitty",
                "title": self.verb,
                "place": self.place(),
                "model": run.model,
                "lines": self.lines,
                // What the yes takes away.
                "danger": self.tool == TRASH,
            }),
            rules: if self.others {
                Vec::new()
            } else {
                self.rules(run.desk.policy)
            },
        }
    }

    /// Ask whoever must be asked, and do it. `Err` when nothing was done and
    /// the user did not ask for changes either.
    pub async fn carry_out(mut self, run: &Run<'_>) -> Result<String, String> {
        let must_ask = self.others
            || (self.level == Level::Ask
                && !self
                    .rules(run.desk.policy)
                    .iter()
                    .all(|r| run.desk.saved.contains(r)));
        if must_ask && run.unattended {
            return Err(if self.others {
                format!(
                    "Not done: this would {}, which needs the user's yes, and nobody is here to \
                     give it. Say in your answer what is left to do.",
                    self.verb
                )
            } else {
                "Not done: it needs the user's approval, and nobody is here to give it.".into()
            });
        }
        if must_ask {
            match (run.ask)(self.question(run)).await {
                Answered::Yes => {}
                Answered::No(why) => return Err(said_no(why.as_deref())),
                // The call did what it was for, which was to ask.
                Answered::Revise(wish) => return Ok(to_revise(&wish)),
                Answered::Nobody => return Err(format!("Nobody approved it in time. {STOP}")),
            }
        }
        run.desk.mark().await?;
        self.make_labels(run).await?;

        // The yes answers Google's own first question about each thing too.
        let asking = Asking {
            covered: must_ask,
            stopped: AtomicBool::new(false),
            one_at_a_time: tokio::sync::Mutex::new(()),
        };
        let steps = self.steps.iter().map(|s| self.step(s, run, &asking));
        let ended = a_few_at_once(steps.collect()).await;
        self.report(ended)
    }

    async fn make_labels(&mut self, run: &Run<'_>) -> Result<(), String> {
        let hub = run.desk.hub;
        let mut made: Vec<String> = Vec::new();
        for (account, name) in std::mem::take(&mut self.new_labels) {
            let call = Call::new(Service::Gmail, "create_label", json!({"displayName": name}));
            let failed = |why: String| {
                let before = match made.join(", ") {
                    m if m.is_empty() => String::new(),
                    m => format!(" The label {m} was made, and no email was changed."),
                };
                format!("The label {name:?} could not be made: {why}.{before}")
            };
            let id = match hub.call(&account, &call, CALL_TIMEOUT).await {
                Ok(Reply::Done(r)) if r.failure.is_none() => text(&r.data(), "labelId"),
                Ok(Reply::Done(r)) => return Err(failed(r.text)),
                Ok(Reply::Asks(form)) => {
                    let no = hub.answer(&account, *form, Answer::Deny, LOOK_TIMEOUT);
                    if let Err(e) = no.await {
                        tracing::debug!("a refusal did not reach Google: {e}");
                    }
                    return Err(failed("Google asked a question about it".into()));
                }
                Ok(Reply::AsksSomethingElse) => {
                    return Err(failed("Google asked a question about it".into()))
                }
                Err(e) => return Err(failed(e.to_string())),
            };
            if id.is_empty() {
                return Err(failed("Google did not say its id".into()));
            }
            made.push(format!("{name:?}"));
            let stand_in = format!("{NEW_LABEL}{name}");
            for step in self.steps.iter_mut().filter(|s| s.account.id == account.id) {
                for call in &mut step.calls {
                    for l in call.args["labelIds"].as_array_mut().into_iter().flatten() {
                        if *l == stand_in {
                            *l = json!(id);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn step(&self, step: &Step, run: &Run<'_>, asking: &Asking) -> Ended {
        let mut last = Value::Null;
        for (i, call) in step.calls.iter().enumerate() {
            let ended = if asking.stopped.load(Ordering::SeqCst) {
                Ended::Skipped
            } else {
                self.make(step, call, run, asking).await
            };
            match ended {
                Ended::Done(v) => last = v,
                other if i == 0 => return other,
                other => {
                    let made = step.calls[..i].iter().map(did).collect();
                    return Ended::Part(made, Box::new(other));
                }
            }
        }
        Ended::Done(last)
    }

    /// One call, with Google's questions about it.
    async fn make(&self, step: &Step, call: &Call, run: &Run<'_>, asking: &Asking) -> Ended {
        let hub = run.desk.hub;
        let mut forms = 0;
        let mut reply = hub.call(&step.account, call, CALL_TIMEOUT).await;
        let ended = loop {
            let form = match reply {
                Ok(Reply::Done(r)) => {
                    break match r.failure {
                        None => Ended::Done(r.into_data().0),
                        // Whoever was asked here said yes: a no ends this
                        // below.
                        Some(Failure::Denied) if forms > 0 => Ended::Failed(format!(
                            "Google refused it after it was approved: {}",
                            r.text
                        )),
                        Some(Failure::BlockedByAdmin) => Ended::Failed(format!(
                            "the account's administrator does not allow it: {}",
                            r.text
                        )),
                        Some(_) => Ended::Failed(r.text),
                    };
                }
                Ok(Reply::Asks(form)) => form,
                Ok(Reply::AsksSomethingElse) => {
                    break Ended::Failed(
                        "Google asked something Kitty cannot show. The user can do this at \
                         Google itself."
                            .into(),
                    )
                }
                Err(e) if e.may_have_run() => {
                    if self.others {
                        run.reached_others.store(true, Ordering::SeqCst);
                    }
                    break Ended::Unknown(e.to_string());
                }
                Err(e) => break Ended::Failed(e.to_string()),
            };
            forms += 1;
            let refused = if forms > MOST_FORMS {
                Some(Ended::Failed(
                    "Google kept asking about it, so it was given up. The user can do this at \
                     Google itself."
                        .into(),
                ))
            } else if asking.stopped.load(Ordering::SeqCst) {
                Some(Ended::Skipped)
            } else if asking.covered && forms == 1 {
                None
            } else if run.unattended {
                Some(Ended::Nobody)
            } else {
                // One question at a time, and none after a no.
                let _one = asking.one_at_a_time.lock().await;
                if asking.stopped.load(Ordering::SeqCst) {
                    Some(Ended::Skipped)
                } else {
                    let answer =
                        (run.ask)(self.google_question(step, call, &form, &run.model)).await;
                    let refused = match answer {
                        Answered::Yes => None,
                        Answered::No(why) => Some(Ended::No(why)),
                        Answered::Revise(wish) => Some(Ended::Revise(wish)),
                        Answered::Nobody => Some(Ended::Nobody),
                    };
                    if refused.is_some() {
                        asking.stopped.store(true, Ordering::SeqCst);
                    }
                    refused
                }
            };
            if let Some(refused) = refused {
                // So that Google does not wait for it. The call has not run
                // and does not, whatever comes back.
                if let Err(e) = hub
                    .answer(&step.account, *form, Answer::Deny, LOOK_TIMEOUT)
                    .await
                {
                    tracing::debug!("a refusal did not reach Google: {e}");
                }
                break refused;
            }
            reply = hub
                .answer(&step.account, *form, Answer::AllowOnce, CALL_TIMEOUT)
                .await;
        };
        if self.others && matches!(ended, Ended::Done(_)) {
            run.reached_others.store(true, Ordering::SeqCst);
        }
        ended
    }

    /// Google's own question, in Google's words.
    fn google_question(&self, step: &Step, call: &Call, form: &Form, model: &str) -> Question {
        let place = format!("{} in {}", call.service.label(), step.account.label());
        Question {
            reason: format!("wants to {} ({place})", self.verb),
            card: json!({
                "by": "google",
                "title": self.verb,
                "place": place,
                "model": model,
                "message": visible(&form.message),
                "question": visible(&form.question),
                "allow": visible(&form.allow_label),
                "deny": visible(&form.deny_label),
                "danger": self.tool == TRASH,
            }),
            rules: Vec::new(),
        }
    }

    /// What the model is told.
    fn report(self, ended: Vec<Ended>) -> Result<String, String> {
        let (mut out, mut done) = (Vec::new(), 0);
        let (mut no, mut revise, mut nobody, mut skipped) = (None, None, false, 0);
        let (mut in_part, mut failed) = (false, false);
        let several = self.steps.len() > 1;
        for (step, end) in self.steps.iter().zip(ended) {
            let what = &step.what;
            let end = match end {
                Ended::Part(made, rest) => {
                    in_part = true;
                    out.push(format!(
                        "Only partly done: {what}: {}. The rest was not.",
                        made.join(", ")
                    ));
                    *rest
                }
                end => end,
            };
            if several && matches!(end, Ended::No(_) | Ended::Revise(_) | Ended::Nobody) {
                out.push(format!("Not done: {what}."));
            }
            match end {
                Ended::Done(data) => {
                    done += 1;
                    let mut line = format!("{}: {what}", self.did);
                    if let Some(kind) = step.makes {
                        let id = text(&data, "id");
                        if !id.is_empty() {
                            let service = step.calls[0].service.id();
                            line.push_str(&format!(
                                "\nref: {service}/{}/{kind}{id}",
                                step.account.id
                            ));
                        }
                    }
                    for field in ["viewUrl", "htmlLink", "link", "shareableLink"] {
                        let link = text(&data, field);
                        if !link.is_empty() {
                            line.push_str(&format!("\nlink: {link}"));
                            break;
                        }
                    }
                    out.push(line);
                }
                Ended::No(why) => no = Some(why),
                Ended::Revise(wish) => revise = Some(wish),
                Ended::Nobody => nobody = true,
                Ended::Failed(e) => {
                    failed = true;
                    out.push(format!("Not done: {what}: {}", e.trim()));
                }
                // Taken apart above; there is none inside another.
                Ended::Part(..) => {}
                Ended::Unknown(e) => out.push(format!(
                    "Not known whether it was done: {what}. {e}. Do NOT do it again. Check first \
                     with google_search{}, and tell the user.",
                    if self.tool == MAIL_SEND {
                        " (query \"in:sent\", sources [\"gmail\"])"
                    } else if self.tool == MAIL_ORGANIZE {
                        " (sources [\"gmail\"], `all_mail` true)"
                    } else {
                        ""
                    }
                )),
                Ended::Skipped => skipped += 1,
            }
        }
        if several && done == self.steps.len() {
            // Fifty lines that say the same help nobody.
            out = vec![format!("{}: all {done}.", self.did)];
        }
        let asked_to_revise = revise.is_some();
        if let Some(wish) = revise {
            out.push(if done > 0 || in_part {
                format!(
                    "For the rest the user asked for changes: {}\nCall again for what is not \
                     done, changed accordingly.",
                    wish.trim()
                )
            } else {
                to_revise(&wish)
            });
        } else if let Some(why) = no {
            out.push(said_no(why.as_deref()));
        } else if nobody {
            out.push(format!(
                "Google's question was not answered, so it was not done. {STOP}"
            ));
        }
        if skipped > 0 {
            out.push(format!("{skipped} more were left as they are."));
        }
        out.extend(self.notes);
        out.extend(self.hint.filter(|_| failed).map(str::to_string));
        let out = out.join("\n");
        if done > 0 || in_part || asked_to_revise {
            Ok(out)
        } else {
            Err(out)
        }
    }
}

/// The user wants it otherwise: the model is to try again, not to stop.
pub fn to_revise(wish: &str) -> String {
    format!(
        "Not done yet. The user asked for changes: {}\nChange the call accordingly and make it \
         again.",
        wish.trim()
    )
}

fn said_no(why: Option<&str>) -> String {
    match why.map(str::trim).filter(|w| !w.is_empty()) {
        Some(why) => format!("The user said no: {why}\nIt was not done. {STOP}"),
        None => format!("The user said no, so it was not done. {STOP}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_addresses() {
        let good = [
            "ana@example.com".to_string(),
            "Bo <bo@mail.example.org>".to_string(),
        ];
        assert_eq!(
            addresses("to", &good).unwrap(),
            ["ana@example.com", "bo@mail.example.org"]
        );
        for bad in [
            "ana",
            "ana@localhost",
            "ana@example.com bo@example.com",
            "ana@example.com\nbcc: x@example.com",
            "ana@exa\u{200B}mple.com",
            "@example.com",
        ] {
            assert!(addresses("to", &[bad.to_string()]).is_err(), "{bad:?}");
        }
        let a: SendArgs =
            serde_json::from_value(json!({"to": "a@x.org, b@x.org", "cc": null})).unwrap();
        assert_eq!(a.to, ["a@x.org", "b@x.org"]);
        assert!(a.cc.is_empty());
    }

    #[test]
    fn everyone_on_it_stays_on_it() {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let on = Answering {
            message: "m".into(),
            from: String::new(),
            subject: String::new(),
            to: list(&["ana@x.org", "bo@x.org"]),
            cc: list(&["cy@x.org"]),
        };
        assert_eq!(
            recipients(
                &on,
                true,
                list(&["Ana@x.org", "di@x.org"]),
                list(&["bo@x.org"])
            ),
            (
                list(&["ana@x.org", "bo@x.org", "di@x.org"]),
                list(&["cy@x.org"])
            )
        );
        assert_eq!(
            recipients(&on, false, list(&["di@x.org"]), vec![]),
            (list(&["di@x.org"]), vec![])
        );
        assert_eq!(recipients(&on, false, vec![], vec![]).0, on.to);
    }

    #[test]
    fn times_and_days() {
        let parse = |s: &str| When::parse("start", s);
        let go = |a: &str, b: Option<&str>| {
            let b = b.map(|b| parse(b).unwrap());
            span(&parse(a).unwrap(), b.as_ref())
        };
        assert_eq!(
            go("2027-01-31T14:00", None).unwrap(),
            (
                "2027-01-31T14:00:00".into(),
                "2027-01-31T15:00:00".into(),
                "2027-01-31 14:00 to 2027-01-31 15:00".into()
            )
        );
        // The last day is included; Google's is not.
        assert_eq!(
            go("2027-01-30", Some("2027-01-31")).unwrap().1,
            "2027-02-01T00:00:00"
        );
        assert_eq!(go("2027-01-31", None).unwrap().2, "2027-01-31, all day");
        // An offset stays as it was written.
        assert_eq!(
            go(
                "2027-01-31T14:00:00-05:00",
                Some("2027-01-31 15:30:00-05:00")
            )
            .unwrap()
            .1,
            "2027-01-31T15:30:00-05:00"
        );
        assert_eq!(
            parse("2027-01-31T14:00:00.000Z").unwrap().for_google(),
            "2027-01-31T14:00:00Z"
        );
        assert!(parse("2027-01-31T14:00+05:30").is_ok());
        assert!(go("2027-01-31T14:00", Some("2027-01-31T13:00")).is_err());
        assert!(go("2027-01-31", Some("2027-01-31T13:00")).is_err());
        assert!(go("2027-01-31", Some("2027-01-30")).is_err());
        for bad in [
            "tomorrow",
            "31/01/2027",
            "2027-02-30",
            "é",
            "",
            "2027-01-31T14:00-soon",
            "2027-01-31T14:00+99:99",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn gmails_own_labels_are_not_labels() {
        let have = json!({"labels": [
            {"labelId": "TRASH", "name": "TRASH", "labelType": "SYSTEM"},
            {"labelId": "Label_1", "name": "Bills", "labelType": "USER"},
        ]});
        assert_eq!(label_id(&have, "bills").unwrap().unwrap(), "Label_1");
        assert_eq!(label_id(&have, "Travel").unwrap(), None);
        assert_eq!(label_id(&have, "important").unwrap().unwrap(), "IMPORTANT");
        for own in ["Trash", "spam", "INBOX"] {
            assert!(label_id(&have, own).is_err(), "{own}");
        }
    }

    #[tokio::test]
    async fn only_the_chats_files_are_taken() {
        let (mine, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let inside = mine.path().join("a.txt");
        let outside = other.path().join("b.txt");
        std::fs::write(&inside, "a").unwrap();
        std::fs::write(&outside, "b").unwrap();
        let allowed = [mine.path().to_string_lossy().into_owned()];
        let files = Files {
            allowed: &allowed,
            anywhere: false,
            protected: None,
        };
        let open = |p: &std::path::Path| p.to_string_lossy().into_owned();
        assert_eq!(
            files.open(&open(&inside)).await.unwrap(),
            ("a.txt".into(), b"a".to_vec())
        );
        assert!(files.open(&open(&outside)).await.is_err());
        let up = mine
            .path()
            .join("..")
            .join(other.path().file_name().unwrap())
            .join("b.txt");
        assert!(files.open(&open(&up)).await.is_err());
        assert!(files.open(&open(mine.path())).await.is_err());
        // Judged from one place, it would be read from another.
        assert!(files.open("a.txt").await.is_err());
        if cfg!(windows) {
            assert!(files.open(&format!("{}:b", open(&inside))).await.is_err());
        }
        // "Anywhere" still needs to know what is protected.
        let files = Files {
            anywhere: true,
            ..files
        };
        assert!(files.open(&open(&outside)).await.is_err());
    }
}

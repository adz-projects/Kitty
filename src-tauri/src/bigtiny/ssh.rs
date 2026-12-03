//! `/ssh`: work on a server from a chat — look around, propose a plan, run
//! approved scripts.
//!
//! Kitty marks the chat as a `/ssh` chat (the engine's `ssh_draft` metadata
//! key, naming the host), which is what offers the model the engine's three
//! `ssh` tools (`BigTinyV2/daemon/src/ssh_draft/`), and hands the model a
//! brief: the server, what the last connection test found there, how sudo
//! works on it, and the rules for scripts. The engine connects to nothing.
//! Every call pauses for approval, and Kitty does the work before it answers:
//!
//! - `ssh_inspect`: a command that only reads (`ssh::readonly`) runs at once;
//!   anything else waits for the user on a card.
//! - `propose_ssh_plan`: the plan card (Approve / Revise / Reject), answered
//!   like any approval.
//! - `run_ssh_script`: the script card shows the script, its files, whether it
//!   runs as root, and a password box when sudo needs one. Run saves a copy
//!   of the script in the chat's folder, uploads and runs it
//!   (`ssh::run::run_script`), streams its output to the card
//!   (`ssh://output`), and saves the whole log next to the copy.
//!
//! Before it answers `allow`, Kitty records what happened under the engine's
//! result key for that call (`ssh_result:` and a hash of the command or the
//! script), which is what the tool reports to the model.

use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager};

use crate::bigtiny::turn_text::InlineDocument;
use crate::ssh::diff::{self, DiffLine, Remote};
use crate::ssh::hosts::{self, ConfigEntry, KittyHost, SudoMode};
use crate::ssh::run::{self, Outcome};
use crate::ssh::{exe, readonly};

pub const INSPECT_TOOL: &str = "ssh_inspect";
pub const RUN_TOOL: &str = "run_ssh_script";

/// The engine's session-metadata key for a `/ssh` chat.
pub const META_SSH_DRAFT: &str = "ssh_draft";

/// The label the brief carries in the chat.
pub const BRIEF_LABEL: &str = "Server instructions";

/// Most a script and its files may weigh together.
const MAX_UPLOAD_BYTES: usize = 1024 * 1024;

/// Where Kitty records what running `what` did, for the engine's tool to
/// report. Must match `ssh_draft::result_key` in the engine.
pub fn result_key(what: &str) -> String {
    let digest = Sha256::digest(what.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("ssh_result:{hex}")
}

/// Which of Kitty's hosts a `/ssh` request is about: its first word when that
/// names one, else the only host there is.
pub fn resolve_host(text: &str, hosts: &[KittyHost]) -> Result<String, String> {
    if hosts.is_empty() {
        return Err(
            "Kitty has no servers yet. Add one in Settings \u{2192} Remote hosts.".to_string(),
        );
    }
    if let Some(first) = text.split_whitespace().next() {
        let first = first.trim_end_matches([':', ',']);
        if let Some(h) = hosts.iter().find(|h| h.alias.eq_ignore_ascii_case(first)) {
            return Ok(h.alias.clone());
        }
    }
    if hosts.len() == 1 {
        return Ok(hosts[0].alias.clone());
    }
    let names: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
    Err(format!(
        "Say which server first: /ssh {} \u{2026} (Kitty's servers: {}).",
        names[0],
        names.join(", ")
    ))
}

fn sudo_line(sudo: SudoMode) -> &'static str {
    match sudo {
        SudoMode::Nopasswd => {
            "Sudo works here without a password: a script with as_root runs as root once the \
             user approves it."
        }
        SudoMode::Password => {
            "Sudo needs the user's password here: they type it on the script's card when a \
             script has as_root."
        }
        SudoMode::None => {
            "As far as Kitty knows the login user cannot use sudo here, so scripts run as that \
             user only. If the work needs root, say so rather than trying."
        }
    }
}

/// What a script must do differently on a Mac.
const MACOS_NOTE: &str = "- This is a Mac, not Linux: packages come from Homebrew (`brew`, \
     never as root), services from launchd (`launchctl`, `brew services`), not systemd or \
     apt. Its tools are BSD ones (`sed -i ''`, `date -v`, `stat -f`) and /bin/bash is 3.2, \
     so no `mapfile` or associative arrays.\n";

/// The turn's brief: the server, and how to work on it.
pub fn brief(host: &KittyHost, entry: Option<&ConfigEntry>) -> InlineDocument {
    let mut s = String::new();
    let mut whom = String::new();
    if let Some(e) = entry {
        if let Some(u) = &e.user {
            whom.push_str(u);
            whom.push('@');
        }
        whom.push_str(e.hostname.as_deref().unwrap_or(&host.alias));
        if let Some(p) = e.port.filter(|p| *p != 22) {
            whom.push_str(&format!(":{p}"));
        }
    }
    s.push_str(&format!(
        "You are working on the server \u{201c}{}\u{201d}{} over SSH. Kitty runs every command \
         for you through the tools below; never write ssh or scp commands yourself, and do not \
         use the local shell for the server.\n\n",
        host.alias,
        if whom.is_empty() {
            String::new()
        } else {
            format!(" ({whom})")
        }
    ));
    if let Some(f) = &host.facts {
        s.push_str("What Kitty found there");
        s.push_str(&format!(" ({}):\n", f.checked_at.get(..10).unwrap_or("")));
        if !f.os.is_empty() {
            s.push_str(&format!("- System: {} ({})\n", f.os, f.kernel));
        }
        if !f.user.is_empty() {
            s.push_str(&format!(
                "- Logs in as: {} (groups: {})\n",
                f.user,
                f.groups.join(" ")
            ));
        }
        if !f.has.is_empty() {
            s.push_str(&format!("- Has: {}\n", f.has.join(", ")));
        }
        if f.is_macos() {
            s.push_str(MACOS_NOTE);
        }
    }
    s.push_str(&format!("- {}\n", sudo_line(host.sudo)));
    s.push_str(
        "\nHow to work:\n\
         1. Look first. Use ssh_inspect to read how the server is set up: config files, \
         installed packages, containers, services, ports, logs, disk space. One command per \
         call; several calls at once are fine. Commands that only read run straight away. Pipes \
         are fine, but `;`, `&&`, redirects into files and sudo make the user approve that \
         command, so keep inspection to plain reads.\n\
         2. If the user only asked a question, answer it from what you found. Stop there.\n\
         3. To change anything, call propose_ssh_plan first: the goal, what you found, the \
         steps, what it touches, how you will check it worked, how to undo it, and whether it \
         needs root. Wait for approval. If the user asks for revisions, call it again with the \
         whole revised plan.\n\
         4. Once approved, carry it out with run_ssh_script, one script per call. The user \
         sees each script and approves it before it runs. Rules for scripts:\n\
         - Start with `#!/usr/bin/env bash` and `set -euo pipefail`.\n\
         - Safe to run twice: check before you add or create anything.\n\
         - Before changing an existing file, copy it, keeping its path, under \
         /var/backups/kitty/$(date +%Y%m%d-%H%M%S)/ when the script runs as root, or \
         $HOME/.kitty-backups/$(date +%Y%m%d-%H%M%S)/ when it does not; `mkdir -p` that \
         folder first, and echo where the copy is.\n\
         - Nothing may wait for input: no editors, no `read`, no interactive prompts; with \
         apt, `export DEBIAN_FRONTEND=noninteractive` and `apt-get -y`.\n\
         - Put whole config, compose or unit files in `files` and install them with `install \
         -m 644 <name> <destination>`; the script runs from a folder that holds them. Prefer \
         that to editing a file in place with sed.\n\
         - echo a line before each step, so the output reads as a log, and end with checks \
         that prove it worked (`nginx -t`, `systemctl is-active`, `docker ps`, `curl -fsS`), \
         failing if they do not pass.\n\
         - Set as_root when the script needs root; then do not write sudo inside it. Leave it \
         false otherwise.\n\
         - Keep secrets out of scripts and output. If the work needs a password or token, ask \
         the user to put it on the server themselves and tell you where.\n\
         5. Read each result (exit code and output) before the next script. If one fails, find \
         out why with ssh_inspect, say so in a sentence, and run a corrected script. Never run \
         the same script again unchanged.\n\
         6. Finish with a short summary: what changed, where the backups are, how to undo it.\n\n\
         Never delete data, volumes, databases or users unless the user asked for exactly that, \
         and never change SSH or the firewall in a way that could lock the user out, without \
         saying so plainly in the plan. If the request is unclear, ask one short question \
         first.\n",
    );
    InlineDocument {
        label: BRIEF_LABEL.to_string(),
        content: s,
        pinned: false,
    }
}

/// Make `session_id` a `/ssh` chat on the host the request names, and return
/// the brief that rides with it.
pub async fn prepare(
    app: &AppHandle,
    session_id: &str,
    text: &str,
) -> Result<InlineDocument, String> {
    if !exe::available() {
        return Err(exe::MISSING.to_string());
    }
    let hosts = hosts::kitty_hosts();
    let alias = resolve_host(text, &hosts)?;
    let host = hosts
        .into_iter()
        .find(|h| h.alias == alias)
        .ok_or("That server is no longer in Kitty's list.")?;
    let client = crate::bigtiny::client::ensure_client(app)?;
    // An engine from before /ssh has no `ssh` server to offer the tools from.
    let servers = crate::bigtiny::mcp::list_servers(&client).await?;
    if !servers
        .iter()
        .any(|s| s.name == "ssh" && s.status == "connected")
    {
        return Err("no ssh server".to_string());
    }
    client
        .patch_json(
            &format!("/api/chat/{session_id}/config"),
            &json!({ META_SSH_DRAFT: {
                "host": host.alias,
                "started_at": Local::now().to_rfc3339(),
            } }),
        )
        .await?;
    let entry = hosts::config_entries()
        .into_iter()
        .find(|e| e.alias == host.alias);
    Ok(brief(&host, entry.as_ref()))
}

/// The user-facing message for a `prepare` failure.
pub fn prepare_error(e: &str) -> String {
    if e.contains("no ssh server") {
        "Kitty's engine is older than this Kitty and has no /ssh yet. It updates when it \
         restarts: on its own once nothing is using it, or from the banner."
            .to_string()
    } else {
        e.to_string()
    }
}

/// The host a `/ssh` chat works on.
async fn host_of(app: &AppHandle, session_id: &str) -> Result<KittyHost, String> {
    let client = crate::bigtiny::client::ensure_client(app)?;
    let meta = crate::bigtiny::sessions::metadata(&client, session_id).await;
    let alias = meta
        .get(META_SSH_DRAFT)
        .and_then(|d| d.get("host"))
        .and_then(Value::as_str)
        .ok_or("This chat is not working on a server.")?
        .to_string();
    hosts::kitty_host(&alias).ok_or_else(|| {
        format!("\u{201c}{alias}\u{201d} is no longer in Settings \u{2192} Remote hosts.")
    })
}

/// Record what running `what` did, for the tool to report.
async fn record(
    app: &AppHandle,
    session_id: &str,
    what: &str,
    outcome: &Outcome,
) -> Result<(), String> {
    let client = crate::bigtiny::client::ensure_client(app)?;
    client
        .patch_json(
            &format!("/api/chat/{session_id}/config"),
            &json!({ result_key(what): outcome }),
        )
        .await
        .map(|_| ())
}

/// The call behind `action_id`, as the engine paused it (not as the webview
/// passes it back).
fn pending_args(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
    tool: &str,
) -> Result<Value, String> {
    let state = app.state::<crate::state::AppState>();
    let pending = state.pending_approvals.lock().unwrap();
    pending
        .get(action_id)
        .filter(|p| p.session_id == session_id && p.tool_name == tool)
        .map(|p| p.tool_args.clone())
        .ok_or_else(|| "This is no longer waiting for an answer.".to_string())
}

fn inspect_command(args: &Value) -> String {
    args.get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Run `command` on the chat's host, record it, and allow the call.
async fn do_inspect(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
    command: &str,
) -> Result<Outcome, String> {
    let host = host_of(app, session_id).await?;
    let outcome = run::inspect(&host.alias, command).await;
    record(app, session_id, command, &outcome).await?;
    crate::lifecycle::app_events::approve(app, session_id, action_id, "allow", None, None).await?;
    Ok(outcome)
}

/// An `ssh_inspect` call just paused. A read-only command runs now and is
/// answered: `None`. Anything else needs the user: the warning to show.
pub async fn on_inspect_pause(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
    args: &Value,
) -> Option<String> {
    let command = inspect_command(args);
    if !readonly::is_read_only(&command) {
        return Some(
            "This command may change the server, so it waits for you. Run it only if that is \
             what you want."
                .to_string(),
        );
    }
    match do_inspect(app, session_id, action_id, &command).await {
        Ok(_) => None,
        Err(e) => Some(format!("Kitty could not run this on its own: {e}")),
    }
}

/// The user said Run on an `ssh_inspect` card.
pub async fn inspect_apply(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
) -> Result<Outcome, String> {
    let args = pending_args(app, session_id, action_id, INSPECT_TOOL)?;
    let command = inspect_command(&args);
    if command.trim().is_empty() {
        return Err("There is no command to run.".to_string());
    }
    do_inspect(app, session_id, action_id, &command).await
}

#[derive(Debug, Default, Deserialize)]
struct PlanArgs {
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    findings: Option<String>,
    #[serde(default)]
    steps: Option<Vec<Value>>,
    #[serde(default)]
    changes: Option<Vec<Value>>,
    #[serde(default)]
    verify: Option<String>,
    #[serde(default)]
    rollback: Option<String>,
    #[serde(default)]
    needs_root: Option<bool>,
}

/// A proposed plan as its card shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanView {
    pub goal: String,
    pub findings: Option<String>,
    pub steps: Vec<String>,
    pub changes: Vec<String>,
    pub verify: Option<String>,
    pub rollback: Option<String>,
    pub needs_root: bool,
}

fn text(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn strings(v: Option<Vec<Value>>) -> Vec<String> {
    v.unwrap_or_default()
        .into_iter()
        .filter_map(|x| match x {
            Value::String(s) => Some(s),
            Value::Null => None,
            other => Some(other.to_string()),
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn plan_view(args: &Value) -> PlanView {
    let a: PlanArgs = serde_json::from_value(args.clone()).unwrap_or_default();
    PlanView {
        goal: text(a.goal).unwrap_or_default(),
        findings: text(a.findings),
        steps: strings(a.steps),
        changes: strings(a.changes),
        verify: text(a.verify),
        rollback: text(a.rollback),
        needs_root: a.needs_root.unwrap_or(false),
    }
}

#[derive(Debug, Default, Deserialize)]
struct FileArg {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RunArgs {
    #[serde(default)]
    purpose: Option<String>,
    #[serde(default)]
    script: Option<String>,
    #[serde(default)]
    files: Option<Vec<FileArg>>,
    #[serde(default)]
    as_root: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScriptFileView {
    pub name: String,
    pub content: String,
}

/// A script waiting to run, as its card shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScriptView {
    pub host: String,
    pub purpose: String,
    pub script: String,
    pub files: Vec<ScriptFileView>,
    pub as_root: bool,
    pub sudo: SudoMode,
    /// What keeps it from running as it stands.
    pub problems: Vec<String>,
    /// Worth knowing, but no reason not to run it.
    pub notes: Vec<String>,
}

/// A name the uploaded file can have: plain, no folders, not the script's.
fn valid_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name != "run.sh"
        && name != "output.log"
        && !name.starts_with('.')
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Read and check a `run_ssh_script` call for `host`.
pub fn script_view(args: &Value, host: Option<&KittyHost>, host_name: &str) -> ScriptView {
    let a: RunArgs = serde_json::from_value(args.clone()).unwrap_or_default();
    let mut problems = Vec::new();
    let mut notes = Vec::new();
    let script = a.script.unwrap_or_default();
    if script.trim().is_empty() {
        problems.push("The script is empty.".to_string());
    }
    let mut files = Vec::new();
    let mut total = script.len();
    for f in a.files.unwrap_or_default() {
        let name = f.name.unwrap_or_default().trim().to_string();
        let content = f.content.unwrap_or_default();
        total += content.len();
        if !valid_file_name(&name) {
            problems.push(format!(
                "\u{201c}{name}\u{201d} is not a usable file name (letters, digits, . _ - only; \
                 no folders)."
            ));
        } else if files.iter().any(|x: &ScriptFileView| x.name == name) {
            problems.push(format!("Two files are called \u{201c}{name}\u{201d}."));
        }
        files.push(ScriptFileView { name, content });
    }
    if total > MAX_UPLOAD_BYTES {
        problems.push("The script and its files are over 1 MB together.".to_string());
    }
    let as_root = a.as_root.unwrap_or(false);
    let sudo = host.map(|h| h.sudo).unwrap_or_default();
    match host {
        None => problems.push(format!(
            "\u{201c}{host_name}\u{201d} is no longer in Settings \u{2192} Remote hosts."
        )),
        Some(h) if as_root && h.sudo == SudoMode::None => notes.push(format!(
            "Kitty thinks {} has no sudo for this user, so running as root will probably fail. \
             Change it in Settings \u{2192} Remote hosts if it does.",
            h.alias
        )),
        _ => {}
    }
    if as_root && script.lines().any(|l| l.trim_start().starts_with("sudo ")) {
        notes.push("The script runs as root and also calls sudo, which is not needed.".to_string());
    }
    ScriptView {
        host: host_name.to_string(),
        purpose: text(a.purpose).unwrap_or_default(),
        script,
        files,
        as_root,
        sudo,
        problems,
        notes,
    }
}

/// The card's view of a pending `run_ssh_script`.
pub async fn preview_script(
    app: &AppHandle,
    session_id: &str,
    args: &Value,
) -> Result<ScriptView, String> {
    let client = crate::bigtiny::client::ensure_client(app)?;
    let meta = crate::bigtiny::sessions::metadata(&client, session_id).await;
    let alias = meta
        .get(META_SSH_DRAFT)
        .and_then(|d| d.get("host"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let host = hosts::kitty_host(&alias);
    Ok(script_view(args, host.as_ref(), &alias))
}

/// What one of a script's files would change on the server.
#[derive(Debug, Clone, Serialize)]
pub struct FileDiff {
    pub name: String,
    /// Where it goes, as the server resolved it; `None` when the script does
    /// not say plainly.
    pub path: Option<String>,
    /// `new`, `changed`, `same`, `unreadable` (the login user cannot read
    /// the current copy), `large` (too large to compare), `binary`, or
    /// `unknown` (Kitty cannot tell where it goes).
    pub status: &'static str,
    /// The changed lines with their context, for `changed`.
    pub lines: Vec<DiffLine>,
    pub added: usize,
    pub removed: usize,
}

impl FileDiff {
    fn just(name: String, path: Option<String>, status: &'static str) -> Self {
        Self {
            name,
            path,
            status,
            lines: Vec::new(),
            added: 0,
            removed: 0,
        }
    }
}

/// What the files of the pending `run_ssh_script` behind `action_id` would
/// change: where the script installs each, compared with the server's copy
/// (read in one read-only connection, as root only where sudo needs no
/// password and the script runs as root anyway).
pub async fn script_diffs(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
) -> Result<Vec<FileDiff>, String> {
    let args = pending_args(app, session_id, action_id, RUN_TOOL)?;
    let host = host_of(app, session_id).await?;
    let view = script_view(&args, Some(&host), &host.alias);
    let names: Vec<String> = view.files.iter().map(|f| f.name.clone()).collect();
    let targets = diff::targets(&view.script, &names);
    let known: Vec<(String, String)> = targets
        .iter()
        .filter_map(|(n, d)| Some((n.clone(), d.clone()?)))
        .collect();
    let as_root = view.as_root && host.sudo == SudoMode::Nopasswd;
    let mut remote = diff::fetch(&host.alias, &known, as_root).await?.into_iter();
    let mut out = Vec::new();
    for (name, dest) in targets {
        let content = view
            .files
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.content.replace("\r\n", "\n"))
            .unwrap_or_default();
        let Some(dest) = dest else {
            out.push(FileDiff::just(name, None, "unknown"));
            continue;
        };
        out.push(match remote.next().flatten() {
            None => FileDiff::just(name, Some(dest), "unknown"),
            Some(Remote::Missing { path }) => FileDiff {
                added: content.lines().count(),
                ..FileDiff::just(name, Some(path), "new")
            },
            Some(Remote::Unreadable { path }) => FileDiff::just(name, Some(path), "unreadable"),
            Some(Remote::Large { path }) => FileDiff::just(name, Some(path), "large"),
            Some(Remote::File { path, bytes }) => match String::from_utf8(bytes) {
                Err(_) => FileDiff::just(name, Some(path), "binary"),
                Ok(old) => match diff::line_diff(&old.replace("\r\n", "\n"), &content) {
                    None => FileDiff::just(name, Some(path), "large"),
                    Some(lines) if lines.is_empty() => FileDiff::just(name, Some(path), "same"),
                    Some(lines) => FileDiff {
                        added: lines.iter().filter(|l| l.kind == "add").count(),
                        removed: lines.iter().filter(|l| l.kind == "del").count(),
                        lines,
                        ..FileDiff::just(name, Some(path), "changed")
                    },
                },
            },
        });
    }
    Ok(out)
}

/// A short, safe folder-name piece from a script's purpose.
fn slug(purpose: &str) -> String {
    let s: String = purpose
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let s = s
        .split('-')
        .filter(|w| !w.is_empty())
        .take(6)
        .collect::<Vec<_>>()
        .join("-");
    if s.is_empty() {
        "script".to_string()
    } else {
        s.chars().take(48).collect()
    }
}

/// The folder a run's copy and log go in: the chat's own folder, else
/// Kitty's config folder.
async fn runs_root(app: &AppHandle, session_id: &str) -> std::path::PathBuf {
    if let Ok(client) = crate::bigtiny::client::ensure_client(app) {
        if let Ok(v) = client
            .get_json(&format!("/api/chat/{session_id}/allowed_dirs"))
            .await
        {
            for key in ["chat_dir", "cwd"] {
                if let Some(d) = v.get(key).and_then(Value::as_str).filter(|d| !d.is_empty()) {
                    return std::path::PathBuf::from(d).join("ssh-runs");
                }
            }
        }
    }
    crate::config::config_dir()
        .map(|d| d.join("ssh-runs"))
        .unwrap_or_else(|_| std::env::temp_dir().join("kitty-ssh-runs"))
}

#[derive(Debug, Clone, Serialize)]
struct OutputLine<'a> {
    session_id: &'a str,
    action_id: &'a str,
    line: &'a str,
}

/// The user said Run on a script card: save it, upload it, run it, report.
pub async fn script_apply(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
    password: Option<String>,
) -> Result<Outcome, String> {
    let args = pending_args(app, session_id, action_id, RUN_TOOL)?;
    let host = host_of(app, session_id).await?;
    let view = script_view(&args, Some(&host), &host.alias);
    if let Some(problem) = view.problems.first() {
        return Err(problem.clone());
    }
    let password = password.filter(|p| !p.is_empty());
    if view.as_root && host.sudo == SudoMode::Password && password.is_none() {
        return Err("Type the sudo password for this server first.".to_string());
    }
    // The hash is of the script exactly as the call carried it: that is what
    // the engine's tool looks its result up by.
    let raw_script = args
        .get("script")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let dir = runs_root(app, session_id).await.join(format!(
        "{}-{}",
        Local::now().format("%Y%m%d-%H%M%S"),
        slug(&view.purpose)
    ));
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not save the script: {e}"))?;
    let unix = |s: &str| s.replace("\r\n", "\n");
    std::fs::write(dir.join("run.sh"), unix(&view.script))
        .map_err(|e| format!("Could not save the script: {e}"))?;
    let mut names = vec!["run.sh".to_string()];
    for f in &view.files {
        std::fs::write(dir.join(&f.name), unix(&f.content))
            .map_err(|e| format!("Could not save {}: {e}", f.name))?;
        names.push(f.name.clone());
    }

    let emitter = app.clone();
    let outcome = run::run_script(
        run::ScriptRun {
            alias: &host.alias,
            action_id,
            dir: &dir,
            files: &names,
            as_root: view.as_root,
            sudo: host.sudo,
            password,
        },
        |line| {
            let _ = emitter.emit(
                "ssh://output",
                OutputLine {
                    session_id,
                    action_id,
                    line,
                },
            );
        },
    )
    .await;
    record(app, session_id, &raw_script, &outcome).await?;
    crate::lifecycle::app_events::approve(app, session_id, action_id, "allow", None, None).await?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::hosts::HostFacts;

    fn host(alias: &str) -> KittyHost {
        KittyHost {
            alias: alias.to_string(),
            sudo: SudoMode::Nopasswd,
            facts: None,
        }
    }

    #[test]
    fn the_result_key_matches_the_engines() {
        // The engine's own test pins the same shape; this pins the value, so
        // a change on either side shows up.
        let k = result_key("docker ps");
        assert!(k.starts_with("ssh_result:"));
        assert_eq!(k.len(), "ssh_result:".len() + 16);
        let full = format!("{:x}", Sha256::digest(b"docker ps"));
        assert_eq!(&k["ssh_result:".len()..], &full[..16]);
    }

    #[test]
    fn the_host_is_the_first_word_or_the_only_one() {
        let hosts = [host("prod"), host("web")];
        assert_eq!(resolve_host("prod install nginx", &hosts).unwrap(), "prod");
        assert_eq!(resolve_host("Web: check disk", &hosts).unwrap(), "web");
        let err = resolve_host("install nginx", &hosts).unwrap_err();
        assert!(err.contains("prod, web"), "{err}");
        assert_eq!(resolve_host("install nginx", &hosts[..1]).unwrap(), "prod");
        assert!(resolve_host("x", &[]).unwrap_err().contains("Remote hosts"));
    }

    #[test]
    fn the_brief_names_the_server_and_its_sudo() {
        let mut h = host("prod");
        h.sudo = SudoMode::Password;
        h.facts = Some(HostFacts {
            user: "adam".into(),
            os: "Ubuntu 24.04 LTS".into(),
            kernel: "Linux 6.8".into(),
            groups: vec!["adam".into(), "sudo".into()],
            has: vec!["apt-get".into(), "docker".into()],
            sudo_nopasswd: false,
            checked_at: "2026-12-03T10:00:00-05:00".into(),
        });
        let entry = ConfigEntry {
            alias: "prod".into(),
            hostname: Some("203.0.113.10".into()),
            user: Some("adam".into()),
            port: Some(2222),
            identity_file: None,
            added_by_kitty: true,
        };
        let doc = brief(&h, Some(&entry));
        assert_eq!(doc.label, BRIEF_LABEL);
        assert!(doc.content.contains("(adam@203.0.113.10:2222)"));
        assert!(doc.content.contains("Ubuntu 24.04 LTS"));
        assert!(doc.content.contains("Has: apt-get, docker"));
        assert!(doc.content.contains("needs the user's password"));
        assert!(doc.content.contains("propose_ssh_plan"));
        assert!(doc.content.contains("set -euo pipefail"));
    }

    #[test]
    fn a_plan_reads_from_loose_arguments() {
        let v = plan_view(&json!({
            "goal": " Serve the app over HTTPS ",
            "steps": ["Install nginx", "", 3],
            "needs_root": true,
        }));
        assert_eq!(v.goal, "Serve the app over HTTPS");
        assert_eq!(v.steps, ["Install nginx", "3"]);
        assert!(v.needs_root);
        assert!(v.changes.is_empty());
    }

    #[test]
    fn a_script_is_checked_before_it_runs() {
        let h = host("prod");
        let ok = script_view(
            &json!({"purpose": "Install nginx", "script": "set -e\napt-get -y install nginx",
                    "files": [{"name": "site.conf", "content": "server {}"}], "as_root": true}),
            Some(&h),
            "prod",
        );
        assert!(ok.problems.is_empty(), "{:?}", ok.problems);
        assert!(ok.as_root);
        assert_eq!(ok.files[0].name, "site.conf");

        let bad = script_view(
            &json!({"script": " ", "files": [{"name": "../etc/passwd", "content": ""},
                                            {"name": "run.sh", "content": ""}]}),
            None,
            "gone",
        );
        let all = bad.problems.join(" | ");
        assert!(all.contains("empty"), "{all}");
        assert!(all.contains("../etc/passwd"), "{all}");
        assert!(all.contains("run.sh"), "{all}");
        assert!(all.contains("no longer"), "{all}");

        let mut none = host("prod");
        none.sudo = SudoMode::None;
        let v = script_view(
            &json!({"purpose": "p", "script": "sudo whoami", "as_root": true}),
            Some(&none),
            "prod",
        );
        assert!(v.problems.is_empty());
        assert_eq!(v.notes.len(), 2, "{:?}", v.notes);
    }

    #[test]
    fn run_folders_have_readable_names() {
        assert_eq!(
            slug("Install nginx & enable it!"),
            "install-nginx-enable-it"
        );
        assert_eq!(slug("   "), "script");
    }
}

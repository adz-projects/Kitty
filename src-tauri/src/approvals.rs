//! Tool approvals: what can be answered automatically, what needs a person,
//! and the list of those still waiting.
//!
//! The daemon pauses for approval on nearly every tool call (its default
//! `always_ask` policy), and most of those are safe enough to answer at once:
//! a file operation inside the chat's own granted folders, a shell command
//! that is not security-sensitive. [`decide`] makes that call. What it cannot
//! clear waits for a person, in `AppState::pending_approvals`, and is shown
//! wherever that person is - the chat itself if it is on screen, otherwise an
//! interrupting dialog over whatever Kitty shows, summoning the overlay if no
//! Kitty window is visible (decision #7).
//!
//! This used to live in the frontend, per chat window, which is why an
//! approval for any chat not currently on screen was never answered at all:
//! switching chats mid-turn, or any scheduled run. It now runs once, in this
//! process, for every session Kitty owns (`lifecycle::app_events`).
//!
//! The daemon is the authoritative sandbox either way (it re-checks path
//! containment itself); this is the round-trip-avoidance layer on top, so a
//! wrong guess costs one extra prompt, never a security gap.

use std::path::{Component, Path};
use std::sync::OnceLock;

use serde::Serialize;
use serde_json::Value;

/// What to do with one approval request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Safe: allow it once, now.
    Allow,
    /// Needs a person; `warning` says why.
    Prompt { warning: String },
}

/// Every path a tool call names, from the argument shapes tools use. All
/// entries of a `paths` array count: checking only the first let a second
/// path outside the chat's folders through. `workspace` and `module_path`
/// are the Python sandbox's (kitty-wasm): the folder it mounts read-write and
/// the module it runs. Missing them let a call mount the whole home folder
/// and be approved here without asking.
fn target_paths(args: &Value) -> Vec<&str> {
    let mut out: Vec<&str> = [
        "path",
        "file_path",
        "directory",
        "dir",
        "folder",
        "src",
        "source",
        "source_path",
        "target",
        "target_path",
        "dest",
        "dest_path",
        "destination",
        "from",
        "to",
        "output_path",
        "input_path",
        "filename",
        "filepath",
        "cwd",
        "working_dir",
        "workspace",
        "module_path",
    ]
    .iter()
    .filter_map(|k| args.get(*k).and_then(|v| v.as_str()))
    .collect();
    if let Some(a) = args.get("paths").and_then(|p| p.as_array()) {
        out.extend(a.iter().filter_map(|v| v.as_str()));
    }
    out.retain(|p| !p.is_empty());
    out
}

fn command_arg(args: &Value) -> Option<&str> {
    ["command", "cmd", "script"]
        .iter()
        .find_map(|k| args.get(*k).and_then(Value::as_str))
        .filter(|c| !c.trim().is_empty())
}

/// Commands whose blast radius (remote access, destructive filesystem or
/// network changes, privilege escalation) is too high to run unattended just
/// because shell is not sandboxed anyway. Matched against the whole command,
/// so a wrapper (`cmd /c rm -rf ...`) still matches. Covers the Windows forms
/// too, since `lean_shell` runs under `cmd.exe` there.
pub(crate) const SECURITY_SENSITIVE_PATTERN: &str = concat!(
    r"(?i)",
    // Remote access, privilege, permissions, network, power.
    r"\b(ssh|scp|sftp|sudo|su|runas|chmod|chown|icacls|takeown|cacls|netsh|iptables|",
    r"shutdown|diskpart|nc|ncat|telnet|taskkill|schtasks|bcdedit|vssadmin|cipher|",
    r"Stop-Computer|Restart-Computer|Set-ExecutionPolicy)\b",
    // Disk formatting (not `--format=...` or `.format()`).
    r"|\bformat(?:\.com)?\s+[a-zA-Z]:",
    // Unix recursive or forced removal, in any flag order or spelling.
    r"|\brm\s+(?:-\S*\s+)*-\S*[rRf]",
    r"|\brm\s+--(?:recursive|force)\b",
    // Windows deletion: del/erase with any switch (spaced or attached),
    // rd/rmdir /s, PowerShell Remove-Item (and its aliases) recursive or forced.
    r"|\b(del|erase)(?:\s+(?:\S+\s+)*?|\S*)/[sqfSQF]\b",
    r"|\b(del|erase)\s+[^|;&]*-(Recurse|Force)\b",
    r"|\b(rd|rmdir)(?:\s+(?:\S+\s+)*?|\S*)/[sS]\b",
    r"|\b(Remove-Item|ri)\b[^|;&]*-(Recurse|Force)\b",
    r"|\b(reg)\s+(delete|add|import)\b",
    // Downloads to disk.
    r"|\bcurl\b[^|;&]*\s(?:-[a-zA-Z]*[oO]\S*|--output(?:=|\s))|\bwget\b[^|;&]*\s(?:-O\S*|--output-document)",
    r"|\b(Invoke-WebRequest|iwr|Start-BitsTransfer|certutil)\b[^|;&]*(-OutFile|-urlcache|Destination)",
    // Encoded or hidden PowerShell.
    r"|\b(powershell|pwsh)(\.exe)?\b[^|;&]*\s-(e|en|ec|enc|encodedcommand)\b",
);

fn security_sensitive(command: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(SECURITY_SENSITIVE_PATTERN).expect("the pattern is valid"))
        .is_match(command)
}

/// A tool's own cache (`.../Block/goose/cache/...`, a legacy path some
/// scrapers still use): its working storage, not a file saved for the user.
fn is_internal_tool_cache_path(target: &str) -> bool {
    lexical_normalize(Path::new(&target.replace('\\', "/")))
        .to_ascii_lowercase()
        .split('/')
        .collect::<Vec<_>>()
        .windows(3)
        .any(|w| w == ["block", "goose", "cache"])
}

/// Lexical, case-insensitive containment: whether `target` (resolved against
/// `base` when relative, `.`/`..` collapsed) lies inside `base`. No
/// filesystem access, so it works for paths that do not exist yet.
pub(crate) fn path_within_dir(base: &str, target: &str) -> bool {
    let norm = |p: &str| {
        let lexical = lexical_normalize(Path::new(&p.replace('\\', "/")));
        lexical.trim_end_matches('/').to_ascii_lowercase()
    };
    let base = norm(base);
    if base.is_empty() {
        return false;
    }
    let target = target.replace('\\', "/");
    let is_absolute = target.starts_with('/')
        || (target.len() >= 3 && target.as_bytes()[1] == b':' && target.as_bytes()[2] == b'/');
    let joined = if is_absolute {
        target
    } else {
        format!("{base}/{target}")
    };
    let resolved = norm(&joined);
    resolved == base || resolved.starts_with(&format!("{base}/"))
}

/// Collapse `.` and `..` without touching the filesystem, keeping a drive
/// prefix or root.
fn lexical_normalize(path: &Path) -> String {
    let text = path.to_string_lossy();
    let (prefix, rest) = if text.len() >= 2 && text.as_bytes()[1] == b':' {
        (&text[..2], &text[2..])
    } else {
        ("", &text[..])
    };
    let mut stack: Vec<String> = Vec::new();
    for component in Path::new(rest).components() {
        match component {
            Component::Normal(seg) => stack.push(seg.to_string_lossy().into_owned()),
            Component::ParentDir => {
                stack.pop();
            }
            _ => {}
        }
    }
    format!("{prefix}/{}", stack.join("/"))
}

/// Decide an approval request. `dirs` is everything the session may touch
/// (chat folder, working folders, attached files), from the daemon's own
/// view of the session; `None` when that view could not be read.
///
/// A path-based file operation must stay inside one of `dirs`; a
/// security-sensitive shell command always needs a person; everything else
/// is allowed. When the folders are unknown, a call that names a path asks:
/// failing to read the grants must not approve everything.
/// Tools whose call is itself a question for the person, so Kitty never
/// answers it: the engine's `hitl::manager::ALWAYS_ASK_TOOLS`. `/tidy`'s list
/// of chats to delete, `/schedule`'s task, and
/// `/ssh`'s plan and scripts are approved, revised or rejected by the user and
/// nobody else. (`/ssh`'s `ssh_inspect` is not here: Kitty runs a command that
/// only reads on its own, `bigtiny::ssh::on_inspect_pause`.)
pub const ALWAYS_ASK_TOOLS: &[&str] = &[
    "propose_tidy",
    "propose_schedule",
    "propose_schedule_change",
    "propose_ssh_plan",
    "run_ssh_script",
];

pub fn is_always_ask(tool_name: &str) -> bool {
    ALWAYS_ASK_TOOLS.contains(&tool_name)
}

pub fn decide(args: &Value, dirs: Option<&[String]>) -> Decision {
    for path in target_paths(args) {
        if is_internal_tool_cache_path(path) {
            continue;
        }
        let Some(dirs) = dirs else {
            return Decision::Prompt {
                warning: format!(
                    "Kitty could not read this chat's folders, so it cannot tell whether \
                     this file operation stays inside them ({path})."
                ),
            };
        };
        let bases: Vec<&String> = dirs.iter().filter(|d| !d.is_empty()).collect();
        if bases.is_empty() || !bases.iter().any(|base| path_within_dir(base, path)) {
            return Decision::Prompt {
                warning: format!(
                    "A file operation wants to reach outside this chat's folders ({path})."
                ),
            };
        }
    }
    if let Some(command) = command_arg(args) {
        if security_sensitive(command) {
            return Decision::Prompt {
                warning: format!(
                    "\"{command}\" looks security-sensitive and needs your say-so before it runs."
                ),
            };
        }
    }
    Decision::Allow
}

/// The shell tool, and its old read-only name.
pub(crate) const SHELL_TOOLS: [&str; 2] = ["lean_shell", "lean_shell_ro"];

/// Folders a shell command never reaches without asking, beyond the ones
/// `shell-policy` and the engine add (the engine's data, other chats' tool
/// folders, `~/.ssh` and the like): Kitty's own settings folder. Sent to the
/// engine with the approval policy, and used by [`judge_shell`].
pub(crate) fn kitty_protected_paths() -> Vec<String> {
    static PATHS: OnceLock<Vec<String>> = OnceLock::new();
    PATHS
        .get_or_init(|| {
            crate::config::config_dir()
                .ok()
                .map(|d| d.to_string_lossy().replace('\\', "/"))
                .into_iter()
                .collect()
        })
        .clone()
}

fn unix_find_cached() -> bool {
    static FIND: OnceLock<bool> = OnceLock::new();
    *FIND.get_or_init(|| {
        shell_policy::Os::current() == shell_policy::Os::Windows
            && shell_policy::unix_find_first(std::env::var("PATH").ok().as_deref())
    })
}

/// A shell call judged against the chat's folders as the engine judges it
/// (`shell-policy`, the engine's `agent::shell_scope`). `grants` is
/// `GET /api/chat/{id}/allowed_dirs`.
pub(crate) fn judge_shell(
    args: &Value,
    grants: &Value,
    read_anywhere: bool,
    protected_extra: &[String],
) -> shell_policy::Judgement {
    let text = |k: &str| {
        grants
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let list = |k: &str| -> Vec<String> {
        grants
            .get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut write: Vec<String> = Vec::new();
    write.extend(text("chat_dir"));
    write.extend(text("cwd"));
    write.extend(list("working_dirs"));
    let stores = list("chat_stores");
    let mut read_extra = stores.clone();
    read_extra.extend(list("attached_paths"));
    let home = ["USERPROFILE", "HOME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .map(|h| h.replace('\\', "/"));
    let mut protected: Vec<String> = protected_extra.to_vec();
    if let Some(root) = text("data_root") {
        protected.push(root);
    }
    // Other chats' tool folders: the folder that holds this chat's.
    for store in &stores {
        if let Some(parent) = Path::new(store).parent() {
            protected.push(parent.to_string_lossy().replace('\\', "/"));
        }
    }
    if let Some(h) = home.as_deref() {
        protected.extend(shell_policy::default_protected(h));
    }
    let mut exempt = stores;
    exempt.extend(text("chat_dir"));
    let scope = shell_policy::Scope {
        write,
        read_extra,
        read_anywhere,
        protected,
        exempt,
        home,
    };
    let os = shell_policy::Os::current();
    let unix_find = unix_find_cached();
    let command = command_arg(args).unwrap_or("");
    let cwd = args.get("cwd").and_then(Value::as_str);
    let primary = shell_policy::judge(command, cwd, &scope, os, unix_find);
    if os == shell_policy::Os::Windows {
        let first = command.split_whitespace().next().unwrap_or("");
        if first.eq_ignore_ascii_case("find") || first.eq_ignore_ascii_case("find.exe") {
            let mut alt = shell_policy::judge(command, cwd, &scope, os, !unix_find);
            if !unix_find && primary.kind == shell_policy::Kind::Read && !primary.needs_person() {
                alt.concerns.retain(|c| match c {
                    shell_policy::Concern::ReadOutside(p) => !is_windows_find_switch_path(p),
                    _ => true,
                });
            }
            if alt.concerns.len() > primary.concerns.len()
                || (alt.needs_person() && !primary.needs_person())
                || (alt.kind == shell_policy::Kind::Write
                    && primary.kind == shell_policy::Kind::Read)
            {
                return alt;
            }
        }
    }
    primary
}

fn is_windows_find_switch_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let tail = if lower.len() >= 3
        && lower.as_bytes()[0].is_ascii_alphabetic()
        && lower.as_bytes()[1] == b':'
        && lower.as_bytes()[2] == b'/'
    {
        &lower[3..]
    } else {
        lower.as_str()
    };
    matches!(tail, "i" | "v" | "c" | "n" | "off" | "offline")
}

/// [`decide`] for a shell call: where the command reaches, then whether it
/// is security-sensitive. `grants` is `None` when the chat's folders could
/// not be read. Returns `(decision, judgement_needs_person)`.
pub fn decide_shell(
    args: &Value,
    grants: Option<&Value>,
    read_anywhere: bool,
    protected_extra: &[String],
) -> (Decision, bool) {
    let command = command_arg(args).unwrap_or("");
    let Some(grants) = grants else {
        return (
            Decision::Prompt {
                warning: "Kitty could not read this chat's folders, so it cannot tell where this \
                          command reaches."
                    .to_string(),
            },
            true,
        );
    };
    let judgement = judge_shell(args, grants, read_anywhere, protected_extra);
    if let Some(reason) = judgement.reason() {
        return (
            Decision::Prompt {
                warning: format!("\"{command}\" needs your say-so: {reason}."),
            },
            true,
        );
    }
    if security_sensitive(command) {
        return (
            Decision::Prompt {
                warning: format!(
                    "\"{command}\" looks security-sensitive and needs your say-so before it runs."
                ),
            },
            false,
        );
    }
    (Decision::Allow, false)
}

/// Whether "Always allow" is safe to offer for this tool call (never for
/// interpreters/wrappers, chained commands, or security-sensitive shell calls).
pub fn can_always_allow_call(tool_name: &str, args: &Value) -> bool {
    if is_always_ask(tool_name) {
        return false;
    }
    if !SHELL_TOOLS.contains(&tool_name) {
        return true;
    }
    let Some(command) = command_arg(args) else {
        return false;
    };
    if security_sensitive(command)
        || command
            .chars()
            .any(|c| matches!(c, '&' | '|' | ';' | '<' | '>' | '`' | '\n' | '\r'))
        || command.contains("$(")
    {
        return false;
    }
    let first = command
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let base = first
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&first)
        .trim_end_matches(".exe")
        .trim_end_matches(".com")
        .trim_end_matches(".cmd")
        .trim_end_matches(".bat");
    !matches!(
        base,
        "cmd"
            | "powershell"
            | "pwsh"
            | "sh"
            | "bash"
            | "zsh"
            | "dash"
            | "python"
            | "python3"
            | "node"
            | "deno"
            | "bun"
            | "perl"
            | "ruby"
            | "wscript"
            | "cscript"
    )
}

/// What "Always allow" would cover for this call (decision #8): the tool,
/// narrowed to the command's first two words for a shell command, so allowing
/// `git status` does not also allow `git push`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AlwaysScope {
    /// Stored as the rule's `args_pattern`; `None` means the whole tool.
    pub args_pattern: Option<String>,
    /// How the scope reads to a person: `git status …` or the tool name.
    pub label: String,
}

pub fn always_scope(tool_name: &str, args: &Value) -> AlwaysScope {
    let Some(command) = args.get("command").and_then(|c| c.as_str()) else {
        return AlwaysScope {
            args_pattern: None,
            label: format!("every use of {tool_name}"),
        };
    };
    let prefix = command
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    if prefix.is_empty() {
        return AlwaysScope {
            args_pattern: None,
            label: format!("every use of {tool_name}"),
        };
    }
    // The daemon matches `args_pattern` against the call's arguments as
    // compact JSON, so the prefix is matched in its JSON-escaped form, and
    // must be followed by whitespace or the end of the string - so
    // `git status` does not also match `git statusx`.
    let json_prefix = serde_json::to_string(&prefix).unwrap_or_default();
    let json_prefix = json_prefix.strip_suffix('"').unwrap_or(&json_prefix);
    AlwaysScope {
        // Restrict trailing arguments so `git status` never matches
        // `git status && ssh box`, `git status; rm -rf /`, `$(...)`, or
        // JSON-escaped newlines (`\n`/`\r`/`\u`), while still allowing Windows
        // path separators (`\\`).
        args_pattern: Some(format!(
            r#""command":{}(?:"|(?:\s|\\[nt])(?:[^"&|;<>`$%\\\n\r]|\\\\)*(?:"$|"[^a-zA-Z]|$))"#,
            regex::escape(json_prefix)
        )),
        label: format!("{prefix} …"),
    }
}

/// One approval waiting on a person.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PendingApproval {
    /// The daemon's action id; what `/approve` answers.
    pub action_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub tool_args: Value,
    /// Why it was not answered automatically.
    pub warning: Option<String>,
    /// What "Always allow" would cover.
    pub always_scope: AlwaysScope,
    /// Whether "Always allow" is offered: not for a shell command that
    /// reaches outside the chat's folders, which the engine asks about every
    /// time, so a rule would not stop the asking.
    pub can_always_allow: bool,
    /// A scheduled run's approval, which is denied on its own after a while
    /// if nobody answers (decision #7).
    pub scheduled: bool,
    /// What to show instead of the arguments, when the engine sent it: a
    /// question about Google, which may be in Google's own words
    /// (`lib/google.ts`, `GoogleCard`).
    pub card: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(windows)]
    fn grants() -> Value {
        json!({
            "chat_dir": "C:/Chats/one",
            "cwd": "C:/Chats/one",
            "working_dirs": [],
            "attached_paths": ["D:/Docs/report.pdf"],
            "chat_stores": ["C:/Home/.cache/kitty-chats/one"],
        })
    }

    fn shell(command: &str, cwd: &str) -> Value {
        json!({"command": command, "cwd": cwd})
    }

    /// `doc_read`'s `target` is a section or passage, not a path.
    #[test]
    fn a_document_section_is_not_a_path_outside_the_chat() {
        let dirs = [std::env::temp_dir().to_string_lossy().into_owned()];
        for target in ["s2.1", "p12-p15", "next"] {
            let args = json!({"document": "d1a2b3", "target": target});
            assert_eq!(decide(&args, Some(&dirs)), Decision::Allow, "{target}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_shell_read_in_the_chat_runs_and_one_outside_follows_the_setting() {
        let inside = shell("dir /b", "C:/Chats/one");
        assert_eq!(
            decide_shell(&inside, Some(&grants()), false, &[]).0,
            Decision::Allow
        );
        let outside = shell("dir /b", "C:/Windows");
        assert!(matches!(
            decide_shell(&outside, Some(&grants()), false, &[]).0,
            Decision::Prompt { warning } if warning.contains("reads outside")
        ));
        assert_eq!(
            decide_shell(&outside, Some(&grants()), true, &[]).0,
            Decision::Allow
        );
        // The chat's own tool folder and attached files are readable.
        let store = shell(
            "type C:/Home/.cache/kitty-chats/one/page.md",
            "C:/Chats/one",
        );
        assert_eq!(
            decide_shell(&store, Some(&grants()), false, &[]).0,
            Decision::Allow
        );
        let attached = shell("type D:/Docs/report.pdf", "C:/Chats/one");
        assert_eq!(
            decide_shell(&attached, Some(&grants()), false, &[]).0,
            Decision::Allow
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_shell_write_outside_and_a_protected_read_ask_even_reading_anywhere() {
        let write = shell("copy notes.txt D:/Docs/notes.txt", "C:/Chats/one");
        assert!(matches!(
            decide_shell(&write, Some(&grants()), true, &[]).0,
            Decision::Prompt { warning } if warning.contains("may change files")
        ));
        let other_chat = shell(
            "type C:/Home/.cache/kitty-chats/two/page.md",
            "C:/Chats/one",
        );
        assert!(matches!(
            decide_shell(&other_chat, Some(&grants()), true, &[]).0,
            Decision::Prompt { warning } if warning.contains("protected")
        ));
        let settings = shell("type C:/Kitty/config.json", "C:/Chats/one");
        assert!(matches!(
            decide_shell(&settings, Some(&grants()), true, &["C:/Kitty".into()]).0,
            Decision::Prompt { .. }
        ));
        // A write inside the chat's folder runs.
        let local = shell("copy a.txt b.txt", "C:/Chats/one");
        assert_eq!(
            decide_shell(&local, Some(&grants()), false, &[]).0,
            Decision::Allow
        );
    }

    #[test]
    fn a_shell_call_without_the_chat_s_folders_asks() {
        assert!(matches!(
            decide_shell(&shell("dir", "C:/Chats/one"), None, true, &[]).0,
            Decision::Prompt { .. }
        ));
    }

    fn dirs(d: &[&str]) -> Vec<String> {
        d.iter().map(|s| s.to_string()).collect()
    }

    // Parity with the TypeScript policy this replaced.

    #[test]
    fn a_file_op_inside_the_chat_folder_is_allowed() {
        let d = dirs(&["C:/Users/me/Kitty/chats/c1"]);
        assert_eq!(
            decide(
                &json!({"path": "C:\\Users\\me\\Kitty\\chats\\c1\\out.docx"}),
                Some(&d)
            ),
            Decision::Allow
        );
        assert_eq!(
            decide(&json!({"path": "notes/a.md"}), Some(&d)),
            Decision::Allow,
            "relative resolves inside"
        );
        assert_eq!(
            decide(
                &json!({"file_path": "c:/USERS/me/kitty/CHATS/c1/x"}),
                Some(&d)
            ),
            Decision::Allow,
            "case-insensitive"
        );
    }

    #[test]
    fn a_python_mount_outside_the_chats_folders_prompts() {
        let d = dirs(&["C:/Users/me/Kitty/chats/c1"]);
        assert!(matches!(
            decide(&json!({"code": "1", "workspace": "C:/Users/me"}), Some(&d)),
            Decision::Prompt { .. }
        ));
        assert!(matches!(
            decide(&json!({"module_path": "C:/tools/x.wasm"}), Some(&d)),
            Decision::Prompt { .. }
        ));
        assert_eq!(
            decide(
                &json!({"code": "1", "workspace": "C:/Users/me/Kitty/chats/c1"}),
                Some(&d)
            ),
            Decision::Allow
        );
    }

    #[test]
    fn a_file_op_outside_every_granted_folder_prompts() {
        let d = dirs(&["C:/Users/me/Kitty/chats/c1", "D:/project"]);
        assert!(matches!(
            decide(&json!({"path": "C:/Windows/system.ini"}), Some(&d)),
            Decision::Prompt { .. }
        ));
        assert!(
            matches!(
                decide(&json!({"path": "../c2/secret"}), Some(&d)),
                Decision::Prompt { .. }
            ),
            "no ..-walk out"
        );
        assert_eq!(
            decide(&json!({"paths": ["D:/project/src/a.rs"]}), Some(&d)),
            Decision::Allow,
            "any granted folder"
        );
    }

    #[test]
    fn a_sibling_with_a_shared_prefix_is_not_inside() {
        assert!(!path_within_dir("C:/chats/c1", "C:/chats/c10/x"));
        assert!(path_within_dir("C:/chats/c1", "C:/chats/c1"));
    }

    #[test]
    fn a_tool_cache_path_is_never_prompted_for() {
        let d = dirs(&["C:/chats/c1"]);
        assert_eq!(
            decide(
                &json!({"path": "C:/Users/me/AppData/Block/goose/cache/page.html"}),
                Some(&d)
            ),
            Decision::Allow
        );
    }

    #[test]
    fn security_sensitive_commands_prompt_and_others_run() {
        let d = dirs(&["C:/chats/c1"]);
        assert!(matches!(
            decide(&json!({"command": "ssh box"}), Some(&d)),
            Decision::Prompt { .. }
        ));
        assert!(matches!(
            decide(&json!({"command": "cmd /c rm -rf C:/x"}), Some(&d)),
            Decision::Prompt { .. }
        ));
        assert_eq!(
            decide(&json!({"command": "python make_docx.py"}), Some(&d)),
            Decision::Allow
        );
        assert_eq!(
            decide(&json!({"command": "git status"}), Some(&d)),
            Decision::Allow
        );
    }

    #[test]
    fn with_no_folders_granted_a_path_asks() {
        assert!(matches!(
            decide(&json!({"path": "C:/anything"}), Some(&[])),
            Decision::Prompt { .. }
        ));
    }

    #[test]
    fn unreadable_folders_make_a_path_ask() {
        assert!(matches!(
            decide(&json!({"path": "C:/anything"}), None),
            Decision::Prompt { .. }
        ));
        assert_eq!(
            decide(&json!({"command": "git status"}), None),
            Decision::Allow,
            "a call without a path is unaffected"
        );
    }

    #[test]
    fn every_entry_of_paths_is_checked() {
        let d = dirs(&["D:/project"]);
        assert!(matches!(
            decide(
                &json!({"paths": ["D:/project/a.rs", "C:/Windows/system.ini"]}),
                Some(&d)
            ),
            Decision::Prompt { .. }
        ));
    }

    #[test]
    fn windows_and_reordered_deletes_are_sensitive() {
        for cmd in [
            "del /s /q C:\\x",
            "del C:\\x\\*.* /Q",
            "erase /f a.txt",
            "rd /s /q build",
            "rmdir /S dist",
            "Remove-Item -Recurse C:\\x",
            "ri .\\x -Force",
            "reg delete HKCU\\Software\\X /f",
            "rm -r -f /tmp/x",
            "rm -fr /tmp/x",
            "rm -R dir",
            "rm --recursive dir",
            "powershell -enc SQBFAFgA",
            "pwsh.exe -NoProfile -EncodedCommand SQBFAFgA",
            "icacls C:\\x /grant Everyone:F",
            "takeown /f C:\\x",
            "schtasks /create /tn x /tr y",
            "curl -L -o out.bin https://x",
            "Invoke-WebRequest https://x -OutFile y",
        ] {
            assert!(security_sensitive(cmd), "{cmd}");
        }
        for cmd in [
            "rm notes.txt",
            "dir /s",
            "git rm --cached a",
            "python -m pytest",
            "cargo build --release",
            "echo delivered",
            "Get-ChildItem -Recurse",
        ] {
            assert!(!security_sensitive(cmd), "{cmd}");
        }
    }

    // Always-allow scope.

    #[test]
    fn a_shell_rule_covers_its_first_two_words_only() {
        let scope = always_scope("lean_shell", &json!({"command": "git status --short"}));
        assert_eq!(scope.label, "git status …");
        let re = regex::Regex::new(scope.args_pattern.as_deref().unwrap()).unwrap();
        let args = |cmd: &str| serde_json::to_string(&json!({"command": cmd})).unwrap();
        assert!(re.is_match(&args("git status")));
        assert!(re.is_match(&args("git status -sb")));
        assert!(!re.is_match(&args("git push")));
        assert!(!re.is_match(&args("git statusx")));
    }

    #[test]
    fn a_non_shell_rule_covers_the_tool() {
        let scope = always_scope("lean_file_read", &json!({"path": "a.txt"}));
        assert_eq!(scope.args_pattern, None);
        assert_eq!(scope.label, "every use of lean_file_read");
    }

    #[test]
    fn a_command_with_quotes_is_escaped_for_the_json_match() {
        let scope = always_scope("lean_shell", &json!({"command": "echo \"hi\" there"}));
        let re = regex::Regex::new(scope.args_pattern.as_deref().unwrap()).unwrap();
        let args = serde_json::to_string(&json!({"command": "echo \"hi\" there"})).unwrap();
        assert!(
            re.is_match(&args),
            "{} vs {args}",
            scope.args_pattern.unwrap()
        );
    }

    #[test]
    fn a_proposed_task_is_always_put_to_the_person() {
        assert!(is_always_ask("propose_schedule"));
        assert!(!is_always_ask("lean_file_read"));
    }
}

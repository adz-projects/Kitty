//! `lean_shell`, judged per call.
//!
//! Kitty's shell used to be two tools: `lean_shell`, write-class by name and
//! hard-denied whenever its command text seemed to name a path outside the
//! chat's folders, and `lean_shell_ro`, a read-only twin for the specialists.
//! The text matching took `Mozilla/5.0` in a `curl` user agent for the path
//! `/5.0`, and 31 of 79 real `lean_shell` calls were refused with no way for
//! the user to say yes.
//!
//! Now there is one tool, and `shell_policy` sorts each command into a read
//! (one command from the OS's read list, its paths known exactly) or a write
//! (anything else, its paths found as well as they can be). Then:
//!
//! - a write outside the chat's folders, or a path that cannot be worked out,
//!   asks (`hitl.force_approval_because`); it is never refused outright;
//! - a read outside them asks, unless the app's approval policy says reads
//!   may look anywhere (`ApprovalPolicyConfig::shell_read_scope`);
//! - the protected places always ask: the engine's data folder, every chat's
//!   tool folders but this chat's own, the app's own list (Kitty's settings
//!   folder) and `~/.ssh`, `~/.gnupg`, `~/.aws`;
//! - a run whose allow-list names `lean_shell_ro` rather than `lean_shell`
//!   gets the shell for reads only, and its write commands are refused.
//!   A call by the old name is run as such a read.

use std::collections::HashSet;
use std::time::Duration;

use once_cell::sync::Lazy;
use serde_json::Value;
use shell_policy::{Judgement, Kind, Os, Scope};

/// The shell tool.
pub const SHELL_TOOL: &str = "lean_shell";
/// The allow-list entry (and old tool name) for the shell's reads only.
pub const SHELL_READ_GRANT: &str = "lean_shell_ro";

/// The longest `timeout_secs` the tool takes (kitty-tools clamps the same).
const MAX_TIMEOUT_SECS: u64 = 300;
/// Default `timeout_secs` when omitted by the caller.
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Added to a call's own timeout so the tool, not the engine, reports it.
const TIMEOUT_MARGIN: Duration = Duration::from_secs(10);

/// Pre-joined list of read commands available on this host's PATH.
static READ_LIST: Lazy<String> = Lazy::new(|| {
    shell_policy::available_read_programs(Os::current(), std::env::var("PATH").ok().as_deref())
        .join(", ")
});

/// On Windows, whether Git's `find` is ahead of Windows' on the PATH.
static UNIX_FIND: Lazy<bool> = Lazy::new(|| {
    Os::current() == Os::Windows
        && shell_policy::unix_find_first(std::env::var("PATH").ok().as_deref())
});

/// Narrow `allow` for the shell: `lean_shell_ro` without `lean_shell` means
/// the shell for reads only. Returns whether that is the case, and adds
/// `lean_shell` so the tool is offered.
pub fn normalize_allow(allow: &mut HashSet<String>) -> bool {
    if !allow.contains(SHELL_READ_GRANT) {
        return false;
    }
    let reads_only = !allow.contains(SHELL_TOOL);
    allow.insert(SHELL_TOOL.to_string());
    reads_only
}

/// A session's shell scope.
///
/// `metadata` is the session's; `chat_stores` its own folders under Kitty's
/// tool servers; `protected_extra` the app's own protected folders; `data_root`
/// the engine's data folder.
pub fn session_scope(
    metadata: &Value,
    chat_stores: &[String],
    read_anywhere: bool,
    protected_extra: &[String],
    data_root: &str,
) -> Scope {
    let text = |k: &str| {
        metadata
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let list = |k: &str| -> Vec<String> {
        metadata
            .get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut write: Vec<String> = Vec::new();
    write.extend(text("chat_dir").map(str::to_string));
    write.extend(text("cwd").map(str::to_string));
    write.extend(list("working_dirs"));

    let mut read_extra: Vec<String> = chat_stores.to_vec();
    read_extra.extend(list("attached_paths"));

    // The user's own home, not the plugin home: that is where `~/.ssh` is.
    let home = ["USERPROFILE", "HOME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .map(|h| h.replace('\\', "/"));
    let mut protected: Vec<String> = Vec::new();
    if !data_root.trim().is_empty() {
        protected.push(data_root.to_string());
    }
    // Every chat's tool folders live side by side under one root per server;
    // this chat's own are exempt below.
    for store in chat_stores {
        if let Some(parent) = std::path::Path::new(store).parent() {
            protected.push(parent.to_string_lossy().replace('\\', "/"));
        }
    }
    protected.extend(protected_extra.iter().cloned());
    if let Some(h) = home.as_deref() {
        protected.extend(shell_policy::default_protected(h));
    }

    let mut exempt = chat_stores.to_vec();
    exempt.extend(text("chat_dir").map(str::to_string));

    Scope {
        write,
        read_extra,
        read_anywhere,
        protected,
        exempt,
        home,
    }
}

/// Judge one `lean_shell` call: its `command`, run in its `cwd`.
///
/// On Windows, when the command starts with `find`, judge it under both
/// Windows `find` and Git's Unix `find` and keep the stricter result, because
/// the engine and the MCP child can have different `PATH` ordering.
pub fn judge(args: &Value, scope: &Scope) -> Judgement {
    let command = args.get("command").and_then(Value::as_str).unwrap_or("");
    let cwd = args.get("cwd").and_then(Value::as_str);
    let os = Os::current();
    let primary = shell_policy::judge(command, cwd, scope, os, *UNIX_FIND);
    if os == Os::Windows {
        let first = command.split_whitespace().next().unwrap_or("");
        if first.eq_ignore_ascii_case("find") || first.eq_ignore_ascii_case("find.exe") {
            let mut alt = shell_policy::judge(command, cwd, scope, os, !*UNIX_FIND);
            // When `primary` parsed Windows `find.exe` and `alt` is the Unix
            // `find` guess, ignore `ReadOutside` on Windows single-letter
            // switches (`/i`, `/v`, `/c`, `/n`, `/off`, `/offline`) that Unix
            // `find` mistook for rooted paths (`C:/i`, etc.).
            if !*UNIX_FIND && primary.kind == Kind::Read && !primary.needs_person() {
                alt.concerns.retain(|c| match c {
                    shell_policy::Concern::ReadOutside(p) => !is_windows_find_switch_path(p),
                    _ => true,
                });
            }
            if alt.concerns.len() > primary.concerns.len()
                || (alt.needs_person() && !primary.needs_person())
                || (alt.kind == Kind::Write && primary.kind == Kind::Read)
            {
                return alt;
            }
        }
    }
    primary
}

/// What the call's command can do (`shell_policy::effect`). A command judged a
/// read is one, whichever `find` it means here.
pub fn effect(args: &Value, judgement: &Judgement) -> shell_policy::Effect {
    if judgement.kind == Kind::Read {
        return shell_policy::Effect::Read;
    }
    let command = args.get("command").and_then(Value::as_str).unwrap_or("");
    // Windows' `find` and Git's differ in what they can do; the one that can
    // do more decides, as in `judge`.
    [*UNIX_FIND, !*UNIX_FIND]
        .into_iter()
        .map(|unix| shell_policy::effect(command, Os::current(), unix))
        .max()
        .unwrap_or(shell_policy::Effect::Execute)
}

fn is_windows_find_switch_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let tail = lower
        .strip_prefix("c:/")
        .or_else(|| {
            let bytes = lower.as_bytes();
            (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/')
                .then(|| &lower[3..])
        })
        .unwrap_or(&lower);
    matches!(tail, "i" | "v" | "c" | "n" | "off" | "offline")
}

/// The result for a write command in a run allowed only the shell's reads.
pub fn reads_only_refusal(j: &Judgement) -> String {
    let why = j
        .not_read
        .as_deref()
        .unwrap_or("it is not one of the read commands");
    format!(
        "Tool {SHELL_TOOL} refused: this run may use the shell only to read, and this command \
         does not pass as a read ({why}). Use one read command on its own: {}. \
         To read a file directly, prefer `lean_file_read`.",
        *READ_LIST
    )
}

/// Whether the call is a write, for a run allowed only reads.
pub fn is_write(j: &Judgement) -> bool {
    j.kind == Kind::Write
}

/// The engine-side timeout for a call: the requested `timeout_secs` (or the
/// tool's 30 s default when omitted) plus a margin, so the tool reports the
/// timeout itself with its own hint.
pub fn call_timeout(args: &Value) -> Option<Duration> {
    let secs = match args.get("timeout_secs") {
        None | Some(Value::Null) => DEFAULT_TIMEOUT_SECS,
        Some(Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                u
            } else if let Some(f) = n.as_f64().filter(|f| f.is_finite() && *f > 0.0) {
                f.ceil() as u64
            } else {
                DEFAULT_TIMEOUT_SECS
            }
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            trimmed
                .parse::<u64>()
                .ok()
                .or_else(|| {
                    trimmed
                        .parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite() && *f > 0.0)
                        .map(|f| f.ceil() as u64)
                })
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
        }
        _ => DEFAULT_TIMEOUT_SECS,
    };
    Some(Duration::from_secs(secs.clamp(1, MAX_TIMEOUT_SECS)) + TIMEOUT_MARGIN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_read_grant_without_the_shell_is_reads_only() {
        let mut a: HashSet<String> = [SHELL_READ_GRANT.to_string()].into();
        assert!(normalize_allow(&mut a));
        assert!(a.contains(SHELL_TOOL));
        let mut b: HashSet<String> = [SHELL_READ_GRANT, SHELL_TOOL].map(String::from).into();
        assert!(!normalize_allow(&mut b));
        let mut c: HashSet<String> = [SHELL_TOOL.to_string()].into();
        assert!(!normalize_allow(&mut c));
    }

    #[test]
    fn the_scope_splits_the_session_s_folders_by_what_they_allow() {
        let meta = json!({
            "chat_dir": "C:/chats/c1",
            "cwd": "D:/work",
            "working_dirs": ["D:/old"],
            "attached_paths": ["E:/in/a.pdf"],
        });
        let stores = vec!["C:/data/.cache/kitty-chats/c1".to_string()];
        let s = session_scope(&meta, &stores, false, &["C:/cfg/kitty".into()], "C:/data");
        assert_eq!(s.write, vec!["C:/chats/c1", "D:/work", "D:/old"]);
        assert_eq!(
            s.read_extra,
            vec!["C:/data/.cache/kitty-chats/c1", "E:/in/a.pdf"]
        );
        assert!(s.protected.contains(&"C:/data".to_string()));
        assert!(s
            .protected
            .contains(&"C:/data/.cache/kitty-chats".to_string()));
        assert!(s.protected.contains(&"C:/cfg/kitty".to_string()));
        assert!(s
            .exempt
            .contains(&"C:/data/.cache/kitty-chats/c1".to_string()));
    }

    #[test]
    fn a_requested_timeout_gets_a_margin_and_a_ceiling() {
        assert_eq!(
            call_timeout(&json!({"timeout_secs": 60})),
            Some(Duration::from_secs(70))
        );
        assert_eq!(
            call_timeout(&json!({"timeout_secs": "90"})),
            Some(Duration::from_secs(100))
        );
        assert_eq!(
            call_timeout(&json!({"timeout_secs": 9999})),
            Some(Duration::from_secs(310))
        );
        assert_eq!(
            call_timeout(&json!({"timeout_secs": 45.2})),
            Some(Duration::from_secs(56))
        );
        assert_eq!(
            call_timeout(&json!({})),
            Some(Duration::from_secs(40))
        );
    }
}

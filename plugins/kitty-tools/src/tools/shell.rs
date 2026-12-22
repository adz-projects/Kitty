//! `lean_shell` — Rust port of `lean_mcp.py`'s `shell` tool.
//!
//! One tool for looking and changing. The engine judges each call
//! (`shell-policy`, `agent::shell_scope` in the daemon): a read is one
//! command from this system's read list, which the description names
//! ([`description`]); anything else is a change. It runs in `cwd`, which the
//! engine fills in with the chat's folder.
//!
//! Three Windows traps the base plan calls out explicitly:
//! 1. `Command::arg` applies MSVC argv quoting and mangles anything with a
//!    `"` in it — the command string must go through `raw_arg` so it reaches
//!    `cmd.exe /c` verbatim, matching Python's `shell=True`.
//! 2. Spawning `cmd.exe` without `CREATE_NO_WINDOW` pops a console window on
//!    every call — a *new* symptom the port would otherwise introduce.
//! 3. `text=True` in Python decodes with the locale's preferred encoding
//!    (typically cp1252); UTF-8-lossy is a deliberate deviation — more
//!    correct going forward, and it keeps the golden corpus machine-
//!    independent instead of tracking a codepage.
//!
//! Two hardening changes over the Python original:
//! - The child is spawned with `kill_on_drop(true)`, so when the
//!   `tokio::time::timeout` fires and the child future is dropped, tokio
//!   kills the process instead of leaking it (Python's `subprocess.run` with
//!   `timeout=` kills on expiry). On timeout the whole process **tree** is
//!   additionally killed — `taskkill /T /F` on Windows, a `SIGKILL` to the
//!   child's own process group elsewhere — since `kill_on_drop` alone reaps
//!   only the direct `cmd.exe` / `sh`, orphaning any grandchildren it
//!   spawned (audit #117).
//! - stdout/stderr are streamed through a bounded capture
//!   (`SHELL_MAX_CAPTURE_BYTES`) rather than fully buffered by
//!   `wait_with_output`, so a command spewing hundreds of MB can't blow RAM
//!   before the response's 100-line cut.
//!
//! Non-Windows builds run `/bin/sh -c` (no MSVC `raw_arg` quoting trap, no
//! console window to suppress), in a process group of its own so a timeout
//! can kill everything the command started. This is the shell a Linux
//! server deployment uses. This tool is not
//! registered at all on Android (see `server.rs`'s `shell_tool_router` /
//! `KittyToolsServer::new`) — an app-sandbox shell backed by toybox isn't a
//! useful `lean_shell` for a model to drive, and it's the tool with the
//! widest blast radius against `agent::sandbox`'s path-containment check on
//! the daemon side, which itself fails open for argument shapes it doesn't
//! recognize.

#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::Stdio;
use std::time::Duration;

use crate::envelope::{error_response, success_response};
use crate::text::py_splitlines;
use serde_json::json;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SHELL_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest a call may ask for (`timeout_secs`). The engine gives such a
/// call this long plus a margin, so the message below is the one seen.
const SHELL_MAX_TIMEOUT_SECS: i64 = 300;
const SHELL_MAX_LINES: usize = 100;
const SHELL_KEEP_HEAD: usize = 30;
const SHELL_KEEP_TAIL: usize = 30;
/// Per-stream capture cap — a command spewing hundreds of MB is truncated at
/// the source (kept draining so it never blocks, but not retained) instead of
/// being fully buffered by `wait_with_output` before the 100-line cut.
const SHELL_MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

fn strip_ansi(text: &str) -> String {
    // Verbatim port of `\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])` — note the
    // Python-class trap: inside `[@-Z\\-_]`, `\\-_` is the *range* `\x5C`-
    // `\x5F`, not a literal backslash then `-_`. Written explicitly here.
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE
        .get_or_init(|| regex::Regex::new(r"\x1B(?:[@-Z\x5C-\x5F]|\[[0-?]*[ -/]*[@-~])").unwrap());
    re.replace_all(text, "").into_owned()
}

/// Reads `reader` to EOF keeping at most `max_bytes`, draining any excess so
/// the child never blocks on a full pipe. Returns the captured bytes and
/// whether the cap was hit.
async fn read_bounded<R>(reader: Option<R>, max_bytes: usize) -> (Vec<u8>, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let Some(mut reader) = reader else {
        return (Vec::new(), false);
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        let room = max_bytes.saturating_sub(buf.len());
        if room > 0 {
            let take = room.min(n);
            buf.extend_from_slice(&chunk[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    (buf, truncated)
}

/// Run `command` in `cwd` (the process's own folder when `None`), for up to
/// `timeout_secs` (30 when `None`, at most 300).
pub async fn shell(
    command: &str,
    cwd: Option<&str>,
    timeout_secs: Option<i64>,
    dry_run: bool,
) -> String {
    let timeout = timeout_secs
        .map(|s| Duration::from_secs(s.clamp(1, SHELL_MAX_TIMEOUT_SECS) as u64))
        .unwrap_or(SHELL_TIMEOUT);
    if let Some(dir) = cwd.filter(|d| !d.trim().is_empty()) {
        if !std::path::Path::new(dir).is_dir() {
            return error_response(
                "PATH_NOT_FOUND",
                "The folder to run in does not exist",
                Some(dir),
                Some("Leave cwd out to run in the chat's folder."),
            );
        }
    }
    shell_impl(command, dry_run, timeout, cwd).await.0
}

/// The tool's description, written for this system: its shell, the read
/// commands it has (`shell_policy::available_read_programs`), and what counts
/// as a change. Computed once per process, so it is the same on every turn
/// and the prompt cache holds.
pub fn description() -> String {
    description_for(shell_policy::Os::current(), std::env::var("PATH").ok().as_deref())
}

fn description_for(os: shell_policy::Os, path: Option<&str>) -> String {
    use shell_policy::Os;
    let reads = shell_policy::available_read_programs(os, path);
    let win_find =
        os == Os::Windows && reads.contains(&"find") && !shell_policy::unix_find_first(path);
    // Replace the list entry itself rather than `str::replace("find", ...)`,
    // which otherwise mangled `findstr` into `find (...)str`.
    let reads_text = reads
        .iter()
        .map(|&name| {
            if win_find && name == "find" {
                "find (Windows' text search)"
            } else {
                name
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let (shell, joins, extra) = match os {
        Os::Windows => (
            "cmd",
            "&, |, <, >, ^, %, unquoted , ; =, or link-following flags (-L, -H, -R, -l)",
            " PowerShell: powershell -NoProfile -Command \"...\".",
        ),
        Os::Unix => (
            "sh",
            ";, &, |, <, >, $, `, parentheses, or link-following flags (-L, -H, -R, -l)",
            "",
        ),
    };
    format!(
        "Use for: running a command in {shell} and seeing its output, cut short if long. These \
         commands only read, and need no approval while they stay in the chat's folders: \
         {reads_text}; use one of them on its own, without {joins}.\n\
         Not for: reading or editing a text file (lean_file_read and the replace tools number \
         lines and keep its encoding); writing or running host Python scripts unless the user \
         explicitly asked for one; making or converting .xlsx or .docx files by script, COM \
         or XML (lean_excel_write, lean_word_write_doc: group \"office\"); reading .pdf, .docx \
         or .xlsx files (their readers); charts or tables in the chat (generate_accessible_*); \
         calculations (execute_math_python); or downloading a URL (lean_web_scrape with path). \
         Anything but the reads above is a change, and asks first when it reaches outside the \
         chat's folders.\n\
         How: pass `command`; it runs in the chat's folder unless `cwd` says otherwise, for up to \
         `timeout_secs` (30 by default, 300 at most). Scripts and test files go in work/, never \
         outputs/.{extra}"
    )
}

/// Runs a command with an explicit timeout (so tests don't wait 30s) and
/// returns the child's pid alongside the envelope so tests can assert the
/// process is actually reaped on timeout.
async fn shell_impl(
    command: &str,
    dry_run: bool,
    timeout: Duration,
    cwd: Option<&str>,
) -> (String, Option<u32>) {
    if dry_run {
        return (
            success_response(
                json!({"command": command}),
                Some("[DRY RUN] Command not executed."),
                false,
                None,
            ),
            None,
        );
    }

    #[cfg(windows)]
    let mut std_cmd = {
        let mut c = std::process::Command::new("cmd");
        // `/s /c "..."` strips only our outer quote pair, preserving inner
        // quotes (e.g. `"C:\Program Files\Python\python.exe" "script.py"`).
        c.raw_arg(format!("/s /c \"{command}\""));
        // Prevent cmd.exe from searching `cwd` before PATH for non-builtin
        // commands (so a repo's `rg.bat` cannot hijack a read-only call).
        c.env("NoDefaultCurrentDirectoryInExePath", "1");
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };
    #[cfg(not(windows))]
    let mut std_cmd = {
        let mut c = std::process::Command::new("/bin/sh");
        c.arg("-c").arg(command);
        // Its own process group, led by the shell (pgid == its pid), so the
        // timeout path can signal every process the command started, however
        // deep, with one `kill(-pgid)`.
        #[cfg(unix)]
        c.process_group(0);
        c
    };
    if let Some(dir) = cwd.filter(|d| !d.trim().is_empty()) {
        std_cmd.current_dir(dir);
    }
    std_cmd.stdout(Stdio::piped());
    std_cmd.stderr(Stdio::piped());
    std_cmd.stdin(Stdio::null());

    // `kill_on_drop(true)` is the last-resort guard: any early return or
    // dropped future kills the process, so no orphaned shell is left
    // running. The timeout path kills the process *tree* explicitly (see
    // the `Err` arm below) before this backstop is needed.
    let mut child = match tokio::process::Command::from(std_cmd)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return (
                error_response(
                    "SHELL_SPAWN_ERROR",
                    &format!("Failed to spawn shell: {e}"),
                    None,
                    None,
                ),
                None,
            );
        }
    };
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    // Read both pipes to (bounded) EOF *concurrently* — draining them
    // sequentially can deadlock when one pipe fills while the child blocks
    // writing to the other. The child itself is deliberately NOT part of
    // this future: on timeout it must still be owned below so the tree kill
    // lands on a live root (see the `Err` arm).
    let capture = async {
        tokio::join!(
            read_bounded(stdout, SHELL_MAX_CAPTURE_BYTES),
            read_bounded(stderr, SHELL_MAX_CAPTURE_BYTES),
        )
    };

    match tokio::time::timeout(timeout, capture).await {
        Ok(((out_bytes, out_truncated), (err_bytes, err_truncated))) => {
            // Both pipes hit EOF, so the child has exited (no grandchild
            // holds a write end); `wait` just collects the status.
            let status = match child.wait().await {
                Ok(s) => s,
                Err(e) => {
                    return (
                        error_response(
                            "SHELL_SPAWN_ERROR",
                            &format!("Failed to run shell: {e}"),
                            None,
                            None,
                        ),
                        pid,
                    );
                }
            };
            let output = std::process::Output {
                status,
                stdout: out_bytes,
                stderr: err_bytes,
            };
            (finish_command(output, out_truncated || err_truncated, command), pid)
        }
        Err(_) => {
            // `kill_on_drop` reaps only the direct `cmd.exe` / `sh`; take down
            // the whole tree so grandchildren don't outlive the timeout (audit
            // #117). This runs *before* the child is dropped, while the root
            // is still alive for `taskkill /T` to walk from (on Unix the
            // process group outlives its leader, so order matters less).
            if let Some(pid) = pid {
                kill_process_tree(pid).await;
            }
            // Reap (bounded, so a failed kill can never hang the tool);
            // `kill_on_drop` remains the backstop beyond that.
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            (
                error_response(
                    "SHELL_TIMEOUT",
                    &format!("Command timed out after {}s", timeout.as_secs()),
                    None,
                    Some(if timeout.as_secs() < SHELL_MAX_TIMEOUT_SECS as u64 {
                        "Pass timeout_secs (up to 300) for a longer run, or split the work into \
                         smaller commands."
                    } else {
                        "It ran for the longest allowed. Split the work into smaller commands."
                    }),
                ),
                pid,
            )
        }
    }
}

/// Kills the process tree rooted at `pid`, best-effort. On Windows this is
/// `taskkill /T /F` (`/T` walks the child tree, `/F` forces); errors are
/// ignored because the pid may already be gone — `kill_on_drop` races us
/// here, and `taskkill /T` on a dead root kills nothing, which is the one
/// grandchild-orphan case this does not cover (a Job Object would; noted
/// for the record, not worth the extra `windows-sys` dependency today).
#[cfg(windows)]
async fn kill_process_tree(pid: u32) {
    let mut cmd = std::process::Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    cmd.stdin(Stdio::null());
    let _ = tokio::process::Command::from(cmd).status().await;
}

/// Unix: the shell was spawned as the leader of its own process group (see
/// `process_group(0)` above), so `SIGKILL` to `-pid` reaches it and every
/// descendant that has not deliberately left the group (`setsid`, a daemon
/// double-fork). Unlike `taskkill /T` this still works after the leader has
/// exited, because the group lives on while any member does. `ESRCH` (the
/// group is already gone) is the expected race with `kill_on_drop` and is
/// ignored.
#[cfg(unix)]
async fn kill_process_tree(pid: u32) {
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return;
    };
    // SAFETY: `kill` has no memory-safety preconditions; a negative pid
    // addresses a process group. `pgid` is a pid we spawned, never 0 or 1,
    // so this cannot signal our own group or every process we may signal.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

/// Total character cap on shell output returned to the model (guards against
/// single-line minified files bypassing `SHELL_MAX_LINES`).
const SHELL_MAX_CHARS: usize = 32_000;
const SHELL_KEEP_HEAD_CHARS: usize = 16_000;
const SHELL_KEEP_TAIL_CHARS: usize = 16_000;

fn cap_chars(text: &str) -> (String, bool) {
    let total = text.chars().count();
    if total <= SHELL_MAX_CHARS {
        return (text.to_string(), false);
    }
    let head: String = text.chars().take(SHELL_KEEP_HEAD_CHARS).collect();
    let tail_start = text
        .char_indices()
        .rev()
        .nth(SHELL_KEEP_TAIL_CHARS - 1)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let tail = &text[tail_start..];
    let omitted = total.saturating_sub(SHELL_KEEP_HEAD_CHARS + SHELL_KEEP_TAIL_CHARS);
    (
        format!("{head}\n... [{omitted} chars omitted] ...\n{tail}"),
        true,
    )
}

/// The text searcher a command runs, if it is one: `findstr`, `grep`, `rg`
/// or Windows `find`. Their exit code 1 means "no match", not a failure.
fn search_command(command: &str) -> Option<String> {
    let first = command.split_whitespace().next()?;
    let name = first
        .trim_matches('"')
        .rsplit(['\\', '/'])
        .next()?
        .to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name).to_string();
    matches!(name.as_str(), "findstr" | "grep" | "egrep" | "rg" | "find").then_some(name)
}

/// How a `findstr` search is more likely to find what was meant: in a code
/// review, 13 searches came back empty because `|` is not "or" to findstr and
/// a folder given to `/s` without a file pattern searches nothing.
fn findstr_hint(command: &str) -> String {
    let mut hint = String::from(
        "findstr's rules: alternatives are separated by spaces inside the quotes \
         (findstr /i \"alpha beta\"), not | or \\|; with /s give a file pattern \
         (findstr /s /n \"name\" src\\*.py), since a bare folder name searches nothing.",
    );
    if !command.contains('|') && command.contains("/s") {
        hint.push_str(" Check that the file pattern names the files you mean.");
    }
    hint.push_str(" lean_file_search does this across a folder in one call.");
    hint
}

/// [`finish`], knowing the command: a search that found nothing (exit 1 with
/// no error text) is a result, "no matches", rather than an error.
fn finish_command(output: std::process::Output, capture_truncated: bool, command: &str) -> String {
    let code = output.status.code();
    if let (Some(1), Some(tool)) = (code, search_command(command)) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.trim().is_empty() && stderr.trim().is_empty() {
            let mut msg = format!("No matches: {tool} exited with 1, which means it found nothing.");
            if tool == "findstr" {
                msg.push(' ');
                msg.push_str(&findstr_hint(command));
            }
            return success_response(json!(""), Some(&msg), false, None);
        }
        if tool == "findstr" {
            let out = finish(output, capture_truncated);
            return match serde_json::from_str::<serde_json::Value>(&out) {
                Ok(mut v) if v["status"] == "error" => {
                    v["hint"] = json!(findstr_hint(command));
                    v.to_string()
                }
                _ => out,
            };
        }
    }
    finish(output, capture_truncated)
}

fn finish(output: std::process::Output, capture_truncated: bool) -> String {
    let returncode = output.status.code().unwrap_or(-1);

    let format_lines = |raw: &str, max_lines: usize, keep_head: usize, keep_tail: usize| {
        let cleaned = strip_ansi(raw);
        let trimmed = cleaned.trim();
        let lines = py_splitlines(trimmed);
        if lines.len() > max_lines {
            let head = if keep_head > 0 {
                format!("{}\n", lines[..keep_head].join("\n"))
            } else {
                String::new()
            };
            let tail = lines[lines.len() - keep_tail..].join("\n");
            let omitted = lines.len() - keep_head - keep_tail;
            (
                format!("{head}... [{omitted} lines omitted] ...\n{tail}"),
                true,
            )
        } else {
            (trimmed.to_string(), false)
        }
    };

    if returncode != 0 {
        let stderr_raw = String::from_utf8_lossy(&output.stderr);
        let (stderr_lines, _) = format_lines(&stderr_raw, SHELL_KEEP_TAIL, 0, SHELL_KEEP_TAIL);
        let (stderr, _) = cap_chars(&stderr_lines);
        // Surface stdout tail on failure too (pytest/tsc/cargo/fc/diff/rg
        // write diagnostics or match output to stdout and exit non-zero).
        let stdout_raw = String::from_utf8_lossy(&output.stdout);
        let (stdout_lines, _) = format_lines(&stdout_raw, SHELL_KEEP_TAIL, 0, SHELL_KEEP_TAIL);
        let (stdout, _) = cap_chars(&stdout_lines);
        let combined = match (stdout.is_empty(), stderr.is_empty()) {
            (false, false) => {
                let (c, _) = cap_chars(&format!("{stderr}\n\n[stdout]\n{stdout}"));
                c
            }
            (false, true) => stdout,
            (true, false) => stderr,
            (true, true) => String::new(),
        };
        let hint = failing_script_line(&stderr_raw);
        return error_response(
            "SHELL_NONZERO",
            &format!("Exit code {returncode}"),
            Some(&combined),
            hint.as_deref(),
        );
    }

    let stdout_raw = String::from_utf8_lossy(&output.stdout);
    let (stdout_lines, line_truncated) =
        format_lines(&stdout_raw, SHELL_MAX_LINES, SHELL_KEEP_HEAD, SHELL_KEEP_TAIL);
    let (mut final_output, char_truncated) = cap_chars(&stdout_lines);
    let mut truncated = line_truncated || char_truncated || capture_truncated;
    if final_output.is_empty() {
        let stderr_raw = String::from_utf8_lossy(&output.stderr);
        let (stderr_lines, st_line_trunc) =
            format_lines(&stderr_raw, SHELL_MAX_LINES, SHELL_KEEP_HEAD, SHELL_KEEP_TAIL);
        if !stderr_lines.is_empty() {
            let (stderr_capped, st_char_trunc) = cap_chars(&stderr_lines);
            final_output = stderr_capped;
            truncated = truncated || st_line_trunc || st_char_trunc;
        }
    }

    // No `{"returncode": 0}`: a success always exited 0, and a failure is
    // the SHELL_NONZERO error above, which names its code.
    success_response(json!(final_output), None, truncated, None)
}

/// Where a failing script says it failed — the last frame of a Python
/// traceback outside the standard library and installed packages, or a
/// PowerShell error's `At <script>.ps1:<line>` — as a hint to fix that line
/// in place. In the A/B benchmark a failed script was usually resent whole,
/// which cost more output than anything else the model did.
fn failing_script_line(stderr: &str) -> Option<String> {
    let mut found: Option<(String, u32)> = None;
    for line in stderr.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("File \"") {
            if let Some((file, tail)) = rest.split_once('"') {
                let lower = file.to_ascii_lowercase().replace('\\', "/");
                let library = lower.contains("site-packages")
                    || lower.contains("/lib/python")
                    || lower.contains("/python3.")
                    || lower.contains("/python3/")
                    || lower.starts_with('<');
                if let Some(n) = tail
                    .strip_prefix(", line ")
                    .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
                    .and_then(|d| d.parse().ok())
                {
                    if !library {
                        found = Some((file.to_string(), n));
                    }
                }
            }
        } else if let Some(rest) = t.strip_prefix("At ") {
            // `At C:\work\build.ps1:12 char:5`
            if let Some(i) = rest.to_ascii_lowercase().find(".ps1:") {
                let file = rest[..i + 4].trim();
                let n = rest[i + 5..]
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .and_then(|d| d.parse().ok());
                if let Some(n) = n {
                    found.get_or_insert((file.to_string(), n));
                }
            }
        }
    }
    let (file, n) = found?;
    let name = std::path::Path::new(&file)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or(file);
    Some(format!(
        "The error is at line {n} of {name}. Fix that line with lean_file_replace_lines or \
         lean_file_replace_str and run it again, rather than writing the whole script again."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failing_scripts_line_is_named() {
        let py = "Traceback (most recent call last):\n  File \"C:\\chat\\work\\build.py\", line 42, in <module>\n    main()\n  File \"C:\\Python312\\Lib\\site-packages\\openpyxl\\x.py\", line 9, in f\nKeyError: 'a'";
        let hint = failing_script_line(py).unwrap();
        assert!(hint.contains("line 42 of build.py"), "{hint}");
        let ps = "Exception calling \"Open\"\nAt C:\\chat\\work\\make.ps1:12 char:5\n+ $wb.Open()";
        assert!(failing_script_line(ps).unwrap().contains("line 12 of make.ps1"));
        assert!(failing_script_line("error: something").is_none());
    }

    #[tokio::test]
    async fn dry_run_does_not_execute() {
        let s = shell("echo should-not-run", None, None, true).await;
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["status"], "success");
        assert!(v["message"].as_str().unwrap().contains("DRY RUN"));
    }

    #[tokio::test]
    async fn runs_and_captures_stdout() {
        let s = shell("echo hello-kitty", None, None, false).await;
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["status"], "success");
        assert!(v["data"].as_str().unwrap().contains("hello-kitty"));
    }

    #[tokio::test]
    async fn a_search_that_finds_nothing_is_a_result_not_an_error() {
        let dir = std::env::temp_dir().join(format!("kt-shell-nomatch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        #[cfg(windows)]
        let cmd = "findstr /n \"nothing-here|or-here\" a.txt";
        #[cfg(not(windows))]
        let cmd = "grep -n nothing-here a.txt";
        let s = shell(cmd, dir.to_str(), None, false).await;
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["status"], "success", "{s}");
        assert!(v["message"].as_str().unwrap().starts_with("No matches"), "{s}");
        #[cfg(windows)]
        assert!(v["message"].as_str().unwrap().contains("not | or"), "{s}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_text_searchers_count_as_searches() {
        assert_eq!(search_command("findstr /s x *.py").as_deref(), Some("findstr"));
        assert_eq!(search_command("C:\\Tools\\rg.exe foo").as_deref(), Some("rg"));
        assert_eq!(search_command("python x.py"), None);
    }

    #[tokio::test]
    async fn nonzero_exit_reports_shell_nonzero() {
        let s = shell("exit 3", None, None, false).await;
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["status"], "error");
        assert_eq!(v["error_code"], "SHELL_NONZERO");
    }

    #[tokio::test]
    async fn it_runs_in_the_folder_it_is_given() {
        let dir = std::env::temp_dir().join(format!("kt-shell-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker-file.txt"), "x").unwrap();
        #[cfg(windows)]
        let cmd = "dir /b";
        #[cfg(not(windows))]
        let cmd = "ls";
        let s = shell(cmd, Some(&dir.to_string_lossy()), None, false).await;
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert!(
            v["data"].as_str().unwrap().contains("marker-file.txt"),
            "{v}"
        );
        let missing = dir.join("nope");
        let s = shell(cmd, Some(&missing.to_string_lossy()), None, false).await;
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error_code"], "PATH_NOT_FOUND");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_description_names_this_system_s_read_commands() {
        let d = description();
        #[cfg(windows)]
        assert!(
            d.contains("cmd") && d.contains("dir, type") && d.contains("findstr"),
            "{d}"
        );
        #[cfg(not(windows))]
        assert!(d.contains("sh") && d.contains("ls"), "{d}");
        assert!(d.contains("lean_web_scrape with path"));
        assert!(!d.contains("lean_shell_ro"));
    }

    #[test]
    fn strip_ansi_removes_escape_sequences() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
    }

    #[tokio::test]
    async fn timeout_kills_the_child_process() {
        // A command that would run far longer than the timeout; the timed-out
        // run must reap the direct child, not leak it (regression:
        // `wait_with_output` + dropped future without kill_on_drop left the
        // process running).
        //
        // Note: use a *pure `cmd` builtin* long loop (`for /L ... @rem`) rather
        // than e.g. `ping -n 60` — a toolbox-style command would forklift a
        // grandchild process that survives the parent kill, and a leftover
        // 60s `ping` grandchild delays the test process's own teardown.
        #[cfg(windows)]
        let cmd = "for /L %i in (1,1,2000000000) do @rem";
        #[cfg(not(windows))]
        let cmd = "sleep 60";

        let (response, pid) = shell_impl(cmd, false, Duration::from_millis(300), None).await;
        let v: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(v["error_code"], "SHELL_TIMEOUT", "{v}");
        let pid = pid.expect("spawned child must report a pid");

        // Give the kill a moment to land, then assert the process is gone.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !pid_alive(pid),
            "child process {pid} still alive after timeout"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_tree() {
        // Audit #117: `kill_on_drop` reaps only the direct `cmd.exe`; a
        // grandchild it spawned (here `ping`, which `cmd /c` waits on) used
        // to be orphaned and keep running past the timeout. The timeout path
        // now `taskkill /T /F`s the whole tree.
        let before = ping_pids();
        let (response, pid) = shell_impl(
            "ping -n 99999 127.0.0.1 > nul",
            false,
            Duration::from_millis(300),
            None,
        )
        .await;
        let v: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(v["error_code"], "SHELL_TIMEOUT", "{v}");
        assert!(pid.is_some());

        // Give the tree kill a moment to land, then assert no *new* ping
        // survived (pre-existing ones, if any, are not ours to judge).
        tokio::time::sleep(Duration::from_millis(500)).await;
        let leaked: Vec<u32> = ping_pids()
            .into_iter()
            .filter(|p| !before.contains(p))
            .collect();
        assert!(
            leaked.is_empty(),
            "grandchild ping process(es) leaked past the timeout: {leaked:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        // The Unix half of audit #117: a backgrounded grandchild (`sleep &`)
        // is not the shell's direct child, so `kill_on_drop` alone would leave
        // it running. The marker file names its pid so the test can check it
        // without scanning the process table.
        let dir = std::env::temp_dir().join(format!("kitty-shell-pg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("grandchild.pid");
        let cmd = format!("sleep 60 & echo $! > '{}'; wait", marker.display());

        let (response, _) = shell_impl(&cmd, false, Duration::from_millis(500), None).await;
        let v: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(v["error_code"], "SHELL_TIMEOUT", "{v}");

        let grandchild: u32 = std::fs::read_to_string(&marker)
            .expect("the shell wrote the grandchild's pid")
            .trim()
            .parse()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        // A killed grandchild is reparented to init and reaped there; until
        // then it is a zombie, which is dead for our purposes.
        let state = std::fs::read_to_string(format!("/proc/{grandchild}/stat")).unwrap_or_default();
        let alive = state
            .rsplit(')')
            .next()
            .and_then(|rest| rest.split_whitespace().next())
            .is_some_and(|s| s != "Z");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !alive,
            "grandchild {grandchild} survived the timeout: {state}"
        );
    }

    #[cfg(windows)]
    fn ping_pids() -> Vec<u32> {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq ping.exe", "/FO", "CSV", "/NH"])
            .output();
        match out {
            Ok(o) => String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.split(',').nth(1))
                .filter_map(|f| f.trim_matches('"').parse::<u32>().ok())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    #[tokio::test]
    async fn read_bounded_truncates_oversized_streams() {
        let huge = vec![b'a'; SHELL_MAX_CAPTURE_BYTES + 10_000];
        let (data, truncated) = read_bounded(Some(huge.as_slice()), SHELL_MAX_CAPTURE_BYTES).await;
        assert!(truncated);
        assert!(data.len() <= SHELL_MAX_CAPTURE_BYTES);
        assert!(data.len() >= SHELL_MAX_CAPTURE_BYTES - 8192);
    }

    #[tokio::test]
    async fn read_bounded_passes_through_small_streams() {
        let (data, truncated) =
            read_bounded(Some(b"hello".as_slice()), SHELL_MAX_CAPTURE_BYTES).await;
        assert_eq!(&data, b"hello");
        assert!(!truncated);
    }

    #[test]
    fn finish_marks_capture_truncation_even_when_under_line_cap() {
        let output = std::process::Output {
            status: success_status(),
            stdout: b"only a few lines\n".to_vec(),
            stderr: Vec::new(),
        };
        let s = finish(output, true);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["truncated"], true);
    }

    #[cfg(windows)]
    fn success_status() -> std::process::ExitStatus {
        std::process::Command::new("cmd")
            .arg("/c")
            .arg("exit 0")
            .status()
            .unwrap()
    }

    #[cfg(not(windows))]
    fn success_status() -> std::process::ExitStatus {
        std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .status()
            .unwrap()
    }

    #[cfg(windows)]
    fn pid_alive(pid: u32) -> bool {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}")])
            .output();
        match out {
            Ok(o) => {
                let s = String::from_utf8_lossy(&o.stdout);
                !s.to_lowercase().contains("no tasks") && s.contains(&pid.to_string())
            }
            Err(_) => false,
        }
    }

    #[cfg(not(windows))]
    fn pid_alive(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
}

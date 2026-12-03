//! Running things on a server: one command to look around (`ssh_inspect`),
//! or a script with its files, uploaded and run (`run_ssh_script`).
//!
//! A script run is three connections. The first makes a private temporary
//! folder on the server (`mktemp -d`); `scp` copies the script and its files
//! into it from the run's local folder; the third checks the script's syntax
//! (`bash -n`), runs it, as root through sudo when asked, and removes the
//! folder. Its output streams back line by line for the card, and the whole
//! of it is saved next to the local copy of the script.
//!
//! The script records its process id in the folder as it starts. Stop then
//! ends it on the server, not only the connection: a fourth connection
//! (through sudo when the script runs as root) signals the script's whole
//! process group, TERM and then KILL, and removes the folder
//! ([`stop_command`]). Closing the connection alone would leave a running
//! `apt-get` or `docker pull` going.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::exe;
use super::hosts::SudoMode;

/// How long one `ssh_inspect` command may take.
pub const INSPECT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long one script may run: long enough for `apt upgrade` or a large
/// image pull, short enough that a hung script ends.
pub const SCRIPT_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Most output a result hands the model (the end of it: where errors are).
const RESULT_CHARS: usize = 12_000;

/// Most output kept for the log file.
const LOG_BYTES: usize = 4 * 1024 * 1024;

/// The end of `text`, at most `max` characters, starting on a line.
pub fn tail(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_string(), false);
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let cut = &text[start..];
    let cut = cut.find('\n').map(|i| &cut[i + 1..]).unwrap_or(cut);
    (cut.to_string(), true)
}

/// What running something did, as the tool reports it.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub ok: bool,
    /// The command's exit code: `None` when it was stopped, timed out, or
    /// never started.
    pub exit_code: Option<i32>,
    /// The end of what it printed, stdout and stderr together.
    pub output: String,
    /// Earlier output was left out.
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    pub seconds: u64,
    /// Where the whole output was saved, for a script run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
}

impl Outcome {
    fn failed(error: String, started: Instant) -> Self {
        Self {
            ok: false,
            exit_code: None,
            output: String::new(),
            truncated: false,
            error: Some(error),
            stopped: false,
            seconds: started.elapsed().as_secs(),
            log: None,
        }
    }
}

/// Run one command on `alias` and wait for it.
pub async fn inspect(alias: &str, command: &str) -> Outcome {
    let started = Instant::now();
    let mut cmd = match exe::command("ssh") {
        Ok(c) => c,
        Err(e) => return Outcome::failed(e, started),
    };
    cmd.args(exe::NON_INTERACTIVE).arg(alias).arg(command);
    match exe::run(cmd, INSPECT_TIMEOUT).await {
        Err(e) => Outcome::failed(e, started),
        Ok(out) if out.code == Some(255) => {
            Outcome::failed(exe::explain_failure(&out.stderr), started)
        }
        Ok(out) => {
            let ok = out.ok();
            let mut all = out.stdout;
            if !out.stderr.trim().is_empty() {
                if !all.is_empty() && !all.ends_with('\n') {
                    all.push('\n');
                }
                all.push_str(&out.stderr);
            }
            let (output, truncated) = tail(&all, RESULT_CHARS);
            Outcome {
                ok,
                exit_code: out.code,
                output,
                truncated,
                error: None,
                stopped: false,
                seconds: started.elapsed().as_secs(),
                log: None,
            }
        }
    }
}

/// Runs waiting to be stopped, by action id.
fn stops() -> &'static Mutex<HashMap<String, oneshot::Sender<()>>> {
    static CELL: OnceLock<Mutex<HashMap<String, oneshot::Sender<()>>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Stop the run behind `action_id`. Returns whether one was running.
pub fn stop(action_id: &str) -> bool {
    stops()
        .lock()
        .unwrap()
        .remove(action_id)
        .is_some_and(|tx| tx.send(()).is_ok())
}

/// A script run, ready to go: its local folder holds `run.sh` and the files.
pub struct ScriptRun<'a> {
    pub alias: &'a str,
    pub action_id: &'a str,
    /// The local folder with `run.sh` and the files to upload.
    pub dir: &'a Path,
    /// The file names in `dir` to upload, `run.sh` first.
    pub files: &'a [String],
    pub as_root: bool,
    pub sudo: SudoMode,
    /// The sudo password, for a host that asks for one.
    pub password: Option<String>,
}

/// How a command runs as root on a host: through sudo, reading the
/// password from stdin where the host asks for one.
fn sudo_prefix(as_root: bool, sudo: SudoMode) -> &'static str {
    match (as_root, sudo) {
        (false, _) => "",
        (true, SudoMode::Password) => "sudo -S -p '' ",
        (true, _) => "sudo -n ",
    }
}

/// The command the server runs: check the script, run it (recording its
/// process id for Stop), clean up.
pub fn remote_command(dir: &str, as_root: bool, sudo: SudoMode) -> String {
    let runner = sudo_prefix(as_root, sudo);
    format!(
        "cd '{dir}' && bash -n run.sh && {runner}bash -c 'echo $$ > pid && exec bash run.sh'; \
         rc=$?; cd /; rm -rf '{dir}' 2>/dev/null; exit $rc"
    )
}

/// What Stop runs on the server: end the script's process group (TERM, up
/// to 5 s to finish, then KILL) and remove its folder. As root when the
/// script runs as root, since its processes are root's.
pub fn stop_command(dir: &str, as_root: bool, sudo: SudoMode) -> String {
    let inner = format!(
        "p=$(cat {dir}/pid 2>/dev/null); case \"$p\" in \"\"|*[!0-9]*) p=;; esac; \
         if [ -n \"$p\" ]; then g=$(ps -o pgid= -p \"$p\" | tr -d \" \"); \
         if [ -n \"$g\" ] && [ \"$g\" -gt 1 ]; then kill -s TERM -- \"-$g\" 2>/dev/null; i=0; \
         while [ $i -lt 5 ] && kill -0 -- \"-$g\" 2>/dev/null; do sleep 1; i=$((i+1)); done; \
         kill -s KILL -- \"-$g\" 2>/dev/null; fi; fi; rm -rf {dir}; echo kitty_stopped"
    );
    format!("{}sh -c '{inner}'", sudo_prefix(as_root, sudo))
}

/// End the run in `dir` on the server. Returns whether the server said it
/// did.
async fn stop_remote(run: &ScriptRun<'_>, dir: &str) -> bool {
    let Ok(mut cmd) = exe::command("ssh") else {
        return false;
    };
    cmd.args(exe::NON_INTERACTIVE)
        .arg(run.alias)
        .arg(stop_command(dir, run.as_root, run.sudo));
    let password = run
        .password
        .as_ref()
        .filter(|_| run.as_root && run.sudo == SudoMode::Password);
    cmd.stdin(if password.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    if let (Some(pw), Some(mut stdin)) = (password, child.stdin.take()) {
        let _ = stdin.write_all(format!("{pw}\n").as_bytes()).await;
        drop(stdin);
    }
    match tokio::time::timeout(Duration::from_secs(40), child.wait_with_output()).await {
        Ok(Ok(out)) => String::from_utf8_lossy(&out.stdout).contains("kitty_stopped"),
        _ => false,
    }
}

async fn make_remote_dir(alias: &str) -> Result<String, String> {
    let mut cmd = exe::command("ssh")?;
    cmd.args(exe::NON_INTERACTIVE)
        .arg(alias)
        .arg("mktemp -d /tmp/kitty-run-XXXXXXXX");
    let out = exe::run(cmd, Duration::from_secs(60)).await?;
    let dir = out.stdout.trim().to_string();
    if !out.ok() || !dir.starts_with("/tmp/kitty-run-") || dir.contains(['\'', ' ', '\n']) {
        return Err(if out.code == Some(255) {
            exe::explain_failure(&out.stderr)
        } else {
            format!(
                "Could not make a temporary folder on the server: {}",
                out.stderr.trim()
            )
        });
    }
    Ok(dir)
}

async fn upload(run: &ScriptRun<'_>, remote_dir: &str) -> Result<(), String> {
    let mut cmd = exe::command("scp")?;
    // Run from the local folder and name the files bare, so a Windows drive
    // letter can never be read as a host name.
    cmd.current_dir(run.dir)
        .arg("-q")
        .args(exe::NON_INTERACTIVE)
        .args(run.files)
        .arg(format!("{}:{remote_dir}/", run.alias));
    let out = exe::run(cmd, Duration::from_secs(300)).await?;
    if out.ok() {
        Ok(())
    } else {
        Err(format!(
            "Could not upload the script: {}",
            exe::explain_failure(&out.stderr)
        ))
    }
}

/// Upload and run a script, calling `on_line` with each line it prints.
pub async fn run_script(run: ScriptRun<'_>, on_line: impl Fn(&str)) -> Outcome {
    let started = Instant::now();
    let (stop_tx, mut stop_rx) = oneshot::channel();
    stops()
        .lock()
        .unwrap()
        .insert(run.action_id.to_string(), stop_tx);
    let outcome = run_script_inner(&run, &on_line, &mut stop_rx, started).await;
    stops().lock().unwrap().remove(run.action_id);
    outcome
}

async fn run_script_inner(
    run: &ScriptRun<'_>,
    on_line: &impl Fn(&str),
    stop_rx: &mut oneshot::Receiver<()>,
    started: Instant,
) -> Outcome {
    on_line(&format!("Connecting to {}\u{2026}", run.alias));
    let remote_dir = match make_remote_dir(run.alias).await {
        Ok(d) => d,
        Err(e) => return Outcome::failed(e, started),
    };
    on_line(&format!("Uploading {} file(s)\u{2026}", run.files.len()));
    if let Err(e) = upload(run, &remote_dir).await {
        return Outcome::failed(e, started);
    }
    // Stopped while connecting or uploading: nothing has started yet.
    if stop_rx.try_recv().is_ok() {
        let _ = stop_remote(run, &remote_dir).await;
        return Outcome {
            stopped: true,
            ..Outcome::failed("The user stopped it before it started.".to_string(), started)
        };
    }
    on_line(if run.as_root {
        "Running as root\u{2026}"
    } else {
        "Running\u{2026}"
    });

    let mut cmd = match exe::command("ssh") {
        Ok(c) => c,
        Err(e) => return Outcome::failed(e, started),
    };
    cmd.args(exe::NON_INTERACTIVE)
        .arg(run.alias)
        .arg(remote_command(&remote_dir, run.as_root, run.sudo));
    let password = run
        .password
        .as_ref()
        .filter(|_| run.as_root && run.sudo == SudoMode::Password);
    if password.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::failed(format!("Could not start SSH: {e}"), started),
    };
    if let (Some(pw), Some(mut stdin)) = (password, child.stdin.take()) {
        // Sudo reads one line; closing stdin then gives the script an empty
        // one, so nothing in it can wait for input.
        let _ = stdin.write_all(format!("{pw}\n").as_bytes()).await;
        drop(stdin);
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    for stream in [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stream);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf)
                            .trim_end_matches(['\n', '\r'])
                            .to_string();
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    drop(tx);

    let mut log = String::new();
    let mut stopped = false;
    let mut ended_on_server = false;
    let mut timed_out = false;
    let deadline = tokio::time::sleep(SCRIPT_TIMEOUT);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            line = rx.recv() => match line {
                Some(line) => {
                    on_line(&line);
                    if log.len() < LOG_BYTES {
                        log.push_str(&line);
                        log.push('\n');
                    }
                }
                None => break,
            },
            _ = &mut *stop_rx, if !stopped => {
                stopped = true;
                on_line("Stopping it on the server\u{2026}");
                ended_on_server = stop_remote(run, &remote_dir).await;
                let _ = child.start_kill();
            }
            _ = &mut deadline, if !timed_out => {
                timed_out = true;
                ended_on_server = stop_remote(run, &remote_dir).await;
                let _ = child.start_kill();
            }
        }
    }
    let status = child.wait().await.ok();
    let code = if stopped || timed_out {
        None
    } else {
        status.and_then(|s| s.code())
    };
    let (output, truncated) = tail(&log, RESULT_CHARS);
    let log_path = run.dir.join("output.log");
    let _ = std::fs::write(&log_path, &log);
    let on_server = if ended_on_server {
        " Kitty ended it on the server too; whatever it had already changed stays changed."
    } else {
        " Kitty could not reach the server to end it there, so it may still be running."
    };
    let error = if stopped {
        Some(format!("The user stopped it.{on_server}"))
    } else if timed_out {
        Some(format!(
            "It did not finish within {} minutes and was stopped.{on_server}",
            SCRIPT_TIMEOUT.as_secs() / 60
        ))
    } else if code == Some(255) && log.trim().is_empty() {
        Some("The connection failed before the script ran.".to_string())
    } else {
        None
    };
    Outcome {
        ok: code == Some(0),
        exit_code: code,
        output,
        truncated,
        error,
        stopped,
        seconds: started.elapsed().as_secs(),
        log: Some(log_path.to_string_lossy().replace('\\', "/")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tail_starts_on_a_line() {
        let text = "one\ntwo\nthree\nfour\n";
        assert_eq!(tail(text, 100), (text.to_string(), false));
        let (t, cut) = tail(text, 9);
        assert!(cut);
        assert_eq!(t, "four\n");
    }

    #[test]
    fn the_remote_command_checks_runs_and_cleans_up() {
        let c = remote_command("/tmp/kitty-run-ab12", false, SudoMode::Nopasswd);
        assert_eq!(
            c,
            "cd '/tmp/kitty-run-ab12' && bash -n run.sh && bash -c 'echo $$ > pid && exec bash \
             run.sh'; rc=$?; cd /; rm -rf '/tmp/kitty-run-ab12' 2>/dev/null; exit $rc"
        );
        assert!(remote_command("/tmp/d", true, SudoMode::Nopasswd).contains("sudo -n bash -c"));
        assert!(remote_command("/tmp/d", true, SudoMode::Password)
            .contains("sudo -S -p '' bash -c"));
        // A host Kitty thinks has no sudo still tries, and sudo says why not.
        assert!(remote_command("/tmp/d", true, SudoMode::None).contains("sudo -n bash"));
    }

    #[test]
    fn stop_ends_the_process_group_and_cleans_up() {
        let c = stop_command("/tmp/kitty-run-ab12", false, SudoMode::Nopasswd);
        assert!(c.starts_with("sh -c '"), "{c}");
        assert!(c.ends_with("echo kitty_stopped'"), "{c}");
        assert!(c.contains("cat /tmp/kitty-run-ab12/pid"));
        assert!(c.contains("kill -s TERM -- \"-$g\""));
        assert!(c.contains("kill -s KILL -- \"-$g\""));
        assert!(c.contains("rm -rf /tmp/kitty-run-ab12;"));
        // One quoted argument for sh: nothing inside may close the quote.
        let inner = &c["sh -c '".len()..c.len() - 1];
        assert!(!inner.contains('\''), "{inner}");
        assert!(stop_command("/tmp/d", true, SudoMode::Nopasswd).starts_with("sudo -n sh -c"));
        assert!(stop_command("/tmp/d", true, SudoMode::Password).starts_with("sudo -S -p '' sh"));
    }
}

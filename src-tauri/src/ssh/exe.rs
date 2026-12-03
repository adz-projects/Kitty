//! The OpenSSH client programs Kitty drives: Windows' own (`System32\OpenSSH`,
//! an optional feature installed by default on Windows 10 1809 and later), or
//! whichever are on `PATH`.

use std::path::PathBuf;
use std::process::Stdio;

/// The full path of an OpenSSH program (`ssh`, `scp`, `ssh-keygen`,
/// `ssh-keyscan`), or `None` when it is not installed.
pub fn find(program: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let p = PathBuf::from(root)
            .join("System32")
            .join("OpenSSH")
            .join(format!("{program}.exe"));
        if p.is_file() {
            return Some(p);
        }
    }
    let name = if cfg!(windows) {
        format!("{program}.exe")
    } else {
        program.to_string()
    };
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(&name))
            .find(|p| p.is_file())
    })
}

/// Whether the SSH client is there at all.
pub fn available() -> bool {
    !cfg!(target_os = "android") && find("ssh").is_some() && find("scp").is_some()
}

pub const MISSING: &str = "The OpenSSH client is not installed. On Windows, add it under \
Settings \u{2192} System \u{2192} Optional features \u{2192} OpenSSH Client.";

/// A command for `program` that opens no console window, reads nothing from
/// Kitty's own stdin, and is killed if Kitty drops it.
pub fn command(program: &str) -> Result<tokio::process::Command, String> {
    let path = find(program).ok_or(MISSING)?;
    let mut cmd = tokio::process::Command::new(path);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(cmd)
}

/// Options every connection Kitty makes passes, whatever the host's config
/// says: never stop to ask (there is nobody to type), give up on a dead
/// server quickly, and notice a dropped connection.
pub const NON_INTERACTIVE: [&str; 6] = [
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=15",
    "-o",
    "ServerAliveInterval=15",
];

/// What a finished command printed and how it ended.
#[derive(Debug, Clone)]
pub struct Finished {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Finished {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

/// Run `cmd` to the end, at most `timeout`.
pub async fn run(
    mut cmd: tokio::process::Command,
    timeout: std::time::Duration,
) -> Result<Finished, String> {
    let child = cmd
        .spawn()
        .map_err(|e| format!("Could not start it: {e}"))?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => Ok(Finished {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }),
        Ok(Err(e)) => Err(format!("It failed: {e}")),
        Err(_) => Err(format!(
            "It did not finish within {} seconds.",
            timeout.as_secs()
        )),
    }
}

/// SSH's own complaint, made readable: the last line of what it printed
/// to stderr, with the common causes explained.
pub fn explain_failure(stderr: &str) -> String {
    let last = stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("")
        .to_string();
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("permission denied (publickey") || lower.contains("permission denied (") {
        "The server refused the key: it is not in ~/.ssh/authorized_keys for that user yet."
            .to_string()
    } else if lower.contains("host key verification failed") {
        "The server's host key is not trusted yet (or has changed). Check it in Settings \u{2192} \
         Remote hosts."
            .to_string()
    } else if lower.contains("could not resolve hostname") {
        "The server's name could not be found.".to_string()
    } else if lower.contains("connection timed out") || lower.contains("operation timed out") {
        "The server did not answer: check the address and that it is on.".to_string()
    } else if lower.contains("connection refused") {
        "The server refused the connection: is SSH running on that port?".to_string()
    } else if last.is_empty() {
        "SSH failed without saying why.".to_string()
    } else {
        last
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_failures_are_explained() {
        assert!(
            explain_failure("adam@1.2.3.4: Permission denied (publickey).\r\n")
                .contains("refused the key")
        );
        assert!(explain_failure("Host key verification failed.").contains("host key"));
        assert!(
            explain_failure("ssh: Could not resolve hostname nope: No such host is known.")
                .contains("could not be found")
        );
        assert_eq!(explain_failure("weird\nreal reason\n"), "real reason");
    }
}

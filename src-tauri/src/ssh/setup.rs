//! Setting a server up for Kitty: its own key, the server's host key, the key
//! on the server, the SSH config entry, and a connection test.
//!
//! Every step drives the OpenSSH programs and touches only the user's own
//! `~/.ssh`. The one step that needs the user's server password, putting the
//! key on the server, runs in a console window of its own where they type it
//! to SSH itself: Kitty never sees that password.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;

use super::exe;
use super::hosts::{self, HostFacts};

/// The file name of the key Kitty makes for itself in `~/.ssh`.
pub const KEY_NAME: &str = "kitty_ed25519";

pub fn key_path() -> Option<PathBuf> {
    hosts::ssh_dir().map(|d| d.join(KEY_NAME))
}

/// Forward slashes: what SSH config and the frontend both read cleanly.
pub fn display_path(p: &std::path::Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

#[derive(Debug, Clone, Serialize)]
pub struct KeyStatus {
    pub path: String,
    pub exists: bool,
    /// The public half, for the user to copy onto a server themselves.
    pub public_key: Option<String>,
}

pub fn key_status() -> Result<KeyStatus, String> {
    let path = key_path().ok_or("Kitty could not find your home folder.")?;
    let public = std::fs::read_to_string(path.with_extension("pub"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok(KeyStatus {
        path: display_path(&path),
        exists: path.is_file() && public.is_some(),
        public_key: public,
    })
}

/// Make Kitty's key (an ed25519 pair with no passphrase, since nobody is
/// there to type one when a script runs). Refused when it already exists.
pub async fn create_key() -> Result<KeyStatus, String> {
    let path = key_path().ok_or("Kitty could not find your home folder.")?;
    if path.exists() {
        return key_status();
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    }
    let machine = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "pc".to_string());
    let mut cmd = exe::command("ssh-keygen")?;
    cmd.args(["-q", "-t", "ed25519", "-N", "", "-C"])
        .arg(format!("kitty@{machine}"))
        .arg("-f")
        .arg(&path);
    let out = exe::run(cmd, Duration::from_secs(30)).await?;
    if !out.ok() {
        return Err(format!(
            "ssh-keygen could not make the key: {}",
            out.stderr.trim()
        ));
    }
    key_status()
}

/// How `known_hosts` and `ssh-keygen -F` name a server: `host`, or
/// `[host]:port` off port 22.
fn known_name(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

/// The host-key lines a scan found, waiting for the user to trust them,
/// by `host:port`. Kitty's own copy, so trusting adds exactly what was
/// shown and nothing the webview passes back.
fn scanned() -> &'static Mutex<HashMap<String, String>> {
    static CELL: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanResult {
    /// `SHA256:…` fingerprints with their key types, as the server's admin
    /// would see them with `ssh-keygen -lf`.
    pub fingerprints: Vec<String>,
    /// Already in `known_hosts`: nothing to trust.
    pub known: bool,
}

/// Whether `known_hosts` already has a key for the server.
async fn is_known(host: &str, port: u16) -> bool {
    let Ok(mut cmd) = exe::command("ssh-keygen") else {
        return false;
    };
    cmd.arg("-F").arg(known_name(host, port));
    exe::run(cmd, Duration::from_secs(10))
        .await
        .is_ok_and(|o| o.ok() && !o.stdout.trim().is_empty())
}

/// Ask the server for its host keys and fingerprint them.
pub async fn scan(host: &str, port: u16) -> Result<ScanResult, String> {
    if !hosts::valid_address(host) {
        return Err("That is not a server address.".to_string());
    }
    let mut cmd = exe::command("ssh-keyscan")?;
    cmd.args(["-T", "10", "-p"]).arg(port.to_string()).arg(host);
    let out = exe::run(cmd, Duration::from_secs(30)).await?;
    let lines: Vec<&str> = out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.is_empty() {
        return Err(format!(
            "The server did not answer on port {port}: check the address and that SSH is running."
        ));
    }
    let text = lines.join("\n") + "\n";
    let tmp = std::env::temp_dir().join(format!("kitty-hostkeys-{}.txt", std::process::id()));
    std::fs::write(&tmp, &text).map_err(|e| e.to_string())?;
    let mut fp = exe::command("ssh-keygen")?;
    fp.arg("-lf").arg(&tmp);
    let printed = exe::run(fp, Duration::from_secs(10)).await;
    let _ = std::fs::remove_file(&tmp);
    let printed = printed?;
    // "256 SHA256:abc… host (ED25519)" → "ED25519 SHA256:abc…"
    let fingerprints = printed
        .stdout
        .lines()
        .filter_map(|l| {
            let parts: Vec<&str> = l.split_whitespace().collect();
            let sha = parts.iter().find(|p| p.starts_with("SHA256:"))?;
            let kind = parts
                .last()
                .map(|k| k.trim_matches(|c| c == '(' || c == ')'))
                .unwrap_or("");
            Some(format!("{kind} {sha}"))
        })
        .collect();
    scanned()
        .lock()
        .unwrap()
        .insert(format!("{host}:{port}"), text);
    Ok(ScanResult {
        fingerprints,
        known: is_known(host, port).await,
    })
}

/// Add the keys the last scan of this server found to `known_hosts`.
pub fn trust(host: &str, port: u16) -> Result<(), String> {
    let lines = scanned()
        .lock()
        .unwrap()
        .remove(&format!("{host}:{port}"))
        .ok_or("Look the server up again first.")?;
    let dir = hosts::ssh_dir().ok_or("Kitty could not find your home folder.")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("known_hosts");
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&lines);
    std::fs::write(&path, text).map_err(|e| format!("Could not write {}: {e}", path.display()))
}

/// The batch file that puts Kitty's public key on the server: SSH asks for
/// the user's password in its console, which only the user sees.
fn install_script(ssh: &str, pub_key: &str, host: &str, port: u16, user: &str) -> String {
    format!(
        "@echo off\r\n\
         title Kitty: add a key to {user}@{host}\r\n\
         echo Kitty is adding its key to {user}@{host}, so it can connect without a password.\r\n\
         echo Type the password for {user} on that server when SSH asks for it.\r\n\
         echo.\r\n\
         type \"{pub_key}\" | \"{ssh}\" -p {port} -o StrictHostKeyChecking=yes -o PubkeyAuthentication=no {user}@{host} \
         \"umask 077; mkdir -p ~/.ssh && cat >> ~/.ssh/authorized_keys && echo && echo Key added. You can close this window and go back to Kitty.\"\r\n\
         echo.\r\n\
         pause\r\n"
    )
}

/// Open a console window that adds Kitty's key to the server. Returns once
/// the window is open; the user finishes it there.
pub fn open_install_window(host: &str, port: u16, user: &str) -> Result<(), String> {
    if !hosts::valid_address(host) || !hosts::valid_user(user) {
        return Err("Check the server address and user name.".to_string());
    }
    let key = key_status()?;
    if !key.exists {
        return Err("Make Kitty's key first.".to_string());
    }
    let ssh = exe::find("ssh").ok_or(exe::MISSING)?;
    let pub_key = key_path()
        .ok_or("Kitty could not find your home folder.")?
        .with_extension("pub");
    let script = install_script(
        &ssh.to_string_lossy(),
        &pub_key.to_string_lossy(),
        host,
        port,
        user,
    );
    let path = std::env::temp_dir().join("kitty-add-key.cmd");
    std::fs::write(&path, script).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        std::process::Command::new("cmd.exe")
            .arg("/c")
            .arg(&path)
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn()
            .map_err(|e| format!("Could not open the window: {e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err("Adding the key from Kitty works on Windows only. Copy the key instead.".to_string())
    }
}

/// What the connection test runs: who it is, the system, sudo, and the
/// tools a setup script would reach for. One `key=value` per line.
const PROBE: &str = "echo \"user=$(id -un)\"; echo \"groups=$(id -nG)\"; \
if [ -r /etc/os-release ]; then . /etc/os-release; echo \"os=$PRETTY_NAME\"; \
elif command -v sw_vers >/dev/null 2>&1; then echo \"os=macOS $(sw_vers -productVersion)\"; fi; \
echo \"kernel=$(uname -sr)\"; \
if sudo -n true 2>/dev/null; then echo sudo=nopasswd; fi; \
for c in apt-get dnf yum apk pacman zypper snap brew docker podman systemctl launchctl nginx; do \
command -v $c >/dev/null 2>&1 && echo \"has=$c\"; done; echo kitty_ok=1";

/// What a Windows server answers to `cmd /c ver`, from cmd or PowerShell.
const WINDOWS_BANNER: &str = "Microsoft Windows";

/// Why a Windows server is turned away.
pub const WINDOWS_UNSUPPORTED: &str = "That is a Windows server. /ssh drives a server with bash \
    scripts, so it works on Linux and macOS servers; Windows servers are not supported yet.";

/// Read what [`PROBE`] printed.
pub fn parse_probe(out: &str, now: &str) -> Option<HostFacts> {
    let mut f = HostFacts {
        checked_at: now.to_string(),
        ..Default::default()
    };
    let mut ok = false;
    for line in out.lines() {
        let Some((k, v)) = line.trim().split_once('=') else {
            continue;
        };
        match k {
            "user" => f.user = v.to_string(),
            "groups" => f.groups = v.split_whitespace().map(str::to_string).collect(),
            "os" => f.os = v.to_string(),
            "kernel" => f.kernel = v.to_string(),
            "sudo" => f.sudo_nopasswd = v == "nopasswd",
            "has" => f.has.push(v.to_string()),
            "kitty_ok" => ok = true,
            _ => {}
        }
    }
    ok.then_some(f)
}

/// Connect to `alias` and see what is there.
pub async fn probe(alias: &str) -> Result<HostFacts, String> {
    if !hosts::valid_alias(alias) {
        return Err("That is not a host name.".to_string());
    }
    let mut cmd = exe::command("ssh")?;
    cmd.args(exe::NON_INTERACTIVE).arg(alias).arg(PROBE);
    let out = exe::run(cmd, Duration::from_secs(40)).await?;
    // Exit 255 is SSH's own failure; anything else is the shell's.
    if out.code == Some(255) {
        return Err(exe::explain_failure(&out.stderr));
    }
    if let Some(facts) = parse_probe(&out.stdout, &chrono::Local::now().to_rfc3339()) {
        return Ok(facts);
    }
    // A Windows server's shell (cmd or PowerShell) cannot run the probe.
    let mut cmd = exe::command("ssh")?;
    cmd.args(exe::NON_INTERACTIVE).arg(alias).arg("cmd /c ver");
    if let Ok(ver) = exe::run(cmd, Duration::from_secs(20)).await {
        if ver.stdout.contains(WINDOWS_BANNER) {
            return Err(WINDOWS_UNSUPPORTED.to_string());
        }
    }
    Err(exe::explain_failure(&out.stderr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probe_reads_back() {
        let out = "user=adam\ngroups=adam sudo docker\nos=Ubuntu 24.04.1 LTS\n\
                   kernel=Linux 6.8.0\nhas=apt-get\nhas=docker\nhas=systemctl\nkitty_ok=1\n";
        let f = parse_probe(out, "t").unwrap();
        assert_eq!(f.user, "adam");
        assert_eq!(f.os, "Ubuntu 24.04.1 LTS");
        assert_eq!(f.has, ["apt-get", "docker", "systemctl"]);
        assert!(!f.sudo_nopasswd);
        assert_eq!(f.suggested_sudo(), hosts::SudoMode::Password);
        assert!(
            parse_probe("user=adam\n", "t").is_none(),
            "cut off before the end"
        );
    }

    #[test]
    fn a_mac_is_known_by_its_kernel() {
        let out = "user=adam\ngroups=staff admin\nos=macOS 15.1\nkernel=Darwin 24.1.0\n\
                   has=brew\nhas=launchctl\nkitty_ok=1\n";
        let f = parse_probe(out, "t").unwrap();
        assert!(f.is_macos());
        assert_eq!(f.suggested_sudo(), hosts::SudoMode::Password);
        let ubuntu = parse_probe("kernel=Linux 6.8.0\nkitty_ok=1\n", "t").unwrap();
        assert!(!ubuntu.is_macos());
    }

    #[test]
    fn known_hosts_names_a_port_off_22() {
        assert_eq!(known_name("box", 22), "box");
        assert_eq!(known_name("box", 2222), "[box]:2222");
    }

    #[test]
    fn the_install_script_quotes_its_paths() {
        let s = install_script(
            "C:\\Windows\\System32\\OpenSSH\\ssh.exe",
            "C:\\Users\\a b\\.ssh\\kitty_ed25519.pub",
            "box",
            2222,
            "adam",
        );
        assert!(s.contains("type \"C:\\Users\\a b\\.ssh\\kitty_ed25519.pub\""));
        assert!(s.contains("-p 2222"));
        assert!(s.contains("adam@box"));
        assert!(s.contains("StrictHostKeyChecking=yes"));
    }
}

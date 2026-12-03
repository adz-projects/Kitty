//! Which servers Kitty works on, and the user's own SSH config they live in.
//!
//! A host is an alias in the user's `~/.ssh/config`: that file, not Kitty,
//! says where the server is, who logs in and with which key, so a host the
//! user already reaches with `ssh prod` works in Kitty unchanged. Kitty keeps
//! only what SSH has no place for, in `remote_hosts.json` beside its config:
//! which aliases the user put in Kitty's list, how sudo works on each, and
//! what the last connection test found.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// How the login user becomes root on a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SudoMode {
    /// The user cannot use sudo: scripts run as the login user only.
    #[default]
    None,
    /// Sudo works without a password (`NOPASSWD` in sudoers).
    Nopasswd,
    /// Sudo asks for the user's password, which Kitty asks for on the card.
    Password,
}

/// What a connection test found on a host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HostFacts {
    pub user: String,
    /// The distribution's `PRETTY_NAME`, e.g. "Ubuntu 24.04.1 LTS".
    pub os: String,
    pub kernel: String,
    pub groups: Vec<String>,
    /// Tools found on the server: package managers, docker, systemctl.
    pub has: Vec<String>,
    /// Whether `sudo -n true` worked: sudo without a password.
    pub sudo_nopasswd: bool,
    /// RFC 3339.
    pub checked_at: String,
}

impl HostFacts {
    /// Whether the server is a Mac (`uname -s` is Darwin).
    pub fn is_macos(&self) -> bool {
        self.kernel.starts_with("Darwin")
    }

    /// The sudo mode these facts suggest: no password needed, a member of an
    /// admin group (who will be asked for one), or none.
    pub fn suggested_sudo(&self) -> SudoMode {
        if self.sudo_nopasswd {
            SudoMode::Nopasswd
        } else if self
            .groups
            .iter()
            .any(|g| matches!(g.as_str(), "sudo" | "wheel" | "admin"))
        {
            SudoMode::Password
        } else {
            SudoMode::None
        }
    }
}

/// One host in Kitty's list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KittyHost {
    pub alias: String,
    #[serde(default)]
    pub sudo: SudoMode,
    #[serde(default)]
    pub facts: Option<HostFacts>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    hosts: Vec<KittyHost>,
}

fn store_path() -> Result<PathBuf, String> {
    crate::config::config_dir()
        .map(|d| d.join("remote_hosts.json"))
        .map_err(|e| e.to_string())
}

fn load_store() -> Store {
    let Ok(path) = store_path() else {
        return Store::default();
    };
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_store(store: &Store) -> Result<(), String> {
    let path = store_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// Kitty's hosts, in the order they were added.
pub fn kitty_hosts() -> Vec<KittyHost> {
    load_store().hosts
}

pub fn kitty_host(alias: &str) -> Option<KittyHost> {
    kitty_hosts().into_iter().find(|h| h.alias == alias)
}

/// Add `alias` to Kitty's list (a no-op when it is there already).
pub fn add_kitty_host(alias: &str) -> Result<(), String> {
    let mut store = load_store();
    if !store.hosts.iter().any(|h| h.alias == alias) {
        store.hosts.push(KittyHost {
            alias: alias.to_string(),
            sudo: SudoMode::None,
            facts: None,
        });
    }
    save_store(&store)
}

/// Take `alias` off Kitty's list. Its SSH config entry is left alone.
pub fn remove_kitty_host(alias: &str) -> Result<(), String> {
    let mut store = load_store();
    store.hosts.retain(|h| h.alias != alias);
    save_store(&store)
}

/// Change one host in place.
pub fn update_kitty_host(alias: &str, f: impl FnOnce(&mut KittyHost)) -> Result<(), String> {
    let mut store = load_store();
    let host = store
        .hosts
        .iter_mut()
        .find(|h| h.alias == alias)
        .ok_or_else(|| format!("\u{201c}{alias}\u{201d} is not one of Kitty's hosts."))?;
    f(host);
    save_store(&store)
}

/// One concrete `Host` entry of the user's SSH config.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConfigEntry {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<String>,
    /// Kitty wrote this entry (`ADDED_BY_KITTY` above it).
    pub added_by_kitty: bool,
}

/// The comment Kitty writes above an entry it adds.
pub const ADDED_BY_KITTY: &str = "# Added by Kitty";

pub fn ssh_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".ssh"))
}

pub fn config_file() -> Option<PathBuf> {
    ssh_dir().map(|d| d.join("config"))
}

/// A config line as keyword and value: `Host prod`, `HostName=1.2.3.4`.
fn split_line(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let idx = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = line[..idx].to_ascii_lowercase();
    let value = line[idx..]
        .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
        .trim()
        .trim_matches('"')
        .to_string();
    Some((key, value))
}

/// The concrete aliases in an SSH config's text (patterns like `*` or
/// `*.example.com` are not hosts one can name), each with what its block
/// sets. `Include`d files are not followed.
pub fn parse_config(text: &str) -> Vec<ConfigEntry> {
    let mut out: Vec<ConfigEntry> = Vec::new();
    // Indexes into `out` of the aliases the current `Host` line named.
    let mut current: Vec<usize> = Vec::new();
    let mut previous_comment = false;
    for raw in text.lines() {
        let trimmed = raw.trim();
        let comment_now = trimmed == ADDED_BY_KITTY;
        let Some((key, value)) = split_line(raw) else {
            previous_comment = comment_now || (previous_comment && trimmed.is_empty());
            continue;
        };
        match key.as_str() {
            "host" => {
                current.clear();
                for alias in value.split_whitespace() {
                    if alias.contains(['*', '?', '!']) {
                        continue;
                    }
                    if out.iter().any(|e| e.alias == alias) {
                        // SSH takes the first value it sees for each option,
                        // so a second block for the same alias adds nothing
                        // this summary shows.
                        continue;
                    }
                    out.push(ConfigEntry {
                        alias: alias.to_string(),
                        hostname: None,
                        user: None,
                        port: None,
                        identity_file: None,
                        added_by_kitty: previous_comment,
                    });
                    current.push(out.len() - 1);
                }
            }
            "match" => current.clear(),
            _ => {
                for &i in &current {
                    let e = &mut out[i];
                    match key.as_str() {
                        "hostname" if e.hostname.is_none() => e.hostname = Some(value.clone()),
                        "user" if e.user.is_none() => e.user = Some(value.clone()),
                        "port" if e.port.is_none() => e.port = value.parse().ok(),
                        "identityfile" if e.identity_file.is_none() => {
                            e.identity_file = Some(value.clone())
                        }
                        _ => {}
                    }
                }
            }
        }
        previous_comment = false;
    }
    out
}

/// The entries of the user's SSH config (none when it does not exist).
pub fn config_entries() -> Vec<ConfigEntry> {
    config_file()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| parse_config(&t))
        .unwrap_or_default()
}

/// A name for a host: letters, digits, `.`, `_` and `-`, starting with a
/// letter or digit.
pub fn valid_alias(alias: &str) -> bool {
    let mut chars = alias.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
        && alias.len() <= 63
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A server address: a host name, an IPv4 or an IPv6 address (no brackets).
pub fn valid_address(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
}

/// A login name as Linux allows it.
pub fn valid_user(user: &str) -> bool {
    let mut chars = user.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && user.len() <= 32
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// The block Kitty adds to the SSH config for a new host. `BatchMode` makes
/// SSH fail rather than ask for a password or a host key that nobody could
/// type, and the key is Kitty's own.
pub fn config_block(alias: &str, host: &str, user: &str, port: u16, key_path: &str) -> String {
    let mut s = format!("{ADDED_BY_KITTY}\nHost {alias}\n  HostName {host}\n  User {user}\n");
    if port != 22 {
        s.push_str(&format!("  Port {port}\n"));
    }
    s.push_str(&format!(
        "  IdentityFile \"{key_path}\"\n  IdentitiesOnly yes\n  BatchMode yes\n  ServerAliveInterval 15\n"
    ));
    s
}

/// Append a new host to the user's SSH config, creating it if need be.
/// Refused when the alias is already there.
pub fn append_config_entry(
    alias: &str,
    host: &str,
    user: &str,
    port: u16,
    key_path: &str,
) -> Result<(), String> {
    if config_entries().iter().any(|e| e.alias == alias) {
        return Err(format!(
            "Your SSH config already has a host called \u{201c}{alias}\u{201d}."
        ));
    }
    let path = config_file().ok_or("Kitty could not find your home folder.")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    }
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut text = existing.clone();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&config_block(alias, host, user, port, key_path));
    std::fs::write(&path, text).map_err(|e| format!("Could not write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concrete_aliases_are_read_with_their_settings() {
        let text = "\
Host *
  ServerAliveInterval 30

# Added by Kitty
Host prod
  HostName 203.0.113.10
  User adam
  Port 2222
  IdentityFile \"C:/Users/me/.ssh/kitty_ed25519\"

Host web db *.lan
HostName=10.0.0.5
user deploy

Match host x
  User nobody
";
        let entries = parse_config(text);
        let aliases: Vec<&str> = entries.iter().map(|e| e.alias.as_str()).collect();
        assert_eq!(aliases, ["prod", "web", "db"]);
        let prod = &entries[0];
        assert_eq!(prod.hostname.as_deref(), Some("203.0.113.10"));
        assert_eq!(prod.user.as_deref(), Some("adam"));
        assert_eq!(prod.port, Some(2222));
        assert_eq!(
            prod.identity_file.as_deref(),
            Some("C:/Users/me/.ssh/kitty_ed25519")
        );
        assert!(prod.added_by_kitty);
        assert_eq!(entries[1].hostname.as_deref(), Some("10.0.0.5"));
        assert_eq!(entries[2].user.as_deref(), Some("deploy"));
        assert!(!entries[1].added_by_kitty);
    }

    #[test]
    fn the_block_reads_back_as_the_same_host() {
        let block = config_block("prod", "example.com", "adam", 2222, "C:/k/kitty_ed25519");
        let e = &parse_config(&block)[0];
        assert_eq!(e.alias, "prod");
        assert_eq!(e.hostname.as_deref(), Some("example.com"));
        assert_eq!(e.port, Some(2222));
        assert!(e.added_by_kitty);
        assert!(block.contains("BatchMode yes"));
        assert!(!config_block("p", "h", "u", 22, "k").contains("Port"));
    }

    #[test]
    fn names_and_addresses_are_checked() {
        assert!(valid_alias("prod-1.web"));
        assert!(!valid_alias("-prod"));
        assert!(!valid_alias("pr od"));
        assert!(!valid_alias("prod;rm"));
        assert!(valid_address("203.0.113.10"));
        assert!(valid_address("fe80::1"));
        assert!(valid_address("box.example.com"));
        assert!(!valid_address("-oProxyCommand=x"));
        assert!(!valid_address("a b"));
        assert!(valid_user("deploy_1"));
        assert!(!valid_user("1abc"));
        assert!(!valid_user("a\"b"));
    }

    #[test]
    fn sudo_is_suggested_from_what_the_test_found() {
        let mut f = HostFacts::default();
        assert_eq!(f.suggested_sudo(), SudoMode::None);
        f.groups = vec!["adam".into(), "sudo".into()];
        assert_eq!(f.suggested_sudo(), SudoMode::Password);
        f.sudo_nopasswd = true;
        assert_eq!(f.suggested_sudo(), SudoMode::Nopasswd);
    }
}

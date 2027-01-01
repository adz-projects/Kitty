//! What a provider's model may do with an app's tools: one level per
//! capability, set by the app on the provider row (`config.access`).
//!
//! The list of capabilities is open. A policy maps capability ids to levels,
//! so a new one is a new id: an app that has not heard of it does not set it,
//! and the engine then applies the rules it had before the capability existed
//! ([`AccessPolicy::level`] answers `None`). An id the engine does not know is
//! kept and ignored. A provider row with no policy at all is not limited.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Reading files outside the chat's folder and its attachments, including
/// with a read-only shell command.
pub const READ_FILES: &str = "read_files";
/// Creating or changing files outside the chat's folder.
pub const WRITE_FILES: &str = "write_files";
/// Moving or deleting files and running programs or scripts, inside the
/// chat's folder too.
pub const CHANGE_FILES: &str = "change_files";
/// Handing work to specialists.
pub const SPECIALISTS: &str = "specialists";
/// Remembering and recalling, both the tools and the automatic recall.
pub const MEMORY: &str = "memory";
/// Working in a folder other than the chat's own.
pub const WORKING_FOLDER: &str = "working_folder";

/// Everything about Google starts with this. Unlike the other capabilities,
/// one of these that a policy does not name is off ([`AccessPolicy::google`]).
pub const GOOGLE: &str = "google_";
/// Reading and changing, per Google service.
pub const GOOGLE_CAPABILITIES: [&str; 9] = [
    "google_gmail_read",
    "google_gmail_write",
    "google_drive_read",
    "google_drive_write",
    "google_calendar_read",
    "google_calendar_write",
    "google_tasks_read",
    "google_tasks_write",
    "google_contacts_read",
];
/// Followed by an account's id: whether the model may use that account at all.
pub const GOOGLE_ACCOUNT: &str = "google_account:";

/// Every other capability the engine enforces by id. MCP servers are governed
/// one by one ([`AccessPolicy::server_level`]), not here.
pub const CAPABILITIES: [&str; 6] = [
    READ_FILES,
    WRITE_FILES,
    CHANGE_FILES,
    SPECIALISTS,
    MEMORY,
    WORKING_FOLDER,
];

/// How far a capability is granted. Ordered from least to most, so the
/// stricter of two is the smaller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Off,
    /// A person agrees each time. In a run with nobody to ask, the same as off.
    Ask,
    On,
}

/// One provider's limits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessPolicy {
    /// Capability id to level.
    #[serde(default)]
    pub levels: BTreeMap<String, Level>,
    /// External MCP servers, by server id.
    #[serde(default)]
    pub servers: BTreeMap<String, Level>,
    /// An external MCP server not named in `servers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub servers_default: Option<Level>,
    /// Whose saved "always allow" answers count here: an opaque id the app
    /// chooses, the same for every row that shares one set of answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

fn stricter(a: Option<Level>, b: Option<Level>) -> Option<Level> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

impl AccessPolicy {
    /// Everything at `level`, any MCP server included. Not Google accounts:
    /// each has to be named.
    pub fn uniform(level: Level) -> Self {
        Self {
            levels: CAPABILITIES
                .iter()
                .chain(&GOOGLE_CAPABILITIES)
                .map(|c| (c.to_string(), level))
                .collect(),
            servers: BTreeMap::new(),
            servers_default: Some(level),
            scope: None,
        }
    }

    /// A policy as an app sent it. One that cannot be read grants nothing:
    /// a limit the engine does not understand must not become no limit.
    pub fn from_value(value: &serde_json::Value) -> Option<Self> {
        if value.is_null() {
            return None;
        }
        Some(serde_json::from_value(value.clone()).unwrap_or_else(|_| Self::uniform(Level::Off)))
    }

    /// The level of `capability`, or `None` when the policy does not say.
    pub fn level(&self, capability: &str) -> Option<Level> {
        self.levels.get(capability).copied()
    }

    /// The level of a Google capability, or of an account
    /// (`google_account:<id>`). Off when the policy does not say.
    pub fn google(&self, id: &str) -> Level {
        self.level(id).unwrap_or(Level::Off)
    }

    /// The levels set for Google accounts, which full access does not widen.
    pub fn google_accounts(&self) -> BTreeMap<String, Level> {
        self.levels
            .iter()
            .filter(|(k, _)| k.starts_with(GOOGLE_ACCOUNT))
            .map(|(k, l)| (k.clone(), *l))
            .collect()
    }

    /// Whether what `other` lets a model read at Google may be shown to one
    /// under this policy: every account and service `other` reads is readable
    /// here too. At Ask counts as readable. Never when `other` reads nothing:
    /// what was read before it was switched off is then not known.
    pub fn reads_as_much_google_as(&self, other: &Self) -> bool {
        other.reads_google()
            && other
            .levels
            .keys()
            .filter(|id| id.starts_with(GOOGLE) && !id.ends_with("_write"))
            .all(|id| other.google(id) == Level::Off || self.google(id) != Level::Off)
    }

    /// Whether any service of any Google account may be read.
    fn reads_google(&self) -> bool {
        let any = |found: &dyn Fn(&str) -> bool| {
            self.levels
                .iter()
                .any(|(id, l)| *l != Level::Off && found(id))
        };
        any(&|id| id.starts_with(GOOGLE_ACCOUNT))
            && any(&|id| id.starts_with(GOOGLE) && id.ends_with("_read"))
    }

    /// Without anything of Google, which is then off.
    pub fn without_google(mut self) -> Self {
        self.levels.retain(|id, _| !id.starts_with(GOOGLE));
        self
    }

    /// The level of an external MCP server, or `None` when the policy does
    /// not say.
    pub fn server_level(&self, server_id: &str) -> Option<Level> {
        self.servers
            .get(server_id)
            .copied()
            .or(self.servers_default)
    }

    /// Whether an on/off capability is switched off. "Ask" has no meaning for
    /// one, and counts as off.
    pub fn is_off(&self, capability: &str) -> bool {
        self.level(capability).is_some_and(|l| l != Level::On)
    }

    /// What both policies allow. The scope is `self`'s.
    pub fn stricter(&self, other: &Self) -> Self {
        // A capability one side does not name is limited by the other alone,
        // except Google's: not naming one means off.
        let mut levels = BTreeMap::new();
        for id in self.levels.keys().chain(other.levels.keys()) {
            let level = if id.starts_with(GOOGLE) {
                Some(self.google(id).min(other.google(id)))
            } else {
                stricter(self.level(id), other.level(id))
            };
            if let Some(l) = level {
                levels.insert(id.clone(), l);
            }
        }
        // A server named by one side only is under the other side's default.
        let mut servers = BTreeMap::new();
        for id in self.servers.keys().chain(other.servers.keys()) {
            if let Some(l) = stricter(self.server_level(id), other.server_level(id)) {
                servers.insert(id.clone(), l);
            }
        }
        Self {
            levels,
            servers,
            servers_default: stricter(self.servers_default, other.servers_default),
            scope: self.scope.clone().or_else(|| other.scope.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_capability_the_policy_does_not_name_is_not_governed() {
        let p = AccessPolicy::from_value(&json!({"levels": {"read_files": "ask"}})).unwrap();
        assert_eq!(p.level(READ_FILES), Some(Level::Ask));
        assert_eq!(p.level(WRITE_FILES), None);
        assert!(!p.is_off(MEMORY));
    }

    #[test]
    fn a_capability_the_engine_does_not_know_is_kept() {
        let v = json!({"levels": {"teleport": "off"}, "servers": {}});
        let p = AccessPolicy::from_value(&v).unwrap();
        assert_eq!(p.level("teleport"), Some(Level::Off));
        assert_eq!(serde_json::to_value(&p).unwrap(), v);
    }

    #[test]
    fn a_policy_that_cannot_be_read_grants_nothing() {
        let p = AccessPolicy::from_value(&json!({"levels": {"read_files": "sometimes"}})).unwrap();
        for c in CAPABILITIES {
            assert_eq!(p.level(c), Some(Level::Off), "{c}");
        }
        assert_eq!(p.server_level("any"), Some(Level::Off));
        assert!(AccessPolicy::from_value(&json!(null)).is_none());
    }

    #[test]
    fn two_policies_allow_only_what_both_do() {
        let a = AccessPolicy::from_value(&json!({
            "levels": {"read_files": "on", "write_files": "ask"},
            "servers": {"s1": "on"}, "servers_default": "on", "scope": "a",
        }))
        .unwrap();
        let b = AccessPolicy::from_value(&json!({
            "levels": {"read_files": "ask", "memory": "off"},
            "servers": {"s2": "ask"}, "servers_default": "off", "scope": "b",
        }))
        .unwrap();
        let m = a.stricter(&b);
        assert_eq!(m.level(READ_FILES), Some(Level::Ask));
        assert_eq!(m.level(WRITE_FILES), Some(Level::Ask));
        assert_eq!(m.level(MEMORY), Some(Level::Off));
        // `s1` is on for a, but b allows only the servers it names.
        assert_eq!(m.server_level("s1"), Some(Level::Off));
        assert_eq!(m.server_level("s2"), Some(Level::Ask));
        assert_eq!(m.server_level("s3"), Some(Level::Off));
        assert_eq!(m.scope.as_deref(), Some("a"));
    }

    #[test]
    fn full_access_changes_nothing_it_is_merged_with() {
        let a = AccessPolicy::from_value(&json!({
            "levels": {"read_files": "ask", "memory": "off"},
            "servers": {"s": "ask"}, "servers_default": "off",
        }))
        .unwrap();
        let m = AccessPolicy::uniform(Level::On).stricter(&a);
        assert_eq!(m.level(READ_FILES), Some(Level::Ask));
        assert!(m.is_off(MEMORY));
        assert_eq!(m.server_level("s"), Some(Level::Ask));
        assert_eq!(m.server_level("t"), Some(Level::Off));
    }

    #[test]
    fn what_was_read_goes_only_where_it_could_be_read() {
        let with = |pairs: &[(&str, Level)]| AccessPolicy {
            levels: pairs.iter().map(|(k, l)| (k.to_string(), *l)).collect(),
            ..Default::default()
        };
        let on = with(&[
            ("google_gmail_read", Level::On),
            ("google_account:1", Level::On),
        ]);
        let asks = with(&[
            ("google_gmail_read", Level::Ask),
            ("google_account:1", Level::On),
        ]);
        let writes = with(&[
            ("google_gmail_read", Level::On),
            ("google_gmail_write", Level::On),
            ("google_account:1", Level::On),
        ]);
        let no_account = with(&[("google_gmail_read", Level::On)]);
        assert!(asks.reads_as_much_google_as(&on));
        // What it may change there shows nothing more.
        assert!(on.reads_as_much_google_as(&writes));
        assert!(!no_account.reads_as_much_google_as(&on));
        assert!(!AccessPolicy::default().reads_as_much_google_as(&on));
        // One that reads nothing now may have read anything before.
        for now_off in [
            AccessPolicy::default(),
            on.clone().without_google(),
            AccessPolicy::uniform(Level::Off),
        ] {
            assert!(!on.reads_as_much_google_as(&now_off));
        }
    }

    #[test]
    fn google_is_off_unless_both_sides_name_it() {
        let with = |pairs: &[(&str, Level)]| AccessPolicy {
            levels: pairs.iter().map(|(k, l)| (k.to_string(), *l)).collect(),
            ..Default::default()
        };
        let a = with(&[("google_gmail_read", Level::On), ("google_account:1", Level::On)]);
        let b = with(&[("google_gmail_read", Level::Ask), (READ_FILES, Level::On)]);
        assert_eq!(a.google("google_drive_read"), Level::Off);
        for both in [a.stricter(&b), b.stricter(&a)] {
            assert_eq!(both.google("google_gmail_read"), Level::Ask);
            assert_eq!(both.google("google_account:1"), Level::Off);
            // Not Google's: one side's silence is no limit.
            assert_eq!(both.level(READ_FILES), Some(Level::On));
        }
        assert_eq!(
            a.clone().without_google().google("google_gmail_read"),
            Level::Off
        );
        let all = AccessPolicy::uniform(Level::On);
        assert_eq!(all.google("google_tasks_write"), Level::On);
        assert_eq!(all.google("google_account:1"), Level::Off);
    }
}

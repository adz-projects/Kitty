//! What a provider's models may do with Kitty's tools: on, ask or off, one
//! level per capability and one per MCP server the user added.
//!
//! The levels live on the provider ([`ProviderProfile::access`]) and travel
//! to the engine in each of its cards' rows (`config.access`), where they are
//! enforced (`BigTinyV2/daemon/src/agent/access.rs`). A setup may be stricter
//! than its provider, never looser ([`super::Setup::access`]).
//!
//! **To add a capability**: give it an id in `bigtiny2_protocol::access`,
//! teach the engine what needs it, and add a row to [`CAPABILITIES`] here.
//! The provider form, the setup form and the suggested levels all come from
//! that table. A provider saved before the row existed gets its suggested
//! level the next time Kitty starts ([`complete`]).

use bigtiny2_protocol::access::{
    AccessPolicy, Level, CHANGE_FILES, GOOGLE, GOOGLE_ACCOUNT, MEMORY, READ_FILES, SPECIALISTS,
    WORKING_FOLDER, WRITE_FILES,
};
use serde::Serialize;

use super::{NetworkTier, ProviderProfile};
use crate::config::{Config, ShellReadScope};

/// A section of the permissions list.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Group {
    pub id: &'static str,
    pub title: &'static str,
    pub help: &'static str,
}

const FILES: &str = "files";
const HELPERS: &str = "helpers";
/// Shown only while Google is on (Settings → Google).
pub const GOOGLE_GROUP: &str = "google";

/// The sections, in the order they are shown.
pub const GROUPS: &[Group] = &[
    Group {
        id: FILES,
        title: "Files and commands",
        help: "What its models may do on this device. Searching the web, charts and the built-in \
               Python sandbox are always allowed.",
    },
    Group {
        id: HELPERS,
        title: "Specialists and memory",
        help: "What Kitty shares with its models beyond the chat itself.",
    },
    Group {
        id: GOOGLE_GROUP,
        title: "Google",
        help: "What its models may see and change in the Google accounts you switch on for it \
               below. What they find goes to this provider, as everything in a chat does. \
               Whatever reaches other people, and all deleting, asks you each time.",
    },
];

/// One row of the permissions list.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Capability {
    pub id: &'static str,
    /// The [`Group`] it is listed in.
    pub group: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    /// Whether "ask" is a choice, or it is only on or off.
    pub can_ask: bool,
    /// The level a provider starts with, by trust.
    pub trusted: Level,
    pub untrusted: Level,
    /// Not listed on Android, where nothing uses it.
    #[serde(skip)]
    pub desktop_only: bool,
}

/// Reading or changing one Google service.
const fn google(
    id: &'static str,
    trusted: Level,
    label: &'static str,
    help: &'static str,
) -> Capability {
    Capability {
        id,
        group: GOOGLE_GROUP,
        label,
        help,
        can_ask: true,
        trusted,
        untrusted: Level::Off,
        desktop_only: false,
    }
}

pub const CAPABILITIES: &[Capability] = &[
    Capability {
        id: WORKING_FOLDER,
        group: FILES,
        label: "Work in other folders",
        help: "Lets you point a chat at a folder of yours, or drop one in. Off, a chat keeps to \
               its own private folder.",
        can_ask: false,
        trusted: Level::On,
        untrusted: Level::Off,
        desktop_only: false,
    },
    Capability {
        id: READ_FILES,
        group: FILES,
        label: "Read files",
        help: "Files outside the chat's folder, with the file tools or a read-only shell command. \
               The chat's folder and anything you attach can always be read.",
        can_ask: true,
        trusted: Level::Ask,
        untrusted: Level::Ask,
        desktop_only: false,
    },
    Capability {
        id: WRITE_FILES,
        group: FILES,
        label: "Write files",
        help: "Creating or changing files outside the chat's folder. Inside it, the model can \
               always write.",
        can_ask: true,
        trusted: Level::Ask,
        untrusted: Level::Off,
        desktop_only: false,
    },
    Capability {
        id: CHANGE_FILES,
        group: FILES,
        label: "Move / delete / execute",
        help: "Moving or deleting files, and running programs or scripts, in the chat's folder \
               too. A script can reach any file you can, whatever the two rows above say. The \
               built-in Python sandbox cannot, and is always allowed.",
        can_ask: true,
        trusted: Level::Ask,
        untrusted: Level::Off,
        desktop_only: true,
    },
    Capability {
        id: SPECIALISTS,
        group: HELPERS,
        label: "Specialists",
        help: "Handing part of the work to other models. A specialist can do only what both this \
               provider and its own allow, and cannot stop to ask.",
        can_ask: true,
        trusted: Level::On,
        untrusted: Level::Off,
        desktop_only: true,
    },
    Capability {
        id: MEMORY,
        group: HELPERS,
        label: "Memory",
        help: "What Kitty has learned about you and your work. Off, nothing remembered is sent \
               to this provider, and nothing is learned from its chats.",
        can_ask: false,
        trusted: Level::On,
        untrusted: Level::Off,
        desktop_only: false,
    },
    google(
        "google_gmail_read",
        Level::On,
        "Read email",
        "Searching and reading your Gmail.",
    ),
    google(
        "google_gmail_write",
        Level::Ask,
        "Write email",
        "Drafts, labels and archiving, and email to yourself. Any other sending asks each time.",
    ),
    google(
        "google_drive_read",
        Level::On,
        "Read Drive files",
        "Searching and reading what is in your Google Drive.",
    ),
    google(
        "google_drive_write",
        Level::Ask,
        "Save to Drive",
        "New and changed files that only you can see. Sharing asks each time.",
    ),
    google(
        "google_calendar_read",
        Level::On,
        "Read your calendar",
        "Your main calendar's events, with their guests and notes.",
    ),
    google(
        "google_calendar_write",
        Level::Ask,
        "Change your calendar",
        "Events of your own. Inviting others and answering invitations ask each time.",
    ),
    google(
        "google_tasks_read",
        Level::On,
        "Read your tasks",
        "Google Tasks.",
    ),
    google(
        "google_tasks_write",
        Level::Ask,
        "Change your tasks",
        "Adding, changing and checking off tasks.",
    ),
    google(
        "google_contacts_read",
        Level::On,
        "Look up contacts",
        "Names and email addresses, only when a model asks for contacts by name.",
    ),
];

/// The levels a provider starts with. Trust suggests them; the user decides.
pub fn suggested(trusted: bool) -> AccessPolicy {
    AccessPolicy {
        levels: CAPABILITIES
            .iter()
            .map(|c| {
                (
                    c.id.to_string(),
                    if trusted { c.trusted } else { c.untrusted },
                )
            })
            .collect(),
        servers_default: Some(if trusted { Level::On } else { Level::Off }),
        ..Default::default()
    }
}

/// Whether the suggested levels are the trusted ones.
pub fn is_trusted(p: &ProviderProfile) -> bool {
    p.is_trusted || p.network_tier() == NetworkTier::Local
}

/// The levels that leave a provider saved before there were any working as it
/// did: Kitty asked about paths outside a chat's folders and allowed the rest.
fn as_before(shell_reads: ShellReadScope) -> AccessPolicy {
    let mut policy = AccessPolicy::uniform(Level::On);
    // Google came later: trust suggests its levels ([`fill`]).
    policy.levels.retain(|id, _| !id.starts_with(GOOGLE));
    let mut set = |id: &str, level| policy.levels.insert(id.to_string(), level);
    set(WRITE_FILES, Level::Ask);
    if shell_reads != ShellReadScope::Anywhere {
        set(READ_FILES, Level::Ask);
    }
    policy
}

/// Fill in what a stored provider lacks: every level for one saved before
/// permissions existed, else the suggested level of each capability added
/// since. Pure; idempotent.
pub fn complete(cfg: &mut Config) {
    let shell_reads = cfg.shell_read_scope;
    for p in cfg.providers.iter_mut() {
        let trusted = is_trusted(p);
        let access = p.access.get_or_insert_with(|| as_before(shell_reads));
        fill(access, trusted);
    }
}

fn fill(access: &mut AccessPolicy, trusted: bool) {
    let start = suggested(trusted);
    for (id, level) in start.levels {
        access.levels.entry(id).or_insert(level);
    }
    access.servers_default = access.servers_default.or(start.servers_default);
}

/// A provider's levels as they are saved: the form's, else the ones it had,
/// else the suggested ones. Never with a scope, which is the card's.
pub fn on_save(profile: &mut ProviderProfile, old: Option<&ProviderProfile>) {
    let trusted = is_trusted(profile);
    let mut access = profile
        .access
        .take()
        .or_else(|| old.and_then(|o| o.access.clone()))
        .unwrap_or_else(|| suggested(trusted));
    access.scope = None;
    fill(&mut access, trusted);
    profile.access = Some(access);
}

/// Keep only what makes a setup stricter than its provider: a level at or
/// above the provider's says nothing.
pub fn only_stricter(own: AccessPolicy, provider: Option<&AccessPolicy>) -> Option<AccessPolicy> {
    let provider = provider.cloned().unwrap_or_default();
    let below =
        |level: Level, limit: Option<Level>| limit.map_or(level != Level::On, |l| level < l);
    let kept = AccessPolicy {
        levels: own
            .levels
            .into_iter()
            // A Google level the provider does not name is off there, and
            // nothing is below that.
            .filter(|(id, l)| match id.starts_with(GOOGLE) {
                true => *l < provider.google(id),
                false => below(*l, provider.level(id)),
            })
            .collect(),
        servers: own
            .servers
            .into_iter()
            .filter(|(id, l)| below(*l, provider.server_level(id)))
            .collect(),
        ..Default::default()
    };
    (kept != AccessPolicy::default()).then_some(kept)
}

/// The levels a card runs under: its provider's, made stricter by its setup.
/// The saved "always allow" answers are the provider's.
pub fn for_card(provider: &ProviderProfile, setup: Option<&AccessPolicy>) -> Option<AccessPolicy> {
    let mut access = match (&provider.access, setup) {
        (Some(p), Some(s)) => {
            // A setup says only where it is stricter, and a Google capability
            // that is not named counts as off.
            let mut s = s.clone();
            for (id, level) in p.levels.iter().filter(|(id, _)| id.starts_with(GOOGLE)) {
                s.levels.entry(id.clone()).or_insert(*level);
            }
            p.stricter(&s)
        }
        (Some(p), None) => p.clone(),
        (None, _) => return setup.cloned(),
    };
    access.scope = Some(provider.id.clone());
    Some(access)
}

/// Set one MCP server's level on the providers named.
pub fn set_server(
    cfg: &mut Config,
    server_id: &str,
    levels: &std::collections::BTreeMap<String, Level>,
) {
    for p in cfg.providers.iter_mut() {
        if let Some(level) = levels.get(&p.id) {
            let trusted = is_trusted(p);
            p.access
                .get_or_insert_with(|| suggested(trusted))
                .servers
                .insert(server_id.to_string(), *level);
        }
    }
}

/// Forget a server that is gone, so its id does not linger in the settings.
pub fn forget_server(cfg: &mut Config, server_id: &str) {
    let providers = cfg.providers.iter_mut().filter_map(|p| p.access.as_mut());
    let setups = cfg.setups.iter_mut().filter_map(|s| s.access.as_mut());
    for access in providers.chain(setups) {
        access.servers.remove(server_id);
    }
}

/// Say which providers may use a Google account. One not named keeps what it
/// had, which for a new account is off.
pub fn set_google_account(
    cfg: &mut Config,
    account: &str,
    levels: &std::collections::BTreeMap<String, Level>,
) {
    for p in cfg.providers.iter_mut() {
        if let Some(level) = levels.get(&p.id) {
            let trusted = is_trusted(p);
            p.access
                .get_or_insert_with(|| suggested(trusted))
                .levels
                .insert(format!("{GOOGLE_ACCOUNT}{account}"), *level);
        }
    }
}

/// Forget a disconnected account's switches.
pub fn forget_google_account(cfg: &mut Config, account: &str) {
    let key = format!("{GOOGLE_ACCOUNT}{account}");
    let providers = cfg.providers.iter_mut().filter_map(|p| p.access.as_mut());
    let setups = cfg.setups.iter_mut().filter_map(|s| s.access.as_mut());
    for access in providers.chain(setups) {
        access.levels.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, base_url: &str, trusted: bool) -> ProviderProfile {
        ProviderProfile {
            id: id.into(),
            base_url: base_url.into(),
            is_trusted: trusted,
            ..Default::default()
        }
    }

    /// The table and the engine name the same capabilities.
    #[test]
    fn every_capability_the_engine_enforces_is_listed() {
        let mut listed: Vec<&str> = CAPABILITIES.iter().map(|c| c.id).collect();
        let mut enforced = bigtiny2_protocol::access::CAPABILITIES.to_vec();
        enforced.extend(bigtiny2_protocol::access::GOOGLE_CAPABILITIES);
        listed.sort_unstable();
        enforced.sort_unstable();
        assert_eq!(listed, enforced);
        for c in CAPABILITIES {
            assert!(GROUPS.iter().any(|g| g.id == c.group), "{}", c.id);
        }
        for c in CAPABILITIES.iter().filter(|c| !c.can_ask) {
            assert!(
                c.trusted != Level::Ask && c.untrusted != Level::Ask,
                "{}",
                c.id
            );
        }
    }

    #[test]
    fn trust_suggests_the_levels_and_an_untrusted_provider_only_asks_to_read() {
        let p = suggested(false);
        assert_eq!(p.level(READ_FILES), Some(Level::Ask));
        for id in [
            WRITE_FILES,
            CHANGE_FILES,
            SPECIALISTS,
            MEMORY,
            WORKING_FOLDER,
        ] {
            assert_eq!(p.level(id), Some(Level::Off), "{id}");
        }
        assert_eq!(p.server_level("any"), Some(Level::Off));
        let p = suggested(true);
        for id in [READ_FILES, WRITE_FILES, CHANGE_FILES] {
            assert_eq!(p.level(id), Some(Level::Ask), "{id}");
        }
        for id in [SPECIALISTS, MEMORY, WORKING_FOLDER] {
            assert_eq!(p.level(id), Some(Level::On), "{id}");
        }
    }

    /// A provider from before keeps working as it did, whatever its trust; one
    /// that lacks a newer capability gets that one's suggestion.
    #[test]
    fn stored_providers_are_completed_once() {
        let mut cfg = Config {
            providers: vec![provider("old", "https://api.example.com", false)],
            ..Default::default()
        };
        let mut partial = provider("partial", "https://api.example.com", true);
        let mut access = suggested(true);
        access.levels.remove(MEMORY);
        access.levels.insert(READ_FILES.into(), Level::Off);
        partial.access = Some(access);
        cfg.providers.push(partial);
        complete(&mut cfg);
        let old = cfg.providers[0].access.clone().unwrap();
        assert_eq!(old.level(READ_FILES), Some(Level::Ask));
        assert_eq!(old.level(WRITE_FILES), Some(Level::Ask));
        assert_eq!(old.level(CHANGE_FILES), Some(Level::On));
        assert_eq!(old.level(MEMORY), Some(Level::On));
        assert_eq!(old.server_level("x"), Some(Level::On));
        let partial = cfg.providers[1].access.clone().unwrap();
        assert_eq!(partial.level(MEMORY), Some(Level::On));
        assert_eq!(partial.level(READ_FILES), Some(Level::Off));

        let before = cfg.providers.clone();
        cfg.shell_read_scope = ShellReadScope::Anywhere;
        complete(&mut cfg);
        assert_eq!(cfg.providers[0].access, before[0].access);

        cfg.providers[0].access = None;
        complete(&mut cfg);
        let old = cfg.providers[0].access.as_ref().unwrap();
        assert_eq!(old.level(READ_FILES), Some(Level::On));
    }

    #[test]
    fn a_saved_provider_gets_levels_from_the_form_then_its_past_then_trust() {
        let mut p = provider("p", "https://api.example.com", false);
        on_save(&mut p, None);
        assert_eq!(p.access, Some(suggested(false)));
        let mut p = provider("p", "http://localhost:11434", false);
        on_save(&mut p, None);
        assert_eq!(p.access, Some(suggested(true)), "loopback is trusted");

        let mut old = p.clone();
        old.access
            .as_mut()
            .unwrap()
            .servers
            .insert("s".into(), Level::Ask);
        let mut p = provider("p", "https://api.example.com", false);
        on_save(&mut p, Some(&old));
        assert_eq!(p.access, old.access);

        let mut form = suggested(false);
        form.scope = Some("someone else".into());
        p.access = Some(form);
        on_save(&mut p, Some(&old));
        assert_eq!(p.access, Some(suggested(false)));
    }

    #[test]
    fn a_setup_can_only_be_stricter() {
        let mut p = provider("p", "https://api.example.com", true);
        p.access = Some(suggested(true));
        let mut own = AccessPolicy::default();
        own.levels.insert(READ_FILES.into(), Level::On);
        own.levels.insert(MEMORY.into(), Level::Off);
        own.servers.insert("s".into(), Level::Ask);
        let kept = only_stricter(own, p.access.as_ref()).unwrap();
        assert_eq!(kept.levels.keys().collect::<Vec<_>>(), [MEMORY]);
        let card = for_card(&p, Some(&kept)).unwrap();
        assert_eq!(card.level(MEMORY), Some(Level::Off));
        assert_eq!(card.level(READ_FILES), Some(Level::Ask));
        assert_eq!(card.server_level("s"), Some(Level::Ask));
        assert_eq!(card.server_level("t"), Some(Level::On));
        assert_eq!(card.scope.as_deref(), Some("p"));

        let mut same = AccessPolicy::default();
        same.levels.insert(READ_FILES.into(), Level::Ask);
        assert_eq!(only_stricter(same, p.access.as_ref()), None);
    }

    #[test]
    fn a_server_is_set_for_the_providers_named_and_forgotten_everywhere() {
        let mut cfg = Config {
            providers: vec![
                provider("a", "https://api.example.com", true),
                provider("b", "https://api.example.com", false),
            ],
            ..Default::default()
        };
        complete(&mut cfg);
        set_server(&mut cfg, "s", &[("a".to_string(), Level::Off)].into());
        assert_eq!(
            cfg.providers[0].access.as_ref().unwrap().server_level("s"),
            Some(Level::Off)
        );
        assert!(cfg.providers[1].access.as_ref().unwrap().servers.is_empty());
        forget_server(&mut cfg, "s");
        assert!(cfg.providers[0].access.as_ref().unwrap().servers.is_empty());
    }

    #[test]
    fn google_follows_trust_and_an_account_stays_off_until_switched_on() {
        const MAIL: &str = "google_gmail_read";
        const WRITE: &str = "google_gmail_write";
        let account = format!("{GOOGLE_ACCOUNT}a1");
        let mut cfg = Config {
            providers: vec![
                provider("new", "https://api.example.com", true),
                provider("old", "https://api.example.com", false),
            ],
            ..Default::default()
        };
        // Both from before permissions; only trust gives Google.
        complete(&mut cfg);
        let level =
            |cfg: &Config, i: usize, id: &str| cfg.providers[i].access.as_ref().unwrap().google(id);
        assert_eq!(level(&cfg, 0, MAIL), Level::On);
        assert_eq!(level(&cfg, 1, MAIL), Level::Off);
        // Changing anything asks, even for a trusted one.
        assert_eq!(level(&cfg, 0, WRITE), Level::Ask);
        assert_eq!(level(&cfg, 1, WRITE), Level::Off);
        assert_eq!(level(&cfg, 0, &account), Level::Off);

        set_google_account(&mut cfg, "a1", &[("new".to_string(), Level::On)].into());
        assert_eq!(level(&cfg, 0, &account), Level::On);
        assert_eq!(level(&cfg, 1, &account), Level::Off);

        // A setup that says nothing of Google follows its provider; one that
        // does is held back.
        let p = cfg.providers[0].clone();
        let mut own = AccessPolicy::default();
        own.levels.insert(MEMORY.into(), Level::Off);
        let card = for_card(&p, Some(&own)).unwrap();
        assert_eq!(card.google(MAIL), Level::On);
        assert_eq!(card.google(&account), Level::On);
        own.levels.insert(MAIL.into(), Level::Ask);
        own.levels.insert(account.clone(), Level::Off);
        let kept = only_stricter(own, p.access.as_ref()).unwrap();
        let card = for_card(&p, Some(&kept)).unwrap();
        assert_eq!(card.google(MAIL), Level::Ask);
        assert_eq!(card.google(&account), Level::Off);
        // Off is not stricter than what the provider does not name.
        let other = AccessPolicy {
            levels: [(format!("{GOOGLE_ACCOUNT}a2"), Level::Off)].into(),
            ..Default::default()
        };
        assert_eq!(only_stricter(other, p.access.as_ref()), None);

        forget_google_account(&mut cfg, "a1");
        assert_eq!(level(&cfg, 0, &account), Level::Off);
    }
}

//! What a provider's model may do with an app's tools.
//!
//! An app may put an [`AccessPolicy`] on a provider row (`config.access`):
//! one level (on, ask, off) per capability, and one per external MCP server.
//! A row without one is not limited, and every rule here stands aside: the
//! engine then behaves exactly as it did before policies existed. The same
//! holds for a capability a policy does not name.
//!
//! A session's policy ([`for_session`]) is its provider's, or everything when
//! the user gave this one chat full access (`access_full`), and never more
//! than the session that started it had (`access_ceiling`, which the
//! orchestrator writes on a specialist's session). A chat can also be kept to
//! some of the Google accounts its provider may use (`google_only`).
//!
//! Where it is applied:
//! - [`apply_to_session`], as a turn starts: memory, specialists and another
//!   working folder are taken out of the session's metadata for that turn, so
//!   everything that reads it agrees;
//! - [`withheld`], for the tool list the model is offered;
//! - [`judge`], for every call. This is the boundary; the list is a hint.
//!
//! Google's tools (`crate::google`) are the exception to "a row without one is
//! not limited": without a policy that names both the account and the service,
//! they are off. They have their own judge (`google::tools::plan`), since one
//! search can cover several accounts and services at different levels.
//!
//! **To add a capability**: add its id to `bigtiny2_protocol::access`, the
//! calls that need it to [`needs`] (or its session-wide effect to
//! [`apply_to_session`]), and its words to [`describe`]. An app shows it by
//! adding a row to its own list.

use bigtiny2_protocol::access::{
    AccessPolicy, Level, CHANGE_FILES, GOOGLE_ACCOUNT, MEMORY, READ_FILES, SPECIALISTS,
    WORKING_FOLDER, WRITE_FILES,
};
use serde_json::{json, Value};
use shell_policy::{Concern, Effect, Judgement};

/// Session metadata: the user gave this chat everything.
pub const META_FULL: &str = "access_full";
/// Session metadata: the most this session may do, whatever its provider
/// allows.
pub const META_CEILING: &str = "access_ceiling";
/// Session metadata: the ids of the only Google accounts this chat may use.
/// It narrows what the provider allows and never adds to it.
pub const META_GOOGLE_ACCOUNTS: &str = "google_only";

/// The policy a session runs under, or `None` when nothing limits it.
pub fn for_session(metadata: &Value, provider: Option<AccessPolicy>) -> Option<AccessPolicy> {
    let full = metadata.get(META_FULL).and_then(Value::as_bool) == Some(true);
    let own = match (full, provider) {
        // The scope stays the provider's: an answer saved while a chat had
        // full access is still that provider's.
        // And a Google account switched off for it stays off.
        (true, p) => {
            let p = p.unwrap_or_default();
            let mut all = AccessPolicy::uniform(Level::On);
            all.levels.extend(p.google_accounts());
            all.scope = p.scope;
            Some(all)
        }
        (false, p) => p,
    };
    let ceiling = metadata
        .get(META_CEILING)
        .and_then(AccessPolicy::from_value);
    let mut policy = match (own, ceiling) {
        (Some(own), Some(ceiling)) => Some(own.stricter(&ceiling)),
        // The ceiling says how much at most. What its own provider does not
        // give, Google, it does not get from there.
        (None, Some(ceiling)) => Some(ceiling.without_google()),
        (own, None) => own,
    };
    if let Some(policy) = &mut policy {
        keep_to_accounts(metadata, policy);
    }
    policy
}

fn keep_to_accounts(metadata: &Value, policy: &mut AccessPolicy) {
    let Some(only) = metadata.get(META_GOOGLE_ACCOUNTS).filter(|v| !v.is_null()) else {
        return;
    };
    // A list that cannot be read allows none.
    let kept = |id: &str| {
        only.as_array()
            .is_some_and(|ids| ids.iter().any(|i| i.as_str() == Some(id)))
    };
    for (key, level) in policy.levels.iter_mut() {
        if key.strip_prefix(GOOGLE_ACCOUNT).is_some_and(|id| !kept(id)) {
            *level = Level::Off;
        }
    }
}

/// Take what the policy switches off for a whole session out of this turn's
/// copy of its metadata. The stored metadata is left alone, so a later turn on
/// a provider that allows more has it back.
pub fn apply_to_session(policy: &AccessPolicy, metadata: &mut Value) {
    if policy.is_off(MEMORY) {
        metadata["memory_off"] = json!(true);
    }
    if policy.level(SPECIALISTS) == Some(Level::Off) {
        metadata["specialists_disabled"] = json!(true);
    }
    if policy.is_off(WORKING_FOLDER) {
        if let Some(own) = metadata.get("chat_dir").filter(|d| d.is_string()).cloned() {
            metadata["cwd"] = own;
        }
        metadata["working_dirs"] = json!([]);
    }
}

/// Who serves a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// The engine itself, or one of the app's bundled tool servers.
    Bundled,
    /// A server the user added.
    External { server_id: String, name: String },
}

/// The memory engines' tools.
fn is_memory_tool(name: &str) -> bool {
    crate::mcp::builtin::PATHWAY_TOOLS.contains(&name) || name.starts_with("memorabilia_")
}

/// Whether to leave a tool out of the list a model is offered.
pub fn withheld(policy: &AccessPolicy, tool: &str, origin: &Origin) -> bool {
    match origin {
        Origin::External { server_id, .. } => policy.server_level(server_id) == Some(Level::Off),
        Origin::Bundled => is_memory_tool(tool) && policy.is_off(MEMORY),
    }
}

/// One tool call, as dispatch knows it.
pub struct Call<'a> {
    pub tool: &'a str,
    pub origin: &'a Origin,
    /// A path argument lies outside the session's folders.
    pub outside: bool,
    /// The outside path, or a folder holding it, is a protected one.
    pub protected: bool,
    /// The tool writes to the path it names.
    pub writes: bool,
    /// The shell's judgement, and what the command can do.
    pub shell: Option<(&'a Judgement, Effect)>,
    /// The shell command is several commands in one.
    pub compound: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The policy says nothing about this call: the rules that applied before
    /// there was one apply.
    NotGoverned,
    /// Allowed, outside the session's folders too.
    Allowed,
    /// A person agrees first.
    Ask {
        /// The capability, or `server:<id>`.
        capability: String,
        reason: String,
        /// The answer covers this call only: it reaches somewhere a saved
        /// answer could not describe.
        once: bool,
    },
    Refused {
        message: String,
    },
}

/// A capability in words: what it does (for "asks before …"), and what the
/// user calls it in settings.
fn describe(capability: &str) -> (&'static str, &'static str) {
    match capability {
        READ_FILES => ("reading files outside this chat's folder", "Read files"),
        WRITE_FILES => ("writing files outside this chat's folder", "Write files"),
        CHANGE_FILES => (
            "moving or deleting files, or running a program",
            "Move / delete / execute",
        ),
        SPECIALISTS => ("using specialists", "Specialists"),
        MEMORY => ("using memory", "Memory"),
        _ => ("this", "This"),
    }
}

/// What a refused model can do instead.
fn instead(capability: &str) -> &'static str {
    match capability {
        READ_FILES => "Work with this chat's folder and its attached files, or ask the user to attach what you need.",
        WRITE_FILES => "Save into this chat's folder instead.",
        CHANGE_FILES => "Do it with the file tools or Python (`execute_math_python`), or tell the user what to run.",
        SPECIALISTS => "Do the work directly.",
        _ => "Carry on without it, and say what was skipped.",
    }
}

/// The capabilities a call to a bundled tool needs.
fn needs(call: &Call) -> Vec<&'static str> {
    let mut out = Vec::new();
    if let Some((judgement, effect)) = call.shell {
        if effect == Effect::Execute {
            out.push(CHANGE_FILES);
        }
        for c in &judgement.concerns {
            match c {
                Concern::ReadOutside(_) => out.push(READ_FILES),
                // `copy D:\x .` reads there and `copy x D:\` writes there:
                // the text does not say which, so it needs both.
                Concern::WriteOutside(_) => {
                    out.push(READ_FILES);
                    if effect != Effect::Read {
                        out.push(WRITE_FILES);
                    }
                }
                Concern::NoFolder | Concern::Protected(_) | Concern::Unresolved(_) => {}
            }
        }
    } else if call.outside {
        out.push(if call.writes { WRITE_FILES } else { READ_FILES });
    }
    if call.tool == crate::specialists::server::CALL_TOOL {
        out.push(SPECIALISTS);
    }
    if is_memory_tool(call.tool) {
        out.push(MEMORY);
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Judge one call. See the module's notes.
pub fn judge(policy: &AccessPolicy, call: &Call) -> Verdict {
    // Something no level clears: a protected folder, or a path that cannot be
    // known before the command runs.
    let shell_unclear = call.shell.is_some_and(|(j, _)| {
        j.concerns.iter().any(|c| {
            matches!(
                c,
                Concern::Protected(_) | Concern::Unresolved(_) | Concern::NoFolder
            )
        })
    });
    let shell_outside = call.shell.is_some_and(|(j, _)| j.needs_person());

    let mut levels: Vec<(String, Level)> = Vec::new();
    let mut ungoverned = false;
    let mut unclear = shell_unclear || (call.outside && call.protected);
    let external = matches!(call.origin, Origin::External { .. });
    if let Origin::External { server_id, .. } = call.origin {
        match policy.server_level(server_id) {
            Some(l) => levels.push((format!("server:{server_id}"), l)),
            None => ungoverned = true,
        }
        // What an external server does with a path is its own affair, but one
        // Kitty can see leaving the chat's folders asks as it always has,
        // unless the model may read and write anywhere.
        if call.outside
            && !(policy.level(READ_FILES) == Some(Level::On)
                && policy.level(WRITE_FILES) == Some(Level::On))
        {
            unclear = true;
        }
    } else {
        for id in needs(call) {
            let level = policy.level(id);
            match level {
                // Memory is on or off; there is nothing to ask about.
                Some(_) if id == MEMORY && policy.is_off(MEMORY) => {
                    levels.push((id.to_string(), Level::Off))
                }
                Some(l) => levels.push((id.to_string(), l)),
                None => ungoverned = true,
            }
        }
    }
    let Some((capability, level)) = levels.into_iter().min_by_key(|(_, l)| *l) else {
        return Verdict::NotGoverned;
    };
    let (what, label) = match call.origin {
        Origin::External { name, .. } => (
            format!("using the tools of the MCP server \"{name}\""),
            format!("the MCP server \"{name}\""),
        ),
        Origin::Bundled => {
            let (what, label) = describe(&capability);
            (what.to_string(), format!("\"{label}\""))
        }
    };
    if level == Level::Off {
        let instead = match call.origin {
            Origin::External { .. } => instead(""),
            Origin::Bundled => instead(&capability),
        };
        return Verdict::Refused {
            message: format!(
                "Tool {} refused: the user has switched {label} off for this chat's model. \
                 Do not try another way to do the same thing. {instead}",
                call.tool
            ),
        };
    }
    if level == Level::Ask || unclear || ungoverned {
        // Said, since the server itself is switched on.
        let files_not_on = external && level == Level::On && call.outside && !call.protected;
        let mut reason = if level == Level::Ask {
            format!("needs your say-so: you asked to be told before {what}")
        } else {
            "needs your say-so".to_string()
        };
        if let Some(detail) = call.shell.and_then(|(j, _)| j.reason()) {
            reason = format!("{reason}: {detail}");
        } else if call.outside {
            reason = format!(
                "{reason}: it names {} outside this chat's folders",
                if call.protected {
                    "a protected folder"
                } else {
                    "a path"
                }
            );
            if files_not_on {
                reason.push_str(", and Read files and Write files are not both on for this model");
            }
        }
        return Verdict::Ask {
            capability,
            reason,
            once: unclear || ungoverned || call.outside || shell_outside || call.compound,
        };
    }
    Verdict::Allowed
}

/// Whether a saved rule may be used for a session under `scope`. A rule saved
/// for one provider never answers for another; one saved before rules had a
/// provider still applies to all, except where the policy says to ask.
pub fn rule_applies(rule_scope: Option<&str>, scope: Option<&str>) -> bool {
    match rule_scope {
        None => true,
        Some(r) => scope == Some(r),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_can_be_kept_to_some_accounts_and_never_given_more() {
        let provider = AccessPolicy::from_value(&json!({"levels": {
            "google_account:a": "on", "google_account:b": "on", "google_account:c": "off",
            "google_gmail_read": "on",
        }}));
        let levels = |meta: Value| {
            let p = for_session(&meta, provider.clone()).unwrap();
            ["a", "b", "c"].map(|id| p.google(&format!("google_account:{id}")) == Level::On)
        };
        assert_eq!(levels(json!({})), [true, true, false]);
        assert_eq!(levels(json!({"google_only": null})), [true, true, false]);
        assert_eq!(
            levels(json!({"google_only": ["a", "c"]})),
            [true, false, false]
        );
        assert_eq!(levels(json!({"google_only": []})), [false; 3]);
        // What the calling chat may do gives a delegate nothing of its own.
        let ceiling = json!({"access_ceiling": {"levels": {
            "google_account:a": "on", "google_gmail_read": "on", "read_files": "ask",
        }}});
        let p = for_session(&ceiling, None).unwrap();
        assert_eq!(p.google("google_gmail_read"), Level::Off);
        assert_eq!(p.level("read_files"), Some(Level::Ask));
        assert_eq!(levels(json!({"google_only": "a"})), [false; 3]);
        // Full access does not undo it.
        let full = json!({"google_only": ["b"], "access_full": true});
        assert_eq!(levels(full), [false, true, false]);
    }

    fn policy(v: Value) -> AccessPolicy {
        AccessPolicy::from_value(&v).unwrap()
    }

    fn levels(read: &str, write: &str, change: &str) -> AccessPolicy {
        policy(json!({
            "levels": {"read_files": read, "write_files": write, "change_files": change},
            "servers": {"s": "ask"}, "servers_default": "off",
        }))
    }

    fn file(outside: bool, writes: bool) -> Call<'static> {
        Call {
            tool: "lean_file_read",
            origin: &Origin::Bundled,
            outside,
            protected: false,
            writes,
            shell: None,
            compound: false,
        }
    }

    fn scope() -> shell_policy::Scope {
        let (own, secret) = if cfg!(windows) {
            ("C:/chat", "C:/Users/me/.ssh")
        } else {
            ("/chat", "/home/me/.ssh")
        };
        shell_policy::Scope {
            write: vec![own.into()],
            protected: vec![secret.into()],
            ..Default::default()
        }
    }

    fn shell(policy: &AccessPolicy, command: &str) -> Verdict {
        let s = scope();
        let os = shell_policy::Os::current();
        let j = shell_policy::judge(command, Some(&s.write[0]), &s, os, false);
        let call = Call {
            tool: "lean_shell",
            origin: &Origin::Bundled,
            outside: false,
            protected: false,
            writes: true,
            shell: Some((&j, shell_policy::effect(command, os, false))),
            compound: shell_policy::is_compound(command, os),
        };
        judge(policy, &call)
    }

    fn asks(v: &Verdict) -> Option<(&str, bool)> {
        match v {
            Verdict::Ask {
                capability, once, ..
            } => Some((capability, *once)),
            _ => None,
        }
    }

    #[test]
    fn work_inside_the_chat_s_folder_is_not_governed() {
        let p = levels("off", "off", "off");
        assert_eq!(judge(&p, &file(false, false)), Verdict::NotGoverned);
        assert_eq!(judge(&p, &file(false, true)), Verdict::NotGoverned);
        assert_eq!(shell(&p, "mkdir out"), Verdict::NotGoverned);
    }

    #[test]
    fn files_outside_follow_read_and_write_apart() {
        let p = levels("ask", "off", "off");
        assert_eq!(
            asks(&judge(&p, &file(true, false))),
            Some(("read_files", true))
        );
        assert!(matches!(
            judge(&p, &file(true, true)),
            Verdict::Refused { .. }
        ));
        let p = levels("on", "on", "off");
        assert_eq!(judge(&p, &file(true, true)), Verdict::Allowed);
    }

    #[test]
    fn a_protected_folder_asks_even_when_everything_is_on() {
        let p = AccessPolicy::uniform(Level::On);
        let call = Call {
            protected: true,
            ..file(true, false)
        };
        assert_eq!(asks(&judge(&p, &call)), Some(("read_files", true)));
        let cmd = if cfg!(windows) {
            "type C:\\Users\\me\\.ssh\\id_rsa"
        } else {
            "cat /home/me/.ssh/id_rsa"
        };
        // The levels do not speak to it, so the shell's own rule asks.
        assert_eq!(shell(&p, cmd), Verdict::NotGoverned);
    }

    #[test]
    fn running_a_program_is_governed_inside_the_folder_too() {
        for cmd in ["python build.py", "del a.txt", "mv a b", "rm a.txt"] {
            assert!(
                matches!(
                    shell(&levels("on", "on", "off"), cmd),
                    Verdict::Refused { .. }
                ),
                "{cmd}"
            );
            assert_eq!(
                asks(&shell(&levels("on", "on", "ask"), cmd)),
                Some(("change_files", false)),
                "{cmd}"
            );
            assert_eq!(
                shell(&levels("off", "off", "on"), cmd),
                Verdict::Allowed,
                "{cmd}"
            );
        }
    }

    #[test]
    fn a_command_outside_the_folder_needs_every_level_it_may_use() {
        let (read, copy, run) = if cfg!(windows) {
            ("dir D:\\x", "copy D:\\x\\a.txt .", "python D:\\x\\a.py")
        } else {
            ("ls /x", "cp /x/a.txt .", "python /x/a.py")
        };
        assert_eq!(shell(&levels("on", "off", "off"), read), Verdict::Allowed);
        assert!(matches!(
            shell(&levels("on", "off", "on"), copy),
            Verdict::Refused { .. }
        ));
        assert_eq!(shell(&levels("on", "on", "off"), copy), Verdict::Allowed);
        assert_eq!(
            asks(&shell(&levels("on", "ask", "on"), run)),
            Some(("write_files", true))
        );
    }

    /// A saved answer is matched against how a command starts, so it must not
    /// answer for what is chained after it.
    #[test]
    fn a_chained_command_cannot_be_answered_for_good() {
        let v = shell(&levels("on", "on", "ask"), "python a.py && python b.py");
        assert_eq!(asks(&v), Some(("change_files", true)));
    }

    #[test]
    fn each_external_server_has_its_own_level() {
        let p = levels("on", "on", "on");
        let of = |id: &str, outside: bool, p: &AccessPolicy| {
            let origin = Origin::External {
                server_id: id.into(),
                name: "Files".into(),
            };
            judge(
                p,
                &Call {
                    origin: &origin,
                    ..file(outside, false)
                },
            )
        };
        assert_eq!(asks(&of("s", false, &p)), Some(("server:s", false)));
        let Verdict::Refused { message } = of("new", false, &p) else {
            panic!("a server nobody chose is off");
        };
        assert!(message.contains("Files"), "{message}");
        let on = policy(json!({"levels": {"read_files": "off"}, "servers": {"s": "on"}}));
        assert_eq!(of("s", false, &on), Verdict::Allowed);
        // A path it can see still asks, as before.
        assert_eq!(asks(&of("s", true, &on)), Some(("server:s", true)));
        assert_eq!(
            of("s", true, &AccessPolicy::uniform(Level::On)),
            Verdict::Allowed
        );
    }

    #[test]
    fn a_server_that_is_on_says_why_it_still_asks() {
        let policy = |write: &str| {
            policy(json!({
                "levels": {"read_files": "on", "write_files": write},
                "servers": {"s": "on"},
            }))
        };
        let origin = Origin::External {
            server_id: "s".into(),
            name: "Files".into(),
        };
        let call = Call {
            tool: "move_it",
            origin: &origin,
            ..file(true, true)
        };
        let Verdict::Ask { reason, once, .. } = judge(&policy("ask"), &call) else {
            panic!("asks");
        };
        assert!(once);
        assert!(
            reason.contains("Read files and Write files are not both on"),
            "{reason}"
        );
        assert_eq!(judge(&policy("on"), &call), Verdict::Allowed);
    }

    #[test]
    fn a_policy_that_does_not_name_a_capability_leaves_it_alone() {
        let p = policy(json!({"levels": {"memory": "on"}}));
        assert_eq!(judge(&p, &file(true, true)), Verdict::NotGoverned);
        assert_eq!(shell(&p, "python a.py"), Verdict::NotGoverned);
    }

    #[test]
    fn memory_and_specialists_are_governed_by_name() {
        let call = |tool: &'static str| Call {
            tool,
            ..file(false, false)
        };
        let p = policy(json!({"levels": {"memory": "ask", "specialists": "ask"}}));
        for tool in ["record", "forget", "memorabilia_search"] {
            assert!(
                matches!(judge(&p, &call(tool)), Verdict::Refused { .. }),
                "{tool}"
            );
            assert!(withheld(&p, tool, &Origin::Bundled), "{tool}");
        }
        assert_eq!(
            asks(&judge(&p, &call("call_specialist"))),
            Some(("specialists", false))
        );
        assert_eq!(judge(&p, &call("await_specialists")), Verdict::NotGoverned);
    }

    #[test]
    fn full_access_is_one_chat_s_and_never_beats_the_ceiling() {
        let limited = Some(policy(
            json!({"levels": {"read_files": "off"}, "scope": "prov"}),
        ));
        let p = for_session(&json!({"access_full": true}), limited.clone()).unwrap();
        assert_eq!(p.level(READ_FILES), Some(Level::On));
        assert_eq!(p.scope.as_deref(), Some("prov"));
        let p = for_session(
            &json!({"access_full": true, "access_ceiling": {"levels": {"read_files": "ask"}}}),
            limited.clone(),
        )
        .unwrap();
        assert_eq!(p.level(READ_FILES), Some(Level::Ask));
        assert_eq!(for_session(&json!({}), limited.clone()), limited);
        assert_eq!(
            for_session(&json!({"access_full": "yes"}), limited.clone()),
            limited
        );
        assert!(for_session(&json!({}), None).is_none());
        assert!(for_session(&json!({"access_ceiling": {"levels": {}}}), None).is_some());
    }

    #[test]
    fn a_session_loses_what_its_policy_switches_off_for_the_turn() {
        let mut meta = json!({"chat_dir": "C:/c", "cwd": "D:/w", "working_dirs": ["D:/w"],
                              "attached_paths": ["E:/a.pdf"]});
        let p = policy(json!({"levels": {
            "memory": "off", "specialists": "off", "working_folder": "off"}}));
        apply_to_session(&p, &mut meta);
        assert_eq!(meta["memory_off"], true);
        assert_eq!(meta["specialists_disabled"], true);
        assert_eq!(meta["cwd"], "C:/c");
        assert_eq!(meta["working_dirs"], json!([]));
        assert_eq!(meta["attached_paths"], json!(["E:/a.pdf"]));

        let mut meta = json!({"cwd": "D:/w", "working_dirs": ["D:/w"]});
        let before = meta.clone();
        apply_to_session(
            &policy(json!({"levels": {"specialists": "ask"}})),
            &mut meta,
        );
        assert_eq!(meta, before);
    }

    #[test]
    fn a_rule_saved_for_one_provider_does_not_answer_for_another() {
        assert!(rule_applies(None, None));
        assert!(rule_applies(None, Some("a")));
        assert!(rule_applies(Some("a"), Some("a")));
        assert!(!rule_applies(Some("a"), Some("b")));
        assert!(!rule_applies(Some("a"), None));
    }
}

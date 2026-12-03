//! Settings → Remote hosts, and the `/ssh` cards. A `/ssh` chat starts by
//! sending a `/ssh` message (`send_prompt`'s `ssh`); see `bigtiny::ssh`.

use serde::Serialize;
use serde_json::Value;
use tauri::AppHandle;

use crate::bigtiny::ssh::{self as chat, FileDiff, PlanView, ScriptView};
use crate::ssh::exe;
use crate::ssh::hosts::{self, ConfigEntry, HostFacts, SudoMode};
use crate::ssh::run::{self, Outcome};
use crate::ssh::setup::{self, KeyStatus, ScanResult};

/// One of Kitty's hosts, with its SSH config entry when there is one.
#[derive(Debug, Clone, Serialize)]
pub struct HostRow {
    pub alias: String,
    pub sudo: SudoMode,
    pub facts: Option<HostFacts>,
    /// `None`: the alias is gone from the SSH config.
    pub entry: Option<ConfigEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SshOverview {
    /// The OpenSSH client is installed.
    pub available: bool,
    pub missing: Option<String>,
    pub hosts: Vec<HostRow>,
    /// Hosts in the SSH config that are not in Kitty's list yet.
    pub other_entries: Vec<ConfigEntry>,
    pub key: Option<KeyStatus>,
    /// The SSH config file, for display.
    pub config_path: Option<String>,
}

#[tauri::command]
pub fn ssh_overview() -> SshOverview {
    let entries = hosts::config_entries();
    let kitty = hosts::kitty_hosts();
    let rows = kitty
        .iter()
        .map(|h| HostRow {
            alias: h.alias.clone(),
            sudo: h.sudo,
            facts: h.facts.clone(),
            entry: entries.iter().find(|e| e.alias == h.alias).cloned(),
        })
        .collect();
    let other_entries = entries
        .into_iter()
        .filter(|e| !kitty.iter().any(|h| h.alias == e.alias))
        .collect();
    let available = exe::available();
    SshOverview {
        available,
        missing: (!available).then(|| exe::MISSING.to_string()),
        hosts: rows,
        other_entries,
        key: setup::key_status().ok(),
        config_path: hosts::config_file().map(|p| setup::display_path(&p)),
    }
}

/// Put a host already in the SSH config on Kitty's list.
#[tauri::command]
pub fn ssh_add_existing_host(alias: String) -> Result<(), String> {
    if !hosts::config_entries().iter().any(|e| e.alias == alias) {
        return Err(format!(
            "\u{201c}{alias}\u{201d} is not in your SSH config."
        ));
    }
    hosts::add_kitty_host(&alias)
}

/// Take a host off Kitty's list (its SSH config entry stays).
#[tauri::command]
pub fn ssh_remove_host(alias: String) -> Result<(), String> {
    hosts::remove_kitty_host(&alias)
}

#[tauri::command]
pub fn ssh_set_sudo(alias: String, sudo: SudoMode) -> Result<(), String> {
    hosts::update_kitty_host(&alias, |h| h.sudo = sudo)
}

/// Connect and see what is there. The first successful test also sets the
/// sudo mode it suggests; later ones leave the user's choice alone.
#[tauri::command]
pub async fn ssh_test_host(alias: String) -> Result<HostFacts, String> {
    let facts = setup::probe(&alias).await?;
    let first = hosts::kitty_host(&alias).is_some_and(|h| h.facts.is_none());
    let suggested = facts.suggested_sudo();
    let saved = facts.clone();
    hosts::update_kitty_host(&alias, move |h| {
        if first {
            h.sudo = suggested;
        }
        h.facts = Some(saved);
    })?;
    Ok(facts)
}

#[tauri::command]
pub async fn ssh_create_key() -> Result<KeyStatus, String> {
    setup::create_key().await
}

#[tauri::command]
pub async fn ssh_scan_host(host: String, port: u16) -> Result<ScanResult, String> {
    setup::scan(host.trim(), port).await
}

#[tauri::command]
pub fn ssh_trust_host(host: String, port: u16) -> Result<(), String> {
    setup::trust(host.trim(), port)
}

#[tauri::command]
pub fn ssh_open_install_window(host: String, port: u16, user: String) -> Result<(), String> {
    setup::open_install_window(host.trim(), port, user.trim())
}

/// Write the SSH config entry for a new host, with Kitty's key, and put it
/// on Kitty's list.
#[tauri::command]
pub fn ssh_add_host(alias: String, host: String, user: String, port: u16) -> Result<(), String> {
    let (alias, host, user) = (alias.trim(), host.trim(), user.trim());
    if !hosts::valid_alias(alias) {
        return Err(
            "Name the server with letters, digits, dots, dashes or underscores.".to_string(),
        );
    }
    if !hosts::valid_address(host) {
        return Err("That is not a server address.".to_string());
    }
    if !hosts::valid_user(user) {
        return Err("That is not a user name.".to_string());
    }
    if port == 0 {
        return Err("The port must be between 1 and 65535.".to_string());
    }
    let key = setup::key_status()?;
    if !key.exists {
        return Err("Make Kitty's key first.".to_string());
    }
    hosts::append_config_entry(alias, host, user, port, &key.path)?;
    hosts::add_kitty_host(alias)
}

#[tauri::command]
pub fn preview_ssh_plan(args: Value) -> PlanView {
    chat::plan_view(&args)
}

#[tauri::command]
pub async fn preview_ssh_script(
    app: AppHandle,
    session_id: String,
    args: Value,
) -> Result<ScriptView, String> {
    chat::preview_script(&app, &session_id, &args).await
}

/// Run a command the user approved on an `ssh_inspect` card.
#[tauri::command]
pub async fn ssh_inspect_apply(
    app: AppHandle,
    session_id: String,
    action_id: String,
) -> Result<Outcome, String> {
    chat::inspect_apply(&app, &session_id, &action_id).await
}

/// Run the script the user approved. `password` is the sudo password, for a
/// host that asks for one; it goes to the server once and is kept nowhere.
#[tauri::command]
pub async fn ssh_script_apply(
    app: AppHandle,
    session_id: String,
    action_id: String,
    password: Option<String>,
) -> Result<Outcome, String> {
    chat::script_apply(&app, &session_id, &action_id, password).await
}

#[tauri::command]
pub fn ssh_script_stop(action_id: String) -> bool {
    run::stop(&action_id)
}

/// What a pending script's files would change on the server, for its card.
#[tauri::command]
pub async fn ssh_script_diffs(
    app: AppHandle,
    session_id: String,
    action_id: String,
) -> Result<Vec<FileDiff>, String> {
    chat::script_diffs(&app, &session_id, &action_id)
        .await
        .map_err(|e| {
            tracing::warn!("ssh diffs for {action_id}: {e}");
            e
        })
}

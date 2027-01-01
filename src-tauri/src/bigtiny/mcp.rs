//! MCP server management for the engine — thin wrappers over
//! `/api/mcp/servers`, plus the idempotent upsert that keeps Kitty's bundled
//! servers (`kitty-tools`, `kitty-web`, `kitty-wasm`) and the engine's own
//! in-process ones (`pathway`, `memorabilia`, `specialists`) registered and
//! switched to match Settings — against the current install's executables on
//! desktop, in-process on Android. Mirrors `bigtiny::providers`'
//! sync-over-REST approach: no engine restart needed for any of this.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use tauri::{AppHandle, Manager};

use crate::bigtiny::client::{ensure_client, BigTinyClient};
use crate::state::AppState;

/// How a bundled MCP server is reached on this platform (docs/ANDROID.md
/// §2.3, D8).
///
/// Desktop spawns a bundled `.exe` over stdio. Android **cannot**: Android
/// 10+ refuses to `exec()` anything in an app-writable directory, which is
/// why the `InProcess` transport exists at all. There the daemon links the
/// same crate and `command` carries a *logical name* that
/// `bigtiny2::mcp::builtin::connect` switches on, not a path — the shape
/// `"pathway"` has always used.
///
/// Returns `(transport, command)`. `logical` must match an entry in
/// `bigtiny2::mcp::builtin::BUILTIN_SERVERS`, which the daemon-side test
/// `every_advertised_builtin_actually_connects` pins.
fn bundled_transport(logical: &str, exe: &str) -> (String, String) {
    if cfg!(target_os = "android") {
        ("in_process".to_string(), logical.to_string())
    } else {
        let path = crate::config::bundled_plugin_path(exe).unwrap_or_else(|| logical.to_string());
        ("stdio".to_string(), path)
    }
}

/// A BigTiny MCP server row, with the JSON-string `args`/`env` columns
/// parsed into structured data for the frontend.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpServer {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    pub url: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Extra HTTP headers sent with every request to a `sse`/`streamable_http`
    /// server — e.g. an `Authorization` bearer token for a server requiring
    /// auth (never used for `stdio`).
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Per-server tool-call timeout in seconds (`NULL` in the row = the
    /// daemon's 30s default).
    #[serde(default)]
    pub timeout_s: Option<i64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub status: String,
    pub error_message: Option<String>,
}

fn default_true() -> bool {
    true
}

/// What the frontend (or a builtin upsert) submits to create a server.
#[derive(Debug, Clone, Deserialize)]
pub struct McpServerSpec {
    pub name: String,
    pub transport: String,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    pub url: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Per-server tool-call timeout in seconds; `None` leaves the daemon's
    /// 30s default (`mcp::manager::DEFAULT_TOOL_TIMEOUT`) in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<i64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// All-optional patch for `PATCH /api/mcp/servers/{id}` — only fields the
/// caller actually sets are sent, so an untouched field keeps its current
/// value server-side.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct McpServerPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

fn parse_server(row: &Value) -> Option<McpServer> {
    let args = row
        .get("args")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default();
    let env = row
        .get("env")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str::<HashMap<String, String>>(s).ok())
        .unwrap_or_default();
    let headers = row
        .get("headers")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str::<HashMap<String, String>>(s).ok())
        .unwrap_or_default();
    Some(McpServer {
        id: row.get("id")?.as_str()?.to_string(),
        name: row.get("name")?.as_str()?.to_string(),
        transport: row.get("transport")?.as_str()?.to_string(),
        command: row
            .get("command")
            .and_then(|v| v.as_str())
            .map(String::from),
        args,
        url: row.get("url").and_then(|v| v.as_str()).map(String::from),
        env,
        headers,
        timeout_s: row.get("timeout_s").and_then(|v| v.as_i64()),
        enabled: row
            .get("enabled")
            .and_then(|v| v.as_i64())
            .map(|n| n != 0)
            .unwrap_or(true),
        status: row
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("disconnected")
            .to_string(),
        error_message: row
            .get("error_message")
            .and_then(|v| v.as_str())
            .map(String::from),
    })
}

pub async fn list_servers(client: &BigTinyClient) -> Result<Vec<McpServer>, String> {
    let resp = client.get_json("/api/mcp/servers").await?;
    Ok(resp
        .get("servers")
        .and_then(|v| v.as_array())
        .map(|rows| rows.iter().filter_map(parse_server).collect())
        .unwrap_or_default())
}

pub async fn create_server(client: &BigTinyClient, spec: &McpServerSpec) -> Result<String, String> {
    let body = json!({
        "name": spec.name,
        "transport": spec.transport,
        "command": spec.command,
        "args": spec.args,
        "url": spec.url,
        "env": spec.env,
        "headers": spec.headers,
        "enabled": spec.enabled,
    });
    let resp = client.post_json("/api/mcp/servers", &body).await?;
    resp.get("id")
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| "BigTiny did not return a server id".to_string())
}

pub async fn update_server(
    client: &BigTinyClient,
    id: &str,
    patch: &McpServerPatch,
) -> Result<McpServer, String> {
    let body = serde_json::to_value(patch).map_err(|e| e.to_string())?;
    let resp = client
        .patch_json(&format!("/api/mcp/servers/{id}"), &body)
        .await?;
    parse_server(&resp).ok_or_else(|| "BigTiny returned an unparseable MCP server".to_string())
}

pub async fn delete_server(client: &BigTinyClient, id: &str) -> Result<(), String> {
    client.delete(&format!("/api/mcp/servers/{id}")).await?;
    Ok(())
}

pub async fn connect_server(client: &BigTinyClient, id: &str) -> Result<(), String> {
    client
        .post_json(&format!("/api/mcp/servers/{id}/connect"), &json!({}))
        .await?;
    Ok(())
}

/// Idempotently (re)register Kitty's two bundled plugins as BigTiny MCP
/// servers, keyed by name so re-running never creates duplicates. Self-heals
/// the `command` path across an app update/reinstall and keeps `enabled` in
/// sync with the user's Settings toggle — the BigTiny-side replacement for
/// the old goosed-path's `replacement_mcp::ensure_registered` +
/// `lifecycle::start_stack`'s adaptive-pathway `config.yaml` env migration.
/// Best-effort throughout: failures are logged, never surfaced as errors.
/// Builtins retired by the Rust consolidation — their tools now live inside
/// the single `kitty-tools` server (see the block below). `upsert_builtin`
/// only ever creates/patches/connects a row matching its own desired name;
/// it never calls `delete_server` for anything, so without this pass these
/// three would persist forever in BigTiny's DB pointing at exes that no
/// longer ship, each surfacing in Settings as a permanently-failing
/// user-added card (since `HIDDEN_SERVER_NAMES` only hides the *current*
/// name set). Called before any upsert so a stale row never races a fresh
/// create under the same name.
/// Every builtin `ensure_builtin_servers` is responsible for registering.
///
/// This must cover the daemon's own `mcp::builtin::BUILTIN_SERVERS`
/// (`BigTinyV2/daemon/src/mcp/builtin.rs`). The two lists are the two halves of
/// one contract and neither is derivable from the other: the daemon decides
/// what it *can* host, Kitty decides what actually gets a row — and a tool
/// reaches the model only if it has a row (`mcp::manager::connect_all` iterates
/// the table). `specialists` sat on the daemon side of that gap for a full
/// release, fully implemented and completely unreachable, because nothing here
/// registered it. `registered_builtins_covers_the_daemons_builtin_servers`
/// below is what now fails when they drift.
/// Mirrors the daemon's `FAN_OUT_DEADLINE_WAVES` (`agent/orchestrator.rs`):
/// how many `timeout_secs` a fan-out's shared deadline allows. Change the two
/// together — the `specialists` row's timeout is sized from it.
const SPECIALIST_FAN_OUT_WAVES: u64 = 3;

const REGISTERED_BUILTINS: &[&str] = &[
    "pathway",
    "memorabilia",
    "specialists",
    "tidy",
    "schedule",
    "ssh",
    "plan",
    "google",
    "kitty-wasm",
    "kitty-tools",
    "kitty-web",
];

/// Whether a server is one the user added, rather than Kitty's or the
/// engine's own. Those are what the permissions list one by one.
pub(crate) fn is_external(server: &McpServer) -> bool {
    let name = server.name.as_str();
    !REGISTERED_BUILTINS.contains(&name) && !RETIRED_BUILTINS.contains(&name)
}

/// Refuse a name Kitty keeps for itself: its own servers are found by name, so
/// one of the user's would be overwritten, or removed as an old one of Kitty's.
pub(crate) fn check_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if REGISTERED_BUILTINS
        .iter()
        .chain(RETIRED_BUILTINS)
        .chain(&[crate::commands::BACON_MCP_NAME])
        .any(|taken| taken.eq_ignore_ascii_case(name))
    {
        return Err(format!(
            "Kitty uses the name \"{name}\" itself. Choose another."
        ));
    }
    Ok(())
}

const RETIRED_BUILTINS: &[&str] = &[
    // Deep research's ledger server, retired with the ledger in API 3:
    // `/deepresearch` is now a cartridge (`docs/CARTRIDGES.md`).
    "research",
    "replacement-mcp",
    "brave-mcp-search",
    "visualizations",
    "kitty-docs-web",
    "wasm-math-mcp",
    // The old stdio `adaptive-pathway` row (a proxy to the now-retired
    // Python sidecar) — superseded by the in-process `"pathway"` server
    // registered below. `decide_sync_action` doesn't diff `transport`, so a
    // PATCH-in-place from the old spec would silently leave `transport:
    // "stdio"` on a row whose `command` no longer names a real executable;
    // retiring the name and creating fresh under `"pathway"` sidesteps that
    // entirely rather than relying on the transport-diff fix below for a
    // migration it wasn't really designed for.
    "adaptive-pathway",
];

/// Only ever reaches Kitty's own rows: `list_servers` is app-scoped and
/// `delete_server` is ownership-checked daemon-side, so a name Kitty retired
/// cannot match another application's server of the same name. That matters
/// because these are *generic* names — another frontend could plausibly have
/// its own "visualizations" — and matching by name across tenants would have
/// deleted it. Migration 017's `UNIQUE(app_id, name)` is what lets two apps
/// each own a server called the same thing in the first place.
async fn remove_retired_builtins(client: &BigTinyClient) {
    let Some(existing) = list_servers_with_retry(client, "retired-builtins-cleanup").await else {
        return;
    };
    for name in RETIRED_BUILTINS {
        if let Some(row) = existing.iter().find(|s| s.name == *name) {
            if let Err(e) = delete_server(client, &row.id).await {
                tracing::warn!("failed to remove retired builtin {name}: {e}");
            }
        }
    }
}

/// Several triggers can run `ensure_builtin_servers` concurrently — the
/// startup `sync_mcp_once_healthy`, the health loop's periodic self-heal,
/// and user Settings toggles. Each pass is list-then-create per builtin row,
/// and the daemon's `mcp_servers.name` column has no UNIQUE constraint, so
/// two racing passes can both observe "no row" and both create → permanent
/// duplicate builtin servers. Serialize the passes process-wide; each is a
/// few quick localhost REST calls, so queueing behind one is cheap.
static ENSURE_BUILTIN_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What a builtin sync pass could not do, by server name (#68), so a
/// Settings toggle can say its change did not reach the engine instead of
/// reporting success.
#[derive(Debug, Default)]
pub struct SyncReport {
    pub failed: Vec<(String, String)>,
}

impl SyncReport {
    fn fail(&mut self, server: &str, error: impl Into<String>) {
        self.failed.push((server.to_string(), error.into()));
    }

    /// `Err` with a user-facing message when `server` did not sync. The
    /// setting is already saved, and the self-heal pass keeps retrying.
    pub fn check(&self, server: &str, label: &str) -> Result<(), String> {
        match self.failed.iter().find(|(name, _)| name == server) {
            None => Ok(()),
            Some((_, e)) => {
                tracing::warn!("{server} did not sync: {e}");
                Err(format!(
                    "Saved, but {label} could not be updated right now. Kitty will keep trying."
                ))
            }
        }
    }
}

/// Register, update or reconnect every bundled MCP server to match config.
/// `Err` when the engine could not be reached at all; per-server failures are
/// in the report.
pub async fn ensure_builtin_servers(app: &AppHandle) -> Result<SyncReport, String> {
    let _guard = ENSURE_BUILTIN_MUTEX.lock().await;
    let client = ensure_client(app)?;
    let mut report = SyncReport::default();

    remove_retired_builtins(&client).await;

    // The decision model's key for a hosted endpoint, from the keychain (an
    // async read, so before the config lock below).
    let decider_key =
        crate::config::providers::get_secret_async(crate::commands::DECIDER_KEY_MAIN).await;

    let (
        kitty_wasm_enabled,
        brave_search_enabled,
        firecrawl_search_enabled,
        web_contact,
        visualizations_enabled,
        kitty_tools_enabled,
        kitty_web_enabled,
        google_enabled,
        pathway_enabled,
        memorabilia_enabled,
        specialist_timeout_secs,
        specialists_enabled,
        decider_web_env,
    ) = {
        let state = app.state::<AppState>();
        let cfg = state.config.lock().unwrap();
        // The memory tool rows follow whether each engine actually runs (the
        // toggle *and* a loaded embedding model, `lifecycle::memory`), not the
        // toggle alone: an enabled row whose engine is off can never connect,
        // and the self-heal would retry it every pass.
        let memory = state.memory_status.lock().unwrap();
        (
            cfg.kitty_wasm_enabled,
            cfg.brave_mcp_search_enabled,
            cfg.firecrawl_search_enabled,
            cfg.web_contact.trim().to_string(),
            cfg.visualizations_enabled,
            cfg.kitty_tools_enabled,
            cfg.kitty_web_enabled,
            cfg.google_enabled,
            memory.pathway_active,
            memory.memorabilia_active,
            cfg.specialists.timeout_secs,
            cfg.specialists.enabled,
            decider_web_env(&cfg.decider, decider_key.as_deref()),
        )
    };

    // Memorabilia stays disabled and excluded on Android (`lifecycle::memory`
    // also keeps its engine off). Specialists work normally on Android.
    #[cfg(target_os = "android")]
    let memorabilia_enabled = {
        let _ = memorabilia_enabled;
        false
    };

    // The behavioral-memory engine is linked directly into the BigTiny
    // daemon (`plugins/adaptive-pathway_rust`), not spawned as a separate
    // process — `command` here is a *logical name* `builtin::connect`
    // switches on (`BigTinyV2/daemon/src/mcp/builtin.rs`), not an
    // executable path, and `transport: "in_process"` is what tells
    // `mcp::manager` to route through that in-process constructor
    // (`tokio::io::duplex`) instead of spawning a stdio child. No env map:
    // the engine is the daemon's own. Whether it runs at all is the app's
    // plugin switch (`lifecycle::memory`); `enabled` here mirrors that, so
    // `record`/`forget` are offered exactly when there is an engine behind
    // them.
    //
    // This row was dead for a while: `builtin::connect` had no `"pathway"`
    // arm and its doc comment asserted none should exist, so the row
    // resolved to `unknown in-process server: pathway` and the model could
    // never correct a belief it knew was wrong. Both sides are wired now,
    // and `builtin.rs`'s `every_advertised_builtin_actually_connects` guards
    // the pairing — but they are still two files that have to agree, so
    // change them together.
    upsert_builtin(
        &client,
        &mut report,
        "pathway",
        &McpServerSpec {
            name: "pathway".to_string(),
            transport: "in_process".to_string(),
            command: Some("pathway".to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            // Default 30s tool timeout is right here; only kitty-wasm needs more.
            timeout_s: None,
            enabled: pathway_enabled,
        },
    )
    .await;

    // The declarative factual-memory engine, the second in-process plugin
    // linked into the daemon (`plugins/memorabilia_rust`). Same shape as the
    // `pathway` row above: a logical `command` name `builtin::connect` switches
    // on, `transport: "in_process"`, and no env map. As with `pathway`,
    // whether the engine runs is the app's plugin switch (`lifecycle::memory`)
    // and `enabled` mirrors it. Paired with the daemon's `"memorabilia"` arm
    // in `BigTinyV2/daemon/src/mcp/builtin.rs` — change the two together.
    upsert_builtin(
        &client,
        &mut report,
        "memorabilia",
        &McpServerSpec {
            name: "memorabilia".to_string(),
            transport: "in_process".to_string(),
            command: Some("memorabilia".to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            timeout_s: None,
            enabled: memorabilia_enabled,
        },
    )
    .await;

    // `specialists` is the daemon's own delegation tool server
    // (`BigTinyV2/daemon/src/specialists/server.rs`), exposing `call_specialist`
    // and `list_specialists`. Like `pathway` it lives *inside* the daemon, so
    // `transport` is hardcoded `in_process` rather than going through
    // `bundled_transport` — there is no `specialists.exe`, and the desktop
    // stdio branch would register a row pointing at a path that does not exist.
    //
    // Without this row the feature was fully built and completely unreachable:
    // MCP tools reach the model only via connected `mcp_servers` rows
    // (`mcp::manager::connect_all` lists the table), and nothing else inserts
    // one — the daemon's `BUILTIN_SERVERS` const is referenced only by its own
    // test. Definitions authored in Settings, the `/api/specialists` routes and
    // the orchestrator were all live while the model was never told the tool
    // existed. Exactly the `pathway` failure above, with the two sides swapped:
    // there Kitty registered a row the daemon had no arm for.
    //
    // `SpecialistSettings::enabled` is the global master switch (Settings →
    // Specialists). When off, the row registers `enabled: false`, so
    // `mcp::manager::connect_all` skips it and the model is never offered
    // `call_specialist`/`await_specialists`/`list_specialists` — delegation is
    // removed from the router, not failed at call time. The row is still
    // registered either way (the drift test `REGISTERED_BUILTINS` guards its
    // presence); only its `enabled` flag flips. Per-run bounds
    // (`model_deny`/`timeout_secs`/`max_concurrent`) still apply when on.
    upsert_builtin(
        &client,
        &mut report,
        "specialists",
        &McpServerSpec {
            name: "specialists".to_string(),
            transport: "in_process".to_string(),
            command: Some("specialists".to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            // `call_specialist` returns a ticket at once, but `await_specialists`
            // waits for the reports, and the slowest thing it can wait on is a
            // fan-out: `SpecialistSettings::timeout_secs` (300s by default) per
            // run, over `FAN_OUT_DEADLINE_WAVES` (3) waves of the batch's shared
            // deadline — thirty times the daemon's 30s MCP default. Left lower,
            // the MCP layer would cut off an await before the orchestrator's own
            // deadline fired, reporting a timeout for a delegate still running:
            // the `kitty-wasm` failure documented below. The margin keeps the
            // orchestrator the thing that decides, so a real timeout is reported
            // as one. (The end-of-turn collection the loop performs itself does
            // not go through MCP and is bounded by those deadlines alone.)
            timeout_s: Some((specialist_timeout_secs * SPECIALIST_FAN_OUT_WAVES + 30) as i64),
            enabled: specialists_enabled,
        },
    )
    .await;

    // `tidy` is `/tidy`'s server (`BigTinyV2/daemon/src/tidy/server.rs`):
    // `propose_tidy` (always-ask) and `read_chats`. In-process and always on:
    // the daemon withholds both from every chat that is not tidying.
    upsert_builtin(
        &client,
        &mut report,
        "tidy",
        &McpServerSpec {
            name: "tidy".to_string(),
            transport: "in_process".to_string(),
            command: Some("tidy".to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            timeout_s: Some(60),
            enabled: true,
        },
    )
    .await;

    // `schedule` is `/schedule`'s server
    // (`BigTinyV2/daemon/src/schedule_draft/`): `propose_schedule`
    // (always-ask). In-process and always on: the daemon withholds it from
    // every chat `/schedule` has not marked.
    upsert_builtin(
        &client,
        &mut report,
        "schedule",
        &McpServerSpec {
            name: "schedule".to_string(),
            transport: "in_process".to_string(),
            command: Some("schedule".to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            timeout_s: Some(60),
            enabled: true,
        },
    )
    .await;

    // `plan` is the task plan (`BigTinyV2/daemon/src/plan/`): one tool the
    // model writes its steps with and marks them done, and the engine reminds
    // it of the current step when it drifts. In-process, always on, and
    // never asks for approval (it writes only the chat's own plan).
    upsert_builtin(
        &client,
        &mut report,
        "plan",
        &McpServerSpec {
            name: "plan".to_string(),
            transport: "in_process".to_string(),
            command: Some("plan".to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            timeout_s: Some(30),
            enabled: true,
        },
    )
    .await;

    // `ssh` is `/ssh`'s server (`BigTinyV2/daemon/src/ssh_draft/`):
    // `ssh_inspect`, `propose_ssh_plan`, `run_ssh_script`, each answered by
    // Kitty after it ran what the call asked for (`bigtiny::ssh`). In-process
    // and always on: the daemon withholds it from every chat `/ssh` has not
    // marked.
    upsert_builtin(
        &client,
        &mut report,
        "ssh",
        &McpServerSpec {
            name: "ssh".to_string(),
            transport: "in_process".to_string(),
            command: Some("ssh".to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            timeout_s: Some(60),
            enabled: true,
        },
    )
    .await;

    // The user's Google accounts (Settings → Google). The engine offers the
    // tools only to a model whose provider may use an account and a service.
    upsert_builtin(
        &client,
        &mut report,
        "google",
        &McpServerSpec {
            name: "google".to_string(),
            transport: "in_process".to_string(),
            command: Some("google".to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            timeout_s: Some(60),
            enabled: google_enabled,
        },
    )
    .await;

    // `kitty-wasm` hosts the sandboxed WebAssembly compute tools
    // (`execute_math_python` / `wasm_run_module` /
    // `wasm_guest_status`) — the Rust replacement for the retired
    // `wasm-math-mcp` Python plugin (see `plugins/kitty-wasm/` and
    // `docs/PLUGINS.md`). The 26 MB CPython WASI guest is bundled as an app
    // resource so first use is offline: `guest::find_python_guest` checks
    // `KITTY_WASM_PYTHON` first, so pointing it at the bundled file
    // short-circuits any download. Best-effort: if the resource isn't
    // resolvable the var is left unset and the guest falls back to its normal
    // install/download path.
    //
    // Android is exactly that fallback case, deliberately: `resource_dir()`
    // there is an asset URI, not a filesystem path, so `is_file()` is false
    // and the guest is not shipped. Packaging it as an asset would add 11 MB
    // compressed to the AAB for a file nothing could open without an
    // extract-to-app-storage step that does not exist yet — so the Python
    // tool downloads on first use instead. See docs/BACKLOG.md.
    let (kitty_wasm_transport, kitty_wasm_cmd) = bundled_transport("kitty-wasm", "kitty-wasm.exe");
    let mut kitty_wasm_pairs = Vec::new();
    if let Ok(res) = app.path().resource_dir() {
        let guest = res.join("python-3.12.0.wasm");
        if guest.is_file() {
            kitty_wasm_pairs.push((
                "KITTY_WASM_PYTHON".to_string(),
                guest.to_string_lossy().into_owned(),
            ));
        }
    }
    let kitty_wasm_env: HashMap<String, String> = kitty_wasm_pairs.into_iter().collect();
    upsert_builtin(
        &client,
        &mut report,
        "kitty-wasm",
        &McpServerSpec {
            name: "kitty-wasm".to_string(),
            transport: kitty_wasm_transport,
            command: Some(kitty_wasm_cmd),
            args: vec![],
            url: None,
            env: kitty_wasm_env,
            headers: HashMap::new(),
            // The only builtin that needs more than the daemon's 30s default,
            // for two reasons that compound. Its own `timeout_s` argument
            // accepts up to 300s (`sandbox::MAX_TIMEOUT_SECS`), so a 30s MCP
            // cut made that argument a lie past 30 — the model would ask for
            // 300 and be killed at 30 with no explanation. And on first use
            // the tool downloads a ~26 MB CPython guest before it can run
            // anything, which on a phone reliably exceeds 30s: verified on
            // device, where the download completed but the *call* was cut off,
            // so the tool reported a timeout for work that had actually
            // succeeded.
            //
            // Safe to be this large: the sandbox enforces its own wall clock
            // via epoch interruption and always returns within `timeout_s`, so
            // this bounds the download rather than the execution.
            timeout_s: Some(600),
            enabled: kitty_wasm_enabled,
        },
    )
    .await;

    // `kitty-tools` hosts the local-machine tool set — 24 `lean_*` tools
    // (workspace/file/Word/Excel/PDF/image/cache/scratchpad/document handles),
    // plus the 2 shell tools on desktop, plus the 4 visualization tools gated by
    // `KITTY_VIZ_ENABLED` rather than registered as their own separate
    // server. `enabled` alone (`kitty_tools_enabled`) controls whether the
    // whole server is registered at all; `visualizations_enabled` only
    // controls which tools it advertises once running — matching the "remove
    // tools from the router at startup rather than registering them and
    // failing at call time" design in `plugins/kitty-tools/src/server.rs`.
    // Web search does NOT live here — see the `kitty-web` block below.
    let (kitty_tools_transport, kitty_tools_cmd) =
        bundled_transport("kitty-tools", "kitty-tools.exe");
    let mut kitty_tools_pairs = Vec::new();
    if visualizations_enabled {
        kitty_tools_pairs.push(("KITTY_VIZ_ENABLED".to_string(), "1".to_string()));
    }
    let kitty_tools_env: HashMap<String, String> = kitty_tools_pairs.into_iter().collect();
    upsert_builtin(
        &client,
        &mut report,
        "kitty-tools",
        &McpServerSpec {
            name: "kitty-tools".to_string(),
            transport: kitty_tools_transport,
            command: Some(kitty_tools_cmd),
            args: vec![],
            url: None,
            env: kitty_tools_env,
            headers: HashMap::new(),
            // Default 30s tool timeout is right here; only kitty-wasm needs more.
            timeout_s: None,
            enabled: kitty_tools_enabled,
        },
    )
    .await;

    // `kitty-web` hosts the merged, count-tiered
    // `lean_web_search`/`lean_web_search_read_chunk` and `lean_web_scrape` —
    // the Rust replacement for the web half of the retired `kitty-docs-web`
    // (see `plugins/kitty-web/` and `docs/PLUGINS.md`). Brave preferred (with
    // automatic fallback to Firecrawl's search) for small requests, both
    // queried together for broader ones, and an offloaded/indexed mode for
    // large ones. `BRAVE_API_KEY` and `FIRECRAWL_API_KEY` attach to *this*
    // server's env map: Brave is used only with a key, Firecrawl key-free
    // without one.
    let (kitty_web_transport, kitty_web_cmd) = bundled_transport("kitty-web", "kitty-web.exe");
    // The decision model's web checks run inside kitty-web, so it gets its
    // own copy of the settings (not a secret, so straight from config).
    let mut kitty_web_pairs = decider_web_env;
    // The user's contact for Wikipedia's user agent (not a secret either).
    if !web_contact.is_empty() {
        kitty_web_pairs.push(("KITTY_WEB_CONTACT".to_string(), web_contact));
    }

    // The API key is never read from config (see `brave_mcp_search_enabled`'s
    // doc comment) — only from the keyring, under a fixed id shared with
    // `commands::set_brave_mcp_search_api_key`/`set_brave_mcp_search_enabled`.
    //
    // Use the checked read, not `get_secret_async`: a *transient* Credential
    // Manager read failure must not be treated the same as "no key stored" —
    // that used to silently disable the server (and desync it from the
    // Settings checkbox, which reads via a separate, later, synchronous
    // `has_secret` call) on nothing more than momentary OS contention. Only a
    // confirmed absence of the entry omits `BRAVE_API_KEY`; a read error
    // skips the *entire* kitty-web sync this pass (not just Brave)
    // rather than upserting a spec with the key silently dropped, which would
    // PATCH `env` and disable Brave preference for everyone on nothing more
    // than momentary keyring contention.
    //
    // The Firecrawl key follows the same rule, for the same reason: dropping
    // it on a transient error would quietly put every search back on the
    // key-free allowance.
    let keys = (
        crate::config::providers::get_secret_checked("brave-mcp-search").await,
        crate::config::providers::get_secret_checked(FIRECRAWL_KEY_ACCOUNT).await,
    );
    match keys {
        (Ok(brave_api_key), Ok(firecrawl_api_key)) => {
            let brave_api_key = brave_api_key.unwrap_or_default();
            if brave_search_enabled && !brave_api_key.is_empty() {
                kitty_web_pairs.push(("BRAVE_API_KEY".to_string(), brave_api_key));
            }
            let firecrawl_api_key = firecrawl_api_key.unwrap_or_default();
            if firecrawl_search_enabled && !firecrawl_api_key.is_empty() {
                kitty_web_pairs.push(("FIRECRAWL_API_KEY".to_string(), firecrawl_api_key));
            }
            let kitty_web_env: HashMap<String, String> = kitty_web_pairs.into_iter().collect();
            upsert_builtin(
                &client,
                &mut report,
                "kitty-web",
                &McpServerSpec {
                    name: "kitty-web".to_string(),
                    transport: kitty_web_transport,
                    command: Some(kitty_web_cmd),
                    args: vec![],
                    url: None,
                    env: kitty_web_env,
                    headers: HashMap::new(),
                    // Default 30s tool timeout is right here; only kitty-wasm needs more.
                    timeout_s: None,
                    enabled: kitty_web_enabled,
                },
            )
            .await;
        }
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!(
                "search key keyring read failed ({e}); skipping kitty-web sync this pass to avoid dropping a search key on a transient error"
            );
            report.fail("kitty-web", format!("keyring read failed: {e}"));
        }
    }
    Ok(report)
}

/// kitty-web's share of the decision-model settings, as env pairs. Empty when
/// there is no decision model or both web checks are off, so the row's env is
/// exactly what it was before the feature existed.
fn decider_web_env(
    d: &crate::config::DeciderSettings,
    api_key: Option<&str>,
) -> Vec<(String, String)> {
    let mut features = Vec::new();
    if d.features.page_classify {
        features.push("page_classify");
    }
    if !d.configured() || features.is_empty() {
        return Vec::new();
    }
    let mut env = vec![
        ("KITTY_DECIDER_URL".to_string(), d.url.trim().to_string()),
        ("KITTY_DECIDER_DIALECT".to_string(), d.dialect.clone()),
        ("KITTY_DECIDER_FEATURES".to_string(), features.join(",")),
    ];
    // A hosted endpoint needs its model id (sent in the body) and its key;
    // without them every page check silently answered "no opinion".
    if let Some(m) = d.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        env.push(("KITTY_DECIDER_MODEL".to_string(), m.to_string()));
    }
    if let Some(k) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        env.push(("KITTY_DECIDER_API_KEY".to_string(), k.to_string()));
    }
    if !d.thresholds.is_empty() {
        env.push((
            "KITTY_DECIDER_THRESHOLDS".to_string(),
            serde_json::Value::Object(d.thresholds.clone()).to_string(),
        ));
    }
    env
}

/// Periodic self-heal re-sync of the bundled MCP servers, run from the
/// Adaptive Pathway health loop (on the same ~30s cadence as the embedding
/// model recheck) — not just once at startup. Re-uses `ensure_builtin_servers`,
/// whose `decide_sync_action` issues a `Connect` for any enabled row that
/// isn't `connected` (a transient connect failure on boot, or a sidecar-port
/// change after startup), so a dropped builtin server recovers by itself
/// instead of staying dead until the app restarts. Best-effort: logs only.
pub async fn self_heal_builtin_servers(app: &AppHandle) {
    match ensure_builtin_servers(app).await {
        Ok(report) => {
            for (server, e) in report.failed {
                tracing::warn!("bundled MCP server {server} did not sync: {e}");
            }
            // After the servers, because the engine checks a specialist's
            // tools against the connected ones.
            if let Ok(client) = ensure_client(app) {
                crate::bigtiny::kitty_specialists::ensure(app, &client).await;
            }
        }
        Err(e) => tracing::debug!("builtin MCP sync skipped: {e}"),
    }
}

/// Number of attempts (with a short backoff between) for the `list_servers`
/// call that gates every builtin sync. A single failure here used to give up
/// on the *entire* sync for the rest of the session (see `spawn`'s discarded
/// health-probe result) — retrying a few times covers the case where the
/// daemon has just barely finished binding.
const LIST_SERVERS_ATTEMPTS: u32 = 3;
const LIST_SERVERS_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

async fn list_servers_with_retry(client: &BigTinyClient, name: &str) -> Option<Vec<McpServer>> {
    for attempt in 1..=LIST_SERVERS_ATTEMPTS {
        match list_servers(client).await {
            Ok(rows) => return Some(rows),
            Err(e) if attempt < LIST_SERVERS_ATTEMPTS => {
                tracing::warn!(
                    "bigtiny mcp list failed while syncing {name} (attempt {attempt}/{LIST_SERVERS_ATTEMPTS}): {e}"
                );
                tokio::time::sleep(LIST_SERVERS_RETRY_DELAY).await;
            }
            Err(e) => {
                tracing::warn!(
                    "bigtiny mcp list failed while syncing {name}, giving up after {LIST_SERVERS_ATTEMPTS} attempts: {e}"
                );
            }
        }
    }
    None
}

/// What `upsert_builtin` should do, given the current BigTiny-side rows and
/// the desired spec. Split out as a pure function so the decision — in
/// particular "an already-matching row that never connected must still be
/// reconnected" — is unit-testable without a live daemon.
#[derive(Debug, Clone, PartialEq)]
enum SyncAction {
    Create,
    Patch {
        row_id: String,
        patch: Box<McpServerPatch>,
    },
    Connect {
        row_id: String,
    },
    Noop,
}

fn decide_sync_action(existing: &[McpServer], name: &str, desired: &McpServerSpec) -> SyncAction {
    let Some(row) = existing.iter().find(|s| s.name == name) else {
        return SyncAction::Create;
    };

    let changed = row.command.as_deref() != desired.command.as_deref()
        || row.args != desired.args
        || row.env != desired.env
        || row.enabled != desired.enabled
        // A row's transport (stdio vs. in_process vs. sse/streamable_http)
        // must be diffed too — previously it wasn't, so a spec whose
        // `command` also happened to change (e.g. a migration re-pointing
        // the same name at a new transport) would PATCH the command/args/
        // env/enabled fields while silently leaving the *old* transport in
        // place, since the patch below never set it either. `RETIRED_BUILTINS`
        // is the actual migration path for the one place this mattered
        // (the old `adaptive-pathway` stdio row), but a builtin ever
        // changing transport again without a name change should self-heal
        // here rather than repeat that gap.
        || row.transport != desired.transport
        // Without this, raising a builtin's timeout in a new release would
        // never reach an install that already has the row.
        || row.timeout_s != desired.timeout_s;

    if changed {
        SyncAction::Patch {
            row_id: row.id.clone(),
            patch: Box::new(McpServerPatch {
                command: desired.command.clone(),
                args: Some(desired.args.clone()),
                env: Some(desired.env.clone()),
                enabled: Some(desired.enabled),
                transport: Some(desired.transport.clone()),
                timeout_s: desired.timeout_s,
                ..Default::default()
            }),
        }
    } else if desired.enabled && row.status != "connected" {
        // The row already matches what we want, but it never actually
        // connected (e.g. a slow onefile self-extraction blew BigTiny's own
        // connect timeout during startup, or a previous best-effort
        // reconnect failed after an `env` change and was swallowed
        // server-side). A PATCH with no field changes wouldn't trigger
        // BigTiny to retry, so ask it to connect directly instead of leaving
        // the server dead for the rest of the session.
        SyncAction::Connect {
            row_id: row.id.clone(),
        }
    } else {
        SyncAction::Noop
    }
}

/// The keyring account holding the user's Firecrawl key.
pub const FIRECRAWL_KEY_ACCOUNT: &str = "firecrawl-search";

/// Confirms a freshly entered Firecrawl key before it is stored, through
/// Firecrawl's credit-usage call, which costs no credits. Fails open on
/// anything but a confirmed 401/403, like `validate_brave_api_key`.
pub async fn validate_firecrawl_api_key(api_key: &str) -> Result<(), String> {
    let resp = crate::util::http_client()
        .get("https://api.firecrawl.dev/v2/team/credit-usage")
        .bearer_auth(api_key)
        .header("Accept", "application/json")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await;
    match resp {
        Ok(r)
            if r.status() == reqwest::StatusCode::UNAUTHORIZED
                || r.status() == reqwest::StatusCode::FORBIDDEN =>
        {
            Err("Firecrawl rejected this API key — check that it was copied correctly and is still active.".to_string())
        }
        _ => Ok(()),
    }
}

/// Cheap round-trip against the same Brave endpoint `lean_web_search` itself
/// calls, used only to confirm a freshly-entered API key actually works
/// before storing it. Without this, a wrong/revoked/mistyped key still ends
/// up `configured: true` with a green Settings checkbox, and every
/// subsequent search silently comes back `AUTH_ERROR` — a confusing,
/// hard-to-diagnose dead end for something that could be caught immediately.
///
/// Fails open (`Ok`) on anything other than a confirmed 401/403: a transient
/// network hiccup during this one validation call must not block saving a
/// key that may well be fine.
pub async fn validate_brave_api_key(api_key: &str) -> Result<(), String> {
    let client = crate::util::http_client();
    let resp = client
        .get("https://api.search.brave.com/res/v1/llm/context")
        .query(&[("q", "kitty-mcp-key-validation"), ("count", "1")])
        .header("Accept", "application/json")
        .header("Accept-Encoding", "gzip")
        .header("X-Subscription-Token", api_key)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await;

    match resp {
        Ok(r)
            if r.status() == reqwest::StatusCode::UNAUTHORIZED
                || r.status() == reqwest::StatusCode::FORBIDDEN =>
        {
            Err("Brave rejected this API key (unauthorized) — check that it was copied correctly and is still active.".to_string())
        }
        _ => Ok(()),
    }
}

async fn upsert_builtin(
    client: &BigTinyClient,
    report: &mut SyncReport,
    name: &str,
    desired: &McpServerSpec,
) {
    // A name outside the contract is a registration the coverage test cannot
    // see and the daemon has no arm for — it would resolve to
    // `unknown in-process server: <name>` at connect time, on a user's machine.
    debug_assert!(
        REGISTERED_BUILTINS.contains(&name),
        "{name} is not in REGISTERED_BUILTINS; add it there (and give the daemon an arm) rather than registering a row nothing can connect"
    );
    let Some(existing) = list_servers_with_retry(client, name).await else {
        report.fail(name, "could not list MCP servers");
        return;
    };

    let result = match decide_sync_action(&existing, name, desired) {
        SyncAction::Create => match create_server(client, desired).await {
            Ok(id) if desired.enabled => connect_server(client, &id)
                .await
                .map_err(|e| format!("connect failed: {e}")),
            Ok(_) => Ok(()),
            Err(e) => Err(format!("create failed: {e}")),
        },
        SyncAction::Patch { row_id, patch } => update_server(client, &row_id, &patch)
            .await
            .map(|_| ())
            .map_err(|e| format!("update failed: {e}")),
        SyncAction::Connect { row_id } => connect_server(client, &row_id)
            .await
            .map_err(|e| format!("reconnect failed: {e}")),
        SyncAction::Noop => Ok(()),
    };
    if let Err(e) = result {
        tracing::warn!("bigtiny mcp {name}: {e}");
        report.fail(name, e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitty_web_gets_decider_env_only_when_a_web_check_is_on() {
        let mut d = crate::config::DeciderSettings::default();
        assert!(decider_web_env(&d, None).is_empty());
        d.url = "http://box:8080".into();
        let env: HashMap<_, _> = decider_web_env(&d, None).into_iter().collect();
        assert_eq!(env["KITTY_DECIDER_URL"], "http://box:8080");
        assert_eq!(env["KITTY_DECIDER_FEATURES"], "page_classify");
        assert!(!env.contains_key("KITTY_DECIDER_THRESHOLDS"));
        d.features.page_classify = false;
        assert!(decider_web_env(&d, None).is_empty());
    }

    /// The daemon's `mcp::builtin::BUILTIN_SERVERS`, mirrored.
    ///
    /// A literal rather than the real const because `src-tauri` does not link
    /// the daemon crate on desktop — it talks to it over HTTP. The Android
    /// target does link it, and asserts against the real thing below, so this
    /// mirror cannot rot silently in both places at once.
    const DAEMON_BUILTIN_SERVERS: [&str; 11] = [
        "kitty-tools",
        "kitty-web",
        "kitty-wasm",
        "pathway",
        "memorabilia",
        "specialists",
        "tidy",
        "schedule",
        "ssh",
        "plan",
        "google",
    ];

    #[test]
    fn a_toggle_fails_only_when_its_own_server_did_not_sync() {
        let mut report = SyncReport::default();
        report.fail("kitty-web", "connect failed");
        assert!(report.check("kitty-tools", "file tools").is_ok());
        let err = report.check("kitty-web", "web search").unwrap_err();
        assert!(err.contains("web search") && !err.contains("connect failed"));
    }

    #[test]
    fn a_server_cannot_take_a_name_kitty_uses() {
        for name in ["kitty-web", "Kitty-Tools", " research ", "bacon", "plan"] {
            assert!(check_name(name).is_err(), "{name}");
        }
        assert!(check_name("my-files").is_ok());
    }

    /// The test that would have caught `specialists` never being registered.
    ///
    /// The daemon side already had `every_advertised_builtin_actually_connects`,
    /// which proves each builtin connects *when asked*. Nothing checked that
    /// anything ever asked.
    #[test]
    fn registered_builtins_covers_the_daemons_builtin_servers() {
        for name in DAEMON_BUILTIN_SERVERS {
            assert!(
                REGISTERED_BUILTINS.contains(&name),
                "the daemon can host `{name}` but ensure_builtin_servers never registers it,                  so the model is never offered its tools"
            );
        }
    }

    /// ...and the reverse: a row Kitty registers that the daemon cannot host
    /// resolves to `unknown in-process server` and shows up as a permanently
    /// failing server.
    #[test]
    fn every_registered_builtin_is_one_the_daemon_can_host() {
        for name in REGISTERED_BUILTINS {
            assert!(
                DAEMON_BUILTIN_SERVERS.contains(name),
                "`{name}` is registered here but is not a daemon builtin"
            );
        }
    }

    /// The mirror above, checked against the daemon's real const. Read from
    /// the daemon's source rather than linked: desktop Kitty does not link the
    /// daemon crate at all, and an Android-only test (which can link it) never
    /// runs in CI, which has no device.
    #[test]
    fn the_mirrored_daemon_list_matches_the_real_one() {
        const SRC: &str = include_str!("../../../BigTinyV2/daemon/src/mcp/builtin.rs");
        let start = SRC
            .find("pub const BUILTIN_SERVERS")
            .expect("the daemon's BUILTIN_SERVERS const has moved or been renamed");
        let body = &SRC[start..];
        let open = body
            .find('[')
            .and_then(|i| body[i + 1..].find('[').map(|j| i + 1 + j));
        let open = open.expect("BUILTIN_SERVERS is no longer an array literal");
        let close = open + body[open..].find(']').unwrap();
        let mut actual: Vec<&str> = body[open + 1..close]
            .split(',')
            .map(|s| s.trim().trim_matches('"'))
            .filter(|s| !s.is_empty())
            .collect();
        let mut mirrored = DAEMON_BUILTIN_SERVERS.to_vec();
        mirrored.sort_unstable();
        actual.sort_unstable();
        assert_eq!(mirrored, actual, "DAEMON_BUILTIN_SERVERS has drifted");
    }

    fn spec(name: &str, command: &str, enabled: bool) -> McpServerSpec {
        McpServerSpec {
            timeout_s: None,
            name: name.to_string(),
            transport: "stdio".to_string(),
            command: Some(command.to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            enabled,
        }
    }

    /// A change to a builtin's timeout has to reach installs that already
    /// have the row, or the fix only helps people who install fresh.
    #[test]
    fn a_changed_timeout_triggers_a_patch_that_carries_it() {
        let existing = vec![row("kitty-wasm", "kitty-wasm", true, "connected")];
        let mut desired = spec("kitty-wasm", "kitty-wasm", true);
        desired.timeout_s = Some(600);

        match decide_sync_action(&existing, "kitty-wasm", &desired) {
            SyncAction::Patch { patch, .. } => assert_eq!(
                patch.timeout_s,
                Some(600),
                "the patch must carry the new timeout, not merely be triggered by it"
            ),
            other => panic!("expected a patch, got {other:?}"),
        }
    }

    /// ...and an unchanged one must not churn the row on every launch.
    #[test]
    fn a_matching_timeout_is_left_alone() {
        let mut existing_row = row("kitty-wasm", "kitty-wasm", true, "connected");
        existing_row.timeout_s = Some(600);
        let mut desired = spec("kitty-wasm", "kitty-wasm", true);
        desired.timeout_s = Some(600);

        assert!(matches!(
            decide_sync_action(&[existing_row], "kitty-wasm", &desired),
            SyncAction::Noop
        ));
    }

    fn row(name: &str, command: &str, enabled: bool, status: &str) -> McpServer {
        McpServer {
            timeout_s: None,
            id: format!("{name}-id"),
            name: name.to_string(),
            transport: "stdio".to_string(),
            command: Some(command.to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            enabled,
            status: status.to_string(),
            error_message: None,
        }
    }

    #[test]
    fn creates_when_no_row_exists() {
        let desired = spec("brave-mcp-search", "brave-mcp-search.exe", true);
        assert_eq!(
            decide_sync_action(&[], "brave-mcp-search", &desired),
            SyncAction::Create
        );
    }

    #[test]
    fn patches_when_a_field_differs() {
        let existing = vec![row("brave-mcp-search", "old-path.exe", true, "connected")];
        let desired = spec("brave-mcp-search", "new-path.exe", true);
        match decide_sync_action(&existing, "brave-mcp-search", &desired) {
            SyncAction::Patch { row_id, .. } => assert_eq!(row_id, "brave-mcp-search-id"),
            other => panic!("expected Patch, got {other:?}"),
        }
    }

    /// The bug this addendum fixes: a row that already matches `desired` in
    /// every field but never connected (BigTiny's own connect attempt failed
    /// or timed out) must still trigger a connect — a plain equality check
    /// would call this a no-op forever.
    #[test]
    fn reconnects_a_matching_but_unconnected_row_when_desired_is_enabled() {
        let existing = vec![row(
            "brave-mcp-search",
            "brave-mcp-search.exe",
            true,
            "error",
        )];
        let desired = spec("brave-mcp-search", "brave-mcp-search.exe", true);
        match decide_sync_action(&existing, "brave-mcp-search", &desired) {
            SyncAction::Connect { row_id } => assert_eq!(row_id, "brave-mcp-search-id"),
            other => panic!("expected Connect, got {other:?}"),
        }
    }

    #[test]
    fn does_not_reconnect_a_disconnected_row_when_desired_is_disabled() {
        let existing = vec![row(
            "brave-mcp-search",
            "brave-mcp-search.exe",
            false,
            "disconnected",
        )];
        let desired = spec("brave-mcp-search", "brave-mcp-search.exe", false);
        assert_eq!(
            decide_sync_action(&existing, "brave-mcp-search", &desired),
            SyncAction::Noop
        );
    }

    #[test]
    fn patches_when_only_transport_differs() {
        // A row that matches `desired` in command/args/env/enabled but was
        // registered under a different transport (e.g. a pre-existing
        // `adaptive-pathway` row migrated to a differently-shaped spec)
        // must still be diffed as changed -- and the patch must actually
        // carry the new transport, not just trigger without applying it.
        // `row()` defaults to `transport: "stdio"`, which is exactly the
        // old shape being migrated away from here.
        let existing_row = row("pathway", "pathway", true, "connected");
        let desired = McpServerSpec {
            timeout_s: None,
            name: "pathway".to_string(),
            transport: "in_process".to_string(),
            command: Some("pathway".to_string()),
            args: vec![],
            url: None,
            env: HashMap::new(),
            headers: HashMap::new(),
            enabled: true,
        };
        match decide_sync_action(&[existing_row], "pathway", &desired) {
            SyncAction::Patch { row_id, patch } => {
                assert_eq!(row_id, "pathway-id");
                assert_eq!(patch.transport.as_deref(), Some("in_process"));
            }
            other => panic!("expected Patch, got {other:?}"),
        }
    }

    #[test]
    fn is_a_noop_when_everything_already_matches_and_is_connected() {
        let existing = vec![row(
            "brave-mcp-search",
            "brave-mcp-search.exe",
            true,
            "connected",
        )];
        let desired = spec("brave-mcp-search", "brave-mcp-search.exe", true);
        assert_eq!(
            decide_sync_action(&existing, "brave-mcp-search", &desired),
            SyncAction::Noop
        );
    }
}

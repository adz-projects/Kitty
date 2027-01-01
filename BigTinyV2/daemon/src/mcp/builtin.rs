//! Registry of MCP servers compiled into this daemon binary, reachable only
//! via `TransportType::InProcess` (see that variant's doc comment).
//!
//! This exists for hosts that can't spawn a bundled tool-server binary as a
//! child process — Android forbids `exec()` of anything in an app-writable
//! directory, which rules out `kitty-tools`' stdio subprocess the way
//! desktop Kitty runs it (`src-tauri/src/bigtiny/mcp.rs::ensure_builtin_servers`
//! upserts a `stdio` row pointing at the bundled exe). An in-process host
//! instead upserts an `in_process` row whose `command` field is one of the
//! names below, and `mcp::manager::connect_server` routes it here instead of
//! through `MCPServerClient::connect`.
//!
//! Adding a new in-process server (`kitty-web`, `kitty-wasm`, ...) means
//! adding it as a dependency here and a new arm in `connect` — nothing in
//! `mcp::manager`, `mcp::client`, or the DB schema needs to change.

use std::collections::HashMap;
use std::sync::Arc;

use crate::error::MCPServerError;

use super::client::MCPServerClient;

/// Connects `name`'s in-process server under `server_id`, or an error if
/// `name` isn't a registered built-in — the in-process equivalent of a
/// stdio config pointing at a binary that doesn't exist on disk.
///
/// `pathway` is the odd one out: its recall path runs in-process directly
/// against the `PathwayEngine` (see `agent::loop_`'s `pathway_recall`), and
/// only its two *write* tools (`record`/`forget`) go through MCP — those are
/// choices the model makes, so they have to be callable as tools. It
/// therefore needs the engine handle `engine` carries, and returns a clean
/// error when pathway is configured off (`engine == None`) rather than
/// pretending to connect.
///
/// This used to have no `pathway` arm at all while
/// `src-tauri/src/bigtiny/mcp.rs::ensure_builtin_servers` upserted an
/// `in_process` row named `"pathway"` — the two sides disagreed, the row
/// resolved to `unknown in-process server: pathway`, and the model had no way
/// to correct a belief it knew was wrong. Do not re-remove it without also
/// removing that registration.
///
/// `env` is the row's environment, already merged with the per-app defaults
/// (`manager::scoped_env`) - exactly what a stdio child of the same row would
/// be spawned with. The `kitty-*` servers are handed it explicitly as their
/// `InProcessConfig`; they used to read this daemon's own process environment
/// instead, so every app's servers shared one set of settings and a changed
/// setting only arrived when the host process restarted. A row update now
/// reconnects the server (the normal update path), which rebuilds its config.
#[allow(clippy::too_many_arguments)]
pub async fn connect(
    name: &str,
    server_id: String,
    env: Option<&serde_json::Value>,
    engine: Option<Arc<adaptive_pathway::engine::PathwayEngine>>,
    memorabilia: Option<Arc<memorabilia::engine::Engine>>,
    orchestrator: Option<Arc<crate::agent::orchestrator::Orchestrator>>,
    pool: sqlx::SqlitePool,
) -> Result<MCPServerClient, MCPServerError> {
    let env = env_map(env);
    match name {
        "memorabilia" => {
            // Read-only lookup tools (memorabilia_search / memorabilia_read_item)
            // over the calling app's memory engine; the per-turn context
            // injection is a separate loop hook (see `agent::loop_`).
            let engine = memorabilia.ok_or_else(|| {
                MCPServerError::Generic(
                    "memorabilia MCP server requested but the memory engine is disabled"
                        .to_string(),
                )
            })?;
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                let server = memorabilia::mcp::MemorabiliaServer::new(engine);
                if let Err(e) = server.serve_in_process(stream).await {
                    tracing::error!("memorabilia in-process server exited with error: {e}");
                }
            })
            .await
        }
        "pathway" => {
            let engine = engine.ok_or_else(|| {
                MCPServerError::Generic(
                    "pathway MCP server requested but the behavioral-memory engine is disabled"
                        .to_string(),
                )
            })?;
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                // Empty session id: this connection is daemon-lifetime and
                // shared across concurrently-streaming sessions, so the
                // per-call session is injected into the tool arguments by
                // `agent::loop_`'s dispatch site instead. See
                // `PathwayServer::session_scope`.
                let server = adaptive_pathway::mcp::PathwayServer::new(engine, String::new());
                if let Err(e) = server.serve_in_process(stream).await {
                    tracing::error!("pathway in-process server exited with error: {e}");
                }
            })
            .await
        }
        "specialists" => {
            // The daemon's only MCP *server* role, and the one built-in that
            // reaches back into the daemon rather than out to a plugin crate:
            // it needs the orchestrator to run a delegate and the pool to
            // resolve which definition the calling app should get.
            //
            // `None` means the orchestrator was never attached — a host that
            // built an `MCPManager` without an `Agent`, i.e. a test. Refuse
            // rather than connecting a server whose only tool would fail on
            // every call.
            let orchestrator = orchestrator.ok_or_else(|| {
                MCPServerError::Generic(
                    "specialists MCP server requested but no orchestrator is attached".to_string(),
                )
            })?;
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                let server =
                    crate::specialists::server::SpecialistServer::new(pool, orchestrator);
                if let Err(e) = server.serve_in_process(stream).await {
                    tracing::error!("specialists in-process server exited with error: {e}");
                }
            })
            .await
        }
        "tidy" => {
            // `/tidy`'s proposal and reading tools (`crate::tidy::server`),
            // withheld from every chat that is not tidying.
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                let server = crate::tidy::server::TidyServer::new(pool);
                if let Err(e) = server.serve_in_process(stream).await {
                    tracing::error!("tidy in-process server exited with error: {e}");
                }
            })
            .await
        }
        "schedule" => {
            // `/schedule`'s proposal tool (`crate::schedule_draft`), withheld
            // from every chat that is not scheduling a task.
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                let server = crate::schedule_draft::ScheduleDraftServer::new(pool);
                if let Err(e) = server.serve_in_process(stream).await {
                    tracing::error!("schedule in-process server exited with error: {e}");
                }
            })
            .await
        }
        "plan" => {
            // The task plan tool (`crate::plan`): a model writes its steps
            // once and marks them done; the loop reminds it when it drifts.
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                let server = crate::plan::PlanServer::new(pool);
                if let Err(e) = server.serve_in_process(stream).await {
                    tracing::error!("plan in-process server exited with error: {e}");
                }
            })
            .await
        }
        "google" => {
            // Lists the Google tools; `agent::loop_` runs them
            // (`crate::google`).
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                let server = crate::google::tools::GoogleServer::new();
                if let Err(e) = server.serve_in_process(stream).await {
                    tracing::error!("google in-process server exited with error: {e}");
                }
            })
            .await
        }
        "ssh" => {
            // `/ssh`'s tools (`crate::ssh_draft`), withheld from every chat
            // that is not working on a server.
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                let server = crate::ssh_draft::SshDraftServer::new(pool);
                if let Err(e) = server.serve_in_process(stream).await {
                    tracing::error!("ssh in-process server exited with error: {e}");
                }
            })
            .await
        }
        "kitty-tools" => {
            let config = kitty_tools::InProcessConfig::from_map(&env);
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                if let Err(e) = kitty_tools::serve_in_process(stream, config).await {
                    tracing::error!("kitty-tools in-process server exited with error: {e}");
                }
            })
            .await
        }
        "kitty-web" => {
            let config = kitty_web::InProcessConfig::from_map(&env);
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                if let Err(e) = kitty_web::serve_in_process(stream, config).await {
                    tracing::error!("kitty-web in-process server exited with error: {e}");
                }
            })
            .await
        }
        "kitty-wasm" => {
            let config = kitty_wasm::InProcessConfig::from_map(&env);
            MCPServerClient::connect_in_process(server_id, |stream| async move {
                if let Err(e) = kitty_wasm::serve_in_process(stream, config).await {
                    tracing::error!("kitty-wasm in-process server exited with error: {e}");
                }
            })
            .await
        }
        other => Err(MCPServerError::Generic(format!(
            "unknown in-process server: {other}"
        ))),
    }
}

/// A row's env object as string pairs. Non-string values are rendered as
/// their JSON text rather than dropped, matching how a stdio child would
/// receive them.
fn env_map(env: Option<&serde_json::Value>) -> HashMap<String, String> {
    let Some(serde_json::Value::Object(map)) = env else {
        return HashMap::new();
    };
    map.iter()
        .map(|(key, value)| {
            let value = match value {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (key.clone(), value)
        })
        .collect()
}

/// Every registered built-in name, for callers that want to validate a
/// configured name before attempting a connect.
pub const BUILTIN_SERVERS: [&str; 11] = [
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

/// Tool names owned by the `pathway` server, which need the executing
/// session id injected into their arguments before dispatch
/// (`agent::loop_::run_single_tool`). Kept here next to the server that
/// provides them so a renamed tool can't silently stop being injected.
pub const PATHWAY_TOOLS: [&str; 2] = ["record", "forget"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rows_env_becomes_each_plugins_config() {
        let env = serde_json::json!({
            "KITTY_PLUGIN_HOME": "/apps/a/plugin-home",
            "KITTY_VIZ_ENABLED": "1",
            "BRAVE_API_KEY": "k",
            "KITTY_WASM_DATA_DIR": "/apps/a/wasm",
            "KITTY_DECIDER_URL": "http://box:8080",
            "KITTY_DECIDER_FEATURES": "page_classify",
        });
        let map = env_map(Some(&env));

        let tools = kitty_tools::InProcessConfig::from_map(&map);
        assert!(tools.viz_enabled);
        assert_eq!(
            tools.plugin_home.as_deref(),
            Some(std::path::Path::new("/apps/a/plugin-home"))
        );
        assert_eq!(
            kitty_web::InProcessConfig::from_map(&map).brave_api_key,
            "k"
        );
        // The decision model reaches kitty-web through the same row env.
        let web = kitty_web::InProcessConfig::from_map(&map);
        assert_eq!(web.decider_url, "http://box:8080");
        assert_eq!(web.decider_features, ["page_classify"]);
        assert_eq!(
            kitty_wasm::InProcessConfig::from_map(&map)
                .wasm_data_dir
                .as_deref(),
            Some(std::path::Path::new("/apps/a/wasm"))
        );

        // A row without the key has no Brave, whatever this process holds.
        assert!(kitty_web::InProcessConfig::from_map(&env_map(None))
            .brave_api_key
            .is_empty());
    }

    async fn test_pool() -> sqlx::SqlitePool {
        sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap()
    }

    async fn test_orchestrator() -> Arc<crate::agent::orchestrator::Orchestrator> {
        // Never attached to an `Agent`, which is exactly right for a connect
        // test: the server must come up and advertise its tools without one.
        Arc::new(crate::agent::orchestrator::Orchestrator::new(
            test_pool().await,
            1,
            0.25,
            vec![],
            300,
        ))
    }

    #[tokio::test]
    async fn connects_the_kitty_tools_builtin_and_lists_its_tools() {
        let client = connect(
            "kitty-tools",
            "test-kitty-tools".to_string(),
            None,
            None,
            None,
            None,
            test_pool().await,
        )
            .await
            .expect("kitty-tools in-process connect should succeed");

        assert_eq!(client.server_id(), "test-kitty-tools");
        // Spot-check a couple of always-on tools rather than pinning the
        // full 17/18-tool surface here (that's `kitty-tools`' own
        // `tests/protocol.rs::tool_surface_matches_env_gating`'s job) — this
        // test exists to prove the in-process wiring round-trips a real
        // `tools/list`, not to duplicate that pin.
        let names: Vec<&str> = client.tools().iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"lean_file_read"));
        // The scratchpad is off unless `KITTY_SCRATCHPAD_ENABLED` is set.
        assert!(!names.contains(&"lean_scratchpad_list"));
    }

    #[tokio::test]
    async fn unknown_builtin_name_is_a_clean_error_not_a_panic() {
        let result = connect(
            "no-such-server",
            "test".to_string(),
            None,
            None,
            None,
            None,
            test_pool().await,
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn connects_the_kitty_web_builtin_and_lists_its_tools() {
        let client = connect(
            "kitty-web",
            "test-kitty-web".to_string(),
            None,
            None,
            None,
            None,
            test_pool().await,
        )
            .await
            .expect("kitty-web in-process connect should succeed");
        let names: Vec<&str> = client.tools().iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"lean_web_search"));
        assert!(names.contains(&"lean_web_scrape"));
    }

    #[tokio::test]
    async fn connects_the_kitty_wasm_builtin_and_lists_its_tools() {
        let client = connect(
            "kitty-wasm",
            "test-kitty-wasm".to_string(),
            None,
            None,
            None,
            None,
            test_pool().await,
        )
            .await
            .expect("kitty-wasm in-process connect should succeed");
        let names: Vec<&str> = client.tools().iter().map(|t| t.name.as_str()).collect();
        // The name adaptive-pathway's learned routing is keyed on.
        assert!(names.contains(&"execute_math_python"));
    }

    #[tokio::test]
    async fn every_advertised_builtin_actually_connects() {
        // Guards against `BUILTIN_SERVERS` and `connect`'s match arms
        // drifting apart — a name listed but not wired would otherwise only
        // fail at runtime, on whatever host happened to configure it. This
        // is exactly how `pathway` stayed broken: `src-tauri` registered an
        // `in_process` row for it while `connect` had no arm.
        let engine = adaptive_pathway::engine::PathwayEngine::open_in_memory(
            adaptive_pathway::config::Config::default(),
        )
        .await
        .expect("in-memory pathway engine");
        let mem_engine = memorabilia::engine::Engine::open_at(
            "sqlite::memory:",
            memorabilia::config::Config::default(),
            Arc::new(memorabilia::traits::MockChat {
                response: serde_json::json!({}),
            }),
            Arc::new(memorabilia::embed::HashEmbedder::new(
                memorabilia::config::Config::default().embedding_dim,
            )),
        )
        .await
        .expect("in-memory memorabilia engine");
        let orchestrator = test_orchestrator().await;
        for name in BUILTIN_SERVERS {
            connect(
                name,
                format!("test-{name}"),
                None,
                Some(engine.clone()),
                Some(mem_engine.clone()),
                Some(orchestrator.clone()),
                test_pool().await,
            )
            .await
            .unwrap_or_else(|e| panic!("advertised builtin {name} failed to connect: {e}"));
        }
    }

    #[tokio::test]
    async fn the_memorabilia_server_advertises_its_lookup_tools() {
        let engine = memorabilia::engine::Engine::open_at(
            "sqlite::memory:",
            memorabilia::config::Config::default(),
            Arc::new(memorabilia::traits::MockChat {
                response: serde_json::json!({}),
            }),
            Arc::new(memorabilia::embed::HashEmbedder::new(
                memorabilia::config::Config::default().embedding_dim,
            )),
        )
        .await
        .expect("in-memory memorabilia engine");
        let client = connect(
            "memorabilia",
            "test-memorabilia".to_string(),
            None,
            None,
            Some(engine),
            None,
            test_pool().await,
        )
        .await
        .expect("memorabilia in-process connect should succeed");
        let names: Vec<&str> = client.tools().iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"memorabilia_search"));
        assert!(names.contains(&"memorabilia_read_item"));
    }

    #[tokio::test]
    async fn the_pathway_server_advertises_record_and_forget() {
        let engine = adaptive_pathway::engine::PathwayEngine::open_in_memory(
            adaptive_pathway::config::Config::default(),
        )
        .await
        .expect("in-memory pathway engine");
        let client = connect(
            "pathway",
            "test-pathway".to_string(),
            None,
            Some(engine),
            None,
            None,
            test_pool().await,
        )
            .await
            .expect("pathway in-process connect should succeed");
        let names: Vec<&str> = client.tools().iter().map(|t| t.name.as_str()).collect();
        for tool in PATHWAY_TOOLS {
            assert!(
                names.contains(&tool),
                "pathway must advertise {tool}; it's what lets the model correct its own memory"
            );
        }
    }

    #[tokio::test]
    async fn the_specialists_server_advertises_both_delegation_tools() {
        let client = connect(
            "specialists",
            "test-specialists".to_string(),
            None,
            None,
            None,
            Some(test_orchestrator().await),
            test_pool().await,
        )
        .await
        .expect("specialists in-process connect should succeed");
        let names: Vec<&str> = client.tools().iter().map(|t| t.name.as_str()).collect();
        for tool in crate::specialists::server::SESSION_SCOPED_TOOLS {
            assert!(
                names.contains(&tool),
                "specialists must advertise {tool}; it is how the model delegates at all"
            );
        }
    }

    /// Mirrors the pathway arm's contract: a built-in whose dependency is
    /// missing must refuse, not connect a server whose every call would fail.
    #[tokio::test]
    async fn specialists_fails_cleanly_without_an_orchestrator() {
        match connect(
            "specialists",
            "test-specialists-off".to_string(),
            None,
            None,
            None,
            None,
            test_pool().await,
        )
        .await
        {
            Ok(_) => panic!("specialists must not connect without an orchestrator"),
            Err(e) => assert!(e.to_string().contains("orchestrator"), "unexpected: {e}"),
        }
    }

    #[tokio::test]
    async fn pathway_fails_cleanly_when_the_engine_is_disabled() {
        // `engine == None` whenever behavioral memory is configured off. A
        // clean error is right; half-connecting a server whose tools would
        // then panic is not.
        match connect(
            "pathway",
            "test-pathway-off".to_string(),
            None,
            None,
            None,
            None,
            test_pool().await,
        )
        .await
        {
            Ok(_) => panic!("pathway must not connect without an engine"),
            Err(e) => assert!(e.to_string().contains("disabled"), "unexpected error: {e}"),
        }
    }
}

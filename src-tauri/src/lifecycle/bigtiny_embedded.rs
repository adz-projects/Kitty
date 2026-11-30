//! The BigTiny V2 daemon, hosted **inside** the app process (docs/ANDROID.md
//! D8, §2.1/§2.3). Android only.
//!
//! Android 10+ refuses to `exec()` anything in an app-writable directory, so
//! there is no daemon executable to spawn here and `externalBin` is empty in
//! `tauri.android.conf.json`. The daemon is linked in instead and started as a
//! library call.
//!
//! **The HTTP boundary is kept.** `bigtiny2::run` still binds a loopback
//! listener and Kitty still talks to it through `bigtiny::client`, exactly as
//! on desktop. Calling the daemon's internals directly would have been faster
//! in the narrow sense and would have forked every call site in `bigtiny/` into
//! two implementations — the streaming one especially. One wire protocol for
//! both platforms is worth a loopback hop.
//!
//! **That loopback is not private**, which is what D25 was written about: on
//! Android any app holding `INTERNET` can reach `127.0.0.1`. Under V1 this host
//! had to opt into protection by setting `require_secret`. V2 removed the
//! choice — `server::middleware::auth_middleware` denies every `/api/*` route
//! but `/api/health` unless the caller presents a key that resolves to a
//! registered app. So D25 is satisfied by construction now, and the field that
//! used to carry it is vestigial.
//!
//! **Kitty supplies the at-rest encryption key here, unlike on desktop** (#12).
//! A shared desktop daemon must own its key (see `bigtiny_v2`), and on Windows
//! it seals it with DPAPI. In-process there is exactly one app, and the
//! daemon's own fallback is a plaintext `encryption.key` beside the database,
//! so Kitty keeps the key in the AndroidKeyStore-backed SecretStore instead
//! and hands it over at start (see [`encryption_key`]).

use tauri::{AppHandle, Manager};

use crate::state::{DaemonHandle, ManagedProcess};

/// Start the daemon on a background task and return once it is listening and
/// Kitty has an app key for it.
///
/// Mirrors `bigtiny_v2::locate`'s contract — same `DaemonHandle`, same health
/// semantics — so everything downstream (`bigtiny::client`,
/// `sync_mcp_once_healthy`, the health loop) is identical on both platforms and
/// none of it needs to know which host it got.
///
/// Takes the same `SpawnSnapshot` that function does (its command/args are
/// simply unused here), so both hosts are configured from identical values.
pub async fn start(
    snap: &crate::lifecycle::bigtiny_env::SpawnSnapshot,
    tokenizer_path: &str,
) -> Result<DaemonHandle, String> {
    // Under V1 this was a daemon-wide shared secret. Under V2 it is the
    // bootstrap `registration_token`: it authorizes `POST /api/apps/register`
    // and nothing else, and regenerating it per launch is correct precisely
    // because it must not outlive the daemon that issued it. The durable
    // credential is the app key that registration returns, below.
    let registration_token = crate::lifecycle::bigtiny_proc::generate_secret();

    // Clear optional overrides that may remain in our own process env from a
    // previous embedded run before re-applying the fresh snapshot.
    for key in ["BIGTINY_MEMORY__BM25_THRESHOLD", "BIGTINY_ENCRYPTION_KEY"] {
        std::env::remove_var(key);
    }

    // Same variables the desktop host passes as child-process env. Here they go
    // on *our own* process, which is also how the in-process MCP servers
    // (`mcp::builtin`) receive their configuration: `connect` takes no env map,
    // so a linked server reads the host process environment.
    //
    // Safe to set at this point because any previous embedded daemon instance
    // has already been stopped via `stop_current` before `start` runs.
    //
    // The empty encryption key is dropped by `daemon_env` itself: V2 treats a
    // present-but-empty `BIGTINY_ENCRYPTION_KEY` as a malformed key and refuses
    // to start.
    for (key, value) in
        crate::lifecycle::bigtiny_env::daemon_env(&registration_token, "", snap, tokenizer_path)
    {
        std::env::set_var(key, value);
    }

    // The data dir must be named: unset, V2 falls back to
    // `dirs_home().join(".bigtiny-v2")` -- and bionic reports `HOME` as `/`, so
    // the daemon tried to create `/.bigtiny-v2` and died with `Read-only file
    // system (os error 30)` before it ever bound. Desktop never saw this
    // because the same function short-circuits to `%APPDATA%` on Windows.
    //
    // A *sibling* of V1's directory rather than the same one: V2's schema is not
    // V1's, and keeping `bigtiny/` untouched is what makes the frozen V1 crate a
    // real rollback path instead of a nominal one. This is the on-device half of
    // the fresh-start decision (D26c) -- provider keys are re-entered once.
    //
    // Set here rather than in `daemon_env` because that map is shared with the
    // desktop host, where the daemon deliberately owns its own location
    // (`%APPDATA%/BigTinyV2`) and may already be running for another frontend.
    let data_dir = crate::config::config_dir()
        .map(|d| d.join("bigtiny-v2"))
        .map_err(|e| format!("no writable app directory for the BigTiny data dir: {e}"))?;
    std::env::set_var(bigtiny2::discovery::DATA_DIR_ENV, data_dir.as_os_str());

    let mut config = bigtiny2::config::BigTinyConfig::default();
    bigtiny2::env_contract::apply_env_overrides(&mut config);

    let db_path = data_dir.join("bigtiny.db").to_string_lossy().into_owned();

    // Port 0 and wait to be told which one we got, rather than picking a free
    // port and racing the listener to bind it.
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let options = bigtiny2::RunOptions {
        host: "127.0.0.1".to_string(),
        port: 0,
        db_path,
        secret: Some(registration_token.clone()),
        // Vestigial in V2 — auth is unconditional. See this module's header.
        require_secret: true,
        data_dir: data_dir.to_string_lossy().into_owned(),
        // See this module's header.
        encryption_key: Some(encryption_key(&data_dir).await?),
        ready_tx: Some(ready_tx),
        shutdown: Some(shutdown_rx),
        // The idle-exit timer exists so a *shared* daemon can decide for itself
        // when no frontend needs it any more. In-process there is exactly one
        // frontend and it is us, so the daemon exiting under a live app would
        // be a bug, not a cleanup.
        idle_exit_mins: None,
    };

    let task = tauri::async_runtime::spawn(async move {
        if let Err(e) = bigtiny2::run(config, options).await {
            tracing::error!("embedded BigTiny daemon exited with error: {e}");
        }
    });

    // Bounded: a daemon that hasn't bound in 30s isn't going to, and the caller
    // needs an answer either way.
    let addr = tokio::time::timeout(std::time::Duration::from_secs(30), ready_rx)
        .await
        .map_err(|_| "embedded BigTiny daemon did not bind within 30s".to_string())?
        .map_err(|_| "embedded BigTiny daemon stopped before binding".to_string())?;
    let port = addr.port();
    tracing::info!(port, "embedded BigTiny daemon listening");

    // Health first, then registration: `/api/health` is the one route open
    // without a key, so it is what tells us the daemon is actually serving.
    // Registering against a listener that has bound but not finished coming up
    // would fail for a reason that has nothing to do with the credential.
    let client = crate::util::engine_http_client();
    let mut healthy = false;
    for _ in 0..60 {
        if crate::lifecycle::bigtiny_proc::probe_health(&client, port).await {
            healthy = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }

    // The durable half of the identity. Unlike the token above, this survives
    // both the daemon restarting and the app relaunching — it is stored in the
    // AndroidKeyStore via `config::providers::keyring`, and lives daemon-side
    // in `apps.key_hash`.
    let base_url = format!("http://127.0.0.1:{port}");
    let app_key =
        crate::lifecycle::bigtiny_app_key::ensure_app_key(&base_url, &registration_token).await?;

    Ok(DaemonHandle {
        // Nothing to kill: there is no child. `ManagedProcess::default()` is
        // `owned: false` with no handle, so the teardown path correctly does
        // nothing rather than trying to signal a process that doesn't exist.
        process: ManagedProcess::default(),
        port: Some(port),
        // What `bigtiny::client` sends as `X-API-Key` on every request.
        secret_key: Some(app_key),
        healthy,
        // In this process, so ours by construction.
        spawned_by_us: true,
        instance_id: None,
        daemon_version: Some(crate::lifecycle::engine_restart::BUNDLED_ENGINE.to_string()),
        shutdown_tx: Some(shutdown_tx),
        task: Some(task),
    })
}

/// Gracefully stop any running in-process daemon and wait for it to drain and
/// release SQLite/LiteRT handles before starting a replacement.
pub async fn stop_current(app: &AppHandle) {
    let (shutdown_tx, task) = {
        let state = app.state::<crate::state::AppState>();
        let mut handle = state.bigtiny.lock().unwrap();
        handle.port = None;
        handle.healthy = false;
        (handle.shutdown_tx.take(), handle.task.take())
    };
    crate::lifecycle::app_events::clear_background_guards();
    if let Some(tx) = shutdown_tx {
        let _ = tx.send(());
    }
    if let Some(task) = task {
        if tokio::time::timeout(std::time::Duration::from_secs(15), task)
            .await
            .is_err()
        {
            tracing::warn!("embedded BigTiny daemon did not exit within 15s during restart");
        }
    }
}

/// The SecretStore account holding the daemon's at-rest key.
const ENCRYPTION_KEY_ACCOUNT: &str = "bigtiny-v2-encryption-key";

/// The daemon's at-rest key, kept sealed in the SecretStore (#12).
///
/// An install from before this adopts the key the daemon generated for
/// itself, so the provider keys it already encrypted still decrypt, and the
/// plaintext file is removed once the sealed copy reads back. A fresh
/// install gets a new random key.
async fn encryption_key(data_dir: &std::path::Path) -> Result<String, String> {
    use crate::config::providers::{get_secret_checked, set_secret_async};
    let file = data_dir.join("encryption.key");
    let on_disk = match std::fs::read_to_string(&file) {
        Ok(s) => Some(s.trim().to_string()).filter(|k| !k.is_empty()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("could not read {}: {e}", file.display())),
    };
    if let Some(sealed) = get_secret_checked(ENCRYPTION_KEY_ACCOUNT).await? {
        match on_disk {
            Some(plain) if plain == sealed => remove_plaintext_key(&file),
            // Different keys should not happen; keep the file rather than
            // destroy the only copy of whatever it encrypted.
            Some(_) => tracing::warn!(
                "{} differs from the sealed key; leaving it in place",
                file.display()
            ),
            None => {}
        }
        return Ok(sealed);
    }
    let key = on_disk.unwrap_or_else(fresh_key);
    set_secret_async(ENCRYPTION_KEY_ACCOUNT, &key).await?;
    if get_secret_checked(ENCRYPTION_KEY_ACCOUNT).await?.as_deref() == Some(key.as_str()) {
        remove_plaintext_key(&file);
    }
    Ok(key)
}

fn remove_plaintext_key(file: &std::path::Path) {
    match std::fs::remove_file(file) {
        Ok(()) => tracing::info!("moved the engine's encryption key into the keystore"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("could not remove {}: {e}", file.display()),
    }
}

/// 32 random bytes, hex-encoded, as the daemon takes its key.
fn fresh_key() -> String {
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

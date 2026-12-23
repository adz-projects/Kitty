//! An isolated profile for a debug build, so a dev run never touches the
//! installed Kitty's data.
//!
//! Set `KITTY_DEV_PROFILE` to a folder and a **debug** build (`pnpm tauri
//! dev`) keeps everything it would write in that folder instead:
//!
//! - `<profile>/Kitty/` is Kitty's config folder (`config::config_dir`).
//! - `<profile>/Documents/Kitty/` holds the chats' own folders, unless
//!   Settings names a folder (`commands::session::base_for`).
//! - `<profile>/models/` is the models folder (`config::models_dir`). LiteRT
//!   writes its caches next to a model, so a shared folder would not be
//!   isolated.
//! - `<profile>/BigTinyV2/` is the engine's data folder (`BIGTINYV2_DATA_DIR`,
//!   set here before anything reads it): its handshake, lock, chats, and each
//!   app's memory databases. Kitty therefore spawns an engine of its own and
//!   never attaches to the installed one.
//! - Secrets go to the Credential Manager service `kitty-dev`, not `kitty`.
//!   A provider key missing there is read, never written, from `kitty`, so
//!   the dev run can use the providers already set up. The engine app key is
//!   never read from `kitty`: it belongs to the installed engine.
//! - The overnight wake task, the autostart entry and the old `goose-overlay`
//!   secret migration are left alone: each is one machine-wide setting the
//!   installed Kitty owns.
//!
//! Run the dev build with its own identifier too
//! (`--config src-tauri/tauri.dev-profile.conf.json`), so its WebView2 data
//! and single-instance lock are separate from the installed app's.
//!
//! A release build ignores the variable.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const ENV: &str = "KITTY_DEV_PROFILE";

/// Credential Manager service a dev profile writes to.
#[cfg(not(target_os = "android"))]
pub const KEYRING_SERVICE: &str = "kitty-dev";

static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();

/// The profile folder, when a debug desktop build was given one.
pub fn dir() -> Option<&'static Path> {
    DIR.get_or_init(|| {
        if !cfg!(debug_assertions) || cfg!(target_os = "android") {
            return None;
        }
        std::env::var_os(ENV)
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
    })
    .as_deref()
}

pub fn active() -> bool {
    dir().is_some()
}

/// Point the engine at the profile's own data folder. Call first thing in
/// `run()`, before any thread starts and before anything resolves the
/// engine's paths. Overrides an inherited `BIGTINYV2_DATA_DIR`, so a stale
/// variable cannot point the dev run at real data.
pub fn init() {
    let Some(dir) = dir() else {
        return;
    };
    let engine = dir.join("BigTinyV2");
    let _ = std::fs::create_dir_all(&engine);
    std::env::set_var(bigtiny2_client::paths::DATA_DIR_ENV, &engine);
}

/// The startup log line naming where this profile keeps its data.
pub fn describe() -> Option<String> {
    dir().map(|d| {
        format!(
            "dev profile at {} (engine data, config and secrets isolated)",
            d.display()
        )
    })
}

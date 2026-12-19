//! App config + theming commands.

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::config::{self, Config};
#[cfg(desktop)]
use crate::hotkey;
use crate::state::AppState;

/// Read the current app config.
#[tauri::command]
pub fn get_config(state: tauri::State<'_, AppState>) -> Result<Config, String> {
    Ok(state.config.lock().unwrap().clone())
}

/// One-time notice for the corrupt-config recovery path. Returns `None` when
/// config loaded fine; a user-facing message (naming the backup copy) when
/// `config.json` failed to parse at startup and settings were reset to
/// defaults — surfaced so the frontend can tell the user their saved settings
/// weren't silently discarded (they were backed up).
#[tauri::command]
pub fn get_config_recovery_notice(
    state: tauri::State<'_, AppState>,
) -> Result<Option<String>, String> {
    Ok(state
        .config_recovered
        .lock()
        .unwrap()
        .as_ref()
        .map(|backup| {
            format!(
                "Kitty couldn't read its saved settings, so it reset them to defaults. \
             Your original settings were backed up to \"{backup}\" — restore anything \
             you want from there.",
            )
        }))
}

/// Replace + persist the app config. Re-registers the hotkey if it changed.
#[tauri::command]
pub async fn set_config(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    config: Config,
) -> Result<(), String> {
    commit(app, state, |_| Ok(config)).await
}

/// Merge `patch` (RFC 7396) into the current config and persist it (#73).
/// Settings pages send only the fields they changed, so a page opened before
/// some other write can no longer put that write back.
#[tauri::command]
pub async fn patch_config(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    patch: serde_json::Value,
) -> Result<(), String> {
    commit(app, state, |cur| config::patched(cur, &patch)).await
}

/// Swap in the config `build` makes from the current one - under the lock,
/// so nothing written in between is lost - save it, and apply what changed.
async fn commit(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    build: impl FnOnce(&Config) -> Result<Config, String>,
) -> Result<(), String> {
    // Consumed only by the desktop-only re-registration below.
    #[cfg_attr(not(desktop), allow(unused_variables))]
    let (config, previous, hotkey_changed, engine_changed) = {
        let mut cur = state.config.lock().unwrap();
        let mut config = build(&cur)?;
        let hotkey_changed = cur.hotkeys != config.hotkeys
            || cur.clipboard_hotkey != config.clipboard_hotkey
            || cur.open_window_hotkey != config.open_window_hotkey;
        // Compared against the *previous* config, before it's overwritten:
        // spawn-time settings reach the daemon only when it starts.
        let engine_changed = crate::lifecycle::engine_restart::needs_restart(&cur, &config);
        // A new chats base: remember the old one, so chats still in it stay
        // Kitty's own (see `Config::chats_roots_history`).
        if cur.default_context_folder != config.default_context_folder {
            let old = crate::commands::base_for(cur.default_context_folder.clone())
                .to_string_lossy()
                .into_owned();
            if !config.chats_roots_history.contains(&old) {
                config.chats_roots_history.push(old);
            }
        }
        let previous = std::mem::replace(&mut *cur, config.clone());
        (config, previous, hotkey_changed, engine_changed)
    };

    // Both I/O chunks (disk save + hotkey re-register) run on a blocking
    // thread — off the async worker, and with the config Mutex already
    // released.
    let config_for_save = config.clone();
    let save_result = tokio::task::spawn_blocking(move || config::save(&config_for_save))
        .await
        .map_err(|e| format!("save task panicked: {e}"))?;
    if let Err(e) = save_result {
        // Roll the in-memory swap back: the app must keep running on the
        // config that's actually on disk. A failed save that leaves the two
        // diverged means the user keeps editing settings that vanish on the
        // next launch, with no error pointing at why.
        tracing::error!("failed to save config: {e}");
        *state.config.lock().unwrap() = previous;
        return Err("Could not save settings to disk.".to_string());
    }

    // Let every window re-apply theme/background from the new config.
    let _ = app.emit("theme://changed", ());

    // Restart the daemon if a load-time engine setting moved — immediately
    // when idle, queued behind an in-flight generation otherwise. Deliberately
    // after the disk save: a restart that races the save would reload the old
    // values.
    if engine_changed {
        crate::lifecycle::engine_restart::schedule(&app);
    }

    // Where the shell's reads may look is part of the approval policy the
    // engine applies itself: send it again at once.
    if previous.shell_read_scope != config.shell_read_scope {
        let app2 = app.clone();
        tauri::async_runtime::spawn(async move {
            crate::lifecycle::app_events::apply_approval_policy(&app2).await;
        });
    }

    // `set_config` itself stays available on every platform — only the
    // re-registration is desktop-only, since Android has no OS-wide shortcut
    // to register (docs/ANDROID.md D23). The hotkey config fields still
    // round-trip so a config.json moves between platforms unchanged.
    #[cfg(desktop)]
    if hotkey_changed {
        let hotkeys = config.hotkeys.clone();
        let clipboard_hotkey = config.clipboard_hotkey.clone();
        let open_window_hotkey = config.open_window_hotkey.clone();
        let app2 = app.clone();
        let result = tokio::task::spawn_blocking(move || {
            hotkey::register(
                &app2,
                &hotkeys,
                clipboard_hotkey.as_deref(),
                open_window_hotkey.as_deref(),
            )
        })
        .await
        .map_err(|e| format!("hotkey re-register task panicked: {e}"))?;
        if let Err(e) = result {
            tracing::error!("re-register hotkey failed: {e}");
            return Err("Saved, but a new hotkey could not be registered.".into());
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct ThemeList {
    pub builtins: Vec<String>,
    pub user: Vec<String>,
}

/// Built-in theme names plus any user `.css` files in the themes folder.
#[tauri::command]
pub fn list_themes() -> Result<ThemeList, String> {
    let dir = config::themes_dir().map_err(|e| e.to_string())?;
    let mut user = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.to_ascii_lowercase().ends_with(".css") {
                user.push(name);
            }
        }
    }
    user.sort();
    Ok(ThemeList {
        builtins: vec!["light".into(), "dark".into()],
        user,
    })
}

/// Read a user theme's CSS text by filename (must live in the themes folder).
#[tauri::command]
pub fn read_user_theme(name: String) -> Result<String, String> {
    // Guard against path traversal — filename only.
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("invalid theme name".into());
    }
    let path = config::themes_dir().map_err(|e| e.to_string())?.join(&name);
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("could not read theme {name}: {e}"))?;
    // Strip a leading UTF-8 BOM, which would otherwise break the first CSS rule.
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

/// Open the user themes folder in the file explorer.
#[tauri::command]
pub fn open_themes_folder(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let dir = config::themes_dir().map_err(|e| e.to_string())?;
    app.opener()
        .open_path(dir.to_string_lossy().to_string(), None::<&str>)
        .map_err(|e| e.to_string())
}

/// Pick a `.css` file via the native file picker and install it into the
/// user themes folder (`config::themes_dir()`). Returns the installed filename,
/// or `None` if the user cancelled.
#[tauri::command]
pub async fn import_user_theme(app: AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;

    let (tx, rx) = tokio::sync::oneshot::channel();
    #[cfg_attr(target_os = "android", allow(unused_mut))]
    let mut dialog = app.dialog().file();
    #[cfg(not(target_os = "android"))]
    {
        dialog = dialog.add_filter("CSS theme", &["css"]);
    }
    dialog.pick_file(move |picked| {
        let _ = tx.send(picked);
    });
    let Some(picked) = rx
        .await
        .map_err(|_| "theme picker closed unexpectedly".to_string())?
    else {
        return Ok(None);
    };

    let themes_dir = config::themes_dir().map_err(|e| e.to_string())?;
    let chosen_str = picked.to_string();

    let (staged_path, raw_name) = tokio::task::spawn_blocking(
        move || -> Result<(std::path::PathBuf, String), String> {
            #[cfg(target_os = "android")]
            if crate::android::documents::is_content_uri(&chosen_str) {
                let stage_dir = config::themes_dir()
                    .map_err(|e| e.to_string())?
                    .join(".importing");
                let copied = crate::android::attachments::copy_into(
                    &chosen_str,
                    &stage_dir.to_string_lossy(),
                )?;
                return Ok((std::path::PathBuf::from(copied.path), copied.name));
            }
            let src = std::path::PathBuf::from(&chosen_str);
            let name = src
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "custom-theme.css".to_string());
            Ok((src, name))
        },
    )
    .await
    .map_err(|e| format!("theme import task panicked: {e}"))??;

    let clean_name = normalize_theme_filename(&raw_name);
    if !raw_name.to_ascii_lowercase().ends_with(".css") {
        #[cfg(target_os = "android")]
        if crate::android::documents::is_content_uri(&picked.to_string()) {
            let _ = std::fs::remove_file(&staged_path);
        }
        return Err("Please select a .css theme file.".to_string());
    }

    let dest = themes_dir.join(&clean_name);
    let staged_is_temp = staged_path.parent().is_some_and(|p| p.ends_with(".importing"));
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let css = std::fs::read_to_string(&staged_path)
            .map_err(|e| format!("could not read the chosen CSS file: {e}"))?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&dest, css).map_err(|e| format!("could not save theme: {e}"))?;
        if staged_is_temp {
            let _ = std::fs::remove_file(&staged_path);
            if let Some(parent) = staged_path.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("theme write task panicked: {e}"))??;

    let _ = app.emit("theme://changed", ());
    Ok(Some(clean_name))
}

fn normalize_theme_filename(raw: &str) -> String {
    let base: String = raw
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = base.trim().trim_matches('.');
    if trimmed.is_empty() {
        "custom-theme.css".to_string()
    } else if trimmed.to_ascii_lowercase().ends_with(".css") {
        trimmed.to_string()
    } else {
        format!("{trimmed}.css")
    }
}

//! Sync Android system status and navigation bar icon contrast with Kitty's
//! active light/dark theme (`KittyPlugin.setSystemBarsAppearance`).

use serde::Serialize;

use super::handle;

#[derive(Serialize)]
struct SystemBarsArgs {
    light: bool,
}

#[derive(serde::Deserialize)]
struct FontScaleResult {
    scale: f32,
}

/// Update status bar and navigation bar light/dark icon contrast on Android.
/// Best-effort: logs at debug level if the native plugin is unavailable.
pub fn set_appearance(light: bool) {
    let Ok(h) = handle() else { return };
    if let Err(e) = h.run_mobile_plugin::<serde_json::Value>(
        "setSystemBarsAppearance",
        SystemBarsArgs { light },
    ) {
        tracing::debug!("system bars appearance update failed: {e}");
    }
}

/// Read the OS accessibility text scale (`Configuration.fontScale`), clamped to
/// `[0.75, 2.0]` so extreme system sizes stay usable inside mobile Chrome.
pub fn font_scale() -> f32 {
    let Ok(h) = handle() else { return 1.0 };
    match h.run_mobile_plugin::<FontScaleResult>("getFontScale", ()) {
        Ok(res) if res.scale.is_finite() => res.scale.clamp(0.75, 2.0),
        Ok(_) => 1.0,
        Err(e) => {
            tracing::debug!("reading Android font scale failed: {e}");
            1.0
        }
    }
}

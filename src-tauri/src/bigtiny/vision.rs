//! Discovering, remembering, and confirming whether each model accepts images.
//!
//! Kitty decided this from the model *name* — a 24-entry regex table in
//! `src/lib/vision_models.ts` whose own header admits "the backend exposes no
//! reliable per-model capability signal for this". Two failure modes followed
//! from that: a self-hosted or renamed vision model had its image affordances
//! hidden with no recourse except a manual override, and a text-only model
//! with a vision-ish name offered an attach button that produced a failed
//! turn.
//!
//! The signal was in fact already there, in responses Kitty was already
//! fetching. Ollama's `POST /api/show` — the very call `context_window` makes
//! for the context length — returns a `capabilities` array; OpenRouter's model
//! list carries `architecture.input_modalities`, which the catalog parser
//! simply dropped. The `qwen3.6` entry in `vision_models.ts` documents someone
//! reading that array by hand and hardcoding the answer, which is the clearest
//! possible sign this belonged in code.
//!
//! **Deliberately mirrors `bigtiny::context_window`**, which mirrors
//! `bigtiny::effort`: same `provider\0model` key, same first-turn
//! confirmation, same write-only-when-changed rule, same ride on
//! `AppState::effort_confirmed_sessions` so a turn pays for at most one
//! confirmation pass across all three.
//!
//! Resolution order, highest first:
//!   1. The profile's `supports_vision` flag when set — the user ticked it, so
//!      it wins.
//!   2. The remembered verdict for this exact provider+model.
//!   3. Live discovery (below).
//!   4. Nothing — the frontend falls back to name-pattern detection.
//!
//! Note step 2/3 may answer a definite **false**, and that is allowed to turn
//! image affordances off for a model the name patterns match. A provider that
//! reports its own capabilities is better evidence than a regex over its name,
//! and the whole point is to stop wasting turns on attachments that cannot
//! work. The manual flag still only ever widens.

use tauri::{AppHandle, Manager};

use crate::config::Config;
use crate::state::AppState;

/// Cache key, identical in shape to `context_window::model_key` and
/// `effort::effort_cache_key`: the same model id behind two endpoints can
/// genuinely differ, since a self-hosted build may or may not have the
/// projector weights the hosted one ships with.
fn model_key(provider_id: &str, model: &str) -> String {
    format!("{provider_id}\u{0}{model}")
}

/// One card's `(provider_type, base_url, model, explicit)`, from a config
/// snapshot. Split out so the config lock is never held across an `await` —
/// same reason as its twin in `context_window`, and like it, keyed by the
/// chat's own card rather than the default one.
fn card(cfg: &Config, card_id: &str) -> Option<(String, String, String, bool)> {
    let p = cfg.card(card_id)?;
    Some((
        p.provider_type.clone(),
        p.base_url.clone(),
        p.model().to_string(),
        p.supports_vision,
    ))
}

/// Live lookup for one provider+model. Best-effort: every source answers
/// `None` rather than erroring, because an undiscoverable capability is not a
/// failure — it just leaves the frontend on name-pattern detection.
async fn discover(
    app: &AppHandle,
    provider_type: &str,
    base_url: &str,
    model: &str,
) -> Option<bool> {
    if model.trim().is_empty() {
        return None;
    }
    match provider_type {
        "ollama" => crate::commands::ollama_accepts_images(base_url.to_string(), model.to_string())
            .await
            .ok()
            .flatten(),
        // The server's own `/models` listing first (llama-server reports
        // `input_modalities` and `capabilities`). A hosted API that lists bare
        // ids falls back to the catalog; a server the user runs never does,
        // since its build may lack the projector the hosted one ships with.
        "custom_openai" => {
            match crate::commands::custom_openai_accepts_images(base_url, model).await {
                Some(found) => Some(found),
                None if crate::config::providers::catalog_window_applies(
                    provider_type,
                    base_url,
                ) =>
                {
                    catalog_accepts_images(app, model).await
                }
                None => None,
            }
        }
        // Hosted providers go through the OpenRouter catalog, the app's
        // existing universal capability source — already cached in `AppState`.
        _ => catalog_accepts_images(app, model).await,
    }
}

/// Catalog lookup via `match_in_catalog`, not id equality — the same
/// distinction `context_window::catalog_context_length` documents: a direct
/// Anthropic profile on `claude-sonnet-4-20250514` has to resolve against the
/// catalog's `anthropic/claude-sonnet-4`, which needs the vendor-prefix,
/// case, and `-YYYYMMDD`-suffix normalization that function does.
async fn catalog_accepts_images(app: &AppHandle, model: &str) -> Option<bool> {
    let state = app.state::<AppState>();
    crate::openrouter::catalog::ensure_catalog_fresh(&state).await;
    let guard = state.openrouter_catalog.lock().unwrap();
    let catalog = guard.as_ref()?;
    crate::openrouter::catalog::match_in_catalog(model, &catalog.entries)
        .and_then(|e| e.accepts_images)
}

/// Discover one card's vision support once and remember it.
///
/// Skipped entirely when the profile already carries `supports_vision` — that
/// is a deliberate override and discovery must not second-guess it.
pub async fn ensure_vision_cached(app: &AppHandle, card_id: &str) {
    let snapshot = {
        let state = app.state::<AppState>();
        let cfg = state.config.lock().unwrap();
        card(&cfg, card_id)
    };
    let Some((provider_type, base_url, model, explicit)) = snapshot else {
        return;
    };
    if explicit {
        return;
    }
    let key = model_key(card_id, &model);
    {
        let state = app.state::<AppState>();
        let cfg = state.config.lock().unwrap();
        if cfg.model_vision.contains_key(&key) {
            return;
        }
    }

    let Some(found) = discover(app, &provider_type, &base_url, &model).await else {
        // Not memoized as "unknown", for the same reason `context_window`
        // does not memoize a miss: the usual cause is transient (the local
        // server is down, the catalog fetch failed), and retrying next turn
        // costs one map lookup.
        tracing::debug!(card_id, model, "no vision capability discovered");
        return;
    };

    let state = app.state::<AppState>();
    let mut cfg = state.config.lock().unwrap();
    cfg.model_vision.insert(key, found);
    if let Err(e) = crate::config::save(&cfg) {
        tracing::warn!("failed to persist discovered vision capability: {e}");
    }
    tracing::info!(card_id, model, found, "discovered model vision support");
}

/// Discover every setup's vision support in the background, so a setup saved
/// before discovery existed (or whose server was down then) is right before
/// its first chat, not only after. A card with a remembered verdict costs one
/// map lookup; a found verdict is saved, which tells every window to refresh.
pub fn spawn_discover_all(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let ids: Vec<String> = {
            let state = app.state::<AppState>();
            let cfg = state.config.lock().unwrap();
            cfg.cards().into_iter().map(|c| c.id).collect()
        };
        for id in ids {
            ensure_vision_cached(&app, &id).await;
        }
    });
}

/// The verdict for one profile, read from an already-taken `Config` snapshot.
///
/// Takes the config rather than the `AppHandle` because its caller
/// (`provider_views`) is building a list and already holds a clone — a
/// per-entry `state.config.lock()` there would be both wasteful and, since
/// that function awaits between entries, a lock-across-await hazard.
pub fn vision_for_profile(
    cfg: &crate::config::Config,
    profile: &crate::config::providers::ProviderProfile,
) -> Option<bool> {
    if profile.supports_vision {
        return Some(true);
    }
    let model = profile.models.first()?;
    cfg.model_vision
        .get(&model_key(&profile.id, model))
        .copied()
}

/// First-turn confirmation for the chat's own card, called from `send_prompt`
/// alongside `effort::confirm_model_effort` and
/// `context_window::confirm_model_context_length`.
///
/// Unlike those two there is nothing to push to the daemon — the daemon does
/// not gate on vision; Kitty's own UI does. So this only has to make sure the
/// verdict is discovered and cached before the user reaches for an attach
/// button.
pub async fn confirm_model_vision(app: &AppHandle, session_id: &str) {
    let Some((card_id, _)) = crate::bigtiny::effort::resolve_session_card(app, session_id).await
    else {
        return;
    };
    ensure_vision_cached(app, &card_id).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(id: &str, model: &str) -> crate::config::providers::ProviderProfile {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "provider_type": "openrouter", "base_url": "", "models": [model],
        }))
        .unwrap()
    }

    /// Default card `a`, and a chat pinned to card `b` on a different model.
    fn two_cards() -> Config {
        let mut providers = vec![profile("a", "small-model"), profile("b", "big-model")];
        crate::config::providers::upgrade_to_model_lists(&mut providers);
        let mut cfg = Config {
            providers,
            active_provider_id: Some("a".into()),
            setups_migrated: false,
            ..Config::default()
        };
        crate::config::providers::migrate_to_setups(&mut cfg);
        cfg
    }

    /// Same NUL-separated shape as its two siblings, including the collision
    /// case a plain concatenation would get wrong.
    #[test]
    fn the_key_separates_the_same_model_on_different_providers() {
        assert_ne!(
            model_key("prof_hosted", "qwen3.6-27b"),
            model_key("prof_selfhosted", "qwen3.6-27b")
        );
        assert_ne!(model_key("a", "bc"), model_key("ab", "c"));
    }

    /// A chat on card `b` gets `b`'s verdict, not the default card's.
    #[test]
    fn a_chat_resolves_against_its_own_card() {
        let mut cfg = two_cards();
        cfg.model_vision
            .insert(model_key("a", "small-model"), false);
        cfg.model_vision.insert(model_key("b", "big-model"), true);
        assert_eq!(card(&cfg, "b").map(|c| c.2), Some("big-model".to_string()));
        assert_eq!(
            vision_for_profile(&cfg, &cfg.card("b").unwrap()),
            Some(true)
        );
        assert_eq!(
            vision_for_profile(&cfg, &cfg.card("a").unwrap()),
            Some(false)
        );
    }

    #[test]
    fn the_manual_flag_is_read_from_the_chats_card() {
        let mut cfg = two_cards();
        cfg.providers[1].vision_models = vec!["big-model".into()];
        assert_eq!(card(&cfg, "b").map(|c| c.3), Some(true));
        assert_eq!(card(&cfg, "a").map(|c| c.3), Some(false));
        assert!(card(&cfg, "missing").is_none());
    }
}

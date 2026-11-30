//! The summarizer model: which model Kitty's chat compaction and chat titles
//! run on. Relayed per app to the engine (`/api/apps/me/summarizer-model`,
//! `lifecycle::summarizer::apply_summarizer_model`). Both platforms.
//!
//! - `Local` (the default): the local model (LFM3 on Windows), else the
//!   chat's own model. On Android, where no local model runs, that is the
//!   chat's own model.
//! - `Chat`: the chat's own model, keeping the computer's CPU and GPU free.
//! - `Provider`: any model a provider lists, like the memory learning model.
//!   It is synced to the engine as a provider row of its own (its *card*, id
//!   [`SUMMARIZER_CARD_ID`]), never offered to chats or specialists. Every
//!   chat's history then goes to that provider to be summarized, which the
//!   setting says.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::debate::DebateSeat;
use super::ProviderProfile;
use crate::config::Config;

/// The card id of a chosen summarizer model.
pub const SUMMARIZER_CARD_ID: &str = "summarizer-model";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SummarizerModelSetting {
    /// The local model, else the chat's own model.
    #[default]
    Local,
    /// The chat's own model first; the local model only if that fails.
    Chat,
    /// A model one of the user's providers lists.
    Provider { provider_id: String, model: String },
}

impl Config {
    /// The chosen summarizer model's card, when the choice is a provider
    /// model whose provider still exists (usable or not).
    pub fn summarizer_card(&self) -> Option<ProviderProfile> {
        let SummarizerModelSetting::Provider { provider_id, model } = &self.summarizer_model else {
            return None;
        };
        let p = self.providers.iter().find(|p| &p.id == provider_id)?;
        let mut card = DebateSeat {
            id: SUMMARIZER_CARD_ID.into(),
            name: "Summarizer".into(),
            provider_id: provider_id.clone(),
            model: model.clone(),
        }
        .card(p);
        card.id = SUMMARIZER_CARD_ID.into();
        Some(card)
    }

    /// The document the engine should hold for this app. A provider choice
    /// whose card cannot be used (provider gone, model no longer listed) is
    /// relayed as `local`, so summarizing never points at a missing row.
    pub fn summarizer_model_desired(&self) -> Value {
        match &self.summarizer_model {
            SummarizerModelSetting::Local => json!({"kind": "local"}),
            SummarizerModelSetting::Chat => json!({"kind": "chat"}),
            SummarizerModelSetting::Provider { model, .. } => match self.summarizer_card() {
                Some(card) if card.is_usable() => json!({
                    "kind": "provider",
                    "provider_id": SUMMARIZER_CARD_ID,
                    "model": model,
                }),
                _ => json!({"kind": "local"}),
            },
        }
    }
}

/// Check a choice against `cfg`: a provider choice must name a provider that
/// lists the model.
pub fn validate(cfg: &Config, choice: &SummarizerModelSetting) -> Result<(), String> {
    if let SummarizerModelSetting::Provider { provider_id, model } = choice {
        let p = cfg
            .providers
            .iter()
            .find(|p| &p.id == provider_id)
            .ok_or_else(|| "That provider no longer exists.".to_string())?;
        if !p.models.iter().any(|m| m == model) {
            return Err(format!("{} does not offer {}.", p.name, model));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, models: &[&str]) -> ProviderProfile {
        ProviderProfile {
            id: id.into(),
            name: format!("{id} name"),
            provider_type: "openrouter".into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            models: models.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_provider_choice_becomes_a_card_and_is_relayed() {
        let mut cfg = Config {
            providers: vec![provider("or", &["big", "small"])],
            ..Default::default()
        };
        assert!(cfg.summarizer_card().is_none());
        assert_eq!(cfg.summarizer_model_desired(), json!({"kind": "local"}));

        cfg.summarizer_model = SummarizerModelSetting::Provider {
            provider_id: "or".into(),
            model: "small".into(),
        };
        let card = cfg.summarizer_card().unwrap();
        assert_eq!(card.id, SUMMARIZER_CARD_ID);
        assert_eq!(card.models, ["small"]);
        assert_eq!(card.subagent_role.as_deref(), Some("never"));
        assert_eq!(
            cfg.summarizer_model_desired(),
            json!({"kind": "provider", "provider_id": SUMMARIZER_CARD_ID, "model": "small"})
        );

        // A model the provider stopped listing falls back to local.
        cfg.summarizer_model = SummarizerModelSetting::Provider {
            provider_id: "or".into(),
            model: "gone".into(),
        };
        assert_eq!(cfg.summarizer_model_desired(), json!({"kind": "local"}));
        assert!(validate(&cfg, &cfg.summarizer_model.clone()).is_err());
    }

    #[test]
    fn wire_shape() {
        let v: SummarizerModelSetting = serde_json::from_value(json!({"kind": "chat"})).unwrap();
        assert_eq!(v, SummarizerModelSetting::Chat);
        assert_eq!(SummarizerModelSetting::default(), SummarizerModelSetting::Local);
    }
}

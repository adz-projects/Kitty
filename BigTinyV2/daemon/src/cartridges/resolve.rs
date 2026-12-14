//! Which variant a request runs (`docs/CARTRIDGES.md` §4).
//!
//! Only the user's own words are read, never the draft or other documents.
//! In order:
//! 1. a non-default variant whose trigger the words contain;
//! 2. a non-default variant the decision model says, confidently, the words
//!    ask for (its `when` question, with the variant's capability card);
//! 3. the default.
//!
//! Every failure of step 2 (no decision model, the use switched off, no
//! answer in time) falls through to the default.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::spec::Cartridge;
use crate::decider::{DeciderHub, Feature, Question};

/// The user is waiting on the run to start; d1 answers in ~70 ms median.
const BUDGET: Duration = Duration::from_millis(1500);

/// The chosen variant and why, reported with the run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub variant: String,
    #[serde(flatten)]
    pub reason: Reason,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Reason {
    /// The request contains this trigger.
    Trigger { trigger: String },
    /// The decision model was confident the request asks for it.
    DecisionModel { probability: f32 },
    /// The cartridge's default.
    Default,
    /// The app named the variant itself.
    Requested,
}

impl Choice {
    /// A line for the run card.
    pub fn describe(&self) -> String {
        match &self.reason {
            Reason::Trigger { trigger } => format!("asked for \u{201c}{trigger}\u{201d}"),
            Reason::DecisionModel { probability } => format!(
                "the request reads as asking for it ({:.0}%)",
                probability * 100.0
            ),
            Reason::Default => "the default".to_string(),
            Reason::Requested => "chosen".to_string(),
        }
    }
}

/// The decision model's question for a variant.
pub fn question(when: &str) -> String {
    format!("Does this request ask for {when}?")
}

/// The text the decision model judges: the variant's capability card, when
/// it has one, then the request.
fn state(capability: Option<&str>, request: &str) -> String {
    match capability {
        Some(card) => format!("About this option:\n{card}\n\nRequest:\n{request}"),
        None => format!("Request:\n{request}"),
    }
}

/// Choose the variant `request` runs for `app_id`.
pub async fn choose(
    cartridge: &Cartridge,
    request: &str,
    decider: Option<&DeciderHub>,
    app_id: &str,
) -> Choice {
    if let Some((variant, trigger)) = cartridge.triggered_variant(request) {
        return Choice {
            variant: variant.id.clone(),
            reason: Reason::Trigger {
                trigger: trigger.to_string(),
            },
        };
    }
    if let Some(hub) = decider.filter(|_| !request.trim().is_empty()) {
        if let Some(choice) = ask(cartridge, request, hub, app_id).await {
            return choice;
        }
    }
    Choice {
        variant: cartridge.default_variant.clone(),
        reason: Reason::Default,
    }
}

/// Step 2: each non-default variant with a `when` question, in file order;
/// the first confident yes.
async fn ask(
    cartridge: &Cartridge,
    request: &str,
    hub: &DeciderHub,
    app_id: &str,
) -> Option<Choice> {
    let decider = hub.enabled(app_id, Feature::CartridgeVariant).await?;
    let min = decider.config.thresholds.cartridge_variant_min;
    for variant in cartridge
        .variants
        .iter()
        .filter(|v| v.id != cartridge.default_variant)
    {
        let Some(when) = variant.when.as_deref() else {
            continue;
        };
        let q = vec![("asks".to_string(), Question::yes_no(question(when)))];
        let answers = hub
            .ask(
                app_id,
                Feature::CartridgeVariant,
                &state(variant.capability.as_deref(), request),
                &q,
                BUDGET,
            )
            .await?;
        let p = answers.get("asks").and_then(|a| a.yes)?;
        if p >= min {
            hub.note_acted(app_id, Feature::CartridgeVariant);
            return Some(Choice {
                variant: variant.id.clone(),
                reason: Reason::DecisionModel { probability: p },
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::cartridges::registry::builtins;
    use crate::decider::hub::testing::Scripted;

    fn critique() -> &'static Cartridge {
        builtins().iter().find(|c| c.id == "critique").unwrap()
    }

    async fn hub(on: bool, p: f32) -> DeciderHub {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let hub = DeciderHub::new(pool);
        let config = serde_json::from_value(serde_json::json!({
            "url": "http://127.0.0.1:1", "features": {"cartridge_variant": on},
        }))
        .unwrap();
        hub.install_for_test("kitty", config, Arc::new(Scripted::yes(move |_, _| p)));
        hub
    }

    #[tokio::test]
    async fn a_trigger_wins_without_asking() {
        let hub = hub(true, 0.0).await;
        let c = choose(critique(), "Please fact-check it", Some(&hub), "kitty").await;
        assert_eq!(c.variant, "factcheck");
        assert_eq!(
            c.reason,
            Reason::Trigger {
                trigger: "fact-check".into()
            }
        );
        assert_eq!(c.describe(), "asked for \u{201c}fact-check\u{201d}");
    }

    #[tokio::test]
    async fn the_decision_model_switches_only_when_confident() {
        let request = "Are the numbers in here right?";
        let sure = choose(critique(), request, Some(&hub(true, 0.9).await), "kitty").await;
        assert_eq!(sure.variant, "factcheck");
        assert!(matches!(sure.reason, Reason::DecisionModel { .. }));

        let unsure = choose(critique(), request, Some(&hub(true, 0.6).await), "kitty").await;
        assert_eq!(
            (unsure.variant.as_str(), &unsure.reason),
            ("default", &Reason::Default)
        );
    }

    #[tokio::test]
    async fn without_a_decision_model_the_default_runs() {
        let off = choose(
            critique(),
            "check the numbers",
            Some(&hub(false, 1.0).await),
            "kitty",
        )
        .await;
        assert_eq!(off.reason, Reason::Default);
        let none = choose(critique(), "check the numbers", None, "kitty").await;
        assert_eq!(none.variant, "default");
        // A missing request is not asked about.
        let empty = choose(critique(), "  ", Some(&hub(true, 1.0).await), "kitty").await;
        assert_eq!(empty.reason, Reason::Default);
    }

    #[test]
    fn the_question_reads_as_a_sentence() {
        let when = critique()
            .variant("factcheck")
            .unwrap()
            .when
            .clone()
            .unwrap();
        let q = question(&when);
        assert!(
            q.starts_with("Does this request ask for ") && q.ends_with('?'),
            "{q}"
        );
    }
}

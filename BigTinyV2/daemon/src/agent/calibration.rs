//! How far each model's own token counts are from ours.
//!
//! Every budget here is counted with one tokenizer (`agent::tokens`), and each
//! model has its own: the same prompt can be a third longer to one of them. A
//! window compared against our count then triggers late, past the real edge,
//! or early, throwing away room. Each reply reports what the prompt really
//! came to, so the ratio is measured rather than guessed, and applied in one
//! place: the window is converted to *our* tokens, and everything that is
//! budgeted against it stays as it was.

use dashmap::DashMap;
use sqlx::SqlitePool;

use crate::storage::usage;

/// Below this many tokens a provider's fixed framing swamps the ratio.
const MIN_SAMPLE_TOKENS: i64 = 2_000;
/// A ratio outside this is a different meaning (a server that reports only
/// the uncached part), not a tokenizer.
const PLAUSIBLE: std::ops::RangeInclusive<f64> = 0.5..=2.5;
/// What a measured ratio may do to a budget.
const APPLIED: std::ops::RangeInclusive<f64> = 0.7..=1.8;
/// The applied ratio moves only when the measured one has moved this far, so
/// cut-offs (and the cached prompt behind them) stay put from turn to turn.
const HYSTERESIS: f64 = 0.05;
/// Weight of the newest sample.
const NEWEST: f64 = 0.3;

#[derive(Debug, Clone, Copy)]
struct Ratio {
    measured: f64,
    applied: f64,
}

#[derive(Debug, Default)]
pub struct Calibration {
    ratios: DashMap<(String, String), Option<Ratio>>,
}

fn sample(reported: i64, estimated: i64) -> Option<f64> {
    if estimated < MIN_SAMPLE_TOKENS || reported <= 0 {
        return None;
    }
    let ratio = reported as f64 / estimated as f64;
    PLAUSIBLE.contains(&ratio).then_some(ratio)
}

fn applied(measured: f64) -> f64 {
    measured.clamp(*APPLIED.start(), *APPLIED.end())
}

impl Calibration {
    /// This model's tokens per token of ours: 1.0 until it has been measured.
    pub async fn ratio(&self, pool: &SqlitePool, provider_id: &str, model: &str) -> f64 {
        let key = (provider_id.to_string(), model.to_string());
        if let Some(known) = self.ratios.get(&key) {
            return known.map_or(1.0, |r| r.applied);
        }
        // First use since start-up: the median of its latest calls.
        let mut samples: Vec<f64> = usage::recent_estimates(pool, provider_id, model)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(reported, estimated)| sample(reported, estimated))
            .collect();
        samples.sort_by(f64::total_cmp);
        let ratio = samples.get(samples.len() / 2).map(|&measured| Ratio {
            measured,
            applied: applied(measured),
        });
        self.ratios.insert(key, ratio);
        ratio.map_or(1.0, |r| r.applied)
    }

    /// Learn from one reply.
    pub fn observe(&self, provider_id: &str, model: &str, reported: i64, estimated: i64) {
        let Some(new) = sample(reported, estimated) else {
            return;
        };
        let mut slot = self
            .ratios
            .entry((provider_id.to_string(), model.to_string()))
            .or_default();
        *slot = Some(match *slot {
            None => Ratio {
                measured: new,
                applied: applied(new),
            },
            Some(old) => {
                let measured = old.measured * (1.0 - NEWEST) + new * NEWEST;
                let moved = (measured - old.applied).abs() >= HYSTERESIS;
                Ratio {
                    measured,
                    applied: if moved {
                        applied(measured)
                    } else {
                        old.applied
                    },
                }
            }
        });
    }
}

/// `tokens` of the model's, in ours.
pub fn to_ours(tokens: i32, ratio: f64) -> i32 {
    (tokens as f64 / ratio) as i32
}

/// `tokens` of ours, in the model's.
pub fn to_theirs(tokens: i32, ratio: f64) -> i32 {
    (tokens as f64 * ratio) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_model_is_measured_from_its_replies_and_remembered() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let c = Calibration::default();
        assert_eq!(c.ratio(&pool, "p", "m").await, 1.0);
        // Too small, and a server reporting only the uncached part.
        c.observe("p", "m", 1_300, 1_000);
        c.observe("p", "m", 900, 40_000);
        assert_eq!(c.ratio(&pool, "p", "m").await, 1.0);

        c.observe("p", "m", 13_000, 10_000);
        assert_eq!(c.ratio(&pool, "p", "m").await, 1.3);
        // A small wobble leaves every cut-off where it was.
        c.observe("p", "m", 13_500, 10_000);
        assert_eq!(c.ratio(&pool, "p", "m").await, 1.3);
        assert_eq!(c.ratio(&pool, "p", "other").await, 1.0);

        crate::storage::sessions::create_session(&pool, "s", "")
            .await
            .unwrap();
        for reported in [12_000, 14_000, 13_000] {
            let row = usage::UsageRow {
                provider_id: "p".into(),
                model: "m".into(),
                prompt_tokens: reported,
                estimated_prompt_tokens: Some(10_000),
                ..Default::default()
            };
            usage::insert(&pool, "s", &row).await.unwrap();
        }
        assert_eq!(Calibration::default().ratio(&pool, "p", "m").await, 1.3);
    }

    #[test]
    fn a_window_converts_both_ways() {
        assert_eq!(to_ours(130_000, 1.3), 100_000);
        assert_eq!(to_theirs(100_000, 1.3), 130_000);
        assert_eq!(to_ours(64_000, 1.0), 64_000);
    }
}

//! What changing a chat's tool list costs on each model's server.
//!
//! The tool list is at the front of the prompt, so a changed one usually means
//! the whole chat is read again. How much that matters differs by a factor of
//! a hundred: a hosted service reads 50,000 tokens in a few seconds, a server
//! at home may need minutes. So it is measured, from what every reply reports
//! anyway: how fast the server reads new prompt tokens, and how much of the
//! prompt was still cached after the list did change.

use dashmap::DashMap;

/// Slower than this, a re-read is worth avoiding.
const COSTLY_SECS: f64 = 5.0;
/// So is one that costs more than this, on a service with cheaper cached
/// tokens.
const COSTLY_DOLLARS: f64 = 0.02;
/// Assumed reading speeds, in tokens a second, until one is measured.
const HOSTED_SPEED: f64 = 10_000.0;
const SELF_HOSTED_SPEED: f64 = 500.0;
/// Fewer newly read tokens than this say nothing about the speed: the time is
/// mostly overhead. The time to the first token has more of it.
const MIN_READ: i64 = 512;
const MIN_READ_BY_FIRST_TOKEN: i64 = 4_000;
/// A shorter prompt says nothing about what a changed list leaves cached.
const MIN_PROMPT: i64 = 2_000;
/// Weight of the newest sample.
const NEWEST: f64 = 0.4;

#[derive(Debug, Clone, Copy, Default)]
struct Seen {
    /// Uncached prompt tokens read a second.
    speed: Option<f64>,
    /// Share of the prompt still cached after the tool list changed.
    survived: Option<f64>,
}

/// One finished call.
#[derive(Debug, Clone, Copy, Default)]
pub struct Call {
    pub prompt_tokens: i64,
    /// `None`: not reported, so nothing can be learned from the call.
    pub cached_tokens: Option<i64>,
    /// The server's own reading time, else the time to the first token is
    /// used.
    pub prefill_ms: Option<i64>,
    pub ttft_ms: f64,
    /// The tool list differed from the chat's previous call.
    pub tools_changed: bool,
}

#[derive(Debug, Default)]
pub struct CacheCosts {
    seen: DashMap<(String, String), Seen>,
}

fn blend(old: Option<f64>, new: f64) -> Option<f64> {
    Some(old.map_or(new, |old| old + (new - old) * NEWEST))
}

impl CacheCosts {
    pub fn observe(&self, provider_id: &str, model: &str, call: &Call) {
        let Some(cached) = call.cached_tokens else {
            return;
        };
        let read = call.prompt_tokens - cached;
        let ms = match call.prefill_ms {
            Some(ms) if read >= MIN_READ => ms as f64,
            None if read >= MIN_READ_BY_FIRST_TOKEN => call.ttft_ms,
            _ => 0.0,
        };
        let mut seen = self
            .seen
            .entry((provider_id.to_string(), model.to_string()))
            .or_default();
        if ms > 0.0 {
            seen.speed = blend(seen.speed, read as f64 * 1000.0 / ms);
        }
        if call.tools_changed && call.prompt_tokens >= MIN_PROMPT {
            let share = cached as f64 / call.prompt_tokens as f64;
            seen.survived = blend(seen.survived, share.clamp(0.0, 1.0));
        }
    }

    /// Whether changing the tool list of a chat whose prompt is
    /// `prompt_tokens` long is worth avoiding. `cache_saving` is what a cached
    /// token costs less than a new one, in dollars.
    pub fn costly(
        &self,
        provider_id: &str,
        model: &str,
        hosted: bool,
        prompt_tokens: i64,
        cache_saving: f64,
    ) -> bool {
        let seen = self
            .seen
            .get(&(provider_id.to_string(), model.to_string()))
            .map(|s| *s)
            .unwrap_or_default();
        let reread = prompt_tokens.max(0) as f64 * (1.0 - seen.survived.unwrap_or(0.0));
        let assumed = if hosted {
            HOSTED_SPEED
        } else {
            SELF_HOSTED_SPEED
        };
        reread / seen.speed.unwrap_or(assumed) > COSTLY_SECS
            || reread * cache_saving > COSTLY_DOLLARS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(tokens: i64, ms: i64) -> Call {
        Call {
            prompt_tokens: tokens,
            cached_tokens: Some(0),
            prefill_ms: Some(ms),
            ..Default::default()
        }
    }

    #[test]
    fn until_measured_a_server_at_home_is_assumed_slow_and_a_service_fast() {
        let c = CacheCosts::default();
        assert!(c.costly("home", "m", false, 20_000, 0.0));
        assert!(!c.costly("home", "m", false, 1_000, 0.0));
        assert!(!c.costly("cloud", "m", true, 20_000, 0.0));
        // $3 a million new, $0.30 cached: 20,000 tokens lose five cents.
        assert!(c.costly("cloud", "m", true, 20_000, 2.7e-6));
    }

    #[test]
    fn a_measured_speed_replaces_the_guess() {
        let c = CacheCosts::default();
        c.observe("home", "m", &read(20_000, 2_000));
        assert!(!c.costly("home", "m", false, 20_000, 0.0));
        c.observe("cloud", "m", &read(20_000, 100_000));
        assert!(c.costly("cloud", "m", true, 20_000, 0.0));
        // Too few tokens, or no word on what was cached: nothing learned.
        let c = CacheCosts::default();
        c.observe("home", "m", &read(100, 1));
        let unreported = Call {
            cached_tokens: None,
            ..read(20_000, 1)
        };
        c.observe("home", "m", &unreported);
        assert!(c.costly("home", "m", false, 20_000, 0.0));
    }

    #[test]
    fn a_server_whose_cache_survives_a_changed_list_is_not_protected() {
        let c = CacheCosts::default();
        let kept = Call {
            prompt_tokens: 40_000,
            cached_tokens: Some(39_000),
            tools_changed: true,
            ..Default::default()
        };
        assert!(c.costly("home", "m", false, 40_000, 0.0));
        c.observe("home", "m", &kept);
        assert!(!c.costly("home", "m", false, 40_000, 0.0));
    }
}

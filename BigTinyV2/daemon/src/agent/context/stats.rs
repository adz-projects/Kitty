use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::config::Pricing;
use crate::storage::messages;
use crate::storage::sessions;
use crate::storage::usage;

/// Session statistics: token counts, usage history, compaction state.
pub struct SessionStats {
    pool: SqlitePool,
}

impl SessionStats {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Get statistics for a session.
    pub async fn get_stats(&self, session_id: &str) -> Result<serde_json::Value, String> {
        // Compute the token sums in SQL — the previous version re-read EVERY
        // message row in the session on every poll of the stats route, which
        // grew linearly with session length (10k messages → 10k full rows per
        // dashboard refresh).
        let agg = messages::session_message_aggregates(&self.pool, session_id)
            .await
            .map_err(|e| format!("Failed to fetch messages: {}", e))?;

        let session = sessions::get_session(&self.pool, session_id)
            .await
            .map_err(|e| format!("Failed to fetch session: {}", e))?
            .ok_or_else(|| format!("Session {} not found", session_id))?;

        let tokens_sent = agg.user_system_tokens;
        let tokens_received = agg.assistant_tokens;
        let current_context = agg.all_tokens;

        let history = usage::history(&self.pool, session_id)
            .await
            .map_err(|e| format!("Failed to fetch usage: {}", e))?;
        let used = usage::totals(&self.pool, session_id)
            .await
            .map_err(|e| format!("Failed to fetch usage: {}", e))?;

        let memory_slots: Option<Value> = session
            .memory_slots
            .as_ref()
            .and_then(|s| serde_json::from_str(s).ok());

        Ok(json!({
            "session_id": session_id,
            "message_count": agg.count,
            "tokens_sent": tokens_sent,
            "tokens_received": tokens_received,
            "current_context_tokens": current_context,
            "estimated_cost_usd": round_6(used.cost_usd),
            "usage": {
                "calls": used.calls,
                "prompt_tokens": used.prompt_tokens,
                "completion_tokens": used.completion_tokens,
                "cache_read_tokens": used.cache_read_tokens,
                "cache_reported_prompt_tokens": used.cache_reported_prompt_tokens,
                "cost_usd": round_6(used.cost_usd),
                "estimated_calls": used.estimated_calls,
                "unpriced_calls": used.unpriced_calls,
            },
            "provider_history": history,
            "compacted_through_rowid": session.compacted_through_rowid,
            "memory_slots": memory_slots,
        }))
    }

    /// Record one model call.
    pub async fn record_usage(&self, session_id: &str, call: &usage::UsageRow) {
        if let Err(e) = usage::insert(&self.pool, session_id, call).await {
            tracing::warn!(session_id, "could not record a call's usage: {e}");
        }
    }
}

/// What a call cost and who says so: the service's own figure when it gave
/// one, else its tokens at the model's list price, else unknown.
pub fn call_cost(
    reported: Option<f64>,
    pricing: Option<Pricing>,
    call: &usage::UsageRow,
) -> (Option<f64>, Option<&'static str>) {
    if reported.is_some() {
        return (reported, Some("provider"));
    }
    let Some(p) = pricing else {
        return (None, None);
    };
    let read = call.cache_read_tokens.unwrap_or(0).max(0);
    let written = call.cache_creation_tokens.unwrap_or(0).max(0);
    // Cached tokens are part of the prompt total, for every provider.
    let fresh = (call.prompt_tokens - read - written).max(0);
    let cost = fresh as f64 * p.prompt
        + read as f64 * p.cache_read.unwrap_or(p.prompt)
        + written as f64 * p.cache_write.unwrap_or(p.prompt)
        + call.completion_tokens.max(0) as f64 * p.completion;
    (Some(cost), Some("catalog"))
}

fn round_6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_round_6() {
        assert!((round_6(0.1234567) - 0.123457).abs() < f64::EPSILON);
        assert_eq!(round_6(0.0), 0.0);
    }

    fn call(prompt: i64, read: Option<i64>, written: Option<i64>) -> usage::UsageRow {
        usage::UsageRow {
            provider_id: "p".into(),
            model: "m".into(),
            prompt_tokens: prompt,
            completion_tokens: 100,
            cache_read_tokens: read,
            cache_creation_tokens: written,
            ..Default::default()
        }
    }

    #[test]
    fn the_providers_own_cost_wins_then_the_list_price_with_its_cache_discount() {
        let price = Some(Pricing {
            prompt: 1e-6,
            completion: 5e-6,
            cache_read: Some(1e-7),
            cache_write: Some(1.25e-6),
        });
        let c = call(10_000, Some(8_000), Some(1_000));
        assert_eq!(
            call_cost(Some(0.5), price, &c),
            (Some(0.5), Some("provider"))
        );
        let (cost, source) = call_cost(None, price, &c);
        // 1,000 fresh, 8,000 read, 1,000 written, 100 out.
        assert_eq!(round_6(cost.unwrap()), 0.00355);
        assert_eq!(source, Some("catalog"));
        assert_eq!(call_cost(None, None, &c), (None, None));
    }

    #[tokio::test]
    async fn a_chats_calls_add_up_and_list_as_before() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sessions::create_session(&pool, "s", "").await.unwrap();
        let stats = SessionStats::new(pool);
        let mut first = call(10_000, None, None);
        first.cost_usd = Some(0.01);
        first.cost_source = Some("provider".into());
        stats.record_usage("s", &first).await;
        stats
            .record_usage("s", &call(12_000, Some(9_000), None))
            .await;

        let got = stats.get_stats("s").await.unwrap();
        assert_eq!(got["usage"]["calls"], 2);
        assert_eq!(got["usage"]["cache_read_tokens"], 9_000);
        // Only the call that reported its cache counts towards the share.
        assert_eq!(got["usage"]["cache_reported_prompt_tokens"], 12_000);
        assert_eq!(got["usage"]["unpriced_calls"], 1);
        assert_eq!(got["estimated_cost_usd"], 0.01);
        let history = got["provider_history"].as_array().unwrap();
        assert_eq!(history[0]["prompt_tokens"], 10_000);
        assert!(history[0].get("cache_read_tokens").is_none());
        assert_eq!(history[1]["cache_read_tokens"], 9_000);
    }
}

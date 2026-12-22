//! What each model call used and cost (`llm_usage`).

use serde_json::{json, Value};
use sqlx::{FromRow, SqlitePool};

use crate::error::StorageError;

/// How many of a session's calls a listing returns.
const LISTED: i64 = 100;

#[derive(Debug, Clone, Default, FromRow)]
pub struct UsageRow {
    pub provider_id: String,
    pub model: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    /// `None`: the provider did not report it, which is not a miss (0).
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub cost_source: Option<String>,
    pub estimated_prompt_tokens: Option<i64>,
}

pub async fn insert(
    pool: &SqlitePool,
    session_id: &str,
    row: &UsageRow,
) -> Result<(), StorageError> {
    sqlx::query(
        r#"INSERT INTO llm_usage (session_id, provider_id, model, prompt_tokens, completion_tokens,
               cache_read_tokens, cache_creation_tokens, cost_usd, cost_source,
               estimated_prompt_tokens)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
    )
    .bind(session_id)
    .bind(&row.provider_id)
    .bind(&row.model)
    .bind(row.prompt_tokens)
    .bind(row.completion_tokens)
    .bind(row.cache_read_tokens)
    .bind(row.cache_creation_tokens)
    .bind(row.cost_usd)
    .bind(&row.cost_source)
    .bind(row.estimated_prompt_tokens)
    .execute(pool)
    .await?;
    Ok(())
}

/// A session's latest calls, oldest first, in the shape clients have always
/// read them in (`metadata.usage[]`, `provider_history`).
pub async fn history(pool: &SqlitePool, session_id: &str) -> Result<Vec<Value>, StorageError> {
    let mut rows = sqlx::query_as::<_, UsageRow>(
        r#"SELECT provider_id, model, prompt_tokens, completion_tokens, cache_read_tokens,
                  cache_creation_tokens, cost_usd, cost_source, estimated_prompt_tokens
           FROM llm_usage WHERE session_id = ? ORDER BY id DESC LIMIT ?"#,
    )
    .bind(session_id)
    .bind(LISTED)
    .fetch_all(pool)
    .await?;
    rows.reverse();
    Ok(rows
        .into_iter()
        .map(|r| {
            let mut entry = json!({
                "prompt_tokens": r.prompt_tokens,
                "completion_tokens": r.completion_tokens,
                "provider": r.provider_id,
                "model": r.model,
            });
            let optional = [
                ("cache_read_tokens", r.cache_read_tokens.map(Value::from)),
                (
                    "cache_creation_tokens",
                    r.cache_creation_tokens.map(Value::from),
                ),
                ("cost_usd", r.cost_usd.map(Value::from)),
                ("cost_source", r.cost_source.map(Value::from)),
            ];
            for (key, value) in optional {
                if let Some(value) = value {
                    entry[key] = value;
                }
            }
            entry
        })
        .collect())
}

/// Everything a session's calls add up to.
#[derive(Debug, Clone, Default, PartialEq, FromRow)]
pub struct UsageTotals {
    pub calls: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    /// Prompt tokens of the calls that reported their cache use: the total
    /// `cache_read_tokens` is a share of.
    pub cache_reported_prompt_tokens: i64,
    pub cost_usd: f64,
    /// Calls with no known cost: a self-hosted model, or no list price.
    pub unpriced_calls: i64,
    /// Calls priced from the catalog rather than by the provider.
    pub estimated_calls: i64,
}

pub async fn totals(pool: &SqlitePool, session_id: &str) -> Result<UsageTotals, StorageError> {
    Ok(sqlx::query_as::<_, UsageTotals>(
        r#"SELECT COUNT(*) AS calls,
                  COALESCE(SUM(prompt_tokens), 0) AS prompt_tokens,
                  COALESCE(SUM(completion_tokens), 0) AS completion_tokens,
                  COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
                  COALESCE(SUM(CASE WHEN cache_read_tokens IS NOT NULL THEN prompt_tokens END), 0)
                      AS cache_reported_prompt_tokens,
                  COALESCE(SUM(cost_usd), 0.0) AS cost_usd,
                  COALESCE(SUM(cost_usd IS NULL), 0) AS unpriced_calls,
                  COALESCE(SUM(cost_source = 'catalog'), 0) AS estimated_calls
           FROM llm_usage WHERE session_id = ?"#,
    )
    .bind(session_id)
    .fetch_one(pool)
    .await?)
}

/// How long the session's latest prompt was; 0 before its first call.
pub async fn last_prompt_tokens(pool: &SqlitePool, session_id: &str) -> Result<i64, StorageError> {
    let last: Option<i64> = sqlx::query_scalar(
        "SELECT prompt_tokens FROM llm_usage WHERE session_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?;
    Ok(last.unwrap_or(0))
}

/// `(reported, estimated)` prompt sizes of this model's latest calls, newest
/// first.
pub async fn recent_estimates(
    pool: &SqlitePool,
    provider_id: &str,
    model: &str,
) -> Result<Vec<(i64, i64)>, StorageError> {
    Ok(sqlx::query_as(
        r#"SELECT prompt_tokens, estimated_prompt_tokens FROM llm_usage
           WHERE provider_id = ? AND model = ? AND estimated_prompt_tokens IS NOT NULL
           ORDER BY id DESC LIMIT 9"#,
    )
    .bind(provider_id)
    .bind(model)
    .fetch_all(pool)
    .await?)
}

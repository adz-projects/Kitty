//! Which model an app's summarizing runs on: chat compaction and chat titles.
//!
//! Per app (`/api/apps/me/summarizer-model`), read per call so a change
//! applies to the next pass. No row means [`SummarizerModel::Local`], which
//! is what the engine always did. Before this, whichever app spawned the
//! engine decided for every app, through the spawn environment; that
//! environment now only says whether a local model is loaded at all.
//!
//! Memory learning has its own choice (`super::learning_model`).

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SummarizerModel {
    /// The local model, else the chat's own provider. The default.
    #[default]
    Local,
    /// The chat's own provider, keeping this computer's CPU and GPU free; the
    /// local model only if that call fails.
    Chat,
    /// One provider row of the app's, optionally with a model override. A
    /// failed call falls back to [`Self::Local`]'s order.
    Provider {
        provider_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

impl SummarizerModel {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            SummarizerModel::Provider { provider_id, .. } if provider_id.trim().is_empty() => {
                Err("provider_id must not be empty".into())
            }
            _ => Ok(()),
        }
    }
}

/// The app's choice; `Local` when unset, unreadable or on any read error, so
/// summarizing never stops for a settings problem.
pub async fn get(pool: &SqlitePool, app_id: &str) -> SummarizerModel {
    match get_stored(pool, app_id).await {
        Ok(choice) => choice.unwrap_or_default(),
        Err(e) => {
            tracing::warn!("could not read the summarizer model for {app_id}: {e}");
            SummarizerModel::default()
        }
    }
}

/// The choice of the app that owns `session_id`; `Local` when the session or
/// its app is unknown.
pub async fn for_session(pool: &SqlitePool, session_id: &str) -> SummarizerModel {
    match crate::storage::sessions::owner_of(pool, session_id).await {
        Ok(Some(app_id)) => match get(pool, &app_id).await {
            // What came from the user's Google account goes to this computer
            // or the chat's own provider, never to a third.
            SummarizerModel::Provider { .. }
                if crate::google::session_is_marked(pool, session_id).await =>
            {
                SummarizerModel::Chat
            }
            choice => choice,
        },
        _ => SummarizerModel::default(),
    }
}

/// Whether the app has a row at all (for `GET`, which reports `null` then).
pub async fn get_stored(
    pool: &SqlitePool,
    app_id: &str,
) -> Result<Option<SummarizerModel>, String> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT config FROM app_summarizer_model WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    Ok(row.and_then(|s| serde_json::from_str(&s).ok()))
}

/// Store `choice` for `app_id`; `None` clears it (back to `Local`).
pub async fn set(
    pool: &SqlitePool,
    app_id: &str,
    choice: Option<&SummarizerModel>,
) -> Result<(), String> {
    match choice {
        Some(c) => {
            c.validate()?;
            let json = serde_json::to_string(c).map_err(|e| e.to_string())?;
            sqlx::query(
                "INSERT INTO app_summarizer_model (app_id, config, updated_at) \
                 VALUES (?, ?, datetime('now')) \
                 ON CONFLICT(app_id) DO UPDATE SET config = excluded.config, \
                 updated_at = excluded.updated_at",
            )
            .bind(app_id)
            .bind(json)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        None => {
            sqlx::query("DELETE FROM app_summarizer_model WHERE app_id = ?")
                .bind(app_id)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_shapes() {
        assert_eq!(
            serde_json::to_value(SummarizerModel::Local).unwrap(),
            json!({"kind": "local"})
        );
        assert_eq!(
            serde_json::to_value(SummarizerModel::Chat).unwrap(),
            json!({"kind": "chat"})
        );
        let p: SummarizerModel =
            serde_json::from_value(json!({"kind": "provider", "provider_id": "p1", "model": "m"}))
                .unwrap();
        assert_eq!(
            p,
            SummarizerModel::Provider {
                provider_id: "p1".into(),
                model: Some("m".into())
            }
        );
        assert!(SummarizerModel::Provider {
            provider_id: " ".into(),
            model: None
        }
        .validate()
        .is_err());
    }

    #[tokio::test]
    async fn round_trip_default_and_per_session() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        crate::storage::apps::register_app(&pool, "a", "A", "k1")
            .await
            .unwrap();
        crate::storage::sessions::create_session_for_app(&pool, "s", "s", "a")
            .await
            .unwrap();
        assert_eq!(get(&pool, "a").await, SummarizerModel::Local);
        set(&pool, "a", Some(&SummarizerModel::Chat)).await.unwrap();
        assert_eq!(get(&pool, "a").await, SummarizerModel::Chat);
        assert_eq!(for_session(&pool, "s").await, SummarizerModel::Chat);
        assert_eq!(for_session(&pool, "nope").await, SummarizerModel::Local);
        assert_eq!(get_stored(&pool, "b").await.unwrap(), None);
        set(&pool, "a", None).await.unwrap();
        assert_eq!(get(&pool, "a").await, SummarizerModel::Local);
    }
}

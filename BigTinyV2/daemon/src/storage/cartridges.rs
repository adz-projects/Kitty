//! An app's own cartridges (`app_cartridges`, `migrations/038_app_cartridges.sql`).
//!
//! Every accessor takes the owning app and puts it in the `WHERE` clause: a
//! cartridge of another app reads as absent.

use sqlx::{FromRow, SqlitePool};

use crate::error::StorageError;

#[derive(Debug, Clone, FromRow)]
pub struct CartridgeRow {
    pub id: String,
    pub version: String,
    pub command: String,
    /// The `cartridges::spec::Source`, as JSON.
    pub source: String,
    pub updated_at: String,
}

/// Store `id` for `app_id`, replacing an earlier registration of the same id.
///
/// A second cartridge with a command the app already has fails on the unique
/// index. The registry checks for that first, so only a race reaches it.
pub async fn put(
    pool: &SqlitePool,
    app_id: &str,
    id: &str,
    version: &str,
    command: &str,
    source: &str,
) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO app_cartridges (app_id, id, version, command, source) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT (app_id, id) DO UPDATE SET \
           version = excluded.version, command = excluded.command, \
           source = excluded.source, updated_at = datetime('now')",
    )
    .bind(app_id)
    .bind(id)
    .bind(version)
    .bind(command)
    .bind(source)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn list_for_app(
    pool: &SqlitePool,
    app_id: &str,
) -> Result<Vec<CartridgeRow>, StorageError> {
    Ok(sqlx::query_as(
        "SELECT id, version, command, source, updated_at FROM app_cartridges \
         WHERE app_id = ? ORDER BY id",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await?)
}

pub async fn get_for_app(
    pool: &SqlitePool,
    app_id: &str,
    id: &str,
) -> Result<Option<CartridgeRow>, StorageError> {
    Ok(sqlx::query_as(
        "SELECT id, version, command, source, updated_at FROM app_cartridges \
         WHERE app_id = ? AND id = ?",
    )
    .bind(app_id)
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// The app's cartridge for `command`, if it has one.
pub async fn get_by_command(
    pool: &SqlitePool,
    app_id: &str,
    command: &str,
) -> Result<Option<CartridgeRow>, StorageError> {
    Ok(sqlx::query_as(
        "SELECT id, version, command, source, updated_at FROM app_cartridges \
         WHERE app_id = ? AND command = ?",
    )
    .bind(app_id)
    .bind(command)
    .fetch_optional(pool)
    .await?)
}

/// Whether a row was removed.
pub async fn delete_for_app(
    pool: &SqlitePool,
    app_id: &str,
    id: &str,
) -> Result<bool, StorageError> {
    let r = sqlx::query("DELETE FROM app_cartridges WHERE app_id = ? AND id = ?")
        .bind(app_id)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() > 0)
}

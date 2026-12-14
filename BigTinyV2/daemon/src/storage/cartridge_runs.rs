//! Cartridge runs (`cartridge_runs`, `migrations/039_cartridge_runs.sql`).
//!
//! Reads take the owning app: another app's run reads as absent.

use sqlx::{FromRow, SqlitePool};

use crate::error::StorageError;

pub const STATUS_RUNNING: &str = "running";
pub const STATUS_DONE: &str = "done";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_CANCELLED: &str = "cancelled";
pub const STATUS_INTERRUPTED: &str = "interrupted";

#[derive(Debug, Clone, FromRow)]
pub struct RunRow {
    pub id: String,
    pub app_id: String,
    pub session_id: String,
    pub cartridge_id: String,
    pub cartridge_version: String,
    pub command: String,
    pub variant: String,
    pub choice: String,
    pub request: String,
    /// The documents it was given, a JSON array of strings.
    pub documents: String,
    pub status: String,
    pub stages: String,
    pub deliverable: Option<String>,
    pub output_path: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

const COLUMNS: &str = "id, app_id, session_id, cartridge_id, cartridge_version, command, \
     variant, choice, request, documents, status, stages, deliverable, output_path, error, created_at, \
     updated_at";

pub async fn insert(pool: &SqlitePool, run: &RunRow) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO cartridge_runs (id, app_id, session_id, cartridge_id, cartridge_version, \
         command, variant, choice, request, documents, status, stages) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&run.id)
    .bind(&run.app_id)
    .bind(&run.session_id)
    .bind(&run.cartridge_id)
    .bind(&run.cartridge_version)
    .bind(&run.command)
    .bind(&run.variant)
    .bind(&run.choice)
    .bind(&run.request)
    .bind(&run.documents)
    .bind(&run.status)
    .bind(&run.stages)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record the stages' progress.
pub async fn set_stages(pool: &SqlitePool, id: &str, stages: &str) -> Result<(), StorageError> {
    sqlx::query("UPDATE cartridge_runs SET stages = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(stages)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// End a run. Only a run still `running` is changed, so a cancel and a
/// finish racing each other leave whichever came first.
pub async fn finish(
    pool: &SqlitePool,
    id: &str,
    status: &str,
    deliverable: Option<&str>,
    output_path: Option<&str>,
    error: Option<&str>,
) -> Result<bool, StorageError> {
    let r = sqlx::query(
        "UPDATE cartridge_runs SET status = ?, deliverable = ?, output_path = ?, error = ?, \
         updated_at = datetime('now') WHERE id = ? AND status = 'running'",
    )
    .bind(status)
    .bind(deliverable)
    .bind(output_path)
    .bind(error)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(r.rows_affected() > 0)
}

pub async fn get_for_app(
    pool: &SqlitePool,
    app_id: &str,
    id: &str,
) -> Result<Option<RunRow>, StorageError> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM cartridge_runs WHERE app_id = ? AND id = ?"
    ))
    .bind(app_id)
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// A chat's runs, newest first.
pub async fn list_for_session(
    pool: &SqlitePool,
    app_id: &str,
    session_id: &str,
) -> Result<Vec<RunRow>, StorageError> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM cartridge_runs WHERE app_id = ? AND session_id = ? \
         ORDER BY created_at DESC, rowid DESC"
    ))
    .bind(app_id)
    .bind(session_id)
    .fetch_all(pool)
    .await?)
}

/// Mark every run left `running` by a previous process as interrupted.
pub async fn interrupt_running(pool: &SqlitePool) -> Result<u64, StorageError> {
    let r = sqlx::query(
        "UPDATE cartridge_runs SET status = 'interrupted', \
         error = 'The engine restarted while this run was in progress.', \
         updated_at = datetime('now') WHERE status = 'running'",
    )
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

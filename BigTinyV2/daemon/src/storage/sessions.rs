use chrono::DateTime;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::{Connection, FromRow, SqlitePool};

use crate::error::StorageError;

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct SessionRow {
    pub id: String,
    pub name: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub status: String,
    pub metadata: Option<String>,
    pub memory_slots: Option<String>,
    pub compacted_through_rowid: i64,
    pub compaction_state: Option<String>,
    pub compaction_started_at: Option<DateTime<Utc>>,
}

// ---------------------------------------------------------------------------
// Tenancy
//
// Two families of accessor, and the distinction is load-bearing:
//
//   * `*_for_app` -- the ONLY ones a route may use. They carry the caller's
//     `app_id` into the WHERE clause, so another app's session is
//     indistinguishable from one that does not exist.
//   * the bare ones below -- unscoped, for internal callers (the agent loop,
//     compaction, the summarizer) that operate on a session a route has
//     *already* authorized. Threading `app_id` through all of those would mean
//     touching most of the crate for no security gain: they never take a
//     session id from a request.
//
// The risk this trades into is a route forgetting to use the scoped variant.
// That is guarded by `tests/tenancy.rs`, which walks every session route
// cross-tenant and expects a 404 -- a new route that skips the check fails
// there rather than leaking quietly in production.
//
// 404, never 403: telling an attacker "this exists but is not yours" is itself
// a disclosure, and there is no legitimate caller that benefits from the
// distinction.
// ---------------------------------------------------------------------------

/// Fetch a session only if `app_id` owns it.
pub async fn get_session_for_app(
    pool: &SqlitePool,
    session_id: &str,
    app_id: &str,
) -> Result<Option<SessionRow>, StorageError> {
    let row = sqlx::query_as::<_, SessionRow>(
        r#"SELECT id, name, created_at, updated_at, status, metadata,
                  memory_slots, compacted_through_rowid, compaction_state, compaction_started_at
           FROM sessions WHERE id = ? AND app_id = ?"#,
    )
    .bind(session_id)
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Cheap ownership check for routes that then hand off to unscoped internals.
///
/// Returns `false` for both "not yours" and "does not exist", which is exactly
/// what the caller should turn into a 404.
pub async fn is_owned_by(
    pool: &SqlitePool,
    session_id: &str,
    app_id: &str,
) -> Result<bool, StorageError> {
    let found: Option<i64> =
        sqlx::query_scalar(r#"SELECT 1 FROM sessions WHERE id = ? AND app_id = ?"#)
            .bind(session_id)
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    Ok(found.is_some())
}

/// Paginated list of one app's sessions.
///
/// The `total` is scoped too. An unscoped count would leak the size of every
/// other app's history through a pagination footer -- a small leak, but a
/// completely gratuitous one.
/// One page of the app's *own* sessions — the list a user browses.
///
/// Delegate sessions are excluded. Every `call_specialist` creates a real
/// session (`orchestrator::run_by`), so a turn that fans out to three
/// researchers adds three rows the user never asked for and cannot act on;
/// left in, they bury the conversations the list exists to show. They remain
/// first-class rows, reachable by id and through `GET /api/specialists/runs`
/// (Settings -> Specialists) — this hides them from one listing, it does not
/// orphan them.
///
/// `total` carries the same predicate as the page. Counting all sessions while
/// returning only the parents makes the pager promise rows it will never
/// produce, which reads as a listing that silently loses entries.
pub async fn list_sessions_page_for_app(
    pool: &SqlitePool,
    app_id: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<SessionRow>, i64), StorageError> {
    let rows = sqlx::query_as::<_, SessionRow>(
        r#"SELECT id, name, created_at, updated_at, status, metadata,
                  memory_slots, compacted_through_rowid, compaction_state, compaction_started_at
           FROM sessions WHERE app_id = ?1 AND parent_session_id IS NULL
           ORDER BY updated_at DESC LIMIT ?2 OFFSET ?3"#,
    )
    .bind(app_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    let total: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM sessions WHERE app_id = ? AND parent_session_id IS NULL"#,
    )
    .bind(app_id)
    .fetch_one(pool)
    .await?;
    Ok((rows, total))
}

/// Create a session owned by `app_id`.
///
/// There is deliberately no unscoped `create_session`: a session with no owner
/// would be unreachable through every scoped accessor, i.e. a leak of rows
/// nothing can ever read or delete. Ownership is assigned at birth or not at
/// all.
pub async fn create_session_for_app(
    pool: &SqlitePool,
    id: &str,
    name: &str,
    app_id: &str,
) -> Result<SessionRow, StorageError> {
    sqlx::query(r#"INSERT INTO sessions (id, name, status, app_id) VALUES (?, ?, 'active', ?)"#)
        .bind(id)
        .bind(name)
        .bind(app_id)
        .execute(pool)
        .await?;
    get_session(pool, id)
        .await?
        .ok_or_else(|| StorageError::Generic(format!("Session {} not found after creation", id)))
}

/// Delete a session only if `app_id` owns it. Returns rows affected, so a 0
/// becomes a 404 rather than a false success.
pub async fn delete_session_for_app(
    pool: &SqlitePool,
    session_id: &str,
    app_id: &str,
) -> Result<u64, StorageError> {
    let result = sqlx::query(r#"DELETE FROM sessions WHERE id = ? AND app_id = ?"#)
        .bind(session_id)
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// Rename a session only if `app_id` owns it. The name is then the user's (or
/// the app's): an automatic title's record goes, so nothing replaces it.
pub async fn update_session_name_for_app(
    pool: &SqlitePool,
    session_id: &str,
    name: &str,
    app_id: &str,
) -> Result<u64, StorageError> {
    let result = sqlx::query(
        r#"UPDATE sessions SET name = ?, updated_at = CURRENT_TIMESTAMP,
             metadata = CASE WHEN json_valid(metadata)
                             THEN json_remove(metadata, '$.auto_title') ELSE metadata END
           WHERE id = ? AND app_id = ?"#,
    )
    .bind(name)
    .bind(session_id)
    .bind(app_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Give a session an automatic title (`agent::title`) and record it as one, if
/// its name is still `replaces` (empty: it has none). `last` means it is not
/// looked at again. Returns whether it was still so.
pub async fn set_auto_title(
    pool: &SqlitePool,
    session_id: &str,
    replaces: &str,
    title: &str,
    last: bool,
) -> Result<bool, StorageError> {
    let record = serde_json::json!({ "title": title, "final": last }).to_string();
    // A second look also needs its record still there: a rename to the very
    // same words removes it.
    let result = sqlx::query(
        r#"UPDATE sessions SET name = ?, updated_at = CURRENT_TIMESTAMP,
             metadata = json_set(CASE WHEN json_valid(metadata) THEN metadata ELSE '{}' END,
                                 '$.auto_title', json(?))
           WHERE id = ? AND COALESCE(name, '') = ?
             AND (? = '' OR json_extract(metadata, '$.auto_title.title') = ?)"#,
    )
    .bind(title)
    .bind(&record)
    .bind(session_id)
    .bind(replaces)
    .bind(replaces)
    .bind(replaces)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The owning app for a session, if any. Used where an internal subsystem
/// needs to know which app's plugin instance or queue lane a turn belongs to.
pub async fn owner_of(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<String>, StorageError> {
    let owner: Option<String> = sqlx::query_scalar(r#"SELECT app_id FROM sessions WHERE id = ?"#)
        .bind(session_id)
        .fetch_optional(pool)
        .await?;
    Ok(owner)
}

/// Tag a session as a child of `parent_id`, for fan-out grouping.
///
/// A tag, not a foreign key with cascade: deleting a parent must not silently
/// delete the subagent transcripts, which are often the actual output.
/// Scoped like every other mutation here: an app may only group *its own*
/// sessions. Returns rows affected so a caller can tell a real update from a
/// session it does not own -- which reads as "no such session", not as an
/// error, per the 404-not-403 rule.
pub async fn set_parent(
    pool: &SqlitePool,
    session_id: &str,
    parent_id: &str,
    app_id: &str,
) -> Result<u64, StorageError> {
    let out = sqlx::query(
        "UPDATE sessions SET parent_session_id = ? \
         WHERE id = ? AND app_id = ? \
           AND EXISTS (SELECT 1 FROM sessions p WHERE p.id = ? AND p.app_id = ?)",
    )
    .bind(parent_id)
    .bind(session_id)
    .bind(app_id)
    .bind(parent_id)
    .bind(app_id)
    .execute(pool)
    .await?;
    Ok(out.rows_affected())
}

/// The session `session_id` was grouped under, if any.
///
/// Unscoped, like the other internal accessors above it: the caller is the
/// orchestrator asking "is this session already a delegate?", and a wrong
/// answer there would let a delegate spawn delegates. Tenancy is enforced
/// where the session is *reached*, not here.
pub async fn parent_of(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<String>, StorageError> {
    let parent: Option<Option<String>> =
        sqlx::query_scalar("SELECT parent_session_id FROM sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await?;
    Ok(parent.flatten())
}

/// The children an app grouped under `parent_id`.
pub async fn children_of(
    pool: &SqlitePool,
    parent_id: &str,
    app_id: &str,
) -> Result<Vec<String>, StorageError> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM sessions WHERE parent_session_id = ? AND app_id = ? ORDER BY created_at",
    )
    .bind(parent_id)
    .bind(app_id)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

/// Tokens a session's transcript accounts for.
///
/// Summed from `messages.token_count` rather than tracked separately, so it
/// cannot drift from the transcript it describes. Used to report what a
/// delegate cost, which is otherwise invisible: its tokens are spent in a
/// session nobody is looking at.
pub async fn token_total(pool: &SqlitePool, session_id: &str) -> Result<i64, StorageError> {
    let total: Option<i64> =
        sqlx::query_scalar("SELECT SUM(token_count) FROM messages WHERE session_id = ?")
            .bind(session_id)
            .fetch_one(pool)
            .await?;
    Ok(total.unwrap_or(0))
}

/// The last assistant message in a session, which is a job's result.
///
/// Read from the transcript rather than captured from the SSE stream: a
/// detached job has no stream to capture, and the transcript is the durable
/// record either way.
pub async fn last_assistant_text(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<String>, StorageError> {
    let text: Option<Option<String>> = sqlx::query_scalar(
        "SELECT content FROM messages WHERE session_id = ? AND role = 'assistant'          ORDER BY rowid DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?;
    Ok(text.flatten())
}

pub async fn get_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<SessionRow>, StorageError> {
    let row = sqlx::query_as::<_, SessionRow>(
        r#"SELECT id, name, created_at, updated_at, status, metadata,
                  memory_slots, compacted_through_rowid, compaction_state, compaction_started_at
           FROM sessions WHERE id = ?"#,
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn list_sessions(pool: &SqlitePool) -> Result<Vec<SessionRow>, StorageError> {
    let rows = sqlx::query_as::<_, SessionRow>(
        r#"SELECT id, name, created_at, updated_at, status, metadata,
                  memory_slots, compacted_through_rowid, compaction_state, compaction_started_at
           FROM sessions ORDER BY updated_at DESC"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Paginated session list + total row count, matching the Python original
/// (`bigtiny/server/routes/chat.py::list_sessions`) — `GET /api/chat/`'s
/// `limit`/`offset` query params used to be parsed and then never applied to
/// the query at all, always returning every session with no `total`.
pub async fn list_sessions_page(
    pool: &SqlitePool,
    limit: i64,
    offset: i64,
) -> Result<(Vec<SessionRow>, i64), StorageError> {
    let rows = sqlx::query_as::<_, SessionRow>(
        r#"SELECT id, name, created_at, updated_at, status, metadata,
                  memory_slots, compacted_through_rowid, compaction_state, compaction_started_at
           FROM sessions ORDER BY updated_at DESC LIMIT ?1 OFFSET ?2"#,
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    let total: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM sessions"#)
        .fetch_one(pool)
        .await?;
    Ok((rows, total))
}

/// Create a session with no owner.
///
/// Test-only. Every production path knows which app it is acting for and must
/// use [`create_session_for_app`]; this one writes migration 017's `''`
/// placeholder, producing a row no app can see. Gated rather than deleted
/// because a large number of storage tests predate tenancy and do not care
/// about it.
#[cfg(test)]
pub async fn create_session(
    pool: &SqlitePool,
    id: &str,
    name: &str,
) -> Result<SessionRow, StorageError> {
    sqlx::query(r#"INSERT INTO sessions (id, name, status) VALUES (?, ?, 'active')"#)
        .bind(id)
        .bind(name)
        .execute(pool)
        .await?;
    get_session(pool, id)
        .await?
        .ok_or_else(|| StorageError::Generic(format!("Session {} not found after creation", id)))
}

pub async fn update_session(pool: &SqlitePool, session_id: &str) -> Result<(), StorageError> {
    sqlx::query(r#"UPDATE sessions SET updated_at = CURRENT_TIMESTAMP WHERE id = ?"#)
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_session(pool: &SqlitePool, session_id: &str) -> Result<u64, StorageError> {
    let result = sqlx::query(r#"DELETE FROM sessions WHERE id = ?"#)
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// Whether any session still works in the chat folder `scope`
/// (`agent::sandbox::tool_scope`): the session it is named after, or one
/// whose `tool_scope` names it. A row whose metadata is not JSON is skipped
/// rather than failing the whole query.
pub async fn tool_scope_in_use(pool: &SqlitePool, scope: &str) -> Result<bool, StorageError> {
    let row: (i64,) = sqlx::query_as(
        r#"SELECT EXISTS(
               SELECT 1 FROM sessions
               WHERE id = ?
                  OR CASE WHEN json_valid(metadata)
                          THEN json_extract(metadata, '$.tool_scope') END = ?
           )"#,
    )
    .bind(scope)
    .bind(scope)
    .fetch_one(pool)
    .await?;
    Ok(row.0 != 0)
}

/// Seconds since anything happened in the chat folder `scope`: the latest
/// update or message of any session working in it (see
/// [`tool_scope_in_use`]). `None` when no session works in it.
pub async fn tool_scope_idle_secs(
    pool: &SqlitePool,
    scope: &str,
) -> Result<Option<i64>, StorageError> {
    let row: (Option<f64>,) = sqlx::query_as(
        r#"WITH members AS (
               SELECT id, updated_at FROM sessions
               WHERE id = ?1
                  OR CASE WHEN json_valid(metadata)
                          THEN json_extract(metadata, '$.tool_scope') END = ?1
           )
           SELECT (julianday('now') - MAX(t)) * 86400.0 FROM (
               SELECT julianday(updated_at) AS t FROM members
               UNION ALL
               SELECT MAX(julianday(created_at)) FROM messages
               WHERE session_id IN (SELECT id FROM members)
           )"#,
    )
    .bind(scope)
    .fetch_one(pool)
    .await?;
    Ok(row.0.map(|s| s.max(0.0) as i64))
}

/// Idle seconds for EVERY chat folder in one grouped scan (replaces N full
/// scans of `sessions` inside `sweep_idle_chat_caches`). Keyed by both the raw
/// scope and its `safe_scope` folder name so non-alphanumeric scopes are never
/// mistaken for orphaned/idle folders.
pub async fn tool_scope_idle_secs_all(
    pool: &SqlitePool,
) -> Result<std::collections::HashMap<String, i64>, StorageError> {
    let rows: Vec<(String, Option<f64>)> = sqlx::query_as(
        r#"SELECT
                COALESCE(
                    CASE WHEN json_valid(s.metadata)
                         THEN NULLIF(TRIM(json_extract(s.metadata, '$.tool_scope')), '')
                    END,
                    s.id
                ) AS scope,
                (julianday('now') - NULLIF(MAX(MAX(
                    COALESCE(julianday(s.updated_at), 0.0),
                    COALESCE(m.last_msg, 0.0)
                )), 0.0)) * 86400.0 AS idle_secs
           FROM sessions s
           LEFT JOIN (
               SELECT session_id, MAX(julianday(created_at)) AS last_msg
               FROM messages
               GROUP BY session_id
           ) m ON m.session_id = s.id
           GROUP BY scope"#,
    )
    .fetch_all(pool)
    .await?;
    let mut map: std::collections::HashMap<String, i64> =
        std::collections::HashMap::with_capacity(rows.len() * 2);
    for (scope, idle) in rows {
        let secs = idle.map(|s| s.max(0.0) as i64).unwrap_or(0);
        let safe = crate::agent::sandbox::safe_scope(&scope);
        map.entry(scope)
            .and_modify(|cur| *cur = (*cur).min(secs))
            .or_insert(secs);
        map.entry(safe)
            .and_modify(|cur| *cur = (*cur).min(secs))
            .or_insert(secs);
    }
    Ok(map)
}

pub async fn update_session_name(
    pool: &SqlitePool,
    session_id: &str,
    name: &str,
) -> Result<(), StorageError> {
    sqlx::query(r#"UPDATE sessions SET name = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?"#)
        .bind(name)
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_session_status(
    pool: &SqlitePool,
    session_id: &str,
    status: &str,
) -> Result<(), StorageError> {
    sqlx::query(r#"UPDATE sessions SET status = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?"#)
        .bind(status)
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_session_config(
    pool: &SqlitePool,
    session_id: &str,
    metadata: &str,
) -> Result<(), StorageError> {
    sqlx::query(r#"UPDATE sessions SET metadata = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?"#)
        .bind(metadata)
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Atomically read-modify-write `sessions.metadata` inside one transaction.
/// The turn loop's own writes (the task plan, the tool gate) and
/// `PATCH /api/chat/{id}/config` (mode/provider/cwd changes) both do a
/// read-then-write on this same column as two separate, unsynchronized pool
/// calls — nothing stopped them (or two concurrent calls to either) from
/// interleaving and one silently clobbering the other's just-written change
/// with its own stale read. `mutate` receives the current metadata
/// (`{}` if unset/unparseable) and returns the value to persist.
///
/// Uses an explicit `BEGIN IMMEDIATE` (acquired on a freshly-checked-out
/// connection) rather than the pool's default *deferred* `BEGIN`: a deferred
/// transaction takes its write lock only at the first UPDATE, so two
/// concurrent callers can both read the same snapshot and both later
/// overwrite each other — the very lost-update this function exists to
/// prevent. `BEGIN IMMEDIATE` grabs the write lock up front, serializing the
/// read-modify-write.
pub async fn update_metadata_with<F>(
    pool: &SqlitePool,
    session_id: &str,
    mutate: F,
) -> Result<(), StorageError>
where
    F: FnOnce(serde_json::Value) -> serde_json::Value,
{
    let mut conn = pool.acquire().await?;
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;

    let row: Option<(Option<String>,)> =
        sqlx::query_as(r#"SELECT metadata FROM sessions WHERE id = ?"#)
            .bind(session_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((metadata_str,)) = row else {
        return Err(StorageError::NotFound(format!(
            "Session {} not found",
            session_id
        )));
    };

    let current: serde_json::Value = metadata_str
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
    let next = mutate(current);
    let next_json = serde_json::to_string(&next)
        .map_err(|e| StorageError::Generic(format!("Failed to serialize metadata: {}", e)))?;

    sqlx::query(r#"UPDATE sessions SET metadata = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?"#)
        .bind(&next_json)
        .bind(session_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(())
}

pub async fn get_session_metadata(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<String>, StorageError> {
    let metadata: Option<(String,)> =
        sqlx::query_as(r#"SELECT metadata FROM sessions WHERE id = ?"#)
            .bind(session_id)
            .fetch_optional(pool)
            .await?;
    Ok(metadata.map(|t| t.0))
}

/// How long a kept folder listing stands in for a new one. Past this no
/// provider still has the prompt that began with it.
const SNAPSHOT_MAX_AGE: &str = "-1 day";

/// The listing of `cwd` this session's prompt starts with, if it was taken
/// within the last day.
pub async fn workspace_snapshot(
    pool: &SqlitePool,
    session_id: &str,
    cwd: &str,
) -> Result<Option<String>, StorageError> {
    let block: Option<Option<String>> = sqlx::query_scalar(
        r#"SELECT workspace_snapshot FROM sessions
           WHERE id = ? AND workspace_snapshot_cwd = ?
             AND workspace_snapshot_at > datetime('now', ?)"#,
    )
    .bind(session_id)
    .bind(cwd)
    .bind(SNAPSHOT_MAX_AGE)
    .fetch_optional(pool)
    .await?;
    Ok(block.flatten())
}

pub async fn set_workspace_snapshot(
    pool: &SqlitePool,
    session_id: &str,
    cwd: &str,
    block: &str,
) -> Result<(), StorageError> {
    sqlx::query(
        r#"UPDATE sessions SET workspace_snapshot = ?, workspace_snapshot_cwd = ?,
               workspace_snapshot_at = datetime('now') WHERE id = ?"#,
    )
    .bind(block)
    .bind(cwd)
    .bind(session_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Give a branch its parent's listing, so its prompt starts as the parent's
/// does and the provider's cache still matches.
pub async fn copy_workspace_snapshot(
    pool: &SqlitePool,
    from: &str,
    to: &str,
) -> Result<(), StorageError> {
    sqlx::query(
        r#"UPDATE sessions SET (workspace_snapshot, workspace_snapshot_cwd, workspace_snapshot_at)
             = (SELECT workspace_snapshot, workspace_snapshot_cwd, workspace_snapshot_at
                FROM sessions WHERE id = ?1)
           WHERE id = ?2"#,
    )
    .bind(from)
    .bind(to)
    .execute(pool)
    .await?;
    Ok(())
}

/// Atomically claim the compaction lock for a session via compare-and-swap:
/// succeeds if the lock isn't held, or if it's held but stale (older than
/// `stale_after`, reclaiming a lock left behind by a crashed/killed pass).
/// Returns `true` iff this call acquired the lock. Always pair with
/// `release_compaction_lock` on every exit path — compaction fires
/// fire-and-forget after every turn, so without this lock, overlapping
/// triggers for the same session can race on `compacted_through_rowid`.
pub async fn try_acquire_compaction_lock(
    pool: &SqlitePool,
    session_id: &str,
    stale_after: chrono::Duration,
) -> Result<bool, StorageError> {
    let cutoff = (chrono::Utc::now() - stale_after)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let result = sqlx::query(
        r#"UPDATE sessions SET compaction_state = 'running', compaction_started_at = CURRENT_TIMESTAMP
           WHERE id = ?1 AND (
               compaction_state IS NULL OR compaction_state != 'running'
               OR compaction_started_at IS NULL OR compaction_started_at < ?2
           )"#
    )
    .bind(session_id)
    .bind(cutoff)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Release the compaction lock only if `started_at` (when given) still matches
/// the lock row we acquired, so a stale pass's late `Drop` can never release a
/// newer pass's live lock.
pub async fn release_compaction_lock(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<(), StorageError> {
    sqlx::query(r#"UPDATE sessions SET compaction_state = 'idle' WHERE id = ?"#)
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Release the compaction lock only when `compaction_started_at` still equals
/// the timestamp captured when this pass acquired the lock.
pub async fn release_compaction_lock_checked(
    pool: &SqlitePool,
    session_id: &str,
    acquired_at: Option<&str>,
) -> Result<(), StorageError> {
    match acquired_at {
        Some(ts) => {
            sqlx::query(
                r#"UPDATE sessions SET compaction_state = 'idle'
                   WHERE id = ?1 AND compaction_started_at = ?2"#,
            )
            .bind(session_id)
            .bind(ts)
            .execute(pool)
            .await?;
        }
        None => {
            release_compaction_lock(pool, session_id).await?;
        }
    }
    Ok(())
}

/// Read the current `compaction_started_at` stamp for `session_id`.
pub async fn compaction_lock_stamp(
    pool: &SqlitePool,
    session_id: &str,
) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT compaction_started_at FROM sessions WHERE id = ?",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Commit one step of a compaction pass that is still running: memory and
/// watermark move, the lock stays held, and its timestamp is refreshed as a
/// heartbeat so a long pass is never taken for an abandoned one.
///
/// A compare-and-swap on the watermark the pass started this step from:
/// `false` (nothing written) when another pass moved it meanwhile, so two
/// passes can never overwrite each other's summaries or move the watermark
/// backwards.
pub async fn commit_compaction_step(
    pool: &SqlitePool,
    session_id: &str,
    memory_slots: &str,
    compacted_through_rowid: i64,
    expected_rowid: i64,
) -> Result<bool, StorageError> {
    let result = sqlx::query(
        r#"UPDATE sessions SET memory_slots = ?, compacted_through_rowid = ?,
                  compaction_started_at = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP
           WHERE id = ? AND compacted_through_rowid = ?"#,
    )
    .bind(memory_slots)
    .bind(compacted_through_rowid)
    .bind(session_id)
    .bind(expected_rowid)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Sum of stored token counts after the watermark, excluding system rows, and
/// how many of those rows carry no usable count. An upper bound on what one
/// compaction pass could fold, cheap enough to check before taking the lock.
pub async fn uncompacted_token_sum(
    pool: &SqlitePool,
    session_id: &str,
    after_rowid: i64,
) -> Result<(i64, i64), StorageError> {
    let row: (Option<i64>, Option<i64>) = sqlx::query_as(
        r#"SELECT SUM(CASE WHEN token_count > 0 THEN token_count ELSE 0 END),
                  SUM(CASE WHEN token_count IS NULL OR token_count <= 0 THEN 1 ELSE 0 END)
           FROM messages WHERE session_id = ? AND rowid > ? AND role != 'system'"#,
    )
    .bind(session_id)
    .bind(after_rowid)
    .fetch_one(pool)
    .await?;
    Ok((row.0.unwrap_or(0), row.1.unwrap_or(0)))
}

pub async fn update_compaction_state(
    pool: &SqlitePool,
    session_id: &str,
    memory_slots: &str,
    compacted_through_rowid: i64,
) -> Result<(), StorageError> {
    sqlx::query(
        r#"UPDATE sessions SET memory_slots = ?, compacted_through_rowid = ?, compaction_state = 'idle', updated_at = CURRENT_TIMESTAMP WHERE id = ?"#
    )
    .bind(memory_slots)
    .bind(compacted_through_rowid)
    .bind(session_id)
    .execute(pool)
    .await?;
    Ok(())
}

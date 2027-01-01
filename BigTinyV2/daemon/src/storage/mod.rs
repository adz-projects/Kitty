pub mod app_decider;
pub mod app_overnight;
pub mod app_plugins;
pub mod apps;
pub mod cartridge_runs;
pub mod cartridges;
pub mod execution;
pub mod google_accounts;
pub mod hitl_rules;
pub mod jobs;
pub mod mcp_servers;
pub mod messages;
pub mod providers;
pub mod schedules;
pub mod sessions;
pub mod specialists;
pub mod timings;
pub mod usage;

use sqlx::migrate::Migrate;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::SqlitePool;
use std::str::FromStr;

use crate::error::StorageError;

/// How long a statement waits for SQLite's write lock before giving up.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// How long a caller waits for a pool connection.
const ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// SQLite pool size.
///
/// V1 used 4, sized for one client. `save_messages` runs after nearly every
/// tool-loop step, so with several apps each running concurrent turns four
/// connections is a real ceiling reached well before the provider is. WAL is
/// on and `BUSY_TIMEOUT` is 15s, so the extra readers are cheap; writes still
/// serialize on SQLite's single writer regardless of pool size.
const MAX_CONNECTIONS: u32 = 16;

/// Retention sweep cadence after the one at boot.
const RETENTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
/// Age past which finished `execution_history` rows and `llm_timings` are
/// pruned. Both are diagnostics, not user data — a month of either is far
/// more than anyone reads.
const RETENTION_DAYS: i64 = 30;
/// Most recent messages kept per session. Compaction already summarizes what
/// falls out of the context window, so older raw rows past this are dead
/// weight in a session nobody is going to scroll that far back through.
const MAX_MESSAGES_PER_SESSION: i64 = 5_000;

pub struct Database {
    pool: SqlitePool,
}

impl Database {
    /// `path == "sqlite::memory:"` (or any other in-memory sqlite URL) is
    /// passed straight through — `SqliteConnectOptions::from_str` handles
    /// that form itself. A real file path is *not* auto-created by sqlx by
    /// default (`create_if_missing` is `false` unless set explicitly), so a
    /// first-ever run against a fresh data directory would otherwise fail
    /// with "unable to open database file" — this only ever went unnoticed
    /// because every test in this crate uses an in-memory DB.
    pub async fn connect(path: &str) -> Result<Self, StorageError> {
        let options = if path.starts_with("sqlite:") || path.contains("::memory:") {
            SqliteConnectOptions::from_str(path)
                .map_err(|e| StorageError::Generic(e.to_string()))?
        } else {
            if let Some(parent) = std::path::Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        StorageError::Generic(format!(
                            "failed to create {}: {}",
                            parent.display(),
                            e
                        ))
                    })?;
                }
            }
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
        };

        // `foreign_keys` is a *per-connection* pragma, so the previous
        // `PRAGMA foreign_keys = ON` run via `execute(&pool)` only ever
        // reached whichever single connection the pool handed out — it was
        // never what actually kept 012's `ON DELETE CASCADE` working. What
        // does is sqlx's own default, which registers the pragma on every
        // connection it opens (`SqliteConnectOptions::default`). Stating it
        // here is redundant with that default but load-bearing as
        // documentation: the cascade delete depends on it, and a future
        // options rewrite that drops it would break session deletion in a way
        // that only shows up at runtime.
        //
        // `journal_mode = WAL` stays a one-shot below: it is a persistent
        // database-level property, not a per-connection one.
        //
        // `busy_timeout` and `synchronous` are set here for the same reason
        // (per-connection pragmas), and both defaults are a poor fit for this
        // workload on a phone. sqlx's 5s `busy_timeout` is short against
        // Android's throttled storage under the write burst every agent step
        // produces (message rows + tool calls + timings + session metadata),
        // and `synchronous = FULL` fsyncs on every one of those commits. In
        // WAL mode `NORMAL` is still crash-safe against a process kill — the
        // case that actually happens here, since Android kills backgrounded
        // apps constantly — and only risks the last commits on OS/power
        // loss, which is the right trade for a chat transcript.
        let options = options
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal);

        // sqlx's default pool is 10 connections. SQLite serializes writers
        // anyway, so extra connections buy nothing but memory and more
        // contention for the write lock; the concurrency that matters here is
        // reads, which WAL serves without blocking.
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await?;
        sqlx::query("PRAGMA journal_mode = WAL")
            .execute(&pool)
            .await?;
        bootstrap_legacy_python_schema(&pool).await?;
        reconcile_line_ending_checksums(&pool).await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        optimize(&pool, true).await;

        // First pass now, then daily. Without this nothing in the daemon ever
        // deleted a row: `llm_timings` and `execution_history` are
        // insert-only and old session messages accumulate forever, and the
        // WAL file grows with no checkpoint — on a phone-sized partition that
        // ends in `SQLITE_FULL`, which turns every route into a 500 while
        // `/api/health` still cheerfully reports healthy.
        //
        // The first pass runs in the background rather than before the engine
        // listens: nothing at startup needs it, and a client waiting for the
        // handshake should not wait on housekeeping.
        let sweep_pool = pool.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(RETENTION_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                retention_sweep(&sweep_pool).await;
            }
        });

        Ok(Self { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

/// Repair `_sqlx_migrations` checksums that differ from the embedded
/// migrations **only** by line endings.
///
/// # The failure this exists to prevent
///
/// `sqlx::migrate!` hashes the *bytes* of each `.sql` file at compile time and
/// refuses to open a database whose recorded checksum disagrees — "migration N
/// was previously applied but has been modified". That is the right default:
/// it catches someone editing a migration that has already run.
///
/// But this repository normalizes text to LF on checkout (`.gitattributes`:
/// `* text=auto eol=lf`), while a working tree that predates that rule still
/// holds CRLF until git next rewrites the file. So the *same logical migration*
/// hashes differently depending on which side of a checkout produced the
/// database. Concretely: V1's migrations sit CRLF in an older working tree, V2
/// inherited byte-identical copies that a later checkout normalized to LF, and
/// a daemon built from the normalized tree then refuses every database V1 ever
/// created — including one the V2 importer had just successfully migrated.
/// A successful migration producing an unopenable database is the worst
/// possible shape for this bug, and nothing in the test suite could see it,
/// because tests build and run from one consistent tree.
///
/// # Why this is safe
///
/// It is deliberately *not* "trust the database". A stored checksum is
/// rewritten only when hashing the embedded SQL with its line endings
/// converted reproduces that exact stored checksum — proving the difference is
/// line endings and nothing else. A migration whose content genuinely changed
/// matches neither variant and is left alone for `sqlx` to reject, which is
/// what should happen.
async fn reconcile_line_ending_checksums(pool: &SqlitePool) -> Result<(), StorageError> {
    use sha2::{Digest, Sha384};

    // Nothing to reconcile before the table exists (a brand-new database).
    let exists: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(pool)
    .await?;
    if exists.is_none() {
        return Ok(());
    }

    let checksum_of = |sql: &str| -> Vec<u8> {
        let mut h = Sha384::new();
        h.update(sql.as_bytes());
        h.finalize().to_vec()
    };

    for migration in sqlx::migrate!("./migrations").iter() {
        let version = migration.version;
        let stored: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = ?")
                .bind(version)
                .fetch_optional(pool)
                .await?;
        let Some(stored) = stored else { continue };
        if stored == migration.checksum.as_ref() {
            continue;
        }

        // The two line-ending renderings of the same text. `\r\n -> \n` first
        // so a mixed file collapses cleanly before being expanded again.
        let lf = migration.sql.replace("\r\n", "\n");
        let crlf = lf.replace('\n', "\r\n");
        if checksum_of(&lf) == stored || checksum_of(&crlf) == stored {
            sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
                .bind(migration.checksum.as_ref())
                .bind(version)
                .execute(pool)
                .await?;
            tracing::info!(
                version,
                "migration checksum differed only by line endings; reconciled"
            );
        }
    }
    Ok(())
}

/// BigTiny's Python daemon (`plugins/bigtiny/bigtiny/storage.py`) tracks its
/// own hand-rolled `schema_version` table and has never heard of sqlx's
/// `_sqlx_migrations` bookkeeping table. Opening an existing Python-created
/// `bigtiny.db` with a blind `sqlx::migrate!(...).run()` would try to
/// re-apply every migration starting from version 1 — and several of them
/// are plain `ALTER TABLE ... ADD COLUMN` statements, which are not
/// idempotent, so the very first one against a column that already exists
/// fails with "duplicate column name" and the daemon refuses to start
/// against any pre-existing user database (confirmed against a real
/// Python-initialized `bigtiny.db`, which was sitting at `schema_version`
/// max version 5 — not even fully caught up to this crate's migration set).
///
/// If this looks like a legacy Python-initialized database (a
/// `schema_version` table exists, sqlx's own bookkeeping table doesn't yet),
/// this pre-seeds `_sqlx_migrations` with synthetic "already applied" rows
/// for every version already recorded in `schema_version`, using this
/// crate's own compile-time-embedded migration checksums — so the
/// `sqlx::migrate!(...).run()` call right after this correctly treats those
/// versions as already done (checksums match, since the SQL is identical —
/// this crate's migrations were ported 1:1 from the Python ones) and only
/// applies whatever versions come after. A no-op for a fresh database or one
/// this daemon has already opened before.
async fn bootstrap_legacy_python_schema(pool: &SqlitePool) -> Result<(), StorageError> {
    let has_legacy_table: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'",
    )
    .fetch_one(pool)
    .await?;
    if has_legacy_table == 0 {
        return Ok(());
    }

    let max_version: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_version")
            .fetch_one(pool)
            .await?;
    if max_version == 0 {
        return Ok(());
    }

    let migrator = sqlx::migrate!("./migrations");
    let legacy_rows: Vec<_> = migrator
        .iter()
        .filter(|m| m.version <= max_version)
        .collect();

    // If every legacy version is already recorded, the bootstrap is complete
    // (this is the normal second-open path, and also the pre-fix crash state
    // where only *some* rows made it in). Otherwise finish seeding below.
    // `_sqlx_migrations` may not exist yet on a first open, so probe
    // `sqlite_master` first (a straight COUNT on the table would error).
    let has_sqlx_table: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_one(pool)
    .await?;
    let recorded: i64 = if has_sqlx_table > 0 {
        sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version <= ?1")
            .bind(max_version)
            .fetch_one(pool)
            .await?
    } else {
        0
    };
    if (recorded as usize) >= legacy_rows.len() {
        return Ok(());
    }

    // Seed the missing synthetic "already applied" rows atomically. A crash
    // mid-loop would leave a *partial* `_sqlx_migrations` table; the next
    // boot's completeness check would then still see rows missing, so
    // `sqlx::migrate!` would re-apply the already-done ALTER TABLEs and brick
    // the daemon with "duplicate column name". `BEGIN IMMEDIATE` takes the
    // write lock up front so this can't deadlock against a concurrent reader.
    let mut conn = pool.acquire().await?;
    conn.ensure_migrations_table()
        .await
        .map_err(|e| StorageError::Generic(e.to_string()))?;

    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    for m in &legacy_rows {
        if let Err(e) = sqlx::query(
            "INSERT OR IGNORE INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (?1, ?2, TRUE, ?3, -1)",
        )
        .bind(m.version)
        .bind(m.description.as_ref())
        .bind(m.checksum.as_ref())
        .execute(&mut *conn)
        .await
        {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Err(e.into());
        }
    }
    sqlx::query("COMMIT").execute(&mut *conn).await?;

    Ok(())
}

/// Bounded, idempotent cleanup of the tables nothing else ever deletes from.
/// Deliberately conservative — each step is a plain `DELETE` guarded so it
/// can only ever remove diagnostics or already-summarized history, and every
/// failure is logged and stepped over rather than aborting the sweep, since
/// a partial sweep is still better than none.
/// Refresh the query planner's statistics: at open, gather them where missing
/// (`0x10002`); daily, only where the data changed enough to matter. Bounded
/// by `analysis_limit`, so a large database costs milliseconds, not seconds.
/// Without statistics SQLite guesses every index is selective; a memory
/// store's recall ran up to 10x slower that way (Kitty 1.5.2).
/// Delete a session's messages that are both at or below its compaction
/// watermark and older than its newest `keep`.
///
/// Ranks each compacted session's messages once. The previous form asked,
/// for every candidate row, for its session's newest `keep` rows again (a
/// correlated `NOT IN ... ORDER BY rowid DESC LIMIT ?`), which grew with the
/// square of the session's length: 17 s for one 6,000-message session, 67 s
/// for 24,000, where this takes under 0.1 s and deletes the same rows.
async fn prune_compacted_messages(pool: &SqlitePool, keep: i64) -> Result<u64, sqlx::Error> {
    let r = sqlx::query(
        "DELETE FROM messages WHERE rowid IN ( \
             SELECT rid FROM ( \
                 SELECT m.rowid AS rid, s.compacted_through_rowid AS mark, \
                        ROW_NUMBER() OVER ( \
                            PARTITION BY m.session_id ORDER BY m.rowid DESC \
                        ) AS rn, \
                        MIN(CASE WHEN m.role = 'user' THEN m.rowid END) OVER ( \
                            PARTITION BY m.session_id \
                        ) AS first_user_rid \
                 FROM messages m JOIN sessions s ON s.id = m.session_id \
                 WHERE s.compacted_through_rowid > 0 \
             ) \
             WHERE rn > ? AND rid <= mark AND (first_user_rid IS NULL OR rid != first_user_rid) \
         )",
    )
    .bind(keep)
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

async fn optimize(pool: &SqlitePool, at_open: bool) {
    let Ok(mut conn) = pool.acquire().await else { return };
    let _ = sqlx::query("PRAGMA analysis_limit=1000").execute(&mut *conn).await;
    let sql = if at_open { "PRAGMA optimize=0x10002" } else { "PRAGMA optimize" };
    if let Err(e) = sqlx::query(sql).execute(&mut *conn).await {
        tracing::debug!("storage: {sql} failed ({e})");
    }
}

pub async fn retention_sweep(pool: &SqlitePool) {
    let cutoff = format!("-{RETENTION_DAYS} days");

    // Expired cache entries. Their own TTL governs them, so this is not
    // subject to `RETENTION_DAYS` -- it only reclaims rows already dead.
    match crate::provider::response_cache::sweep(pool).await {
        Ok(n) if n > 0 => tracing::info!("retention: pruned {n} expired cache entries"),
        Ok(_) => {}
        Err(e) => tracing::warn!("retention: response_cache prune failed: {e}"),
    }

    // Exchange notes whose starting user message is already at or below the
    // session's compaction watermark will never be read again.
    let notes = sqlx::query(
        "DELETE FROM exchange_notes \
         WHERE EXISTS ( \
             SELECT 1 FROM sessions s \
             WHERE s.id = exchange_notes.session_id \
               AND s.compacted_through_rowid > 0 \
               AND exchange_notes.user_rowid <= s.compacted_through_rowid \
         )",
    )
    .execute(pool)
    .await;
    match notes {
        Ok(r) if r.rows_affected() > 0 => {
            tracing::info!("retention: pruned {} compacted exchange_notes rows", r.rows_affected());
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("retention: exchange_notes prune failed: {e}"),
    }

    // Finished executions only — a `running` row belongs to a job that may
    // still be going (or that crashed, which is worth keeping visible).
    let executions = sqlx::query(
        "DELETE FROM execution_history \
         WHERE status IN ('completed', 'failed', 'cancelled') \
           AND COALESCE(completed_at, started_at) < datetime('now', ?)",
    )
    .bind(&cutoff)
    .execute(pool)
    .await;
    match executions {
        Ok(r) if r.rows_affected() > 0 => {
            tracing::info!(
                "retention: pruned {} execution_history rows",
                r.rows_affected()
            );
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("retention: execution_history prune failed: {e}"),
    }

    let timings = sqlx::query("DELETE FROM llm_timings WHERE created_at < datetime('now', ?)")
        .bind(&cutoff)
        .execute(pool)
        .await;
    match timings {
        Ok(r) if r.rows_affected() > 0 => {
            tracing::info!("retention: pruned {} llm_timings rows", r.rows_affected());
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("retention: llm_timings prune failed: {e}"),
    }

    // Expired response-cache rows. `get` already refuses to serve them, so
    // this reclaims space rather than fixing correctness -- but nothing else
    // deletes them, and a pipeline is exactly the workload that writes many.
    match crate::provider::response_cache::prune_expired(pool).await {
        Ok(n) if n > 0 => tracing::info!("retention: pruned {n} expired response_cache rows"),
        Ok(_) => {}
        Err(e) => tracing::warn!("retention: response_cache prune failed: {e}"),
    }

    // Cap raw messages per session. Two guards make this safe to run blind:
    // only rows beyond the newest `MAX_MESSAGES_PER_SESSION` are considered,
    // and only rows at or below the session's compaction watermark — i.e.
    // content already folded into `memory_slots`, never anything the context
    // builder could still need verbatim.
    match prune_compacted_messages(pool, MAX_MESSAGES_PER_SESSION).await {
        Ok(n) if n > 0 => tracing::info!("retention: pruned {n} compacted message rows"),
        Ok(_) => {}
        Err(e) => tracing::warn!("retention: message prune failed: {e}"),
    }

    // Fold the WAL back into the main database and truncate it. Without this
    // the WAL only ever grows: sqlx keeps pooled connections open, so SQLite's
    // own auto-checkpoint-on-last-close never fires in a long-lived daemon.
    // `TRUNCATE` blocks on active readers, and answering "couldn't checkpoint
    // right now" is fine — the next sweep tries again.
    if let Err(e) = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(pool)
        .await
    {
        tracing::debug!("retention: wal checkpoint skipped: {e}");
    }

    optimize(pool, false).await;
}

#[cfg(test)]
mod tests {
    use sqlx::SqlitePool;

    use super::{
        execution, hitl_rules, mcp_servers, messages, providers, schedules, sessions, timings,
    };

    /// API 3 retires the research ledger (`040_retire_research.sql`): a run
    /// still going gets one note in its chat, a finished one none, and the
    /// tables and the ledger's MCP row go.
    #[tokio::test]
    async fn retiring_research_tells_the_chats_of_runs_still_going() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let full = sqlx::migrate!("./migrations");
        let mut before = sqlx::migrate!("./migrations");
        before.migrations = full
            .migrations
            .iter()
            .filter(|m| m.version < 40)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        before.run(&pool).await.unwrap();

        for sql in [
            "INSERT INTO sessions (id, name) VALUES ('going', 'a'), ('over', 'b')",
            "INSERT INTO research_runs (id, app_id, session_id, brief, status, max_turns) \
             VALUES ('r1', 'kitty', 'going', 'tea', 'researching', 4), \
                    ('r2', 'kitty', 'over', 'tea', 'done', 4)",
            "INSERT INTO mcp_servers (id, name, transport, command) \
             VALUES ('m1', 'research', 'in_process', 'research'), \
                    ('m2', 'tidy', 'in_process', 'tidy')",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        full.run(&pool).await.unwrap();

        let notes: Vec<(String, String, String)> =
            sqlx::query_as("SELECT session_id, role, content FROM messages")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!((notes[0].0.as_str(), notes[0].1.as_str()), ("going", "assistant"));
        assert!(notes[0].2.contains("/deepresearch"));

        let left: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE name LIKE 'research%' ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(left.is_empty(), "{left:?}");
        let servers: Vec<String> = sqlx::query_scalar("SELECT name FROM mcp_servers")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(servers, ["tidy"]);
    }

    async fn get_test_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("PRAGMA journal_mode = WAL")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn a_folder_listing_outlives_a_restart_for_a_day_and_goes_to_a_branch() {
        use sessions::{copy_workspace_snapshot, set_workspace_snapshot, workspace_snapshot};
        let pool = get_test_pool().await;
        for id in ["a", "b"] {
            sessions::create_session(&pool, id, "").await.unwrap();
        }
        set_workspace_snapshot(&pool, "a", "/w", "listing")
            .await
            .unwrap();
        copy_workspace_snapshot(&pool, "a", "b").await.unwrap();
        for id in ["a", "b"] {
            let got = workspace_snapshot(&pool, id, "/w").await.unwrap();
            assert_eq!(got.as_deref(), Some("listing"));
        }
        assert_eq!(
            workspace_snapshot(&pool, "a", "/other").await.unwrap(),
            None
        );
        sqlx::query("UPDATE sessions SET workspace_snapshot_at = datetime('now', '-2 days')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(workspace_snapshot(&pool, "a", "/w").await.unwrap(), None);
    }

    /// The usage list moves out of each session's metadata, in order, and
    /// leaves the rest of the metadata (and rows without any) alone.
    #[tokio::test]
    async fn recorded_usage_moves_from_the_metadata_into_its_table() {
        let full = sqlx::migrate!("./migrations");
        let mut before = sqlx::migrate!("./migrations");
        before.migrations = full
            .iter()
            .filter(|m| m.version < 44)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        before.run(&pool).await.unwrap();
        let old = r#"{"cwd":"/w","usage":[{"prompt_tokens":10,"completion_tokens":2,"provider":"p","model":"m"},{"prompt_tokens":20,"completion_tokens":3,"provider":"p","model":"m","cache_read_tokens":0}]}"#;
        for (id, meta) in [
            ("a", Some(old)),
            ("b", Some("not json")),
            ("c", None),
            ("d", Some("{}")),
        ] {
            sessions::create_session(&pool, id, "").await.unwrap();
            sqlx::query("UPDATE sessions SET metadata = ? WHERE id = ?")
                .bind(meta)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        full.run(&pool).await.unwrap();

        let calls = super::usage::history(&pool, "a").await.unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["prompt_tokens"], 10);
        assert!(calls[0].get("cache_read_tokens").is_none());
        assert_eq!(calls[1]["cache_read_tokens"], 0);
        let meta = |id: &'static str| sessions::get_session_metadata(&pool, id);
        assert_eq!(meta("a").await.unwrap().unwrap(), r#"{"cwd":"/w"}"#);
        assert_eq!(meta("b").await.unwrap().unwrap(), "not json");
        assert_eq!(super::usage::totals(&pool, "b").await.unwrap().calls, 0);
    }

    /// Nothing in the daemon ever deleted a row before the retention sweep,
    /// so `llm_timings` and `execution_history` grew forever. Old finished
    /// rows must go; recent rows and rows still `running` must stay.
    #[tokio::test]
    async fn retention_sweep_prunes_old_diagnostics_but_keeps_recent_and_running() {
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "s1", "Test").await.unwrap();

        for (id, status, when) in [
            ("old-done", "completed", "-90 days"),
            ("old-failed", "failed", "-90 days"),
            ("old-running", "running", "-90 days"),
            ("fresh-done", "completed", "-1 days"),
        ] {
            sqlx::query(
                "INSERT INTO execution_history (id, session_id, trigger_type, status, started_at, completed_at)                  VALUES (?, 's1', 'schedule', ?, datetime('now', ?), datetime('now', ?))",
            )
            .bind(id)
            .bind(status)
            .bind(when)
            .bind(when)
            .execute(&pool)
            .await
            .unwrap();
        }
        for (id, when) in [("old-timing", "-90 days"), ("fresh-timing", "-1 days")] {
            sqlx::query(
                "INSERT INTO llm_timings (id, session_id, created_at)                  VALUES (?, 's1', datetime('now', ?))",
            )
            .bind(id)
            .bind(when)
            .execute(&pool)
            .await
            .unwrap();
        }

        super::retention_sweep(&pool).await;

        let kept_execs: Vec<String> =
            sqlx::query_scalar("SELECT id FROM execution_history ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            kept_execs,
            vec!["fresh-done".to_string(), "old-running".to_string()],
            "only aged-out FINISHED executions may be pruned"
        );

        let kept_timings: Vec<String> = sqlx::query_scalar("SELECT id FROM llm_timings")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(kept_timings, vec!["fresh-timing".to_string()]);
    }

    /// The message cap must never touch a row the context builder could still
    /// need verbatim — only rows at or below the session's compaction
    /// watermark are eligible, and even then only beyond the recent-message
    /// window. With compaction never having run, nothing may be pruned.
    #[tokio::test]
    async fn retention_sweep_never_prunes_uncompacted_messages() {
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "s1", "Test").await.unwrap();
        for i in 0..20 {
            sqlx::query(
                "INSERT INTO messages (id, session_id, role, content) VALUES (?, 's1', 'user', 'hi')",
            )
            .bind(format!("m{i}"))
            .execute(&pool)
            .await
            .unwrap();
        }

        super::retention_sweep(&pool).await;

        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            remaining, 20,
            "messages the session has not compacted through must survive"
        );
    }

    /// Only rows past the newest `keep` *and* at or below the watermark go;
    /// other sessions are untouched.
    #[tokio::test]
    async fn the_message_prune_keeps_the_newest_and_everything_past_the_watermark() {
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "a", "A").await.unwrap();
        sessions::create_session(&pool, "b", "B").await.unwrap();
        let mut rowids = Vec::new();
        for i in 0..10 {
            for s in ["a", "b"] {
                let r = sqlx::query(
                    "INSERT INTO messages (id, session_id, role, content) VALUES (?, ?, 'user', 'hi')",
                )
                .bind(format!("{s}{i}"))
                .bind(s)
                .execute(&pool)
                .await
                .unwrap();
                if s == "a" {
                    rowids.push(r.last_insert_rowid());
                }
            }
        }
        // Session a compacted through its 6th message; b never compacted.
        sqlx::query("UPDATE sessions SET compacted_through_rowid = ? WHERE id = 'a'")
            .bind(rowids[5])
            .execute(&pool)
            .await
            .unwrap();

        let gone = super::prune_compacted_messages(&pool, 3).await.unwrap();

        let left: Vec<String> =
            sqlx::query_scalar("SELECT id FROM messages WHERE session_id = 'a' ORDER BY rowid")
                .fetch_all(&pool)
                .await
                .unwrap();
        // a0..a5 are compacted and all older than the newest three
        // (a7..a9), so they go, except a0: the session's first user
        // message, which the context builder anchors as the original
        // request. a6 is past the watermark and stays.
        assert_eq!(gone, 5);
        assert_eq!(left, ["a0", "a6", "a7", "a8", "a9"]);
        let b: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id = 'b'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(b, 10);

        // With a larger window the watermark rows inside it stay.
        sqlx::query("UPDATE sessions SET compacted_through_rowid = ? WHERE id = 'b'")
            .bind(i64::MAX)
            .execute(&pool)
            .await
            .unwrap();
        // b0 and b1 are past the newest eight; b0 is b's first user message.
        assert_eq!(super::prune_compacted_messages(&pool, 8).await.unwrap(), 1);
    }

    /// Regression test for the "unable to open database file" bug: connect
    /// to a real file path under a data directory that doesn't exist yet
    /// (matching a fresh install's first run) rather than `sqlite::memory:`.
    #[tokio::test]
    async fn connect_creates_missing_parent_dir_and_db_file() {
        let dir = std::env::temp_dir().join(format!(
            "bigtiny-rust-connect-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db_path = dir.join("bigtiny.db");
        assert!(!dir.exists());

        let db = super::Database::connect(db_path.to_str().unwrap())
            .await
            .unwrap();
        assert!(db_path.exists());

        // The connection is actually usable, not just openable.
        let session = sessions::create_session(db.pool(), "s1", "Test")
            .await
            .unwrap();
        assert_eq!(session.id, "s1");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Simulates a real-world Python-initialized `bigtiny.db`: hand-applies
    /// the Python daemon's V001-V003 SQL verbatim (`plugins/bigtiny/bigtiny/storage.py`)
    /// against a fresh file, including its own `schema_version` bookkeeping
    /// rows — deliberately stopping short of the full migration set, mirroring
    /// a real installed database found sitting at an intermediate version
    /// (schema_version max 5 out of 8) rather than assuming every user is
    /// fully caught up.
    async fn legacy_python_db_at_v003(db_path: &std::path::Path) {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        sqlx::query(
            r#"
            CREATE TABLE schema_version (
                version INTEGER PRIMARY KEY,
                applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                name TEXT,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                status TEXT DEFAULT 'active' CHECK(status IN ('active', 'idle', 'failed', 'archived')),
                metadata TEXT
            );
            CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                role TEXT NOT NULL CHECK(role IN ('user', 'assistant', 'system', 'tool')),
                content TEXT,
                tool_calls TEXT,
                token_count INTEGER DEFAULT 0,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE hitl_rules (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                tool_name TEXT NOT NULL,
                args_pattern TEXT,
                decision TEXT NOT NULL CHECK(decision IN ('allow', 'always_allow', 'reject')),
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE providers (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                provider_type TEXT NOT NULL CHECK(provider_type IN ('openai_compat', 'anthropic')),
                base_url TEXT NOT NULL,
                fallback_priority INTEGER DEFAULT 1,
                config TEXT,
                status TEXT DEFAULT 'disconnected' CHECK(status IN ('connected', 'disconnected', 'error')),
                error_message TEXT,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE mcp_servers (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                transport TEXT NOT NULL CHECK(transport IN ('stdio', 'sse', 'streamable_http', 'in_process')),
                command TEXT,
                args TEXT,
                sse_url TEXT,
                env TEXT,
                status TEXT DEFAULT 'disconnected' CHECK(status IN ('connected', 'disconnected', 'error')),
                error_message TEXT,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE recipes (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                prompt_template TEXT NOT NULL,
                instructions TEXT,
                parameters TEXT,
                required_mcp_servers TEXT,
                system_prompt_layer TEXT,
                max_steps INTEGER DEFAULT 30,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE schedule_jobs (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                cron TEXT NOT NULL,
                recipe_id TEXT NOT NULL REFERENCES recipes(id),
                parameters TEXT,
                enabled INTEGER DEFAULT 1,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE execution_history (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                trigger_type TEXT NOT NULL CHECK(trigger_type IN ('manual', 'schedule', 'recipe', 'subagent')),
                trigger_id TEXT,
                status TEXT NOT NULL CHECK(status IN ('running', 'completed', 'failed', 'cancelled')),
                started_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                completed_at TIMESTAMP,
                result_summary TEXT,
                error_message TEXT
            );
            CREATE INDEX idx_messages_session ON messages(session_id);
            CREATE INDEX idx_execution_session ON execution_history(session_id);
            ALTER TABLE messages ADD COLUMN tool_call_id TEXT;
            ALTER TABLE messages ADD COLUMN content_format TEXT DEFAULT 'text';
            INSERT INTO schema_version (version) VALUES (1), (2), (3);
            INSERT INTO sessions (id, name) VALUES ('legacy-sess', 'Legacy Session');
            INSERT INTO messages (id, session_id, role, content) VALUES ('legacy-msg', 'legacy-sess', 'user', 'hello from python');
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }

    #[tokio::test]
    async fn connect_opens_a_legacy_python_initialized_db_without_erroring() {
        let dir = std::env::temp_dir().join(format!(
            "bigtiny-rust-legacy-db-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("bigtiny.db");

        legacy_python_db_at_v003(&db_path).await;

        // The real regression: this used to fail with "duplicate column
        // name: tool_call_id" (migration 002 re-applied blindly against a
        // column the legacy Python schema already added).
        let db = super::Database::connect(db_path.to_str().unwrap())
            .await
            .expect("connect must succeed against a legacy Python-initialized db");

        // Pre-existing data survived untouched.
        let session = sessions::get_session(db.pool(), "legacy-sess")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.name, Some("Legacy Session".into()));
        let msgs = messages::get_messages_by_session(db.pool(), "legacy-sess")
            .await
            .unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content.as_deref(), Some("hello from python"));

        // And migrations past the legacy database's version (4 onward) were
        // actually applied — e.g. mcp_servers now has the `enabled`/`url`
        // columns from V004/V005, and later tables like `llm_timings` exist.
        mcp_servers::create_server(db.pool(), "srv-1", "test", "stdio", Some("test-app"))
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='llm_timings'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(
            count, 1,
            "expected V008's llm_timings table to have been applied"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Connecting a second time (the daemon restarting against a db it — or
    /// the bootstrap shim — already fully migrated) must stay a no-op, not
    /// re-run the bootstrap or error on an already-populated `_sqlx_migrations`.
    #[tokio::test]
    async fn connect_is_idempotent_across_repeat_opens_of_a_legacy_db() {
        let dir = std::env::temp_dir().join(format!(
            "bigtiny-rust-legacy-db-reopen-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("bigtiny.db");

        legacy_python_db_at_v003(&db_path).await;

        let db1 = super::Database::connect(db_path.to_str().unwrap())
            .await
            .unwrap();
        drop(db1);
        let db2 = super::Database::connect(db_path.to_str().unwrap())
            .await
            .expect("reconnecting to an already-bootstrapped db must succeed");
        let session = sessions::get_session(db2.pool(), "legacy-sess")
            .await
            .unwrap();
        assert!(session.is_some());

        drop(db2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for the mid-bootstrap crash: a `_sqlx_migrations` table
    /// left *partial* (the pre-fix crash state) must not make `sqlx::migrate!`
    /// re-apply the already-done ALTER TABLEs ("duplicate column name") and
    /// brick the daemon. The bootstrap completes the missing rows instead.
    #[tokio::test]
    async fn connect_heals_a_partial_legacy_bootstrap() {
        let dir = std::env::temp_dir().join(format!(
            "bigtiny-rust-legacy-partial-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("bigtiny.db");

        legacy_python_db_at_v003(&db_path).await;

        // Simulate the pre-fix crash state: `_sqlx_migrations` was created and
        // only version 1's synthetic row was seeded before the process died
        // mid-bootstrap (rows used to be inserted one-by-one in autocommit).
        // Versions 2-3 are unrecorded and sqlx has never run past them, so a
        // naive re-open re-applies the already-done ALTER TABLEs.
        let pool = SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE _sqlx_migrations (
                version BIGINT PRIMARY KEY,
                description TEXT NOT NULL,
                installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                success BOOLEAN NOT NULL,
                checksum BLOB NOT NULL,
                execution_time BIGINT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        let m1 = sqlx::migrate!("./migrations")
            .iter()
            .find(|m| m.version == 1)
            .unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (?1, ?2, TRUE, ?3, -1)",
        )
        .bind(m1.version)
        .bind(m1.description.as_ref())
        .bind(m1.checksum.as_ref())
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        // Reconnect must succeed (previously "duplicate column name:
        // tool_call_id"/"content_format" once 002/003 were re-applied) and
        // must re-seed the missing rows so bookkeeping is complete before
        // sqlx runs.
        let db2 = super::Database::connect(db_path.to_str().unwrap())
            .await
            .expect("connect must heal a partial legacy bootstrap");
        let recorded: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version <= 3")
                .fetch_one(db2.pool())
                .await
                .unwrap();
        assert_eq!(
            recorded, 3,
            "expected all 3 legacy versions to be re-seeded"
        );

        let session = sessions::get_session(db2.pool(), "legacy-sess")
            .await
            .unwrap();
        assert!(session.is_some());

        drop(db2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_migrations_apply() {
        let pool = get_test_pool().await;
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sqlite_master WHERE type='table'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            count.0 >= 11,
            "Expected at least 11 tables, got {}",
            count.0
        );
    }

    #[tokio::test]
    async fn test_session_crud() {
        let pool = get_test_pool().await;

        let created = sessions::create_session(&pool, "test-session-1", "Test Session")
            .await
            .unwrap();
        assert_eq!(created.id, "test-session-1");
        assert_eq!(created.name, Some("Test Session".into()));
        assert_eq!(created.status, "active");

        let got = sessions::get_session(&pool, "test-session-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, "test-session-1");

        let list = sessions::list_sessions(&pool).await.unwrap();
        assert_eq!(list.len(), 1);

        sessions::update_session_name(&pool, "test-session-1", "Renamed Session")
            .await
            .unwrap();
        let updated = sessions::get_session(&pool, "test-session-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, Some("Renamed Session".into()));

        sessions::update_session_status(&pool, "test-session-1", "idle")
            .await
            .unwrap();
        let updated = sessions::get_session(&pool, "test-session-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.status, "idle");

        sessions::update_session_config(&pool, "test-session-1", "{\"key\": \"value\"}")
            .await
            .unwrap();
        let meta = sessions::get_session_metadata(&pool, "test-session-1")
            .await
            .unwrap();
        assert_eq!(meta, Some("{\"key\": \"value\"}".into()));

        let deleted = sessions::delete_session(&pool, "test-session-1")
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        let gone = sessions::get_session(&pool, "test-session-1")
            .await
            .unwrap();
        assert!(gone.is_none());
    }

    #[tokio::test]
    async fn a_chat_folder_is_in_use_while_a_session_works_in_it() {
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "root", "Root")
            .await
            .unwrap();
        sessions::create_session(&pool, "branch", "Branch")
            .await
            .unwrap();
        sessions::update_session_config(&pool, "branch", r#"{"tool_scope":"root"}"#)
            .await
            .unwrap();
        sessions::create_session(&pool, "odd", "Odd").await.unwrap();
        sessions::update_session_config(&pool, "odd", "not json")
            .await
            .unwrap();

        assert!(sessions::tool_scope_in_use(&pool, "root").await.unwrap());
        sessions::delete_session(&pool, "root").await.unwrap();
        assert!(
            sessions::tool_scope_in_use(&pool, "root").await.unwrap(),
            "the branch still works in it"
        );
        sessions::delete_session(&pool, "branch").await.unwrap();
        assert!(!sessions::tool_scope_in_use(&pool, "root").await.unwrap());
    }

    #[tokio::test]
    async fn test_delete_session_cascades_execution_history() {
        // Migration 012 added ON DELETE CASCADE to `execution_history.session_id`
        // — deleting a session that has execution-history rows used to raise
        // SQLITE_CONSTRAINT_FOREIGNKEY (500 on DELETE /api/chat/{id}).
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "cascade-s", "Cascade Test")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO execution_history (id, session_id, trigger_type, status) \
             VALUES ('e1', 'cascade-s', 'manual', 'completed')",
        )
        .execute(&pool)
        .await
        .unwrap();

        sessions::delete_session(&pool, "cascade-s").await.unwrap();

        let leftover: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM execution_history WHERE id = 'e1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(leftover, 0);
    }

    #[tokio::test]
    async fn test_update_indexed_message_reindexes() {
        // Migration 013, update half. `messages_fts_au_del` used the same
        // invalid fts5 `'delete'` command as the delete trigger, so editing an
        // indexed message raised instead of reindexing.
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "fts-u", "FTS Update")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content) \
             VALUES ('m-u', 'fts-u', 'user', 'before')",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("UPDATE messages SET content = 'after' WHERE id = 'm-u'")
            .execute(&pool)
            .await
            .unwrap();

        // The index followed the edit rather than keeping the stale text.
        let hits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'after'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(hits, 1);
        let stale: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'before'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stale, 0);
    }

    #[tokio::test]
    async fn test_delete_session_with_system_messages() {
        // Migration 013. Two stacked defects, either of which fails the whole
        // cascaded DELETE:
        //
        //  - the removal triggers used fts5's `'delete'` command, which is
        //    only valid for external-content/contentless tables — and
        //    `messages_fts` is an ordinary one. So deleting any *indexed*
        //    message raised, which is most real conversations.
        //  - `messages_fts_ad` also lacked the `WHEN role != 'system' AND
        //    content IS NOT NULL` guard its insert sibling has.
        //
        // This session carries all three row shapes at once: indexed, system,
        // and NULL-content.
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "fts-s", "FTS Test")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content) VALUES \
             ('m-sys', 'fts-s', 'system', 'you are a helpful assistant'), \
             ('m-usr', 'fts-s', 'user', 'hello'), \
             ('m-null', 'fts-s', 'assistant', NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let deleted = sessions::delete_session(&pool, "fts-s").await.unwrap();
        assert_eq!(deleted, 1);

        let leftover: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id = 'fts-s'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(leftover, 0);

        // The indexed row is gone from the FTS table too — the guard must not
        // have been widened into "never delete anything from the index".
        let indexed: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages_fts WHERE session_id = 'fts-s'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(indexed, 0);
    }

    #[tokio::test]
    async fn test_compaction_lock_cas_and_stale_reclaim() {
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "compact-1", "Compaction Test")
            .await
            .unwrap();

        // First acquire succeeds.
        let acquired = sessions::try_acquire_compaction_lock(
            &pool,
            "compact-1",
            chrono::Duration::seconds(60),
        )
        .await
        .unwrap();
        assert!(acquired);

        // A second acquire while still held (not stale) fails — this is the
        // race the lock exists to prevent.
        let second = sessions::try_acquire_compaction_lock(
            &pool,
            "compact-1",
            chrono::Duration::seconds(60),
        )
        .await
        .unwrap();
        assert!(!second);

        // Release, then it can be acquired again.
        sessions::release_compaction_lock(&pool, "compact-1")
            .await
            .unwrap();
        let after_release = sessions::try_acquire_compaction_lock(
            &pool,
            "compact-1",
            chrono::Duration::seconds(60),
        )
        .await
        .unwrap();
        assert!(after_release);

        // A lock held "forever" (stale_after=0) is reclaimable once it's at
        // least one second old — simulates recovering from a crashed
        // compaction pass. SQLite's CURRENT_TIMESTAMP has 1s resolution, so
        // sleep past that to avoid a same-second false negative.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let stale_reclaim =
            sessions::try_acquire_compaction_lock(&pool, "compact-1", chrono::Duration::seconds(0))
                .await
                .unwrap();
        assert!(stale_reclaim);
    }

    #[tokio::test]
    async fn test_message_crud() {
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "msg-session-1", "Messages Test")
            .await
            .unwrap();

        let msgs = vec![
            messages::MessageRow {
                rowid: 0,
                id: "msg-1".into(),
                session_id: "msg-session-1".into(),
                role: "user".into(),
                content: Some("Hello".into()),
                tool_calls: None,
                tool_call_id: None,
                token_count: Some(3),
                content_format: Some("text".into()),
                created_at: None,
                reasoning: None,
                provider_id: None,
                model: None,
                memory_block: None,
                memory_trace: None,
                reasoning_blocks: None,
                tool_failed: None,
                no_learn: false,
            },
            messages::MessageRow {
                rowid: 0,
                id: "msg-2".into(),
                session_id: "msg-session-1".into(),
                role: "assistant".into(),
                content: Some("Hi there!".into()),
                tool_calls: None,
                tool_call_id: None,
                token_count: Some(4),
                content_format: Some("text".into()),
                created_at: None,
                reasoning: None,
                provider_id: None,
                model: None,
                memory_block: None,
                memory_trace: None,
                reasoning_blocks: None,
                tool_failed: None,
                no_learn: false,
            },
        ];
        messages::save_messages(&pool, "msg-session-1", &msgs)
            .await
            .unwrap();

        let got = messages::get_messages_by_session(&pool, "msg-session-1")
            .await
            .unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, "msg-1");
        assert_eq!(got[1].id, "msg-2");

        messages::save_messages(&pool, "msg-session-1", &msgs)
            .await
            .unwrap();
        let got = messages::get_messages_by_session(&pool, "msg-session-1")
            .await
            .unwrap();
        assert_eq!(got.len(), 2);

        let after = messages::get_messages_after_rowid(&pool, "msg-session-1", 1)
            .await
            .unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, "msg-2");
    }

    #[tokio::test]
    async fn test_provider_crud() {
        let pool = get_test_pool().await;

        let created = providers::create_provider(
            &pool,
            "p1",
            "OpenAI",
            "openai_compat",
            "https://api.openai.com",
        )
        .await
        .unwrap();
        assert_eq!(created.id, "p1");
        assert_eq!(created.name, "OpenAI");
        assert_eq!(created.provider_type, "openai_compat");

        let got = providers::get_provider(&pool, "p1").await.unwrap().unwrap();
        assert_eq!(got.id, "p1");

        let list = providers::list_providers(&pool).await.unwrap();
        assert_eq!(list.len(), 1);

        providers::update_provider(&pool, "p1", Some("Updated Name"), None, None)
            .await
            .unwrap();
        let updated = providers::get_provider(&pool, "p1").await.unwrap().unwrap();
        assert_eq!(updated.name, "Updated Name");

        providers::update_provider_status(&pool, "p1", "error", Some("timeout"))
            .await
            .unwrap();
        let updated = providers::get_provider(&pool, "p1").await.unwrap().unwrap();
        assert_eq!(updated.status, "error");
        assert_eq!(updated.error_message, Some("timeout".into()));

        let deleted = providers::delete_provider(&pool, "p1").await.unwrap();
        assert_eq!(deleted, 1);
    }

    #[tokio::test]
    async fn test_mcp_server_crud() {
        let pool = get_test_pool().await;

        mcp_servers::create_server(&pool, "s1", "kitty-tools", "stdio", Some("test-app"))
            .await
            .unwrap();

        let got = mcp_servers::get_server(&pool, "s1").await.unwrap().unwrap();
        assert_eq!(got.id, "s1");
        assert_eq!(got.name, "kitty-tools");
        assert_eq!(got.transport, "stdio");

        let list = mcp_servers::list_servers(&pool).await.unwrap();
        assert_eq!(list.len(), 1);

        mcp_servers::update_server(&pool, "s1", Some("kitty-docs-web"), None, None, Some(0))
            .await
            .unwrap();
        let updated = mcp_servers::get_server(&pool, "s1").await.unwrap().unwrap();
        assert_eq!(updated.name, "kitty-docs-web");
        assert_eq!(updated.enabled, 0);

        let deleted = mcp_servers::delete_server(&pool, "s1").await.unwrap();
        assert_eq!(deleted, 1);
    }

    #[tokio::test]
    async fn test_specialist_crud_and_shadowing() {
        use super::specialists;
        use crate::models::specialist::Specialist;

        let pool = get_test_pool().await;

        // Built-ins are seeded once, and re-seeding at the same version
        // rewrites nothing.
        let seeded = crate::specialists::registry::seed_builtins(&pool)
            .await
            .unwrap();
        assert!(seeded > 0);
        assert_eq!(
            crate::specialists::registry::seed_builtins(&pool)
                .await
                .unwrap(),
            0,
            "re-seeding must not rewrite existing definitions"
        );

        // A built-in stored from an older definition -- the state of every
        // install seeded before `builtin_version` existed -- is refreshed on
        // the next seed, preamble and tool list included. Its `enabled` flag
        // is kept.
        sqlx::query(
            "UPDATE specialists SET system_prompt = 'stale', tool_allow = '[]',              builtin_version = 0, enabled = 0 WHERE id = 'builtin:locator'",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            crate::specialists::registry::seed_builtins(&pool)
                .await
                .unwrap(),
            1,
            "only the stale row is rewritten"
        );
        let locator = specialists::resolve(&pool, "test-app", "locator")
            .await
            .unwrap()
            .unwrap();
        assert!(locator
            .system_prompt
            .starts_with("You are a specialist working on behalf of another agent"));
        assert!(locator.tool_allow.iter().any(|t| t == "lean_shell_ro"));
        assert!(!locator.enabled, "a disabled built-in stays disabled");
        sqlx::query("UPDATE specialists SET enabled = 1 WHERE id = 'builtin:locator'")
            .execute(&pool)
            .await
            .unwrap();

        let visible = specialists::list_visible(&pool, "test-app").await.unwrap();
        assert_eq!(visible.len(), seeded, "an app sees every built-in");
        assert!(visible.iter().all(|s| s.builtin && s.app_id.is_none()));

        // An app's own definition of the same name shadows the built-in for
        // that app -- one row per name, and it is the app's.
        specialists::upsert(
            &pool,
            &Specialist {
                id: "mine".into(),
                app_id: Some("test-app".into()),
                name: "researcher".into(),
                description: "My researcher.".into(),
                system_prompt: "Be terse.".into(),
                provider: None,
                model: None,
                tool_allow: vec!["lean_web_search".into()],
                response_schema: None,
                max_steps: 5,
                reasoning_cap: None,
                fan_out: None,
                max_concurrent: None,
                host_policy: None,
                enabled: true,
                builtin: false,
            },
        )
        .await
        .unwrap();

        let resolved = specialists::resolve(&pool, "test-app", "researcher")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.id, "mine", "an app's own row wins");

        let visible = specialists::list_visible(&pool, "test-app").await.unwrap();
        assert_eq!(visible.len(), seeded, "the shadow replaces, not duplicates");
        assert_eq!(visible.iter().filter(|s| s.name == "researcher").count(), 1);

        // ...and only for that app. Another app still gets the built-in, which
        // is the whole point of scoping the override.
        let other = specialists::resolve(&pool, "other-app", "researcher")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(other.id, "builtin:researcher");

        // Deleting the shadow reverts to the built-in rather than removing the
        // specialist.
        assert_eq!(
            specialists::delete_for_app(&pool, "mine", "test-app")
                .await
                .unwrap(),
            1
        );
        let reverted = specialists::resolve(&pool, "test-app", "researcher")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reverted.id, "builtin:researcher");

        // A built-in is matched by no app-scoped delete, which is what makes it
        // undeletable without a special case in the storage layer.
        assert_eq!(
            specialists::delete_for_app(&pool, "builtin:researcher", "test-app")
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn test_schedule_crud() {
        let pool = get_test_pool().await;

        schedules::create_schedule(
            &pool,
            "sch1",
            "Daily Review",
            "0 9 * * *",
            "Review yesterday's commits",
            1,
            "test-app",
        )
        .await
        .unwrap();

        let got = schedules::get_schedule(&pool, "sch1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, "sch1");
        assert_eq!(got.cron, "0 9 * * *");
        assert_eq!(got.prompt, "Review yesterday's commits");
        assert_eq!(got.enabled, 1);

        let list = schedules::list_schedules(&pool).await.unwrap();
        assert_eq!(list.len(), 1);

        schedules::update_schedule(&pool, "sch1", None, Some(0))
            .await
            .unwrap();
        let updated = schedules::get_schedule(&pool, "sch1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.enabled, 0);

        let deleted = schedules::delete_schedule(&pool, "sch1").await.unwrap();
        assert_eq!(deleted, 1);
    }

    #[tokio::test]
    async fn test_execution_crud() {
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "sess-exec", "Exec Session")
            .await
            .unwrap();

        execution::insert_execution(&pool, "exec1", "sess-exec", "schedule", Some("sch1"))
            .await
            .unwrap();

        let execs = execution::get_executions_for_trigger(&pool, "sch1", 100)
            .await
            .unwrap();
        assert_eq!(execs.len(), 1);
        assert_eq!(execs[0].id, "exec1");
        assert_eq!(execs[0].status, "running");

        execution::update_execution_status(&pool, "exec1", "completed", Some("All done"), None)
            .await
            .unwrap();
        let execs = execution::get_executions_for_trigger(&pool, "sch1", 100)
            .await
            .unwrap();
        assert_eq!(execs[0].status, "completed");
        assert_eq!(execs[0].result_summary, Some("All done".into()));
    }

    #[tokio::test]
    async fn test_hitl_rule_crud() {
        let pool = get_test_pool().await;

        hitl_rules::upsert_rule(&pool, "app-a", "browser.click", Some(".*"), "reject", None)
            .await
            .unwrap();

        let list = hitl_rules::list_rules(&pool, "app-a").await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].tool_name, "browser.click");
        assert_eq!(list[0].decision, "reject");

        let by_tool = hitl_rules::list_rules_by_tool(&pool, "app-a", "browser.click")
            .await
            .unwrap();
        assert_eq!(by_tool.len(), 1);

        let deleted = hitl_rules::delete_rule(&pool, "app-a", list[0].id)
            .await
            .unwrap();
        assert_eq!(deleted, 1);
    }

    #[tokio::test]
    async fn hitl_rule_upsert_updates_in_place_instead_of_duplicating() {
        let pool = get_test_pool().await;

        // Same (tool_name, args_pattern) recorded twice — e.g. a user
        // clicking "always allow" for the same tool more than once — must
        // update the one row, not pile up a second.
        hitl_rules::upsert_rule(&pool, "app-a", "shell.exec", None, "allow", None)
            .await
            .unwrap();
        hitl_rules::upsert_rule(&pool, "app-a", "shell.exec", None, "always_allow", None)
            .await
            .unwrap();

        let rows = hitl_rules::list_rules_by_tool(&pool, "app-a", "shell.exec")
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "expected one row, got {rows:?}");
        assert_eq!(rows[0].decision, "always_allow");

        // A different args_pattern for the same tool is a distinct rule.
        hitl_rules::upsert_rule(&pool, "app-a", "shell.exec", Some("^rm "), "reject", None)
            .await
            .unwrap();
        let rows = hitl_rules::list_rules_by_tool(&pool, "app-a", "shell.exec")
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);

        // So is one saved for a provider: it must not overwrite the rule that
        // answers for all of them.
        hitl_rules::upsert_rule(
            &pool,
            "app-a",
            "shell.exec",
            None,
            "always_allow",
            Some("p1"),
        )
        .await
        .unwrap();
        let rows = hitl_rules::list_rules_by_tool(&pool, "app-a", "shell.exec")
            .await
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].scope.as_deref(), Some("p1"));
    }

    #[tokio::test]
    async fn test_timing_crud() {
        let pool = get_test_pool().await;
        sessions::create_session(&pool, "sess-tim", "Timings Session")
            .await
            .unwrap();

        let timing = timings::TimingRow {
            id: "tim1".into(),
            session_id: "sess-tim".into(),
            provider_id: Some("p1".into()),
            model: Some("gpt-4".into()),
            ttfb_ms: Some(120.5),
            ttft_ms: Some(250.0),
            generation_ms: Some(1500.0),
            total_tokens: Some(500),
            created_at: None,
        };
        timings::insert_timing(&pool, &timing).await.unwrap();

        let recent = timings::get_recent_timings(&pool, "sess-tim", 10)
            .await
            .unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, "tim1");
        assert!((recent[0].ttfb_ms.unwrap() - 120.5).abs() < f64::EPSILON);
    }

    /// A database whose migration checksums were recorded from CRLF files must
    /// still open against an LF build, and vice versa.
    ///
    /// This is the bug that shipped a daemon which could not open the database
    /// its own importer had just produced. No other test could catch it: they
    /// all build and run from one consistent working tree, so the two renderings
    /// never coexist. Here the divergence is created deliberately.
    #[tokio::test]
    async fn a_line_ending_only_checksum_difference_is_reconciled() {
        use sha2::{Digest, Sha384};

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        // Rewrite every stored checksum as if the files had the *other* line
        // endings — exactly what a differently-normalized checkout produces.
        let mut flipped = 0;
        for m in sqlx::migrate!("./migrations").iter() {
            let lf = m.sql.replace("\r\n", "\n");
            let other = if m.sql.contains("\r\n") {
                lf
            } else {
                lf.replace('\n', "\r\n")
            };
            let mut h = Sha384::new();
            h.update(other.as_bytes());
            sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
                .bind(h.finalize().to_vec())
                .bind(m.version)
                .execute(&pool)
                .await
                .unwrap();
            flipped += 1;
        }
        assert!(flipped > 0, "there are migrations to flip");

        // Without reconciliation this is the shipping failure.
        assert!(
            sqlx::migrate!("./migrations").run(&pool).await.is_err(),
            "the flipped checksums should be rejected before reconciliation"
        );

        super::reconcile_line_ending_checksums(&pool).await.unwrap();
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("reconciled checksums must open cleanly");
    }

    /// A migration whose *content* changed is still rejected. Reconciliation
    /// must not become "trust whatever the database says".
    #[tokio::test]
    async fn a_genuinely_modified_migration_is_still_refused() {
        use sha2::{Digest, Sha384};

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        let mut h = Sha384::new();
        h.update(b"-- something a developer actually edited after it ran");
        sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = 1")
            .bind(h.finalize().to_vec())
            .execute(&pool)
            .await
            .unwrap();

        super::reconcile_line_ending_checksums(&pool).await.unwrap();
        assert!(
            sqlx::migrate!("./migrations").run(&pool).await.is_err(),
            "a real content change must not be silently accepted"
        );
    }
}

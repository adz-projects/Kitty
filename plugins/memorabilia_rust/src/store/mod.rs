//! Persistent storage for the factual-memory engine. Owns `memorabilia.db`
//! with its own `sqlx::migrate!` chain. PRAGMAs match the behavioral-memory
//! reference: WAL, synchronous=NORMAL, foreign_keys, busy_timeout.

use std::path::Path;
use std::str::FromStr;
use std::sync::Once;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;

use crate::error::{Error, Result};

pub mod audit;
pub mod chunks;
pub mod documents;
pub mod edges;
pub mod intake;
pub mod outbox;
pub mod propositions;
pub mod registry;
pub mod relations;
pub mod tombstones;
pub mod vectors;

/// Register the statically linked sqlite-vec `vec0` module (plan §3.3) on
/// every SQLite connection this process opens. The `sqlite-vec` crate ships
/// the extension compiled as a static `sqlite_vec0` library whose C code
/// references the core `sqlite3_*` symbols the process already links from
/// libsqlite3-sys's bundled build — so no second SQLite core exists, and an
/// `auto_extension` callback registered before the first `sqlite3_open`
/// applies the module to sqlx's connections. `Once` keeps repeat `Db::open`
/// calls idempotent (registering the module twice would double-initialize
/// it per connection).
fn register_sqlite_vec() {
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| unsafe {
        type InitFn = unsafe extern "C" fn(
            *mut libsqlite3_sys::sqlite3,
            *mut *mut std::os::raw::c_char,
            *const libsqlite3_sys::sqlite3_api_routines,
        ) -> std::os::raw::c_int;
        libsqlite3_sys::sqlite3_auto_extension(Some(std::mem::transmute::<*const (), InitFn>(
            sqlite_vec::sqlite3_vec_init as *const (),
        )));
    });
}

/// [`Db::vector_coverage`]: active rows, and how many hold a vector per
/// embedding space (most first).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VectorCoverage {
    pub active_chunks: usize,
    pub chunks_by_model: Vec<(String, usize)>,
    pub active_claims: usize,
    pub claims_by_model: Vec<(String, usize)>,
}

impl VectorCoverage {
    /// Active chunks and claims with a vector in `model`'s space.
    pub fn in_space(&self, model: &str) -> (usize, usize) {
        let count =
            |rows: &[(String, usize)]| rows.iter().find(|(m, _)| m == model).map_or(0, |(_, n)| *n);
        (count(&self.chunks_by_model), count(&self.claims_by_model))
    }
}

pub struct Db {
    pool: SqlitePool,
    /// Serializes `run_in_transaction` on the single shared connection, from
    /// `BEGIN` to `COMMIT`/`ROLLBACK`, so two tasks' transactions can never
    /// interleave, and so the abandoned-transaction rollback (see
    /// [`TxnGuard`]) always finishes before the next transaction begins.
    txn_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Names nested transactions' savepoints uniquely.
    savepoints: std::sync::atomic::AtomicU64,
    /// Read-only connections for reads outside a transaction (see
    /// [`Db::read_pool`]). The same pool as `pool` for an in-memory database,
    /// where a second connection would be a different, empty database.
    reader: SqlitePool,
}

tokio::task_local! {
    /// The `Db`s (by [`Db::id`]) whose transaction the current task is
    /// inside. A write made from inside one runs on its connection without
    /// taking `txn_lock` (which that transaction already holds); every other
    /// write takes the lock (see [`Db::write`]).
    static IN_TXN: Vec<usize>;
}

/// The pool, plus the transaction lock while a write outside any
/// transaction runs (see [`Db::write`]). Derefs to the pool, so a write reads
/// `.execute(&*self.write().await)`.
pub struct WriteGuard<'a> {
    pool: &'a SqlitePool,
    _lock: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl std::ops::Deref for WriteGuard<'_> {
    type Target = SqlitePool;
    fn deref(&self) -> &SqlitePool {
        self.pool
    }
}

/// Rolls back a transaction whose future was dropped before it finished.
///
/// `run_in_transaction` issues raw `BEGIN`/`COMMIT` on a one-connection pool.
/// If the future is dropped in between (a caller's `tokio::time::timeout`, a
/// turn cancelling its background work, a task `abort()`), nothing ever sends
/// `COMMIT` or `ROLLBACK`. The shared connection then stays inside that
/// transaction for the rest of the process, and every later write silently
/// joins it: visible to this process, never committed, lost on restart.
/// `Drop` can't `.await`, so it spawns the `ROLLBACK`, handing it the owned
/// `txn_lock` guard so the next transaction waits until the rollback is done.
struct TxnGuard {
    pool: SqlitePool,
    lock: Option<tokio::sync::OwnedMutexGuard<()>>,
    armed: bool,
}

impl Drop for TxnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        tracing::warn!("memorabilia: transaction abandoned before commit; rolling it back");
        let lock = self.lock.take();
        let pool = self.pool.clone();
        // No runtime (process teardown): the connection closes with the
        // process, and `begin_txn`'s stale-transaction recovery covers the rest.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = sqlx::query("ROLLBACK").execute(&pool).await;
                drop(lock);
            });
        }
    }
}

impl Db {
    /// Open (creating if needed) the DB at `path`, apply PRAGMAs +
    /// migrations. `path` may be a file path or a `sqlite:` URL (including
    /// `sqlite::memory:` for tests).
    pub async fn open(path: &str) -> Result<Self> {
        register_sqlite_vec();
        let is_memory = path.starts_with("sqlite:") || path.contains("::memory:");
        if !is_memory {
            if let Some(parent) = Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).map_err(Error::Io)?;
                }
            }
        }
        let mut options = if is_memory {
            SqliteConnectOptions::from_str(path).map_err(|e| Error::Config(e.to_string()))?
        } else {
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
        };
        // `foreign_keys`/`busy_timeout` are per-connection SQLite settings,
        // not persisted in the database file -- a one-off `PRAGMA` query
        // issued against the pool only touches whichever single connection
        // happened to service that query, leaving every other pooled
        // connection with `foreign_keys=OFF` and the default busy timeout.
        // These builder methods apply to every connection sqlx opens, which
        // is the correct place for them. `journal_mode`/`synchronous` are
        // harmless to set the same way (WAL is a no-op for `:memory:`).
        options = options
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_millis(5000));

        // A pool with >1 connection to `sqlite::memory:` hands out a
        // *distinct, empty* database per connection -- capping to a single
        // connection is required for correctness whenever the backing store
        // is in-memory. For the file-backed DB, a single connection is what
        // makes the explicit `BEGIN`/`COMMIT` wrapping in
        // `run_in_transaction` actually atomic: sequential `.execute(pool)`
        // calls against a >1-connection pool are not guaranteed to land on
        // the same physical connection, so a manually issued `BEGIN` on
        // connection A would not cover a later statement run on connection B.
        // `memorabilia.db` is a small side-database (writers are serialized
        // by the extraction semaphore and the maintenance lock), so this
        // costs nothing in practice.
        let pool_options = SqlitePoolOptions::new()
            .min_connections(1)
            .max_connections(1);
        let pool = pool_options.connect_with(options).await?;
        Self::init(&pool).await?;
        // Readers alongside the one writer (WAL allows that), so a turn's
        // recall no longer queues behind whatever statement or transaction a
        // background pass has on the write connection.
        let reader = if is_memory {
            pool.clone()
        } else {
            let reader_options = SqliteConnectOptions::new()
                .filename(path)
                .read_only(true)
                .foreign_keys(true)
                .busy_timeout(Duration::from_millis(5000));
            SqlitePoolOptions::new()
                .min_connections(0)
                .max_connections(2)
                .connect_with(reader_options)
                .await?
        };
        Ok(Self {
            pool,
            txn_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            savepoints: std::sync::atomic::AtomicU64::new(0),
            reader,
        })
    }

    /// Open an in-memory database for tests: clean, fast state per test
    /// (claude.md, testing discipline).
    pub async fn open_in_memory() -> Result<Self> {
        Self::open("sqlite::memory:").await
    }

    async fn init(pool: &SqlitePool) -> Result<()> {
        let migrator = sqlx::migrate!("./migrations");
        reconcile_line_ending_checksums(pool, &migrator).await;
        migrator
            .run(pool)
            .await
            .map_err(|e| Error::Migrate(e.to_string()))?;
        // Query planner statistics, gathered where missing or stale. Without
        // them SQLite takes `status = 'active'` for a selective filter and
        // plans recall's joins through `idx_props_status` / `idx_chunks_status`,
        // visiting every active row per lookup (~10 ms per chunk on a
        // 9,000-claim store, against under 1 ms with statistics).
        // `analysis_limit` bounds the first analysis on a large store.
        if let Ok(mut conn) = pool.acquire().await {
            let _ = sqlx::query("PRAGMA analysis_limit=1000").execute(&mut *conn).await;
            if let Err(e) = sqlx::query("PRAGMA optimize=0x10002").execute(&mut *conn).await {
                tracing::debug!("memorabilia: PRAGMA optimize at open failed ({e})");
            }
        }
        Ok(())
    }

    /// Refresh the query planner's statistics where the data has changed
    /// enough to matter (maintenance; cheap when nothing is stale).
    pub async fn optimize(&self) {
        if let Err(e) = sqlx::query("PRAGMA optimize")
            .execute(&*self.write().await)
            .await
        {
            tracing::debug!("memorabilia: PRAGMA optimize failed ({e})");
        }
    }

    /// Create the `chunks_vec` vec0 virtual table sized to `dim` (plan
    /// §3.3). Created in code rather than a migration because the
    /// `float[<dim>]` column type encodes the configured `embedding_dim` —
    /// a value the static migration files cannot know. Idempotent
    /// (`IF NOT EXISTS`); call once after `open`/`open_in_memory`, before
    /// any [`super::store::vectors::SqliteVectorIndex`] use.
    /// Create the `chunks_vec` index at `dim`. An existing index of another
    /// width (created while the embedding model was unavailable, or for a
    /// different model) can never take this model's vectors, so it is
    /// dropped and recreated empty; every chunk then counts as missing its
    /// vector and the maintenance pass re-embeds it
    /// (`Engine::reembed_stale`). Returns whether it was rebuilt.
    pub async fn init_vectors(&self, dim: usize) -> Result<bool> {
        let rebuilt = match self.vec_dim().await? {
            Some(existing) if existing != dim => {
                tracing::warn!(
                    existing,
                    dim,
                    "memorabilia: chunks_vec has the wrong width; rebuilding it empty for re-embedding"
                );
                sqlx::query("DROP TABLE chunks_vec")
                    .execute(&*self.write().await)
                    .await?;
                true
            }
            _ => false,
        };
        let sql = format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS chunks_vec USING vec0(\
             chunk_id TEXT PRIMARY KEY, embedding float[{dim}])"
        );
        sqlx::query(&sql).execute(&*self.write().await).await?;
        Ok(rebuilt)
    }

    /// The width `chunks_vec` was created with, read from its schema;
    /// `None` when it does not exist yet.
    pub async fn vec_dim(&self) -> Result<Option<usize>> {
        let sql: Option<String> = sqlx::query_scalar(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'chunks_vec'",
        )
        .fetch_optional(self.read_pool())
        .await?;
        Ok(sql.as_deref().and_then(parse_vec_dim))
    }

    /// The `chunks_vec` width of the database file at `path` without opening
    /// it as an engine (no migrations, no writes); `None` when the file or
    /// the table does not exist.
    pub async fn peek_vec_dim(path: &str) -> Option<usize> {
        if !Path::new(path).exists() {
            return None;
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .busy_timeout(Duration::from_millis(2000));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .ok()?;
        let sql: Option<String> = sqlx::query_scalar(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'chunks_vec'",
        )
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
        pool.close().await;
        sql.as_deref().and_then(parse_vec_dim)
    }

    /// Active chunks with no row in `chunks_vec` (an index rebuilt empty, or
    /// a write that failed), oldest first.
    pub async fn list_active_chunks_missing_vectors(&self, limit: i64) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT c.chunk_id FROM chunks AS c \
             WHERE c.status = 'active' \
               AND NOT EXISTS (SELECT 1 FROM chunks_vec AS v WHERE v.chunk_id = c.chunk_id) \
             ORDER BY c.created_at ASC, c.chunk_id ASC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(self.read_pool())
        .await?)
    }

    /// Active chunks whose vector is in neither `live` nor `fallback` space
    /// (stored under an earlier embedding model), oldest first. Recall cannot
    /// compare them with a query until they are re-embedded.
    pub async fn list_active_chunks_outside_space(
        &self,
        live: &str,
        fallback: &str,
        limit: i64,
    ) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT c.chunk_id FROM chunks AS c \
             WHERE c.status = 'active' AND c.embedding_model NOT IN (?, ?) \
               AND EXISTS (SELECT 1 FROM chunks_vec AS v WHERE v.chunk_id = c.chunk_id) \
             ORDER BY c.created_at ASC, c.chunk_id ASC LIMIT ?",
        )
        .bind(live)
        .bind(fallback)
        .bind(limit)
        .fetch_all(self.read_pool())
        .await?)
    }

    /// Active claims with no vector in `space` (none at all, or one from an
    /// earlier model), as `(node_id, claim)`, oldest first.
    pub async fn list_active_claims_missing_vector(
        &self,
        space: &str,
        limit: i64,
    ) -> Result<Vec<(String, String)>> {
        Ok(sqlx::query_as(
            "SELECT p.node_id, p.claim FROM propositions AS p \
             WHERE p.status = 'active' \
               AND NOT EXISTS (SELECT 1 FROM claim_vectors AS v \
                               WHERE v.node_id = p.node_id AND v.embedding_model = ?) \
             ORDER BY p.created_at ASC, p.node_id ASC LIMIT ?",
        )
        .bind(space)
        .bind(limit)
        .fetch_all(self.read_pool())
        .await?)
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Where a read goes: the read-only pool, or the write connection when
    /// this task is inside its own transaction (whose uncommitted writes only
    /// that connection can see).
    pub fn read_pool(&self) -> &SqlitePool {
        if self.in_txn() {
            &self.pool
        } else {
            &self.reader
        }
    }

    /// This `Db`'s identity for [`IN_TXN`].
    fn id(&self) -> usize {
        std::sync::Arc::as_ptr(&self.txn_lock) as usize
    }

    /// Whether the current task is inside this `Db`'s transaction.
    fn in_txn(&self) -> bool {
        IN_TXN
            .try_with(|ids| ids.contains(&self.id()))
            .unwrap_or(false)
    }

    /// Where every write goes. Outside a transaction it holds `txn_lock` for
    /// the statement, so a write can never run between another task's
    /// `BEGIN` and its `COMMIT`/`ROLLBACK` on the shared connection (and be
    /// rolled back with it after it was reported done). Inside this task's
    /// own transaction it is just the pool. Keep the guard a temporary of
    /// the statement (`.execute(&*self.write().await).await`), never in a
    /// binding that lives across other writes.
    pub async fn write(&self) -> WriteGuard<'_> {
        let lock = if self.in_txn() {
            None
        } else {
            Some(self.txn_lock.clone().lock_owned().await)
        };
        WriteGuard {
            pool: &self.pool,
            _lock: lock,
        }
    }

    /// Raw `BEGIN`/`COMMIT`/`ROLLBACK` over the pool. Correct *because* the
    /// pool is capped to a single connection (see `open`): sequential calls
    /// are guaranteed to hit the same physical SQLite connection. Callers
    /// MUST use `run_in_transaction` (below) rather than calling `begin_txn`
    /// directly -- a `?`-early-return between begin and commit/rollback would
    /// leave the single connection wedged inside an open transaction forever.
    async fn begin_txn(&self) -> Result<()> {
        match sqlx::query("BEGIN").execute(self.pool()).await {
            Ok(_) => Ok(()),
            // A transaction from an earlier, abandoned caller is still open on
            // the shared connection. `txn_lock` guarantees it isn't a live
            // one, so roll it back and start ours rather than failing (and
            // leaving it open) forever.
            Err(e) if e.to_string().contains("within a transaction") => {
                tracing::warn!(
                    "memorabilia: stale open transaction on the shared connection; rolling it back"
                );
                let _ = sqlx::query("ROLLBACK").execute(self.pool()).await;
                sqlx::query("BEGIN").execute(self.pool()).await?;
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }
    async fn commit_txn(&self) -> Result<()> {
        sqlx::query("COMMIT").execute(self.pool()).await?;
        Ok(())
    }
    async fn rollback_txn(&self) {
        // Best-effort: if the connection is already broken there is nothing
        // to roll back to -- but never let a rollback failure mask the
        // original error (soft-fail discipline, claude.md core principle 9).
        let _ = sqlx::query("ROLLBACK").execute(self.pool()).await;
    }

    /// Read a scalar `app_settings` value (001: `key`/`value`).
    pub async fn get_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT value FROM app_settings WHERE key = ?")
                .bind(key)
                .fetch_optional(self.read_pool())
                .await?,
        )
    }

    /// Upsert a scalar `app_settings` value (e.g. the maintenance heavy-pass
    /// cadence anchor `last_maintenance_at`, plan §11).
    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO app_settings (key, value) VALUES (?, ?)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&*self.write().await)
        .await?;
        Ok(())
    }

    /// Every `(key, value)` setting whose key starts with `prefix`.
    pub async fn settings_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let like = format!("{}%", prefix.replace('%', "\\%").replace('_', "\\_"));
        Ok(sqlx::query_as(
            "SELECT key, value FROM app_settings WHERE key LIKE ? ESCAPE '\\' ORDER BY key",
        )
        .bind(like)
        .fetch_all(self.read_pool())
        .await?)
    }

    /// Remove an `app_settings` value.
    pub async fn delete_setting(&self, key: &str) -> Result<()> {
        sqlx::query("DELETE FROM app_settings WHERE key = ?")
            .bind(key)
            .execute(&*self.write().await)
            .await?;
        Ok(())
    }

    /// Component-wise mean of every **active** chunk vector in the given
    /// embedding space — the "corpus mean" removed before the centered-cosine
    /// relevance gate (`recall_min_cosine`). `None` when the space has no
    /// active vectors yet. O(N·dim) over the active pool; recall reads a
    /// cached copy (`Engine::corpus_mean`) rather than calling this per turn.
    pub async fn corpus_mean_vector(&self, model: &str) -> Result<Option<Vec<f32>>> {
        Ok(self
            .corpus_mean_vector_with_count(model)
            .await?
            .map(|(v, _)| v))
    }

    /// Same as [`Self::corpus_mean_vector`], also returning the number of
    /// active vectors averaged so callers can tell when a cached mean is stale
    /// or came from a 1-vector degenerate store.
    pub async fn corpus_mean_vector_with_count(
        &self,
        model: &str,
    ) -> Result<Option<(Vec<f32>, usize)>> {
        let rows: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT cv.embedding
             FROM chunks_vec AS cv
             JOIN chunks AS c ON c.chunk_id = cv.chunk_id
             WHERE c.status = 'active' AND c.embedding_model = ?",
        )
        .bind(model)
        .fetch_all(self.read_pool())
        .await?;
        let mut sum: Vec<f64> = Vec::new();
        let mut n: usize = 0;
        for bytes in &rows {
            let v = decode_embedding(bytes);
            if v.is_empty() {
                continue;
            }
            if sum.is_empty() {
                sum = vec![0.0; v.len()];
            }
            if v.len() != sum.len() {
                // Mixed-dim rows in one space should never happen; skip the
                // outlier rather than corrupt the mean.
                continue;
            }
            for (s, x) in sum.iter_mut().zip(v.iter()) {
                *s += *x as f64;
            }
            n += 1;
        }
        if n == 0 {
            return Ok(None);
        }
        Ok(Some((
            sum.iter().map(|s| (s / n as f64) as f32).collect(),
            n,
        )))
    }

    /// Active chunks stored outside `live` (and not in the `fallback` hash
    /// space), and active claims with no vector in `live`: the rows a move
    /// into the live space would embed. Counted from `chunks` alone, as in
    /// [`Self::count_active_chunks_for_model`]; the claim count uses
    /// `idx_claim_vectors_model_node`.
    pub async fn count_rows_outside_space(&self, live: &str, fallback: &str) -> Result<(u64, u64)> {
        let chunks: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chunks WHERE status = 'active' AND embedding_model NOT IN (?, ?)",
        )
        .bind(live)
        .bind(fallback)
        .fetch_one(self.read_pool())
        .await?;
        let claims: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM propositions AS p WHERE p.status = 'active' \
               AND NOT EXISTS (SELECT 1 FROM claim_vectors AS v \
                               WHERE v.node_id = p.node_id AND v.embedding_model = ?)",
        )
        .bind(live)
        .fetch_one(self.read_pool())
        .await?;
        Ok((chunks.max(0) as u64, claims.max(0) as u64))
    }

    /// Number of active chunks stored under `model`'s space.
    pub async fn count_active_chunks_for_model(&self, model: &str) -> Result<usize> {
        // From `chunks` alone: joining the vec0 table costs a vector-blob
        // read per row (~80 ms on 1,200 chunks, against ~4 ms), and an
        // active chunk without its vector is a transient fault the
        // maintenance pass repairs.
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chunks WHERE status = 'active' AND embedding_model = ?",
        )
        .bind(model)
        .fetch_one(self.read_pool())
        .await?;
        Ok(count.max(0) as usize)
    }

    /// How much of the store each embedding space can reach: active chunks
    /// and active claims, and how many of each hold a vector per space.
    /// Recall searches only the live space, so anything elsewhere is
    /// invisible to it until re-embedded.
    pub async fn vector_coverage(&self) -> Result<VectorCoverage> {
        let active_chunks: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM chunks WHERE status = 'active'")
                .fetch_one(self.read_pool())
                .await?;
        let chunks_by_model: Vec<(Option<String>, i64)> = sqlx::query_as(
            "SELECT c.embedding_model, COUNT(*) FROM chunks AS c \
             JOIN chunks_vec AS cv ON cv.chunk_id = c.chunk_id \
             WHERE c.status = 'active' GROUP BY c.embedding_model ORDER BY 2 DESC",
        )
        .fetch_all(self.read_pool())
        .await?;
        let active_claims: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM propositions WHERE status = 'active'")
                .fetch_one(self.read_pool())
                .await?;
        let claims_by_model: Vec<(Option<String>, i64)> = sqlx::query_as(
            "SELECT v.embedding_model, COUNT(*) FROM claim_vectors AS v \
             JOIN propositions AS p ON p.node_id = v.node_id \
             WHERE p.status = 'active' GROUP BY v.embedding_model ORDER BY 2 DESC",
        )
        .fetch_all(self.read_pool())
        .await?;
        let named = |rows: Vec<(Option<String>, i64)>| {
            rows.into_iter()
                .map(|(m, n)| (m.unwrap_or_default(), n.max(0) as usize))
                .collect()
        };
        Ok(VectorCoverage {
            active_chunks: active_chunks.max(0) as usize,
            chunks_by_model: named(chunks_by_model),
            active_claims: active_claims.max(0) as usize,
            claims_by_model: named(claims_by_model),
        })
    }

    /// Distinct embedding-space tags that currently have active chunks — the
    /// spaces the maintenance heavy pass refreshes the corpus mean for.
    pub async fn list_active_embedding_models(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT embedding_model FROM chunks WHERE status = 'active'",
        )
        .fetch_all(self.read_pool())
        .await?)
    }

    /// Fetch the stored vectors for the given chunk ids in one query, keyed by
    /// chunk id (missing ids are simply absent). Used by the recall gate to
    /// re-score the search hits with centered cosine.
    pub async fn fetch_vectors(
        &self,
        chunk_ids: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<f32>>> {
        // In batches: one `IN (...)` per id hit SQLite's bound-parameter
        // limit (32,766) once the pool grew that large, and recall failed.
        const BATCH: usize = 500;
        let mut out = std::collections::HashMap::with_capacity(chunk_ids.len());
        for ids in chunk_ids.chunks(BATCH) {
            let placeholders = vec!["?"; ids.len()].join(", ");
            let sql = format!(
                "SELECT chunk_id, embedding FROM chunks_vec WHERE chunk_id IN ({placeholders})"
            );
            let mut q = sqlx::query_as::<_, (String, Vec<u8>)>(&sql);
            for id in ids {
                q = q.bind(id);
            }
            for (id, bytes) in q.fetch_all(self.read_pool()).await? {
                out.insert(id, decode_embedding(&bytes));
            }
        }
        Ok(out)
    }

    /// The Stage 4 extraction watermark: the highest chunk rowid this
    /// worker has ever taken to `extraction_status = 'done'` (plan §3.6,
    /// mirroring the reference's forward-only `last_learned_rowid`
    /// discipline). Bookkeeping by design — `extraction_status` is the
    /// primary double-extraction guard; the watermark is the durable
    /// forward-only bound that keeps a regressed row from ever being
    /// re-extracted.
    pub async fn read_extraction_watermark(&self) -> i64 {
        match self.get_setting("extraction_watermark").await {
            Ok(Some(v)) => v.parse().unwrap_or(0),
            _ => 0,
        }
    }

    /// Advance the watermark, never backward (`MAX` guard).
    pub async fn advance_extraction_watermark(&self, rowid: i64) -> Result<()> {
        let current = self.read_extraction_watermark().await;
        if rowid > current {
            sqlx::query(
                "INSERT INTO app_settings (key, value) VALUES ('extraction_watermark', ?)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            )
            .bind(rowid.to_string())
            .execute(&*self.write().await)
            .await?;
        }
        Ok(())
    }

    /// Set the per-session pause flag (Kitty's unified "pause memory"
    /// control). Upserts so a fresh session with no prior row still persists
    /// — the pause can be set before memorabilia has seen the session at all.
    pub async fn set_paused(&self, session_id: &str, paused: bool) -> Result<()> {
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        sqlx::query(
            "INSERT INTO session_pause (session_id, paused, updated_at) VALUES (?, ?, ?)
             ON CONFLICT (session_id) DO UPDATE SET
                 paused = excluded.paused, updated_at = excluded.updated_at",
        )
        .bind(session_id)
        .bind(paused)
        .bind(now)
        .execute(&*self.write().await)
        .await?;
        Ok(())
    }

    /// Whether recall/learn are paused for `session_id` (absent row = not
    /// paused). DB-backed rather than an in-memory map so the flag survives a
    /// daemon restart.
    pub async fn is_paused(&self, session_id: &str) -> Result<bool> {
        let paused: Option<bool> =
            sqlx::query_scalar("SELECT paused FROM session_pause WHERE session_id = ?")
                .bind(session_id)
                .fetch_optional(self.read_pool())
                .await?;
        Ok(paused.unwrap_or(false))
    }

    /// Forget what one deleted chat left waiting: its captured documents not
    /// yet processed, its candidates still waiting for their topic to recur,
    /// its search-demand rows and its pause flag, so nothing from a deleted
    /// chat is promoted into memory on a later night. Facts already promoted
    /// stay: they are cross-chat memory by design. Returns the number of
    /// captures and candidates removed.
    pub async fn forget_session(&self, session_id: &str) -> Result<u64> {
        let pool = self.pool().clone();
        let sid = session_id.to_string();
        self.run_in_transaction(|| async move {
            let mut removed =
                sqlx::query("DELETE FROM candidates WHERE session_id = ? AND status = 'waiting'")
                    .bind(&sid)
                    .execute(&pool)
                    .await?
                    .rows_affected();
            removed += sqlx::query(
                "DELETE FROM captures WHERE session_id = ? AND status != 'processed' \
                 AND capture_id NOT IN (SELECT capture_id FROM candidates)",
            )
            .bind(&sid)
            .execute(&pool)
            .await?
            .rows_affected();
            sqlx::query("DELETE FROM demand_queries WHERE session_id = ?")
                .bind(&sid)
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM session_pause WHERE session_id = ?")
                .bind(&sid)
                .execute(&pool)
                .await?;
            Ok(removed)
        })
        .await
    }

    /// Run `f` inside a `BEGIN`/`COMMIT` transaction, rolling back on any
    /// `Err`. The only sanctioned way to use the raw txn helpers: the
    /// transaction is always closed one way or the other — when `f` returns
    /// early via `?`, when `COMMIT` itself fails, and (via [`TxnGuard`]) when
    /// this future is dropped mid-flight by a timeout or task abort.
    pub async fn run_in_transaction<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        if self.in_txn() {
            // Nested inside this task's own transaction: a savepoint, so an
            // inner failure undoes only its own part and the outer
            // transaction carries on (or fails) as a whole.
            let n = self
                .savepoints
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("sp_{n}");
            sqlx::query(&format!("SAVEPOINT {name}"))
                .execute(self.pool())
                .await?;
            let result = f().await;
            if result.is_err() {
                let _ = sqlx::query(&format!("ROLLBACK TO {name}"))
                    .execute(&*self.write().await)
                    .await;
            }
            let _ = sqlx::query(&format!("RELEASE {name}"))
                .execute(self.pool())
                .await;
            return result;
        }
        let lock = self.txn_lock.clone().lock_owned().await;
        // Armed before `BEGIN`: a drop while `BEGIN` is in flight still rolls
        // back (harmlessly, if it never ran).
        let mut guard = TxnGuard {
            pool: self.pool.clone(),
            lock: Some(lock),
            armed: true,
        };
        if let Err(e) = self.begin_txn().await {
            guard.armed = false;
            return Err(e);
        }
        let mut ids = IN_TXN.try_with(|v| v.clone()).unwrap_or_default();
        ids.push(self.id());
        let result = match IN_TXN.scope(ids, f()).await {
            Ok(value) => match self.commit_txn().await {
                Ok(()) => Ok(value),
                // A failed COMMIT (e.g. SQLITE_BUSY) leaves the transaction
                // open; close it rather than stranding the connection.
                Err(e) => {
                    self.rollback_txn().await;
                    Err(e)
                }
            },
            Err(e) => {
                self.rollback_txn().await;
                Err(e)
            }
        };
        guard.armed = false;
        result
    }
}

/// Make sqlx's applied-migration check tolerant of line-ending drift.
///
/// sqlx records a SHA-384 of each migration file's *raw bytes* and refuses to
/// open a database whose recorded checksum differs from the one compiled in.
/// A migration checked out with CRLF on one build and LF on the next (the
/// repo's `.gitattributes` now forces LF) is byte-different but SQL-identical,
/// and that alone bricked the engine ("migration 3 was previously applied but
/// has been modified"). For each applied migration whose recorded checksum
/// matches the LF *or* CRLF form of the embedded SQL, rewrite it to the
/// embedded checksum. Any other mismatch is left alone, so a genuinely edited
/// migration still fails loudly. Best-effort: on a fresh DB (no
/// `_sqlx_migrations` yet) or any query error this is a no-op and the normal
/// migrator runs as before.
pub(crate) async fn reconcile_line_ending_checksums(
    pool: &SqlitePool,
    migrator: &sqlx::migrate::Migrator,
) {
    use sha2::{Digest, Sha384};

    let has_table: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    if has_table.is_none() {
        return;
    }

    for m in migrator.iter() {
        let stored: Option<Vec<u8>> =
            match sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = ?")
                .bind(m.version)
                .fetch_optional(pool)
                .await
            {
                Ok(v) => v,
                Err(_) => continue,
            };
        let Some(stored) = stored else { continue };
        if stored.as_slice() == m.checksum.as_ref() {
            continue;
        }
        let lf = m.sql.replace("\r\n", "\n");
        let crlf = lf.replace('\n', "\r\n");
        let equivalent = [lf, crlf]
            .iter()
            .any(|variant| Sha384::digest(variant.as_bytes()).as_slice() == stored.as_slice());
        if !equivalent {
            continue;
        }
        if sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
            .bind(m.checksum.as_ref())
            .bind(m.version)
            .execute(pool)
            .await
            .is_ok()
        {
            tracing::info!(
                version = m.version,
                "memorabilia: migration checksum differed only by line endings; reconciled"
            );
        }
    }
}

/// Encode an `f32` slice as a BLOB (little-endian bytes), for `embedding`
/// BLOB columns (Phase 2+).
pub fn encode_embedding(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Decode a BLOB back into `Vec<f32>` (little-endian, matching
/// [`encode_embedding`]). A byte count not divisible by 4 means the BLOB is
/// corrupt; the trailing partial f32 is dropped and a warning is logged so a
/// genuinely corrupt row is visible instead of silently truncated.
pub fn decode_embedding(bytes: &[u8]) -> Vec<f32> {
    if !bytes.is_empty() && !bytes.len().is_multiple_of(4) {
        tracing::warn!(
            "decode_embedding: {} bytes is not a multiple of 4 -- BLOB is corrupt or not an f32 vector; \
             decoding the {} complete f32s found and dropping the trailing {} byte(s)",
            bytes.len(),
            bytes.len() / 4,
            bytes.len() % 4,
        );
    }
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

#[cfg(test)]
mod reader_tests {
    use super::*;

    /// A file-backed database reads through its read-only pool: committed
    /// writes are visible there, and a transaction still reads its own.
    #[tokio::test]
    async fn the_read_pool_sees_committed_writes_and_a_transaction_its_own() {
        let dir = std::env::temp_dir().join(format!(
            "reader-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let db = Db::open(path.to_str().unwrap()).await.unwrap();
        db.set_setting("a", "1").await.unwrap();
        assert_eq!(db.get_setting("a").await.unwrap().as_deref(), Some("1"));
        db.run_in_transaction(|| async {
            db.set_setting("b", "2").await?;
            assert_eq!(db.get_setting("b").await?.as_deref(), Some("2"));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(db.get_setting("b").await.unwrap().as_deref(), Some("2"));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The `N` of `embedding float[N]` in a `chunks_vec` CREATE statement.
fn parse_vec_dim(sql: &str) -> Option<usize> {
    let start = sql.find("float[")? + "float[".len();
    let end = start + sql[start..].find(']')?;
    sql[start..end].trim().parse().ok()
}

#[cfg(test)]
mod vec_dim_tests {
    use super::*;

    #[test]
    fn parses_the_width() {
        assert_eq!(
            parse_vec_dim("CREATE VIRTUAL TABLE chunks_vec USING vec0(chunk_id TEXT PRIMARY KEY, embedding float[768])"),
            Some(768)
        );
        assert_eq!(parse_vec_dim("CREATE TABLE x (a)"), None);
    }

    #[tokio::test]
    async fn a_wrong_width_index_is_rebuilt() {
        let db = Db::open_in_memory().await.unwrap();
        assert!(!db.init_vectors(4).await.unwrap());
        assert_eq!(db.vec_dim().await.unwrap(), Some(4));
        assert!(!db.init_vectors(4).await.unwrap(), "same width: kept");
        assert!(db.init_vectors(8).await.unwrap(), "other width: rebuilt");
        assert_eq!(db.vec_dim().await.unwrap(), Some(8));
    }
}

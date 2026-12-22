//! Persistent storage for the behavioral-memory engine. Own `pathway.db`,
//! in the same directory as `bigtiny.db`, with its own `sqlx::migrate!`
//! chain. PRAGMAs match the daemon: WAL, synchronous=NORMAL, foreign_keys,
//! busy_timeout.

pub mod assumptions;
pub mod audit;
pub mod beliefs;
pub mod contradictions;
pub mod conversation;
pub mod domains;
pub mod links;
pub mod observations;
pub mod staged;
pub mod suppressions;

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;

use crate::error::{PathwayError, Result};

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
    /// Recall candidates by `(session, model)`, valid for one
    /// `belief_version` (see `list_recall_candidates`).
    recall_cache: std::sync::Mutex<RecallCache>,
}

/// `(belief_version, (session, model) -> candidates)`.
type RecallCache = (
    i64,
    std::collections::HashMap<(String, String), std::sync::Arc<Vec<crate::store::beliefs::Belief>>>,
);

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
/// If the future is dropped in between, nothing ever sends `COMMIT` or
/// `ROLLBACK`, the shared connection stays inside that transaction for the
/// rest of the process, and every later write silently joins it (visible
/// here, never committed). This is not hypothetical: the agent loop aborts the
/// previous turn's learn task at the start of every turn (`cancel_background`),
/// and learn writes through `belief::synthesis::route_observation`, which is a
/// transaction. `Drop` can't `.await`, so it spawns the `ROLLBACK`, handing it
/// the owned `txn_lock` guard so the next transaction waits for it.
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
        tracing::warn!("pathway: transaction abandoned before commit; rolling it back");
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
    /// Open (creating if needed) the DB at `path`, apply PRAGMAs + migrations.
    pub async fn open(path: &str) -> Result<Self> {
        let is_memory = path.starts_with("sqlite:") || path.contains("::memory:");
        if !is_memory {
            if let Some(parent) = Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).map_err(PathwayError::Io)?;
                }
            }
        }
        let mut options = if is_memory {
            SqliteConnectOptions::from_str(path)
                .map_err(|e| PathwayError::Config(e.to_string()))?
        } else {
            SqliteConnectOptions::new().filename(path).create_if_missing(true)
        };
        // `foreign_keys`/`busy_timeout` are per-connection SQLite settings,
        // not persisted in the database file -- a one-off `PRAGMA` query
        // issued against the pool only touches whichever single connection
        // happened to service that query, leaving every other pooled
        // connection with `foreign_keys=OFF` and the default busy timeout.
        // These builder methods apply to every connection sqlx opens, which
        // is the correct place for them. `journal_mode`/`synchronous` are
        // harmless to set the same way (WAL is a no-op for `:memory:`, which
        // SQLite always keeps in an in-memory journal regardless).
        options = options
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_millis(5000));

        // A pool with >1 connection to `sqlite::memory:` hands out a
        // *distinct, empty* database per connection (confirmed by
        // `in_memory_database_is_isolated` in tests/store.rs, which exists
        // to document exactly this) -- capping to a single connection is
        // required for correctness, not just an optimization, whenever the
        // backing store is in-memory.
        //
        // For the real (file-backed) `pathway.db` too: a single connection
        // is what makes the explicit `BEGIN`/`COMMIT` wrapping in
        // `belief::synthesis::route_observation` and
        // `consolidate::consolidate_session` actually atomic -- sequential
        // `.execute(pool)` calls against a >1-connection pool aren't
        // guaranteed to land on the same physical connection, so a manually
        // issued `BEGIN` on connection A wouldn't cover a later statement
        // that happened to run on connection B. `pathway.db` is a small
        // side-database (never the chat hot path; writers are already
        // serialized by the per-session learn lock and the global
        // structured_chat semaphore), so this costs nothing in practice.
        let pool_options = SqlitePoolOptions::new().min_connections(1).max_connections(1);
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
            recall_cache: std::sync::Mutex::new((-1, std::collections::HashMap::new())),
        })
    }

    pub async fn open_in_memory() -> Result<Self> {
        Self::open("sqlite::memory:").await
    }

    async fn init(pool: &SqlitePool) -> Result<()> {
        let migrator = sqlx::migrate!("./migrations");
        reconcile_line_ending_checksums(pool, &migrator).await;
        migrator.run(pool).await.map_err(|e| {
            PathwayError::Migrate(e.to_string())
        })?;
        // Query planner statistics, gathered where missing or stale (bounded
        // by `analysis_limit`). Without them SQLite guesses every index is
        // selective; memorabilia's recall ran up to 10x slower that way.
        if let Ok(mut conn) = pool.acquire().await {
            let _ = sqlx::query("PRAGMA analysis_limit=1000").execute(&mut *conn).await;
            if let Err(e) = sqlx::query("PRAGMA optimize=0x10002").execute(&mut *conn).await {
                tracing::debug!("pathway: PRAGMA optimize at open failed ({e})");
            }
        }
        Ok(())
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

    pub(crate) fn cached_recall_candidates(
        &self,
        version: i64,
        session_id: &str,
        model: &str,
    ) -> Option<Vec<crate::store::beliefs::Belief>> {
        // Never from inside a transaction: its uncommitted changes move the
        // counter only for this connection.
        if self.in_txn() {
            return None;
        }
        let cache = self.recall_cache.lock().unwrap_or_else(|p| p.into_inner());
        if cache.0 != version {
            return None;
        }
        cache
            .1
            .get(&(session_id.to_string(), model.to_string()))
            .map(|v| v.as_ref().clone())
    }

    pub(crate) fn store_recall_candidates(
        &self,
        version: i64,
        session_id: &str,
        model: &str,
        beliefs: &[crate::store::beliefs::Belief],
    ) {
        if self.in_txn() {
            return;
        }
        let mut cache = self.recall_cache.lock().unwrap_or_else(|p| p.into_inner());
        if cache.0 != version {
            *cache = (version, std::collections::HashMap::new());
        }
        // A handful of chats at most; a long-running engine must not grow it.
        if cache.1.len() >= 16 {
            cache.1.clear();
        }
        cache.1.insert(
            (session_id.to_string(), model.to_string()),
            std::sync::Arc::new(beliefs.to_vec()),
        );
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
    /// pool is capped to a single connection (see `open`): sqlx has nowhere
    /// else to route a query, so sequential calls through these three and
    /// whatever runs between them are guaranteed to hit the same physical
    /// SQLite connection, making this atomic without needing every `Db`
    /// method to accept a shared `Transaction`/executor parameter. Callers
    /// MUST use `run_in_transaction` (below) rather than calling these
    /// directly -- a `?`-early-return between `begin_txn` and a commit/
    /// rollback would leave the single connection wedged inside an open
    /// transaction forever, blocking every subsequent query against this
    /// `Db`.
    async fn begin_txn(&self) -> Result<()> {
        match sqlx::query("BEGIN").execute(self.pool()).await {
            Ok(_) => Ok(()),
            // A transaction from an earlier, abandoned caller is still open on
            // the shared connection. `txn_lock` guarantees it isn't a live
            // one, so roll it back and start ours rather than failing (and
            // leaving it open) forever.
            Err(e) if e.to_string().contains("within a transaction") => {
                tracing::warn!(
                    "pathway: stale open transaction on the shared connection; rolling it back"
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
        // Best-effort: if the connection is already broken, there's nothing
        // more to roll back to -- but never let a rollback failure mask the
        // original error that triggered it.
        let _ = sqlx::query("ROLLBACK").execute(self.pool()).await;
    }

    /// Run `f` inside a `BEGIN`/`COMMIT` transaction, rolling back on any
    /// `Err`. This is the only sanctioned way to use `begin_txn`/
    /// `commit_txn`/`rollback_txn` -- it guarantees the transaction is
    /// always closed one way or the other, even if `f` returns early via
    /// `?`, so the single connection (see `open`) never gets stuck inside
    /// an open transaction.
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
            sqlx::query(&format!("SAVEPOINT {name}")).execute(self.pool()).await?;
            let result = f().await;
            if result.is_err() {
                let _ = sqlx::query(&format!("ROLLBACK TO {name}"))
                    .execute(&*self.write().await)
                    .await;
            }
            let _ = sqlx::query(&format!("RELEASE {name}")).execute(self.pool()).await;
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
/// A migration built from a CRLF checkout once and an LF checkout later is
/// SQL-identical but byte-different — exactly what bricked memorabilia in
/// 0.11.2. For each applied migration whose recorded checksum matches the LF
/// *or* CRLF form of the embedded SQL, rewrite it to the embedded checksum.
/// Any other mismatch is left alone, so a genuinely edited migration still
/// fails loudly. Best-effort no-op on a fresh DB or any query error.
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
                "pathway: migration checksum differed only by line endings; reconciled"
            );
        }
    }
}

/// Encode an `f32` slice as a BLOB (little-endian bytes), for the
/// `embedding BLOB` columns.
pub fn encode_embedding(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Decode a BLOB back into `Vec<f32>` (little-endian, matching
/// `encode_embedding`). A byte count not divisible by 4 means the BLOB is
/// corrupt or was never written by `encode_embedding` -- this previously
/// claimed to "fall back to empty" in that case, which wasn't actually true:
/// `chunks_exact(4)` silently drops only the incomplete trailing bytes and
/// still returns however many complete f32s it found, which is a length
/// mismatch against whatever the caller expected, not an empty vector.
/// `cosine`'s own length guard is the real backstop against that (a
/// mismatched-length embedding compares as unrelated rather than a
/// misleading partial match) -- this just logs so a genuinely corrupt row is
/// visible instead of silently returning a truncated vector.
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
mod write_lock_tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    /// M2: a write from another task while a transaction is open waits for it,
    /// so the transaction's rollback cannot take that write with it.
    #[tokio::test]
    async fn a_concurrent_write_survives_another_transactions_rollback() {
        let db = Arc::new(Db::open_in_memory().await.unwrap());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let txn_db = db.clone();
        let txn = tokio::spawn(async move {
            let r: Result<()> = txn_db
                .run_in_transaction(|| async {
                    txn_db.set_setting("inside", "1").await?;
                    let _ = started_tx.send(());
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    Err(PathwayError::Config("roll back".into()))
                })
                .await;
            assert!(r.is_err());
        });
        started_rx.await.unwrap();
        // Issued while the transaction is open; must not be part of it.
        db.set_setting("outside", "1").await.unwrap();
        txn.await.unwrap();
        assert_eq!(db.get_setting("inside").await.unwrap(), None);
        assert_eq!(db.get_setting("outside").await.unwrap().as_deref(), Some("1"));
    }

    /// A nested transaction is a savepoint: its failure undoes only itself.
    #[tokio::test]
    async fn a_failed_nested_transaction_undoes_only_its_own_part() {
        let db = Db::open_in_memory().await.unwrap();
        db.run_in_transaction(|| async {
            db.set_setting("outer", "1").await?;
            let inner: Result<()> = db
                .run_in_transaction(|| async {
                    db.set_setting("inner", "1").await?;
                    Err(PathwayError::Config("inner fails".into()))
                })
                .await;
            assert!(inner.is_err());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(db.get_setting("outer").await.unwrap().as_deref(), Some("1"));
        assert_eq!(db.get_setting("inner").await.unwrap(), None);
    }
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

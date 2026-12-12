//! Moving a store into the live embedding space on request.
//!
//! Recall searches only the live space, so a store built under an earlier
//! model (EmbeddingGemma 1, before the switch to EmbeddingGemma 2) is mostly
//! unreachable until its chunks and claims are embedded again. The overnight
//! pass does this in batches (`learn::overnight`, step 3b); this module lets
//! the host offer it at once, with a time estimate, and report progress. Both
//! paths share [`MigrationState::lock`], so they never re-embed the same rows
//! side by side.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;

use crate::engine::Engine;
use crate::error::Result;

/// Rows embedded per batch, as overnight.
const BATCH: i64 = 50;

/// How many pending rows the time probe embeds.
const PROBE_ROWS: i64 = 3;

/// Writing a row costs a little on top of embedding it.
const WRITE_OVERHEAD: f64 = 1.15;

/// Per-engine migration state: the run lock and its progress.
#[derive(Default)]
pub struct MigrationState {
    /// Held while rows are being moved, by a requested run or overnight.
    pub lock: Arc<tokio::sync::Mutex<()>>,
    running: AtomicBool,
    /// Rows moved by the current (or last) requested run.
    migrated: AtomicU64,
    /// Rows pending when the current (or last) requested run started.
    started_with: AtomicU64,
    /// Measured seconds per row, in microseconds; 0 = not measured yet.
    micros_per_row: AtomicU64,
    last_error: std::sync::Mutex<Option<String>>,
}

/// What the host shows: how much is left, how long it should take, and
/// whether a run is going.
#[derive(Debug, Clone, Serialize)]
pub struct MigrationStatus {
    /// The space recall searches; empty when no semantic model is loaded.
    pub live_space: String,
    pub chunks_pending: u64,
    pub claims_pending: u64,
    /// True when rows are waiting and the live model can embed them.
    pub needed: bool,
    pub running: bool,
    /// Rows moved by the current or last requested run.
    pub migrated: u64,
    /// Rows pending when that run started (0 before any run).
    pub started_with: u64,
    /// Estimated seconds for what is left; `None` until measured.
    pub estimate_seconds: Option<u64>,
    /// Why the last run stopped early, if it did.
    pub last_error: Option<String>,
}

impl Engine {
    /// Active chunks outside the live space and active claims without a
    /// live-space vector — the rows a migration would embed.
    pub async fn migration_pending(&self) -> Result<(u64, u64)> {
        let live = self.embedder.model_tag().to_string();
        let hash = crate::config::HASH_EMBED_MODEL;
        if live == hash {
            return Ok((0, 0));
        }
        let (chunks, claims) = self.db.count_rows_outside_space(&live, hash).await?;
        Ok((chunks, claims))
    }

    /// Current status. With `probe`, and rows pending but no rate measured
    /// yet, embed a few of them to measure one (about a second).
    pub async fn migration_status(&self, probe: bool) -> Result<MigrationStatus> {
        let live = self.embedder.model_tag().to_string();
        let semantic = live != crate::config::HASH_EMBED_MODEL;
        let (chunks_pending, claims_pending) = self.migration_pending().await?;
        let pending = chunks_pending + claims_pending;
        let state = &self.migration;
        if probe && semantic && pending > 0 && state.micros_per_row.load(Ordering::Relaxed) == 0 {
            self.probe_rate().await;
        }
        let rate = state.micros_per_row.load(Ordering::Relaxed);
        let estimate_seconds = (rate > 0)
            .then(|| ((pending as f64) * (rate as f64) / 1e6 * WRITE_OVERHEAD).ceil() as u64);
        Ok(MigrationStatus {
            live_space: if semantic { live } else { String::new() },
            chunks_pending,
            claims_pending,
            needed: semantic && pending > 0,
            running: state.running.load(Ordering::Relaxed),
            migrated: state.migrated.load(Ordering::Relaxed),
            started_with: state.started_with.load(Ordering::Relaxed),
            estimate_seconds,
            last_error: state.last_error.lock().map(|e| e.clone()).unwrap_or(None),
        })
    }

    /// Keep a copy of the store as it was before its first move into a new
    /// embedding space: `<store>.pre-migration.bak`, taken once with
    /// `VACUUM INTO` (consistent while the store is open) and never
    /// overwritten, so it stays the state before any vector was rewritten.
    /// `Ok(None)` for a store with no file (tests). An error means the copy
    /// could not be made, and the caller must not migrate.
    pub async fn ensure_pre_migration_backup(&self) -> std::result::Result<Option<String>, String> {
        let Some(path) = self
            .db_path
            .get()
            .filter(|p| !p.is_empty() && !p.starts_with(':'))
        else {
            return Ok(None);
        };
        let backup = format!("{path}.pre-migration.bak");
        if tokio::fs::try_exists(&backup).await.unwrap_or(false) {
            return Ok(Some(backup));
        }
        let started = Instant::now();
        sqlx::query("VACUUM INTO ?")
            .bind(&backup)
            .execute(self.db.pool())
            .await
            .map_err(|e| format!("could not back up the memory first ({e})"))?;
        tracing::info!(
            %backup,
            secs = started.elapsed().as_secs(),
            "memorabilia: backed up the store before moving it to the live embedding space"
        );
        Ok(Some(backup))
    }

    /// Time a few real pending rows through the embedder (not stored).
    async fn probe_rate(&self) {
        let live = self.embedder.model_tag().to_string();
        let hash = crate::config::HASH_EMBED_MODEL;
        let mut texts: Vec<String> = Vec::new();
        if let Ok(ids) = self
            .db
            .list_active_chunks_outside_space(&live, hash, PROBE_ROWS)
            .await
        {
            for id in ids {
                if let Ok(Some(c)) = self.db.get_chunk(&id).await {
                    texts.push(c.content);
                }
            }
        }
        if texts.len() < PROBE_ROWS as usize {
            if let Ok(rows) = self
                .db
                .list_active_claims_missing_vector(&live, PROBE_ROWS)
                .await
            {
                texts.extend(rows.into_iter().map(|(_, c)| c));
            }
        }
        texts.truncate(PROBE_ROWS as usize);
        if texts.is_empty() {
            return;
        }
        // One untimed call first: the first embedding pays for warm-up.
        let _ = self.embedder.embed_fresh(&texts[0]).await;
        let start = Instant::now();
        for t in &texts {
            if self.embedder.embed_fresh(t).await.is_err() {
                return;
            }
        }
        let per_row = start.elapsed().as_micros() as u64 / texts.len() as u64;
        self.migration
            .micros_per_row
            .store(per_row.max(1), Ordering::Relaxed);
    }

    /// Start moving every pending row now, in the background. Returns false
    /// when a run (requested or overnight) is already going.
    pub fn start_migration(self: &Arc<Self>) -> bool {
        let Ok(guard) = Arc::clone(&self.migration.lock).try_lock_owned() else {
            return false;
        };
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            let _guard = guard;
            engine.run_migration().await;
        });
        true
    }

    async fn run_migration(&self) {
        let state = &self.migration;
        let (c, p) = self.migration_pending().await.unwrap_or((0, 0));
        state.started_with.store(c + p, Ordering::Relaxed);
        state.migrated.store(0, Ordering::Relaxed);
        if let Ok(mut e) = state.last_error.lock() {
            *e = None;
        }
        state.running.store(true, Ordering::Relaxed);
        if let Err(e) = self.ensure_pre_migration_backup().await {
            tracing::warn!("memorabilia: migration not started: {e}");
            if let Ok(mut slot) = state.last_error.lock() {
                *slot = Some(e);
            }
            state.running.store(false, Ordering::Relaxed);
            return;
        }
        tracing::info!(
            pending = c + p,
            "memorabilia: moving the store into the live embedding space"
        );
        let start = Instant::now();
        let mut moved = 0u64;
        loop {
            match self.migrate_vectors_batch(BATCH).await {
                Ok(0) => break,
                Ok(n) => {
                    moved += n as u64;
                    state.migrated.store(moved, Ordering::Relaxed);
                    let per_row = start.elapsed().as_micros() as u64 / moved.max(1);
                    // Measured rows include the writes; undo the overhead
                    // factor the estimate adds back.
                    let per_row = (per_row as f64 / WRITE_OVERHEAD) as u64;
                    state
                        .micros_per_row
                        .store(per_row.max(1), Ordering::Relaxed);
                }
                Err(e) => {
                    tracing::warn!("memorabilia: migration stopped ({e})");
                    if let Ok(mut slot) = state.last_error.lock() {
                        *slot = Some(e.to_string());
                    }
                    break;
                }
            }
        }
        if moved > 0 {
            self.refresh_live_means().await;
        }
        let (c, p) = self.migration_pending().await.unwrap_or((0, 0));
        if c + p > 0 {
            if let Ok(mut slot) = state.last_error.lock() {
                if slot.is_none() {
                    *slot = Some("the embedding model stopped answering".to_string());
                }
            }
        }
        state.running.store(false, Ordering::Relaxed);
        tracing::info!(
            moved,
            left = c + p,
            secs = start.elapsed().as_secs(),
            "memorabilia: migration run finished"
        );
    }
}

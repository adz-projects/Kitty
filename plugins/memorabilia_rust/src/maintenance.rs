//! Maintenance scheduler pass (project-plan.md §11, §15 Phase 8): the work
//! the plugin's background sweep drives on a cadence. One call is
//! [`Engine::maintenance_tick`]; the host owns the cadence and passes `now`
//! (never the wall clock) so state stays deterministic under tests.
//!
//! Per tick (cheap, every cadence): drain the reinforcement outbox, resolve
//! decayed chunks into `archived` (closing their DISPUTED edges and
//! transitioning any now-unsupported propositions), and hard-delete
//! archived rows past `archive_retention_days`. Behind a persisted 24h gate
//! (`last_maintenance_at`): the heavy pass — `reembed_stale` and transient →
//! static promotion.
//!
//! Soft-fail by construction (claude.md principle 9): each phase logs and
//! swallows its own errors and returns a count, so one failing phase never
//! aborts the rest of the tick, and a tick never surfaces an error to the
//! caller.
//!
//! Not yet implemented (documented follow-ups, plan §4.3 / §9.3): reliability
//! drift needs a dispute-outcome ledger that does not exist yet, and the
//! `RHYMES_WITH` pool is Phase 9. Both are intentionally out of this pass.

use chrono::NaiveDateTime;

use crate::core;
use crate::engine::Engine;
use crate::error::Result;

/// Seconds in an hour / a day — named per the no-bare-literals rule.
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_DAY: i64 = 86_400;

/// Observable result of one maintenance tick (for logging and tests).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceOutcome {
    pub outbox_grounded: usize,
    pub outbox_reinforced: usize,
    pub chunks_archived: usize,
    pub propositions_archived: usize,
    pub propositions_deleted: usize,
    pub disputes_closed: usize,
    pub chunks_hard_deleted: usize,
    pub propositions_hard_deleted: usize,
    pub heavy_ran: bool,
    pub reembedded: usize,
    pub promoted: usize,
}

/// Max outbox rows drained per tick — the drain is bounded like the
/// extraction batch so a tick never holds the sweep open across a whole
/// backlog (plan §11).
const OUTBOX_DRAIN_LIMIT: i64 = 256;

/// `app_settings` key marking the archived-pending restore as finished.
pub const RESTORE_UNEXTRACTED_KEY: &str = "restore_unextracted_v1";

/// Chunks the restore pass re-embeds per tick (local embedding only, so a
/// batch costs seconds, but a tick should still stay short).
const RESTORE_BATCH: i64 = 50;

/// Persisted 6-hour gate for model-free light heavy maintenance (`promote_transient`,
/// `refresh_corpus_mean`, `cut_log::fold_pending`) so it keeps running even if
/// overnight passes are missed.
const LIGHT_HEAVY_INTERVAL_HOURS: i64 = 6;

/// Chunks missing a vector re-embedded per heavy pass (each is a model call).
const MISSING_VECTOR_BATCH: i64 = 200;

impl Engine {
    /// One maintenance pass at caller time `now` (ISO-8601 UTC, second
    /// precision). Never returns an error — an unparseable `now` or any phase
    /// failure is logged and the tick yields whatever it completed.
    pub async fn maintenance_tick(&self, now: &str) -> MaintenanceOutcome {
        let mut outcome = MaintenanceOutcome::default();
        let Some(now_naive) = core::parse_utc(now) else {
            tracing::warn!("maintenance_tick: unparseable now ({now}); tick skipped");
            return outcome;
        };

        self.run_cheap_maintenance(now, &now_naive, &mut outcome).await;

        if self.heavy_pass_due(&now_naive).await {
            outcome.heavy_ran = true;
            match self.reembed_stale().await {
                Ok(n) => outcome.reembedded = n,
                Err(e) => tracing::warn!("maintenance: reembed_stale failed ({e})"),
            }
            outcome.promoted = self.run_light_heavy_maintenance(now, &now_naive).await;
            if let Err(e) = self.db.set_setting("last_maintenance_at", now).await {
                tracing::warn!("maintenance: could not persist heavy-pass anchor ({e})");
            }
            let _ = self.db.set_setting("last_light_maintenance_at", now).await;
        }

        outcome
    }

    /// Model-free maintenance pass suitable for running periodically during the
    /// day (outside the overnight window): drains the outbox, archives decayed
    /// chunks, hard-deletes expired rows, and on a 6h cadence promotes
    /// transient chunks, refreshes `corpus_mean`, and folds `cut_log`.
    pub async fn light_maintenance_tick(&self, now: &str) -> MaintenanceOutcome {
        let mut outcome = MaintenanceOutcome::default();
        let Some(now_naive) = core::parse_utc(now) else {
            tracing::warn!("light_maintenance_tick: unparseable now ({now}); tick skipped");
            return outcome;
        };

        self.run_cheap_maintenance(now, &now_naive, &mut outcome).await;

        if self
            .interval_due("last_light_maintenance_at", LIGHT_HEAVY_INTERVAL_HOURS, &now_naive)
            .await
        {
            outcome.heavy_ran = true;
            outcome.promoted = self.run_light_heavy_maintenance(now, &now_naive).await;
            if let Err(e) = self.db.set_setting("last_light_maintenance_at", now).await {
                tracing::warn!("maintenance: could not persist light-maintenance anchor ({e})");
            }
        }

        outcome
    }

    async fn run_cheap_maintenance(
        &self,
        now: &str,
        now_naive: &NaiveDateTime,
        outcome: &mut MaintenanceOutcome,
    ) {
        // The whole backlog, before decay is judged: a chunk whose
        // reinforcement is still queued must not be archived as unused.
        let (g, r) = self.drain_outbox_fully(now).await;
        outcome.outbox_grounded = g;
        outcome.outbox_reinforced = r;

        match self.resolve_decay(now, now_naive).await {
            Ok((archived, p_arch, p_del, disputes)) => {
                outcome.chunks_archived = archived;
                outcome.propositions_archived = p_arch;
                outcome.propositions_deleted = p_del;
                outcome.disputes_closed = disputes;
            }
            Err(e) => tracing::warn!("maintenance: decay resolution failed ({e})"),
        }

        match self.hard_delete_expired(now_naive).await {
            Ok((c, p)) => {
                outcome.chunks_hard_deleted = c;
                outcome.propositions_hard_deleted = p;
            }
            Err(e) => tracing::warn!("maintenance: hard-delete pass failed ({e})"),
        }
    }

    async fn run_light_heavy_maintenance(&self, now: &str, now_naive: &NaiveDateTime) -> usize {
        let promoted = match self.promote_transient(now).await {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!("maintenance: promotion failed ({e})");
                0
            }
        };
        // Refresh active proposition confidences against current chunk decay
        // so aged evidence lowers claim confidence smoothly instead of waiting
        // until hard expiry.
        match self.db.list_active_proposition_ids().await {
            Ok(ids) => {
                for node_id in ids {
                    if let Err(e) = self.recompute_node_confidence(&node_id, now_naive).await {
                        tracing::warn!("maintenance: confidence refresh failed for {node_id} ({e})");
                    }
                }
            }
            Err(e) => tracing::warn!("maintenance: listing active propositions failed ({e})"),
        }
        // Refresh the centered-cosine gate's corpus mean per active space,
        // so `recall_min_cosine` tracks the pool as it grows/decays rather
        // than freezing at the first query's snapshot (soft-fail).
        match self.db.list_active_embedding_models().await {
            Ok(models) => {
                for tag in models {
                    if let Err(e) = self.refresh_corpus_mean(&tag).await {
                        tracing::warn!("maintenance: corpus-mean refresh failed for {tag} ({e})");
                    }
                    if let Err(e) = self.refresh_claim_mean(&tag).await {
                        tracing::warn!("maintenance: claim-mean refresh failed for {tag} ({e})");
                    }
                }
            }
            Err(e) => tracing::warn!("maintenance: listing embedding spaces failed ({e})"),
        }
        self.db.optimize().await;
        // The relevance-floor snapshot moves here, never during recall (`recall::cut_log`).
        if let Err(e) = crate::recall::cut_log::fold_pending(&self.db, self.config.recall_ewma_alpha).await {
            tracing::warn!("maintenance: folding recall cuts failed ({e})");
        }
        promoted
    }

    /// Drain the reinforcement outbox completely, a bounded batch at a time.
    /// Local and model-free, so the host runs it on every sweep tick, not
    /// only in the overnight pass: once a night, at 256 rows, a regular
    /// user's backlog grew without bound and decay judged chunks without the
    /// reinforcement still waiting for them. Soft-fails: an error stops this
    /// drain and the next tick resumes it. Returns `(grounded, reinforced)`.
    pub async fn drain_outbox_fully(&self, now: &str) -> (usize, usize) {
        /// Upper bound on batches per call, so one call stays short.
        const MAX_BATCHES: usize = 64;
        let (mut grounded, mut reinforced) = (0usize, 0usize);
        for _ in 0..MAX_BATCHES {
            match self.drain_outbox(now).await {
                Ok((0, 0)) => {
                    if self.db.next_outbox_batch(1).await.map_or(true, |b| b.is_empty()) {
                        break;
                    }
                }
                Ok((g, r)) => {
                    grounded += g;
                    reinforced += r;
                }
                Err(e) => {
                    tracing::warn!("maintenance: outbox drain failed ({e})");
                    break;
                }
            }
        }
        (grounded, reinforced)
    }

    /// Drain the reinforcement outbox (plan §6.2): apply grounding and
    /// reinforcement counters (reinforcement capped at
    /// `reinforcement_count_max`; a reinforced non-deadline chunk resets its
    /// decay anchor to `now` — plan §7.1), then delete the delivered rows.
    /// At-least-once + `UNIQUE(chunk_id, query_event_id)` makes replay
    /// idempotent; applying here is the "exactly-once effect" step.
    async fn drain_outbox(&self, now: &str) -> Result<(usize, usize)> {
        let batch = self.db.next_outbox_batch(OUTBOX_DRAIN_LIMIT).await?;
        if batch.is_empty() {
            return Ok((0, 0));
        }
        let max = self.config.reinforcement_count_max as i64;
        let mut grounded = 0usize;
        let mut reinforced = 0usize;
        // Group deletions by query_event_id.
        let mut by_event: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for row in &batch {
            by_event
                .entry(row.query_event_id.clone())
                .or_default()
                .push(row.chunk_id.clone());
            let Some(chunk) = self.db.get_chunk(&row.chunk_id).await? else {
                continue; // chunk hard-deleted meanwhile; the row still clears
            };
            let g = if row.grounded { 1 } else { 0 };
            let r = if row.reinforced && chunk.reinforcement_count < max { 1 } else { 0 };
            // Reinforcement resets the anchor (not τ) even once `reinforcement_count`
            // has reached `max`, so frequently-used chunks stay fresh instead of
            // decaying away — but never for a deadline chunk anchored on T_expire.
            let anchor = (row.reinforced && chunk.decay_class != "deadline").then_some(now);
            self.db
                .apply_chunk_counters(&row.chunk_id, g, r, anchor)
                .await?;
            grounded += g as usize;
            reinforced += r as usize;
        }
        for (event, chunk_ids) in by_event {
            self.db.delete_outbox_pairs(&event, &chunk_ids).await?;
        }
        Ok((grounded, reinforced))
    }

    /// Archive chunks that have decayed below the prune threshold (or whose
    /// deadline window has elapsed), cascading: close each archived chunk's
    /// open DISPUTED edges (§9.1 — archived materials drop out of dispute),
    /// then transition every proposition that just lost its last active
    /// supporter (§5.3/§7.4: `high`/`unknown` → `UNSUPPORTED_ARCHIVE`, else
    /// delete) and recompute the confidence of those still supported.
    async fn resolve_decay(
        &self,
        now: &str,
        now_naive: &NaiveDateTime,
    ) -> Result<(usize, usize, usize, usize)> {
        let cfg = &self.config;
        let mut archived = 0usize;
        let mut props_archived = 0usize;
        let mut props_deleted = 0usize;
        let mut disputes_closed = 0usize;

        for chunk in self.db.list_chunks_by_status("active").await? {
            // A chunk still waiting for extraction has never been recallable,
            // so it has had no chance to be grounded or reinforced; decaying it
            // archived pages before anyone could use them. Its clock starts at
            // extraction (`Db::finish_extraction`).
            if chunk.extraction_status == "pending" {
                continue;
            }
            let anchor = match core::parse_utc(&chunk.anchor_at) {
                Some(a) => a,
                None => continue,
            };
            let expiry = chunk.urgency_expires_at.as_deref().and_then(core::parse_utc);
            let decay = core::decay(&chunk.decay_class, &anchor, expiry, *now_naive, cfg).unwrap_or(0.0);
            if !core::should_archive_chunk(
                &chunk.decay_class,
                decay,
                cfg.activation_prune_threshold,
                expiry,
                *now_naive,
                cfg,
            ) {
                continue;
            }

            // Nodes this chunk supported (before archiving; support links
            // survive archive, so capture the set now).
            let supported = self.db.list_nodes_supported_by_chunk(&chunk.chunk_id).await?;
            // Other endpoints of its open disputes, to refresh once lifted.
            let open = self.db.list_open_disputes_for_chunk(&chunk.chunk_id).await?;

            self.db.archive_chunk(&chunk.chunk_id, now).await?;
            let _ = self.vectors.remove(&chunk.chunk_id).await; // best-effort

            for edge in &open {
                self.db.close_disputed_edge(&edge.edge_id, now).await?;
                disputes_closed += 1;
                let other = if edge.chunk_a == chunk.chunk_id {
                    &edge.chunk_b
                } else {
                    &edge.chunk_a
                };
                for node in self.db.list_nodes_supported_by_chunk(other).await? {
                    self.recompute_node_confidence(&node, now_naive).await?;
                }
            }

            for node in supported {
                if self.db.list_active_supporting_chunks(&node).await?.is_empty() {
                    // N_active = 0 → leave the active graph (plan §5.3).
                    let Some(prop) = self.db.get_proposition(&node).await? else {
                        continue;
                    };
                    match core::unsupported_transition(&prop.importance) {
                        "UNSUPPORTED_ARCHIVE" => {
                            self.db.archive_proposition(&node, now).await?;
                            props_archived += 1;
                        }
                        _ => {
                            self.db.delete_proposition(&node).await?;
                            props_deleted += 1;
                        }
                    }
                } else {
                    self.recompute_node_confidence(&node, now_naive).await?;
                }
            }
            archived += 1;
        }
        Ok((archived, props_archived, props_deleted, disputes_closed))
    }

    /// One-time catch-up, a batch per sweep tick: bring back chunks that decay
    /// archived before they were ever extracted (before 1.0.6, decay ran on
    /// pending chunks too, and the queue only moved at turn end). Each is set
    /// active with its decay clock restarted at `now` and its vector put back
    /// (archiving removed it), so the drain extracts it like any new chunk.
    /// Finished once a pass finds none; the `restore_unextracted_v1` setting
    /// then makes every later call a single lookup. Soft-fail: an error leaves
    /// the rest for the next tick.
    pub async fn restore_unextracted_batch(&self, now: &str) -> usize {
        if matches!(self.db.get_setting(RESTORE_UNEXTRACTED_KEY).await, Ok(Some(_))) {
            return 0;
        }
        let batch = match self.db.list_archived_pending_chunks(RESTORE_BATCH).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("restore_unextracted: list failed ({e})");
                return 0;
            }
        };
        if batch.is_empty() {
            if let Err(e) = self.db.set_setting(RESTORE_UNEXTRACTED_KEY, now).await {
                tracing::warn!("restore_unextracted: could not record completion ({e})");
            }
            return 0;
        }
        let mut restored = 0usize;
        for chunk in batch {
            let (vec, tag) = match self.embedder.embed_fresh(&chunk.content).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("restore_unextracted: embed failed for {} ({e})", chunk.chunk_id);
                    continue;
                }
            };
            if let Err(e) = self.vectors.upsert(&chunk.chunk_id, &vec, &tag).await {
                tracing::warn!("restore_unextracted: vector write failed for {} ({e})", chunk.chunk_id);
                continue;
            }
            let reactivated = async {
                self.db.update_chunk_embedding_model(&chunk.chunk_id, &tag).await?;
                self.db.unarchive_chunk(&chunk.chunk_id, now).await
            }
            .await;
            match reactivated {
                Ok(()) => restored += 1,
                Err(e) => tracing::warn!("restore_unextracted: reactivate failed for {} ({e})", chunk.chunk_id),
            }
        }
        if restored > 0 {
            tracing::info!(restored, "memorabilia: restored archived chunks for extraction");
        }
        restored
    }

    /// Hard-delete archived chunks and unsupported-archive propositions whose
    /// `archived_at` is older than `archive_retention_days` (plan §7.4). Chunk
    /// FK cascades remove its support links, DISPUTED edges, and outbox rows;
    /// its vector row is dropped through the seam first (the vtab has no FKs).
    async fn hard_delete_expired(&self, now_naive: &NaiveDateTime) -> Result<(usize, usize)> {
        let cutoff_secs = self.config.archive_retention_days as i64 * SECONDS_PER_DAY;
        let mut chunks = 0usize;
        let mut props = 0usize;

        for chunk in self.db.list_chunks_by_status("archived").await? {
            let Some(at) = chunk.archived_at.as_deref().and_then(core::parse_utc) else {
                continue;
            };
            if (*now_naive - at).num_seconds() >= cutoff_secs {
                let _ = self.vectors.remove(&chunk.chunk_id).await;
                self.db.delete_chunk(&chunk.chunk_id).await?;
                chunks += 1;
            }
        }
        for prop in self.db.list_propositions_by_status("UNSUPPORTED_ARCHIVE").await? {
            let Some(at) = prop.archived_at.as_deref().and_then(core::parse_utc) else {
                continue;
            };
            if (*now_naive - at).num_seconds() >= cutoff_secs {
                self.db.delete_proposition(&prop.node_id).await?;
                props += 1;
            }
        }
        Ok((chunks, props))
    }

    /// True when the persisted 24h heavy-pass gate has elapsed (plan §11).
    /// A never-run engine runs the heavy pass on its first tick.
    async fn heavy_pass_due(&self, now_naive: &NaiveDateTime) -> bool {
        self.interval_due(
            "last_maintenance_at",
            self.config.maintenance_heavy_interval_hours as i64,
            now_naive,
        )
        .await
    }

    async fn interval_due(&self, key: &str, interval_hours: i64, now_naive: &NaiveDateTime) -> bool {
        let interval = interval_hours * SECONDS_PER_HOUR;
        match self.db.get_setting(key).await {
            Ok(Some(last)) => match core::parse_utc(&last) {
                Some(t) => (*now_naive - t).num_seconds() >= interval,
                None => true,
            },
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Re-embed chunks whose vectors are still lexical-fallback rows once the
    /// semantic embedder has recovered (plan §3.3 `reembed_stale`). A vector
    /// that still comes back tagged `__lexical_hash__` is left as is.
    async fn reembed_stale(&self) -> Result<usize> {
        let stale = self
            .vectors
            .list_by_model(crate::config::HASH_EMBED_MODEL)
            .await
            .map_err(crate::error::Error::Internal)?;
        let mut count = 0usize;
        for chunk_id in stale {
            let Some(chunk) = self.db.get_chunk(&chunk_id).await? else {
                continue;
            };
            if chunk.status != "active" {
                continue;
            }
            let (vec, tag) = match self.embedder.embed_fresh(&chunk.content).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("reembed_stale: embed failed for {chunk_id} ({e})");
                    continue;
                }
            };
            if tag == crate::config::HASH_EMBED_MODEL {
                continue; // still down; keep the fallback vector
            }
            self.vectors
                .upsert(&chunk_id, &vec, &tag)
                .await
                .map_err(crate::error::Error::Internal)?;
            self.db.update_chunk_embedding_model(&chunk_id, &tag).await?;
            count += 1;
        }
        // Chunks with no vector at all (the index was rebuilt empty, or an
        // insert failed): give them one, so vector search can find them
        // again. A hash vector while the model is down is still better than
        // none; it is upgraded above once the model is back.
        for chunk_id in self
            .db
            .list_active_chunks_missing_vectors(MISSING_VECTOR_BATCH)
            .await?
        {
            let Some(chunk) = self.db.get_chunk(&chunk_id).await? else {
                continue;
            };
            let (vec, tag) = match self.embedder.embed_fresh(&chunk.content).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("reembed_stale: embed failed for {chunk_id} ({e})");
                    continue;
                }
            };
            self.vectors
                .upsert(&chunk_id, &vec, &tag)
                .await
                .map_err(crate::error::Error::Internal)?;
            self.db.update_chunk_embedding_model(&chunk_id, &tag).await?;
            count += 1;
        }
        Ok(count)
    }

    /// Move one batch of the store into the live embedding space: active
    /// chunks stored under an earlier model, and active claims with no
    /// vector in the live space (claims extracted before claim vectors
    /// existed, or under an earlier model). Recall searches only the live
    /// space, so until this runs those rows can be found by exact words at
    /// best. Returns how many rows moved; 0 means nothing is left, or the
    /// model is down (a hash-space result is never stored here).
    pub async fn migrate_vectors_batch(&self, batch: i64) -> Result<usize> {
        let live = self.embedder.model_tag().to_string();
        let hash = crate::config::HASH_EMBED_MODEL;
        if live == hash {
            return Ok(0);
        }
        let mut moved = 0usize;
        for chunk_id in self.db.list_active_chunks_outside_space(&live, hash, batch).await? {
            let Some(chunk) = self.db.get_chunk(&chunk_id).await? else {
                continue;
            };
            let (vec, tag) = match self.embedder.embed_fresh(&chunk.content).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("migrate_vectors: embed failed for {chunk_id} ({e})");
                    return Ok(moved);
                }
            };
            if tag != live {
                return Ok(moved); // the model went down mid-batch
            }
            self.vectors
                .upsert(&chunk_id, &vec, &tag)
                .await
                .map_err(crate::error::Error::Internal)?;
            self.db.update_chunk_embedding_model(&chunk_id, &tag).await?;
            moved += 1;
        }
        for (node_id, claim) in self.db.list_active_claims_missing_vector(&live, batch).await? {
            let (vec, tag) = match self.embedder.embed_fresh(&claim).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("migrate_vectors: embed failed for {node_id} ({e})");
                    return Ok(moved);
                }
            };
            if tag != live {
                return Ok(moved);
            }
            self.db.upsert_claim_vector(&node_id, &tag, &vec).await?;
            moved += 1;
        }
        Ok(moved)
    }

    /// Refresh the live space's corpus and claim means after vectors moved
    /// into it, so centred scores are measured against the store as it now is.
    pub async fn refresh_live_means(&self) {
        let live = self.embedder.model_tag().to_string();
        if let Err(e) = self.refresh_corpus_mean(&live).await {
            tracing::warn!("maintenance: corpus-mean refresh failed for {live} ({e})");
        }
        if let Err(e) = self.refresh_claim_mean(&live).await {
            tracing::warn!("maintenance: claim-mean refresh failed for {live} ({e})");
        }
    }

    /// Promote transient chunks to static when all four §6.1 gates hold:
    /// `reinforcement_count ≥` threshold, no open dispute,
    /// `source_reliability ≥` floor, and ≥ 2 distinct `source_entity`
    /// corroborating one of its propositions. Frequency alone never promotes.
    async fn promote_transient(&self, _now: &str) -> Result<usize> {
        let cfg = &self.config;
        let mut promoted = 0usize;
        for chunk in self.db.list_chunks_by_status("active").await? {
            if chunk.decay_class != "transient" {
                continue;
            }
            let mut open_dispute = self
                .db
                .max_open_dispute_strength(&chunk.chunk_id)
                .await?
                .is_some();
            // Corroboration: the best distinct-source count over the
            // propositions this chunk supports, and check claim-level disputes too.
            let mut distinct_sources = 0i64;
            for node in self.db.list_nodes_supported_by_chunk(&chunk.chunk_id).await? {
                distinct_sources = distinct_sources.max(self.db.count_active_sources(&node).await?);
                if !open_dispute && self.db.max_open_claim_dispute(&node).await?.is_some() {
                    open_dispute = true;
                }
            }
            if core::can_promote(
                chunk.reinforcement_count,
                open_dispute,
                chunk.source_reliability,
                distinct_sources,
                false,
                cfg,
            ) {
                self.db.set_chunk_decay_class(&chunk.chunk_id, "static").await?;
                promoted += 1;
            }
        }
        Ok(promoted)
    }
}

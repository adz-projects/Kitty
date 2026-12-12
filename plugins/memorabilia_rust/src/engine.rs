//! Public entry points (`ingest`, `recall`, `delete`/`forget`) — grown
//! phase by phase per project-plan.md §15.
//!
//! Phase 0 ships only `recall`, as the soft no-op: with no memory schema or
//! ingestion yet, the payload is byte-identical to no-memory behavior
//! (claude.md, core principle 9). Every entry point added later must keep
//! that property when the engine has nothing to say.
//!
//! Phase 3 adds `forget` (plan §12.2); Phase 4 adds `ingest` (Stages 0–3,
//! plan §3).

use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::config::Config;
use crate::error::Result;
use crate::privacy::PiiClassifier;
use crate::reliability::ReliabilityData;
use crate::store::vectors::SqliteVectorIndex;
use crate::store::Db;
use crate::traits::{Embedder, StructuredChat, VectorIndex};

pub struct Engine {
    /// Single source of truth for every tunable (plan §2).
    pub config: Config,
    /// The engine's own SQLite database (plan §3.3).
    pub db: Db,
    /// Extraction LLM seam; the host implements it over a local provider
    /// (plan §3.6 / §13.1).
    pub chat: Arc<dyn StructuredChat>,
    /// Embedding seam (plan §3.3 / §13.1): semantic-first with lexical
    /// fallback in production; the deterministic hash embedder in tests.
    pub embedder: Arc<dyn Embedder>,
    /// Vector index seam (plan §3.3): brute-force cosine, model-tag
    /// filtered; the `reembed_stale` candidate query is `list_by_model`.
    pub vectors: Arc<dyn VectorIndex>,
    /// Optional LLM PII classifier for the Stage 0 gate (plan §12.1,
    /// flagged `#privacy`); `None` = deterministic patterns only.
    pub pii_classifier: Option<Arc<dyn PiiClassifier>>,
    /// Optional worth-remembering judge, run after Stage 0
    /// (`traits::WorthinessGate`); `None` = every non-PII document is kept.
    /// Set once, possibly after open (the host attaches it per app).
    pub worthiness_gate: std::sync::OnceLock<Arc<dyn crate::traits::WorthinessGate>>,
    /// Optional per-paragraph screen for the overnight intake
    /// (`learn::capture`); unset = the pre-filter alone decides. Set once,
    /// possibly after open (the host attaches it per app).
    pub paragraph_screen: std::sync::OnceLock<Arc<dyn crate::traits::ParagraphScreen>>,
    /// Tier table + reputable-domain data (plan §4.2): loaded automatically
    /// from `data/reliability.yaml`, overridable via
    /// [`Self::with_reliability_data`].
    pub reliability: ReliabilityData,
    /// Global extraction semaphore (plan §2/§3.6: `extraction.max_concurrent`
    /// = 1 — one LLM completion at a time, so concurrent drains never
    /// compete for the local model).
    pub extraction_semaphore: Arc<Semaphore>,
    /// Moving the store into the live embedding space on request
    /// (`migration`); its lock is shared with the overnight pass.
    pub migration: crate::migration::MigrationState,
    /// The store's file, when opened from one (`open_at`); where the
    /// pre-migration backup goes.
    pub db_path: std::sync::OnceLock<String>,
}

impl Engine {
    pub fn new(
        config: Config,
        db: Db,
        chat: Arc<dyn StructuredChat>,
        embedder: Arc<dyn Embedder>,
        vectors: Arc<dyn VectorIndex>,
    ) -> Self {
        let reliability = ReliabilityData::load_default().unwrap_or_else(|e| {
            tracing::warn!(
                "engine: could not load data/reliability.yaml ({e}); using built-in defaults"
            );
            ReliabilityData::default()
        });
        let extraction_semaphore = Arc::new(Semaphore::new(
            config.extraction.max_concurrent.max(1) as usize,
        ));
        Self {
            config,
            db,
            chat,
            embedder,
            vectors,
            pii_classifier: None,
            worthiness_gate: std::sync::OnceLock::new(),
            paragraph_screen: std::sync::OnceLock::new(),
            reliability,
            extraction_semaphore,
            migration: Default::default(),
            db_path: std::sync::OnceLock::new(),
        }
    }

    /// Host-agnostic async constructor: open (creating if needed) the SQLite
    /// database at `path`, run migrations, size the `chunks_vec` index to
    /// `config.embedding_dim`, and wire the real [`SqliteVectorIndex`]. The
    /// `chat` and `embedder` seams are injected by the host — the BigTiny
    /// plugin passes adapters over the shared EmbeddingGemma embedder and the
    /// `SummarizerChain` (Gemma E2B → provider fallback); tests use
    /// [`MockChat`](crate::traits::MockChat) + the deterministic hash embedder
    /// with [`Db::open_in_memory`] instead. Returns an `Arc` so one instance
    /// is shared across the recall hook, the learn hook, the background sweep,
    /// and the MCP lookup server (mirrors `PathwayEngine::open_with_embedder`).
    pub async fn open_at(
        path: &str,
        config: Config,
        chat: Arc<dyn StructuredChat>,
        embedder: Arc<dyn Embedder>,
    ) -> Result<Arc<Self>> {
        let db = Db::open(path).await?;
        if db.init_vectors(config.embedding_dim).await? {
            // The heavy pass re-embeds what the rebuild emptied; run it on
            // the first tick rather than up to a day later.
            let _ = db.delete_setting("last_maintenance_at").await;
        }
        let vectors = Arc::new(SqliteVectorIndex::for_db(&db));
        let engine = Arc::new(Self::new(config, db, chat, embedder, vectors));
        let _ = engine.db_path.set(path.to_string());
        // One-time cleanup of pre-document-harvest dialogue evidence; a no-op
        // (one settings read) once done.
        engine.purge_legacy_conversation_documents().await;
        engine.log_vector_coverage().await;
        if engine.config.recall_centering == "neutral" {
            let warm = engine.clone();
            tokio::spawn(async move { warm.warm_neutral_mean().await });
        }
        Ok(engine)
    }

    /// Log how much of the store recall can reach: rows with a vector in the
    /// live embedding space. A warning when much of it is elsewhere (a store
    /// from before an embedding-model change), which the maintenance pass
    /// re-embeds in batches.
    pub async fn log_vector_coverage(&self) {
        let cov = match self.db.vector_coverage().await {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!("memorabilia: could not read vector coverage ({e})");
                return;
            }
        };
        let live = self.embedder.model_tag().to_string();
        let (chunks, claims) = cov.in_space(&live);
        let others = |rows: &[(String, usize)]| {
            rows.iter()
                .filter(|(m, _)| *m != live)
                .map(|(m, n)| format!("{m}={n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let summary = format!(
            "live space {live}: chunks {chunks}/{} (elsewhere: [{}]), claims {claims}/{} (elsewhere: [{}])",
            cov.active_chunks,
            others(&cov.chunks_by_model),
            cov.active_claims,
            others(&cov.claims_by_model)
        );
        let short = |have: usize, all: usize| all > 0 && have * 10 < all * 9;
        if short(chunks, cov.active_chunks) || short(claims, cov.active_claims) {
            tracing::warn!("memorabilia: much of the store is not searchable yet; {summary}");
        } else {
            tracing::info!("memorabilia store: {summary}");
        }
    }

    /// Install the optional LLM PII classifier on the Stage 0 gate (plan
    /// §12.1). Without this, the gate is deterministic patterns only.
    pub fn with_pii_classifier(mut self, classifier: Arc<dyn PiiClassifier>) -> Self {
        self.pii_classifier = Some(classifier);
        self
    }

    /// Install a worth-remembering judge after the Stage 0 gate.
    pub fn with_worthiness_gate(self, gate: Arc<dyn crate::traits::WorthinessGate>) -> Self {
        self.set_worthiness_gate(gate);
        self
    }

    /// [`Self::with_worthiness_gate`] for an engine already behind an `Arc`.
    /// Once; later calls are ignored.
    pub fn set_worthiness_gate(&self, gate: Arc<dyn crate::traits::WorthinessGate>) {
        let _ = self.worthiness_gate.set(gate);
    }

    /// Install the overnight intake's paragraph screen. Once; later calls are
    /// ignored.
    pub fn set_paragraph_screen(&self, screen: Arc<dyn crate::traits::ParagraphScreen>) {
        let _ = self.paragraph_screen.set(screen);
    }

    /// Override the auto-loaded reliability data file (plan §4.2).
    pub fn with_reliability_data(mut self, data: ReliabilityData) -> Self {
        self.reliability = data;
        self
    }

    /// Set the per-session pause flag (Kitty's unified incognito control —
    /// one chat-header toggle pauses both this engine and adaptive-pathway).
    /// While paused, the daemon loop hooks skip recall injection and turn-end
    /// learn for that session. Persisted, so it survives a daemon restart.
    pub async fn set_paused(&self, session_id: &str, paused: bool) -> Result<()> {
        self.db.set_paused(session_id, paused).await
    }

    /// Whether memorabilia recall/learn are paused for `session_id`.
    pub async fn is_paused(&self, session_id: &str) -> Result<bool> {
        self.db.is_paused(session_id).await
    }
}

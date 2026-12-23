//! Phase 4.2-4.4: claims carry attribution and stance, paraphrases merge,
//! and claims are disputed or superseded one at a time.

#![allow(clippy::field_reassign_with_default)]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use memorabilia::config::Config;
use memorabilia::embed::HashEmbedder;
use memorabilia::engine::Engine;
use memorabilia::learn::IngestInput;
use memorabilia::store::vectors::SqliteVectorIndex;
use memorabilia::store::Db;
use memorabilia::text::{normalize_text, sha256_hex};
use memorabilia::traits::{Embedder, StructuredChat};

const T0: &str = "2026-08-01T10:00:00Z";
const SPACE: &str = "test:semantic";

/// The lexical hash embedder under a semantic-looking tag: claim
/// consolidation deliberately skips the hash space, so tests that exercise
/// it need a tag that is not `__lexical_hash__`.
struct TaggedHash(HashEmbedder);

#[async_trait]
impl Embedder for TaggedHash {
    async fn embed(&self, text: &str) -> Result<(Vec<f32>, String), String> {
        let (v, _) = self.0.embed(text).await?;
        Ok((v, SPACE.to_string()))
    }
    fn model_tag(&self) -> &str {
        SPACE
    }
}

/// Answers extraction by the chunk's source, and the paraphrase check by
/// confirming every pair.
struct Scripted {
    by_source: HashMap<String, Value>,
    /// Paraphrase checks still to be stopped by the host.
    yields: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl StructuredChat for Scripted {
    async fn structured_chat(&self, messages: Vec<Value>, _schema: &Value) -> Result<Value, String> {
        let user = messages
            .iter()
            .rev()
            .find_map(|m| m.get("content").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        if user.contains("NEW: ") {
            use std::sync::atomic::Ordering::SeqCst;
            let left = self.yields.load(SeqCst);
            if left > 0 {
                self.yields.store(left - 1, SeqCst);
                return Err("the local model yielded to the user, who is back".into());
            }
            let n = user.matches("NEW: ").count();
            let same: Vec<Value> = (0..n).map(|i| json!({"pair": i, "same": true})).collect();
            return Ok(json!({ "same": same }));
        }
        let source = user
            .trim_start_matches("CHUNK (source_entity: ")
            .split(')')
            .next()
            .unwrap_or_default();
        self.by_source.get(source).cloned().ok_or_else(|| format!("no script for {source}"))
    }
}

fn node(claim: &str) -> String {
    format!("p_{}", &sha256_hex(&normalize_text(claim))[..24])
}

fn claim(text: &str) -> Value {
    json!({"claim": text, "importance": "medium", "urgency": "low", "decay_class": "transient",
           "urgency_expires_at": "", "attribution": "", "stance": "states"})
}

fn doc(content: &str, source: &str) -> IngestInput {
    IngestInput {
        content: content.into(),
        source_type: "Scraped".into(),
        source_name: source.into(),
        source_entity: source.into(),
        captured_at: T0.into(),
        intent: None,
    }
}

async fn engine(cfg: Config, script: Vec<(&str, Value)>) -> Engine {
    engine_yielding(cfg, script, 0).await
}

/// [`engine`] whose first `yields` paraphrase checks are stopped by the host.
async fn engine_yielding(cfg: Config, script: Vec<(&str, Value)>, yields: usize) -> Engine {
    let mut cfg = cfg;
    cfg.embedding_model = SPACE.into();
    cfg.conflict_probe_similarity_min = -1.0; // every other chunk is a probe neighbor
    let db = Db::open_in_memory().await.unwrap();
    db.init_vectors(cfg.embedding_dim).await.unwrap();
    let vectors = Arc::new(SqliteVectorIndex::new(db.pool().clone()));
    let chat = Arc::new(Scripted {
        by_source: script.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        yields: yields.into(),
    });
    let embedder = Arc::new(TaggedHash(HashEmbedder::new(cfg.embedding_dim)));
    Engine::new(cfg, db, chat, embedder, vectors)
}

async fn drain(e: &Engine) {
    for _ in 0..10 {
        if e.drain_extraction(T0).await.attempted == 0 {
            break;
        }
    }
}

#[tokio::test]
async fn a_superseded_claim_leaves_recall_but_stays_readable() {
    let old = "The Hartfield Bridge is closed to traffic for structural repairs";
    let new = "The Hartfield Bridge reopened to traffic in March 2026";
    // With two chunks, mean-centring makes them mirror images, so the
    // relevance floor would cut one of them whatever the query; supersession,
    // not the floor, is under test here.
    let mut cfg = Config::default();
    cfg.recall_min_cosine = -1.0;
    cfg.recall_inject_min = -1.0;
    cfg.recall_gap_min = 9.9;
    let e = engine(cfg, vec![
        ("citynews-2025", json!({"propositions": [claim(old)], "relations": []})),
        ("citynews-2026", json!({"propositions": [claim(new)], "relations": [
            {"my_claim": new, "other_claim_id": node(old), "kind": "supersedes", "strength": 0.9, "reason": "reopened"}
        ]})),
    ])
    .await;
    e.ingest(&doc("The Hartfield Bridge is closed to all traffic for structural repairs this winter.", "citynews-2025")).await;
    drain(&e).await;
    e.ingest(&doc("The Hartfield Bridge reopened to traffic in March 2026 after its repairs.", "citynews-2026")).await;
    drain(&e).await;

    let block = e.recall("Is the Hartfield Bridge open to traffic?").await.unwrap();
    assert!(block.contains("reopened to traffic"), "{block}");
    assert!(!block.contains("closed to traffic"), "the superseded claim must not be recalled: {block}");
    let view = e.render_item(&node(old), 0, 10).await.expect("still readable");
    assert!(view.claim.contains("superseded") && view.claim.contains("reopened"), "{}", view.claim);
}

#[tokio::test]
async fn a_dispute_shows_both_sides_and_feeds_the_counterpoint() {
    let pro = "AI tutors improve learning outcomes for students";
    let con = "AI tutors that hand out answers reduce what students learn";
    let mut argued = claim(pro);
    argued["attribution"] = json!("EdTech Weekly");
    argued["stance"] = json!("argues");
    let e = engine(Config::default(), vec![
        ("edtech", json!({"propositions": [argued], "relations": []})),
        ("study", json!({"propositions": [claim(con)], "relations": [
            {"my_claim": con, "other_claim_id": node(pro), "kind": "disputes", "strength": 0.8, "reason": "opposite findings"}
        ]})),
    ])
    .await;
    e.ingest(&doc("EdTech Weekly argues that AI tutors improve learning outcomes for students everywhere.", "edtech")).await;
    drain(&e).await;
    e.ingest(&doc("A study found that AI tutors that hand out answers reduce what students learn.", "study")).await;
    drain(&e).await;

    let block = e.recall("Do AI tutors improve learning outcomes for students?").await.unwrap();
    assert!(block.contains("EdTech Weekly argues:"), "an argument is attributed, not stated as fact: {block}");
    assert!(block.contains("(disputed by ["), "both sides are shown: {block}");
    let counter = e.counterpoint("AI tutors improve learning outcomes for students").await.expect("a counter-view");
    assert!(counter.claim.contains("reduce what students learn"), "{counter:?}");
    assert!(!counter.citation.is_empty());
}

#[tokio::test]
async fn a_confirmed_paraphrase_supports_the_existing_claim() {
    let a = "Solar panels lose about half a percent of efficiency each year";
    let b = "Solar panels lose roughly half a percent of their efficiency every year";
    let mut cfg = Config::default();
    cfg.claim_merge_cosine = 0.3; // lexical vectors: make the paraphrase a candidate
    let e = engine(cfg, vec![
        ("energy-a", json!({"propositions": [claim(a)], "relations": []})),
        ("energy-b", json!({"propositions": [claim(b)], "relations": []})),
    ])
    .await;
    e.ingest(&doc("Solar panels lose about half a percent of efficiency each year of operation.", "energy-a")).await;
    drain(&e).await;
    let single = e.db.get_proposition(&node(a)).await.unwrap().unwrap().confidence;
    e.ingest(&doc("Solar panels lose roughly half a percent of their efficiency every year, studies say.", "energy-b")).await;
    drain(&e).await;

    assert!(e.db.get_proposition(&node(b)).await.unwrap().is_none(), "the paraphrase did not become its own claim");
    let merged = e.db.get_proposition(&node(a)).await.unwrap().unwrap();
    assert_eq!(e.db.list_active_supporting_chunks(&node(a)).await.unwrap().len(), 2);
    assert!(merged.confidence > single, "two sources corroborate: {} > {single}", merged.confidence);
}

#[tokio::test]
async fn a_yield_in_the_paraphrase_check_leaves_the_text_for_later() {
    let a = "Solar panels lose about half a percent of efficiency each year";
    let b = "Solar panels lose roughly half a percent of their efficiency every year";
    let mut cfg = Config::default();
    cfg.claim_merge_cosine = 0.3;
    let e = engine_yielding(cfg, vec![
        ("energy-a", json!({"propositions": [claim(a)], "relations": []})),
        ("energy-b", json!({"propositions": [claim(b)], "relations": []})),
    ], 1)
    .await;
    e.ingest(&doc("Solar panels lose about half a percent of efficiency each year of operation.", "energy-a")).await;
    drain(&e).await;
    e.ingest(&doc("Solar panels lose roughly half a percent of their efficiency every year, studies say.", "energy-b")).await;

    let stopped = e.drain_extraction(T0).await;
    assert!(stopped.yielded, "{stopped:?}");
    assert_eq!((stopped.attempted, stopped.failed), (0, 0));
    assert!(e.db.get_proposition(&node(b)).await.unwrap().is_none(), "nothing half-written");

    // The next pass picks it up at once and merges it.
    drain(&e).await;
    assert!(e.db.get_proposition(&node(b)).await.unwrap().is_none());
    assert_eq!(e.db.list_active_supporting_chunks(&node(a)).await.unwrap().len(), 2);
}

#[tokio::test]
async fn use_is_a_lookup_a_citation_or_the_claim_in_the_answer() {
    let c = "Tern 4.0 replaced its plugin API with a capability-based permission model";
    let e = engine(Config::default(), vec![("devblog", json!({"propositions": [claim(c)], "relations": []}))]).await;
    e.ingest(&doc("Tern 4.0 replaced its plugin API with a capability-based permission model.", "devblog")).await;
    drain(&e).await;
    let id = node(c);
    let shown = vec![id.clone()];
    let used = |answer: &'static str, looked: Vec<String>| {
        let (e, shown) = (&e, shown.clone());
        async move { e.used_items(&shown, answer, &looked).await }
    };
    assert_eq!(used("Unrelated answer about bread.", vec![]).await, Vec::<String>::new());
    assert_eq!(used("See [ref] for details.", vec![id.clone()]).await, vec![id.clone()], "a lookup counts");
    let cited: &'static str = Box::leak(format!("As noted in [{id}], yes.").into_boxed_str());
    assert_eq!(used(cited, vec![]).await, vec![id.clone()], "a citation counts");
    assert_eq!(
        used("In Tern 4.0 the plugin API became a capability-based permission model.", vec![]).await,
        vec![id.clone()],
        "carrying the claim into the answer counts"
    );
}

/// Answers abstraction requests with a fixed abstract per claim (by a
/// keyword in the claim) and confirms every analogy pair; extraction by
/// source as [`Scripted`] does.
struct AnalogyScript {
    extraction: Scripted,
    abstracts: Vec<(&'static str, &'static str)>,
}

#[async_trait]
impl StructuredChat for AnalogyScript {
    async fn structured_chat(&self, messages: Vec<Value>, schema: &Value) -> Result<Value, String> {
        let system = messages.first().and_then(|m| m["content"].as_str()).unwrap_or_default().to_string();
        let user = messages.last().and_then(|m| m["content"].as_str()).unwrap_or_default().to_string();
        if system.starts_with("CLAIMS TO ABSTRACT") {
            let out: Vec<Value> = user
                .lines()
                .filter_map(|l| {
                    let (i, claim) = l.split_once(". ")?;
                    let abs = self.abstracts.iter().find(|(k, _)| claim.contains(k))?.1;
                    Some(json!({"claim": i.trim().parse::<u64>().ok()?, "abstract": abs}))
                })
                .collect();
            return Ok(json!({ "abstracts": out }));
        }
        if system.starts_with("ANALOGY PAIRS") {
            let n = user.matches("   B: ").count();
            let pairs: Vec<Value> = (0..n)
                .map(|k| json!({"pair": k, "analogous": true, "why": "comfort that removes struggle removes what struggle builds"}))
                .collect();
            return Ok(json!({ "pairs": pairs }));
        }
        self.extraction.structured_chat(messages, schema).await
    }
}

#[tokio::test]
async fn an_analogy_edge_brings_a_distant_claim_into_recall_with_its_reason() {
    let novel = "Brave New World depicts a society that trades struggle for engineered comfort";
    let study = "Students using unrestricted AI assistants scored lower on unassisted tests";
    let shared = "removing effortful struggle through comfort erodes the abilities the struggle built";
    let mut cfg = Config::default();
    cfg.embedding_model = SPACE.into();
    cfg.conflict_probe_similarity_min = -1.0;
    cfg.recall_min_cosine = -1.0;
    cfg.recall_gap_min = 9.9;
    cfg.retrieval_seed_chunks = 1; // only the direct hit seeds; the novel must come by the edge
    cfg.retrieval_min_seeds = 1;
    let db = Db::open_in_memory().await.unwrap();
    db.init_vectors(cfg.embedding_dim).await.unwrap();
    let vectors = Arc::new(SqliteVectorIndex::new(db.pool().clone()));
    let chat = Arc::new(AnalogyScript {
        extraction: Scripted {
            yields: Default::default(),
            by_source: [
                ("litnotes".to_string(), json!({"propositions": [claim(novel)], "relations": []})),
                ("edstudy".to_string(), json!({"propositions": [claim(study)], "relations": []})),
            ]
            .into_iter()
            .collect(),
        },
        abstracts: vec![("Brave New World", shared), ("AI assistants", shared)],
    });
    let embedder = Arc::new(TaggedHash(HashEmbedder::new(cfg.embedding_dim)));
    let e = Engine::new(cfg, db, chat, embedder, vectors);
    e.ingest(&doc("Brave New World depicts a society that trades struggle for engineered comfort.", "litnotes")).await;
    e.ingest(&doc("Students using unrestricted AI assistants scored lower on unassisted tests.", "edstudy")).await;
    drain(&e).await;

    let out = e.build_analogies(&|| true).await;
    assert_eq!(out.abstracted, 2);
    assert_eq!(out.edges, 2, "one confirmed pair, both directions: {out:?}");

    let block = e.recall("Do students using AI assistants score lower on unassisted tests?").await.unwrap();
    assert!(block.contains("unassisted tests"), "{block}");
    assert!(block.contains("Related by analogy"), "{block}");
    assert!(block.contains("Brave New World") && block.contains("why: comfort that removes struggle"), "{block}");
}

/// The hash embedder under a tag that moves from an old model to a new one,
/// as after an embedding-model change.
struct SwitchingSpace {
    inner: HashEmbedder,
    upgraded: std::sync::atomic::AtomicBool,
}

impl SwitchingSpace {
    fn tag(&self) -> &'static str {
        if self.upgraded.load(std::sync::atomic::Ordering::SeqCst) {
            SPACE
        } else {
            "test:old-model"
        }
    }
}

#[async_trait]
impl Embedder for SwitchingSpace {
    async fn embed(&self, text: &str) -> Result<(Vec<f32>, String), String> {
        let (v, _) = self.inner.embed(text).await?;
        Ok((v, self.tag().to_string()))
    }
    fn model_tag(&self) -> &str {
        self.tag()
    }
}

#[tokio::test]
async fn an_embedding_model_change_moves_chunks_and_claims_to_the_new_space() {
    let a = "Cognitive forcing functions reduce overreliance on AI advice";
    let b = "Explanations alone do not reduce overreliance on AI advice";
    let cfg = Config { embedding_model: SPACE.into(), ..Config::default() };
    let db = Db::open_in_memory().await.unwrap();
    db.init_vectors(cfg.embedding_dim).await.unwrap();
    let vectors = Arc::new(SqliteVectorIndex::new(db.pool().clone()));
    let chat = Arc::new(Scripted {
        yields: Default::default(),
        by_source: [
            ("hcistudy".to_string(), json!({"propositions": [claim(a)], "relations": []})),
            ("xaistudy".to_string(), json!({"propositions": [claim(b)], "relations": []})),
        ]
        .into_iter()
        .collect(),
    });
    let embedder = Arc::new(SwitchingSpace {
        inner: HashEmbedder::new(cfg.embedding_dim),
        upgraded: false.into(),
    });
    let e = Engine::new(cfg, db, chat, embedder.clone(), vectors);
    e.ingest(&doc("Cognitive forcing functions reduced overreliance on AI advice in three trials.", "hcistudy")).await;
    e.ingest(&doc("Explanations alone did not reduce overreliance on AI advice.", "xaistudy")).await;
    drain(&e).await;
    // One claim predates claim vectors: it has none at all.
    sqlx::query("DELETE FROM claim_vectors WHERE node_id = ?")
        .bind(node(b))
        .execute(e.db.pool())
        .await
        .unwrap();

    embedder.upgraded.store(true, std::sync::atomic::Ordering::SeqCst);
    let before = e.db.vector_coverage().await.unwrap();
    assert_eq!(before.active_chunks, 2);
    assert_eq!(before.active_claims, 2);
    assert_eq!(before.in_space(SPACE), (0, 0), "{before:?}");

    let moved = e.migrate_vectors_batch(50).await.unwrap();
    assert_eq!(moved, 4, "two chunks and two claims");
    let after = e.db.vector_coverage().await.unwrap();
    assert_eq!(after.in_space(SPACE), (2, 2), "{after:?}");
    assert_eq!(after.in_space("test:old-model"), (0, 0), "{after:?}");
    assert_eq!(e.migrate_vectors_batch(50).await.unwrap(), 0, "nothing left to move");
}

#[tokio::test]
async fn a_requested_migration_reports_an_estimate_and_moves_everything() {
    let cfg = Config { embedding_model: SPACE.into(), ..Config::default() };
    let db = Db::open_in_memory().await.unwrap();
    db.init_vectors(cfg.embedding_dim).await.unwrap();
    let vectors = Arc::new(SqliteVectorIndex::new(db.pool().clone()));
    let a = "Cognitive forcing functions reduce overreliance on AI advice";
    let chat = Arc::new(Scripted {
        yields: Default::default(),
        by_source: [("hcistudy".to_string(), json!({"propositions": [claim(a)], "relations": []}))]
            .into_iter()
            .collect(),
    });
    let embedder = Arc::new(SwitchingSpace {
        inner: HashEmbedder::new(cfg.embedding_dim),
        upgraded: false.into(),
    });
    let e = Arc::new(Engine::new(cfg, db, chat, embedder.clone(), vectors));
    e.ingest(&doc("Cognitive forcing functions reduced overreliance on AI advice in three trials.", "hcistudy")).await;
    drain(&e).await;
    let before = e.migration_status(true).await.unwrap();
    assert!(!before.needed, "nothing outside the live space yet: {before:?}");

    embedder.upgraded.store(true, std::sync::atomic::Ordering::SeqCst);
    let pending = e.migration_status(true).await.unwrap();
    assert!(pending.needed, "{pending:?}");
    assert_eq!((pending.chunks_pending, pending.claims_pending), (1, 1));
    assert!(pending.estimate_seconds.is_some(), "the probe measured a rate");

    assert!(e.start_migration());
    for _ in 0..200 {
        let s = e.migration_status(false).await.unwrap();
        if !s.running && !s.needed {
            assert_eq!(s.migrated, 2);
            assert_eq!(s.started_with, 2);
            assert!(s.last_error.is_none(), "{s:?}");
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the migration did not finish");
}

#[tokio::test]
async fn a_migration_keeps_a_copy_of_the_store_as_it_was() {
    let dir = std::env::temp_dir().join(format!("memorabilia_mig_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("memorabilia.db");
    let cfg = Config { embedding_model: SPACE.into(), ..Config::default() };
    let a = "Cognitive forcing functions reduce overreliance on AI advice";
    let chat = Arc::new(Scripted {
        yields: Default::default(),
        by_source: [("hcistudy".to_string(), json!({"propositions": [claim(a)], "relations": []}))]
            .into_iter()
            .collect(),
    });
    let embedder = Arc::new(SwitchingSpace {
        inner: HashEmbedder::new(cfg.embedding_dim),
        upgraded: false.into(),
    });
    let e = Engine::open_at(path.to_str().unwrap(), cfg, chat, embedder.clone()).await.unwrap();
    e.ingest(&doc("Cognitive forcing functions reduced overreliance on AI advice in three trials.", "hcistudy")).await;
    drain(&e).await;
    embedder.upgraded.store(true, std::sync::atomic::Ordering::SeqCst);

    assert!(e.start_migration());
    for _ in 0..300 {
        let s = e.migration_status(false).await.unwrap();
        if !s.running && !s.needed {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let backup = dir.join("memorabilia.db.pre-migration.bak");
    assert!(backup.exists(), "the copy is taken before anything moves");
    let old = Db::open(backup.to_str().unwrap()).await.unwrap();
    let in_new: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chunks WHERE embedding_model = ?")
        .bind(SPACE)
        .fetch_one(old.pool())
        .await
        .unwrap();
    assert_eq!(in_new, 0, "the copy holds the store from before the move");
    let now = e.migration_status(false).await.unwrap();
    assert!(!now.needed && now.last_error.is_none(), "{now:?}");
}

#[tokio::test]
async fn each_centring_method_recalls_the_matching_claim() {
    let fact = "The Hartfield Bridge reopened to traffic in March 2026";
    for method in ["user", "neutral", "none"] {
        let mut cfg = Config::default();
        cfg.recall_centering = method.into();
        cfg.recall_min_cosine = -1.0;
        cfg.recall_inject_min = -1.0;
        cfg.recall_gap_min = 9.9;
        let e = engine(cfg, vec![("citynews", json!({"propositions": [claim(fact)], "relations": []}))]).await;
        e.ingest(&doc("The Hartfield Bridge reopened to traffic in March 2026 after its repairs.", "citynews")).await;
        e.ingest(&doc("The council will vote on the new library budget in May.", "council")).await;
        drain(&e).await;
        let recalled = e.recall_turn_excluding("Is the Hartfield Bridge open again?", None, &Default::default()).await;
        let text = recalled.map(|r| r.text).unwrap_or_default();
        assert!(text.contains("reopened to traffic"), "{method}: {text}");
        if method == "neutral" {
            let key = format!("neutral_mean::v{}::{SPACE}", memorabilia::recall::neutral::NEUTRAL_REFERENCE_VERSION);
            assert!(e.db.get_setting(&key).await.unwrap().is_some(), "the neutral mean is cached");
        }
    }
}

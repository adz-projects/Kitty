//! Phase 3 acceptance: extraction via mock StructuredChat, learn-watermark
//! double-count guard, and promotion-gate isolation.

use adaptive_pathway::config::Config;
use adaptive_pathway::engine::PathwayEngine;
use adaptive_pathway::learn::{self, LearnRequest, LearnTrigger};
use adaptive_pathway::store::beliefs::{Layer, Provenance};
use adaptive_pathway::traits::MockChat;
use serde_json::json;
use sqlx::SqlitePool;
use std::str::FromStr;

/// Build a minimal in-memory host `bigtiny.db` with the `messages`/`sessions`
/// tables the learn host-seam reads.
async fn host_pool() -> SqlitePool {
    let options = sqlx::sqlite::SqliteConnectOptions::from_str("sqlite::memory:").unwrap();
    let pool = SqlitePool::connect_with(options).await.unwrap();
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS sessions (\
           id TEXT PRIMARY KEY, status TEXT DEFAULT 'idle', updated_at TEXT DEFAULT (datetime('now')))",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS messages (\
           session_id TEXT, role TEXT, content TEXT, rowid INTEGER PRIMARY KEY AUTOINCREMENT)",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool
}

async fn insert_message(pool: &SqlitePool, session: &str, role: &str, content: &str) -> i64 {
    sqlx::query("INSERT INTO messages (session_id, role, content) VALUES (?, ?, ?)")
        .bind(session)
        .bind(role)
        .bind(content)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
}

/// A MockChat returning one direct_statement observation.
fn chat_one() -> MockChat {
    MockChat {
        response: json!({
            "observations": [{
                "statement": "The user prefers terse code comments.",
                "provenance": "direct_statement",
                "layer": "context",
                "domain": "coding",
                "evidence": "stated explicitly"
            }],
            "corrections": [],
            "tone": "neutral",
            "open_topics": []
        }),
    }
}

#[tokio::test]
async fn extraction_records_observation_and_advances_watermark() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let host = host_pool().await;
    let rowid = insert_message(&host, "s1", "user", "I like terse comments.").await;
    let chat = chat_one();

    let outcome = learn::extract_and_record(
        &engine,
        &host,
        &chat,
        LearnRequest {
            session_id: "s1",
            through_rowid: rowid,
            given_chunk: None,
        },
        LearnTrigger::TurnEnd,
    )
    .await
    .unwrap();

    assert_eq!(outcome.observations, 1);

    let watermark = engine.db.last_learned_rowid("s1").await.unwrap();
    assert_eq!(watermark, rowid);

    // The observation became a belief.
    let beliefs = engine.db.list_beliefs(None).await.unwrap();
    assert_eq!(beliefs.len(), 1);
    assert_eq!(
        beliefs[0].layer,
        Layer::Context,
        "extractor must never write identity; context is the top layer it can write"
    );
    assert!(!beliefs[0].tested);
}

#[tokio::test]
async fn no_double_count_on_second_pass() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let host = host_pool().await;
    let rowid = insert_message(&host, "s1", "user", "I like terse comments.").await;

    let req = LearnRequest {
        session_id: "s1",
        through_rowid: rowid,
        given_chunk: None,
    };
    let chat = chat_one();

    let o1 = learn::extract_and_record(&engine, &host, &chat, req.clone(), LearnTrigger::TurnEnd)
        .await
        .unwrap();
    assert_eq!(o1.observations, 1);

    // Second pass through the same rowid -> watermark guard skips.
    let o2 = learn::extract_and_record(&engine, &host, &chat, req, LearnTrigger::TurnEnd)
        .await
        .unwrap();
    assert_eq!(o2.observations, 0, "double-count guard must skip re-processing");

    let beliefs = engine.db.list_beliefs(None).await.unwrap();
    assert_eq!(beliefs.len(), 1);
}

#[tokio::test]
async fn watermark_never_regresses_on_out_of_order() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let host = host_pool().await;
    let r1 = insert_message(&host, "s1", "user", "msg one").await;
    let r2 = insert_message(&host, "s1", "user", "msg two").await;
    let chat = chat_one();

    // Learn through r2 first.
    learn::extract_and_record(
        &engine,
        &host,
        &chat,
        LearnRequest { session_id: "s1", through_rowid: r2, given_chunk: None },
        LearnTrigger::TurnEnd,
    )
    .await
    .unwrap();
    assert_eq!(engine.db.last_learned_rowid("s1").await.unwrap(), r2);

    // A compaction pass folding an earlier range (r1) must NOT move it back.
    learn::extract_and_record(
        &engine,
        &host,
        &chat,
        LearnRequest { session_id: "s1", through_rowid: r1, given_chunk: None },
        LearnTrigger::Compaction,
    )
    .await
    .unwrap();
    assert_eq!(
        engine.db.last_learned_rowid("s1").await.unwrap(),
        r2,
        "watermark must never regress"
    );
}

#[tokio::test]
async fn concurrent_second_pass_yields_zero_new() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let host = host_pool().await;
    let rowid = insert_message(&host, "s1", "user", "context").await;
    let req = LearnRequest { session_id: "s1", through_rowid: rowid, given_chunk: None };

    // Run two passes concurrently; both may attempt, but the per-session
    // learn lock + watermark guard ensure at most one records observations.
    let chat = chat_one();
    let (a, b) = tokio::join!(
        learn::extract_and_record(&engine, &host, &chat, req.clone(), LearnTrigger::TurnEnd),
        learn::extract_and_record(&engine, &host, &chat, req, LearnTrigger::TurnEnd),
    );
    let total = a.unwrap().observations + b.unwrap().observations;
    let beliefs = engine.db.list_beliefs(None).await.unwrap();
    assert!(total >= 1);
    assert_eq!(beliefs.len(), 1, "concurrent passes must not double-insert");
}

#[tokio::test]
async fn promotion_each_gate_blocks_independently() {
    use adaptive_pathway::consolidate::promotion_gates_pass;
    use adaptive_pathway::store::beliefs::Belief;

    let base = Belief {
        id: "b".into(),
        text: "x".into(),
        embedding: vec![1.0, 0.0],
        confidence: 0.7,
        provenance: Provenance::DirectStatement,
        layer: Layer::Context,
        tested: false,
        domain: None,
        tier: "context".into(),
        support_count: 5,
        distinct_sessions: 3,
        contradict_count: 0,
        pinned: false,
        last_confirmed_at: None,
        consolidated_at: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        session_id: None,
        embedding_model: Config::default().embedding.ollama_model,
        kind: adaptive_pathway::store::beliefs::BeliefKind::Context,
    };

    // pass when all four gates hold
    assert!(promotion_gates_pass(&base));

    // gate 1: support_count < 3
    let mut b = base.clone();
    b.support_count = 2;
    assert!(!promotion_gates_pass(&b), "support_count gate must block");

    // gate 2: distinct_sessions < 2
    let mut b = base.clone();
    b.distinct_sessions = 1;
    assert!(!promotion_gates_pass(&b), "distinct_sessions gate must block");

    // gate 3: provenance not in {direct, controlled, correction} AND untested
    let mut b = base.clone();
    b.provenance = Provenance::InferredPattern;
    b.tested = false;
    assert!(!promotion_gates_pass(&b), "provenance gate must block");

    // gate 3 alternative: tested bypasses the provenance gate
    let mut b = base.clone();
    b.provenance = Provenance::SingleObservation;
    b.tested = true;
    assert!(promotion_gates_pass(&b), "tested should satisfy the provenance gate");

    // gate 4: confidence < 0.65
    let mut b = base.clone();
    b.confidence = 0.6;
    assert!(!promotion_gates_pass(&b), "confidence gate must block");
}

#[tokio::test]
async fn paused_session_learn_is_skipped() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    engine.set_paused("s1", true).await.unwrap();
    let host = host_pool().await;
    let rowid = insert_message(&host, "s1", "user", "something").await;
    let chat = chat_one();
    let outcome = learn::extract_and_record(
        &engine,
        &host,
        &chat,
        LearnRequest { session_id: "s1", through_rowid: rowid, given_chunk: None },
        LearnTrigger::TurnEnd,
    )
    .await
    .unwrap();
    assert_eq!(outcome.observations, 0);
    assert!(engine.db.list_beliefs(None).await.unwrap().is_empty());
}

/// Regression for issue #8 (the global exchange counter never advanced --
/// no caller ever invoked `bump_global_exchange`, so assumption scheduling
/// could never leave `Scheduled`, meaning `[Worth testing this turn]` could
/// never actually surface): each genuine learn pass bumps the counter.
#[tokio::test]
async fn extract_and_record_bumps_the_global_exchange_counter() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let host = host_pool().await;
    let chat = chat_one();

    assert_eq!(engine.db.global_exchange_count().await.unwrap(), 0);

    let r1 = insert_message(&host, "s1", "user", "one").await;
    learn::extract_and_record(
        &engine,
        &host,
        &chat,
        LearnRequest { session_id: "s1", through_rowid: r1, given_chunk: None },
        LearnTrigger::TurnEnd,
    )
    .await
    .unwrap();
    assert_eq!(engine.db.global_exchange_count().await.unwrap(), 1);

    let r2 = insert_message(&host, "s1", "user", "two").await;
    learn::extract_and_record(
        &engine,
        &host,
        &chat,
        LearnRequest { session_id: "s1", through_rowid: r2, given_chunk: None },
        LearnTrigger::TurnEnd,
    )
    .await
    .unwrap();
    assert_eq!(engine.db.global_exchange_count().await.unwrap(), 2);

    // A pass that's skipped by the watermark guard (nothing new to learn)
    // must NOT bump the counter -- only genuine learn passes count.
    learn::extract_and_record(
        &engine,
        &host,
        &chat,
        LearnRequest { session_id: "s1", through_rowid: r2, given_chunk: None },
        LearnTrigger::TurnEnd,
    )
    .await
    .unwrap();
    assert_eq!(engine.db.global_exchange_count().await.unwrap(), 2, "a skipped (already-learned) pass must not bump the counter");
}

/// Regression for issue #6: after a daemon restart, `PathwayEngine`'s
/// in-memory `paused_override` map starts empty regardless of what's
/// persisted -- `db.set_paused` (bypassing `engine.set_paused`, which also
/// populates the in-memory map) reproduces exactly that post-restart state:
/// the DB says paused, the in-memory override knows nothing about it. The
/// learn path must still honor the DB-persisted pause.
#[tokio::test]
async fn learn_honors_a_db_only_pause_with_no_in_memory_override() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    engine.db.set_paused("s1", true).await.unwrap();

    let host = host_pool().await;
    let rowid = insert_message(&host, "s1", "user", "something").await;
    let chat = chat_one();
    let outcome = learn::extract_and_record(
        &engine,
        &host,
        &chat,
        LearnRequest { session_id: "s1", through_rowid: rowid, given_chunk: None },
        LearnTrigger::TurnEnd,
    )
    .await
    .unwrap();
    assert_eq!(outcome.observations, 0, "a DB-only pause (no in-memory override) must still be honored");
    assert!(engine.db.list_beliefs(None).await.unwrap().is_empty());
}

/// A gate that judges the chunk not worth learning skips the extraction call
/// entirely, but still advances the watermark so the range is not re-sent.
#[tokio::test]
async fn a_gated_pass_learns_nothing_and_advances_the_watermark() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    engine.set_gate(std::sync::Arc::new(adaptive_pathway::traits::MockGate {
        skip: Some(0.03),
        relevance: vec![],
        drop_below: 0.0,
    }));
    let host = host_pool().await;
    let rowid = insert_message(&host, "s1", "user", "thanks, that works").await;
    let outcome = learn::extract_and_record(
        &engine,
        &host,
        &chat_one(),
        LearnRequest {
            session_id: "s1",
            through_rowid: rowid,
            given_chunk: None,
        },
        LearnTrigger::TurnEnd,
    )
    .await
    .unwrap();
    assert_eq!(outcome.observations, 0);
    assert_eq!(engine.db.last_learned_rowid("s1").await.unwrap(), rowid);
}

#[tokio::test]
async fn extraction_records_kinds_links_tensions_and_test_results() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let host = host_pool().await;

    // Turn 1: a stance, plus a preference that pulls against it.
    let r1 = insert_message(&host, "s1", "user", "I think big tech firms only care about profit.").await;
    let chat = MockChat {
        response: json!({
            "observations": [
                {"statement": "The user believes big tech firms act only for profit.",
                 "provenance": "direct_statement", "layer": "context", "domain": "", "evidence": "",
                 "contradicts": "", "kind": "stance", "relates_to": []},
                {"statement": "The user relies heavily on big tech cloud services.",
                 "provenance": "inferred_pattern", "layer": "context", "domain": "", "evidence": "",
                 "contradicts": "", "kind": "context",
                 "relates_to": [{"known_belief": "The user believes big tech firms act only for profit.",
                                 "relation": "in_tension_with",
                                 "conflict": "Advice on where to host: avoiding these firms and using them exclude each other."}]}
            ],
            "corrections": [], "test_results": [], "tone": "", "open_topics": []
        }),
    };
    learn::extract_and_record(&engine, &host, &chat,
        LearnRequest { session_id: "s1", through_rowid: r1, given_chunk: None }, LearnTrigger::TurnEnd)
        .await
        .unwrap();
    let beliefs = engine.db.list_beliefs(None).await.unwrap();
    let stance = beliefs.iter().find(|b| b.text.contains("only for profit")).unwrap();
    let cloud = beliefs.iter().find(|b| b.text.contains("cloud services")).unwrap();
    assert_eq!(stance.kind, adaptive_pathway::store::beliefs::BeliefKind::Stance);
    assert!(!stance.tested, "a direct statement is not 'tested'");
    let ids = vec![stance.id.clone(), cloud.id.clone()];
    assert_eq!(engine.db.links_among(&ids).await.unwrap().len(), 1, "the relation is linked");
    assert_eq!(engine.db.open_tensions_for(&ids).await.unwrap().len(), 1, "in_tension_with opens a tension");

    // A test in flight, then a pass that confirms it.
    engine.db.insert_assumption(&adaptive_pathway::store::assumptions::Assumption {
        id: "a1".into(), belief_id: Some(cloud.id.clone()),
        text: cloud.text.clone(), confidence: cloud.confidence,
        state: adaptive_pathway::store::assumptions::AssumptionState::Surfaced,
        flagged_at_exchange: 0, created_at: chrono::Utc::now(), updated_at: chrono::Utc::now(),
    }).await.unwrap();
    engine.db.record_assumption_shown("a1", "s1", "h").await.unwrap();
    assert_eq!(engine.db.tests_in_flight("s1").await.unwrap().len(), 1);

    let r2 = insert_message(&host, "s1", "user", "Yes, honestly I put everything in the cloud.").await;
    let chat = MockChat {
        response: json!({
            "observations": [], "corrections": [],
            "test_results": [{"assumption": cloud.text, "outcome": "confirmed"}],
            "tone": "", "open_topics": []
        }),
    };
    learn::extract_and_record(&engine, &host, &chat,
        LearnRequest { session_id: "s1", through_rowid: r2, given_chunk: None }, LearnTrigger::TurnEnd)
        .await
        .unwrap();
    let cloud_after = engine.db.get_belief(&cloud.id).await.unwrap().unwrap();
    assert!(cloud_after.tested, "a confirmed test validates the belief");
    assert!(cloud_after.confidence > cloud.confidence);
    assert!(engine.db.tests_in_flight("s1").await.unwrap().is_empty(), "judged tests leave the in-flight list");
    let a = engine.db.get_assumption("a1").await.unwrap().unwrap();
    assert_eq!(a.state, adaptive_pathway::store::assumptions::AssumptionState::Passed);
}

#[tokio::test]
async fn consolidation_stages_single_session_inferred_and_synthesizes_across_sessions() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let now = chrono::Utc::now();

    let mut conv_b = adaptive_pathway::store::beliefs::Belief {
        id: "conv_1".into(),
        text: "Asked about Gigabyte B550 pricing".into(),
        embedding: vec![1.0, 0.0, 0.0],
        confidence: 0.4,
        provenance: Provenance::InferredPattern,
        layer: Layer::Conversation,
        tested: false,
        domain: Some("hardware".into()),
        tier: "conversation".into(),
        support_count: 1,
        distinct_sessions: 1,
        contradict_count: 0,
        pinned: false,
        last_confirmed_at: Some(now),
        consolidated_at: None,
        created_at: now,
        updated_at: now,
        session_id: Some("s1".into()),
        embedding_model: engine.cfg.embedding.ollama_model.clone(),
        kind: adaptive_pathway::store::beliefs::BeliefKind::Context,
    };
    engine.db.insert_belief(&conv_b).await.unwrap();

    // Explicit DirectStatement in the same session still promotes directly.
    conv_b.id = "conv_direct".into();
    conv_b.text = "User prefers structural critique before polish".into();
    conv_b.provenance = Provenance::DirectStatement;
    conv_b.embedding = vec![0.0, 1.0, 0.0];
    engine.db.insert_belief(&conv_b).await.unwrap();

    adaptive_pathway::consolidate::consolidate_session(&engine.db, "s1")
        .await
        .unwrap();

    // Direct statement promoted; inferred single-session moved to staged_evidence.
    assert!(engine
        .db
        .get_belief("conv_1")
        .await
        .unwrap()
        .is_none());
    let direct = engine.db.get_belief("conv_direct").await.unwrap().unwrap();
    assert_eq!(direct.layer, Layer::Context);
    let pending = engine.db.list_pending_staged_evidence(10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].session_id, "s1");

    // Add two more staged items from a second session so cross-session synthesis runs.
    for (id, sid, stmt) in [
        ("st2", "s2", "Reads ArXiv papers on pedagogical AI"),
        ("st3", "s2", "Asks for preprints instead of journal PDFs"),
    ] {
        engine
            .db
            .insert_staged_evidence(&adaptive_pathway::store::staged::StagedEvidence {
                id: id.into(),
                session_id: sid.into(),
                statement: stmt.into(),
                kind: adaptive_pathway::store::beliefs::BeliefKind::Preference,
                provenance: Provenance::InferredPattern,
                domain: None,
                evidence: None,
                embedding: vec![0.0, 0.0, 1.0],
                embedding_model: engine.cfg.embedding.ollama_model.clone(),
                created_at: now,
                synthesized_at: None,
            })
            .await
            .unwrap();
    }

    let synth_chat = MockChat {
        response: json!({
            "patterns": [
                {
                    "statement": "Relies more on ArXiv preprints than journal-published articles.",
                    "kind": "preference",
                    "domain": "",
                    "evidence_ids": [pending[0].id, "st2", "st3"]
                },
                {
                    "statement": "Single-session pattern that must be rejected.",
                    "kind": "preference",
                    "domain": "",
                    "evidence_ids": ["st2", "st3"]
                }
            ]
        }),
    };
    let written = learn::synthesize_staged_evidence(&engine, &synth_chat)
        .await
        .unwrap();
    assert_eq!(written, 1, "only the cross-session pattern (>= 2 sessions) is promoted");
    let ctx = engine.db.list_beliefs(Some(Layer::Context)).await.unwrap();
    let arxiv = ctx
        .iter()
        .find(|b| b.text.contains("ArXiv preprints"))
        .expect("synthesized trait in Context");
    assert_eq!(arxiv.distinct_sessions, 2);
    assert!(engine.db.list_pending_staged_evidence(10).await.unwrap().is_empty());
}

#[tokio::test]
async fn extractor_clamps_uncorroborated_context_observations_to_conversation_for_staging() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let host = host_pool().await;
    let r1 = insert_message(&host, "s_clamp", "user", "What is a Gigabyte B550 motherboard price?").await;
    let chat = MockChat {
        response: json!({
            "observations": [
                {
                    "statement": "Interested in Gigabyte B550 pricing.",
                    "provenance": "inferred_pattern",
                    "layer": "context",
                    "domain": "hardware",
                    "evidence": "asked about price",
                    "contradicts": "",
                    "kind": "context",
                    "relates_to": []
                },
                {
                    "statement": "Prefers motherboard boxes in white.",
                    "provenance": "single_observation",
                    "layer": "context",
                    "domain": "",
                    "evidence": "",
                    "contradicts": "",
                    "kind": "preference",
                    "relates_to": []
                }
            ],
            "corrections": [],
            "test_results": []
        }),
    };
    learn::extract_and_record(
        &engine,
        &host,
        &chat,
        LearnRequest {
            session_id: "s_clamp",
            through_rowid: r1,
            given_chunk: None,
        },
        LearnTrigger::TurnEnd,
    )
    .await
    .unwrap();

    // Neither uncorroborated claim may enter Layer::Context directly.
    assert!(engine.db.list_beliefs(Some(Layer::Context)).await.unwrap().is_empty());
    let conv = engine.db.list_beliefs(Some(Layer::Conversation)).await.unwrap();
    assert_eq!(conv.len(), 2);

    // Consolidation stages both one-offs, waiting for another chat to
    // corroborate them.
    adaptive_pathway::consolidate::consolidate_session(&engine.db, "s_clamp")
        .await
        .unwrap();
    assert!(engine.db.list_beliefs(Some(Layer::Context)).await.unwrap().is_empty());
    assert_eq!(engine.db.list_pending_staged_evidence(10).await.unwrap().len(), 2);
}

fn conv_belief(id: &str, session: &str, embedding: Vec<f32>, model: &str) -> adaptive_pathway::store::beliefs::Belief {
    let now = chrono::Utc::now();
    adaptive_pathway::store::beliefs::Belief {
        id: id.into(),
        text: format!("belief {id}"),
        embedding,
        confidence: 0.30,
        provenance: Provenance::InferredPattern,
        layer: Layer::Conversation,
        tested: false,
        domain: None,
        tier: "conversation".into(),
        support_count: 1,
        distinct_sessions: 1,
        contradict_count: 0,
        pinned: false,
        last_confirmed_at: Some(now),
        consolidated_at: None,
        created_at: now,
        updated_at: now,
        session_id: Some(session.into()),
        embedding_model: model.into(),
        kind: adaptive_pathway::store::beliefs::BeliefKind::Preference,
    }
}

#[tokio::test]
async fn intake_promotes_recurring_and_cross_chat_corroborated_one_offs() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let model = engine.cfg.embedding.ollama_model.clone();

    // Seen twice in one chat: promoted on its own evidence.
    let mut twice = conv_belief("twice", "s1", vec![1.0, 0.0, 0.0], &model);
    twice.support_count = 2;
    engine.db.insert_belief(&twice).await.unwrap();
    // A one-off: staged.
    engine
        .db
        .insert_belief(&conv_belief("once_a", "s1", vec![0.0, 1.0, 0.0], &model))
        .await
        .unwrap();
    adaptive_pathway::consolidate::consolidate_session(&engine.db, "s1")
        .await
        .unwrap();
    assert_eq!(engine.db.get_belief("twice").await.unwrap().unwrap().layer, Layer::Context);
    assert!(engine.db.get_belief("once_a").await.unwrap().is_none());
    assert_eq!(engine.db.list_pending_staged_evidence(10).await.unwrap().len(), 1);

    // The same one-off in a second chat: corroborated, so promoted with two
    // sessions, and the staged copy is consumed. No model call involved.
    engine
        .db
        .insert_belief(&conv_belief("once_b", "s2", vec![0.05, 0.99, 0.0], &model))
        .await
        .unwrap();
    adaptive_pathway::consolidate::consolidate_session(&engine.db, "s2")
        .await
        .unwrap();
    let b = engine.db.get_belief("once_b").await.unwrap().unwrap();
    assert_eq!(b.layer, Layer::Context);
    assert_eq!(b.distinct_sessions, 2);
    assert!(b.confidence > 0.30);
    assert!(engine.db.list_pending_staged_evidence(10).await.unwrap().is_empty());
}

#[tokio::test]
async fn synthesis_consumes_only_cited_evidence_and_skips_an_unchanged_set() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let model = engine.cfg.embedding.ollama_model.clone();
    let now = chrono::Utc::now();
    for (id, sid) in [("a", "s1"), ("b", "s2"), ("c", "s3")] {
        engine
            .db
            .insert_staged_evidence(&adaptive_pathway::store::staged::StagedEvidence {
                id: id.into(),
                session_id: sid.into(),
                statement: format!("observation {id}"),
                kind: adaptive_pathway::store::beliefs::BeliefKind::Preference,
                provenance: Provenance::InferredPattern,
                domain: None,
                evidence: None,
                embedding: vec![0.0, 0.0, 1.0],
                embedding_model: model.clone(),
                created_at: now,
                synthesized_at: None,
            })
            .await
            .unwrap();
    }
    let chat = MockChat {
        response: json!({"patterns": [{
            "statement": "Cross-chat pattern.",
            "kind": "preference",
            "domain": "",
            "evidence_ids": ["a", "b"]
        }]}),
    };
    assert_eq!(learn::synthesize_staged_evidence(&engine, &chat).await.unwrap(), 1);
    let left: Vec<String> = engine
        .db
        .list_pending_staged_evidence(10)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(left, vec!["c".to_string()], "uncited evidence stays pending");

    // Nothing staged since: the model is not asked again.
    let panic_chat = MockChat { response: json!({"patterns": [{
        "statement": "Must not be written.",
        "kind": "preference",
        "domain": "",
        "evidence_ids": ["c", "a"]
    }]}) };
    assert_eq!(learn::synthesize_staged_evidence(&engine, &panic_chat).await.unwrap(), 0);
}

/// Facts that are both true, a tension with no conflict named, and account
/// details: none of them is learned as such.
#[tokio::test]
async fn two_facts_are_not_a_tension_and_identifiers_are_not_learned() {
    let engine = PathwayEngine::open_in_memory(Config::default()).await.unwrap();
    let host = host_pool().await;
    let r1 = insert_message(&host, "s1", "user", "I keep bees and I also restore clocks.").await;
    let obs = |statement: &str, kind: &str, relates: serde_json::Value| {
        json!({"statement": statement, "provenance": "direct_statement", "layer": "context",
               "domain": "", "evidence": "", "contradicts": "", "kind": kind, "relates_to": relates})
    };
    let tension = |known: &str, conflict: &str| {
        json!([{"known_belief": known, "relation": "in_tension_with", "conflict": conflict}])
    };
    let chat = MockChat {
        response: json!({
            "observations": [
                obs("Keeps bees in a rural garden.", "context", json!([])),
                obs("Restores antique clocks for a living.", "context",
                    tension("Keeps bees in a rural garden.", "Both take a lot of time on weekends.")),
                obs("Prefers short answers.", "preference", tension("Keeps bees in a rural garden.", "")),
                obs("The user's forum username is their address, pat@example.com.", "trait", json!([])),
            ],
            "corrections": [], "test_results": []
        }),
    };
    learn::extract_and_record(&engine, &host, &chat,
        LearnRequest { session_id: "s1", through_rowid: r1, given_chunk: None }, LearnTrigger::TurnEnd)
        .await
        .unwrap();
    let beliefs = engine.db.list_beliefs(None).await.unwrap();
    assert_eq!(beliefs.len(), 3, "{:?}", beliefs.iter().map(|b| &b.text).collect::<Vec<_>>());
    assert!(beliefs.iter().all(|b| !b.text.contains('@')));
    let ids: Vec<String> = beliefs.iter().map(|b| b.id.clone()).collect();
    assert!(engine.db.open_tensions_for(&ids).await.unwrap().is_empty());
    assert!(engine.db.links_among(&ids).await.unwrap().is_empty());
}

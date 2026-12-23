//! Recall evals for the two memory engines, run against the real LiteRT
//! EmbeddingGemma model (relevance thresholds mean nothing in the lexical-hash
//! space the crates' own tests use). Measurements, not gates: each run prints
//! a per-case table and summary rates, and fails only on setup errors -- or on
//! any miss when `MEMORY_EVAL_STRICT=1`.
//!
//! The labelled cases are data: `docs/memory-eval/pathway_cases.json`,
//! `docs/memory-eval/memorabilia_cases.json` (a topically diverse store) and
//! `docs/memory-eval/memorabilia_specialist_cases.json` (a domain-concentrated
//! one); override with `MEMORY_EVAL_PATHWAY` / `MEMORY_EVAL_MEMORABILIA` /
//! `MEMORY_EVAL_MEMORABILIA_SPECIALIST`. Memorabilia documents
//! carry scripted claims, so extraction quality is out of scope here; this
//! measures what recall injects.
//!
//! ```text
//! KITTY_EMBED_MODEL=<embeddinggemma-2-text-270m.litertlm> \
//! KITTY_LITERT_LM_EMBED_LIB=<litert-lm-embed.dll> \
//!   cargo test --release --features litert-embed --lib -- --ignored memory_eval --nocapture
//! ```
//!
//! A legacy `.tflite` model takes `KITTY_LITERT_LIB` (`libLiteRt.dll`) and
//! `KITTY_EMBED_TOKENIZER` (`tokenizer.json`) instead of the LiteRT-LM library.

use serde::Deserialize;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn fixture(var: &str, file: &str) -> String {
    let path = env(var).unwrap_or_else(|| {
        format!("{}/../../docs/memory-eval/{file}", env!("CARGO_MANIFEST_DIR"))
    });
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

#[cfg(feature = "litert-embed")]
mod litert_recall {
    use super::{env, fixture};
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde::Deserialize;
    use serde_json::{json, Value};

    use adaptive_pathway::embed::SemanticEmbedder;

    /// A fixed "now" for extraction bookkeeping, so runs are comparable.
    const NOW: &str = "2026-11-09T12:00:00Z";

    /// The live embedder plus the space tag production uses for it, or `None`
    /// (with a note) when the model paths aren't set.
    fn live_embedder() -> Option<(Arc<dyn SemanticEmbedder>, String)> {
        let Some(model) = env("KITTY_EMBED_MODEL") else {
            eprintln!("memory_eval: set KITTY_EMBED_MODEL (and its runtime, see the module docs); skipping");
            return None;
        };
        let stem = std::path::Path::new(&model)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".into());
        // Same dispatch as production (`lib.rs`): a `.litertlm` bundle runs
        // through LiteRT-LM's embedding API, a `.tflite` through raw TFLite.
        let embedder: Arc<dyn SemanticEmbedder> = if model.to_ascii_lowercase().ends_with(".litertlm") {
            let Some(lib) = env("KITTY_LITERT_LM_EMBED_LIB") else {
                eprintln!("memory_eval: a .litertlm model needs KITTY_LITERT_LM_EMBED_LIB; skipping");
                return None;
            };
            Arc::new(crate::litert::LiteRtLmEmbedder::spawn(lib, model))
        } else {
            let (Some(lib), Some(tok)) = (env("KITTY_LITERT_LIB"), env("KITTY_EMBED_TOKENIZER")) else {
                eprintln!("memory_eval: a .tflite model needs KITTY_LITERT_LIB and KITTY_EMBED_TOKENIZER; skipping");
                return None;
            };
            #[cfg(not(feature = "litert-tflite"))]
            {
                let _ = (lib, tok);
                eprintln!("memory_eval: a .tflite model needs --features litert-tflite; skipping");
                return None;
            }
            #[cfg(feature = "litert-tflite")]
            Arc::new(crate::litert::LiteRtEmbedder::spawn(lib, model, tok))
        };
        Some((embedder, format!("litert:{stem}")))
    }

    fn strict() -> bool {
        env("MEMORY_EVAL_STRICT").as_deref() == Some("1")
    }

    fn rate(hit: usize, total: usize) -> String {
        if total == 0 {
            "n/a".into()
        } else {
            format!("{hit}/{total} ({:.0}%)", 100.0 * hit as f64 / total as f64)
        }
    }

// ---------------------------------------------------------------- pathway --

#[derive(Deserialize)]
struct PathwayFixture {
    beliefs: Vec<FixtureBelief>,
    cases: Vec<PathwayCase>,
}

#[derive(Deserialize)]
struct FixtureBelief {
    id: String,
    text: String,
    layer: String,
    provenance: String,
    #[serde(default)]
    kind: String,
}

#[derive(Deserialize)]
struct PathwayCase {
    id: String,
    message: String,
    #[serde(default)]
    expect: Vec<String>,
    #[serde(default)]
    forbid: Vec<String>,
    #[serde(default)]
    expect_sections: Vec<String>,
}

fn layer(s: &str) -> adaptive_pathway::store::beliefs::Layer {
    use adaptive_pathway::store::beliefs::Layer;
    match s {
        "identity" => Layer::Identity,
        "conversation" => Layer::Conversation,
        _ => Layer::Context,
    }
}

#[tokio::test]
#[ignore]
async fn memory_eval_pathway() {
    use adaptive_pathway::config::Config;
    use adaptive_pathway::engine::PathwayEngine;
    use adaptive_pathway::store::beliefs::{Belief, Layer, Provenance};

    let Some((embedder, space)) = live_embedder() else { return };
    let fx: PathwayFixture =
        serde_json::from_str(&fixture("MEMORY_EVAL_PATHWAY", "pathway_cases.json")).expect("fixture");

    let mut cfg = Config::default();
    cfg.embedding.ollama_model = space.clone();

    // Embed the store once through the production provider (same projection
    // as a live engine), then give every case a fresh engine so no case's
    // recall state (relevance-floor EWMA, streaks) leaks into the next.
    let probe = PathwayEngine::open_with_embedder("sqlite::memory:", cfg.clone(), Some(embedder.clone()))
        .await
        .expect("probe engine");
    let mut vectors: HashMap<String, Vec<f32>> = HashMap::new();
    for b in &fx.beliefs {
        let (v, semantic) = probe.embed.embed_with_space(&b.text).await;
        assert!(semantic, "the LiteRT embedder did not answer for {:?}; check the model paths", b.id);
        vectors.insert(b.id.clone(), v);
    }

    let (mut exp_hit, mut exp_total, mut leak, mut forbid_total) = (0, 0, 0, 0);
    let (mut sec_hit, mut sec_total, mut clean_cases) = (0, 0, 0);
    let mut injected_total = 0usize;
    println!("\n{:<22} {:>3}  {:<40} sections", "case", "n", "missed / leaked");
    for case in &fx.cases {
        let engine = PathwayEngine::open_with_embedder("sqlite::memory:", cfg.clone(), Some(embedder.clone()))
            .await
            .expect("engine");
        let now = chrono::Utc::now();
        for b in &fx.beliefs {
            let provenance = Provenance::parse(&b.provenance);
            let l = layer(&b.layer);
            let (support, sessions) = match (l, provenance) {
                (Layer::Identity, _) => (3, 2),
                (_, Provenance::SingleObservation) => (1, 1),
                _ => (2, 1),
            };
            engine
                .db
                .insert_belief(&Belief {
                    id: b.id.clone(),
                    text: b.text.clone(),
                    embedding: vectors[&b.id].clone(),
                    confidence: provenance.initial_confidence(),
                    provenance,
                    layer: l,
                    tested: provenance.is_tested(),
                    domain: None,
                    tier: l.as_str().into(),
                    support_count: support,
                    distinct_sessions: sessions,
                    contradict_count: 0,
                    pinned: false,
                    last_confirmed_at: Some(now),
                    consolidated_at: None,
                    created_at: now,
                    updated_at: now,
                    session_id: None,
                    embedding_model: space.clone(),
                    kind: adaptive_pathway::store::beliefs::BeliefKind::parse(&b.kind),
                })
                .await
                .expect("insert belief");
        }
        let session = format!("eval-{}", case.id);
        let block = engine.recall(&session, &case.message).await.unwrap_or_default();
        let injected: HashSet<String> = engine
            .db
            .get_state(&session)
            .await
            .ok()
            .flatten()
            .map(|s| s.last_recall_ids.into_iter().collect())
            .unwrap_or_default();
        injected_total += injected.len();

        let missed: Vec<&str> =
            case.expect.iter().filter(|id| !injected.contains(*id)).map(String::as_str).collect();
        let leaked: Vec<&str> =
            case.forbid.iter().filter(|id| injected.contains(*id)).map(String::as_str).collect();
        let sections_missing: Vec<&str> = case
            .expect_sections
            .iter()
            .filter(|s| !block.contains(s.as_str()))
            .map(String::as_str)
            .collect();
        exp_total += case.expect.len();
        exp_hit += case.expect.len() - missed.len();
        forbid_total += case.forbid.len();
        leak += leaked.len();
        sec_total += case.expect_sections.len();
        sec_hit += case.expect_sections.len() - sections_missing.len();
        if missed.is_empty() && leaked.is_empty() && sections_missing.is_empty() {
            clean_cases += 1;
        }
        println!(
            "{:<22} {:>3}  {:<40} {}",
            case.id,
            injected.len(),
            format!(
                "{}{}",
                if missed.is_empty() { String::new() } else { format!("-{} ", missed.join(",")) },
                if leaked.is_empty() { String::new() } else { format!("+{}", leaked.join(",")) },
            ),
            if sections_missing.is_empty() { "ok".into() } else { format!("missing {}", sections_missing.join(", ")) },
        );
    }
    println!("\npathway recall over {} cases:", fx.cases.len());
    println!("  expected beliefs injected : {}", rate(exp_hit, exp_total));
    println!("  forbidden beliefs leaked  : {}", rate(leak, forbid_total));
    println!("  expected sections present : {}", rate(sec_hit, sec_total));
    println!("  mean beliefs injected     : {:.1}", injected_total as f64 / fx.cases.len().max(1) as f64);
    println!("  fully clean cases         : {}", rate(clean_cases, fx.cases.len()));
    if strict() {
        assert_eq!(clean_cases, fx.cases.len(), "MEMORY_EVAL_STRICT: not every case is clean");
    }
}

// ------------------------------------------------------------ memorabilia --

#[derive(Deserialize)]
struct MemFixture {
    documents: Vec<MemDocument>,
    cases: Vec<MemCase>,
    /// Claim pairs (substrings) the scripted model confirms as analogies.
    #[serde(default)]
    analogies: Vec<(String, String)>,
    /// Multi-turn chats replayed the way the engine recalls in production.
    #[serde(default)]
    sessions: Vec<MemSession>,
}

/// One chat: each turn is recalled as the agent loop does it (the message's
/// topic, the previous message's topic, and the items already shown in the
/// chat left out), and every injected item is classed as relevant to the
/// turn, another item of the core domain, adjacent, or unrelated.
#[derive(Deserialize)]
struct MemSession {
    id: String,
    turns: Vec<MemTurn>,
}

#[derive(Deserialize)]
struct MemTurn {
    message: String,
    /// Document ids whose claims would help this turn.
    #[serde(default)]
    relevant: Vec<String>,
}

#[derive(Deserialize)]
struct MemDocument {
    #[serde(default)]
    id: String,
    /// `core`, `adjacent` or `unrelated` (session reports only).
    #[serde(default)]
    group: Option<String>,
    /// Per-claim overrides of `group`, for a document that mixes them.
    #[serde(default)]
    claim_groups: HashMap<String, String>,
    source_entity: String,
    source_name: String,
    source_type: String,
    captured_at: String,
    #[serde(default)]
    decay_class: Option<String>,
    text: String,
    claims: Vec<String>,
    /// Claim relations the scripted model reports for this document
    /// (`other_claim` is matched to its proposition id).
    #[serde(default)]
    relations: Vec<FixtureRelation>,
    /// `claim -> [attribution, stance]` for claims the source attributes.
    #[serde(default)]
    attributions: HashMap<String, (String, String)>,
    /// `claim -> abstraction`, what the scripted model answers when asked to
    /// abstract a claim (analogy edges, Phase 4.7).
    #[serde(default)]
    abstracts: HashMap<String, String>,
}

#[derive(Deserialize)]
struct FixtureRelation {
    my_claim: String,
    other_claim: String,
    kind: String,
}

#[derive(Deserialize)]
struct MemCase {
    id: String,
    kind: String,
    message: String,
    #[serde(default)]
    expect: Vec<String>,
    #[serde(default)]
    expect_indirect: Vec<String>,
    #[serde(default)]
    forbid: Vec<String>,
    /// The most items recall may inject (`0`: nothing at all may inject).
    #[serde(default)]
    max_items: Option<usize>,
}

/// The Memorabilia fixtures to run, labelled: the balanced fixture
/// (`MEMORY_EVAL_MEMORABILIA` overrides it) and the domain-concentrated one
/// (`MEMORY_EVAL_MEMORABILIA_SPECIALIST`). Thresholds are global, so both run
/// under the same configuration.
fn memorabilia_fixtures() -> Vec<(&'static str, MemFixture)> {
    [
        ("balanced", "MEMORY_EVAL_MEMORABILIA", "memorabilia_cases.json"),
        ("specialist", "MEMORY_EVAL_MEMORABILIA_SPECIALIST", "memorabilia_specialist_cases.json"),
    ]
    .into_iter()
    .map(|(label, var, file)| {
        let fx = serde_json::from_str(&fixture(var, file)).unwrap_or_else(|e| panic!("fixture {file}: {e}"));
        (label, fx)
    })
    .collect()
}

/// How concentrated a set of vectors is: their mean pairwise cosine, and the
/// length of the mean of the unit vectors (1.0 when all are identical). A
/// topically diverse store scores lower on both than a specialist one.
fn concentration(vs: &[Vec<f32>]) -> (f32, f32) {
    let unit: Vec<Vec<f32>> = vs
        .iter()
        .map(|v| {
            let n = dot32(v, v).sqrt().max(f32::EPSILON);
            v.iter().map(|x| x / n).collect()
        })
        .collect();
    let (mut sum, mut n) = (0.0f32, 0usize);
    for i in 0..unit.len() {
        for j in i + 1..unit.len() {
            sum += dot32(&unit[i], &unit[j]);
            n += 1;
        }
    }
    let mean = mean_vec(&unit);
    (if n == 0 { 0.0 } else { sum / n as f32 }, dot32(&mean, &mean).sqrt())
}

/// Answers each extraction call with the claims scripted for the chunk's
/// source, so the eval measures recall rather than an extraction model.
struct ScriptedChat {
    by_source: HashMap<String, Value>,
    abstracts: HashMap<String, String>,
    analogies: Vec<(String, String)>,
}

#[async_trait]
impl memorabilia::traits::StructuredChat for ScriptedChat {
    async fn structured_chat(&self, messages: Vec<Value>, _schema: &Value) -> Result<Value, String> {
        let system = messages.first().and_then(|m| m["content"].as_str()).unwrap_or_default();
        let last = messages.last().and_then(|m| m["content"].as_str()).unwrap_or_default();
        if system.starts_with("CLAIMS TO ABSTRACT") {
            let out: Vec<Value> = last
                .lines()
                .filter_map(|l| {
                    let (i, claim) = l.split_once(". ")?;
                    let key = memorabilia::text::normalize_text(claim);
                    let abs = self
                        .abstracts
                        .iter()
                        .find(|(c, _)| memorabilia::text::normalize_text(c) == key)?
                        .1;
                    Some(json!({"claim": i.trim().parse::<u64>().ok()?, "abstract": abs}))
                })
                .collect();
            return Ok(json!({ "abstracts": out }));
        }
        if system.starts_with("ANALOGY PAIRS") {
            // Confirm only the pairs the fixture says are real analogies.
            let mut pairs = Vec::new();
            let mut k = 0u64;
            let mut lines = last.lines();
            while let (Some(a), Some(b)) = (lines.next(), lines.next()) {
                let yes = self.analogies.iter().any(|(x, y)| {
                    (a.contains(x.as_str()) && b.contains(y.as_str())) || (a.contains(y.as_str()) && b.contains(x.as_str()))
                });
                pairs.push(json!({"pair": k, "analogous": yes, "why": "the same pattern in a different setting"}));
                k += 1;
            }
            return Ok(json!({ "pairs": pairs }));
        }
        let user = messages
            .iter()
            .filter_map(|m| m.get("content").and_then(Value::as_str))
            .find(|c| c.starts_with("CHUNK (source_entity: "))
            .ok_or("no chunk in the extraction prompt")?;
        let source = user
            .trim_start_matches("CHUNK (source_entity: ")
            .split(')')
            .next()
            .unwrap_or_default();
        self.by_source
            .get(source)
            .cloned()
            .ok_or_else(|| format!("no scripted claims for source {source}"))
    }
}

/// The production adapter's shape (`memorabilia_host::SharedSemanticEmbedder`),
/// minus the hash fallback: an eval run with the embedder down is a setup
/// error, not a data point. Vectors are cached by text, because every case
/// re-ingests the whole fixture into a fresh store and the model is
/// deterministic.
struct LiveEmbedder {
    inner: Arc<dyn SemanticEmbedder>,
    tag: String,
    cache: std::sync::Mutex<HashMap<String, Vec<f32>>>,
}

impl LiveEmbedder {
    fn new(inner: Arc<dyn SemanticEmbedder>, tag: String) -> Self {
        Self { inner, tag, cache: Default::default() }
    }

    async fn vector(&self, text: &str) -> Vec<f32> {
        memorabilia::traits::Embedder::embed(self, text).await.expect("embed").0
    }
}

#[async_trait]
impl memorabilia::traits::Embedder for LiveEmbedder {
    async fn embed(&self, text: &str) -> Result<(Vec<f32>, String), String> {
        if let Some(v) = self.cache.lock().unwrap().get(text) {
            return Ok((v.clone(), self.tag.clone()));
        }
        let v = self
            .inner
            .embed(text)
            .await
            .ok_or_else(|| "LiteRT embedder did not answer".to_string())?;
        self.cache.lock().unwrap().insert(text.to_string(), v.clone());
        Ok((v, self.tag.clone()))
    }

    fn model_tag(&self) -> &str {
        &self.tag
    }
}

#[tokio::test]
#[ignore]
async fn memory_eval_memorabilia() {
    let Some((embedder, space)) = live_embedder() else { return };
    let dim = embedder
        .embed("dimension probe")
        .await
        .expect("the LiteRT embedder did not answer; check the model paths")
        .len();
    let mem_embedder = Arc::new(LiveEmbedder::new(embedder.clone(), space.clone()));
    let mut all_clean = true;
    // `MEMORY_EVAL_CENTERINGS`: scoring set-ups to compare, `;`-separated,
    // each `method[:recall_min_cosine]` (e.g. `user;neutral:0.20`). Default:
    // the shipped configuration only.
    let setups: Vec<(Option<String>, Option<f64>)> = match env("MEMORY_EVAL_CENTERINGS") {
        Some(list) => list
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let (m, f) = s.split_once(':').map_or((s, None), |(m, f)| (m, f.parse().ok()));
                (Some(m.to_string()), f)
            })
            .collect(),
        None => vec![(None, None)],
    };
    for (method, min) in &setups {
        for (label, fx) in memorabilia_fixtures() {
            let mut config = memorabilia::config::Config {
                embedding_dim: dim,
                embedding_model: space.clone(),
                ..Default::default()
            };
            if let Some(m) = method {
                config.recall_centering = m.clone();
            }
            if let Some(f) = min {
                config.recall_min_cosine = *f;
            }
            let label = match (method, min) {
                (None, _) => label.to_string(),
                (Some(m), None) => format!("{label} [{m}]"),
                (Some(m), Some(f)) => format!("{label} [{m}, floor {f}]"),
            };
            all_clean &= run_memorabilia_fixture(&label, &fx, &mem_embedder, config).await;
        }
    }
    if strict() {
        assert!(all_clean, "MEMORY_EVAL_STRICT: not every case is clean");
    }
}

/// Run one fixture's cases, print its table and summary, and return whether
/// every case was clean.
async fn run_memorabilia_fixture(
    label: &str,
    fx: &MemFixture,
    mem_embedder: &Arc<LiveEmbedder>,
    config: memorabilia::config::Config,
) -> bool {
    let by_source: HashMap<String, Value> = fx
        .documents
        .iter()
        .map(|d| {
            let decay = d.decay_class.clone().unwrap_or_else(|| "static".into());
            let props: Vec<Value> = d
                .claims
                .iter()
                .map(|c| {
                    let (who, stance) = d.attributions.get(c).cloned().unwrap_or_else(|| (String::new(), "states".into()));
                    json!({"claim": c, "importance": "medium", "urgency": "low",
                           "decay_class": decay, "urgency_expires_at": "",
                           "attribution": who, "stance": stance})
                })
                .collect();
            let node = |claim: &str| {
                format!("p_{}", &memorabilia::text::sha256_hex(&memorabilia::text::normalize_text(claim))[..24])
            };
            let relations: Vec<Value> = d
                .relations
                .iter()
                .map(|r| json!({"my_claim": r.my_claim, "other_claim_id": node(&r.other_claim),
                                "kind": r.kind, "strength": 0.9, "reason": "fixture"}))
                .collect();
            (d.source_entity.clone(), json!({"propositions": props, "relations": relations}))
        })
        .collect();
    let abstracts: HashMap<String, String> =
        fx.documents.iter().flat_map(|d| d.abstracts.clone()).collect();
    let chat = Arc::new(ScriptedChat { by_source, abstracts, analogies: fx.analogies.clone() });
    let mut claim_vecs = Vec::new();
    for c in fx.documents.iter().flat_map(|d| &d.claims) {
        claim_vecs.push(mem_embedder.vector(c).await);
    }
    let (pairwise, mean_len) = concentration(&claim_vecs);
    println!(
        "\n=== memorabilia / {label}: {} documents, {} claims; claim concentration: mean pairwise cosine {pairwise:.3}, |mean| {mean_len:.3} ===",
        fx.documents.len(),
        claim_vecs.len()
    );
    let ctx = StoreCtx { chat, embedder: mem_embedder.clone(), config };

    // Cold: a fresh store per case, as before (no floor history).
    let mut all_clean = run_cases(label, "cold", fx, &ctx, None).await;

    // Warm: one store whose self-tuning floor has history, as a store in use
    // has. Every case and session message is recalled once to log its cut,
    // then the log is folded as the nightly pass does.
    let warm = open_store(fx, &ctx).await;
    for m in fx.cases.iter().map(|c| c.message.as_str()).chain(
        fx.sessions.iter().flat_map(|s| s.turns.iter().map(|t| t.message.as_str())),
    ) {
        if let Some(topic) = crate::agent::memorabilia_harvest::topic_query(m) {
            let _ = warm.recall(&topic).await;
        }
    }
    memorabilia::recall::cut_log::fold_pending(&warm.db, ctx.config.recall_ewma_alpha)
        .await
        .expect("fold the cut log");
    // The floor history's key for this centring method (`recall::floor_space`).
    let space = &ctx.config.embedding_model;
    let floor_key = match ctx.config.recall_centering.as_str() {
        "neutral" => format!("{space}::neutral"),
        "none" => format!("{space}::raw"),
        _ => space.clone(),
    };
    let chunk_ewma = memorabilia::recall::cut_log::snapshot(&warm.db, &floor_key).await;
    let claim_ewma = memorabilia::recall::cut_log::snapshot(&warm.db, &format!("claims::{floor_key}")).await;
    println!(
        "\nwarm floor history: chunk EWMA {chunk_ewma:?}, claim EWMA {claim_ewma:?} (hard floor {}, slack {}, cold claim floor {})",
        ctx.config.recall_min_cosine,
        ctx.config.recall_ewma_slack,
        ctx.config.recall_min_cosine + 0.08
    );
    all_clean &= run_cases(label, "warm", fx, &ctx, Some(&warm)).await;

    if !fx.sessions.is_empty() {
        run_sessions(label, "cold", fx, &ctx, None).await;
        run_sessions(label, "warm", fx, &ctx, Some(&warm)).await;
    }
    all_clean
}

/// What every store a fixture opens is built from.
struct StoreCtx {
    chat: Arc<ScriptedChat>,
    embedder: Arc<LiveEmbedder>,
    config: memorabilia::config::Config,
}

/// A fresh in-memory store holding the fixture: ingested, extracted by the
/// scripted model, and through the overnight analogy step.
async fn open_store(fx: &MemFixture, ctx: &StoreCtx) -> Arc<memorabilia::engine::Engine> {
    use memorabilia::learn::IngestInput;
    let engine = memorabilia::engine::Engine::open_at(
        "sqlite::memory:",
        ctx.config.clone(),
        ctx.chat.clone(),
        ctx.embedder.clone(),
    )
    .await
    .expect("engine");
    for d in &fx.documents {
        engine
            .ingest(&IngestInput {
                content: d.text.clone(),
                source_type: d.source_type.clone(),
                source_name: d.source_name.clone(),
                source_entity: d.source_entity.clone(),
                captured_at: d.captured_at.clone(),
                intent: None,
            })
            .await;
    }
    for _ in 0..50 {
        let o = engine.drain_extraction(NOW).await;
        assert_eq!(o.failed, 0, "scripted extraction failed");
        if o.attempted == 0 {
            break;
        }
    }
    // The overnight step that follows extraction (analogy edges, 4.7).
    engine.build_analogies(&|| true).await;
    engine
}

/// The proposition id the store gives a claim.
fn node_id(claim: &str) -> String {
    format!("p_{}", &memorabilia::text::sha256_hex(&memorabilia::text::normalize_text(claim))[..24])
}

/// Run the single-question cases on fresh stores (`warm = None`) or on one
/// warmed store, print the table and summary, and return whether every case
/// was clean.
async fn run_cases(
    label: &str,
    mode: &str,
    fx: &MemFixture,
    ctx: &StoreCtx,
    warm: Option<&memorabilia::engine::Engine>,
) -> bool {
    #[derive(Default)]
    struct Tally {
        hit: usize,
        total: usize,
        leak: usize,
        forbid: usize,
        clean: usize,
        cases: usize,
        items: usize,
        over_max: usize,
    }
    let mut by_kind: std::collections::BTreeMap<String, Tally> = Default::default();
    let (mut ind_hit, mut ind_total) = (0, 0);
    println!("\n--- {label} / {mode}: single questions ---");
    println!("{:<28} {:<10} {:>3}  missed / leaked", "case", "kind", "n");
    for case in &fx.cases {
        // Cold: a fresh store per case, so no case's cut reaches another.
        let fresh;
        let engine = match warm {
            Some(e) => e,
            None => {
                fresh = open_store(fx, ctx).await;
                &fresh
            }
        };
        let block = engine.recall(&case.message).await.unwrap_or_default();
        let lines: Vec<&str> = block.lines().filter(|l| l.starts_with("- [")).collect();
        let present = |needle: &str| lines.iter().any(|l| l.contains(needle));
        let missed: Vec<&str> = case.expect.iter().filter(|s| !present(s)).map(String::as_str).collect();
        let leaked: Vec<&str> = case.forbid.iter().filter(|s| present(s)).map(String::as_str).collect();
        let ind_missed: Vec<&str> =
            case.expect_indirect.iter().filter(|s| !present(s)).map(String::as_str).collect();
        let over = case.max_items.is_some_and(|m| lines.len() > m);
        ind_total += case.expect_indirect.len();
        ind_hit += case.expect_indirect.len() - ind_missed.len();

        let t = by_kind.entry(case.kind.clone()).or_default();
        t.cases += 1;
        t.total += case.expect.len();
        t.hit += case.expect.len() - missed.len();
        t.forbid += case.forbid.len();
        t.leak += leaked.len();
        t.items += lines.len();
        t.over_max += usize::from(over);
        let clean = missed.is_empty() && leaked.is_empty() && ind_missed.is_empty() && !over;
        if clean {
            t.clean += 1;
        }
        let mut notes = Vec::new();
        if !missed.is_empty() {
            notes.push(format!("-[{}]", missed.join("; ")));
        }
        if !ind_missed.is_empty() {
            notes.push(format!("-indirect[{}]", ind_missed.join("; ")));
        }
        if !leaked.is_empty() {
            notes.push(format!("+[{}]", leaked.join("; ")));
        }
        if over {
            notes.push(format!("+{} items (max {})", lines.len(), case.max_items.unwrap_or(0)));
        }
        println!(
            "{:<28} {:<10} {:>3}  {}",
            case.id,
            case.kind,
            lines.len(),
            if notes.is_empty() { "ok".into() } else { notes.join(" ") }
        );
        // What a failing case injected, so a leak can be traced to its claim.
        if !clean {
            for l in &lines {
                let short: String = l.chars().take(130).collect();
                println!("      {short}");
            }
        }
    }
    println!("memorabilia / {label} / {mode}: recall over {} cases", fx.cases.len());
    let mut all_clean = true;
    for (kind, t) in &by_kind {
        all_clean &= t.clean == t.cases;
        println!(
            "  {kind:<10} expected {:<14} leaked {:<14} clean {:<12} items/turn {:.1}{}",
            rate(t.hit, t.total),
            rate(t.leak, t.forbid),
            rate(t.clean, t.cases),
            t.items as f64 / t.cases.max(1) as f64,
            if t.over_max > 0 { format!("  over max_items {}", t.over_max) } else { String::new() }
        );
    }
    println!("  indirect targets reached : {}", rate(ind_hit, ind_total));
    all_clean
}

/// Replay each session the way the agent loop recalls (`memorabilia_recall`
/// in `agent/loop_.rs`): the turn's topic (or the previous message's when the
/// turn has none), steered by the previous message's topic, leaving out the
/// items already shown in the chat. Reports what share of injected items
/// were relevant to the turn and what the rest were.
async fn run_sessions(
    label: &str,
    mode: &str,
    fx: &MemFixture,
    ctx: &StoreCtx,
    warm: Option<&memorabilia::engine::Engine>,
) {
    use crate::agent::memorabilia_harvest::topic_query;

    // proposition id -> (document id, group)
    let mut owner: HashMap<String, (String, String)> = HashMap::new();
    for d in &fx.documents {
        let group = d.group.clone().unwrap_or_else(|| "core".into());
        for c in &d.claims {
            let g = d.claim_groups.get(c).cloned().unwrap_or_else(|| group.clone());
            owner.insert(node_id(c), (d.id.clone(), g));
        }
    }
    let classes = ["relevant", "core-other", "adjacent", "unrelated"];
    let mut grand = [0usize; 4];
    println!("\n--- {label} / {mode}: sessions (items per turn: relevant / other core / adjacent / unrelated) ---");
    for s in &fx.sessions {
        let fresh;
        let engine = match warm {
            Some(e) => e,
            None => {
                fresh = open_store(fx, ctx).await;
                &fresh
            }
        };
        let mut shown: HashSet<String> = HashSet::new();
        let mut previous: Option<&str> = None;
        let mut totals = [0usize; 4];
        println!("{}", s.id);
        for (i, turn) in s.turns.iter().enumerate() {
            let previous_topic = previous.and_then(topic_query);
            let topic = topic_query(&turn.message).or_else(|| previous_topic.clone());
            previous = Some(turn.message.as_str());
            let recalled = match &topic {
                Some(t) => engine.recall_turn_excluding(t, previous_topic.as_deref(), &shown).await,
                None => None,
            };
            let Some(recalled) = recalled else {
                println!("  turn {}: nothing injected{}", i + 1, if topic.is_none() { " (no topic)" } else { "" });
                continue;
            };
            let mut counts = [0usize; 4];
            let mut misses = Vec::new();
            for id in &recalled.item_ids {
                let (doc, group) = owner.get(id).cloned().unwrap_or_else(|| ("?".into(), "unrelated".into()));
                let class = if turn.relevant.contains(&doc) {
                    0
                } else {
                    match group.as_str() {
                        "core" => 1,
                        "adjacent" => 2,
                        _ => 3,
                    }
                };
                counts[class] += 1;
                if class > 0 {
                    let line = recalled
                        .text
                        .lines()
                        .find(|l| l.contains(id.as_str()))
                        .unwrap_or_default();
                    misses.push(format!("[{}:{doc}] {}", classes[class], line.chars().take(110).collect::<String>()));
                }
            }
            shown.extend(recalled.item_ids.iter().cloned());
            for (t, c) in totals.iter_mut().zip(counts) {
                *t += c;
            }
            println!(
                "  turn {}: {} items  {} / {} / {} / {}",
                i + 1,
                recalled.item_ids.len(),
                counts[0],
                counts[1],
                counts[2],
                counts[3]
            );
            for m in misses {
                println!("      {m}");
            }
        }
        let n: usize = totals.iter().sum();
        println!(
            "  total {n} items: relevant {}, other core {}, adjacent {}, unrelated {}",
            rate(totals[0], n),
            rate(totals[1], n),
            rate(totals[2], n),
            rate(totals[3], n)
        );
        for (g, t) in grand.iter_mut().zip(totals) {
            *g += t;
        }
    }
    let n: usize = grand.iter().sum();
    println!(
        "memorabilia / {label} / {mode} sessions: {n} items; relevant {}, other core {}, adjacent {}, unrelated {}",
        rate(grand[0], n),
        rate(grand[1], n),
        rate(grand[2], n),
        rate(grand[3], n)
    );
}

/// Replay real messages against a copy of a real store, with the recall trace
/// on (`MEMORABILIA_RECALL_TRACE`): what the store can reach, then per turn
/// the stage timings, floors, top candidates with the channel that admitted
/// each, and what was shown. The store is copied first; the original is only
/// read.
///
/// `MEMORY_EVAL_STORE` is a `memorabilia.db` (take it with sqlite3 `.backup`
/// while the engine runs, never a raw copy). `MEMORY_EVAL_REPLAY` is a text
/// file of user messages, one per line; a blank line starts a new chat.
#[tokio::test]
#[ignore]
async fn memory_eval_store_replay() {
    let Some((embedder, space)) = live_embedder() else { return };
    let (Some(store), Some(replay)) = (env("MEMORY_EVAL_STORE"), env("MEMORY_EVAL_REPLAY")) else {
        eprintln!("memory_eval_store_replay: set MEMORY_EVAL_STORE and MEMORY_EVAL_REPLAY; skipping");
        return;
    };
    std::env::set_var("MEMORABILIA_RECALL_TRACE", "1");
    let _ = tracing_subscriber::fmt()
        .with_env_filter("memorabilia=info")
        .with_target(false)
        .without_time()
        .try_init();

    let dir = tempfile::tempdir().expect("temp dir");
    let copy = dir.path().join("memorabilia.db");
    std::fs::copy(&store, &copy).expect("copy the store");
    let dim = embedder.embed("dimension probe").await.expect("embedder").len();
    let mut config = memorabilia::config::Config {
        embedding_dim: dim,
        embedding_model: space.clone(),
        ..Default::default()
    };
    // `MEMORY_EVAL_CENTERING` / `MEMORY_EVAL_MIN_COSINE`: replay under
    // another scoring set-up than the shipped one.
    if let Some(m) = env("MEMORY_EVAL_CENTERING") {
        config.recall_centering = m;
    }
    if let Some(f) = env("MEMORY_EVAL_MIN_COSINE").and_then(|v| v.parse().ok()) {
        config.recall_min_cosine = f;
    }
    let chat = Arc::new(ScriptedChat { by_source: HashMap::new(), abstracts: HashMap::new(), analogies: Vec::new() });
    let mem_embedder = Arc::new(LiveEmbedder::new(embedder.clone(), space.clone()));
    let path = copy.to_string_lossy().into_owned();
    let engine = memorabilia::engine::Engine::open_at(&path, config, chat, mem_embedder)
        .await
        .expect("open the store copy");

    // `MEMORY_EVAL_MIGRATE=1`: first move the store into the live embedding
    // space, as the overnight pass does, and replay against the result.
    if env("MEMORY_EVAL_MIGRATE").is_some_and(|v| v == "1") {
        let t = std::time::Instant::now();
        let mut moved = 0usize;
        loop {
            match engine.migrate_vectors_batch(200).await {
                Ok(0) => break,
                Ok(n) => moved += n,
                Err(e) => panic!("migration failed: {e}"),
            }
        }
        engine.refresh_live_means().await;
        println!("migrated {moved} rows in {:.1} s", t.elapsed().as_secs_f64());
        engine.log_vector_coverage().await;
        // `MEMORY_EVAL_SAVE`: keep the migrated copy, so later replays can
        // start from it (migration is ~0.2 s per row on a laptop).
        if let Some(out) = env("MEMORY_EVAL_SAVE") {
            let _ = std::fs::remove_file(&out);
            sqlx::query("VACUUM INTO ?")
                .bind(&out)
                .execute(engine.db.pool())
                .await
                .expect("save the migrated copy");
            println!("saved the migrated store to {out}");
        }
    }

    let text = std::fs::read_to_string(&replay).expect("read the replay file");
    let sessions: Vec<Vec<&str>> = text
        .split("\n\n")
        .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>())
        .filter(|s| !s.is_empty())
        .collect();
    let mut times: Vec<u128> = Vec::new();
    for (si, turns) in sessions.iter().enumerate() {
        println!("\n=== chat {} ===", si + 1);
        let mut shown: HashSet<String> = HashSet::new();
        let mut previous: Option<&str> = None;
        for (ti, message) in turns.iter().enumerate() {
            use crate::agent::memorabilia_harvest::topic_query;
            let previous_topic = previous.and_then(topic_query);
            let topic = topic_query(message).or_else(|| previous_topic.clone());
            previous = Some(message);
            let preview: String = message.chars().take(100).collect();
            println!("\n--- turn {}: {preview}", ti + 1);
            let Some(topic) = topic else {
                println!("    (no topic: nothing recalled)");
                continue;
            };
            let t = std::time::Instant::now();
            let recalled = engine.recall_turn_excluding(&topic, previous_topic.as_deref(), &shown).await;
            let elapsed = t.elapsed().as_millis();
            times.push(elapsed);
            match recalled {
                Some(r) => {
                    println!("    injected {} items in {elapsed} ms:", r.item_ids.len());
                    for l in r.text.lines().filter(|l| l.starts_with("- [")) {
                        println!("    {}", l.chars().take(160).collect::<String>());
                    }
                    shown.extend(r.item_ids);
                }
                None => println!("    injected nothing ({elapsed} ms)"),
            }
        }
    }
    times.sort_unstable();
    if let (Some(max), false) = (times.last(), times.is_empty()) {
        println!("\nrecall time over {} turns: median {} ms, max {max} ms", times.len(), times[times.len() / 2]);
    }
}

/// Sanity check for the evals above: does the embedder itself rank the
/// obviously-right belief first by raw cosine? If it does and recall still
/// misses, the loss is in recall's selection, not in the vectors.
#[tokio::test]
#[ignore]
async fn memory_eval_embedding_sanity() {
    let Some((embedder, _)) = live_embedder() else { return };
    let fx: PathwayFixture =
        serde_json::from_str(&fixture("MEMORY_EVAL_PATHWAY", "pathway_cases.json")).expect("fixture");
    let mut vecs = Vec::new();
    for b in &fx.beliefs {
        vecs.push((b.id.clone(), embedder.embed(&b.text).await.expect("embed")));
    }
    let cos = |a: &[f32], b: &[f32]| {
        let d: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
        d / (na * nb)
    };
    let (mut top1, mut top3, mut n) = (0, 0, 0);
    for case in &fx.cases {
        let q = embedder.embed(&case.message).await.expect("embed");
        let mut ranked: Vec<(f32, &str)> = vecs.iter().map(|(id, v)| (cos(&q, v), id.as_str())).collect();
        ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
        let top: Vec<String> = ranked.iter().take(4).map(|(c, id)| format!("{id}:{c:.3}")).collect();
        println!("{:<22} {}", case.id, top.join("  "));
        if let Some(first) = case.expect.first() {
            n += 1;
            if ranked[0].1 == first {
                top1 += 1;
            }
            if ranked.iter().take(3).any(|(_, id)| id == first) {
                top3 += 1;
            }
        }
    }
    println!("first expected belief ranked #1: {top1}/{n}, in top 3: {top3}/{n}");
}

// ------------------------------------------------------- relevance floor --

/// One (question, memory item) pair the floor has to judge.
struct FloorPair {
    raw: f32,
    centered: f32,
    /// Centred on the neutral reference set's mean, not the store's own.
    neutral: f32,
    /// `Some(true)` expected, `Some(false)` forbidden, `None` unlabelled.
    label: Option<bool>,
    /// The question should inject nothing at all (a `negative` case).
    off_topic: bool,
    case: usize,
}

fn dot32(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn cos32(a: &[f32], b: &[f32]) -> f32 {
    let (na, nb) = (dot32(a, a).sqrt(), dot32(b, b).sqrt());
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot32(a, b) / (na * nb)
    }
}

fn mean_vec(vs: &[Vec<f32>]) -> Vec<f32> {
    let mut m = vec![0.0f32; vs[0].len()];
    for v in vs {
        for (s, x) in m.iter_mut().zip(v) {
            *s += x / vs.len() as f32;
        }
    }
    m
}

fn centered(q: &[f32], v: &[f32], mean: &[f32]) -> f32 {
    let qc: Vec<f32> = q.iter().zip(mean).map(|(a, b)| a - b).collect();
    let vc: Vec<f32> = v.iter().zip(mean).map(|(a, b)| a - b).collect();
    cos32(&qc, &vc)
}

/// Sweep candidate floors over both scores and print, per threshold: the
/// share of expected items that pass, the share of forbidden items that leak,
/// and how many off-topic questions inject nothing. Also prints the floor that
/// maximises `expected_pass - 2 * forbidden_leak` (leaks weighted double:
/// "err on the side of too selective", docs/MEMORY_OVERNIGHT.md).
fn sweep(label: &str, pairs: &[FloorPair], n_cases: usize) {
    let lo_hi = |f: fn(&FloorPair) -> f32| {
        let vals: Vec<f32> = pairs.iter().map(f).collect();
        let lo = vals.iter().cloned().fold(f32::INFINITY, f32::min);
        let hi = vals.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        (lo, hi)
    };
    for (score_name, get) in [
        ("raw cosine", (|p: &FloorPair| p.raw) as fn(&FloorPair) -> f32),
        ("centered cosine", |p: &FloorPair| p.centered),
        ("neutral-centred cosine", |p: &FloorPair| p.neutral),
    ] {
        let (lo, hi) = lo_hi(get);
        let exp_total = pairs.iter().filter(|p| p.label == Some(true)).count().max(1);
        let forb_total = pairs.iter().filter(|p| p.label == Some(false)).count().max(1);
        let off_cases: std::collections::BTreeSet<usize> =
            pairs.iter().filter(|p| p.off_topic).map(|p| p.case).collect();
        println!("\n[{label}] {score_name}: range {lo:.3}..{hi:.3}  ({n_cases} cases, {} off-topic)", off_cases.len());
        println!("  floor   expected-pass  forbidden-leak  off-topic-clean  score");
        let mut best = (f32::NEG_INFINITY, 0.0f32);
        let steps = 40;
        for i in 0..=steps {
            let t = lo + (hi - lo) * i as f32 / steps as f32;
            let pass = pairs.iter().filter(|p| p.label == Some(true) && get(p) >= t).count();
            let leak = pairs.iter().filter(|p| p.label == Some(false) && get(p) >= t).count();
            let dirty: std::collections::BTreeSet<usize> =
                pairs.iter().filter(|p| p.off_topic && get(p) >= t).map(|p| p.case).collect();
            let (ep, fl) = (pass as f32 / exp_total as f32, leak as f32 / forb_total as f32);
            let score = ep - 2.0 * fl;
            if score > best.0 {
                best = (score, t);
            }
            if i % 2 == 0 {
                println!(
                    "  {t:>6.3}  {:>5}/{:<5} {:>3.0}%  {:>4}/{:<4} {:>3.0}%  {:>3}/{:<3}         {score:+.2}",
                    pass, exp_total, ep * 100.0, leak, forb_total, fl * 100.0,
                    off_cases.len() - dirty.len(), off_cases.len()
                );
            }
        }
        println!("  best floor ({score_name}): {:.3}  (score {:+.2})", best.1, best.0);
    }
}

#[tokio::test]
#[ignore]
async fn memory_eval_relevance_floor() {
    let Some((embedder, _)) = live_embedder() else { return };
    let mut neutral_vs = Vec::new();
    for s in memorabilia::recall::neutral::neutral_sentences() {
        neutral_vs.push(embedder.embed(s).await.expect("embed"));
    }
    let neutral_mean = mean_vec(&neutral_vs);
    println!("neutral reference: {} statements", neutral_vs.len());

    // Pathway: every non-identity belief against every case. Identity beliefs
    // use their own, gentler floor and are never forbidden.
    let fx: PathwayFixture =
        serde_json::from_str(&fixture("MEMORY_EVAL_PATHWAY", "pathway_cases.json")).expect("fixture");
    let mut beliefs = Vec::new();
    for b in fx.beliefs.iter().filter(|b| b.layer != "identity") {
        beliefs.push((b.id.clone(), embedder.embed(&b.text).await.expect("embed")));
    }
    let mean = mean_vec(&beliefs.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>());
    let mut pairs = Vec::new();
    for (ci, case) in fx.cases.iter().enumerate() {
        let q = embedder.embed(&case.message).await.expect("embed");
        let off_topic = case.expect.is_empty();
        for (id, v) in &beliefs {
            let label = if case.expect.contains(id) {
                Some(true)
            } else if case.forbid.contains(id) {
                Some(false)
            } else {
                None
            };
            pairs.push(FloorPair {
                raw: cos32(&q, v),
                centered: centered(&q, v, &mean),
                neutral: centered(&q, v, &neutral_mean),
                label,
                off_topic,
                case: ci,
            });
        }
    }
    sweep("pathway", &pairs, fx.cases.len());

    for (fx_label, mx) in memorabilia_fixtures() {
        // Chunk level: each document is one chunk; a document is expected
        // when it holds an expected claim (indirect targets are not a floor's
        // job), forbidden when it holds a forbidden one.
        let mut docs = Vec::new();
        for d in &mx.documents {
            docs.push((d, embedder.embed(&d.text).await.expect("embed")));
        }
        let mean = mean_vec(&docs.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>());
        let holds = |d: &MemDocument, needles: &[String]| needles.iter().any(|n| d.claims.iter().any(|c| c.contains(n.as_str())));
        // Claim level: each claim on its own, centred on the claim pool's
        // mean as the claim channel is.
        let mut claims = Vec::new();
        for c in mx.documents.iter().flat_map(|d| &d.claims) {
            claims.push((c.as_str(), embedder.embed(c).await.expect("embed")));
        }
        let claim_mean = mean_vec(&claims.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>());
        let mut doc_pairs = Vec::new();
        let mut claim_pairs = Vec::new();
        for (ci, case) in mx.cases.iter().enumerate() {
            let q = embedder.embed(&case.message).await.expect("embed");
            let off_topic = case.kind == "negative";
            for (d, v) in &docs {
                let label = if holds(d, &case.expect) {
                    Some(true)
                } else if holds(d, &case.forbid) {
                    Some(false)
                } else {
                    None
                };
                doc_pairs.push(FloorPair {
                    raw: cos32(&q, v),
                    centered: centered(&q, v, &mean),
                    neutral: centered(&q, v, &neutral_mean),
                    label,
                    off_topic,
                    case: ci,
                });
            }
            for (c, v) in &claims {
                let label = if case.expect.iter().any(|n| c.contains(n.as_str())) {
                    Some(true)
                } else if case.forbid.iter().any(|n| c.contains(n.as_str())) {
                    Some(false)
                } else {
                    None
                };
                claim_pairs.push(FloorPair {
                    raw: cos32(&q, v),
                    centered: centered(&q, v, &claim_mean),
                    neutral: centered(&q, v, &neutral_mean),
                    label,
                    off_topic,
                    case: ci,
                });
            }
        }
        sweep(&format!("memorabilia/{fx_label} chunks"), &doc_pairs, mx.cases.len());
        sweep(&format!("memorabilia/{fx_label} claims"), &claim_pairs, mx.cases.len());
    }
}
} // mod litert_recall

// -------------------------------------------------- end-to-end A/B eval --

#[derive(Debug, Clone, Deserialize)]
struct BehavioralAbCase {
    id: String,
    category: String,
    prompt: String,
    memory_block: String,
    required_signals: Vec<Vec<String>>,
    #[serde(default)]
    forbidden_signals: Vec<String>,
    #[serde(default = "default_weight")]
    weight: f64,
}

fn default_weight() -> f64 {
    1.0
}

#[derive(Debug, Clone)]
struct CaseRubricResult {
    id: String,
    category: String,
    required_hits: usize,
    required_total: usize,
    forbidden_hits: usize,
    score: f64,
    weight: f64,
}

fn score_ab_response(case: &BehavioralAbCase, response: &str) -> CaseRubricResult {
    let lower = response.to_lowercase();
    let required_total = case.required_signals.len();
    let required_hits = case
        .required_signals
        .iter()
        .filter(|group| {
            group
                .iter()
                .any(|kw| lower.contains(&kw.to_lowercase()))
        })
        .count();
    let forbidden_hits = case
        .forbidden_signals
        .iter()
        .filter(|kw| lower.contains(&kw.to_lowercase()))
        .count();

    let raw_ratio = if required_total == 0 {
        1.0
    } else {
        required_hits as f64 / required_total as f64
    };
    let penalty = (forbidden_hits as f64) * 0.5;
    let score = (raw_ratio - penalty).clamp(0.0, 1.0);
    CaseRubricResult {
        id: case.id.clone(),
        category: case.category.clone(),
        required_hits,
        required_total,
        forbidden_hits,
        score,
        weight: case.weight,
    }
}

fn summarize_ab_report(baseline: &[CaseRubricResult], treatment: &[CaseRubricResult]) -> String {
    use std::collections::BTreeMap;
    #[derive(Default)]
    struct CatAgg {
        w_sum: f64,
        a_sum: f64,
        b_sum: f64,
        n: usize,
    }
    let mut by_cat: BTreeMap<String, CatAgg> = BTreeMap::new();
    let mut total = CatAgg::default();
    let mut lines = vec![
        "| Category | Case | A (No Memory) | B (With Memory) | Delta |".to_string(),
        "|---|---|---|---|---|".to_string(),
    ];
    for (a, b) in baseline.iter().zip(treatment.iter()) {
        lines.push(format!(
            "| {} | {} | {:.2} ({}/{}, -{}) | {:.2} ({}/{}, -{}) | {:+.2} |",
            a.category,
            a.id,
            a.score,
            a.required_hits,
            a.required_total,
            a.forbidden_hits,
            b.score,
            b.required_hits,
            b.required_total,
            b.forbidden_hits,
            b.score - a.score
        ));
        let entry = by_cat.entry(a.category.clone()).or_default();
        entry.w_sum += a.weight;
        entry.a_sum += a.score * a.weight;
        entry.b_sum += b.score * b.weight;
        entry.n += 1;

        total.w_sum += a.weight;
        total.a_sum += a.score * a.weight;
        total.b_sum += b.score * b.weight;
        total.n += 1;
    }
    lines.push(String::new());
    lines.push("| Category | N | Mean A | Mean B | Mean Delta |".to_string());
    lines.push("|---|---|---|---|---|".to_string());
    for (cat, agg) in &by_cat {
        let ma = if agg.w_sum > 0.0 { agg.a_sum / agg.w_sum } else { 0.0 };
        let mb = if agg.w_sum > 0.0 { agg.b_sum / agg.w_sum } else { 0.0 };
        lines.push(format!("| {cat} | {} | {ma:.3} | {mb:.3} | {:+.3} |", agg.n, mb - ma));
    }
    let ma = if total.w_sum > 0.0 { total.a_sum / total.w_sum } else { 0.0 };
    let mb = if total.w_sum > 0.0 { total.b_sum / total.w_sum } else { 0.0 };
    lines.push(format!("| **OVERALL** | **{}** | **{ma:.3}** | **{mb:.3}** | **{:.3}** |", total.n, mb - ma));
    lines.join("\n")
}

#[test]
fn behavioral_ab_fixture_and_scorer_sanity() {
    let raw = fixture("MEMORY_EVAL_BEHAVIORAL_AB", "behavioral_ab_cases.json");
    let cases: Vec<BehavioralAbCase> = serde_json::from_str(&raw).expect("valid A/B cases JSON");
    assert_eq!(cases.len(), 16, "expected 16 A/B evaluation cases across 4 categories");

    let mut categories: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for c in &cases {
        assert!(!c.required_signals.is_empty(), "case {} needs required_signals", c.id);
        categories.insert(c.category.as_str());
    }
    assert_eq!(categories.len(), 4);

    // Check scoring separates a memory-aligned response from a generic baseline.
    let arxiv = cases.iter().find(|c| c.id == "pw_arxiv_sources").expect("arxiv case");
    let base_res = score_ab_response(arxiv, "Check academic library portals and textbooks.");
    let mem_res = score_ab_response(
        arxiv,
        "Look on arXiv for the latest empirical preprints and ablation benchmarks.",
    );
    assert!(
        mem_res.score > base_res.score,
        "aligned score ({:.2}) must exceed baseline ({:.2})",
        mem_res.score,
        base_res.score
    );
    let report = summarize_ab_report(&[base_res], &[mem_res]);
    assert!(report.contains("OVERALL"));
}

#[tokio::test]
#[ignore]
async fn memory_eval_behavioral_ab() {
    let Some(base_url) = env("EVAL_BASE_URL") else {
        eprintln!("memory_eval_behavioral_ab: set EVAL_BASE_URL, EVAL_MODEL (and optional EVAL_API_KEY); skipping");
        return;
    };
    let model = env("EVAL_MODEL").expect("EVAL_MODEL required when EVAL_BASE_URL is set");
    let api_key = env("EVAL_API_KEY").unwrap_or_default();
    let cases: Vec<BehavioralAbCase> = serde_json::from_str(&fixture(
        "MEMORY_EVAL_BEHAVIORAL_AB",
        "behavioral_ab_cases.json",
    ))
    .expect("valid A/B cases JSON");

    let client = reqwest::Client::new();
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let ask = |messages: Vec<serde_json::Value>| {
        let client = &client;
        let url = &url;
        let model = &model;
        let api_key = &api_key;
        async move {
            let mut req = client.post(url).json(&serde_json::json!({
                "model": model,
                "messages": messages,
                "temperature": 0.2,
            }));
            if !api_key.is_empty() {
                req = req.bearer_auth(api_key);
            }
            let resp = req
                .send()
                .await
                .expect("HTTP request to EVAL_BASE_URL")
                .error_for_status()
                .expect("non-success status from EVAL_BASE_URL");
            let v: serde_json::Value = resp.json().await.expect("JSON completion response");
            v["choices"][0]["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string()
        }
    };

    let mut base_results = Vec::with_capacity(cases.len());
    let mut mem_results = Vec::with_capacity(cases.len());
    for c in &cases {
        let a = ask(vec![serde_json::json!({"role": "user", "content": c.prompt})]).await;
        let b = ask(vec![serde_json::json!({
            "role": "user",
            "content": format!("{}\n\n{}", c.memory_block, c.prompt)
        })])
        .await;
        base_results.push(score_ab_response(c, &a));
        mem_results.push(score_ab_response(c, &b));
    }
    println!("\n{}", summarize_ab_report(&base_results, &mem_results));
}

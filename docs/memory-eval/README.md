# Memory evals and baselines

Phase 0 of the memory revision plan: measure before changing. Three
measurements, each repeatable after every later phase.

## 1. Recall evals (both engines)

Labelled cases, as data:

- `pathway_cases.json`: one fictional user's beliefs. Each case is a message
  with the beliefs that should inject (`expect`), must not inject (`forbid`),
  and the recall sections that should appear (`expect_sections`).
- `memorabilia_cases.json`: documents with scripted claims, so the eval
  measures recall rather than the extraction model. Each case has a `kind`:
  `direct`, `indirect`, `superseded` or `negative`.

Both run against the real EmbeddingGemma model; relevance thresholds mean
nothing in the hash space the crates' unit tests use. From `BigTinyV2/daemon`:

```bash
KITTY_EMBED_MODEL="$LOCALAPPDATA/Kitty/models/embeddinggemma-2-text-270m.litertlm" \
KITTY_LITERT_LM_EMBED_LIB="<repo>/src-tauri/resources/litert-lm-embed.dll" \
  cargo test --release --features litert-embed --lib -- --ignored memory_eval --nocapture --test-threads=1
```

For the old EmbeddingGemma 1 `.tflite`, build with `--features litert-tflite`
and pass `KITTY_LITERT_LIB` (`libLiteRt.dll`)
and `KITTY_EMBED_TOKENIZER` (`tokenizer.json`) instead of
`KITTY_LITERT_LM_EMBED_LIB`.

`--release` matters: the tokenizer is very slow in a debug build. Each run
prints a per-case table and summary rates. It fails only on setup errors,
unless `MEMORY_EVAL_STRICT=1` is set, in which case any miss fails it.

With EmbeddingGemma 2 after Phases 2-4 (November 2026):

- Pathway: 27/30 expected beliefs injected, 2/112 forbidden leaked, every
  expected section present.
- Memorabilia: direct 8/8, indirect 1/1 (all 3 analogy targets reached),
  superseded 1/1, nothing leaked.

### Specialist fixture

`memorabilia_specialist_cases.json` is a domain-concentrated store (an
AI-and-education researcher, about 15% local-model hardware and 15%
unrelated topics), so the user's own mean is the core domain. Cases add a
`near_miss` kind (a core-domain question phrased with technical or
commercial words) and `max_items` (`0`: nothing may inject).
`memory_eval_memorabilia` runs it after the balanced fixture, and prints each
fixture's claim concentration (mean pairwise cosine, length of the mean unit
vector) for comparison with a real store.

Baseline with EmbeddingGemma 2 and production defaults (2026-12-09):

- Balanced: direct 8/8, superseded 1/1, nothing leaked, negatives clean;
  indirect now reaches 2 of 3 analogy targets (`comfort_indirect` misses
  one). Concentration 0.634 / 0.812.
- Specialist: direct 11/12, near-miss 2/6 expected, nothing leaked, all 4
  negatives clean. Concentration 0.699 / 0.838 (a real hardware-heavy
  store measured 0.720 / 0.847). Three near-miss questions and one direct
  one inject nothing at all: the failure is silence, not leakage.
- Floor sweep, claim level: raw cosine separates both fixtures at about
  0.70-0.72 (balanced 100% expected, 2% leaked; specialist 100%, 0.3%).
  Centred on the store's own mean, the specialist fixture does worse (best
  100% / 6%, and no off-topic question stays clean at any floor that keeps
  the expected claims).

Each fixture also runs **warm** (one store whose self-tuning floor has been
given history and folded, as a store in use has) and, when it has
`sessions`, replays multi-turn chats the way the agent loop recalls: the
message's topic, steered by the previous message's, leaving out items already
shown in the chat. Each injected item is classed as relevant to the turn,
other core-domain, adjacent or unrelated (documents carry a `group`, and
`claim_groups` for one that mixes them). On 2026-12-09 warm results matched
cold exactly, and the two specialist sessions injected 7 items, all
relevant. The synthetic store does not reproduce the near-misses a real
specialist store shows; see `MEMORABILIA_RELEVANCE_PLAN.md`, F5.

These cases use direct ingest; overnight intake's larger chunks are not yet
covered (`MEMORABILIA_RELEVANCE_PLAN.md`, Phase 0).

`[Worth challenging]` is expected only where a `stance` belief is expected,
because it never challenges context or preferences.

### Relevance floor sweep

`memory_eval_relevance_floor` (same command, filter `memory_eval_relevance_floor`)
scores every (question, memory item) pair in both fixtures by raw and by
mean-centred cosine. For each candidate floor it reports:

- the share of expected items that pass;
- the share of forbidden items that leak through;
- how many off-topic questions inject nothing.

It also prints the floor that maximises `expected − 2 × leaked`, weighting
leaks double because the plan is to err towards too selective. Run it after
changing the embedding model, since floors are properties of one embedding
space.

On EmbeddingGemma 2 (2026-11-09):

| | old floor 0.0 | chosen floor | at the chosen floor |
|---|---|---|---|
| Pathway (`recall.min_cosine`) | 97% expected, 38% leaked, 0/3 off-topic clean | **0.10** | about 93% expected, 3% leaked; 0.117 gives 90% expected, 0% leaked, 3/3 clean |
| Memorabilia (`recall_min_cosine`) | 100% expected, 26% leaked, 0/2 clean | **0.12** | 100% expected, 2% leaked, 2/2 clean, anywhere on the 0.106–0.36 plateau |

Mean-centred cosine separates as well as raw cosine or better on both, so the
floors stay centred. Pathway's identity floor (`min_cosine_identity`, 0.05) is
not measured: the fixture has no identity cases yet.

## 2. Overnight cluster sizes (Memorabilia)

Every overnight pass now reports `clusters_seen` and `largest_cluster`, and
logs a size histogram:

```
overnight_pass: recurrence clusters (size -> count) candidates=… clusters=… largest=… histogram={…}
```

It appears in `%APPDATA%\BigTinyV2\daemon.log` after a pass (*Process now* in
Settings → Memorabilia → Overnight learning runs one). A `largest` that is a
large share of `candidates` means the raw-cosine 0.80 threshold is chaining
unrelated topics together. That would decide the clustering fix, plan step 1.6.

## 3. Prompt-cache hit rate

Each session's last 100 model calls are kept in `sessions.metadata.usage`.
To read the per-chat hit rate (copy the database first; the engine holds it
open):

```sql
SELECT s.id,
       COUNT(*)                                                         AS calls,
       SUM(json_extract(u.value, '$.prompt_tokens'))                    AS prompt,
       SUM(json_extract(u.value, '$.cache_read_tokens'))                AS cached,
       ROUND(1.0 * SUM(json_extract(u.value, '$.cache_read_tokens'))
                 / SUM(json_extract(u.value, '$.prompt_tokens')), 3)    AS hit_rate
FROM sessions s, json_each(s.metadata, '$.usage') u
WHERE json_extract(u.value, '$.cache_read_tokens') IS NOT NULL
GROUP BY s.id
HAVING calls >= 6
ORDER BY s.updated_at DESC
LIMIT 20;
```

Rows without `cache_read_tokens` are excluded because the provider didn't
report them, which is not the same as a miss. Record the numbers for a few
multi-turn, tool-using chats before Phase 2. Phase 2 (saving the memory block
into history) should raise them.

## 4. Behavioral A/B eval (`behavioral_ab_cases.json`)

Measures whether injected memory blocks actually change live LLM outputs across
4 categories (16 cases total):

- `memorabilia_grounding` (4 cases): factual recall fidelity & citation.
- `pathway_epistemic` (4 cases): source & collaboration style alignment (e.g.
  ArXiv preprints over delayed journals, pedagogical AI framing).
- `antisycophancy` (4 cases): pushing back via `[Worth challenging]` and
  `[In tension]` instead of nodding along.
- `creative_framing` (4 cases): breaking conversational ruts with `[Fresh angle]`.

Run offline rubric validation anytime:

```bash
cargo test --lib plugins::memory_eval::behavioral_ab_fixture_and_scorer_sanity
```

Run live A (no memory block) vs. B (with `memory_block`) comparison against any
OpenAI-compatible endpoint from `BigTinyV2/daemon`:

```bash
EVAL_BASE_URL="https://api.openai.com/v1" \
EVAL_API_KEY="sk-..." \
EVAL_MODEL="gpt-4o-mini" \
  cargo test --lib -- --ignored memory_eval_behavioral_ab --nocapture
```

### Replaying a real store

`memory_eval_store_replay` replays real messages against a copy of a
`memorabilia.db`, the way the agent loop recalls, with the recall trace on.

- `MEMORY_EVAL_STORE`: the store, taken with sqlite3 `.backup` while the
  engine runs (never a raw copy of a live file). It is copied first.
- `MEMORY_EVAL_REPLAY`: a text file of user messages, one per line; a blank
  line starts a new chat.
- `MEMORY_EVAL_MIGRATE=1`: first move the copy into the live embedding space,
  as the overnight pass does (about 0.2 s per row on a laptop).
- `MEMORY_EVAL_SAVE=<path>`: keep the migrated copy for later replays.

Each turn prints the stage timings, both floors, the top candidates with the
channel that admitted each, and the injected lines. The same trace is
available in a running engine with `MEMORABILIA_RECALL_TRACE=1`.

`MEMORY_EVAL_CENTERING` (`user` | `neutral` | `none`) and
`MEMORY_EVAL_MIN_COSINE` replay under another scoring set-up. For the
fixtures, `MEMORY_EVAL_CENTERINGS="user;neutral:0.20"` runs
`memory_eval_memorabilia` once per set-up (`method[:recall_min_cosine]`,
`;`-separated).

### Checking a store's health

At open the engine logs one line with the share of chunks and claims that
have a vector in the live embedding space, and warns below 90%. A store
whose space changed (EmbeddingGemma 1 → 2) is moved over in the overnight
window, 50 rows per batch while the window lasts; the nightly report counts
them as `vectors_migrated`. Until then, recall reaches only the share in the
live space.

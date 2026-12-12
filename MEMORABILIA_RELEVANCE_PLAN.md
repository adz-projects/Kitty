# Memorabilia Relevance Improvement Plan

## Problem Statement

Memorabilia has to serve two kinds of user with one set of global thresholds:

- **Specialists**, whose store is concentrated in one domain (e.g. an AI-and-education researcher).
- **Generalists**, whose store is spread across many unrelated topics.

The reported symptom is from a specialist store (not on the development machine): working on an article about *"the AI industry and education"* injected unrelated memories about *"model weights and whether particular models fit in VRAM."*

Suspected causes, from reading the code:

1. **Centering on the user's own store.** `ranked_items_from` centers chunk scores on `corpus_mean` and claim scores on `claim_mean` (`plugins/memorabilia_rust/src/recall/mod.rs`), both means of the user's own pool. In a concentrated store the mean **is** the core domain, so a core-domain query becomes a tiny residual whose direction is noise.
2. **Coarse chunks lend their score to unrelated claims.** In `fuse_seed_channels`, every proposition linked to a matched chunk inherits that chunk's score (`max(chunk_rel, claim_rel − CLAIM_RELEVANCE_OFFSET)`), and overnight chunks are ≥ 600 words and ignore headings (`group_chunks`, `learn/paragraphs.rs`).
3. **One-off lookups stored as durable facts** (sizing/compatibility checks classified `static`).

Investigated and ruled out as meaningful causes: lexical rare-term rescue (`identifier_terms` flags `AI`, but rescue needs ≤ 3 claims holding the term, enters at the floor, and only shows within `ITEM_WINDOW` of the best), and the lack of a decider judge (the engine's recall-relevance use was measured and did not earn its cost; CLAUDE.md, "Decision model").

---

## Findings (2026-12-09)

### F1. A synthetic specialist fixture now exists, with realistic concentration

`docs/memory-eval/memorabilia_specialist_cases.json`: 24 fictional documents, 79 claims. About 70% AI and education, 15% local-model hardware (VRAM, quantization, tokens/sec), 15% unrelated. One document (`marlow_local`) puts an education claim and hardware claims in one chunk. 21 cases: 5 near-miss, 12 direct, 2 uncovered in-domain negatives (`max_items: 0`), 2 off-topic. Its shapes follow the development machine's real store (claims ~16 words median, about half attributed, ~150-word chunks holding several claims).

Concentration of claim vectors (EmbeddingGemma 2; mean pairwise cosine / length of the mean unit vector):

| Store | Pairwise cosine | \|mean\| |
|---|---|---|
| Balanced fixture | 0.634 | 0.812 |
| Specialist fixture | 0.699 | 0.838 |
| Real store on this machine (local LLMs/hardware-heavy, 1,766 claim vectors) | 0.720 | 0.847 |

The synthetic store sits between the balanced fixture and a real concentrated store, so it is a fair stand-in, if slightly less concentrated than reality.

### F2. On the specialist store the failure is silence, not leakage

End-to-end recall with production defaults:

| Fixture | Kind | Expected | Leaked | Clean | Items/turn |
|---|---|---|---|---|---|
| Balanced | direct | 8/8 | 0/20 | 7/7 | 2.4 |
| Balanced | indirect | 1/1 (targets 2/3) | 0/5 | 1/2 | 2.0 |
| Balanced | negative | – | 0/14 | 2/2 | 0.0 |
| Balanced | superseded | 1/1 | 0/1 | 1/1 | 1.0 |
| Specialist | direct | 11/12 | 0/34 | 11/12 | 3.0 |
| Specialist | **near_miss** | **2/6** | 0/22 | **2/5** | 2.0 |
| Specialist | negative | – | 0/14 | 4/4 | 0.0 |

- Three of five near-miss questions, including the headline *"I'm writing an article about the AI industry and education"*, injected **nothing**; so did one direct question (*"Will AI widen the gap between rich and poor schools?"*). No hardware claim leaked anywhere, including from the mixed `marlow_local` chunk.
- This fits cause 1: core-domain queries sit close to the store's mean, their centered scores stay under the inject bar (`recall_inject_min` 0.24; the claim channel's cold floor is 0.20), and recall goes quiet.
- **The VRAM leak was not reproduced.** The fixture uses direct ingest (~1,024-character windows), not overnight intake's ≥ 600-word chunks, and has no rare-term overlap. The leak likely needs overnight-sized chunks (cause 2) or something else in the affected store. Phase 0 must add the overnight path before Phase 3 is judged.
- Unrelated regression: the balanced fixture's `comfort_indirect` now reaches 2 of 3 analogy targets; the README's November baseline recorded all 3.

### F3. The floor sweep: user-mean centering costs specialists; raw cosine separates both stores

Best single floor per score, claim level (`expected − 2 × leaked`):

| Fixture | Raw cosine | Centered (user mean) |
|---|---|---|
| Balanced | 100% expected, 2% leaked, 2/2 off-topic clean, plateau 0.68–0.75 | 100%, 2%, 2/2, plateau 0.13–0.28 |
| Specialist | 100%, 0.3%, 2/4 clean, at 0.703–0.721 | 100%, 6%, 0/4 clean at best (0.03); 90%, 3%, 0/4 at the production 0.12 |

- On the balanced store the two scores are equally good, which is why centering was adopted.
- On the specialist store, centering on the user's mean is clearly worse. It also makes off-topic questions score above the floor: with an AI-heavy mean removed, "not AI" becomes a direction, so *"What is the capital of Australia?"* aligns with the sourdough and gardening claims. End-to-end recall hid this only because of the higher inject bar and gap cut.
- **A raw floor around 0.70–0.72 works for both fixtures.** EmbeddingGemma 2's raw cosine is less compressed than EmbeddingGemma 1's, for which centering was introduced. Caveat: small fixtures, and raw floors are properties of one model.
- What neither score fixes: the two **uncovered in-domain** questions (dyslexia, lecture licensing) still clear the best raw floor (2/4 clean). Those are the true near-misses that only a reader of both texts (Phase 5) or a stricter inject bar can reject.

### F4. On the real store, most memory can't be reached by vector search, and recall is timing out

From a read-only snapshot of this machine's `memorabilia.db`:

- **Embedding-space mismatch.** All 1,228 active chunks are still in the EmbeddingGemma 1 space (`litert:embeddinggemma-300M_seq256_mixed-precision`); recall now embeds with EmbeddingGemma 2. Vector search filters by space, so the chunk channel finds nothing. Only 1,766 of 9,231 active claims (19%) have an EmbeddingGemma 2 claim vector. `reembed_stale` (`maintenance.rs`) re-embeds only lexical-hash fallback rows and missing vectors, so **nothing migrates a store when the embedding model changes**. Both vectors are 768-wide, so the width-mismatch rebuild never triggers either.
- **Timeouts.** In the engine log for 2026-12-06, 4 of 17 chat turns logged `memory recall ran out of time; this turn has no memorabilia memory` at ~1,510 ms (the 1.5 s turn-start budget). Pathway never timed out.
- For any user who upgraded from EmbeddingGemma 1, generalist or specialist, these two problems outweigh relevance tuning: memory that can't be reached and recall that doesn't return inject nothing.

### F5. The synthetic store does not reproduce the near-misses seen on the real one

On the other machine, the real specialist store **does** inject memories on these turns, and a large share are near-misses. That contradicts F2, so the eval gained two production behaviors it lacked, and both were measured (2026-12-09):

- **Warm floor:** the store's self-tuning floor given history (every case and session message recalled once, then folded as the nightly pass does). The EWMA rose to 0.32 (chunks) and 0.38 (claims). The floor can only rise from there (it is `max(hard, ewma − slack)`, capped at hard + 0.10 = 0.22), so warm results were identical to cold. **Ruled out** as a cause of near-misses.
- **Multi-turn sessions replayed like the agent loop** (`memorabilia_recall` in `agent/loop_.rs`): the message's topic (`topic_query`), steered by the previous message's topic, with items already shown in the chat left out. Two writing sessions (a 6-turn article on the AI industry and education, a 3-turn column on assessment) injected 7 items in total, **all 7 relevant to their turn**; most turns injected nothing.

So on 79 clean, well-separated claims, recall is precise and quiet. Whatever produces near-misses on the real store is something this fixture lacks. Remaining candidates, none yet tested:

1. **Scale and overlap.** The real store has thousands of claims, many near-duplicates or fragments of each sub-topic. More candidates near the bar means more items inside `ITEM_WINDOW` (0.08) of the best, and the best is higher by chance alone.
2. **Embedding model and calibration.** The floors (0.12 floor, 0.24 inject bar) were tuned on EmbeddingGemma 2. If the other machine still runs EmbeddingGemma 1, or has a mixed store like this machine's (F4), the same numbers mean something different. Settings are global; floors are properties of one model.
3. **Overnight-sized chunks** lending their score to unrelated claims (cause 2), not exercised by direct ingest.
4. **Long pasted drafts as the query.** `topic_query` keeps everything but request words, so a pasted article becomes the query. The session replay used a ~130-word draft; real drafts can be thousands of words.

The most direct next step is a **read-only replay on a copy of the affected store**: the store-health check (embedding spaces, vector coverage, concentration), then real session messages replayed with every injected item printed with its score, so each near-miss can be traced to its cause. No amount of synthetic tuning substitutes for that.

---

### F6. Replaying real messages on this machine's store: near-misses come from the reachable 19%

`memory_eval_store_replay` (Phase 0) replayed 9 messages in three chats against a copy of this machine's store with the recall trace on (2026-12-09, before any migration):

- **The store-health line confirms F4:** chunks 0 / 1,228 in the live space, claims 1,766 / 9,231.
- **Every candidate on every turn came from the claim channel**; the chunk channel never seeded, and spreading added nothing. The relevant claims for the writing turns (74 active claims mention *overreliance* and 74 *cognitive forcing*, 47 *explainable AI*) have **no vector at all**, so vector search cannot see them.
- **What it did see was the reachable 19%: mostly recent material on local LLMs and on handwritten marginalia.** For *"why people over-rely on AI advice"*, the top candidates were marginalia-annotation claims (relevance 0.20–0.25); for *"what would a skeptic say about explainable AI"*, claims about model "thinking" settings (0.26–0.33). They stayed under the inject bar here only because this store's floors are cold; with a warm floor, or on the other machine's store, the same ranking yields near-misses. That matches the user's report better than any synthetic cause in F5: **near-misses are what's left when the relevant claims are unreachable.**
- **Hardware turns were accurate:** the claims that are reachable on that topic (llama-server flags, KV cache) were found and injected (relevance 0.34–0.47).
- **Latency:** median 593 ms, max 1,223 ms per recall, with query embedding ~160 ms. Almost all the rest is the FTS stage (325–1,007 ms) on turns whose message holds an identifier-like term (*AI*, *27B*, *GB*, *GPU*, *KV*). The same SQL runs in 1–10 ms in Python on the same file, so the cost is in how the engine runs it, not the index; the trace now splits BM25 search from the rare-term check to pin it down (Phase 1b).

So the first fix is reachability (Phase 1a), then latency (1b); relevance tuning (Phase 2) should be judged on a migrated store, not this one.

### F7. After migration, the writing turns get on-topic memory; the near-misses that remain are chunk-lent

The same replay on a migrated copy (8,693 rows re-embedded in 30 minutes, then 100% of chunks and claims in the live space; 2026-12-09):

- **The silence is gone.** *Over-reliance on AI advice*: 7 items, all on overreliance and cognitive engagement. *Tighten the section on cognitive forcing functions*: 6 items, all on cognitive forcing functions. *A skeptic on explainable AI*: 8 items comparing forcing functions with explainable-AI approaches, plus "Explainable AI is Dead, Long Live Explainable AI". *Suggest a title* (topic carried from the turn before): 8 items on why explanations fail to reduce overreliance. Hardware turns: KV cache, llama-server flags, FlashAttention quant pairs, all on topic.
- **The near-misses left are chunk-lent.** *A memo on how AI companies talk about regulation and the public interest*: 5 of 6 items were California State Bar rule proposals (Lawyer Referral Services, a Civility Oath, ADR certification), all at the same relevance (0.279) with `claim=-` in the trace: reached through one chunk about regulation, scored by that chunk, with no claim score of their own. *Will a 27B model fit on my 24 GB GPU*: several claims from one long article at 0.465, the same pattern, though there the article was on topic. This is cause 2 (Phase 3a), now reproduced on a real store.
- **Latency got worse once the store was reachable:** median 1,441 ms, max 1,658 ms, over the 1.5 s budget on most turns. Stages: query embed ~160 ms, `mean+floor` ~265 ms, chunk seeding 450–620 ms, claim seeding ~250 ms, item assembly 230–380 ms; FTS now 1–5 ms. A direct timing of the queries on the store copy (`tests/latency.rs`) found the vec0 join costs a vector-blob read per row: counting active chunks through `chunks_vec` takes ~80 ms against ~4 ms from `chunks` alone, and each chunk search ~90 ms.

### F8. With the lending cap and planner statistics, recall is relevant and well inside its budget

Replays of the migrated copy (2026-12-12):

- **Chunk-lending cap (Phase 3a):** the State Bar rule proposals are gone from the regulation-memo turn (it now injects one analogy item, or nothing), and the 27B turn injects only the claim that matches it rather than a run of claims lent by one long article. Writing turns are unchanged: still all on topic.
- **Latency, three steps:** median 1,441 ms → 831 ms (cheaper chunk count, claim-vector index, item assembly checking analogies first) → **470 ms, max 692 ms** (planner statistics, and building only candidates the inject window can keep).
  - **Planner statistics** were the larger cause. The store had never been analysed, so SQLite took `status = 'active'` for a selective filter and planned recall's joins through `idx_props_status` / `idx_chunks_status`. The per-chunk claim lookup fell from 9.6 to 0.6 ms with statistics, and the per-item support lookup from 5.7 to 0.4 ms. The store now runs `PRAGMA optimize=0x10002` at open and `PRAGMA optimize` in maintenance.
  - Stages now: query embed ~160 ms, chunk seeding ~90 ms, claim seeding 160–375 ms (a full pass over 9,000 claim vectors; the next target if needed), item assembly 0–6 ms.
- **Centering sweep (Phase 2, claim level, best `expected − 2 × leaked`):** balanced 0.97 for all three methods; specialist 0.91 user-mean (at a floor that would ruin the balanced store), **0.99 neutral reference**, 0.99 raw. One floor works for both stores with neutral (claims ~0.31, chunks ~0.40) and with raw (~0.72 / ~0.75); none does with the user's own mean. Neutral is preferred: its scale is close to the current one, so `recall_inject_min`, `ITEM_WINDOW`, `recall_gap_min` and `CLAIM_RELEVANCE_OFFSET` keep their meaning and only floors move.

### F9. End to end, neutral centering answers questions the store cannot: user-mean stays the default

`MEMORY_EVAL_CENTERINGS="user;neutral:0.12;neutral:0.20;neutral:0.28"` on both fixtures, and the migrated real store replayed under neutral (2026-12-12):

- **Fixtures, neutral:** more found (specialist direct 12/12 against 11/12, near-miss 3/6 against 2/6; balanced direct 8/8 against 7/8), but **2 of 4 specialist negatives now inject**: the two *uncovered* in-domain questions (AI and dyslexia support; licensing lecture recordings to AI companies) get 5–6 neighbouring claims from the same field each. Session turns: 26 items, 81% relevant, 19% other core-domain claims (user-mean: 7 items, all relevant). The floor (0.12–0.28) changed nothing: `recall_inject_min` and the window decide.
- **Real store, neutral:** writing turns equally good or slightly fuller, but the regulation-memo turn now injects general overreliance and incentive claims plus two weak analogies. Those are exactly the same-field near-misses this plan exists to stop; user-mean centering keeps them out. Chunk seeding also took ~1.2 s per turn under neutral (90 ms under user-mean), cause not yet found; and the first turn computed the neutral mean inline (96 embeddings, ~30 s; the engine warms it at start-up when neutral is configured).
- **Decision:** the sweep's advantage for neutral (F8) does not survive end to end. `recall_centering` stays `"user"`; `"neutral"` and `"none"` remain available for experiments (the replay takes `MEMORY_EVAL_CENTERING` / `MEMORY_EVAL_MIN_COSINE`). User-mean centering's cost to specialists in F2 was measured on a store whose relevant claims were unreachable or chunk-lent; after migration and the lending cap, the real store's writing turns are served well under it (F7, F8).

## Goals & Non-Goals

### Goals
- Memory is reachable: every active chunk and claim has a vector in the live embedding space, and recall finishes within budget.
- Specialist stores: core-domain queries surface core-domain claims; same-domain near-misses are rejected.
- Generalist stores: **no regression** on the balanced fixture.
- **One global configuration** passes all fixtures. Anything that adapts must adapt automatically from the store.
- Preserve existing contracts: soft-fail to `None` (zero prompt delta), deterministic recall for prompt-prefix caching, the 1,500 ms turn-start budget (`AP_RECALL_EMBED_BUDGET_MS`).

### Non-Goals
- Changing Adaptive Pathway's belief recall or pre-flight compacted-history recall.
- Making any network call (cloud LLM or the Tailscale-hosted decider) a requirement for good recall.

---

## Phased Implementation Plan

Order: make memory reachable and fast, finish the measurements, then fix scoring (the evidence now points at centering first), then the chunk and intake fixes, with the decider last and conditional.

### Phase 0: Measurement (partly done)

**Done (2026-12-09):**
- Specialist fixture (F1) and runner changes in `BigTinyV2/daemon/src/plugins/memory_eval.rs`: both fixtures run side by side (`MEMORY_EVAL_MEMORABILIA_SPECIALIST` overrides the new one), embeddings are cached across cases, `max_items` per case, injected lines printed for failing cases, items per turn and claim concentration reported, and the floor sweep runs at claim level as well as chunk level.
- Baseline recorded (F2, F3, and `docs/memory-eval/README.md`).

Also done: a warm-floor mode and multi-turn session replay (F5), with each injected item classed as relevant, other core, adjacent or unrelated.

Also done, for the field test (F6):
- **Recall trace.** With `MEMORABILIA_RECALL_TRACE=1` in the engine's environment, each injection-path recall logs at INFO: the time per stage (`mean+floor`, `chunks`, `claims`, `fts`, `rare`, `spread`, `props`, `items`), seeds reached, both floors, the top 12 candidates with their fused relevance, chunk and claim scores, whether a rare term rescued them and whether they came from a seed, spreading or an analogy, then a summary line with the embed time, the total, the inject bar and the ids shown with their relevance.
- **Store health at start-up.** `Engine::open_at` logs active chunks and claims with a vector in the live space, and what sits in other spaces; a WARN when under 90% is reachable.
- **`memory_eval_store_replay`.** Replays a text file of messages (blank line = new chat) against a copy of a real `memorabilia.db`, as the agent loop does, with the trace on. `MEMORY_EVAL_MIGRATE=1` first runs the Phase 1a migration on the copy.

**Remaining:**
- **Replay on a copy of the affected store** (the other machine's): built, run on this machine's store (F6); still to run on the affected one.
- **Scale and overlap in the synthetic store.** Grow the specialist fixture with many overlapping claims per sub-topic (paraphrases, fragments, partial duplicates), to see whether near-misses appear with size alone.
- **Long drafts as queries:** session turns that paste a 1,000–3,000-word draft.
- **Overnight-path mode.** Ingest fixture documents through overnight intake (paragraphs → ≥ 600-word chunks) as well as direct ingest, so chunk-lent leaks (cause 2) can show up. Give `marlow_local`-style documents enough length to form one large chunk with their neighbours.
- **Mixed fixture:** a generalist store with one heavy interest (~40% of claims).
- **Warm runs:** a warm-up query sequence so the `cut_log` EWMA has history; report cold and warm.
- **Short editing turns:** cases where the turn is *"tighten the third paragraph"* after an article-opening turn, to see what `topic_query` (`agent/memorabilia_harvest.rs`) produces.
- ~~Recall latency~~ and ~~store-health check~~: done (trace and start-up line above; F6).

---

### Phase 1: Reachability — Migrate Vectors When the Embedding Model Changes, and Fix Recall Latency

**Status (2026-12-09):** 1a built (`Engine::migrate_vectors_batch`, step 3b of the overnight pass, 50 rows per step, every step while the window lasts and one per idle burst, then the live means are refreshed; test `an_embedding_model_change_moves_chunks_and_claims_to_the_new_space`). Old-space cut-log and mean keys are left in place: they are keyed by space, so nothing reads them once the store has moved. 1b: the dominant cost was the rare-term frequency count, which the engine's SQLite planned through `idx_props_status`, evaluating the FTS match once per active claim (~450 ms per identifier-like term; 2 ms from the FTS side). All three proposition FTS queries now say `CROSS JOIN` to keep the FTS table first.

**1a. Embedding-model migration.**
- In the heavy maintenance pass (`maintenance.rs`), re-embed active chunks whose `embedding_model` is neither the live space nor `HASH_EMBED_MODEL`, in bounded batches per pass (like `MISSING_VECTOR_BATCH`), via `embed_fresh`, retagging with `update_chunk_embedding_model`.
- Do the same for propositions with no claim vector in the live space (`claim_vectors` rows carry their `embedding_model`).
- Prefer the overnight window for large backlogs; a 9,000-claim store is a few thousand local embeddings.
- After migration, refresh the corpus and claim means for the new space, and drop cut-log history and means for spaces no longer present.
- Until migration completes, recall keeps working on whatever is in the live space (current behavior), so this needs no fallback path.

**1b. Recall latency.**
- From the Phase 0 timing, fix the stage that dominates. Likely suspects to check, not conclusions: per-candidate DB round trips in `ranked_items_from` (`superseded_by`, `list_active_support_refs`, `dispute_partner`, `list_proposition_edges_to` per item), spreading activation over a large graph, and the widened chunk search.
- Target: p95 under ~800 ms on a 9,000-claim store, leaving headroom inside the 1.5 s budget.

**Files touched:** `plugins/memorabilia_rust/src/maintenance.rs`, `store/chunks.rs`, `store/relations.rs` (claim-vector queries), `recall/mod.rs` (1b).

**Verification:**
- Unit tests: a store with chunks and claims in an old space is fully migrated after enough passes, hash-space rows keep their current handling, means and cut logs follow the live space.
- Run the store-health check on a copy of the real store after a few overnight passes: 100% of active chunks and claims in the live space.
- Latency measured before and after; zero `ran out of time` warnings across a day of normal use.

---

### Phase 2: Scoring — Replace User-Mean Centering (Evidence-Led)

**Status (2026-12-12):** compared and not switched (F8, F9). `Config::recall_centering` (`user` | `neutral` | `none`) is built, with per-method floor history (`recall::floor_space`) and a cached neutral reference mean (`recall/neutral.rs`, `data/neutral_reference.txt`); the default stays `user`. If neutral is revisited, it needs a higher inject bar for in-domain uncovered questions and a look at its chunk-seeding cost.

**Why:** F2 and F3 show user-mean centering suppresses a specialist's core domain and creates an off-topic direction, while raw cosine with one floor separated both fixtures.

**Design:** compare, on all fixtures (balanced, specialist, mixed; direct and overnight paths; cold and warm), with one configuration each:

1. **Raw cosine** with recalibrated floors (claim floor near 0.70–0.72 per F3, chunk floor from the chunk sweep, inject bar and gap cut recalibrated).
2. **Neutral-reference centering:** center on the mean of a fixed, balanced set of ~64–128 general English passages, embedded once per space and cached as `neutral_mean::<tag>` (versioned with the set).
3. **Concentration-aware blend:** `μ = μ_neutral + λ·(μ_user − μ_neutral)`, λ falling as concentration rises.

Prefer the simplest option that passes all fixtures. F3 suggests options 1 or 2 may be enough, and the blend may be unnecessary. Whichever wins:
- Version the `cut_log` space keys so old EWMA history (on the old scale) is ignored, and recalibrate `recall_min_cosine`, `recall_inject_min`, `recall_gap_min`, `CLAIM_RELEVANCE_OFFSET`, `CLAIM_COLD_LIFT`, `ITEM_WINDOW` and `should_blend_previous`'s centered 0.15 threshold.
- Watch items per turn on the specialist fixture: with less of the domain cancelled, many core claims can clear the floor at once; tighten `ITEM_WINDOW` or the gap cut rather than raising the floor.
- Keep `HASH_EMBED_MODEL` uncentered.

**Files touched:** `plugins/memorabilia_rust/src/recall/mod.rs`, `recall/cut_log.rs`, `config.rs`, `config.yaml`, `tests/recall.rs`.

**Verification:**
- Specialist near-miss and the `access_gap` direct case inject their expected claims; the balanced fixture does not regress; off-topic questions inject nothing.
- Unit tests pinning that a single-domain store does not suppress its own core domain.

---

### Phase 3: Chunk Lending and One-Off Lookups

**3a. Stop chunk matches from promoting claims that do not match** (cause 2). Build only once Phase 0's overnight path reproduces a chunk-lent leak, then measure the fix against it.

**Status (2026-12-12):** reproduced on the real store (F7) and built: a node only the chunk channel admitted has its relevance capped at its own claim score less `CLAIM_RELEVANCE_OFFSET` (`cap_lent_relevance`, one batched `claim_vectors_for` read per turn; unit tests pin that only chunk-lent nodes with a live vector are capped, and only downwards). Measured on the migrated replay: see F8.
- In `fuse_seed_channels` / `seed_from_chunks`: when a proposition reached through a chunk has a claim vector in the live space, cap its relevance by its own claim score (computed directly from its vector, not by requiring it to pass the claim channel's cut). No claim vector → today's behavior. The chunk's raw cosine still drives spreading.

**3b. Classify one-off lookups as transient.** Done (2026-12-09): the extraction prompt now says a setting or flag, a sizing or compatibility check, a price, a version number or a step in someone's setup is transient, and static is for knowledge still worth knowing months from now (a chunk is static if any of its claims is). Originally: audit `build_extraction_prompt` (`learn/extraction.rs`) so configuration, sizing and compatibility checks are `transient`. Cheap; independent of the evals.

**Files touched:** `recall/mod.rs`, `learn/extraction.rs`.

**Verification:** unit tests (a chunk with one matching and one non-matching claim promotes only the matching one; a claim without a vector is unaffected), an extraction-prompt test, and all fixtures re-run.

---

### Phase 4: Contextual Retrieval Vectors and Query Format

As before, with one change of emphasis: do this after Phase 2, since it changes the score scale again.
- Claim vectors are used for retrieval, paraphrase merging (`consolidate_claims`) and analogy linking (`learn/analogy.rs`). A contextual prefix would over-merge same-topic claims and suppress cross-domain analogies, so **add a separate retrieval vector** and keep the bare vector for merging and analogies.
- Put the document title or heading in EmbeddingGemma's native title slot (`title: none | text: …` in `litert/lm_embedder.rs`), carrying `Paragraph.heading` through to extraction, rather than an LLM-written topic label.
- Re-test the asymmetric query prompt (`task: search result | query: …`) on all fixtures.
- Backfill overnight in bounded batches, falling back to bare vectors until done. Reuse the Phase 1a migration machinery.

**Files touched:** `litert/lm_embedder.rs` and the embedder traits, `learn/extraction.rs`, `learn/paragraphs.rs`, `store/` + an additive migration, `recall/mod.rs`, `maintenance.rs`.

---

### Phase 5: Intake Granularity and Short-Turn Queries

- **Heading-aware chunks:** close a chunk at a heading change in `group_chunks` rather than lowering `CHUNK_MIN_WORDS` everywhere.
- **Recurrence clustering:** check `largest_cluster` on a real specialist store; if raw-cosine 0.80 chains sub-topics, apply the Phase 2 scoring to clustering. (On this machine's store the last passes saw clusters of size ≤ 2, so no evidence of chaining here.)
- **Short editing turns:** if Phase 0 shows `topic_query` dropping the subject, blend the session's opening request in gently, deterministically.
- **(Small) acronym rule:** optionally stop two-letter all-caps words counting as identifiers. No stoplist of longer acronyms.

---

### Phase 6 (Conditional): Decider Recall Judge

Only if Phases 1–5 still leave in-domain near-misses: F3's uncovered in-domain questions are the case scores alone cannot separate. Before building it, write down why this would earn its cost when the engine's existing recall-relevance use did not.
- Optional `RecallGate` seam in `plugins/memorabilia_rust/src/traits.rs`, attached like `set_worthiness_gate`, implemented on `MemorabiliaGate` (`decider/memory_gates.rs`) under `Feature::RecallRerank` with its own threshold, not `SearchRerank` (web search).
- Judge only the few candidates near the inject bar. d1 is reached over the network and `RECALL_BUDGET` is 600 ms, and recall already times out (F4), so Phase 1b comes first.
- Fail open; determinism holds because the recall block is stored on the user message.
- Ship only if the live eval clears a bar set before building it.

---

## Verification & Rollout Checklist

After each phase:
1. **Memorabilia crate:** `cargo test` and `cargo clippy` in `plugins/memorabilia_rust/`.
2. **Daemon:** `cargo test` and `cargo clippy` in `BigTinyV2/daemon/`.
3. **Real-embedding evals, all fixtures, one configuration:** `memory_eval_memorabilia` and `memory_eval_relevance_floor` (per `docs/memory-eval/README.md`), cold and warm, direct and overnight paths. Record the numbers in the README. A phase that regresses the balanced fixture does not ship.
4. **Store health** on a copy of a real store: vector coverage in the live space, recall latency.
5. **Prompt determinism & zero delta:** `BigTinyV2/daemon/src/agent/context/builder.rs` determinism tests stay green.
6. **Before release:** `cargo ndk -t arm64-v8a --platform 26 check --lib` in `src-tauri/`, then `python plugins/build.py` and `--verify-manifest`.

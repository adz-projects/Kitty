# Plan: LFM3-1.7B as the local summarizer

> **The runtime below is superseded.** The same model now runs on llama.cpp
> (`BigTinyV2/daemon/src/llama/`), from Liquid's own 4-bit GGUF with the DFlash2
> drafter. On 12 real memory texts on the laptop of this document (GTX 1650 Ti):
> LiteRT 17 tok/s and 957 s; llama.cpp 72 tok/s and 208 s; with the drafter 97
> tok/s and 140 s; on the CPU 21 tok/s, and 26 with the drafter. A blind reading
> of 10 of the texts preferred llama.cpp's answers 5 to 2, with 3 ties. Prompts,
> schemas and limits (parts 1 and 3) are unchanged.

Status: implemented in Kitty 1.3.0 / engine 2.11.0 (2026-11-29). Deviations
are noted inline as **Done:** lines. Replaces `gemma-4-E2B-it.litertlm` as the
default local model for compaction (and the other summarizer jobs: chat
titles, memory learning on `Auto`). Three parts: integrating the model,
migrating existing installs, and constraining what the summarizer may write.

## Why: the head-to-head

Run on this laptop (i7-10750H, GTX 1650 Ti 4 GB, LiteRT-LM 0.19.1 Python
API, GPU backend) against three real exported chats, folded the way
`agent/compaction.rs` folds them: ~12K-token chunks, the previous pass's
memory carried forward, tool results masked to 400 + 400 bytes, the
summarizer's own flattened prompt (`litert/summarizer.rs::render_prompt`),
Kitty's JSON extraction (`agent/json_extract.rs`, ported) and merge/cap rules
(`merge_memory_slots`, `consolidate_slot_if_needed`). Harness:
`D:\kitty-bench\bench.py` (not in the repo). The test was stopped early once
the answer was clear. All numbers are for the "AI Fiction Annotated
Bibliography" chat, the only one every configuration reached.

| | Gemma 4 E2B (today) | LFM3, free JSON | LFM3, constrained JSON |
|---|---|---|---|
| Chunks run | 9 | 4 | 14 |
| Valid JSON | 0 (4 repaired, 5 unusable) | 2 (1 repaired, 1 unusable) | 11 (1 repaired, 2 unusable) |
| Hit the 4,096-token output cap | 3 (degenerate loops) | 1 (copied a whole draft) | 1 (copied a whole draft) |
| Prefill / decode, tok/s | 825 / 41.7 | 135 / 17.1 | 134 / 17.0 |
| Mean time per chunk | 52 s | 172 s | 152 s |
| Mean output tokens | 1,563 | 1,694 | 1,209 |
| On disk | 2.59 GB | 1.79 GB | 1.79 GB |

- **Gemma is fast but its output is unusable.** It echoed the schema back as
  data and looped (`_1_1_1…`, `"   "   "…`) until the cap. A failed local pass
  falls through to the chat's provider (`summarizer_chain::local_then_provider`),
  so today most of this work, on long chats at least, is quietly being paid
  for in provider tokens after the local attempt has already burned 20–120 s.
- **LFM3 understands the task.** First chunk, unconstrained: the right
  artifact name, 15 real URLs from the chat, the right entities, and the right
  next step. Its free-form failure was one trailing comma.
- **Schema-constrained decoding works and costs nothing.** It runs on llguidance
  inside LiteRT-LM, and speed was unchanged. Its 3 failures, the problems
  part 3 fixes:
  - **One cap hit:** a long draft copied verbatim into `active_artifacts`,
    against the instruction to trim to 300 words.
  - **Two unusable replies:** reasoning text ("Let's parse. We need to produce
    JSON…") leaked into a string value with thinking off. These replies also
    held raw newlines inside strings, which the grammar allowed and serde
    rejects.
- **LFM3 is about 3× slower per chunk on this GPU.** Prefill runs at 134 tok/s,
  so the first token comes after about 80 s on a 12K prompt. Compaction runs in
  the background, so that's tolerable. Chat titles are another matter
  (see 1.5).
- **Not measured, because the test was stopped early:** the two shorter chats,
  CPU speed, peak RAM, and a full grounding/recall score
  (`D:\kitty-bench\score.py` is ready for it). Part 4 closes these gaps before
  release.

The bundle: `maruel/LFM3-1.7B-LiteRT-INT8-32K`, file
`LFM3-1.7B_int8_32k_fp16.litertlm`, 1,787,337,904 bytes, SHA-256
`695e33f821cde8e01d9ecc90edb0273e2a4db7ff40037066d2ea57da373b80a8`, repo
commit `dcc46e2`. 32,768-token context built in (matches
`LOCAL_WINDOW_TOKENS`). Converted by one individual from `LiquidAI/LFM3-1.7B`,
26 downloads, manifest says "inference not validated" (we have now validated
it). License: LFM Open License v1.0, Apache-2.0-style with one limit:
commercial use is licensed only for organizations under $10M annual revenue.
No Hugging Face token needed.

## 1. Integrating LFM3

### 1.1 Move the summarizer onto the current LiteRT-LM runtime

The summarizer runs on `litert-lm-rust` 0.2.2, which downloads its own old
`litert-lm.dll` (that crate's v0.1.0 release). LFM3's hybrid architecture
(gated short convolutions with recurrent state, sliding-window and global
attention) needs a current runtime. The engine already ships one:
`litert-lm-embed.dll` (LiteRT-LM 0.19.1, `plugins/build.py`'s
`LITERT_LM_EMBED_WHEEL`), loaded at run time by `litert/lm_embedder.rs`.

- Add `litert/lm_generator.rs` beside `lm_embedder.rs`: the same dlopen
  approach, binding the C API's engine, conversation and send-message calls,
  plus the thinking config, constrained-decoding config (llguidance) and
  response format. The Python package's `_ffi.py` and `conversation.py` are a
  readable map of the calls and their order.
- Port `litert/summarizer.rs`'s actor (load on first request, GPU then CPU,
  unload after 5 minutes idle, refuse an over-long prompt before prefill) onto
  it. Keep the actor shape and its tests.
- Gemma 4 E2B runs on 0.19.1 too (checked during the test), so the old runtime
  can go in the same change: drop the `litert-lm-rust` dependency, the
  `build.rs` import-library fix, and the old DLL set in `plugins/build.py`
  (`litert-lm.dll`, `libGemmaModelConstraintProvider.dll`, and the rest). One
  LiteRT-LM runtime instead of two. Consider renaming `litert-lm-embed.dll`,
  since it would no longer be only for embeddings.
- Android already ships `liblitert-lm.so` from the same release, so the
  generator compiles there too; see 1.6.

### 1.2 The model entry

- `src/lib/curated_models.ts`: a new entry for the LFM3 bundle (repo, file,
  label "LFM3 1.7B (LiteRT-LM)", 1.79 GB, `role: 'chat'`). Show the license
  line in the blurb.
- **Pin by repo revision and SHA-256, not just by file name.** It is a
  one-person repo; a re-upload under the same name must not reach users
  unchecked. `src-tauri/src/models/` downloads from `resolve/<revision>/…`
  and verifies the hash before moving the file into place.
- `config::DEFAULT_SUMMARIZER_GGUF` becomes the LFM3 file name. The migration
  is part 2.

### 1.3 Per-model generation settings

Settings belong to the model, not the slot. A small table in
`litert/lm_generator.rs`, keyed by file, holds: thinking off, constrained
JSON, output cap, and window. Then a future swap is one row, and Gemma keeps
working while installs migrate.

- **LFM3:** thinking off (`ThinkingConfig { enable_thinking: false }`, set on
  the conversation), constrained JSON (part 3), a 2,048-token output cap once
  the schema limits are in, window 32,768.
- **Gemma:** today's behaviour.

### 1.4 Backend

GPU first with a CPU fallback stays. Before release, measure CPU on the same
chunks. LFM3's convolution layers may not suit WebGPU, so a 6-core CPU
could match or beat 134 tok/s prefill. If CPU wins on typical hardware, make
CPU the first attempt for this model (part of the per-model row in 1.3).

### 1.5 The other summarizer jobs

The same local model serves chat titles (`agent/loop_.rs::summarizer_title`)
and memory learning when the learning model is `Auto`
(`structured_chat_learning`).

- **Titles:** a short prompt, but an 80-second time to first token on a 12K
  prompt suggests 5–10 s even for a short one on this GPU. Measure it. If a
  title arrives noticeably later than today, send titles to the chat's own
  model when the local model is LFM3 (cheap, one call, and the chat's
  provider already holds the text).
- **Memory learning:** run pathway extraction and memorabilia extraction on a
  sample with LFM3 before release. Both use structured output and gain from
  part 3.

### 1.6 Android

Out of scope for the first release. Android summarizes with the chat's model
today. Running LFM3 there (1.79 GB download, phone RAM) is a separate
decision, made after desktop numbers are in.

## 2. Choosing the summarizer, and its backup

### 2.1 What the user chooses

Mirror the memory learning model (`config/providers/learning.rs`, engine
`agent/learning_model.rs`, `/api/apps/me/learning-model`): a per-app choice
read on every call.

- **Local model (default).** LFM3; if a pass fails or the model isn't
  downloaded, the backup runs it.
- **The chat's own model.** No local work at all.
- **A model from your providers.** Any model the user has checked under a
  provider, the same picker the learning model uses. Its backup is the local
  model, then the chat's own.

**The backup for "Local model" should be the chat's own model, not the default
setup.** The chat's provider already holds that conversation. Sending it
somewhere else (the default setup may be a different, less-trusted service)
is the kind of move the handoff gate exists to ask about. A user who wants
every summary on one provider picks it explicitly, and the picker says that
every chat's history will go there.

### 2.2 Engine work

- `agent/summarizer_model.rs` and `/api/apps/me/summarizer-model`
  (GET/PUT/DELETE), with an `app_summarizer_model` table like
  `app_learning_model`. No row means `Local`.
- `summarizer_chain`: compaction (`structured_chat_for_session_opts`) and
  titles read the app's choice per call and route local-then-chat,
  chat-only, or provider-then-local-then-chat.
- This also fixes "the first app to spawn decides the summarizer for every
  app" (`lifecycle/bigtiny_v2.rs`). `BIGTINY_SUMMARIZER__ENABLED` and the
  model path stay as the engine-wide "a local model is loaded" switch; the
  per-app row decides whether an app uses it.
- Additive, API version stays 2. Record it in `docs/VERSIONS.md`.

### 2.3 Kitty work

- `SummarizerModelSetting` in `config/` (like `LearningModelSetting`),
  relayed at attach and on change. A provider choice becomes a card synced
  into the engine like `learning_card()` (`bigtiny/providers.rs`).
- Settings → Helper Models gets the picker, replacing the local/provider
  select in Settings → Advanced (`Advanced.tsx`, the `summarizer.enabled`
  select). It keeps the "the local summarizer isn't downloaded" note and the
  "Using …" line from `get_summarizer_status`.

## 3. Constraining what the summarizer writes

Most of this helps every summarizer, provider models included.

### 3.1 Constrained decoding for local models

Pass the slot schema as the response format with llguidance (proven in the
test). The reply is then JSON by construction, except for the raw-newline gap
(3.3).

### 3.2 A schema with hard limits for local models

`MEMORY_SLOTS_SCHEMA` states limits only in prose, which LFM3 ignored once
in 14 chunks and paid for with a 5-minute, capped pass. Give the local path a
copy with the limits in the grammar:

| Field | Limit |
|---|---|
| `active_artifacts` | `maxProperties: 4`; each value `maxLength: 2000` (about 300 words) |
| `decision_rationale` | `maxItems: 10`; items `maxLength: 300` |
| identifier and fact lists | `maxItems: 20`; items `maxLength: 200` |
| `current_task_state` | `maxLength: 600` |

Check first that llguidance in LiteRT-LM 0.19.1 enforces `maxLength`,
`maxItems` and `maxProperties` (a one-chunk test). If it does, a pass can
never hit the output cap, and the 2,048-token cap in 1.3 becomes a backstop
rather than the limit. Provider calls keep the plain schema; JSON-mode
providers vary in which keywords they accept.

### 3.3 A tolerant parse

LiteRT-LM's grammar let raw newlines and control characters through inside
strings, and serde rejects them. In `json_extract.rs`, before parsing,
escape control characters that sit inside string literals (the scanner
already tracks `in_str`). Both unusable constrained replies in the test
parse after that. It costs nothing on valid input.

### 3.4 Grounding: keep only what the chunk supports

A deterministic filter after parsing and before `merge_memory_slots`, for
every summarizer:

- **Identifiers:** a `files_and_paths` or `symbols_and_types` entry is kept
  only if it occurs in the chunk or the existing memory. Compare normalized
  (case and slashes), and accept a match on the last path segment. This drops
  invented paths.
- **Artifacts:** an artifact is kept only if its opening (say the first 60
  characters, normalized) occurs in the chunk, or if it was already in
  memory.
- **Leaked reasoning:** a value that starts with scratchpad phrases ("We need
  to", "Let's", "The instruction") is dropped. This is a small, conservative
  list, logged so it can be tuned.

This is what makes the two reasoning-leak passes harmless rather than merely
parseable.

### 3.5 Prompt fixes

`SUMMARIZER_INSTRUCTIONS` changes:
- **Audience:** it says "an AI coding assistant's conversation history";
  these chats are research, writing and planning. Make it general.
- **Contradiction:** it says "kept verbatim", then "trim … to about 300
  words", and the schema's description says only "verbatim". Say instead:
  "an artifact is a short excerpt of a deliverable (at most about 300 words),
  never a whole document".
- **Leakage:** add "Write only the JSON values; no notes to yourself".

Apply these to the provider path too.

## 4. Before release: the measurements still owed

Turn the harness into an opt-in live eval in the repo (like
`docs/memory-eval/`), reading chat exports from a path in an environment
variable. Your chats stay out of the repo. Then run the three exported chats
through, in order:

1. LFM3 with 3.1–3.5, GPU and CPU: valid passes, output-cap hits, mean and
   p95 time per chunk, peak RAM, and `score.py`'s grounding and recall.
2. Gemma on the same runtime with 3.1–3.5, to show whether the constraints
   rescue it too. If they do, it stays as a faster alternative choice.
3. A sample of titles and memory-learning extractions on LFM3.

Release bar:
- every pass valid after 3.3;
- no output-cap hits;
- no ungrounded identifiers after 3.4;
- titles no slower than today, or routed to the chat's model (1.5).

## 5. Migrating existing installs

- **Nothing breaks on upgrade.** A config naming Gemma keeps using Gemma
  until LFM3 is on disk. That's the same pattern as `models::embedding_model_ready`
  for EmbeddingGemma 1 → 2: a `models::summarizer_model_ready` that prefers
  LFM3 and falls back to the previous file. A config migration moves
  `summarizer.model` from the Gemma file name to LFM3's (add Gemma to the
  legacy list beside `LEGACY_SUMMARIZER_TAGS`).
- **No surprise download.** 1.79 GB is never fetched unasked. After the
  upgrade, a user with Gemma installed sees one notice in Settings → Helper
  Models (and once in the hub): "A smaller, better summarizer is available"
  with Download. A user with no local summarizer sees the normal offer. New
  installs get LFM3 in the wizard's model step instead of Gemma.
- **Freeing Gemma's 2.59 GB is offered, never automatic.** After LFM3 has
  completed its first successful pass, Helper Models offers "Remove Gemma
  (2.59 GB)" behind a confirm dialog. Until then Gemma is the fallback.
- **Gemma stays selectable for one release** as "Gemma 4 E2B (previous)",
  then goes. Its row in 1.3 is the only code it needs meanwhile.
- **Engine restart.** The new runtime and model path arrive as engine
  start-up settings, so the first run after upgrade asks the engine to
  restart through the existing flow (`lifecycle/engine_restart.rs`); it waits
  while other apps are attached or busy. Until then, the running engine keeps
  summarizing with Gemma.
- **Android:** no change.

## 6. Order of work

1. 3.3 tolerant parse, 3.4 grounding and 3.5 prompt fixes: small, help every
   summarizer today, and need no new model.
2. 1.1 runtime port (the bulk of the work), with Gemma verified on it.
3. 1.2 model entry with pinned download, and 1.3 per-model settings; 3.1 and
   3.2 constrained decoding with limits.
4. Part 4's measurements; then the go/no-go call and the title routing in 1.5.
5. Part 2: summarizer choice, engine route plus Kitty settings.
6. Part 5: migration and notices; docs (`CLAUDE.md`'s local-inference
   paragraph, `ARCHITECTURE.md`, `VERSIONS.md`, `RELEASE.md`'s LiteRT
   staging); close the MiniCPM backlog entry as superseded.

## Risks

- **One-person conversion.** Mitigated by pinning the revision and hash (1.2).
  If the repo disappears, new installs can't download; existing ones keep
  their file. A fallback is to convert from `LiquidAI/LFM3-1.7B` ourselves
  with the same open exporter (`github.com/maruel/gomode`) and host it.
- **Thinking off is not guaranteed.** Liquid says so, and the test saw 2 leaks
  in 14 passes. 3.4 contains it; part 4 measures what's left.
- **Speed.** About 3× slower than Gemma on this GPU. Fine for background
  compaction; titles are handled in 1.5, and CPU may be faster (1.4).
- **License.** Fine for a personal app and most small organizations. Any
  organization over $10M revenue using Kitty commercially would need its
  own terms with Liquid AI, so say so in the model's blurb.

## What shipped (1.3.0), and where it differs from the plan

- **Runtime (1.1).** `litert/lm_generator.rs` binds LiteRT-LM 0.19's
  conversation API; `litert/summarizer.rs` runs on it, on both feature sets
  that carry the embedder. Two things the plan did not foresee:
  - The GPU backend needs `dxcompiler.dll` and `dxil.dll` beside the runtime
    (DirectX shader compilers, from the same wheel). Without them the engine
    fails to build on the GPU and falls back to the CPU: a constrained
    generation took 50 s there against 10 s on the GPU (GTX 1650 Ti). They now
    ship.
  - `litert-lm-rust` is no longer called but stays as a dependency: its build
    script is what downloads `libLiteRt.dll` for the `.tflite` embedder.
    Recorded in `docs/BACKLOG.md`.
- **Constraining (3.1, 3.2).** Constrained decoding alone was not enough. An
  object that lists its properties but leaves `additionalProperties` open
  lets the grammar accept another key after the last real one, and LFM3 kept
  going: invented keys, numbers, its own reasoning, up to the output cap. That
  is what the two "reasoning leak" passes in the head-to-head were. The
  summarizer now closes every such object before constraining
  (`closed_schema`), and both test generations came back exactly on schema.
  The limits are `maxProperties: 3` / `maxLength: 1500` for artifacts, 10 ×
  300 characters for decisions, 12 items per identifier and fact list, and
  600 characters for the task state. They held under llguidance (a 120-character
  `maxLength` and a 3-item `maxItems` were respected). The output cap stays at
  4,096 tokens as a backstop.
- **Tolerant parse, grounding, prompt (3.3–3.5).** As planned, applied to every
  summarizer.
- **Choice (part 2).** As planned, on both platforms: Android offers the
  chat's own model or any provider model. A pre-existing bug surfaced on the
  way: Kitty sent `BIGTINY_SUMMARIZER__ENABLED=false` whenever the local model
  was off or missing, which the engine reads as "never compact". Android and
  desktops without the model had no compaction at all. Kitty now always sends
  `true`; the model path alone decides whether there is a local leg.
- **Migration (part 5).** As planned, except that Gemma 4 E2B is not offered as
  a choice: its replies did not parse (0 of 9), so it is only a stopgap until
  LFM3 is downloaded, and Helper Models offers to remove it once LFM3 is in
  use. The one-time offer is a hub banner (Download / Not now).
- **Measurements (part 4).** The shipped settings (instructions, limited and
  closed schema, thinking off, GPU) re-run on the two shorter chats (11
  chunks): **11 of 11 valid JSON, no output-cap hits**, 68–134 s per full
  chunk (prefill ~130 tok/s, decode 17 tok/s on a GTX 1650 Ti), 5–14
  identifiers kept per chat. Single generations through the engine's own code
  gave valid output on GPU and CPU with the limits holding, and an over-long
  prompt was refused before prefill (0.17 s). Two weaknesses remain:
  `current_task_state` tends to describe a request a few turns before the end
  of a chunk rather than the last one, and the grounding check first dropped
  real citations the model reworded ("arXiv 2102.09692v1" for an arXiv link),
  which it now keeps by their distinctive tokens. Not re-run on the long
  bibliography chat (15 chunks, about 35 minutes). The harness is
  `D:\kitty-bench` on the development machine.

# Pinned Versions & Verified API Surface

This file is the single source of truth for external-dependency versions and any
API-path / process-name assumptions the app relies on. A dependency bump is not
done until this file is updated and the affected code (`src-tauri/src/bigtiny/`,
`src/lib/curated_models.ts`, `src/lib/reasoning_models.ts`, etc.) is
re-verified against it.

Sections marked **HISTORICAL** describe code that no longer exists; they are
kept only where they explain why something current is shaped the way it is.
The Goose/goosed, Goose Desktop conflict-detection, Ollama-installer and
`starter_models.ts` sections were removed outright — Goose is not part of this
app, and every file they referenced is gone.

## Kitty 1.8.1 ↔ BigTiny 3.1.7: what a Google search covers

API version unchanged (3), and so are the tool plugins (2.1.5). `google_search` looks for mail in the inbox unless
`all_mail` is set or the query says where, orders Drive files by last change with `newest_first`, and sends Google both ends
of a calendar search by day (Google ends an open one after a week, or starts it now). A search that finds nothing says what
it did not cover. `google_read` also takes the web address of a Drive file.

## Kitty 1.8.0 ↔ BigTiny 3.1.6: permissions for each provider, and Google

API version unchanged (3); the tool plugins are **2.1.5**. A provider row without `config.access` behaves exactly as before, so other apps are not
affected. New: `config.access`, the session keys `access_full` and `access_ceiling`, `access` on `hitl_pause` and pending
approvals, `scope` on stored rules (migration 047), and `no_learn` on messages (migration 048), which keeps what was said
with memory off out of learning. API.md, "What a provider's model may do".

A provider saved by an older Kitty keeps what it could do: reading outside the chat's folders follows the old "Shell
reads" setting, writing outside asks, everything else is on. One thing changes: a file tool's write outside the
folders asks, where it was refused. "Always allow" answers from before have no provider, so they do not answer an Ask.
A scheduled task keeps the folder it was saved with, even on a provider that may not use other folders, until it is
edited: then it gets a folder of its own.

An MCP server can no longer be given a name Kitty uses itself (`bigtiny::mcp::check_name`): it would have been
overwritten, or deleted as an old server of Kitty's. In a shell command, a path joined to an option (`cp -t/srv/share`)
or, on macOS and Linux, given as `name=path` (`dd of=/srv/share`) is now seen as one, for every app. So is a
file tool's path that starts with `~/`: it leads to the user's home folder, and was taken for one in the chat's.

Settings → MCP servers has one web card, with the Brave key, the Firecrawl key and the Wikipedia contact on it. The
engine's `plan` server is not listed; one that had been switched off there comes back on.

Google (`docs/GOOGLE_PLAN.md`): new `/api/google/...` routes, the in-process `google` server, migration
049 (`google_accounts`), the session keys `has_google_content` and `google_only`, and `card` on `HitlPause` and pending actions. Off until the user switches it on, and another app
sees neither accounts nor tools. Kitty calls these servers of Google's, checked 2027-01-01 with MCP version 2026-07-28:
Gmail, Drive, Calendar, Tasks and People. Reading uses `search_threads`, `get_thread`, `search_files`, `get_file_metadata`,
`list_recent_files`, `read_file_content`, `download_file_content`, `search_events`, `list_events`, `get_event`,
`list_tasks`, `get_task` and `search_contacts`.
Changing things uses `create_draft`, `update_draft`, `get_draft`, `list_drafts`, `send_message`, `reply`, `forward`,
`list_labels`, `create_label`, `label_thread`, `unlabel_thread`, `trash_thread`, `create_file`, `upload_file_revision`,
`update_file`, `get_file_permissions`, `share_file`, `trash_file`, `create_event`, `update_event`, `respond_to_event`,
`delete_event`, `list_task_lists`, `create_task`, `update_task`, `complete_task`, `uncomplete_task`, `move_task` and `delete_task`. Google's
forms (`resultType: "input_required"`) offer `ALLOW_ONCE` and `DENY_ONCE`; nothing else is ever sent. Kitty asks before every call that reaches others, and that answer is
the one sent with Google's first form.

## Kitty 1.7.5 ↔ BigTiny 3.1.5: fewer searches, more reading

API version unchanged (3); the tool plugins are **2.1.4**. In `agent/web_budget.rs`, at most 3 searches run in a
reply's first search step and 2 in each later one, a note after the first step says to read the results, and the
search note now comes at 5 (was 6). The notes say how many results the searches returned and how many were read. When
a plan's last step is done in a reply that searched, one more note asks for an answer to every question. Cartridge runs
stay exempt.

Memorabilia's harvest now learns from pages read several at a time (`urls`) and from a page whose reply carries an
engine note after its JSON; it skipped both.

`doc_open`, `doc_find` and `doc_read` are in kitty-tools behind `KITTY_DOCINDEX_ENABLED`, which nothing sets
(`DOCUMENT_INDEX.md`, "Fourth round"). The engine sends kitty-web a hidden `_kitty_docs` argument only to a session
offered them, so tool lists and scrape replies are as in 2.1.3.

## Kitty 1.7.4 ↔ BigTiny 3.1.4: summaries of the user's own words

API version unchanged (3); the tool plugins stay at **2.1.3**. One new session key, `user_text_tag` (API.md, "The
user's own words"; `agent/user_text.rs`), for apps that send the typed text inside
a larger prompt. Bacon sets it. Kitty does not, and its chats are summarized
exactly as before.

## Kitty 1.7.3 ↔ BigTiny 3.1.3: a search budget for each reply, files only on request

API version unchanged (3); the tool plugins are **2.1.3**. `agent/web_budget.rs` counts `lean_web_search` and
`lean_web_find_document` across a reply and the specialists it starts: a note at
6, refused at 10 until a file is saved in `outputs/` during the reply, refused at
20 for the rest of it. Searches of one step all run. A cartridge run is exempt.
The page limit (30, or 80 for a large context) is counted the same way now; each
specialist used to have its own. `call_specialist`, the `researcher`
(`BUILTIN_VERSION` 5) and `lean_web_search` say when a search is worth making.
Applies to every app on the engine.

`lean_file_read`, when it shows or searches only part of a .json, .jsonl, .csv or
.tsv file, adds a line telling the model to load the file with code
(`execute_math_python`) to count, total, rank or filter its records.

Kitty's `OUTPUTS_INSTRUCTION`, added to every chat's system prompt, now says that
text the user asks for goes in the reply and that a file is made only when they
directly ask for one. A chat already started keeps the prompt it began with.

A reply that resumes after a remark starts a new paragraph in two more cases:
when the remark, the reasoning after it and the answer all arrive within one
25 ms batch (`DeltaBatcher` keeps their order), and when a tool shows only its
result with no call before it.

## Kitty 1.7.2 ↔ BigTiny 3.1.2: the local summarizer on llama.cpp, shorter turns

API version unchanged (3); the tool plugins are **2.1.2**. 1.7.1 (engine 3.1.1,
plugins 2.1.1) was a test build, never released. One new field: `GET /api/apps/me/summarizer-model` also
returns `local_run` (`{mode, device, gpu_found}`, or null before the first run).
Start-up settings `BIGTINY_LLAMA__SERVER_PATH`, `__MODEL_PATH`, `__DRAFT_PATH`.

- **llama.cpp b13638**, the Windows Vulkan x64 release
  (`plugins/build.py`, `LLAMA_ZIP`), run as `llama-server`.
- **Models** (`models::PINNED_MODELS`): `LiquidAI/LFM3-1.7B-GGUF`
  `LFM3-1.7B-QAD-Q4_0.gguf` (1,049,615,680 bytes) and
  `LiquidAI/LFM3-1.7B-DFlash2-GGUF` `LFM3-1.7B-DFlash2-Q4_0.gguf` (231,948,000).
- **Facts relied on.**
  - `--list-devices -v` prints each device as `Vulkan1: NAME (4152 MiB, 3561 MiB
    free)` and, in the log, `ggml_vulkan: 1 = NAME (DRIVER) | uma: 0 | …`, where
    `uma: 1` is a chip that shares the computer's memory. The order is the
    Vulkan loader's, often the integrated chip first, so a device is always
    named with `-dev`.
  - `-fit off` with `-ngl 99`: otherwise part of the model is quietly put on
    the CPU to make it fit.
  - Vulkan layers that other programs install can hide a laptop's second GPU:
    the process runs with `VK_LOADER_LAYERS_DISABLE=~implicit~` and the AMD and
    NVIDIA switchable-graphics layers disabled by name.
  - The drafter gains most at `--spec-draft-n-max 4` (97 tok/s on a GTX 1650
    Ti; 72 without it, 80–83 at Liquid's suggested 15).
  - GPU memory: 2.3 GB with the drafter, 1.5 GB without.
  - The free memory llama.cpp reports is Windows' budget for that one process,
    nearly the whole card whatever else is using it, and a load over it pushes
    the other program out. What is really unused comes from the `GPU Adapter
    Memory` counter (`llama/gpu_memory.rs`).
  - An Intel UHD of 2020 writes 12 tok/s alone and 3–4 with the drafter; the
    CPU beside it, 21–23. A GPU step under 6 tok/s is passed over.
- An AMD Radeon card runs it at about 90 tok/s.
- **Not tested**: Intel Arc cards, and a Windows PC with no GPU driver.

Also engine-side, no API change: tool servers are connected
together at start-up and the engine is ready after the local ones or 5 s,
whichever comes first; one that does not answer carries on in the background
(`MCPManager::connect_at_start`), and a turn sent meanwhile waits for them at
most until that same moment (`wait_for_start`). `.tflite` embedding moved to its
own feature, `litert-tflite` (in `litert-engine`, not in Android's
`litert-embed`): Android ships only `liblitert-lm.so`, from the `litert-lm-api`
0.19.1 wheel, which needs no other library.

**Its own reasoning back, on self-hosted servers too.** The engine asks a server
the user runs for `/props` once and sends earlier reasoning back when the
`chat_template` there keeps it, never in a cartridge run. About half the reasoning on a 50-call turn.

**Less repeated text in long turns** (`docs/HARNESS_FOCUS_PLAN.md`, with the
measurements), all additive: a tool row in `/history` has `tool_failed` (migration 046); `plan`
takes `finding`; an automatic title is recorded as `auto_title` in the session's
metadata and gets one second look; in an ordinary chat (never a cartridge run)
an item a tool already returned this turn comes back shortened, marked
`shown_above`. The pathway store gains `tension_shown` and closes recorded
tensions between two facts (its migration 010).

## Kitty 1.7.0 ↔ BigTiny 3.1.0

Same API (3), new fields only. The engine is **3.1.0**, the tool plugins
**2.1.0**, the app **1.7.0**. A performance pass, from `docs/PERFORMANCE_REVIEW.md`; the caching
rules are in `BigTinyV2/prompt_determinism.md`, the usage fields in `API.md`.

- **Provider facts relied on.** Claude caches only what `cache_control` marks,
  at most 4 marks, and refuses a returned thinking block whose earlier
  messages changed unless sent the beta header
  `thinking-binding-controls-2026-08-01` with `prefix_mismatch_behavior:
  "drop_block"`. OpenRouter needs the marks for Claude and Qwen, routes by
  `session_id`, and reports the charge in `usage.cost`
  (`cost_details.upstream_inference_cost` beside it for the user's own key).
- **Prices and windows** come from OpenRouter's catalog for hosted cards
  (`CATALOG_FORMAT` 2 adds the cached prices). A server the user runs gets
  neither: its window is asked of the server at start-up.
- **Token counts** are corrected per model from what replies report
  (`agent/calibration.rs`); every budget is still counted in our own tokens.
- **Migrations** 043 (`messages.reasoning_blocks`), 044 (`llm_usage`, which
  takes over `metadata.usage`) and 045 (`sessions.workspace_snapshot`). An
  older engine will not start on a database they have run on.
- **A document query returns passages** (`query_filter.rs`): at most 8 of a
  few lines each (30 lines of a text file), about 10 KB, each with its page,
  paragraph or line; nothing but a message on a miss.
- **A PDF or Word read without a range** stops at about 34,000 characters of
  text, whitespace not counted (about 13 full pages), or runs on to the end
  when little is left. A page range or `limit` reads up to 80 KB.
- **`wasm_run_module` and `wasm_guest_status` are no longer offered**; their
  code stays. `execute_math_python` installs the interpreter with `install`.
- **A failed page read** retries a busy site once, tries the address without
  stray punctuation or tracking parameters, asks the archive for its latest
  capture when its index names none, and otherwise returns `search_excerpt`
  and `other_results` from the chat's own searches.

## Kitty 1.6.1 ↔ BigTiny 3.0.1

Same API (3). The engine is **3.0.1**, the tool plugins **2.0.1**, the app
**1.6.1**. From a code-review chat that lost two answers to a full window:

- **A turn always answers.** One step's tool results may add at most a
  quarter of the window (`compaction::fit_step_results`); a turn that still
  does not fit (our count, or the provider's `context_exceeded`) is rebuilt
  from the model's notes, the specialist reports and the files it read for
  one last answer without tools (`compaction::salvage_turn`).
- **Shortened output says what it was.** A masked result is headed by its
  call and the trim notes list each part read, instead of "re-run the tool".
- **`lean_file_search`** (kitty-tools): text across a folder's files with
  line numbers. `lean_file_read` serves at most 300 lines / 24 KB a read;
  a search's exit 1 is "no matches", with findstr's syntax hint.
- **Specialists** cite file and line ranges (built-ins version 4), and the
  caller is told to check those lines rather than re-read files.
- **Memorabilia** never shows a claim under 0.15 confidence, nor a request
  or reply rule learned from pasted text; intake skips paragraphs that are
  instructions to an assistant (`PrefilterReason::Instructions`).

## Kitty 1.6 ↔ BigTiny 3.0.0

Kitty 1.6 requires the engine's **API version 3** (`bigtiny2_protocol::API_VERSION`;
the client refuses an engine that advertises less). The engine crates
(`BigTinyV2/{daemon,client,protocol}`) are **3.0.0**, and the tool plugins
and their libraries (`kitty-tools`, `kitty-web`, `kitty-wasm`, the two memory
engines, `kitty-doc`, `office-check`, `shell-policy`) are **2.0.0**; the app
itself is **1.6.0**, versioned apart from its plugins from this release on
(`scripts/check_versions.py` keeps each group in lockstep). The folder, binary and data-folder names keep `V2`/`2` until the
rename (`docs/HARNESS_ADOPTION_PLAN.md` §8). What API 3 changed is under
"Cartridges" below.

## Kitty 1.0 ↔ BigTiny V2 2.1.0 — the contract

Kitty 1.0 required the engine's **API version 2**. The engine crates were
**2.1.0**: every change Kitty needed was additive and app-scoped, because
other apps share the engine. What Kitty relies on, added in 2.1.0 unless
noted:

| Surface | Used for |
|---|---|
| `POST /api/admin/restart {force}` → `{accepted, blocked_by[]}` | Restart only when no other app is attached or busy; `force` skips only the other-app check |
| `POST /api/apps/reclaim {id, registration_token}` (unauthenticated, token-checked) | Recover a lost app key, keeping the app's data |
| `GET /api/apps/me/events` (SSE) | `hitl_pause` / `hitl_resolved`, `schedule_run_*`, `session_title` for the caller's own sessions |
| `: keepalive` every 15 s | On the event stream and on `/api/chat/{id}/send` and `/stream` |
| `GET /api/apps/me/pending` | Approvals that paused while Kitty was not listening |
| `GET /api/hitl/rules`, `DELETE /api/hitl/rules/{id}`; `args_pattern` on `/approve` | Scoped "always allow", listed and revocable |
| session metadata `hitl_timeout_secs` | A scheduled run's approval is denied after 10 minutes, and the run records `denied_by_timeout` |
| `ToolFinish.is_error`; structured `ModelFailover` | Real tool errors; failover notices |
| `ToolFinish.tool_failed` (the same value as `is_error`, added by `serialize_sse`) | The evaluation harness's failure flag |
| `messages.reasoning`, `.provider_id`, `.model` | Reasoning and the answering model survive resume, fork and export |
| provider `config.supports_tools` | Tool capability per card |
| schedules v2: `kind` `once`/`interval`/`cron`, `run_at`, `interval_secs`, `first_run_at`, `provider_id`, `model`, `hitl_timeout_secs`, `system_prompt`, `cwd`, `last_*`; async `run`; `GET /{id}/runs`; start-up catch-up | Engine-run scheduled tasks |
| `PUT /api/apps/me/plugins/{plugin}` reconnects the plugin's MCP row; plugin list reports `semantic_embeddings` | Memory on/off per app, at once |
| `DELETE /api/pathway/beliefs`, `DELETE /api/memorabilia/items` | Erase all |
| in-process MCP `InProcessConfig` from the row's env | Android grants and settings without process env |
| DPAPI-sealed `encryption.key.dpapi` (Windows) | No plaintext at-rest key |
| `POST /api/apps/me/import-v1` → `MergeSummary` | One-click V1 import |

Added in daemon **2.2.0** (Kitty 1.1, reasoning effort):

| Surface | Used for |
|---|---|
| `thinking_effort` levels sent verbatim (`xhigh`, `max`, `minimal`…); `none` = off; `on` = ungraded on | The star picker's levels reach the wire as chosen, instead of being clamped to `high` |
| `fireworks` / `deepinfra` dialects take a flat `reasoning_effort` | Effort on those cards (it was dropped) |
| provider `config.anthropic_thinking: "adaptive"` → `thinking: adaptive` + `output_config.effort` | Current Claude models, which reject `budget_tokens` with a 400 |
| `provider_error` `error_type: "effort_rejected"` | Kitty re-detects the card's levels |

Added in daemon **2.3.0** (see "Specialists finish quickly and reliably"):

| Surface | Used for |
|---|---|
| provider `config.delegate_effort` → the delegate session's `thinking_effort`, its reasoning-cap level and its final pass's level | Delegates run low on their host's ladder, never at the model's default (xhigh on a self-hosted Qwen3.8) |
| provider `config.hosted` (else classified from `base_url`) → slot default 8 for a hosted `custom_openai`/`ollama` endpoint | A hosted card saved as `custom_openai` no longer runs a chat and its delegates one at a time |
| `output_config.format` for structured answers on `anthropic_thinking: "adaptive"` | Current Claude models reject a forced `tool_choice` |
| a failed final pass returns the delegate's last prose; `builtin_version` refresh of built-ins | Partial results instead of a bare error; prompt and tool-list fixes reach existing installs |
| session metadata `specialists_disabled: true` withholds `call_specialist`/`await_specialists`/`list_specialists` | The chat ⋯ menu's per-chat Specialists switch (desktop, when specialists are on in Settings) |

Added in daemon **2.4.0** (Kitty 1.0.4, decision model — Settings → Helper Models → Decision model):

| Surface | Used for |
|---|---|
| `GET/PUT/DELETE /api/apps/me/decider`, `/stats`, `/probe`, `/screen-command` | Per-app decision-model endpoint, feature switches, thresholds and Kitty's tool-group catalog (`lifecycle/decider.rs`) |
| session metadata `tool_gate`; loop-only `load_tool_group`; tool group `file_types` | Per-chat tool sets that only grow while the prompt cache is warm; attachments load their group |
| `metadata.usage[].cache_read_tokens` / `cache_creation_tokens` (incl. llama-server `timings.cache_n`) | Measuring prompt-cache hit rate |
| kitty-web row env `KITTY_DECIDER_URL` / `_DIALECT` / `_FEATURES` / `_THRESHOLDS`; scrape codes `SCRAPE_CHALLENGE`, `SCRAPE_PAYWALL`, `SCRAPE_ERROR_PAGE`; search diagnostics `engines.rerank` | The two web checks |

The `systemone` dialect is `POST {url}/v1/systemone` with
`{state, questions: {name: {type: noul|choice|score, instructions, criteria}}}`,
as served by `llama-server -hf LiquidAI/d1-3B-GGUF:Q8_0`. Verified against
d1-3B-Q8_0 on 2026-10-21 (`decider::systemone`'s `a_real_d1_response_parses`
holds the captured response): `noul` answers `{type, noul}`; `choice` answers
`{type, choice, probabilities: {option: p}, confidence}`; `score` answers
`{type, score, legend: {"0": …}, probabilities: {"0": p, …}, confidence}` with
**0-based** levels. `confidence` is a separate calibration score, **not**
P(choice) — for a rating it runs far lower (P 0.56, confidence 0.35) — so every
threshold compares probabilities. An answer the parsers don't recognise is
omitted, which every caller treats as "no opinion". Run
`D1_URL=http://host:port cargo test -- --ignored live_d1` in the daemon or
kitty-web to re-check a server.

Kitty detects each card's ladder itself (`src-tauri/src/bigtiny/effort/`):
OpenRouter's catalog `reasoning` object (`supported_efforts`, highest first,
`none` last when optional; `mandatory`; verified live 2026-10-18 on 337 of
471 models), Anthropic's `GET /v1/models/{id}` `capabilities.effort` and
`capabilities.thinking.types`, a self-hosted server's `/props` chat template,
HuggingFace `tokenizer_config.json`, and Ollama `/api/show` `capabilities`.
| `DELETE /api/apps/me?purge=true` | Uninstall removes only Kitty's data |
| specialist `max_concurrent`; runs report `provider_id`/`model` | Per-specialist concurrency; where a run ran |
| kitty-web `search_lang` / `country` on DuckDuckGo (`kl`) and Bing (`setlang`/`cc`) | Locale honoured without Brave |

Added in daemon **2.6.0** (Kitty 1.0.11, stability under several apps). All
additive; API version stays 2:

| Surface | Used for |
|---|---|
| `POST /api/chat/{id}/send` → **429** `{reason: "app_turn_limit"}` + `Retry-After` past `agent.max_turns_per_app` (16) | Kitty shows "too many chats are generating" instead of an engine error (`bigtiny/stream.rs`) |
| jobs wait `pending` past `agent.max_jobs_per_app` (4); pending jobs resume after a restart | Not used by Kitty; Bacon's batch work |
| `GET /api/admin/stats` | Diagnosis: memory, turns and jobs per app, provider queues, replay and embedding backlog |
| replay kept 512 events / 4 MiB per turn, 10 minutes after the turn ends | `/stream` rejoin; `/history` is the record beyond it |
| Windows memory ceiling (half of RAM, or 10 GiB where that is more but within three quarters of RAM, ≥ 4 GiB; `BIGTINYV2_MEMORY_LIMIT_MB`, `0` = off) and size-rotated `daemon.log` | A runaway engine exits instead of starving the machine |

Daemon **2.6.1** (Kitty 1.0.12): the builtin `researcher` specialist's
`tool_allow` gains `lean_web_find_document`. No route changed; API version
stays 2.

Added in daemon **2.7.0** (`/debate`). All additive; API version stays 2:

| Surface | Used for |
|---|---|
| `POST /api/chat/{id}/send` `debate: {panel: [provider ids]}` arms a panel for that turn only | A `/debate` turn (`bigtiny/debate.rs`); the panel is the Debate panel's seats, else the setups |
| specialist `host_policy: "caller"` + `call_specialist`'s `host` argument | The `debater`, seated by the moderator on a panel host; refused outside an armed turn or off the panel |
| a chosen host skips the subagent role and `subagent_model_deny`, keeps the health, tool and context gates, runs at its own default effort, never fails over (`host_pinned`) | Debate seats are picked for capability, which the denylist exists to steer delegates away from |
| `debate_order({personas, rounds})`; session metadata `debate_used` (sticky) offers it | A random speaking order per round from round 2; the tool list only grows (`prompt_determinism.md`) |
| `call_specialist`'s description no longer names `extractor` / `analyst` | Kitty retires both with disabled app copies (`bigtiny/kitty_specialists.rs`); other apps still have them |

Added in daemon **2.8.0** (Kitty 1.1.0, `/deepresearch`). All additive; API
version stays 2. **HISTORICAL:** the research rows below (and 2.8.1's) were
removed with the ledger in API 3; see "Cartridges" below. The approval
`revise` decision stays.

| Surface | Used for |
|---|---|
| `POST /api/chat/{id}/approve` `decision: "revise"` with `message`; `message` also explains a `reject`; `hitl_resolved` carries it in `reason` | The plan card's Revise and Reject (`bigtiny/stream.rs`, `lifecycle/app_events.rs`) |
| always-ask tools (`submit_research_plan`, `hitl.always_ask_tools`): every call pauses, beats rules, allow patterns, app auto-approval and delegate allow-lists, waits up to 24 h | Kitty never answers a research plan itself (`approvals::ALWAYS_ASK_TOOLS`) |
| `POST /api/research`, `GET /api/research/{id}`, `/entries`, `POST /api/research/{id}/cancel`, `GET /api/apps/me/research` | Starting a run from a `/deepresearch` turn, the progress card, Stop (`bigtiny/research.rs`) |
| `research_progress` on the app and chat streams (`research_id`, status in `content`, detail in `tool_args`) | `research://progress` for the progress card |
| in-process MCP server `research`, withheld from sessions without a research role | Registered by `bigtiny::mcp::ensure_builtin_servers` like `specialists` |

`/critique` (Kitty 1.1.1) needs no engine change: it arms the same per-turn
`debate.panel` as `/debate`, and its `critic` specialist is caller-hosted like
the `debater`. The engine's refusal outside an armed turn still names
`/debate`; Kitty never calls the critic outside one.

## Writing critique (`/critique`, Kitty 1.1.1) — **HISTORICAL**

Replaced by the `critique` cartridge (API 3, "Cartridges" below): the
playbook, the brief turn, the `critic` specialist and the author-context
setting are gone. Kept for what the old two-turn exchange did.

A two-turn exchange run by the chat's own model as the editor, with the
playbook from `plugins/kitty-critique` (shared with Bacon, no dependencies).

- **Turn 1, the brief** (`/critique [options] [instructions]`): the playbook
  rides as an inline document labelled `Critique playbook`. The editor reads
  the draft and proposes genre, reader, purpose, stage and the preservation
  lock, then stops. Not armed: nothing is delegated yet.
- **Turn 2, the run**: the user's next message. The webview sends it with
  `critique: "continue"` when the latest user turn carries the critique chip
  (`answersCritiqueBrief`), and Kitty arms the panel. Regenerate re-arms it
  when the user turn before the regenerated one was the `/critique` turn.
- **Options**, read from the start of the text: `genre=` op-ed, essay,
  academic, memo, proposal or other (or a bare genre word); `stage=` early,
  revising or polish; `factcheck`; `sketches=off`.
- **Delegation**: with specialists on (desktop) and at least one panel host
  (the Debate panel's seats, else the setups), each lens is a fresh `critic`
  delegate; the guides and any pasted draft are written to
  `<chat>/critique/` (guides under `guides/`, rewritten when they change).
  Otherwise the editor applies every lens itself and the guides are inlined:
  all of them while the genre is `auto`, else that genre's only.
- **Author context**: optional, Settings → Specialists → Writing critique
  (`config.critique.author_context`). Behavioural memory is not involved.

Daemon **2.8.1** (Kitty 1.1.2). Additive; API version stays 2:

| Surface | Used for |
|---|---|
| `research_progress` and `GET /api/research/{id}` carry `activity`: the step and its start, `last_activity_ms`, `stall_after_secs`, and the planners/researchers at work with their latest tool call | The progress card's worker rows, Watch links, "last activity" and stall warning |
| A researcher's findings are recorded as it reports; one progress event per report (`step.done` / `step.of`) | Counts that move during a wave |
| A note in the chat after each wave and the critique; events mark them `wave_done` / `critique_done` | The card reloads the chat once per milestone |
| Back-to-back plain assistant messages are joined when a chat's history is built | Chats with deep research notes and reports stay valid for every provider |
| A reply cut off at the output cap is continued in one message | (engine fix) |

Daemon **2.9.0** (Kitty 1.2.0). Additive; API version stays 2:

| Surface | Used for |
|---|---|
| `GET/PUT/DELETE /api/apps/me/learning-model` `{kind: auto \| chat \| provider, provider_id?, model?}` | Settings → Adaptive Pathway → Memory learning model; a provider choice is the `learning-model` card |
| `/api/apps/me/overnight` `idle_micro` (default on) | Short daytime passes when idle on mains power; daytime passes wait while CPU (50%+) or GPU (40%+) is busy |
| `memory_recall` turn event; `messages.memory_trace` (migration 035) | The Memory Inspector card on each turn, live and on resume |
| `/api/pathway/stats` adds `tested`, `contradicted`, `avg_confidence`, `staged {pending, sessions}`, `signals {kind: {engaged, total}}` | Adaptive Pathway health tiles and the (approximate) directive uptake pills |
| Stored memory blocks are re-emitted in place on later turns; only changed sections (pathway, memorabilia, counter-view) are added | Memory stays in the conversation and the prompt prefix stays cached |
| Pathway: one-offs staged 30 days and promoted on cross-chat corroboration or synthesis; contrary option for a relevant stance or preference every turn, fresh angle every third | (engine behaviour) |
| Memorabilia: claim vectors searched in SQL with their own mean and floor; keyword search re-ranks only, except rare names and codes; wrong-width vector index rebuilt and re-embedded | (engine behaviour) |

Daemon **2.9.1** (Kitty 1.2.1). No API change: a database repair writes the
rebuilt file out self-contained before swapping it in, so salvaged rows are
no longer left behind in its WAL (`plugins/db_recover.rs`).

Daemon **2.9.2** (Kitty 1.2.2). No API change: memory injects only when the
turn's best match clears a bar of twice the floor (pathway
`recall.inject_min` 0.20, memorabilia `recall_inject_min` 0.24); the standing
profile meets the ordinary floor; counter-views target only beliefs relevant
in their own right; memorabilia's claim channel starts 0.08 above the floor.

Daemon **2.9.3** (Kitty 1.2.3). No API change: tool arguments a model sends
as quoted numbers or booleans are coerced to the schema's type before
validation (`mcp::tools::coerce_tool_args`); memorabilia recall keys on the
message's topic, skips items the chat was already shown and shows only items
near the best match; pathway shows only beliefs close to the turn's best,
challenges stances only, and holds a task learned in another chat to the
inject bar.

Daemon **2.10.0** (Kitty 1.2.4). Additive, API version stays 2: `/tidy`'s
routes (`GET /api/apps/me/chats/stats`, `GET`/`POST /api/chat/{id}/tidy`,
`POST /api/chat/{id}/tidy/readable`) and the in-process `tidy` server
(`propose_tidy`, always-ask; `read_chats`, only refs the user allowed), both
withheld from chats that are not tidying.

Daemon **2.11.0** (Kitty 1.3.0). Additive, API version stays 2:

- `/schedule`: the in-process `schedule` server (`propose_schedule`,
  always-ask), withheld from every chat whose metadata has no
  `schedule_draft` key. The client sets that key through the existing
  `PATCH /api/chat/{id}/config`, creates the task with `POST /api/schedules`
  itself, and records it under `schedule_draft.saved` before answering
  `allow`, which is what the tool reports. An engine without the server makes
  `/schedule` refuse with the "engine is older" message.
- `/api/apps/me/summarizer-model` (GET/PUT/DELETE, table
  `app_summarizer_model`): which model an app's compaction and titles run on,
  `{kind: local | chat | provider, provider_id?, model?}`; no row is `local`.
  Read per call, like `/api/apps/me/learning-model`.
- The local summarizer runs on the LiteRT-LM runtime the engine already
  loaded for embeddings (`litert/lm_generator.rs`), not `litert-lm-rust`:
  per-model profiles (LFM3: thinking off, schema-constrained JSON with closed
  objects), the summarizer built whenever `litert-embed` is on.
  `BIGTINY_LITERT__SUMMARIZER_MODEL_PATH` may now name LFM3
  (`LFM3-1.7B_int8_32k_fp16.litertlm`); Gemma 4 E2B still loads.
- Compaction: control characters inside JSON strings are escaped before
  parsing, slot values the chunk does not support (invented identifiers,
  paraphrased artifacts, leaked reasoning) are dropped before the merge, and
  the slot schema carries `maxLength` / `maxItems` / `maxProperties` limits.

Kitty 1.3.0 always sends `BIGTINY_SUMMARIZER__ENABLED=true`. It used to send
`false` whenever the local model was off or missing, which the engine reads
as "do not compact at all": Android, and any desktop without the model, never
compacted.

Daemon **2.12.0** (Kitty 1.4.0). Additive, API version stays 2: `/ssh`'s
in-process `ssh` server (`ssh_inspect`, `propose_ssh_plan`, `run_ssh_script`,
all three in `ALWAYS_ASK_TOOLS` so they always pause), withheld from every
chat whose metadata has no `ssh_draft` key. The engine connects to nothing:
the client sets `ssh_draft: {host, started_at}` through the existing
`PATCH /api/chat/{id}/config`, runs what each call asks for itself, and
records the result under a top-level `ssh_result:<16 hex of SHA-256 of the
command or script>` key before answering `allow`; the tool reports that
result and removes the key. An engine without the server makes `/ssh` refuse
with the "engine is older" message.

Daemon **2.13.0** (Kitty 1.5.2). Additive, API version stays 2:
`GET`/`POST /api/memorabilia/migration` report and start moving a store built
under an earlier embedding model (EmbeddingGemma 1) into the live space
(`BigTinyV2/API.md`). Kitty 1.5.2 offers it in a hub banner, "Do it now" or
"Ask again in 2 hours", with the engine's estimate, then shows progress; on
an older engine the route is missing and the banner never shows. Memorabilia
recall in this engine: the overnight pass migrates the same rows; a claim no
longer borrows its chunk's score above its own; recall's queries are planned
with statistics (median 1.4 s → 0.47 s on a 9,000-claim store); one-off
lookups are stored as transient (`MEMORABILIA_RELEVANCE_PLAN.md`, F6–F9).

Daemon **2.12.2** (Kitty 1.5.1). A fix, API version stays 2: a
`request_more_steps` call at a step-budget checkpoint is answered in-process
with a synthetic tool result, so the transcript keeps a valid
`assistant(tool_calls) -> tool(result)` exchange. It used to be stripped
without a result, leaving a bare trailing assistant message that a provider
rejected or read as finished, which ended the turn. A checkpoint that bounced
other calls back still offers `request_more_steps` on the next step.

Daemon **2.12.1** (Kitty 1.5.0). A fix, API version stays 2: the
OpenAI-compatible provider adds `/v1` to a base URL only when its path does
not already end in a version segment (`api_root`). `{base}/v1/chat/completions`
is unchanged for every base that worked before; a versioned base such as Z.ai's
`https://api.z.ai/api/paas/v4` is now the API root as given, where it used to
become `…/v4/v1/chat/completions`. Kitty 1.5.0 offers Z.ai in Add provider and
relies on this; on an older engine a Z.ai card lists its models but cannot chat.

Also additive: a fourth schedule kind, `calendar`: `cron` holds a 5-field
crontab rule evaluated in the daemon's local time (`croner`), driven like the
timer kinds from a persisted `next_run_at`, so it keeps its clock time across
a daylight-saving change and a run missed while the daemon was down is caught
up once (the `cron` kind stays UTC and unreplayed). `PATCH /api/schedules/{id}`
takes `"reschedule": true` to move an `interval` schedule to a new
`first_run_at` (without it an unchanged repeat keeps its next run). The
`schedule` server gains `propose_schedule_change` (always-ask), whose result
is the client's record under the marker's `changed` key, read and removed;
`propose_schedule`'s `repeat` may be `{"cron": ...}` and its `first_run` is
optional with one.

## Cartridges (`/critique`, `/deepresearch`) — engine API version 3

Branch `bigtinyv3`. Kitty refuses an engine older than API version 3. A
cartridge is a command the engine runs from a definition
(`BigTinyV2/cartridges/<id>/`, `docs/CARTRIDGES.md`), reproducing the
Harness's tested conditions (`docs/HARNESS_ADOPTION_PLAN.md` §1). Breaking:

| Surface | Used for |
|---|---|
| `GET /api/cartridges` (command name, hint, `input`, variants with their `when`, triggers and each stage's tools) | The composer's command list and hint; the card's other-variant buttons and Brave notice |
| `POST /api/chat/{id}/cartridge` `{command, text, documents, variant?, message?}` → the run; 404 unknown command, 400 unknown variant or no draft, 409 busy or `missing_tools` | `start_cartridge` (`bigtiny/cartridges.rs`). `message` is the turn Kitty composed (`turn_text::compose`), stored as the chat's user message |
| `POST /api/cartridge-runs/{id}/rerun` `{variant?}`: the same request and documents as a new run | "Run as multishot / with fact-checking", Regenerate on a deliverable |
| `GET /api/chat/{id}/cartridge-runs`, `GET /api/cartridge-runs/{id}`, `POST .../cancel` | The card on opening a chat; Stop |
| `cartridge_progress` on the app and chat streams (`run_id`, status in `content`, the run in `run`, with `current.started_ms` / `last_activity_ms`) | `cartridge://progress` for the card; Android's foreground service while a run goes |
| The decider's `cartridge_variant` use and `cartridge_variant_min` threshold | Settings → Helper Models → Decision model: run the other variant when the request asks for it without a trigger word |
| Removed: `/api/research*`, `research_progress`, the `research` in-process MCP server, `submit_research_plan` (migration 040 notes runs still going in their chats) | `bigtiny::mcp::RETIRED_BUILTINS` drops the server's row |
| The built-in `researcher` may call every reader the scraper's hints name (`BUILTIN_VERSION` 2) | Delegates read the PDFs and documents they download |
| `GET /api/chat/{id}/stream?from=now`: the step under way's text so far, then live; a cartridge stage's turn keeps its text | Watch on the card: the window reads the stage's transcript, then follows it (`attach_session_stream`, also a specialist's Watch) |
| A run's unnamed chat is titled from the cartridge, request and first document; `session_title` on the app stream | The chat list names a run's chat like any other |

Kitty deletes its own `critic` specialist once (`kitty_specialists.rs`) and
no longer has `config.critique`.

## Ollama — **HISTORICAL, no longer a dependency**

Kitty managed an Ollama process through Phase 2a. Phase 2b removed it
entirely: there is no detection, no install, no spawn, no supervision, and no
`/api/pull`. Local inference is **LiteRT** linked into the BigTiny daemon
(embeddings on both platforms, compaction summarization on Windows only; there
is no local chat), and
models arrive through the HuggingFace downloader (`src-tauri/src/models/`).

What survives is one thing only: `provider_type: "ollama"` as a **remote**
endpoint dialect, for a server the user runs themselves. That dialect surface
is `provider/sampling.rs`, `openai_compat.rs`'s `top_k`/`min_p` wire gate,
`bigtiny/providers.rs`'s `provider_dialect`, and `ProviderForm`'s matching
fields — not a process lifecycle. Do not re-add one.

Retained for the record: the version this was verified against was **0.31.1**
(`GET /api/version`), and the endpoints used were `GET /api/version`,
`GET /api/tags`, `POST /api/pull` (NDJSON), `DELETE /api/delete`.

## Windows Copilot app (REMOVED — UX-simplification pass)

The hardware Copilot-key hook (`copilot.rs`, the `use_copilot_key` config field,
and the `WH_KEYBOARD_LL` chord-swallow described below) was removed by owner
decision during the UX-simplification pass — one low-level global keyboard
hook was judged not worth the complexity/risk versus a configurable hotkey,
which already does the same summon job. The section below is kept for
historical context only; none of it reflects current code.

## Windows Copilot app (Round-2 item 2 — best-effort close after swallowing the chord)

- **Appx package:** `Microsoft.Copilot`, PackageFamilyName
  `Microsoft.Copilot_8wekyb3d8bbwe` (verified on this machine 2026-07-05).
- **Process name(s):** `mscopilot.exe` (several instances seen); also `M365Copilot`
  (the Microsoft 365 Copilot app — a *different* thing, don't target it).
- **Window class:** _not yet captured_ — no Copilot window was visible during the
  probe, so its top-level window class/title is TBD. Capture it live (e.g. with
  `EnumWindows` + `GetClassName` while a Copilot window is open) before wiring the
  defense-in-depth close in `copilot.rs`; the mitigation is best-effort and must
  not block on getting this exactly right (some OEM Copilot keys are handled by
  Windows below the `WH_KEYBOARD_LL` layer and can't be fully intercepted).

## File-writing tool names (Phase 4 artifacts heuristic)

- **Two qualifying signals (Round-5, broadened):** the `deriveArtifact`
  heuristic in `chatStore.ts` now treats a tool call as an artifact producer if
  **either** (a) its title/toolName matches a write verb
  (`text_editor | write | create | edit | str_replace | insert | append | save |
  export | output | generate`) **or** (b) the output path it exposes ends in a
  recognized artifact extension (`csv/tsv/xlsx/xlsm/doc(x)/ppt(x)/md/markdown/
  json/jsonl/yaml/py/txt/html/xml/pdf/rtf/odt/ods/odp/ipynb/sql/toml`). The path
  still comes from `rawInput.path` (also `file_path`, or `paths[0]`). Explicit
  reads carrying a path (`rawInput.command` ∈ `view/read/list/open/cat/show/
  inspect/search/find/glob/grep`) are excluded — this also fixed a latent false
  positive where a plain `text_editor` "view" registered as a bogus artifact.
  Heuristic still errs toward false negatives, never fabricates (CLAUDE.md).

## Where files land — session cwd vs. goose's default (Round-5)

- **The per-chat working directory is honored.** Kitty passes each session's cwd
  (`Documents/Kitty/chats/<id>/`, from `resolve_cwd`) to `session/new`, and goose
  respects it: probed live (2026-07-06) `echo %CD%` from the shell tool returned
  the exact chat folder, and a relative-path `text_editor` write (`notes.txt`)
  landed there. So relative writes go to the right place per chat.
- **But the model tends to use goose's absolute default for some outputs.**
  goose's built-in default working directory is `~/Documents/Goose`; when asked
  to "export a docx," the model was writing to an absolute `~/Documents/Goose/…`
  path instead of a relative one, so exports piled up there. That's a model/goose
  behavior, not a Kitty cwd bug (the cwd is already correct).
- **Mitigation (soft nudge):** `goosed_env()` sets `GOOSE_MOIM_MESSAGE_TEXT`
  (consumed by goose's bundled `tom` / "Top Of Mind" platform extension, which
  injects it into every turn) instructing the model to save files into the
  current working directory using relative paths, not an absolute
  `~/Documents/Goose` path. Confirmed live the model receives it (quoted the text
  back verbatim) and chose a relative path afterward. It's a prompt-level nudge,
  not a hard guarantee — a model can still ignore it and write elsewhere.

## Artifact writes by provider — Round-5 diagnosis

- **Kitty imposes no restriction on what a provider can write.** There is no
  trust/tier gate on tool execution anywhere in this codebase; `is_trusted` /
  `NetworkTier` only drive UI (badges, the untrusted-attach warning). goosed
  executes tools; Kitty neither sandboxes nor filters them by file type.
- **File-writing tools are always available.** Probed live (2026-07-06): a fresh
  `session/new` already has the `developer` platform extension enabled
  ("Write and edit files, and execute shell commands") in addition to the
  `computercontroller` builtin Kitty force-adds. So `text_editor` (text writes)
  and `shell` are present in every session with no extra wiring — Kitty does
  **not** need to force-add `developer`.
- **Text formats work and appear in the Artifacts pane** (csv, md, json, py,
  txt, html, etc.): the model writes them via `developer`'s `text_editor`, whose
  tool call exposes `rawInput.path`, so `deriveArtifact` detects them.
- **Binary Office formats (xlsx/docx/pptx) are a goosed-environment concern,
  outside Kitty's control:** `text_editor` only writes text, so the model must
  generate these via `shell` running Python (`openpyxl` / `python-docx` /
  `python-pptx`). If those libraries aren't present in the environment goosed's
  shell runs in, the write fails — nothing Kitty can fix client-side. A
  shell-executed write's tool call is `{command: "..."}` with no structured
  `path`, so `deriveArtifact`'s tool-metadata derivation still misses it — but
  (Round-7 item 5) the Artifacts pane also disk-scans the session's working
  directory (`refreshArtifactsFromDisk`/`list_directory`), so a successful
  shell-produced binary now does surface there, just via the disk scan rather
  than the tool-call path.
- **Chat ("thought-partner") mode allows tools, scoped to the chat folder
  (Round-5, owner decision — supersedes Round-4's blanket auto-reject; made
  tri-state in Round-7 item 3):** chat mode still forces `approve` so every
  tool call surfaces as a permission request `decideChatApproval`
  (`stores/chat/approvalUtils.ts`) decides. It returns one of three
  decisions — `allow`/`reject`/`prompt` — not just a boolean: a path-based file
  op resolving inside the session's cwd (the `Documents/Kitty/chats/<id>/`
  folder) is `allow`; one resolving outside it, or a shell command matching
  `isSecuritySensitiveCommand` (ssh/scp/sudo/`rm -rf`/chmod/curl -o/etc.), is
  `prompt` — queued to `pendingApprovals` for the user to decide, same as
  agentic mode, rather than auto-rejected outright; anything else (notably most
  `shell` calls, which is how docx/xlsx get produced via Python) is `allow` and
  runs with cwd = the chat folder. **Soft boundary, not a sandbox:** shell isn't
  confined, so a command could still reach outside the folder; the path check
  and sensitive-command check only hard-confine what Kitty can actually
  inspect. This is what lets a thought-partner-mode session export a docx
  (which previously hit "Tool use is off in chat mode — declined") while still
  surfacing a human decision point for genuinely risky commands instead of
  silently running them.

## Wizard redesign: local-vs-API-key fork, `ollama_enabled` (2026-07-11)

- **The wizard's first screen now forks**: "Run models on this computer"
  (existing Detect/Configure/First-model flow, Ollama+Goose auto-install) vs.
  "Use my own API key" (new step reusing `Providers.tsx`'s save/activate
  infra — Anthropic/OpenAI/OpenRouter/Custom, base URLs from the shared
  `src/lib/provider_defaults.ts`). First-party API-key providers created this
  way are marked `is_trusted: true` immediately (owner decision — no scary
  ⚠ badge for a key the user just pasted on purpose); `custom_openai` stays
  untrusted by default, same as adding one from Settings.
- **`Config.ollama_enabled`** (default `true`, so pre-existing installs are
  unaffected): set explicitly by the wizard's fork. `false` hides Settings →
  "Ollama Models" and the "Ollama" option in Add Provider's type picker, and
  `start_stack`/`compute_status` (`config::providers::requires_local_ollama`)
  stop trying to reach Ollama at all. Settings → Advanced has an "Enable &
  install Ollama" action that flips it back on and runs the same install path
  the wizard uses.
- **`validate_setup` command** (`src-tauri/src/commands/setup.rs`) is the
  single source of truth for "is this setup actually ready to chat" — checks
  the active provider has a model (and, for remote types, a stored key) plus
  a fresh `compute_status`. Powers the wizard's Done-step summary and its
  soft Finish-anyway gate (never a hard block), and Setup & Repair's re-check.
- **Adaptive Pathway auto-install (near-term bridge):** the wizard now
  attempts a best-effort `pip install adaptive-pathway[sidecar]` if the
  console scripts aren't already resolvable (`wizard::install_adaptive_pathway`).
  Failure is non-fatal — the extension just stays `Down`, same graceful
  degradation as always, with a manual retry in Settings → Advanced. The
  real, owner-specified target is bundling a standalone sidecar executable as
  a Tauri `externalBin` sidecar (no Python dependency at all) — not yet
  built; this pip-based path is an explicit bridge until that lands.

## Reasoning-capable models (Phase 10 `src/lib/reasoning_models.ts`)

- **Name patterns → supports-reasoning:** `think` (lfm2.5-thinking, *-thinking),
  `reason`, `deepseek-r1`, `qwq`, `magistral`, OpenAI `o1/o3/o4`, bare `r1`.
- This table only drives the *predictive* thinking indicator. The reasoning panel
  is **content-driven** (shown whenever a model actually emits `agent_thought_chunk`),
  so models that reason but don't match a pattern (e.g. `gemma4:e2b`, which emits
  thoughts here) still get a panel. ACP surfaces reasoning as a distinct
  `agent_thought_chunk` — no `<think>` tag splitting needed.
- **Rust port**: `plugins/bigtiny_rust/src/agent/reasoning_models.rs`, same pattern
  table, same "re-verify on model updates" caveat. Two independent copies (this file
  is the frontend's) is an accepted duplication-drift risk — see that module's doc
  comment.

## Thought-seeding assistant-prefill support (adaptive-pathway behavioral memory)

- `Provider::supports_assistant_prefill` (`plugins/bigtiny_rust/src/provider/base.rs`)
  gates whether the pathway engine's per-turn recall is seeded as a trailing
  `<think>` assistant-turn prefill (`PathwayEngine::recall_thought_seed`) instead of
  the default `[Working assumptions about you]` system-block injection.
- **Anthropic**: `true` unconditionally — the Messages API's trailing-assistant-
  message continuation is documented, protocol-native behavior, not something that
  needs per-deployment verification.
- **OpenAI-compatible (Ollama, OpenRouter, custom endpoints)**: `false` by default,
  gated behind `ProviderConfig::experimental_prefill` (an explicit per-provider
  opt-in, same pattern as the `remote`-tier "I understand" warning). Whether a
  trailing partial assistant message actually continues generation — versus
  erroring, or the server silently starting a fresh turn and ignoring it — depends
  on the specific server/chat-template combination and is **not** part of the
  OpenAI chat-completions spec. **Not yet verified against the pinned Ollama
  version** (see the top of this file) for any model. Before flipping this default
  on for Ollama: pull a reasoning-capable model (e.g. a `-thinking` variant),
  enable `experimental_prefill` for that provider, start a session, and confirm in
  the transcript that the seeded `<think>` content is actually continued from
  (not echoed back, not answered as a fresh user turn, and no raw `<think>` tag
  leaking into the visible reply) — then record the verified model/version
  combination here.

## Behavioral-memory recall framing (adaptive-pathway)

Both render paths — the `[Working assumptions about you]` system block
(`antisycophancy::render_block`, what local Ollama actually sees) and the
`<think>` thought seed (`recall::render_reflection_block`, Anthropic-only
today per the section above) — deliberately frame recalled beliefs as a
*provisional prior to test the current request against*, never as a profile
to conform to. This is a behavioral contract, not styling:

- The seed template previously ended "I'll let that inform my tone without
  stating it outright" — a conformity instruction — and rendered only the
  fact list, dropping `[Worth testing this turn]` / `[Where I'm unsure]` /
  `[Check yourself]`. That made the seeded path strictly *more* sycophantic
  than the block it replaces. `PathwayEngine::turn_signals` is now shared by
  both paths so they cannot diverge on which signals they carry.
- `tests/recall_engine.rs::neither_render_path_tells_the_model_to_conform`
  and `::the_thought_seed_carries_the_same_signals_as_the_system_block` fail
  the build if either property regresses.
- Section header strings are load-bearing:
  `recall::truncation_order()` drops sections by `starts_with` on them.
  Renaming a header without updating that list silently disables the
  350-token truncation path.
- Two sections exist to put views other than the user's in front of the model
  (Phase 3): `[In tension]` shows both sides of an open contradiction between
  beliefs (contradictions used to just halve a belief's weight, hiding the
  tension), and `[Worth challenging]` gives the top selected **stance** belief,
  never a preference, for the strongest honest case against it. Since 3.1.2
  both ask for a sentence only where it would change the answer: told to "name
  the tension" and to give the counter-argument "plainly labelled", models
  added sections on beliefs that had nothing to do with the request. A tension
  needs a stance or preference on one side, both sides relevant to the message,
  and ten turns since the chat last saw it.
- Beliefs holding an email address, username, password or phone, account or ID
  number are neither learned nor recalled (`privacy.rs`).
  When Memorabilia holds a claim disputing that stance, the engine adds it as
  `[A documented counter-view]` with its citation. Truncation drops, in order:
  `[Check yourself]`, `[Worth testing this turn]`, `[Where I'm unsure]`,
  `[Worth challenging]`, `[In tension]`, then the assumptions.
- `[Worth testing this turn]` is asked only for a belief selected this turn and
  at most once per chat, and asks the model to check the assumption where it
  naturally bears on the turn (it used to say "try the opposite"). The next
  extraction pass judges it (`test_results`): confirmed beliefs become
  `tested`; refuted ones lose confidence.

## Internal plugins & build tooling (`plugins/`)

- **Python:** 3.11 (matches the `.pyc` cache tags already present in the
  vendored Adaptive Pathway source — re-verify against whatever interpreter
  actually runs `plugins/build.py` at release time).
- **PyInstaller:** installed on demand by `plugins/build.py`
  (`pip install pyinstaller`, no version pinned yet — pin here once a
  specific version is confirmed to freeze both plugins cleanly).
- **Adaptive Pathway** (`plugins/adaptive-pathway/`): freezes the `sidecar`
  extra only (fastapi/uvicorn/numpy/aiosqlite/sqlalchemy/pyyaml/mmh3) — the
  `full` extras (onnxruntime/hdbscan/bertopic) are excluded from the frozen
  binary since Kitty doesn't surface the clustering/topic features that need
  them; revisit if that changes.
- **replacement-mcp** (`plugins/replacement-mcp/`): freezes `lean_mcp.py`'s
  `main()` — deps: fastmcp, httpx, trafilatura, ddgs, openpyxl,
  python-docx, pypdf, pyyaml (see `plugins/replacement-mcp/pyproject.toml`).
  The search dep is **`ddgs` (>=9.0), not `duckduckgo-search`** — the latter
  was renamed, and its last releases (8.x) return zero results for every
  query against DuckDuckGo's current backend, which surfaced in chat as
  `lean_fallback_web_search` reporting "No results found" no matter what was
  asked. Verified working on ddgs 9.11.3; the API (`DDGS().text(query,
  max_results=…)` → `title`/`href`/`body`) is unchanged from 8.x.
- Both freeze to `src-tauri/binaries/<name>-x86_64-pc-windows-msvc.exe` and
  are declared in `src-tauri/tauri.conf.json`'s `bundle.externalBin`. The
  committed files at that path are **empty placeholders** (satisfy Tauri's
  build-time existence check for local `cargo build`) until
  `python plugins/build.py` overwrites them with real frozen executables —
  see `src-tauri/binaries/README.md`.

## Agent-loop behaviour changes (2026-09-12)

### Transient provider errors are now retried

`agent.fallback.enabled` used to gate **both** retrying the provider you chose
and failing over to a different one, and it defaults to `false` — so
`max_attempts` was 1 and any transient error (reset connection, 502, gateway
timeout, 429) ended the whole turn on the first try. The classification
(`ProviderError::is_retryable`), the jittered backoff and the `Retry-After`
floor were all already correct; only the attempt budget was missing.

The two are now separate:

- **Retry on the same provider** is always on (`fallback.max_retries + 1`
  attempts, default 3 total).
- **Failover to a different provider** still requires `fallback.enabled`. It
  sends the conversation somewhere the user did not choose for this turn, on
  another set of credentials, so it stays opt-in — `agent/loop_.rs` skips the
  re-resolution entirely when it is off, rather than letting the router hand
  back a different id.

Found while investigating an Alibaba `maas.aliyuncs.com/compatible-mode/v1`
endpoint that intermittently refused connections.

### The tool-call loop guard is a nudge, not a block

Kitty's frontend used to count identical tool calls within a turn and
**decline the fifth** (`TOOL_LOOP_THRESHOLD` in `src/stores/chat/loopGuards.ts`,
now removed along with `countToolCall`/`trackToolAlternation`).

That stopped being a loop detector once the lean readers and writers went
paged. `lean_file_read`, `lean_pdf_read_text` and `lean_doc_read_chunk` are
*designed* to be called once per window, so reading a long document end to end
is a legitimate run of a dozen identical-looking calls — and the guard cut it
off mid-document. It also only ever ran for calls that paused for approval, so
an auto-approved tool could repeat freely while an approved one could not.

Replaced by `REPEAT_TOOL_NUDGE_AFTER` in
`BigTinyV2/daemon/src/agent/loop_.rs`: after that many consecutive steps
calling one tool, a short note is appended to the tool result asking the model
to check whether the results already answer the question (and pointing at
`lean_doc_search`), while explicitly saying it may continue if it genuinely
needs the next chunk. It is in the daemon rather than the frontend because
every call passes through there, approved or not, and because the model is the
only party that can tell "still paging" from "stuck".

## Scraped search engines — verified surface (2026-09-11)

`kitty-web` scrapes two engines. Neither is a versioned API, so this records
what was actually observed rather than what is documented anywhere.

### DuckDuckGo — `https://html.duckduckgo.com/html/` (POST `q`, `kl=wt-wt`)

- **Challenges under concurrent load, probabilistically.** Six sequential
  queries with no delay returned three real pages and three challenges; a
  six-way parallel run later returned challenges for *all six*. The challenge
  persists for a while after the burst stops — an IP that has been hammered
  keeps getting refused for minutes.
- **The challenge is served with `HTTP 202`**, not an error status, so
  `StatusCode::is_success()` accepts it. This is the whole reason
  `classify_scrape_status` gates on a literal `200`.
- Challenge page markers: `anomaly.js`, `cc=botnet`, `challenge-form`, and the
  visible string "Unfortunately, bots use DuckDuckGo too." `ddg_challenge_marker`
  checks the first three, **only for a response that parsed to zero results** —
  so it can never demote a working page.
- Results markup unchanged: `div.result` / `div.web-result`, `a.result__a`,
  `a.result__snippet`, with hrefs wrapped as `//duckduckgo.com/l/?uddg=<encoded>`.
- `lite.duckduckgo.com/lite/` is challenged identically — not an alternative.
  The internal JSON endpoint `links.duckduckgo.com/d.js` returns an `is506`
  block signal rather than results, so it is not a bypass either.

### Bing — `https://www.bing.com/search` (GET `q`, `setlang=en`)

- No challenge observed, including during the parallel runs where DuckDuckGo
  refused every request.
- Markup: `li.b_algo` containers; title in `h2 a[href]`; snippet in
  `.b_caption p.b_lineclamp2`; display URL in `cite`. Ads carry `b_ad` in the
  container class.
- **Result URLs are wrapped**: `https://www.bing.com/ck/a?…&u=a1<base64url>`.
  The `a1` prefix is a format tag; strip it and base64url-decode (no padding)
  for the real target. `unwrap_bing_redirect` falls back to the wrapper URL,
  and the domain to `<cite>`, when the payload doesn't decode.
- **There is no keyed alternative.** Microsoft retired the standalone Bing
  Search API, so this engine is scrape-only — verify before assuming an API
  route exists.

### Firecrawl — `POST https://api.firecrawl.dev/v2/search` (verified 2026-12-15)

- Body `{query, limit, country?, tbs?, timeout}`; results in `data.web[]` as
  `{url, title, description, position}`, no date. No language parameter.
  `tbs` takes `qdr:d|w|m|y` and `cdr:1,cd_min:MM/DD/YYYY,cd_max:MM/DD/YYYY`.
- **No key needed.** Key-free calls are capped per address per day
  (requests and credits; the numbers are not published) and answer 429 past
  it; the counters reset at 00:00 UTC. kitty-web asks for at most 5 results
  key-free (2 credits) and pauses Firecrawl on a 429.
- With `Authorization: Bearer fc-…`: 401 bad key, 402 out of credits, 429 per
  minute (10/min on the free plan). A key is checked with
  `GET /v2/team/credit-usage`, which costs nothing (401 for a bad key).
- Ten ordinary queries, 2026-12-15: all on topic, 0.8-1.8 s.

### Wikipedia — `GET https://{lang}.wikipedia.org/w/api.php?action=query&list=search` (verified 2026-12-15)

- `srsearch`, `srlimit`, `srprop=snippet`, `format=json`, `formatversion=2`;
  results in `query.search[]` as `{title, snippet}` with `<span>`-marked
  matches.
- **Rate limits are per minute and depend on the user agent** (Wikimedia
  APIs/Rate_limits, "new in 2026"): 10 a minute for a client identified only
  by its address, 200 with a compliant user agent, which must carry contact
  details (a website or an email address). A 429 came back after about a
  dozen searches in a minute from the bare user agent. The contact is the
  user's to give: Settings → MCP servers → Contact for Wikipedia
  (`Config::web_contact`, passed as `KITTY_WEB_CONTACT`) adds it as
  `kitty-web/<ver> (Kitty desktop assistant; web search tool; <contact>)`,
  and without it the comment carries no contact. kitty-web pauses Wikipedia
  on a 429 for its `Retry-After` (5 s to 10 min).

### Engines evaluated and rejected

Mojeek (captcha), Ecosia (HTTP 403), `search.brave.com` HTML (connection
refused), Startpage (no result markup without JS), Stract (404), and four
public SearXNG instances (JSON format disabled / 429 / 403 / bot-wall).
Marginalia's key-free API (`api.marginalia.nu/public/search/{q}`) works and
needs no key, but its index is small and long-tail-only and its results are
**CC-BY-NC-SA 4.0** — a non-commercial licence not worth taking on.

Re-tested 2026-12-15 from an address DuckDuckGo had stopped answering:
Yandex (JavaScript verification page), Google (JavaScript-only page),
Startpage (Anubis proof-of-work check), Qwant (403), Ecosia (403),
`search.brave.com` (connection reset), Yahoo (500), Mojeek (captcha), and
Marginalia's public key (timed out on 3 of 4 queries). In plain headless Edge,
only Google answered; Yandex, Brave, Startpage and DuckDuckGo still refused
it, and getting past them would mean disguising the browser. Paid APIs worth
knowing: Tavily and Exa (free monthly allowances with an account), Serper
(Google results, cheapest per search), Kagi ($12 per 1,000, no free tier).
Google's Custom Search API closes to everyone on 2027-01-01 and Bing's
Search API was retired in August 2025.

### Pacing

`plugins/kitty-web/src/ratelimit.rs` spaces requests process-wide — 800ms for
DuckDuckGo, 600ms for Bing, 2 back-to-back after idle, queue refused past 20s.
Process-wide is the correct scope because BigTiny holds one `kitty-web` client
for the whole daemon (`MCPServerManager::servers`), so the main agent and every
`call_specialist` delegate share it.

## `lean_web_search` merge — `brave_mcp_search` + `lean_fallback_web_search` retired

- `brave_mcp_search` (Rust, `kitty-tools`, gated on `BRAVE_API_KEY`) and
  `lean_fallback_web_search` (Python, `kitty-docs-web`, DuckDuckGo via
  `ddgs`) are both retired, replaced by one merged, count-tiered tool pair —
  `lean_web_search` / `lean_web_search_read_chunk` — hosted in
  `kitty-docs-web` (Python). The tool no longer requires the model to choose
  an engine: `count <= 5` (default) tries Brave first if configured, falling
  back to DuckDuckGo only on Brave failure; `6 <= count <= 10` queries both
  engines concurrently for broader coverage; `count > 10` does the same
  dual-engine fetch but offloads the full result set to a temp file and
  returns a compact, deterministic keyword index (frequency-based, not LSA —
  no ranking dependency needed at this scale) instead of full detail —
  `lean_web_search_read_chunk` fetches full detail for chosen ids afterward.
- **Hosting moved from Rust to Python**: DuckDuckGo has no Rust crate
  equivalent (the alternative was hand-rolling and maintaining an HTML
  scraper against DuckDuckGo's lite endpoint), while Brave's call is a
  plain JSON GET — trivial to host in Python alongside `ddgs` instead. So
  `kitty-tools` loses its network surface entirely (dropped the `reqwest`/
  `url`/`rand` dependencies, now purely local-machine tools + viz), and
  `src-tauri/src/bigtiny/mcp.rs`'s `BRAVE_API_KEY` env-var wiring moved from
  the `kitty-tools` upsert block to the `kitty-docs-web` upsert block.
- **Expected fallout, not a regression:** renaming/removing these two tool
  names resets adaptive-pathway's learned Thompson-bandit routing state for
  them (it hashes the literal tool-name string — see
  `plugins/kitty-tools/tests/protocol.rs`'s header note). Both new tool
  names start cold.
- The new DDG path must not reproduce `lean_fallback_web_search`'s known
  "No results found" failure mode noted above (the `ddgs` 8.x→9.x rename);
  it's covered by fixture/mock-based tests in
  `plugins/kitty-docs-web/tests/test_web_search.py`, never live network.

## Visualization tools rebuilt — static clipart replaced, `generate_accessible_chart` added

- **Root cause fixed:** three of the four `generate_accessible_svg`
  `diagram_type`s (`flowchart`, `swimlane`, `journey_map`) were `include_str!`
  static `.svg` assets customized only by a `title`/`description`
  `str::replace` — the node text (an HTTP-auth flow, an e-commerce checkout, a
  SaaS onboarding funnel) never reflected the caller's actual input. The Rust
  port had also dropped every per-field JSON-Schema description the Python
  original (`plugins/visualizations/visualizations.py`) carried, leaving only
  `diagram_type` documented. Together these meant a 27B local model could not
  produce anything but generic output from these tools.
- **Rebuilt as genuinely data-driven layouts** in
  `plugins/kitty-tools/src/tools/viz/layout/`: `single_lane` (row-wrapping
  instead of the old fixed 880px-wide viewBox, which silently clipped past
  ~5 steps), `flowchart` (layered-DAG via longest-path-from-roots + a
  barycenter-ish ordering sweep, branches/merges, YES/NO tags on decision
  edges), `tree` (new `diagram_type` — Reingold-Tilford-lite), `swimlane`
  (lanes from the caller's `lane` values), `journey_map` (bands composed
  from whichever of `subtitle`/`sentiment`/`pain` are actually present). All
  five share one node-sizing/wrapping engine (`layout::size_node`, backed by
  a static Helvetica advance-width table — no embedded font — in `text.rs`)
  so a long label wraps and the canvas grows instead of clipping.
  `assets/{flowchart,swimlane,journey_map}.svg` were deleted.
- **New tool: `generate_accessible_chart`** (`bar`/`horizontal_bar`/`line`/
  `grouped_bar`), the crate's first chart capability — series differentiated
  by fill pattern/dash style rather than color alone (grayscale/color-blind
  accessible), with a hidden `<table class="sr-only">` alongside the SVG for
  screen readers. Starts cold in adaptive-pathway's Thompson bandit, same
  accepted cost as the `lean_web_search` merge above —
  `generate_accessible_table`/`generate_accessible_svg` keep their existing
  names and bandit state.
- **Schema rewritten for a small model's benefit:** every field across
  `AccessibleTableRequest`/`AccessibleSvgRequest`/`AccessibleChartRequest`
  now carries a description; `diagram_type`/`chart_type`/step `type` are real
  Rust enums kept intentionally **undocumented per-variant** (a doc comment
  on an enum *variant* flips schemars 1.x from a flat
  `{"type":"string","enum":[...]}` to `oneOf`-of-`const`, which
  llama.cpp/Ollama grammar-constrained decoding handles far less reliably —
  `tests/schema.rs` asserts the flat form so this can't regress silently);
  each tool description carries a compact worked-example JSON call.
  `steps`/`categories`/`series` are now required with no silent fallback —
  the old `single_lane` behavior of substituting a canned "Ingest Data" demo
  pipeline whenever `steps` was omitted is gone.
- **Escaping**: all user text now reaches SVG/HTML only through
  `render::svg`/`render::table`'s escaping primitives, replacing the crate's
  prior "unescaped, bounded by the sandboxed iframe's opaque origin" policy.
  Also fixed a real bug in the old two-step
  `.replace("__TITLE__",t).replace("__BODY__",b)` template substitution: a
  title containing the literal text `__BODY__` would get re-scanned and
  spliced with the body content. `escape::render_template` does a single
  pass over the template instead.

## Figures render inline, themed (replaces the iframe)

- **Envelope**: `render_config` is now `{target: "inline", kind, title}` and
  `html_payload` is a `<figure class="viz viz-{kind}">` *fragment* (caption +
  SVG or table), a few KB, where it was a whole HTML document of ~60 KB with a
  baked palette and a resize script. Kitty still renders the old
  `target: "iframe"` documents held by saved chats, through the same path
  (`parseVizPayload`, `sanitizeViz`).
- **Why**: the sandboxed iframe was the cause of both standing complaints. Its
  height came from a postMessage handshake that raced the SVG's layout
  (frames too short, or of no height), and a frame cannot inherit the theme.
  Mounted in a shadow root in the chat, a figure needs no sizing step — the
  SVG carries its natural `width`/`height` and is scaled down, never up, to
  the column — and takes its colours from the theme's custom properties.
- **Sanitizing** is now Kitty's job (`dompurify`, `src/lib/viz.ts`): scripts,
  links, embeds, forms, `foreignObject`, `use` and SMIL are forbidden; only
  Mermaid may keep a stylesheet, and not one that references anything outside
  the fragment. The app CSP is the backstop. The sanitizer tests run under
  `jsdom`, because DOMPurify is a silent no-op under `happy-dom`.
- **Chart layout rewritten** (`layout/chart.rs`) as a stack of bands that each
  own their part of the canvas, which is what fixes labels landing on the
  axes: category labels hang from the top of their band (a two-line label was
  centred on its anchor and climbed onto the x-axis), the value-axis title has
  its own row (it shared a baseline with the tallest bar's value label), and
  the title is an HTML caption (it was SVG text clipped by a narrow canvas).
  Labels that cannot fit are turned 45° with their room reserved, or — value
  labels — dropped for the whole chart. One number format per chart, with
  thousands separators and M/B abbreviation.
- **Budgets**: layouts now aim for `COMFORT_W` (660px, the chat column) and
  are accepted up to `MAX_CONTENT_W` (960; 1300 for swimlane/journey), down
  from 1100/1500, since a figure is no longer stretched or shrunk to the card.
- **Style**: `src/themes/viz.css` — a grotesque (Helvetica/Arial, the face the
  width table in `viz/text.rs` is built from), flush-left captions under a
  heavy rule, hairlines, square corners, ink and paper plus one red
  (`--viz-accent`), hatching for further series, ruled tables. Decision nodes
  are diamonds (were triangles) and connectors run square.
- **Mermaid** is rendered with Mermaid's `base` theme and sentinel colours
  that `mermaid.rs` rewrites to `var(--vz-*)`, so it follows the theme too.

## Diagram foolproofing + `generate_accessible_mermaid`

- **No-overlap guarantees** (`plugins/kitty-tools/src/tools/viz/`): a
  `textLength`+`lengthAdjust="spacingAndGlyphs"` backstop on node labels means
  a label can never paint wider than its box regardless of the user's font;
  decision (triangle) nodes are sized/placed so text stays in the wide lower
  band (no apex spill); YES/NO branch tags move into the row gutter (never on
  a node); swimlanes reserve a lane-header gutter so tall nodes can't overdraw
  the lane name; and flowchart/tree edges that skip a layer are rejected
  (`VIZ_LONG_EDGE`) instead of crossing intermediate nodes.
- **Readability budget**: every diagram must fit `MAX_CONTENT_W` (~1100px;
  ~1500 for swimlane/journey) or it would render illegibly small when the
  iframe scales it to fit. Layouts wrap/compress (per-layer gap + node-width
  `size_node_capped`) to meet it; anything still over returns `VIZ_TOO_WIDE`
  with a hint. `wrapper.html` now uses `overflow-x: auto` as a last-resort
  safety net instead of `hidden`. `tests/viz_invariants.rs` pins the invariants.
- **New tool: `generate_accessible_mermaid`** — renders arbitrary Mermaid DSL
  (flowchart/sequence/class/state/ER/gantt/journey/pie/mindmap/gitGraph/…).
  No Rust Mermaid renderer exists, so the MIT-licensed `mermaid.min.js`
  (v10.9.1, vendored in `assets/` with `mermaid.LICENSE`) is inlined into each
  result's HTML payload and rendered client-side in the sandboxed iframe
  (`securityLevel: 'strict'`, source `<\/`-escaped, accessibility title/desc
  wired through). Its contract is *guaranteed degradation, never a blank
  frame*: server rejects empty/oversized sources (`VIZ_EMPTY_MERMAID`/
  `VIZ_MERMAID_TOO_LARGE`), and a parse error shows the raw source in an error
  card. **Cost**: ~3 MB per Mermaid result (the JS library rides in the
  payload) and ~3 MB in the frozen exe. Starts cold in the bandit (new name),
  the same accepted cost as `generate_accessible_chart`. This tool does **not**
  promise the layout invariants above — Mermaid controls its own layout.
- **Grayscale polish**: softened node/vector/pill/tag styling in
  `assets/defs.svg` (thin `#c9c9d1` strokes, weaker shadow, rounder corners)
  plus tighter `GAP_X`/`GAP_Y`, kept dark-on-light for accessibility.

- See `docs/PLUGINS.md` for why `visualizations.py` is no longer treated as
  a correctness oracle for this rebuild.

## kitty-docs-web retired — Excel/PDF to kitty-tools, web to kitty-web

- **`kitty-docs-web` (Python) is retired.** Its three web tools
  (`lean_web_search`/`lean_web_search_read_chunk`/`lean_web_scrape`) were
  already served by the Rust `kitty-web` process (see the "`lean_web_search`
  merge" section above); its PDF (PyMuPDF) and Excel (openpyxl) tools now
  live in `kitty-tools` (Rust). The desktop server registration, its config
  keys, commands, Settings card, `build.py` entry and `externalBin` bundling
  are all removed; its source stays in-tree as the behavioral oracle.
- **New `kitty-tools` tools** (always-on): `lean_excel_inspect`,
  `lean_excel_read_rows`, `lean_pdf_read_text`, `lean_pdf_read_outline`.
  `lean_excel_write_rows` is **deliberately dropped** — spreadsheet writes go
  through the existing `lean_file_*` CSV tools instead of reintroducing a
  lossy xlsx writer into the small frozen binary (see `docs/PLUGINS.md`).
- **Deps**: `kitty-tools` gains `calamine` (Excel read, with the `dates`
  feature for datetime cells → ISO strings) and `lopdf` (pure-Rust PDF).
  `-openpyxl`/`-pymupdf` are no longer bundled.
- **`BRAVE_API_KEY` owner changed**: it now attaches to the `kitty-web`
  server's env in `bigtiny::mcp::ensure_builtin_servers` (it leaves the
  retired kitty-docs-web block). Keyring id + `set_brave_mcp_search_*`
  commands unchanged.
- **Accepted divergences** (documented, same spirit as the DDG-scrape/`htmd`
  substitutions):
  - **PDF text layout**: no PyMuPDF markdown/layout pass, so text
    run/column order can differ from the Python output. Outlines (`get_toc`)
    produce the same `{level, title, page}` triples. Text was originally
    extracted with `lopdf`'s own `extract_text`, which turned out to lose most
    real PDFs — see "PDF text extraction replaced" below.
  - **Excel reads `.xls`/`.ods` too** (broader than openpyxl), and
    integer-valued cells serialize as JSON integers (`1`, not `1.0`) to match
    openpyxl's Python `int`.
  - **`kitty-web` `lean_web_scrape` honors `output_format="text"`** by
    rendering the extracted Markdown to plain text (`scrape::markdown_to_text`),
    instead of silently ignoring the parameter.
  - **Android attachments are `content://` URIs, not paths.** The document
    picker (`ACTION_OPEN_DOCUMENT`, behind Tauri's dialog plugin) returns a
    URI; nothing in Rust can open one, and its last path segment is the
    storage provider's internal document id (`msf%3A1000000123`), not a
    filename. Every downstream decision was therefore wrong on Android: the
    image check tested a document id against a list of extensions,
    `read_file_any` had nothing to open, and the model received a URI it
    correctly reported having no tool for (observed verbatim in a reasoning
    trace: *"I don't have a tool to resolve content:// URIs"*). Resolved
    through the ContentResolver in `KittyPlugin.copyContentUri` — display name
    from `OpenableColumns.DISPLAY_NAME`, bytes from `openInputStream` — behind
    `android::attachments`, and driven by `commands::file::stage_attachments`.
    `chatStore`'s `addDroppedPaths` stages **before** any name-based
    classification, since the name is exactly what is wrong until it does.
  - **`lean_web_scrape` downloads documents, not just PDFs.** The tool used to
    special-case exactly one non-HTML type; everything else — a `.docx` linked
    from a page, a raw `.json` API reply, a `.csv` export, a `text/plain`
    README — was refused with `SCRAPE_UNSUPPORTED_CONTENT_TYPE` and a hint that
    the tool reads "HTML pages only", which the model could do nothing with.
    `scrape::download_kind` now classifies the response against an allowlist
    (pdf, docx, xlsx/xlsm/xls, csv, tsv, txt, md, rst, json/jsonl/ndjson, xml,
    yaml/yml, toml, ini, log, srt, vtt), saves it to the shared cache, and
    returns `cached_path` + `file_type` + a hint naming the reader to call
    (`lean_pdf_read_text`, `lean_word_read_text`, `lean_excel_inspect`, or
    `lean_file_read`). Content-type wins over the URL extension when it maps;
    the extension is the fallback for a generic/absent one, which is what the
    old `looks_like_pdf` check did. HTML/XHTML is never a download, whatever
    the URL's extension says. The allowlist stays an allowlist: archives,
    executables and media are still refused, not because the download would
    run anything, but because no bundled reader can open them, so saving one
    would only leave junk on disk.
- **Tool-name fallout**: `lean_excel_*`/`lean_pdf_*` are new names that seed
  adaptive-pathway's Thompson bandit cold; no existing name was renamed
  (adaptive-pathway hashes the literal tool-name string — see
  `plugins/kitty-tools/tests/protocol.rs`).

## Tool-plugin filesystem grants — `KITTY_ALLOWED_DIRS` / `KITTY_ALLOWED_DIRS_FILE` (0.10.1)

A cross-binary contract between the V2 daemon and the two bundled Rust tool
servers. Both sides must be rebuilt together when it changes.

**Why it exists.** `kitty-tools` and `kitty-wasm` enforce their own path
boundary as defense-in-depth behind the daemon's per-session
`check_containment`. That boundary used to be a single "home" resolved from
`KITTY_PLUGIN_HOME` — which is *also* where those servers keep their scratchpad
and extract-once document cache. When `mcp::manager::scoped_env` began giving
each app its own `apps/<id>/plugin-home` (so two apps could not share a
scratchpad), that narrow storage folder silently became the only tree the file
tools would read. The session's chat directory was not inside it, so a model
told by its own system prompt that the user's attached files live there got
`PATH_OUTSIDE_HOME` from every reader and could not open them by any route.

**The split.** `KITTY_PLUGIN_HOME` now governs **storage only**. Authorization
travels separately, in two halves divided by how often they change:

| Variable | Carries | Set by | Read by |
|---|---|---|---|
| `KITTY_ALLOWED_DIRS` | home dir, OS temp dir, daemon data root | `mcp::kitty_grants::static_allowed_dirs`, via `scoped_env` at spawn | `paths::allowed_roots` in both plugins |
| `KITTY_ALLOWED_DIRS_FILE` | path to a JSON array: the session's `attached_paths`, `working_dirs`, `cwd`, `chat_dir` | `mcp::kitty_grants::publish`, rewritten per turn from `allowed_dirs_for_session` | same, mtime+length cached |

The second exists because a stdio MCP server is **one long-lived process shared
by every session**, with its environment fixed at spawn — per-session grants
cannot ride in an env var. Format: a flat JSON array of strings
(`["C:/Users/me/Documents/Kitty/chats/abc", "D:/work"]`); `join_paths`/
`split_paths` conventions apply to `KITTY_ALLOWED_DIRS` (`;` on Windows).

**Failure direction.** Both halves only ever *widen* the plugin-side check. The
daemon has already run the authoritative per-session containment test by the
time a tool executes, so a stale, missing or malformed grants file costs a
spurious rejection — never an unauthorized read. An empty root set rejects
everything, and with neither variable set the allowed set is exactly the home
directory, which is the pre-split behaviour (and what Android, where the daemon
is in-process and the process *is* the app, still uses).

## Context budget schedule (0.10.1)

The compaction schedule is derived from the session's real context window, not
from flat token constants. `agent::compaction` owns both derivations and
`context::builder` uses them, so there is one definition:

- `live_tail_budget` — `min(max_live_tail_tokens, window × LIVE_TAIL_WINDOW_SHARE)`,
  floored at 1024. `LIVE_TAIL_WINDOW_SHARE` is **0.35**.
- `compaction_high_water` — `max(min_compaction_tokens, window × compaction_threshold)`,
  then capped at `window − live_tail_budget − wrapup_reserve`, floored at 2048.

The cap is the load-bearing part. Without it a 36k window waited for 21600
foldable tokens while reserving 24000 for the live tail and 9000 for the reply —
54600 tokens of intent inside a 36000-token window — so the wrap-up valve always
fired first, automatic compaction never ran, and the chat became unusable within
about three turns. `the_context_schedule_is_self_consistent_on_a_small_window`
asserts `high_water + tail + reply <= window` across window sizes; keep it
passing when tuning any of these.

Summarizer prompts are bounded against the same window
(`SUMMARIZER_REPLY_RESERVE`, `SUMMARIZER_PROMPT_MARGIN`) and folded in at most
`MAX_FOLD_PASSES` chunks per pass — on every platform but Windows the summarizer
*is* the session's own chat model, so an unbounded fold prompt was larger than
the window it was sent to relieve.

**These are no longer user-settable.** "Max context tokens", its "Match active
provider" button and "Max live tail tokens" were removed from Settings →
Advanced: they are derived per provider now, and a manual override could
reintroduce the exact bug above. The `TokenManagementConfig` fields remain as
the fallback for a provider that advertises no window.

## Android on BigTiny V2, and the builtin-registration contract (2026-09-09)

Two findings from picking the Android lane back up after two releases. They are
recorded here because both are contracts between files that cannot be checked by
reading either file alone.

### Both targets now run one daemon

`src-tauri`'s `cfg(target_os = "android")` block path-dep'd `plugins/bigtiny_rust`
(V1, 0.1.0) while desktop had moved to `BigTinyV2/daemon` (2.0.0). Android now
links `bigtiny2_daemon` with `litert-embed`. What changed with it:

| | V1 (was) | V2 (now) |
|---|---|---|
| Auth | daemon-wide `BIGTINY_SECRET`, opt-in via `require_secret` | per-app key; **unconditional** — every `/api/*` route but `/api/health` requires one |
| Android's credential | the shared secret | a per-launch `registration_token` (`RunOptions::secret`) exchanged once at `POST /api/apps/register` for a durable app key, kept in the AndroidKeyStore |
| At-rest encryption key | injected by Kitty from the keystore | daemon-owned, `{data_dir}/encryption.key` |
| `RunOptions::recipes_dir` | present | gone (recipes were replaced by specialists) |
| `RunOptions::idle_exit_mins` | — | present; `None` in-process, where the app *is* the daemon's lifetime |

`require_secret` still exists on `RunOptions` but **nothing reads it** — do not
take its presence as evidence that auth is optional.

Two traps that cost time and are not obvious from the code:

- **`async-stream` was declared under `[target.'cfg(windows)'.dependencies]`**
  in the V2 daemon's manifest while `routes/chat.rs` used it unconditionally, so
  the daemon could not compile for *any* non-Windows target. A dependency's
  position in a manifest is invisible until something cross-compiles.
- **V2 renamed the data-dir variable, and only Android notices.** Kitty's
  `daemon_env` sets `BIGTINY_DATA_DIR` (V1's name); V2's `resolve_data_dir`
  reads **`BIGTINYV2_DATA_DIR`** (`discovery::DATA_DIR_ENV`). With it unset the
  function falls back to `dirs_home().join(".bigtiny-v2")`, and bionic reports
  `HOME` as `/` — so the in-process daemon tried to create `/.bigtiny-v2` and
  died with `Read-only file system (os error 30)` *before binding*, surfacing
  only as `BackendDown`. **Desktop cannot reproduce this**: the same function
  short-circuits to `%APPDATA%/BigTinyV2` on Windows before the fallback is
  reached, so the missing variable is invisible there. `bigtiny_embedded::start`
  now sets it explicitly to `config_dir()/bigtiny-v2` — a *sibling* of V1's
  `bigtiny/`, so the frozen V1 crate stays a real rollback path.

  The general lesson, since this will recur: **`daemon_env`'s `BIGTINY_*` names
  are the config-override contract, not the whole environment contract.** V2 has
  its own `BIGTINYV2_*` variables (`DATA_DIR`, `ENCRYPTION_KEY`,
  `IDLE_EXIT_MINS`) that `apply_env_overrides` does not touch, and an embedding
  host has to supply them itself.

- **`cargo ndk -t arm64-v8a --platform 26 check --lib` is the gate**, now also
  run by `.github/workflows/android.yml`. Plain
  `cargo check --target aarch64-linux-android` sets no NDK sysroot or linker and
  is not a substitute. `--platform` must track `minSdk` in
  `gen/android/app/build.gradle.kts` (26).

For the record, the Android dependency delta V1 -> V2 is four **pure-Rust**
crates (`rmcp`'s `server`/`macros` features, `schemars`, `bigtiny2-protocol`,
`async-stream`). Everything with native code — `sqlx`/`libsqlite3-sys`,
`wasmtime` via `kitty-wasm`, `edgefirst-tflite` — is identical in both trees, and
`litert-lm-rust` stays correctly `cfg(windows)`-only. No openssl anywhere; keep
it that way (`reqwest` is `default-features = false` + `rustls-tls` throughout).

### A daemon builtin is only reachable if Kitty registers a row for it

MCP tools reach the model **only** through connected `mcp_servers` rows —
`mcp::manager::connect_all` lists the table and connects what it finds, and the
daemon's `mcp::builtin::BUILTIN_SERVERS` const is referenced nowhere outside its
own test. There is no boot-time auto-provisioning.

`specialists` shipped fully implemented on the daemon side — `call_specialist`
and `list_specialists`, the `builtin::connect` arm, the orchestrator attached,
the roster seeded, session-id injection in `agent::loop_` — and **completely
unreachable**, because `bigtiny::mcp::ensure_builtin_servers` never upserted a
row for it. The mirror image of the earlier `pathway` bug, where Kitty
registered a row the daemon had no arm for.

The contract is now explicit on both sides and tested:

| Side | Const | File |
|---|---|---|
| daemon: what it *can* host | `mcp::builtin::BUILTIN_SERVERS` | `BigTinyV2/daemon/src/mcp/builtin.rs` |
| Kitty: what actually gets a row | `REGISTERED_BUILTINS` | `src-tauri/src/bigtiny/mcp.rs` |

Registering that row exposed two further V2 bugs, **both of which affect
Windows** and neither of which a fresh install can reproduce:

* **`PATCH /api/mcp/servers/{id}` returned 500 `no column found for name:
  app_id`.** `routes/mcp.rs`'s pre-update `SELECT` omitted `app_id` while
  `MCPServerRow` requires it, so `FromRow` failed. Every other query in
  `storage::mcp_servers` selects it; this one was the outlier. Latent because a
  just-created row is never patched — it fires the first time a builtin's
  desired spec changes (a new timeout, an env change), i.e. on upgrade, not on
  install.
* **`mcp.connect_all()` ran before `mcp.attach_orchestrator()`.** The
  `specialists` builtin requires the orchestrator, so it failed at every boot
  with "no orchestrator is attached" and recovered only on a later retry.
  `connect_all` now runs after the attach; nothing else connected there needs
  the agent.

Still open, and **not** caused by this work: the `pathway` builtin can never
connect on V2 (`MCPManager` is constructed with `pathway: None` and the per-app
hand-over its comment describes was never implemented), so the model has lost
`record`/`forget` on both platforms. See `docs/BACKLOG.md`.

`registered_builtins_covers_the_daemons_builtin_servers` fails when the daemon
gains a builtin nothing registers; `every_registered_builtin_is_one_the_daemon_can_host`
fails in the other direction; `upsert_builtin` `debug_assert!`s membership. **Change
the two lists together.**

Note also that `specialists` is the one builtin whose MCP timeout must not be
left at the daemon's 30s default: `call_specialist` blocks the parent's tool
call for the whole delegate run, bounded at `SpecialistSettings::timeout_secs`
(300s default). The row is registered at `timeout_secs + 30` so the orchestrator,
not the MCP layer, is what decides a delegate has run too long.

## Artifacts pane scope — grants, not "every path a tool touched" (0.10.2)

The heuristic above decides whether a tool call *produced a file*. It never
decided whether that file is one the **user** would recognize, and the two are
not the same question. Both plugins keep working storage under
`~/.cache/lean-goose-mcp`: `kitty-tools` writes every paged read through its
extract-once document cache (`plugins/kitty-tools/src/doc_store.rs`), and
`kitty-web`'s scrape/download path files its copy there too. Those writes carry
a `path` ending in `.json`/`.md`/`.txt`, so they matched `ARTIFACT_EXT_RE` and
landed in the pane — reading one PDF filed a cache artifact the user has no
reason to know exists. Anything a tool staged under the OS temp dir did the
same.

`isArtifactInScope` (`src/stores/chat/messageUtils.ts`) now gates every
tool-derived artifact on the session's **grant set** rather than on a
blocklist of cache directories:

| Source | In the pane? |
|---|---|
| `source: 'user'` (attached by drag/paste) | always — never routed through the check |
| `source: 'disk'` (the `cwd` scan) | always — `refreshArtifactsFromDisk` only lists `cwd` |
| `source: 'tool'` | only inside `SessionAllowedDirs` |

`SessionAllowedDirs` (`GET /api/chat/{id}/allowed_dirs`) is already cached in
`chatStore` for the approval handler, and is deliberately *not* the full sandbox
set — it excludes the daemon's data root and its plugins' cache directories,
which is exactly the distinction the pane needs. Its members are `chat_dir`,
`cwd`, every `working_dirs` entry set during the session, and every
`attached_paths` entry. So "chat home, selected working directory, attachments"
is not restated here; it is read off the same grants that make those places
reachable by tools in the first place, and the two cannot drift.

Two deliberate choices:

- **Blocklisting the cache paths was rejected.** A blocklist has to be kept
  current with every plugin's storage decisions, and it silently fails open —
  a new cache directory shows up in the pane until someone notices. The grant
  set fails closed and is maintained for other reasons anyway.
- **An empty scope keeps the artifact.** That state means "the grants have not
  loaded yet", not "this session may touch nothing" — the pre-load fallback is
  `chatDir`/`cwd`, and swallowing a real output is the worse failure. Same
  reasoning as `decideChatApproval`'s `bases.length > 0` guard.

Attachment grants are per *file*, not per folder: `pathWithinDir(file, file)` is
true by the `resolved === b` arm, so attaching `~/Downloads/a.pdf` does not make
the rest of `~/Downloads` visible in the pane.

## Specialist tool calls and the HITL gate (0.10.3)

**Every specialist that used a tool failed, on every run, on both platforms.**
Registering the `specialists` MCP server in 0.10.2 made `call_specialist`
reachable for the first time, which is what exposed this: the delegate would
spend its whole run being refused and then answer anyway.

The chain. A delegate is spawned with `hitl_policy: "auto_reject"`
(`agent/orchestrator.rs`) because there is no user attached to answer an
approval prompt and `always_ask`'s wait is bounded at an hour *per tool call*.
The shipped `config.hitl.default_policy` is `always_ask` and
`always_allow_patterns` is empty, so a tool with no stored rule resolves to
`needs_approval` — and in an unattended run that became an immediate refusal.
The researcher's three tools (`lean_web_search`, `lean_web_search_read_chunk`,
`lean_web_scrape`) have no rule, so it could never search.

Observed on a Pixel 10 Pro, 2026-09-10: five turns, every `lean_web_search`
answered with "requires human approval, which is unavailable in an unattended
run", after which the model **fabricated a bibliography from memory** —
plausible authors, venues and dates for a literature search it had been unable
to perform. The `COMMON` preamble tells specialists to report refusals in
`refusals` rather than present a partial result as a complete one; a small
model handed a blocked tool mid-task does not reliably comply. That is why this
is a correctness bug and not a papercut.

**Why Android showed it and Windows had not.** Nothing platform-specific — the
Android install is a fresh V2 database (D26c) with zero `hitl_rules`, so
*everything* is undecided. The Windows database had accumulated three
`always_allow` rows from earlier sessions (`lean_analyze_workspace`,
`lean_pdf_read_outline`, `lean_pdf_read_text`), which would have let `locator`
and parts of `summarizer`/`extractor` through while `researcher` failed there
too. The bug is identical on both; the symptom depends on which rules a user
happens to have accrued.

### The fix, and what it deliberately does not cover

`HITLDecision` gains `from_default_policy`, true only when no auto-reject
pattern, no always-allow pattern and no stored rule matched — the difference
between *the user decided this needs a human* and *nobody has decided anything
about this tool yet*. `agent/loop_`'s unattended branch proceeds on the second
case when the tool is on the run's `tool_allow` list, and refuses as before on
everything else:

| Classification | Unattended run |
|---|---|
| auto-reject pattern | rejected (unchanged) |
| stored `reject` rule | rejected (unchanged) |
| stored rule too damaged to apply | refused — fails closed (unchanged) |
| containment escalation (path outside `allowed_dirs`) | refused (unchanged) |
| default policy, tool on `tool_allow` | **proceeds** |
| default policy, no `tool_allow` on the session | refused (unchanged) |

`tool_allow` is not a hint being promoted to an authorization here. It is a
decision the user made in writing when they wrote the specialist — the same
decision the approval prompt would have asked for — and it was already enforced
twice before this point (the advertised tool set is narrowed to it in
`run_inner`; `execute_one_tool_call` re-checks it at dispatch). The delegate
also inherits the parent's filesystem grants and nothing more, so it can reach
nothing its parent could not, and `check_containment` still runs.

`hitl_auto_reject` is set by exactly one caller — the orchestrator — so this
touches delegate runs only. A session with no `tool_allow` at all is still
refused: absent means unrestricted, which is the opposite of a
pre-authorization.

All five builtin specialists are read-only or sandboxed (web reads, document
readers, `wasm_python_run`); none names `shell` or a write tool. A
*user-authored* specialist that lists one will now run it unattended, which is
what listing it means.

## Saving files out of the Android app, and opening links (0.10.4)

Three reported faults, one root cause: **Kitty had no working write path off
Android.** Everything the app can write with `std::fs` is inside its private
data directory, which no other app — including the system Files app — can see
into. Anything leaving Kitty has to go through a `content://` URI the user
granted, and `std::fs` cannot open one: there is no file there, only a provider
that will hand out a stream through the ContentResolver.

Each save path met that mismatch differently, which is why it read as three
unrelated bugs:

| Path | URI it got | What went wrong |
|---|---|---|
| `exportSession` (single chat) | document, from `ACTION_CREATE_DOCUMENT` | `std::fs::write` on a URI → "directory isn't writeable", including for Drive |
| `exportSelected` (bulk, Saved Chats) | **tree**, from `ACTION_OPEN_DOCUMENT_TREE` | built `` `${dir}/${base}.jsonl` `` — a tree URI has no join; the result is not a valid URI of either kind |
| `download_file` (artifacts) | document | opened via `tauri-plugin-fs` with mode `"wt"`; providers accept the `t` flag and commit nothing → **zero-byte file, no error** |

`android::documents` replaces all three with one Kotlin entry point
(`KittyPlugin.writeDocument`). It takes either URI kind — creating a document
inside a tree via `DocumentsContract.createDocument` when given one — opens
`"w"` rather than `"wt"` (truncation is meaningless on a document
`ACTION_CREATE_DOCUMENT` has just created), and **returns the byte count the
provider actually accepted**. Callers verify against what they sent, so a short
write is an error the user sees rather than an empty file they find later. A
new `write_file_in_dir` command exists because "directory plus name" cannot be
a path join on Android; desktop keeps the join, so callers stay
platform-agnostic.

Two smaller decisions inside that:

- **`.jsonl` is declared `text/plain`, not `application/json`.** A provider may
  correct a document's extension to match its MIME type, and JSON Lines is not
  JSON — declaring it as such would silently rename every chat export to
  `.json`.
- **`tauri-plugin-fs` is no longer registered or depended on.** Its mode
  handling was the zero-byte bug, and `download_file` was its only consumer.

### Links in chat did nothing on Android

Separate bug, same release. `tauri-plugin-opener`'s **mobile `open_path` is
broken**: it sends the target as a bare JSON string
(`run_mobile_plugin("open", path.into())`), while its own Kotlin side does
`invoke.parseArgs(OpenArgs::class.java)` and expects `{url, with}`. Every call
rejected before reaching an Intent. Its `open_url` builds that object
correctly.

Markdown links now go through a new `open_url` command, which is the right
entry point for a URL on every platform anyway. It refuses anything that is not
`http(s)`: a markdown link is attacker-influenced text — a model can be talked
into emitting one — and `open_url` will otherwise hand any scheme to the
system, including `file://` and `intent://`.

`open_path` keeps its filesystem callers (artifacts Open / Show in Folder),
which are desktop-only and were never affected.

### Where the tests are

`base64_encode` lives in `util.rs`, not beside its only caller in
`android::documents`. That module is `cfg(target_os = "android")`, so tests
inside it never run on the desktop or in CI — and a wrong base64 pad is a
corrupted export that still reports success. The RFC 4648 vectors are pinned
where they actually execute.

## Specialists report instead of timing out (0.10.9)

Delegates were reporting timeouts on work they had effectively finished. Three
mechanisms compounded, and none of them was the budget being too small — raising
it would have bought a longer version of the same failure.

### A specialist now knows what time it is

A delegate's *last* act is its most expensive: when the tool loop breaks,
`finalize_structured` re-sends the entire history with tools withdrawn, and
retries once on a rejected shape. Up to two full-history round trips, queued at
`Background` priority behind interactive traffic, issued at the exact moment the
wall clock is most nearly spent — and deliberately issued even after a
step-limit exit, which is the run most likely to be near the deadline already.

Nothing told the child any of this. The loop had a step-budget nudge and a
context-exhaustion wrap-up valve, but no notion of wall-clock budget at all:
`specialist_timeout_secs` lived in the orchestrator, and the delegate worked flat
out until `tokio::time::timeout` aborted it mid-thought.

`Orchestrator::run_by` now writes the absolute deadline into the child's
metadata as `deadline_unix_ms` — the *batch* deadline for a fan-out element, not
a fresh allowance the batch will not honour — and `run_tool_loop` reserves a
slice of it. `min(60s, budget / 3)`: the flat minute comfortably covers a
wrap-up reply plus both structured passes at the 300s default, and the fraction
keeps a 60s delegate from reserving its whole run and reporting on step zero.

Inside the reserve the existing wrap-up valve fires, which is why this is a
small change rather than a parallel mechanism: it already collects outstanding
specialists, withdraws every tool, clamps `max_tokens`, surfaces a notice the
user can see, and breaks into `finalize_structured`. `TurnMode::WrapUp` now
carries a `WrapUpReason`, because the two exhaustions need different copy —
"send another message to continue" is advice a delegate about to be killed
cannot take, and unlike a chat turn it still owes its caller a structured
answer, so `DEADLINE_SYSTEM_MESSAGE` says so and names `refusals`.

Time outranks context outranks the step nudge. Context can be continued in a
fresh turn; time cannot be continued at all, and every token spent past the
deadline is spent on an answer nobody will receive.

This fires at a step boundary, like the step nudge — a single tool call that
runs long cannot be interrupted from inside the loop. That case is what the
salvage below covers.

### A killed delegate is asked what it wrote

`run_turn_and_wait` *spawns* the turn and awaits a watcher, so a timeout drops
the watcher while the child is still going; the child persists its answer the
instant it has one, and `Agent::cancel` does not remove it. The transcript
survives, tagged `parent_session_id`. The orchestrator simply never looked:

```rust
Err(msg) => Err(msg),   // timeout landed here — no read at all
```

It now classifies what is on disk. An answer that validates against the
specialist's own schema — parsed and checked by the same
`provider::schema::{extract, validate}` that `finalize_structured` uses — is
returned as an ordinary successful report, with a note that it finished late. A
specialist that declared no schema has prose as its report, so that counts too.

Prose where a shape *was* promised stays a failure, and deliberately: the
caller contracted for an object and `specialists::server` embeds a parsed value,
so presenting unvalidated text as a report puts the wrong kind of thing where a
report goes. It is carried on the failure instead, truncated, as "How far it
got" — which reads as what it is. An assistant row with empty content (what a
tool-call-only step writes) is not an answer and is not treated as one.

The compare-and-contrast is the step-limit exit, which always degraded
gracefully: it collects, breaks, falls through to `finalize_structured`, and the
caller gets a valid report. Only the timeout path threw the run away.

### Two messages that named the wrong thing

- A timeout reported `specialist_timeout_secs` even when `deadline` had given
  the run less, which sends whoever reads it to the wrong setting. It reports
  the budget the run actually had.
- *"the batch ran out of time before this source was reached"* is fan-out copy
  on a path a lone `call_specialist` also reaches, after waiting out its whole
  budget on the semaphore. Reworded for both callers.

### Two more lines in every specialist's prompt

`registry.rs`'s `COMMON` preamble covered scope and refusals but said nothing
about budget or length, so the disposition to stop early had to be discovered
rather than instructed. It now says that a short report which arrives beats a
thorough one that does not, to stop immediately when told it is near its limit,
and to return only the fields the answer shape asks for. *(Corrected in daemon
2.3.0: the preamble is prepended when the built-ins are seeded and is stored
with each row, so an install seeded earlier never received it, because seeding
only inserted. Built-in rows now carry a `builtin_version` and are refreshed
when it is older — see "Specialists finish quickly and reliably" below.)*

## Adaptive pathway's MCP server could never connect (0.10.9)

Settings showed *"MCP server error — tools not reaching the model: pathway MCP
server requested but the behavioral-memory engine is disabled"*, and the memory
toggle vanished from the chat header. Not a configuration problem: it was
unconditional, on every boot, regardless of the user's setting.

V2 gives each app its own belief graph behind `PluginHost::pathway_for(app_id)`,
replacing V1's single daemon-wide engine. `MCPManager` was never told. It kept
V1's `pathway: Option<Arc<PathwayEngine>>` constructor argument, production
passed `None`, and `builtin::connect`'s `pathway` arm — which refuses cleanly
rather than half-connecting when it has no engine — refused every time. The
comment at the construction site described a per-app hand-over that had never
been implemented.

`MCPManager` now takes the host through `attach_plugins`, mirroring
`attach_orchestrator` exactly and for the same reason (one of the two has to be
filled in second), and resolves the engine per row from `row.app_id` at connect
time. The constructor argument stays as the fallback, for a host that really
does own one engine.

What made this survive so long is that only *half* the feature broke. Recall,
the belief browser and Graph Health all reach `PluginHost` directly and went on
working, so memory looked healthy; what was lost was the model's `record` and
`forget` tools — the two that let it drop a belief it has just been told is
wrong. And `builtin.rs`'s `every_advertised_builtin_actually_connects` builds an
engine and passes `Some(engine)` itself, so it proved the arm works while saying
nothing about whether anything supplies it one. The new coverage goes through
`MCPManager::connect_server`, which is the path that was broken.

## Specialists work alongside the model (0.10.8)

0.10.7 made delegation non-blocking; the parent model still could not *use* a
report until every one of them was in. Three things stood between it and a
collaborator.

### A report reaches the model on its next step

`agent/loop_.rs::drain_ready_specialists` runs once per step, right after that
step's tool results are appended — the only point in the iteration where the
transcript is in a complete assistant/tool state. It polls the ticket table with
`TicketWait::None` and, if anything has finished, records it exactly as the
end-of-turn collection does: an assistant message carrying one synthetic
`await_specialists` call (arguments `{"wait": "none", "auto": true}`), then its
result. So a model that starts three specialists and keeps reading files sees
the first report the moment it lands, not when the third finishes.

Silent when nothing is ready — with tickets outstanding and none finished it
touches neither `messages` nor the event stream, which is what keeps it from
appending an empty pair on every step of a long turn.

`collect_outstanding_specialists` is now one of three callers of a shared writer
(`auto_await_call` / `auto_await_result` / `emit_auto_await_*`), so the
transcript shape is defined once. It still emits its `tool_start` *before* the
blocking wait, so the "collecting" card is live; the drain emits start and
finish together, because its collection already happened.

`isAutoSpecialistCollection` now requires `wait !== 'none'`: the draft treatment
belongs to the collection that makes the model answer *again*, and the mid-turn
hand-over is ordinary working text.

### `wait: "none"` never returned anything

`Orchestrator::collect` read each report with `Shared::peek()`, which yields a
value only once that `Shared` has itself been polled to completion. `All` and
`Any` poll (via `join_all`/`select_all`); `None` polls nothing, so every
finished ticket read as still running and a non-blocking poll could not return a
report at all. It now falls back to `now_or_never()` — one poll, no blocking,
which is exactly the question being asked. The drain depends on this; so did
`await_specialists {"wait": "none"}`, which was quietly useless before.

### A turn can no longer end on an unread report

- The answer gate is no longer conditional on `finish_reason`. A model that
  stopped calling tools is done working whatever the provider reported, and the
  reasons that are not `stop`/`end_turn` — `length`, a dialect that reports
  nothing — were exactly the ones that fell through and let the turn burn to its
  ceiling with paid-for reports uncollected.
- The step-ceiling exit collects before announcing the limit. `TurnCleanup`'s
  drop aborts anything outstanding as the turn unwinds, so without this a budget
  exit threw the reports away — and the structured-answer pass, which
  deliberately still runs after a step-limit exit, wrote its answer without them.
- `collect_outstanding_specialists` returns `false` when the collection itself
  errored. A `true` costs the caller a step and makes the model answer again;
  that is not worth paying for a result carrying no reports.

### Tool cards pair by call id

`SSEEvent` gained `tool_call_id`, stamped on every `tool_start`/`tool_finish`
in `execute_one_tool_call` and on the synthetic collection pair. A step's tool
calls run **concurrently** (`execute_tools`'s `join_all`), so several starts
arrive before any finish and arrival order says nothing about which finish
belongs to which start. Kitty's translator kept a single "current call" slot and
attributed each finish to whichever card started last — which meant the longest
call in a batch, an `await_specialists` beside the `call_specialist`s that
opened it, showed **"Waiting for specialists" forever**, long after the daemon
had collected the reports and moved on. `stream.rs` now keys open cards by the
id (`open_tool_card`/`close_tool_card`), keeping the sequential slot as the
fallback for a daemon older than the field and for `server/replay.rs`.

### A monitoring window shows the delegate's model

`Orchestrator::notify` left `SSEEvent`'s existing `provider_id`/`model` at
`Default` — so a client had nothing to label a delegate with and fell back to
the session's own provider. A delegate is hosted by `subagent_pick::choose_host`
and is routinely on a different provider *and* model from its parent, so that
answer was wrong every time it differed. `notify` now carries the host: the pick
on `started`, and `host_actually_used` on `completed`/`failed` — read *before*
the terminal notify rather than after, so the status and the report name the
same host even when the run failed over mid-way.

Kitty forwards both onto `chat://subagent-status`; `SubagentChip` names the
model in its tooltip and popover; `spectateSession` passes them into
`loadSession`, and `refreshProvider` renders `sessionModelId ?? models[0]`
instead of always the provider's first model — which mislabelled *any* session
pinned to anything but the head of the list, not just a watched delegate.

A watch window also no longer writes: `loadSession` skips its
`setSessionProvider` PATCH while `spectating` is set. It is a read-only view of
a delegate running right now, and re-stamping its config from values this window
read off a status event is a write nobody asked for.

### A queued delegate says so

`run_by`'s permit wait was unbounded and charged against the run's own deadline.
With `max_concurrent_specialists = 3` the fourth ticket could sit on the
semaphore for the entire `specialist_timeout_secs` and then be refused with
*"the batch ran out of time before this source was reached"* — a fan-out message
that describes nothing a single call did. The wait is now bounded by the
deadline and reports having been queued and never started, which is the failure
worth re-running on its own.

### Tool descriptions

`call_specialist` tells the model its report will be delivered as it finishes,
and not to stall waiting; `await_specialists` is documented as the tool for when
there is nothing else to do, and prefers `wait: "any"`.

## Specialists run in the background (0.10.7)

`call_specialist` used to block: the orchestrator's run (or fan-out) was awaited
inside the tool call, and `agent/loop_.rs::execute_tools` `join_all`s a step's
calls, so the parent model sat frozen for up to `timeout_secs` per delegate,
or three waves of it for a fan-out. Delegation saved the parent *context*, never
the parent's *time*.

### Tickets

`call_specialist` now validates (name, empty request, fan-out cap — all still
refused immediately), then hands the run to `Orchestrator::start_ticket`, which
`tokio::spawn`s it and returns `sp-N` at once. The report — the same JSON
envelope the blocking call returned — sits behind a `Shared` future in the
orchestrator's per-session ticket table. `await_specialists` collects them:
`wait: "all"` (default), `"any"`, or `"none"`; no `tickets` means every one
outstanding. Collecting marks a ticket collected; naming an unknown or
already-collected ticket is a soft error listing the outstanding ids.

Everything that bounded a delegate still bounds it, because it all lives in
`run_by`: the concurrency permit, the per-run timeout, the batch deadline, host
picking, the depth limit, `subagent_status` frames.

### The rule: a turn cannot end on an answer written without its reports

The loop checks for uncollected tickets at every normal way a turn ends:

| Exit | What happens |
|---|---|
| model answers (`stop`/`end_turn`, no tool calls) | loop collects them itself, then gives the model another step |
| context wrap-up valve | loop collects them *before* the wrap-up message, so the one final reply has them |
| step limit | one extension of 2 steps (collect, answer), clamped to `MAX_STEPS_CEILING` |

The collection is recorded exactly as if the model had called
`await_specialists`: the assistant message carrying the text it just wrote
plus one synthetic call (`id: auto-await-…`, arguments
`{"wait": "all", "auto": true}`), then the tool result with the reports and a
note saying the earlier answer was not final. **Never an injected message**:
reports inside a mid-turn user-role message are what a small model mistakes for
the user speaking, and the check runs *before* the assistant message is pushed
so the draft text never becomes a second consecutive assistant turn (the
template-shape failure `124d4c0` fixed for system messages).

It dispatches straight to the orchestrator, not through MCP: the tickets are the
orchestrator's own, and a collection the daemon *requires* must not depend on a
tool server being connected or on its call timeout.

**The one exception is a hard stop** — a provider error, a cancel, a vanished
client, the pre-flight path that cannot fit the turn in the window at all.
There is no turn left to report to, so `TurnCleanup`'s drop (and
`Agent::cancel_delegates_of`) call `Orchestrator::abandon`, which aborts the
delegates rather than letting them spend on reports nobody will read.

### Kitty side

- The `specialists` row's MCP timeout is now `timeout_secs * 3 + 30`
  (`SPECIALIST_FAN_OUT_WAVES` in `bigtiny/mcp.rs` mirrors the daemon's
  `FAN_OUT_DEADLINE_WAVES` — change them together): an `await_specialists` can
  wait on a whole fan-out's shared deadline.
- An `await_specialists` tool call with `rawInput.auto === true` moves the open
  message's text into `Message.draftText`, shown in the Thinking box as a
  draft; the answer bubble and export hold only the real answer.
- `parse_tool_calls` (session replay) now accepts `function.arguments` as an
  object as well as a string. The daemon persists the parsed object; reading
  only strings replayed every such call with no input, which would also have
  lost the `auto` marker on a reopened chat.

### Caveat

Running in the background only saves wall-clock time when the delegate and the
parent are not queued on the same single-slot endpoint. A one-slot local server
serves them in turn either way.

## PDF text extraction replaced — `pdf-extract` 0.12 on `lopdf` 0.42

Models kept reporting that text PDFs were "just images". Nothing in
kitty-tools says so; the model was inferring it from pages that came back
empty, and the empty pages were ours. `lean_pdf_read_text` ran lopdf 0.34's
`extract_text` per page and swallowed its errors with `unwrap_or_default()`,
and that function fails or misses text on nearly every PDF a real tool writes:

- one font on the page without a usable encoding — an Identity-H font with no
  ToUnicode, or a ToUnicode CMap with multi-character (ligature) entries — failed
  the **whole page**;
- Form XObjects (`Do`) were never entered, so a page whose content is wrapped
  in one had text and returned none;
- the `'`/`"` show operators were ignored;
- `load` did not decrypt, so an owner-password-only PDF (restricted printing or
  copying, opens without a prompt everywhere) loaded as **zero pages** and was
  refused as "password protected".

`tests/pdf_real_world.rs` pins each shape; every one of those tests failed on
the old extractor. On published PDFs, with PyMuPDF as the reference, the old
extractor returned 7 of 13 pages of an academic paper blank (45% of its text)
and refused a 53-page restricted report outright.

**Now** (`plugins/kitty-tools/src/tools/pdf.rs`):

- `pdf-extract` 0.12 is the primary extractor. Against PyMuPDF it recovered
  99–100% of words intact on every document measured, where lopdf 0.42's own
  `extract_text` ranged 44–99% (it glues or splits words when spacing is done by
  positioning). lopdf's extractor is kept as a per-page fallback, and wins a
  page only when it finds clearly more text — `pdf-extract` silently skips the
  `'`/`"` operators.
- Each page runs under its own `catch_unwind`: `pdf-extract` has `unwrap`s and
  `todo!`s on font data, and one bad page must cost that page only.
- lopdf 0.42 decrypts during `load` whenever the empty user password opens the
  file. A `/Encrypt` still in the trailer afterwards means a real password is
  needed. MuPDF writes `/Encrypt` inline rather than as a reference, which lopdf
  cannot open at all (it loads no objects); that is reported as encrypted rather
  than returned as an empty document.
- MuPDF also writes ToUnicode destinations above U+FFFF as bare five-digit hex
  (`<10780>`) instead of surrogate pairs. Both CMap parsers reject the whole map
  over it — lopdf then decodes glyph ids as characters, which is garbage —
  so `repair_to_unicode_cmaps` rewrites those tokens after load.
- Ligatures (U+FB00–FB06) are expanded, so a search for "office" finds text set
  as `oﬃce`, and runs of layout spaces collapse.
- A page that still has no text is classified from its content stream:
  **image-only** (a scan: images and no text operators) or **failed** (text
  operators whose font has no character mapping). Both are noted in the page
  body itself — `lean_doc_read_chunk` serves page bodies without metadata — and
  listed as `pages_image_only` / `pages_failed` with a plain-language message,
  so the model is told which it is instead of guessing.
- `doc_store` ids are salted with the extractor version (`PDF_EXTRACTOR`), so
  the blank records the old extractor cached on disk are never served again.
  Bump the salt whenever an extraction change should replace existing records.

**Not handled:** a PDF whose cross-reference table is damaged. Viewers rebuild it
silently on open; lopdf has no repair mode, so these still fail — now with a hint
saying the file displays fine elsewhere and a re-saved copy will read.

## Read responses fit the daemon's cap

The daemon cuts every tool result at 100 KB (`MAX_TOOL_OUTPUT_BYTES`), and the
envelope serializes `data` before `message` and `metadata`, so an oversized read
lost exactly the `document_id`, `has_more` and `next_offset` the model needed to
continue. Every default page size overran it on ordinary documents (100 PDF
pages, 200 `lean_doc_read_chunk` units — which for a PDF is 200 pages — 200 Word
paragraphs, 50 whole-page query hits, any explicit `end_line`).

Every reader now stops at `doc_store::RESPONSE_BUDGET_BYTES` (80 KB of serialized
text), says it stopped for size, and sets `next_offset` to where it stopped; a
single unit larger than the budget is cut with a visible marker. The outline
rides only on the first window (it used to repeat on every page of a paged
read). `tests/response_budget.rs` reads a 200-page PDF end to end with default
arguments and asserts every response fits and every page arrives exactly once.

Also in this pass:

- `lean_file_read` decodes UTF-16 (PowerShell 5.1's `>` writes UTF-16LE) and
  falls back to Latin-1 for non-UTF-8 text, flagging `encoding`/`lossy`, instead
  of failing with `FILE_READ_ERROR`. Its query path now reports
  `total_matches`/`next_offset` and points at `lean_doc_search` for the rest.
- `doc_store` keeps 100 records (was 20, which parallel specialists outran) and
  a read refreshes a record's mtime, so pruning evicts what is idle rather than
  what was extracted first.
- `src-tauri`'s release profile no longer sets `panic = "abort"`. On Android
  the daemon and its MCP servers are linked into the app, and `abort` silently
  disabled all of their panic isolation — one panicking tool call closed Kitty.

## Specialists finish quickly and reliably (daemon 2.3.0)

Reported: specialists were slow and often failed, on a setup with a hosted
DashScope card (DeepSeek V4.1 Flash, saved as `custom_openai`) as the default
and two cards on one LAN llama-server (Qwen3.8-27b, Ling), at the 300 s / 3
concurrent defaults. The causes, each verified in code, and what changed:

- **No effort level on a delegate.** A delegate session carried no
  `thinking_effort`, so it ran at the model's default — xhigh on the Qwen3.8
  template. Kitty now sends each card's `delegate_effort`
  (`effort::ladder::delegate_level`: `low`, else the lowest graded level, else
  `on`; never off) and the orchestrator writes it as the child's level. The
  reasoning-cap latch used to set the effort to `None`, which is the model's
  default and so usually *more* thinking; it drops to the delegate level now.
- **The final pass had no room.** `finalize_structured` asked for 1024-4096
  tokens at no effort level; reasoning ate it, the JSON was truncated, both
  passes failed and the run errored. It now runs at the delegate level with an
  8192-token floor (bounded by the window), retries a truncated answer with
  twice the room, and retries a transport error once instead of giving up.
- **Anthropic's forced tool.** Opus 5.5, Sonnet 5.5 and Fable 5.1 return a 400
  on `tool_choice` `any`/`tool`. Providers marked `anthropic_thinking:
  "adaptive"` get `output_config.format` (structured outputs) beside
  `output_config.effort` instead; older models keep the forced tool.
- **No salvage.** A final-pass failure discarded the investigation; the
  orchestrator now returns the delegate's last prose on the failure, as it
  already did after a timeout.
- **One slot for a hosted API.** Every `custom_openai` endpoint defaulted to
  one request in flight, so the DashScope parent and its delegates ran single
  file. The default now follows `hosted` (Kitty's `is_hosted_endpoint`: not
  loopback, RFC 1918, Tailscale or `.local`), and the subagent picker no longer
  scores a hosted parent's guessed slot count as sharing a KV slot — which had
  pushed delegates onto the one-slot LAN server ahead of the hosted card.
- **Per-delegate overhead.** Delegate sessions skip pathway, memorabilia and
  pre-flight recall, and the post-turn compaction, learn and harvest passes.
- **Smaller fixes.** A turn ending with tickets outstanding now cancels the
  child turns too, not just the tasks waiting on them. Built-in specialists are
  refreshed when their stored `builtin_version` is older (migration 028), which
  also delivers the shared preamble to installs seeded before it. The locator's
  prompt names `lean_shell_ro`, and its `tool_allow` now includes it. The
  deadline reserve is `min(120 s, 2/5 of the budget)`, enough for the wrap-up
  and both final passes.
- **A per-chat switch.** The chat's ⋯ menu has a Specialists on/off switch
  (`SpecialistsToggle`, default on; shown on desktop while specialists are on
  in Settings, never on Android). Off writes `specialists_disabled: true` into
  the engine session, which then leaves the three delegate tools out of that
  chat's tool list. Resume reads it back; branch and fork copy the metadata.
- **Delegation guidance as rules.** Small models delegated far too eagerly.
  `call_specialist`'s description now says when to delegate (self-contained,
  many tool calls, can run while the model works) and when never to (a single
  lookup or read or command, anything answerable from the conversation, about
  three tool calls or fewer, a follow-up to the user's last message), to do it
  directly when unsure, and to batch independent pieces into one call. There
  was no delegation text in the system prompt to change.

## Memory engines learning again (1.0.6, engine 2.4.1)

A check of the installed 1.0.5 found both memory engines healthy on disk but
effectively stopped: pathway had not completed a learn pass since 10/04, and
memorabilia had extracted propositions from 27 of 1,141 chunks, the last on
10/12. Nothing said so, because the failures were in scheduling, not storage.

**Adaptive pathway**
- **The idle sweep reaches every session.** `learn::host::idle_session_ids`
  is filtered to the owning app (it swept every app's sessions into one
  graph) and ordered newest first, and `background::idle_sweep` gives its
  three slots per tick only to sessions with work: an unlearned tail, or
  conversation-layer beliefs to consolidate. It used to take the first three
  ids unconditionally, which were always the same three finished sessions. A
  session whose pass fails sits out for 30 minutes so it can't starve the rest.
- **Each session learns on its own provider.** `background::run` takes a
  `traits::SessionChat`; the daemon's `SessionSummarizerFactory` reads the
  session's `provider`/`model` metadata and returns a `SessionSummarizer`
  (local Gemma first, then that provider). The sweep used the sessionless
  chain, whose fallback could be another app's provider.
- **Consolidate audits only changes**, and the nightly maintenance deletes
  `consolidate`/`maintenance` audit rows older than 30 days. The unconditional
  row per visit had written 19.7k rows at 3 a minute.
- **Recall leaves a trace**: `conversation_state.last_recall_ids` is now
  written on every recall, so what was injected can be read from disk.
- The turn-end abort (`cancel_background`) is unchanged and now logs at
  `info`: the fixed sweep picks up any range it cut short.

**Memorabilia**
- **The host sweep drains extraction** after each `maintenance_tick`
  (`memorabilia_host::sweep`). It used to run only at the end of a turn that
  ingested something, five chunks at a time, inside a task the next turn
  aborted. `harvest_turn` now only ingests, and is no longer registered with
  `track_background`: ingest holds no provider slot, and an aborted ingest
  lost the turn's pages.
- **Pending chunks don't decay**, and `Db::finish_extraction` restarts a
  non-deadline chunk's decay clock at extraction. Decay had archived 318
  chunks that were never extracted.
- **The queue head can't stick**: `list_ready_pending_chunks` takes active
  chunks only, and a chunk under `MIN_EXTRACTABLE_CHARS` (16) of text is
  finished with no model call.
- **Extraction falls back to the app's own provider**
  (`SummarizerChain::structured_chat_for_app`, through
  `resolve_provider_for_app`), never the router's global default.
- A failed chunk also writes an `extract_failed` audit row with the error.
- **One-time catch-up** (`Engine::restore_unextracted_batch`,
  `restore_unextracted_v1`): archived-but-never-extracted chunks are set
  active again with a fresh anchor and their vector restored, 50 per tick,
  then extracted like new ones. On the machine that prompted this, that is
  about 1,390 chunks on CPU Gemma: a day or so of background work.

**Observability**
- `daemon.log` is rotated on spawn (`daemon.log.1`, `.2`) instead of truncated
  (`BigTinyV2/client/src/discovery.rs`).
- `/api/pathway/stats` adds `learning {last_learn_at, unlearned_sessions}` and
  `/api/memorabilia/stats` adds `extraction {pending, last_extracted_at,
  last_failure_at, last_failure}`. Both Health panels show them and say when
  work has waited 24 hours with nothing done (`settings/memoryHealth.ts`).

## Audit fixes (1.0.7, engine 2.5.0)

A read-through audit (`AUDIT_2026-11-10.md`) found about seventy bugs and
inefficiencies; this release fixes most of them. The file's section 8 lists
each item as fixed or not done, with the reason.

**Engine API, 2.5.0** (all additive except the decider GET):
- `GET /api/chat/{id}`: one session's row, delegates included. Kitty reads a
  chat's metadata through it and falls back to paging the list on an older
  engine.
- `GET /api/chat/{id}/history?tool_call_id=`: one tool result.
- `POST /api/chat/{id}/compact` with nothing folded adds `skip` (a code).
- `session_title` is also published on `GET /api/apps/me/events`.
- `DELETE /api/chat/{id}` also forgets the chat's own Pathway conversation
  beliefs and state and Memorabilia's unpromoted captures.
- `GET /api/apps/me/decider` no longer returns API keys: `api_key_set` and
  `api_key_fingerprint` instead. Keys are sealed at rest. Kitty compares
  fingerprints; another app that read a key back must do the same.

**Memory engines**: writes outside a transaction take the transaction lock
and nested transactions are savepoints, so a rollback can't undo another
task's write; a learn pass commits in one transaction; reads outside a
transaction use a read-only pool; Pathway's recall candidates are cached
against a trigger-maintained counter (migration 008).

- `GET /api/apps/me/approval-policy` (GET/PUT/DELETE): an app's rule for
  calls the engine approves itself (inside the chat's folders, not a
  sensitive command, not flagged by the shell screen). Kitty sets it at
  attach with its own sensitive-command pattern, so safe calls no longer
  pause and wait on a round trip through Kitty.
- `GET /api/chat/?slim=true` leaves out `memory_slots`.

**Self-hosted latency**: background summarizer calls get a slot of their own
on a multi-slot server and, on a one-slot server, give the slot up when a chat
needs it (a forced compaction excepted); one cache in front of the shared
embedding model serves both memory engines; recall lookups share one budget.
The local summarizer (Windows) asks LiteRT-LM for a 32,768-token window, refuses
a prompt that cannot fit before generating (measured: a 14k prompt fails at the
default window, rather than being silently cut), and compaction sizes chunks to
that window. The System One wire format is shared by the engine and kitty-web
(`bigtiny2_protocol::systemone`).

**Compaction** recovers from overflow: a larger summarizer reply budget with
truncated-JSON recovery, per-chunk commits under a drop-guarded lock, and
forced passes that survive the next turn. Kitty reopens the chat when the
engine's own pass lands.

## Bacon look, kitty-doc split (1.0.8)

**Themes**: the built-in light and dark themes use Bacon's palette (paper and
ink, walnut and lamp-lit paper, bookcloth green). Answers are set in EB
Garamond (bundled from `@fontsource-variable/eb-garamond`), the user's own
turns are a tinted block instead of an accent bubble, the chat is one centred
reading column, corners are 4px/3px, and status panels are tinted rather than
outlined. New optional theme properties are listed in `src/themes/README.md`.

**kitty-doc**: the document library moved out of kitty-tools into
`plugins/kitty-doc/` so Bacon can link it without the MCP server. kitty-tools
re-exports it at the old paths, so no tool or engine call site changed. New in
the Word writer: images (with alt text), footnotes, fenced code, quotes,
strikethrough, nested lists, heading levels 5-6, a serif style template, and
`w:lang` in `docDefaults` instead of on the styles root. `lean_word_write_doc`
embeds an image only from inside the chat's granted folders. Appending to a
document that already has images or footnotes numbers the new ones after the
existing ones and adds no duplicate relationship or content type. The PDF
page renderer (`pdf-render` feature, hayro) is Bacon-only and stays out of
Kitty's builds.

**Bacon notebook server**: Settings → MCP servers can register Bacon's
`bacon-mcp` stdio server as a private row (desktop only, off by default).

## Outputs folder, artifacts drawer, output cards

**Outputs folder.** Every new chat folder is created with an `outputs/`
subfolder (best effort: a failure is logged and never fails the session). The
system prompt of every chat, the built-in one or a provider card's own, ends
with the same instruction (`OUTPUTS_INSTRUCTION`, added once by
`with_outputs_instruction`): files the user asked for go in `outputs/`, working
files stay outside it. It is set when the chat is created, so older chats do
not have it. The engine is unchanged; the text is part of the persona, which is
fixed per chat, so the cached prompt prefix is unaffected
(`BigTinyV2/prompt_determinism.md`).

**Drawer.** The artifacts pane lists exactly the top-level entries of
`<cwd>/outputs` (files and folders), read from disk and polled only while it is
open. On desktop it is always a drawer over the hub's right edge and never
changes the conversation's layout; Android keeps its bottom sheet. It never
opens by itself. New output turns the title-bar button red (`--danger`) until
the drawer is opened; that flag is in memory only. The `show_artifacts` config
field is no longer read or written by the frontend (the Rust field stays so old
config files parse). Attachments and anything outside `outputs/` no longer
appear there. `deriveArtifact` remains, but only to rebuild cards on resume.

**Cards.** When a turn ends (completed or failed) the chat store lists
`outputs/` again, compares with the listing taken when the turn began (new, or
a changed modified time or size), and attaches a card per top-level entry to
the turn's last answer. After a resume, cards are rebuilt from replayed tool
calls whose path is inside `outputs/` (so a shell-only output has a card live
but not after a resume), hidden if the entry is gone, and never flag the drawer.
Descriptions are the file-type label and size, computed locally.

## kitty-web reads JavaScript pages and finds gated documents

`lean_web_scrape` used to give up on two kinds of page that hold their content
in reach: a page that renders client-side, and a report page that asks for an
email address before showing its PDF. Both are mostly answerable without a
browser.

- **Embedded data** (`embedded.rs`). When the DOM extraction is empty or under
  500 chars, the page's own data is read instead if it carries more than twice
  as much: JSON-LD `articleBody`, the `<noscript>` fallback, and every JSON
  value in its scripts (`__NEXT_DATA__`, `__NUXT_DATA__`, Angular `ng-state`,
  `window.__X__ = {…}`, `JSON.parse("…")`), walked generically with a prose
  test rather than one parser per framework. `metadata.extracted_from` says
  which.
- **Root choice.** The extractor took the *first* `<article>`, which on many
  sites is a related-story card (weforum.org: 231 chars of a 12K-char page).
  It now takes the match with the most visible text, and moves on to the next,
  wider root when that is still thin.
- **Alternate versions and the archive** (`alternates.rs`). A thin page is
  retried as its WordPress REST record, AMP page or feed entry. A 403/404/410/
  429/451/5xx, an unreachable site, a bot check or an error page — never a
  401/402 or a page the check calls a paywall — is retried from the Wayback
  Machine: `GET https://archive.org/wayback/available?url=…` →
  `archived_snapshots.closest.{available,status,timestamp}`, then the raw
  snapshot `https://web.archive.org/web/{timestamp}id_/{url}` (the `id_` form
  serves the page as archived, without the toolbar or rewritten links). The
  result carries `metadata.source = "wayback"`, `snapshot_date`, and a message
  saying it is an archived copy that may be out of date. The page's URL is
  sent to archive.org only in these failure cases.
- **HTTP 202 with an empty page is a bot check** (AWS WAF on imdb.com, the same
  shape DuckDuckGo uses), not `SCRAPE_EMPTY`.
- **Time budget.** Fallbacks run only inside 27 s from the start of the call
  (10 s per fetch, none started with under 3 s left), under the engine's 30 s
  tool timeout. The page's own fetch keeps its 30 s timeout, so a page that is
  slow on its own still leaves no room for a fallback.
- **Document candidates** (`discover.rs`). Every page reports up to 8 files it
  points at — `citation_pdf_url`, links to pdf/docx/xlsx/csv, URLs in scripts
  and data attributes, and lead-form redirect targets (`redirectUrl`,
  `followupUrl`, `retURL`, …) — under `metadata.document_candidates` on a
  success, or top-level `document_candidates` on an error (a gated page the
  check calls a paywall still names its PDF).
- **`lean_web_find_document(title, publisher?, file_type?)`**, a new tool
  (the researcher specialist is allowed it): searches `"title" filetype:pdf`
  and the plain title, ranks direct file links first by title overlap, and
  collapses one file served with different query strings.
- **SSRF fix.** The 192.0.0.0/24 reservation was checked as a `/16`, which
  refused all of 192.0.0.0/16 — including WordPress VIP (192.0.64.0/18), where
  pewresearch.org and many news sites live.

Not covered: a page that renders only from an API it calls at runtime
(data.census.gov) still returns `SCRAPE_EMPTY`; that needs a headless browser.

### Fetch fixes

- **HTTP/2.** reqwest's `default-features = false` had turned it off, so the
  scraper sent a Chrome user agent over HTTP/1.1. Measured on 25 sites with
  identical headers: offering HTTP/2 turned a 403 into a 200 on weforum.org,
  homedepot.com, linkedin.com and quora.com, and made mckinsey.com answer
  instead of hang; reuters.com's HTTP/2 endpoint failed at the connection, so
  a connection error is retried once over HTTP/1.1. No site went from 2xx to
  an error.
- **Cookies within a call.** A jar per client, and a client per call (never
  persisted), for sites that set a cookie and redirect to themselves.
- **Charsets** (`decode.rs`). Pages were read as UTF-8 regardless; now a BOM,
  then the header's `charset`, then a `<meta>`/XML declaration in the first
  4 KiB, then UTF-8 if valid, else windows-1252. Applies to pages, fallback
  fetches and the page check.
- **Meta refresh.** A page that gave nothing worth keeping and redirects with
  `<meta http-equiv="refresh">` within 10 s is followed (2 hops at most);
  `metadata.source = "meta_refresh"`. A refresh to a document downloads it.
- **Page response cap.** The page gets 15 s to start answering (the body of a
  large download keeps the client's 30 s), and a timeout now tries the
  archive with what is left of the budget.

## One shell tool (kitty-tools, engine, Kitty)

- **`lean_shell_ro` is gone; `lean_shell` judges each call.** The shared
  `plugins/shell-policy` library sorts a command into a read (one command
  from the system's read list, nothing chained or redirected, no write or
  link-following option) or a write, and finds the paths it reaches. The
  engine (`agent/shell_scope.rs`) asks instead of refusing: a write outside
  the chat's folders, a read outside them unless Settings → Tool permissions
  → Shell reads says anywhere, and anything in a protected folder. Kitty
  judges the same call again before it answers one itself. kitty-tools is
  18 tools on desktop.
- **The description fits the system.** It lists the read commands found at
  start-up (cmd's own on Windows, plus `rg` and Git's Unix tools on the
  PATH), so a model on Windows is no longer told to use `grep`.
- **`cwd` and `timeout_secs`.** The engine fills `cwd` with the chat's
  folder, so a command no longer runs in Kitty's launch folder;
  `timeout_secs` (up to 300) replaces the fixed 30 s for a long build.
- **The locator** (built-in version 3) searches with the shell's listed reads.
  Its `lean_shell_ro` grant now means the shell for reads only.
- **Adaptive Pathway:** `lean_shell_ro`'s learned routing is orphaned;
  `lean_shell` keeps its own.

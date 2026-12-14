# BigTiny V2 — wire contract

`api_version: 3` (the handshake and `GET /api/health` report it; a client
refuses an engine older than it needs). Every route is under `/api`.

The daemon serves several apps at once. Two rules run through everything below:

- **You only ever see your own things.** Another app's session, job, specialist or
  private provider answers **404**, never 403 — "this exists but is not yours"
  is itself a disclosure.
- **Visibility and mutability are different questions.** You may *use* a shared
  provider or MCP server; you may not reconfigure one. That is **403**.

## Authentication

`X-API-Key: <key>` on every route except `/api/health`.

Keys are issued by registration, survive daemon restarts, and are stored only
as a SHA-256 hash — a leaked database yields no usable credentials, and a lost
key cannot be recovered from the daemon.

### Getting a key

1. Read the handshake at `%APPDATA%/BigTinyV2/daemon.json` (`~/.bigtiny-v2/`
   elsewhere).
2. `POST /api/apps/register` with `X-Registration-Token: <registration_token>`
   from that file, body `{"app_id", "display_name"}`.
3. Store the returned `api_key` in your own secret store. Registering again
   with the same `app_id` is **409**, never a reissue — otherwise anyone who
   can read the handshake could take over an existing app's identity.

The registration token is per-launch and authorizes registration only. The
handshake file is readable by any process running as the user, so this is a
boundary against *accidental* cross-app interference, not against local
malware: anything that could read the file could read your issued key too.

## Discovery

`GET /api/health` — unauthenticated, so a client can poll readiness and
validate a handshake before it has a key.

```json
{"status":"ok","instance_id":"<per-launch>","api_version":3,"local":{}}
```

Before attaching, check all three: the handshake's `pid` is alive, its process
name contains `bigtiny2-daemon`, and `instance_id` here matches the file's. A
live PID on the recorded port is *not* proof — the daemon may have restarted
and been handed the same port, in which case its registration token and
database generation differ from the file you read.

Attaching to a daemon older than your `api_version` should be a clear error.
Never a silently wrong-shaped call.

## Sessions

| Route | Notes |
|---|---|
| `POST /api/chat/` | `{cwd?, mode?, name?, provider?, model?}` to `{session_id}` |
| `GET /api/chat/` | `?limit&offset`; `total` is scoped to you; `?slim=true` leaves out each row's `memory_slots` (2.5.0) |
| `GET /api/chat/{id}` | one session's row, the shape of a `GET /api/chat/` entry; delegates included (2.5.0) |
| `PATCH /api/chat/{id}` | rename |
| `DELETE /api/chat/{id}` | 404 if it matched nothing; also forgets what the memory engines kept for that chat alone (2.5.0) |
| `PATCH /api/chat/{id}/config` | shallow-merges metadata; see "Reasoning effort" below |
| `GET /api/chat/{id}/history` | bare array; `?tool_call_id=` returns only that call's result row (2.5.0) |
| `POST /api/chat/{id}/send` | `{message, images?, debate?}`; SSE stream, below. `debate: {panel: [provider ids]}` arms a debate for this turn (2.7.0, see "Debates") |
| `GET /api/chat/{id}/stream` | rejoin a turn in progress |
| `POST /api/chat/{id}/fork` | the fork belongs to the forking app |
| `POST /api/chat/{id}/cancel`, `/compact`, `/approve` | `/compact` with nothing folded answers `{compacted: false, reason, skip}`; `skip` is `disabled`, `lock_held`, `nothing_to_fold`, `below_threshold`, `summarizer_failed` or `storage_failed` (2.5.0) |
| `GET /api/chat/{id}/stats`, `/timings`, `/pending` | |

**Approving a paused call.** `POST /api/chat/{id}/approve` takes
`{action_id, decision, args_pattern?, message?}`. `decision` is `allow`,
`always_allow`, `reject` or `revise` (2.8.0). `revise` does not run the call:
the user's `message` (required, 400 without one) goes back to the model as
the call's result, so it changes what it proposed and calls again. `message`
may also explain a `reject`, which the model then sees instead of a bare
denial. The resulting `hitl_resolved` event carries the decision in `content`
and the message in `reason`.

**Always-ask tools** (2.8.0). Some calls are themselves questions for the user:
`submit_research_plan`, plus any name in `hitl.always_ask_tools`. Every call
pauses, whatever stored rules, allow patterns, the app's automatic approval or
a delegate's `tool_allow` say, and waits up to 24 hours instead of the usual
hour. A delegate cannot answer one: it refuses as for any approval.

**Reasoning effort.** A session's `thinking_effort` metadata key (a string,
set through `PATCH /api/chat/{id}/config`) is translated per provider dialect
on every turn. `""` or absent: no effort sent, the model's own default.
`off` or `none`: reasoning off. `on`: reasoning on with no grade (toggle-only
models). Anything else (`minimal`, `low`, `medium`, `high`, `xhigh`, `max`,
or a self-hosted template's own level) is sent **verbatim**: the caller is
expected to send only levels it detected for the model.

| Dialect (`provider_dialect`) | Graded level | Off | On |
|---|---|---|---|
| `openai`, `fireworks`, `deepinfra` | `reasoning_effort: <level>` | `reasoning_effort: "none"` | nothing |
| `openrouter` | `reasoning: {effort: <level>}` (or `{max_tokens}` under a reasoning cap) | `reasoning: {enabled: false}` | `reasoning: {enabled: true}` |
| `custom_openai`, `ollama` | `chat_template_kwargs: {enable_thinking: true, reasoning_effort}` + top-level `reasoning_effort` | `enable_thinking: false` | `enable_thinking: true` |
| `anthropic`, provider `config.anthropic_thinking: "adaptive"` | `thinking: {type: "adaptive"}` + `output_config: {effort}` | `thinking: {type: "disabled"}` | `thinking: {type: "adaptive"}` |
| `anthropic`, `anthropic_thinking` absent or `"budget"` | `thinking: {type: "enabled", budget_tokens}` (4096 / 16384 / 32768) | no `thinking` | top budget |

A 400 that rejects the effort control is reported as a `provider_error` with
`error_type: "effort_rejected"` and is not retried.

**Delegate effort** (2.3.0). A provider's `config.delegate_effort` is the level
a delegate hosted on it runs at — a level that model accepts, never `off`
(Kitty sends `low`, else the ladder's lowest grade, else `on`). It becomes the
delegate session's `thinking_effort`, the level its reasoning budget drops to
when spent, and the level of its schema-constrained final pass. Absent: the
delegate sends no effort and runs at the model's own default.

**Turn limits** (API 3). `max_steps` caps the model calls in a turn.
`max_tool_calls` caps the tool calls: every call counts, each call in a
parallel batch included, in the order the model wrote them
(`request_more_steps` and calls whose arguments could not be read do not). A
call past the cap is not run, and its result is
`Tool {name} was denied by the user: Tool-call budget reached (N/N). Stop
searching and complete your response now using the evidence already
retrieved.` The count starts again each turn.

**Memory off** (API 3). `memory_off: true` keeps both memory engines out of the
session: nothing is recalled into its prompt and nothing is learned from it,
as for a delegate's session. A cartridge stage's session is set this way.

**One turn per session.** A second concurrent `POST /send` is **409**. To run
work in parallel, use several sessions — that is what `parent_session_id`
groups. Rejoining a running turn is `GET /{id}/stream`, which is a different
thing from starting one.

**Turns per app** (2.6.0). An app may run at most `agent.max_turns_per_app`
interactive turns at once across all its sessions (default 16; `0` is no
limit). Past it `POST /send` is **429** with `Retry-After: 5` and
`{"error", "reason": "app_turn_limit"}`. Other apps are unaffected.

## Streaming

`data: {json}` terminated by a blank line, optionally preceded by `id: <n>`.

15 event types: `llm_delta`, `reasoning_delta`, `llm_stop`, `tool_start`,
`tool_finish`, `hitl_pause`, `hitl_resolved`, `error`, `model_failover`,
`subagent_status`, `session_status`, `session_title`, `compaction`,
`provider_error`, `llm_timing`.

A derived `session_title` lands after the turn's terminal frame, so since 2.5.0
it is also published on the owning app's event stream
(`GET /api/apps/me/events`), next to approvals and scheduled runs.

`is_last: true` marks a terminal frame. Note it is **omitted when false**, as
are all defaulted fields — deserialize with defaults, or the daemon's own
output will not parse. (`recoverable` defaults to **true** when absent.)

### Resuming

`GET /api/chat/{id}/stream` with `Last-Event-ID: <n>` replays everything after
`n`, then follows the live turn. Without the header you get the whole retained
buffer: up to 512 events and 4 MiB per turn (2.6.0). A finished turn's tail stays
replayable for 10 minutes, after which `/stream` has nothing to replay and
`/history` is the record.

**Only structural events carry ids and are replayable.** Text deltas are
best-effort: the send path drops them under queue pressure rather than stalling
the turn, so they were never recoverable. A resume that lost text is announced
with a `session_status` of `ResumedWithGap` before the replay — a gap you know
about can be repaired by reading `/history`; one you do not know about cannot.

## Jobs

Detached work: a turn with no stream attached, so it survives your process
exiting.

| Route | Notes |
|---|---|
| `POST /api/jobs` | `{prompt, session_id?, parent_session_id?, provider?, model?, name?}` to `{job_id, session_id}` |
| `GET /api/jobs` | `?status&limit` |
| `GET /api/jobs/{id}` | |
| `DELETE /api/jobs/{id}` | cancel; **409** if already terminal |

States: `pending`, `running`, then `succeeded` / `failed` / `cancelled`, plus
`interrupted`.

**`interrupted` means the daemon stopped mid-job and it was *not* re-queued.**
A turn may have executed tools with side effects, and silently re-running it
would repeat them. Resubmitting is your decision.

An app runs at most `agent.max_jobs_per_app` jobs at once (default 4; `0` is
no limit); the rest wait as `pending` and start in order (2.6.0). A `pending`
job has run nothing, so one still waiting when the daemon stops is resumed when
it next starts, and one cancelled while waiting never starts.

Jobs queue at background priority, so a batch never delays another app's
interactive chat.

## Cartridges (API 3)

A cartridge is a slash command the engine runs from a declarative definition:
the variants it can run and each variant's stages, every stage one turn in a
session set up the way the cartridge was tuned (`docs/CARTRIDGES.md` in the
Kitty repository is the format). The built-ins are `critique` and
`deepresearch`; an app may register its own, which only it sees.

| Route | Notes |
|---|---|
| `GET /api/cartridges` | `{cartridges}`: the app's own, then the built-ins. Each is `{id, version, name, description, builtin, shadowed, command: {name, hint, input, default_request}, default_variant, variants: [{id, when, triggers, stages: [{id, tools}]}], output_file}`, without prompt text. A built-in one of the app's own replaces is `shadowed: true` |
| `POST /api/cartridges` | `{manifest, files: {path: text}}`: register one of the app's own, or replace it by id. **201** with its entry; **422** `{error, problems: [...]}` lists every problem; **409** when another of the app's cartridges has the command. At most 256 KiB and 32 files |
| `DELETE /api/cartridges/{id}` | **204**; **404** for a built-in or another app's |
| `POST /api/chat/{id}/cartridge` | `{command, text?, documents?, variant?}`: start a run tied to the chat. **202** with the run. **404** for an unknown command, **400** for an unknown `variant` or a `draft` command with no document, **409** while the chat has a turn or a run in progress, or `{error, missing_tools}` when the app lacks a tool the variant needs |
| `GET /api/chat/{id}/cartridge-runs` | `{runs}`, newest first |
| `GET /api/cartridge-runs/{run_id}` | the run |
| `POST /api/cartridge-runs/{run_id}/cancel` | stops the running stage; the run ends `cancelled`. A run already over is returned as it is |

**Which variant.** `text` is the user's words after the command; documents
are never read for this. A non-default variant runs when `text` contains one
of its triggers as a whole phrase, or when the app's decision model has the
`cartridge_variant` use on and answers its `when` question with a confident
yes (`thresholds.cartridge_variant_min`, default 0.85). Otherwise the default
runs. `variant` names one outright (a card's "run the other one").

**A run.** The chat gets the user's request at once, as a user message: the
command line, then each document after a `---` line. Each stage then runs in
a session of its own, a child of the chat (`parent_session_id`), with the
cartridge's persona as `persona_override`, the stage's tools as `tool_allow`
(pre-approved), `max_steps`, `max_tool_calls`, `thinking_effort`, the chat's
provider and model, and `memory_off`. A stage's final text is what it wrote
after its last tool call, else the last text it wrote before one. A stage
that runs past its time limit is stopped and keeps what it wrote. A stage
that ends with nothing written fails the run. When the last stage finishes,
its text is added to the chat as an assistant message and, for a cartridge
with `output_file`, saved in the chat's `outputs/` folder.

The run:

```json
{"id": "...", "session_id": "<chat>", "status": "running",
 "cartridge": {"id": "deepresearch", "version": "0.4.0", "name": "...", "command": "deepresearch"},
 "variant": "multishot", "variants": ["oneshot", "multishot"], "default_variant": "oneshot",
 "choice": {"variant": "multishot", "reason": "trigger", "trigger": "multishot"},
 "choice_reason": "asked for \u201cmultishot\u201d",
 "request": "...",
 "stages": [{"id": "wave1", "session_id": "...", "status": "done", "tool_calls": 9}],
 "current": {"stage": "wave2", "session_id": "...", "step": 3, "tool_calls": 4,
             "tools": [{"call_id": "...", "name": "lean_web_scrape", "status": "running"}],
             "text": "<the stage's text since its last tool call, last 4000 characters>"},
 "deliverable": null, "output_path": null, "error": null,
 "created_at": "...", "updated_at": "..."}
```

`status` is `running`, `done`, `failed`, `cancelled` or `interrupted` (the
engine stopped mid-run; a run is never resumed). A stage's `status` is
`pending`, `running`, `done`, `timed_out`, `failed` or `cancelled`. `reason`
is `trigger`, `decision_model` (with `probability`), `default` or
`requested`. `current` is present only while a stage runs.

**Progress.** `cartridge_progress` events go on the app stream and on the
chat's stream when it has one: `run_id`, `session_id` (the chat), `content`
(the status) and `run` (the object above). One is sent when the run starts,
at each stage, step and tool call, at most every 400 ms for text, and when it
ends.

## Deep research (2.8.0)

Retiring: `/deepresearch` is now the `deepresearch` cartridge, and these routes
go in the next step of API 3.

A brief turned into a sourced deliverable over a budget of **turns**, default
4: research waves, then a critique and a write-up, which are always kept
back. So 4 turns are 2 waves, and the range is 3–20.

| Route | Notes |
|---|---|
| `POST /api/research` | `{session_id, brief, max_turns?}` to `{research_id, status, max_turns, instructions}`; **409** while the chat has a run in progress |
| `GET /api/research/{id}` | the run (below) plus `contract` and `plan_markdown` |
| `GET /api/research/{id}/entries` | `?kind`; the ledger: `{seq, wave, kind, status, cells, sections, entry}` |
| `POST /api/research/{id}/cancel` | stops the step and delegates in flight; the ledger stays |
| `GET /api/apps/me/research` | `?session_id&limit`; `{runs}`, newest first |

**How a run goes.** Starting one runs nothing. Send the `instructions` with
the brief as an ordinary turn on that chat (turn 0). That turn calls
`submit_research_plan`, an always-ask tool, so it pauses for the user:

- `allow` starts the run.
- `revise` with a `message` sends the user's words back, and the model submits
  a revised plan.
- `reject` ends turn 0. A run whose turn 0 ends with no approved plan is
  cancelled.

After approval the daemon drives the run in the background, surviving the
client:

- **Each wave:** a planner on a fresh child session reads a bounded projection
  of the ledger, not a transcript. It records leads, sets a frontier, and the
  frontier's tasks run as parallel delegates. These are the `researcher`,
  `summarizer` and `analyst` definitions, answering in one report shape.
- **The critique:** one or two critics. The second runs on a different model
  when one is eligible. Gaps they name get one targeted search.
- **The write-up:** written section by section from each section's slice of
  the ledger, checked mechanically (every `[L#]` must be a usable finding),
  checked against the cited evidence, rewritten once, then numbered against a
  source list.

The report is appended to the chat as an assistant message and saved as
`<chat_dir>/outputs/<slug>.md`. A `.docx` is saved too when the plan asks for
Word.

**The ledger is append-only.** It holds entries of these kinds: `finding`,
`source`, `question`, `lead`, `dead_end`, `entity`, `defect` and `task`. What
became of an entry (`answered`, `pursued`, `duplicate`, `disputed`,
`superseded`, `resolved`) is derived from links.

**Every frontier is held to a rule.** Once there are findings, the wave must
record leads drawn from them (`derived_from`), at least one of them a
productive tangent. The frontier must carry a tangent task, and once leads
exist, at least half its tasks must pursue one. `research_set_frontier`
refuses a frontier that breaks this, saying why.

**Progress.** `research_progress` events go on the app stream and the chat's
stream:

- `research_id` names the run.
- `content` is its status: `planning`, `researching`, `critiquing`, `writing`,
  `done`, `failed` or `cancelled`.
- `tool_args` carries the detail: `turns_used`, `max_turns`, `waves`,
  `findings`, `sources`, `open_questions`, `open_leads`, `tangents_paid_off`,
  `coverage` per cell, `steps` with their sessions, the current `step`, and
  `tokens_used`.

While a step runs, the daemon also publishes every 10 s, and after each
researcher reports, with an `activity` object in the detail:

- `step` and `step_started_ms`.
- `last_activity_ms`: the latest message saved by any session working for
  the run.
- `stall_after_secs`: one delegate's time limit plus two minutes. Silence
  longer than that means the run may be stuck.
- `workers`: each planner or delegate with a turn in progress
  (`session_id`, `label`, `doing`, `started_ms`, `last_ms`). `doing` is its
  latest tool call in words, such as `searching: …` or `reading sos.ca.gov`.

`GET /api/research/{id}` returns the same `activity` for a live run.

A researcher's findings are written to the ledger as soon as it reports, not
at the end of its wave.

**Milestone notes.** After each wave and after the critique, the daemon
appends a short assistant message to the chat. It says what the wave did
(tasks, leads followed, tangents, new findings and sources, tasks that ran out
of time), the coverage so far, a few new findings and what comes next. The
`research_progress` event that follows carries `step: "wave_done"` (with
`wave`) or `"critique_done"`. When the chat's history is built for a model,
back-to-back assistant messages without tool calls are joined into one.

A run interrupted by a restart resumes at its next step. One still waiting for
plan approval is cancelled.

The ledger tools reach the model through the in-process `research` MCP server,
which an app registers like `specialists`. The daemon withholds them from every
session without a research role.

## Admin

| Route | Notes |
|---|---|
| `POST /api/admin/restart` | `{force?}`; refused while another app is attached or any turn is running |
| `GET /api/admin/stats` | the daemon's growth counters (2.6.0): `private_bytes`, `turns_running`, `turns_by_app`, `jobs_by_app` and their limits, `providers` (`in_flight`, `limit`, `waiting` each), `replay` (`buffers`, `bytes`), `embed_queue` (`interactive`, `background`), `background_work`, `workspace_snapshots`. For diagnosis; the shape may grow. |

## Providers

`GET /api/providers` returns your own plus the shared pool, each with live
queue state:

```json
{"id":"p1","name":"local","has_api_key":true,
 "queue":{"concurrency":4,"in_flight":2,"queue_depth":7,
          "my_queue_depth":3,"slots_source":"probed"}}
```

`concurrency` is what the endpoint actually serves at once — your configured
`parallel_slots` if set, else probed from llama.cpp's `/props`, else the
default (`slots_source` says which). The default is 1 for a self-hosted
`custom_openai`/`ollama` endpoint and for `local`, 8 otherwise. "Self-hosted"
is the provider's `config.hosted: false`, or, when `hosted` is absent, a base
URL on loopback, RFC 1918, link-local, unique-local or Tailscale
(`100.64.0.0/10`, `*.ts.net`), or a `.local`/`.lan`/`.internal`/single-label
name (2.3.0 — before it, every `custom_openai` endpoint got 1, including hosted
APIs saved under that dialect). Pace against it rather than
discovering the limit as latency. `my_queue_depth` distinguishes "the endpoint
is busy" from "*I* have a backlog".

API keys are never echoed back; `has_api_key` is a boolean.

`POST /api/providers` takes `"shared": true` to put a provider in the pool
every app can see. Shared rows are **403 to modify, including for their
creator** — a row every app routes through is not one client's to repoint.

`PATCH /api/providers/{id}`, `DELETE`, `POST /{id}/test`, `GET /{id}/models`.

## MCP servers

Same model: `GET|POST /api/mcp/servers`, `PATCH|DELETE /{id}`,
`POST /{id}/connect`, `GET /{id}/tools`. `"shared": true` on create.

A shared server's `command` is what *every* app's agent loop executes, so
shared rows are 403 to modify or connect.

## Specialists

A **specialist** is a named delegate agent the model can call mid-turn through
the built-in `call_specialist` tool. It runs in its own session, with its own
model pin, its own tool allow-list, and a required JSON answer shape — so its
tool calls never enter the calling session's transcript and the caller sees only
the result.

| Route | Notes |
|---|---|
| `GET /api/specialists` | your own, plus the built-ins you have not shadowed |
| `POST /api/specialists` | `{name, description, system_prompt, provider?, model?, tool_allow?, response_schema?, max_steps?, host_policy?, enabled?}` to `{id}`; also the edit path |
| `DELETE /api/specialists/{id}` | your own only; **403** on a built-in |
| `POST /api/specialists/{name}/run` | `{request, refs?, session_id}` to `{ok, ran_on, notes, result}` — runs to completion |
| `GET /api/specialists/runs` | the last 100 delegate runs, for diagnosing what routed where |

`description` is the only text the calling model reads when deciding whether to
delegate, so a vague one does not fail loudly; it just gets used for the wrong
things.

`tool_allow` is enforced at dispatch, not merely used to shape what the delegate
is offered — a model calling a tool it was never shown is refused. A name no
connected server provides is a **400** at write time rather than a surprise at
run time. An empty array means *no* tools, never "unrestricted".

Built-ins (`researcher`, `summarizer`, `locator`, `extractor`, `analyst`) are
seeded by the daemon and shared by every app: **403** to modify or delete. A
built-in row stored from an older definition (`builtin_version` below the
engine's) is refreshed at start-up, keeping its `enabled` flag (2.3.0; before
it, an install kept its first definitions forever).
POSTing one's name creates your own definition that shadows it for you alone;
deleting that reverts to the built-in.

Delegates run at background priority, cannot start delegates of their own, are
capped by `agent.max_concurrent_specialists`, and are cancelled when their parent
session is or when they exceed `agent.specialist_timeout_secs`. A run that needs
human approval refuses immediately and says so in its answer rather than waiting
for an approver that does not exist.

**Host selection.** A delegate does not simply run wherever the parent did. The
daemon scores every provider visible to the app — tool support and health are
hard gates, then whether it shares a single KV slot with the parent (a hosted
endpoint never does, whatever its slot count), its concurrency (a hosted
endpoint's default counts; a self-hosted guess does not), and (when Kitty supplies them) `cost_tier` and `capability_rank`
from its own provider config. A specialist's `provider`/`model` pin wins if it is
still eligible; if it is not, **both** are dropped together, because a model
chosen for one provider is not meaningful at another. The result names what it
actually ran on in `ran_on`, and any degradation in `notes`.

`agent.subagent_model_deny` (exact ids or `prefix*`) is checked at final
resolution, including the step that would otherwise fall back to the parent's own
model — so a denied model is refused rather than used as a last resort, and the
refusal names the pattern. The list is also copied into the delegate's own
session metadata, because host selection is not the last word on which model runs:
the turn loop re-resolves the provider at step 0 and again on every failover, and
neither knows a specialist is asking. A delegate placed on a permitted host will
decline a failover onto a denied one and stay where it is.

**Reasoning budget.** Each delegate gets one, from its own `reasoning_cap` or
`agent.specialist_reasoning_fraction`. Enforced by a per-run accumulator in the
agent loop rather than on the wire, because only Anthropic and OpenRouter accept
a budget field — the other dialects would silently ignore one. Exceeding it
drops the rest of the run to the host's `delegate_effort` (2.3.0; it used to
drop the effort entirely, which on most models meant their own, higher default)
and tells the model to finish; it never aborts, because the delegate still owes
its caller a report.

**The final answer.** After the tool loop, a schema'd delegate is asked once
more, with tools withheld and the schema attached, at its `delegate_effort` and
with at least 8192 tokens of room (bounded by the window). The schema reaches
the wire as `response_format: json_schema` (OpenAI, OpenRouter and the other
hosted dialects), `format` (llama.cpp, Ollama), `output_config.format: {type:
"json_schema", schema}` on an Anthropic provider with `anthropic_thinking:
"adaptive"` (2.3.0 — current Claude models reject a forced `tool_choice`; the
schema sent there is closed with `additionalProperties: false` and stripped of
the constraints structured outputs reject, and the answer is still validated
against the full schema), or a forced tool on older Anthropic models. One retry
follows a rejected shape, a truncated answer (with twice the room) or a
transport error. If both passes fail, the delegate's last prose comes back on
the failure as `How far it got: …`, as it does after a timeout.

**Per-session switch.** A session whose metadata has `specialists_disabled:
true` (set through `PATCH /api/chat/{id}/config`) is never offered
`call_specialist`, `await_specialists` or `list_specialists` — they are left
out of its tool list, not offered and refused — and a call to one anyway is
refused at dispatch. Absent or `false`: specialists are on. A fork copies the
session's metadata, so it inherits the switch (2.3.0).

**When the model delegates.** `call_specialist`'s description states the rules
as rules: delegate only self-contained work that needs many tool calls and can
run while the model does something else; never a single lookup, file read or
command, anything answerable from the conversation, anything finishable in
about three tool calls, or a follow-up to the user's last message; when unsure,
do it directly; batch independent pieces into one call (2.3.0).

Delegate sessions are marked `delegate: true` in their metadata and skip the
memory hooks (pathway, memorabilia and pre-flight recall) and the post-turn
passes (compaction, pathway learn, memorabilia harvest): their "user" is
another model, and nobody continues their transcript.

The wrap-up reserve before a delegate's deadline is `min(120 s, 2/5 of its
budget)`, enough for a wrap-up reply and both final passes.

**Fan-out.** A specialist with `fan_out: "per_ref"` (built-in `extractor` and
`summarizer`) turns one call carrying N refs into N delegates, returning
`{succeeded, failed, results[]}`. A failure is per element, never for the batch.
Refs are capped at 32, and the whole batch shares one deadline of three times
`specialist_timeout_secs` — a per-run ceiling bounds one child, and thirty-two
children against three permits is eleven waves of it with the parent's tool call
blocked throughout. A source the batch did not reach is reported as such, so a
caller can re-run just the ones that are missing.

**Debates** (2.7.0). A specialist with `host_policy: "caller"` has its host
named by the calling model, per call, in `call_specialist`'s `host` argument,
and runs only in a turn the app armed by sending `debate: {panel: [...]}` with
`POST /send`. The panel is the app's opt-in for that turn alone:

- A call outside an armed turn is refused, telling the model to voice the
  debate itself. A missing `host` is answered with the panel; a host not on it
  is refused.
- A chosen host skips the subagent role (`never` included) and
  `agent.subagent_model_deny`, but not health, tool support or the minimum
  context. It serves its own configured model, thinks at its own default rather
  than `delegate_effort`, and never fails over: the delegate's metadata carries
  `host_pinned: true`, and a pinned host that is unavailable at step 0 ends the
  run with an error rather than moving it.
- The panel is dropped when the turn ends, however it ends.
- `debate_order({personas, rounds})` returns a fresh random speaking order for
  each round from round 2 on; it is refused outside an armed turn.
- The first armed turn sets the session's `debate_used: true`. Until then the
  session is not offered `debate_order`; from then on it always is, because the
  tool list only grows. `list_specialists` shows a caller-hosted specialist only
  while a debate is armed.

Progress reaches a watching client as `subagent_status` frames carrying the
*child's* session id, so its full transcript stays readable through
`GET /api/chat/{child}/history` when the report was not enough.

## Plugins

A **plugin** hooks the agent loop and gets a per-app instance; an **MCP
server** provides tools and gets per-app selection. Different things, different
routes — see `PLUGINS.md`.

`GET /api/apps/me/plugins` reports the *effective* state plus `explicit`, which
distinguishes a choice from an inherited default.

`PUT /api/apps/me/plugins/{plugin}` `{enabled}`; `DELETE` returns to the daemon
default. Disabling closes any live instance, so it costs nothing rather than
merely hiding tools.

## Automatic approval (2.5.0)

`GET /api/apps/me/approval-policy` → `{policy | null}`. `PUT` `{auto_allow,
shell_sensitive_pattern?}` (400 on a pattern that does not compile); `DELETE`
removes it. With `auto_allow`, a tool call that would otherwise pause under the
default `always_ask` policy (no stored rule, no pattern decided it, not
escalated by containment) runs without pausing when every path it names is
inside the session's allowed folders, its shell command does not match
`shell_sensitive_pattern`, and the app's decision-model shell screen (if on)
does not flag it. Anything else pauses as before.

## Memory learning model (2.9.0)

`GET /api/apps/me/learning-model` → `{learning_model | null}` (`null` means
`auto`). `PUT` one of `{"kind": "auto"}` (the local helper model, else the
chat's own provider), `{"kind": "chat"}` (the chat's own provider first, the
helper model only if it fails) or `{"kind": "provider", "provider_id",
"model"?}` (one of the app's provider rows, optionally with a model override;
400 on an empty id). `DELETE` returns to `auto`. Applies to adaptive-pathway's
extraction and cross-session synthesis and to memorabilia's extraction, read
per call. A chosen provider that fails falls back to `auto`, so learning never
stops on a broken choice. A pass about no one chat (synthesis) uses the app's
own provider, never another app's.

## Overnight learning: daytime passes (2.9.0)

`/api/apps/me/overnight` settings gain `idle_micro` (default `true`): outside
the window, after 7 minutes idle on mains power, a short bounded pass runs (two
memorabilia extractions, one pathway session, no analogy pass), at most every
30 minutes per app. Daytime passes (this and the catch-up) also wait while
something else loads the machine: CPU at or above 50%, or (Windows) the GPU's
3D engines at or above 40%, sampled over a second and reused for a minute.

## Memorabilia: moving to the live embedding space (2.13.0)

`GET /api/memorabilia/migration` → `{live_space, chunks_pending,
claims_pending, needed, running, migrated, started_with, estimate_seconds |
null, last_error | null}`: the calling app's active chunks stored under an
earlier embedding model and active claims with no vector in the live space.
Recall searches only the live space, so these are unreachable until moved.
`needed` is false with no semantic model loaded (`live_space` is then empty).
The first call with rows pending embeds three of them to measure the rate
(about a second); `estimate_seconds` covers what is left. `POST` starts a run
in the background and returns `{started, status}`; `started` is false when one
is already going. The overnight pass moves the same rows a batch at a time and
skips while a requested run is going. Both: `{"error": ...}` when memorabilia
is off.

## Decision model

An app may point the engine at a **decision model**: a small classifier that
answers typed questions (yes/no, pick one, rate) over a piece of text in one
forward pass — Liquid's d1 served by `llama-server` today. The engine uses it,
per app, to make things it already does cheaper or sharper; every use fails
open, so a missing, slow or unreachable model leaves behaviour exactly as it
was. See `daemon/src/decider/` and `prompt_determinism.md`.

`GET /api/apps/me/decider` → `{config | null, dialects[], default_thresholds}`.
Since 2.5.0 `config` never carries an API key: each endpoint (and `secondary`)
reports `api_key_set` and, when set, `api_key_fingerprint` (the first eight
bytes of the key's SHA-256, hex). Keys are stored sealed under the engine's
at-rest key.

`PUT /api/apps/me/decider` replaces the app's configuration (400 on an unknown
dialect, a bad URL or duplicate group names); `DELETE` removes it.

```json
{
  "dialect": "systemone",
  "url": "http://127.0.0.1:8080",
  "model": "d1-3B-Q8_0.gguf",
  "features": {"tool_gating": true, "learn_gate": true, "recall_rerank": true,
               "ingest_gate": true, "page_classify": true, "search_rerank": true,
               "compaction": true, "shell_screen": true, "cartridge_variant": true},
  "thresholds": {"tool_gating_add": 0.6},
  "tool_groups": [{"name": "office", "description": "reading Word, Excel or PDF",
                   "tools": ["lean_word_*", "lean_pdf_*"], "always": false,
                   "file_types": [".docx", ".pdf"]}],
  "cache_ttl_secs": 300
}
```

A missing feature is off. `thresholds` needs only the overrides; the rest take
the defaults. `tool_groups` is the app's own catalog (a trailing `*` matches a
prefix); a tool in no group is never gated. A group's `file_types` load it
outright when a file of that type is attached (the message's `Files provided by
the user:` list, or on a chat's first turn its `attached_paths`). `page_classify` and
`search_rerank` are read by the app's web tools, not the engine.

`GET /api/apps/me/decider/stats` → `{features: {name: {calls, answered,
failed, acted}}}` since the engine started (`acted` = an answer changed what
the engine did).

`POST /api/apps/me/decider/probe` `{dialect?, url}` → `{ok, model, rtt_ms,
error}`, without saving anything.

`POST /api/apps/me/decider/screen-command` `{command}` → `{risk, flagged}` (the
`shell_screen` feature), or `{risk: null, flagged: false}` when it is off or had
no answer. **Escalation only**: an app holds a flagged command for a person and
decides anything else exactly as it would have.

**Tool gating** keeps a chat's tool set in its metadata (`tool_gate`) and adds
a loop-only tool, `load_tool_group`, while gating is on. Usage entries in
`metadata.usage[]` carry `cache_read_tokens` / `cache_creation_tokens` when the
provider reports them.

## Embeddings

`POST /api/embeddings`, served from the daemon's in-process model.

- `{"prompt": "text"}` returns `{"embedding": [...], "model", "dims"}`
  (Ollama-shaped)
- `{"input": ["a", "b"]}` returns `{"embeddings": [[...]], "model", "dims"}`

Batch up to 256. A failed row fails the whole request rather than returning a
short array — a silently misaligned index is worse than an error. **503** means
no embedding model is configured, which is distinguishable from a wrong URL.

## Search

`GET /api/search?q=&session_id=&limit=` — full-text across your own history.
Scoped by joining through session ownership in the query itself.

## Apps

`GET /api/apps` (no secrets), `GET|PATCH /api/apps/me`
(`{default_provider_id, default_model}`), `DELETE /api/apps/{id}` — self only;
cross-app revocation would be a denial of service.

**Provider selection is per app.** An explicit pin wins, then your
`default_provider_id`, then the healthiest provider you can see. There is no
daemon-global "active provider" to fight over.

## Errors

`{"error": "..."}` with:

| Code | Meaning |
|---|---|
| 400 | malformed request |
| 401 | missing or invalid key |
| 403 | visible but not yours to modify (shared rows) |
| 404 | does not exist, **or is not yours** |
| 409 | conflict: turn in progress, app id taken, job already terminal |
| 502 | provider reachable but failing |
| 503 | capability not configured on this daemon |

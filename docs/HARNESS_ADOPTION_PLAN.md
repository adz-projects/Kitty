# Plan: BigTiny v3, step 1. Cartridges as the engine's extension system

Branch: `bigtinyv3` (from `main` at `dde624c`). Date: 2026-12-13.

Sources: `D:\Coding Projects\Kitty\Harness`, specifically the three cartridges (`critique` 0.3.0,
`critique-verify` 0.3.0 and `scholarly-research` 0.4.0), `cartridge-spec.md`, and the runner that executed
them (`trainer/runner.py`, `trainer/bigtiny.py`).

## 0. Why, and what this step delivers

Each slash command so far was built by hand, end to end:
- a flag on `send_prompt` (`debate`, `critique`, `research`, `tidy`, `schedule`, `ssh`);
- a Kitty module (`bigtiny/debate.rs`, `critique.rs`, `research.rs`, `tidy.rs`, `schedule.rs`, `ssh.rs`,
  about 3,900 lines together);
- usually an engine module (`research/`, `tidy/`, `schedule_draft/`, `ssh_draft/`);
- a card, and a parser in the composer.

Bacon gets none of them unless they are rebuilt there.

The Harness showed a better unit. A **cartridge** is a declarative folder: run settings, a capability card
and prompts. Cartridges can be evolved offline against traces, and they carry over without code. BigTiny v3
makes the cartridge the engine's extension point:
- the engine loads, validates and runs cartridges;
- the apps only discover them, launch them and render a generic run card;
- adding a command means adding a cartridge folder, not touching four codebases.

**Step 1 (this plan):**
- the cartridge system in the engine;
- `/critique` and `/deepresearch` rebuilt as its first two cartridges, faithful to the Harness;
- the ledger-based research system retired;
- the researcher's PDF gap fixed.

The other slash commands move over in later steps (§7).

### Decisions taken

| Decision | Effect |
|---|---|
| `/deepresearch` is the only research command | Defaults to **one-shot**; the **multishot** (three-stage) variant runs when the user asks for it |
| `/critique` is the only critique command | Defaults to no tools; the **fact-check** variant (web search, at most 5 calls) runs when the user asks for it |
| Research prompt examples stay verbatim | The cartridges are copied byte for byte |
| Ledger research is retired | Engine code, routes, MCP server and Kitty UI are removed (§5) |
| The researcher's PDF gap is fixed | The specialist gets the PDF/document readers (§5) |

---

## 1. The tested conditions the built-ins must reproduce

Every Harness run used one BigTinyV2 session per context. The system prompt was the engine's base persona
plus `persona_override` = the cartridge's `system_head.md`, set before the first turn and never changed.
Thinking effort was `high`. Memory was off, and the session had no working folder. Tools were limited to
`tool_allow`. A tool-call cap refused any call past the budget with:

> Tool-call budget reached (N/N). Stop searching and complete your response now using the evidence already
> retrieved.

The deliverable was the turn's final text, written after the last tool call. All research runs used Brave.

| Variant | Sessions / turns | `tool_allow` | `max_steps` | Cap | Message |
|---|---|---|---|---|---|
| critique (default) | 1 / 1 | none | 4 | — | `oneshot.md`, `{{task}}` = request + `\n\n---\n\n` + draft |
| critique, fact-check | 1 / 1 | `lean_web_search` | 8 | 5 | critique-verify `oneshot.md` + its system head (Standard 8) |
| deepresearch, one-shot | 1 / 1 | 8 research tools¹ | 12 | 16 | `oneshot.md`, `{{task}}` = the brief |
| deepresearch, multishot | A: wave 1, wave 2; B (new): write | A: 8 tools; B: none | A: 12 per turn; B: 2 | 12 per wave | `search.md` ×2 (`{{wave}}`, `{{max_waves}}`=2), then `write.md` with `{{evidence}}` = wave 1 + `\n\n---\n\n` + wave 2 final texts |

¹ `lean_web_search`, `lean_web_search_read_chunk`, `lean_web_scrape`, `lean_web_find_document`,
`lean_file_read`, `lean_pdf_read_text`, `lean_doc_read_chunk`, `lean_doc_search`.

---

## 2. The cartridge format (spec v3)

This is a superset of the Harness's `cartridge-spec.md`, so a Harness cartridge needs only the new tables.
The Harness's fixed `mode` values ("direct", "research", "critique") become an explicit list of **stages**.
That is how one runner covers every shape tested so far, and the shapes still to come. The full spec is in
`docs/CARTRIDGES.md` and replaces `cartridge-spec.md` as the reference. The Harness keeps a copy.

```toml
id = "deepresearch"
version = "0.4.0"                      # scholarly-research 0.4.0, renamed for its command
name = "Deep research"
description = "Evidence-grounded investigation with a sourced report."

[command]
name = "deepresearch"                  # the slash command; one per cartridge
hint = "a research brief"              # composer hint
input = "text"                         # "text" | "draft" (needs pasted text or an attachment)

[session]                              # applies to every stage's session unless a stage overrides it
persona = "prompts/system_head.md"
thinking_effort = "high"
memory = "off"
folder = "none"

[variants.oneshot]                     # [command].default_variant names the default
stages = ["oneshot"]

[variants.multishot]
when = "the user asks for a multi-stage, multishot or more thorough run"   # decider question
triggers = ["multishot", "multi-shot", "multistage", "multi-stage", "three-stage"]
stages = ["wave1", "wave2", "write"]

[stages.oneshot]
session = "new"                        # "new" | "<stage id>" (continue that stage's session)
prompt = "prompts/oneshot.md"
tools = ["lean_web_search", "lean_web_search_read_chunk", "lean_web_scrape", "lean_web_find_document",
         "lean_file_read", "lean_pdf_read_text", "lean_doc_read_chunk", "lean_doc_search"]
max_steps = 12
max_tool_calls = 16

[stages.wave1]
session = "new"
prompt = "prompts/search.md"
vars = { wave = "1", max_waves = "2" }
tools = "@oneshot"                     # same list as a named stage
max_steps = 12
max_tool_calls = 12
collect = "evidence"                   # append this stage's final text to {{evidence}}

[stages.wave2]
session = "wave1"
prompt = "prompts/search.md"
vars = { wave = "2", max_waves = "2" }
tools = "@oneshot"
max_steps = 12
max_tool_calls = 12
collect = "evidence"

[stages.write]
session = "new"
prompt = "prompts/write.md"
tools = []
max_steps = 2

[output]
deliverable = "last"                   # the last stage's final text
file = true                            # also save to the chat's outputs/ as Markdown
```

The critique cartridge has variants `default` (stage `oneshot`, no tools) and `factcheck`:
- **factcheck** sets `when` and `triggers` ("fact-check", "factcheck", "verify the sources", "check the
  facts", "check the figures"…);
- it overrides `persona` with critique-verify's `system_head.md`;
- its stage uses `tools = ["lean_web_search"]`, `max_steps = 8` and `max_tool_calls = 5`.

critique-verify therefore becomes a variant inside `cartridges/critique/`, keeping its own two prompt files.

Rendering keeps the Harness rules:
- `{{name}}` is replaced, unknown placeholders are left as they are, and missing values render empty;
- `{{task}}` is the user's request, then, for `input = "draft"`, `\n\n---\n\n` and the document text.

Variables: `task`, the stage's `vars`, and every `collect` name (joined with `\n\n---\n\n`).

`capability.md` stays. It is what the decider reads when it chooses a variant (§3), and later when it
routes without a slash command (§7).

---

## 3. The engine (BigTiny v3)

New module `daemon/src/cartridges/`:

| Part | Does |
|---|---|
| `spec.rs` | Parses and validates `cartridge.toml`, a port of `trainer/cartridge.py validate` extended to spec v3. Covers: unknown tools, stage references that resolve, no cycles, and prompts that exist. |
| `registry.rs` | **Built-ins**, compiled in from `BigTinyV2/cartridges/` with `include_str!` and never stored, so an engine always offers its own version. **App cartridges**, registered over the API and stored per app (`app_cartridges`, migration 038), so Bacon can ship its own. |
| `resolve.rs` | Command → cartridge → variant. See below. |
| `runner.rs` | Runs a variant's stages: creates each stage's session as a child of the user's chat, sets the session config of §1, renders and sends, takes the final text, and collects variables. It emits `cartridge_progress` (stage, step, tool activity and the live text of the current stage), honours Stop, and writes the deliverable. |
| `server.rs` | The routes. |

**How a variant is chosen.** The runner matches the request text: the user's typed words, never the draft
or other documents.
1. If a non-default variant's `triggers` match (case-insensitive, whole words), use that variant.
2. Otherwise, if the app has the decision model on and its new **cartridge variant** use is switched on,
   ask the `when` question, with the variant's capability card as context. Use the variant only on a
   confident yes.
3. Otherwise run the default (fails open).

The choice and the reason ("asked for 'multishot'") are reported with the run, so the card can show them and
offer to run the other variant.

**Where a run happens.** Every stage runs in its **own child session** with the exact tested config, never
in the user's chat. The user's chat gets:
- the run card while it runs;
- the deliverable as an assistant message when it finishes;
- for `file = true`, a copy in `outputs/`.

This removes any need to change a chat's pinned prompt or open a new chat, and the user's own model can then
discuss the result. The stage sessions stay openable (Watch) for anyone who wants to continue with the
cartridge's persona.

**Tool-call cap.** `max_tool_calls` becomes a session-config key, enforced in the agent loop: each call in a
parallel batch counts, and a call past the cap is not run but gets the Harness's refusal text as its result.
Specialists' `DelegateRun` gets the same field.

**Routes (API version 3).**

| Route | Use |
|---|---|
| `GET /api/cartridges` | Cartridges visible to the app: command, hint, input kind, variants with their triggers, version |
| `POST /api/cartridges`, `DELETE /api/cartridges/{id}` | The app's own cartridges |
| `POST /api/chat/{id}/cartridge` `{command, text, documents[]}` | Start a run tied to the chat. Returns `run_id`, variant and reason |
| `GET /api/cartridge-runs/{run_id}`, `POST …/cancel` | Card state, Stop |
| `cartridge_progress` on the chat and app streams | Live card |

`/api/research*`, `research_progress` and the `research` MCP server are removed (§5). Removing them breaks
compatibility, which is why this is API 3. All other v2 routes are unchanged in this step. The handshake
advertises `api_version: 3`, with v2-compatible routes listed for apps not yet updated. Kitty and Bacon
require 3.

---

## 4. The apps

### Kitty

- **One generic path** replaces the per-command flags for cartridge commands. The composer fetches
  `GET /api/cartridges` (cached, refreshed on `config://changed`). That list drives `/` autocomplete, the
  hint, and whether the command needs a draft. Sending calls `start_cartridge(session_id, command, text,
  documents)`.
- **Documents:** pasted chips and attachments are extracted to text by Kitty (`kitty-doc`), as for any
  turn, and passed as `documents`. Cartridge sessions have no folder to open files from.
- **`CartridgeRunCard`**, one card for every cartridge, with:
  - the name, the variant, the reason it was chosen, and a "Run as multishot / with fact-checking"
    button that starts the other variant;
  - the stages with the current one highlighted, live text, time since last activity, and Watch and Stop.
- **Brave notice:** if the chosen variant uses `lean_web_search` and no Brave key is set, the card says so
  and links to Settings. Every winning research run used Brave.
- **Removed:**
  - `bigtiny/critique.rs`, the `critique` flag, `answersCritiqueBrief`, `CritiquePanel` and the `critic`
    specialist;
  - `bigtiny/research.rs`, `commands/research.rs`, `lib/research.ts`, `ResearchPlanPrompt`,
    `ResearchProgressCard`, `research://progress`, and `submit_research_plan` from
    `approvals::ALWAYS_ASK_TOOLS`;
  - Settings → Specialists → Writing critique. Author context, if kept, becomes one line of the request.
- **As built (Phase 5):**
  - Author context was dropped rather than kept.
  - The engine stores a run's documents, so `POST /api/cartridge-runs/{id}/rerun` serves both the
    other-variant button and Regenerate on a deliverable.
  - `start` takes the `message` Kitty composed, so a reloaded chat shows the request's chips.
  - The running stage reports `started_ms` and `last_activity_ms`, which the card's liveness line uses.
  - The overlay starts a run in a new chat and opens that chat.
  - The chat takes no turn while a run is going.

### Bacon

Partner-mode critique moves from `kitty_critique::playbook_on` to `POST /api/chat/{id}/cartridge`
(`command: "critique"`). It gets `/deepresearch` for the cost of rendering the generic card.
`plugins/kitty-critique` is deleted once Bacon has moved.

---

## 5. Retirements and fixes in this step

**The ledger research system.**
- Delete `daemon/src/research/` (driver, ledger, projection, contract, notes, report, activity, ops,
  prompts, server), its routes, its supervisor, and the `research` in-process MCP server and its
  registration in `bigtiny::mcp::ensure_builtin_servers`.
- Add a migration that drops the research tables. `034_research.sql` stays in history.
- On upgrade, each run still in progress gets a one-line note in its chat, before its ledger is dropped
  (`040_retire_research.sql`).
- Kitty's always-ask entry and every UI piece listed in §4 go too.

**The researcher's PDF gap.** `lean_web_scrape` returns a `cached_path` and tells the model to call
`lean_pdf_read_text` (`plugins/kitty-web/src/scrape.rs:510`), but the built-in `researcher` cannot call it.
- Add `lean_pdf_read_text`, `lean_file_read`, `lean_doc_read_chunk` and `lean_doc_search` to its
  `tool_allow`, and every other reader the scraper's hints name (the PDF outline, Word and Excel readers). A
  test reads the hints from `scrape.rs`, so a new hint cannot outrun the list.
- Add the Harness rule to its prompt: "To read any remote PDF or downloadable document, call
  `lean_web_scrape` first, then pass its returned `cached_path` to `lean_pdf_read_text` (or
  `lean_file_read` for text/JSON). Never pass a URL to those readers."
- Bump `BUILTIN_VERSION` to 2.
- Confirm that a delegate's file grants admit the kitty-web cache folder, and add it if they don't.
  Confirmed, no change: kitty-web caches under the app's plugin home, which is inside the engine's data root
  (allowed for every session, delegates included) and is kitty-tools' own root.

---

## 6. Phases on `bigtinyv3`

Each step is its own commit (conventional commits). Each phase ends with `cargo build`, clippy (desktop and
Android), `pnpm build`, and the tests named.

1. **Spec and fixtures.**
   - `docs/CARTRIDGES.md` (spec v3).
   - `BigTinyV2/cartridges/critique/` and `deepresearch/` assembled from the Harness: the prompt files byte
     for byte, the `cartridge.toml` rewritten in spec v3.
   - `scripts/sync_cartridges.py [--check]`, which copies the prompts from `..\Harness\cartridges\` and
     fails on drift, run in CI next to `build.py --verify-manifest`.
2. **Engine core.**
   - `max_tool_calls`, with tests: the cap reached inside a parallel batch, a cap of 0, the exact refusal
     text, and the per-turn reset.
   - `spec.rs` and `registry.rs`, tested by validating both built-ins and rejecting malformed fixtures.
3. **Runner and routes.**
   - `resolve.rs` (triggers, decider and fail-open), `runner.rs` and `server.rs`.
   - Tests drive a mock provider through critique (both variants) and deepresearch (both variants).
   - **Conformance tests**, checked byte for byte: each stage's rendered message and session config must
     equal what the Harness sent for the same input (fixtures generated from the Harness folder when it is
     present).
   - API version 3 and `API.md`.
4. **Retirements and the PDF fix** (§5).
5. **Kitty.** Autocomplete from the engine, `start_cartridge`, `CartridgeRunCard`, the Brave notice, and the
   removals. vitest covers the card's store and the command list; there is a manual run of both commands
   and both variants on Windows. Update `docs/VERSIONS.md`, `docs/ARCHITECTURE.md`, and `CLAUDE.md`'s
   "Writing critique" and "Deep research" sections, now one "Cartridges" section.
6. **Bacon.** Move partner-mode critique to the route and delete `plugins/kitty-critique`.
7. **Harness.** Add an `engine` runner to `trainer/runner.py` that calls `POST /api/chat/{id}/cartridge`. From
   then on, the Harness tunes and scores exactly the code path the apps ship, and conformance holds by
   construction.
   *Deferred (2026-12-14): tooling only, nothing an app ships depends on it; build it when cartridges are
   next tuned. Decided: the runner reuses the engine's own `cartridge.toml` and swaps in the Harness's
   current prompt files (by `SOURCES.json`'s mapping), registering the result as the Harness's own
   cartridge, and always names the variant (`critique` → default, `critique-verify` → factcheck,
   `scholarly-research` → oneshot or multishot). Stage traces are rebuilt from each stage session's
   history, stats and timings; `MIN_API_VERSION` goes to 3.*
8. **Android.** The in-process engine carries the same module. Check both commands on the device: the
   Python guest is not needed, and kitty-web and kitty-tools are in-process there.

---

## 7. What later v3 steps build on this

Not part of this step. Each needs only spec additions, not a new path per command.

1. **Chat cartridges.** `/schedule`, `/tidy`, `/ssh` and `/debate` work inside the user's chat with its own
   model, adding a brief and some tools to one turn. Spec: `kind = "chat"`, a `brief` prompt rendered into
   the turn as an inline document (stored with the message so the prefix stays cached), and `tools` drawn
   from engine modules (`schedule_draft`, `tidy`, `ssh_draft`).
2. **App-hosted tools and cards.** For tools the app executes (`/ssh` runs on the user's machine) or answers
   through a card (`propose_schedule`, `propose_tidy`): the cartridge names an always-ask tool and a card
   type, and the app supplies a renderer per card type. After this, the bespoke `send_prompt` flags go.
3. **Panel stages.** For `/debate`, a stage that fans out to delegates on a chosen set of hosts.
4. **Routing without a slash command.** The decider reads capability cards. This is the Harness's
   unfinished Task 2, and it runs on the cartridges this step creates.
5. **User and app cartridge folders.** For example a `cartridges\` folder in the engine's data
   directory, validated on load, so a cartridge can be added without a build.
6. **The rename**, last, once the branch is feature-complete (§8).

---

## 8. Settled questions

1. **Other apps on the shared engine.** No other app calls `/api/research*`. Bacon, bacon-v033,
   personal_rag and the Harness were checked, and you confirmed there is nothing else. API 3 removes the
   routes outright.
2. **The name.** `BigTinyV2/`, `bigtiny2-daemon.exe` and `%APPDATA%\BigTinyV2\` keep their names while
   other v3 features are built on this branch. They are renamed once, in a final step, when the branch is
   feature-complete; that step covers the handshake, the installer, the Android build and every client's
   discovery. Until then, "v3" means API version 3, not a new name.
3. **A confident decider "yes".** The variant runs straight away. The card shows why it was chosen and
   offers to run the other variant instead.

## 9. Hygiene

- Only the cartridge folders are copied from the Harness. The eval corpus, `.env`, `.harness_key`, the
  DRB-II checkout and `runs/` stay there.
- Conformance fixtures are generated at test time from the Harness folder, or skipped when it is absent, so
  no eval text is committed.

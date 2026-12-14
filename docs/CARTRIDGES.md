# Cartridges (spec v3)

A **cartridge** is a declarative folder that adds a command to the engine: what the command runs, in which
sessions, with which prompts, tools and limits. The engine loads, validates and runs it. Apps only list the
commands, start runs and show a generic run card. Adding a command means adding a cartridge, not code in
every app.

The format extends the Harness's `cartridge-spec.md` (`D:\Coding Projects\Kitty\Harness`), where cartridges
are developed and scored offline. Harness `mode` values ("direct", "research") become an explicit list of
**stages**, so one runner covers every shape. The plan for this work is in
[HARNESS_ADOPTION_PLAN.md](HARNESS_ADOPTION_PLAN.md).

Built-in cartridges live in `BigTinyV2/cartridges/` and are embedded in the engine at build time.

---

## 1. Folder layout

```text
BigTinyV2/cartridges/
  SOURCES.json              provenance: which Harness file each prompt came from, and its hash
  <id>/
    cartridge.toml          required: identity, command, session, variants, stages, output
    capability.md           required: when to use it (read by the decision model)
    prompts/*.md            stage prompts and the system head
    variants/<name>/        optional: a variant's own capability card and prompts
      capability.md
      prompts/*.md
```

- `<id>` is a lowercase slug, `^[a-z0-9][a-z0-9-]*$`, and equals the folder name.
- Every path in `cartridge.toml` is relative to the cartridge folder and must stay inside it.
- Text files are UTF-8 with LF line endings (the repository's `.gitattributes` enforces LF).

## 2. `cartridge.toml`

```toml
id = "deepresearch"
version = "0.4.0"
name = "Deep research"
description = "Evidence-grounded investigation with a sourced report."

[command]
name = "deepresearch"            # the slash command, without "/"; unique among the app's cartridges
hint = "a research brief"        # shown in the composer after the command
input = "text"                   # "text": the request alone; "draft": the request plus pasted or attached text
default_variant = "oneshot"      # the variant that runs unless another is asked for
default_request = ""             # "draft" only: the request used when the user types none

[session]                        # every stage session, unless a variant or stage overrides it
persona = "prompts/system_head.md"
thinking_effort = "high"         # "off" | "low" | "medium" | "high"
memory = "off"                   # "off": the stage sessions are incognito
folder = "none"                  # "none": no working folder, so nothing about files enters the head

[variants.oneshot]
stages = ["oneshot"]

[variants.multishot]
when = "the user asks for a multi-stage or especially thorough research run"
triggers = ["multishot", "multi-stage"]
capability = "variants/multishot/capability.md"   # optional
persona = "prompts/system_head.md"                # optional override of [session].persona
stages = ["wave1", "wave2", "write"]

[stages.wave1]
session = "new"                  # "new", or the id of an earlier stage whose session this turn continues
prompt = "prompts/search.md"
vars = { wave = "1", max_waves = "2" }
tools = ["lean_web_search", "lean_web_scrape"]   # or "@<stage>" for the same list as that stage; [] for none
max_steps = 12
max_tool_calls = 12              # optional
timeout_secs = 600               # optional, default 600: the turn's wall-clock limit
collect = "evidence"             # optional: add this stage's final text to {{evidence}}

[output]
deliverable = "last"             # the last stage's final text
file = true                      # also save it to the chat's outputs/ as Markdown
```

### Which persona and which settings apply

- **Persona**, first match wins: the stage's `persona`, then the variant's `persona`, then `[session].persona`.
  It is set as the session's `persona_override` before the session's first turn and never changed after.
- `thinking_effort`, `memory` and `folder` come from `[session]` and apply to every stage session.
- A stage that continues another stage's session (`session = "<stage id>"`) must resolve to the **same
  persona and the same tool list**. Changing either mid-session would invalidate the prompt cache. Its
  `max_steps` and `max_tool_calls` apply to its own turn.

## 3. Prompts and rendering

**Loading.** A prompt file is read as UTF-8, CRLF is turned into LF, and leading and trailing whitespace is
trimmed. This is exactly what the Harness did (`Path.read_text().strip()`), so the engine sends what the
Harness sent.

**Placeholders.** A placeholder has the form `{{name}}`, with a name matching `[A-Za-z0-9_]+`. Only names
with a value are replaced. A placeholder with no value is **left as written**, as in the Harness
(`render_template`). Replacement happens in one pass, so text inserted by one variable is never scanned
again.

**Variables:**

| Name | Value |
|---|---|
| `task` | `input = "text"`: the user's request (the text after the command), trimmed. `input = "draft"`: the request (or `default_request` when empty), then `\n\n---\n\n`, then each document's text trimmed and joined with `\n\n---\n\n`, then a final `\n`. |
| a stage's `vars` | As written, for that stage only. |
| a `collect` name | The final texts of the stages that collect into it **and have already run**, in order, joined with `\n\n---\n\n`. |

**Final text.** A turn's final text is what the model wrote after its last tool call. If that is empty, it
is the last text it wrote before a tool call. Narration before tool calls is not part of the deliverable,
but it stays visible in the stage session.

## 4. Choosing a variant

The request text is matched: the user's typed words, never documents or attachments.

1. **Triggers.** If a non-default variant has a trigger that appears in the request (case-insensitive, at
   word boundaries; a trigger may contain spaces or hyphens), that variant runs. When several match, the
   first in file order wins.
2. **Decision model.** Otherwise, if the app has the decision model on and its *cartridge variant* use is
   switched on, the engine asks, for each non-default variant that has a `when`: "Does this request ask for
   {when}?", with the variant's capability card as context. The first confident yes wins: at least the
   app's `cartridge_variant_min` threshold, 0.85 by default. Any failure is treated as no.
3. Otherwise the `default_variant` runs.

The run reports the variant it chose and why ("asked for 'multishot'", "decision model", "default"). Apps
show that on the run card and offer the other variants. An app may also name the variant outright, which
skips these steps.

## 5. Running

- A run checks first that the app has every tool the variant uses, and that the chat has no turn or run
  in progress. Then the user's request is added to the chat as a user message (the command line, then each
  document after a `---` line), so the chat's own model can discuss the result later.
- Each stage with `session = "new"` gets a new session, created as a child of the chat the command was sent
  in. Its config is what the Harness set: `mode = "chat"`, the chat's provider and model,
  `persona_override`, `max_steps`, `thinking_effort` and `tool_allow` (the stage's `tools`). Three keys stand
  in for what the Harness did outside the engine: `max_tool_calls` (its client refused calls past the cap),
  `hitl_policy = "auto_reject"` with the allow-list (it approved the listed tools itself; this
  pre-approves them), and `memory_off` (its app ran with memory off). With `folder = "chat"` the chat's
  folders are added. A continuing stage sends its turn in the session it names.
- A stage's message is its prompt with `{{task}}`, the `collect` variables and its `vars` filled in.
- A stage's final text is the Harness's: the text it streamed after its last tool call, or, when that is
  empty, the last text it wrote before one.
- A stage that runs past its `timeout_secs` is stopped, and what it wrote so far is its final text. A stage
  that fails or times out after writing something hands that on, as in the Harness. One that ends with
  nothing written ends the run as failed.
- **Tool-call cap.** Every tool call in the turn counts, including each call in a parallel batch, taken
  in the order the model wrote them. The exceptions are `request_more_steps` and calls whose arguments
  could not be parsed. A call past the cap is not run. Its result is exactly:

  > Tool {name} was denied by the user: Tool-call budget reached (N/N). Stop searching and complete your
  > response now using the evidence already retrieved.

  These are the words the model saw in the Harness. There the runner enforced the cap by denying the
  approval, and the engine put its usual denial prefix in front. They are kept unchanged so that tuning
  carries over, even though no user is involved.

- **The deliverable** (the last stage's final text) is added to the user's chat as an assistant message.
  With `file = true` it is also written to the chat's `outputs/`. Stage sessions stay available to open
  (Watch) and to continue.
- Stop cancels the running stage and ends the run as cancelled; nothing is added to the chat. A run is
  never resumed: one in progress when the engine stops is marked interrupted when it starts again.
- Runs report `cartridge_progress` on the chat and app streams: the run id, the variant and reason, the
  stage, the current tool activity and the stage's live text. `BigTinyV2/API.md` has the routes and the
  run's shape.
- **Conformance.** `BigTinyV2/daemon/tests/cartridges.rs` runs the Harness's own runner against a recording
  client (`scripts/harness_conformance.py`) and the engine's runner on the same inputs, when the Harness
  folder is next to this repository. Each stage must send the same message, with the same session config,
  cap, approvals and time limit.

## 6. Validation

A cartridge is rejected, with every error listed, when any of these fail:

- `id` is a valid slug equal to the folder name; `version` is `MAJOR.MINOR.PATCH`; `name` and
  `description` are present.
- `[command].name` is a slug; `input` is `text` or `draft`; `default_variant` names a variant.
- Every referenced file exists inside the folder and is not empty after trimming.
- Every variant lists at least one stage, and every stage it lists exists.
- Within a variant, the first stage has `session = "new"`, and a continuing stage names a stage that runs
  earlier in that variant, with the same persona and tools.
- `tools = "@x"` names a stage with a literal list. Every tool name is a known tool name. Which tools
  exist depends on the servers an app has, so the engine checks a name's shape when a cartridge is
  registered and checks that the tool exists when a run starts. `sync_cartridges.py --check` checks the
  built-ins' tools against the bundled MCP servers.
- `max_steps` is at least 1, and `max_tool_calls`, if present, is at least 0.
- Every placeholder in a stage's prompt has a value in every variant that runs that stage: `task`, one of
  the stage's `vars`, or a `collect` variable filled by an earlier stage. The runner would leave an
  unfilled one as written, so in a built-in it is an error.
- Triggers are non-empty strings and are not shared between variants of one cartridge.
- No key is unknown. A misspelled key such as `max_step` is an error, not a default.
- A `vars` or `collect` name is not `task`.
- An app's cartridge is at most 256 KiB in total (manifest plus files) and has at most 32 files.

## 7. Built-ins, app cartridges and versions

- **Built-ins** are compiled into the engine from `BigTinyV2/cartridges/` and never stored, so an engine
  always offers its own version of them.
- **App cartridges** are registered by an app over the API and are visible only to it. Registering an id
  again replaces it. Each command name belongs to one of the app's cartridges. If one has the same command
  name as a built-in, the app's own wins for that app, and removing it brings the built-in back. Purging an
  app removes its cartridges.
- A cartridge is never modified at run time. A run records the cartridge `id` and `version` it used.

## 8. Provenance and keeping in step with the Harness

The built-ins' prompts and capability cards are **copied from Harness cartridges, never edited here**:
- the prompt text is changed in the Harness, scored there, and synced;
- `cartridge.toml` is written by hand, because it translates the Harness's run settings into this format;
- `BigTinyV2/cartridges/SOURCES.json` records, for each copied file, its Harness source and SHA-256, and,
  for each source cartridge, its version and the hash of its `cartridge.toml`.

```powershell
python scripts/sync_cartridges.py          # copy from ..\Harness\cartridges and update SOURCES.json
python scripts/sync_cartridges.py --check  # fail on drift (CI runs this)
```

`--check` always validates the built-ins against this spec, and fails if a copied file's hash differs from
`SOURCES.json`, which means it was edited here. When the Harness is present (`--harness <path>`, by default
`..\Harness`), it also fails if a Harness source or cartridge version has moved on. When a source
cartridge's run settings change, the sync reports it, and the matching `cartridge.toml` is reviewed by hand.

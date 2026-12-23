# Task plans and structured compaction

Two changes from one idea: a small model does best when code does everything
code can and the model answers one narrow question at a time.

## The task plan (`BigTinyV2/daemon/src/plan/`)

A model that plans well can still lose its place mid-task. The engine's
`plan` tool (an in-process MCP server, registered per app like `ssh` or
`tidy`) lets it write its steps once and mark them done:

- `set` up to 12 short steps; `done` a step (the current one by default);
  `revise` the unfinished steps; `drop` the plan. Every reply names the
  next step, so the model never has to re-read its plan.
- The plan lives in session metadata (`task_plan`). It needs no approval
  (`loop_.rs` bypasses HITL for it), but only when the name resolves to the
  engine's own in-process `plan` server (`MCPManager::tool_is_builtin`): a
  server that shadows the name with its own `plan` tool is asked about as
  usual.
- `done` takes an optional one-line `finding`: what the step settled. Every
  later reply of the tool brings the findings back (`Settled so far: 1. …`),
  and so do the shrink's notice and the task state, so the model does not work
  them out again.
- The first call after the last step is done carries one line saying the plan
  is complete; `revise` adds a step to a finished plan (`BEYOND_PLAN_NOTE`).
- It closes when every step is done, or after two user messages in which no
  step was ticked off (`IDLE_TURNS_TO_CLOSE`): a new subject, not a new step.

**Reminders cost almost nothing.** The plan is never put in the system
prompt. Instead a short footer, `[Plan 4/7: draft the summary]`, is added to
the last tool result of a step, and only when it helps:

- the first tool step of a turn with an open plan;
- after `DRIFT_CALLS` (4) tool calls without the plan being touched.

The footer is stored with the result, so later turns re-send the same bytes
and the prompt cache holds (`prompt_determinism.md`). When the in-turn shrink
drops old tool groups, its notice names the current step instead.

**Kitty** hides the plan tool's calls. Settings → General → "Show task
plans" (off by default) shows them as a checklist under the reply
(`PlanChecklist`, `lib/plan.ts`).

## Compaction for a tiny summarizer (`agent/exchange_notes.rs`)

The old pass asked the summarizer to rewrite the whole memory, as JSON, from
a chunk of history. A 1.7B model does that unevenly: it drops identifiers,
invents some, and forgets older decisions. Now:

1. **One note per exchange** (a user message, the tool calls, the reply),
   with a small schema: what was asked, the outcome, up to four decisions and
   four facts about the user (each with a short `about` topic and a verbatim
   quote), the deliverable, and what is still open.
2. **Code checks the note.** A decision or fact whose quote is not in the
   exchange is dropped. An empty or missing field is filled from the
   exchange itself (`fallback_note`), so every field has a code-built value.
3. **Code does the rest**: identifiers (paths in tool arguments, URLs and
   paths in the text), files written with their turn (from write-like tool
   calls that did not fail), the deliverable's excerpt, deduplication
   (word overlap and same `about` topic, so a later decision replaces an
   earlier one), and the timeline, compressed into ranges.
4. **The memory block** gains *Decisions*, *Files Written*, *About the User*
   and *How This Chat Got Here*; *Current Task State* is the plan when one is
   open, else the last request, its outcome and what is open.

Notes are stored (`exchange_notes`, migration 042). With the local
summarizer, up to eight of the newest exchanges get their notes after a turn,
once there has been no input for two minutes (`write_when_away`): the local
model shares the GPU with the screen. What is missing when the chat is
compacted is written then, at most two on the local model while the user is
there and the rest in a batch by the provider. With a provider model,
notes are written in batches of up to 12 at compaction.

**Local decoding is greedy on llama.cpp** (`daemon/src/llama/`, temperature 0),
which runs the current summarizer. What follows is about the LiteRT runtime,
which only an install still on an older `.litertlm` model uses.

**There it is not greedy, and cannot be.** LiteRT-LM's C API
(the version bundled as `litert-lm-embed.dll`) offers no sampler that both
works and repeats itself: the greedy type crashes the GPU backend (an integer
division by zero: it leaves k at 0), the top-k type is not implemented on
CPU, and top-p with k = 1, the recipe of LiteRT-LM's own Python binding,
still varies from run to run (on CPU always; on GPU with long prompts, where
the default sampler happened to repeat). So the runtime's default sampler
stays, and the code checks above are what make a note sound, not
repeatability. On the test set about half the notes come out the same on a
rerun.

## The test set

`BigTinyV2/daemon/tests/fixtures/compaction/` holds made-up chats with the
memory a good pass should keep: decisions (and one that was overruled),
facts about the user, identifiers, files, and the task. The code half runs
with every `cargo test` (`the_code_half_of_every_fixture_holds`). The model
half runs on the real runtime and model:

```
KITTY_LITERT_LM_EMBED_LIB=<litert-lm-embed.dll> KITTY_TEST_LITERTLM=<LFM3 .litertlm> \
  cargo test --features litert-embed --lib live_model -- --ignored --nocapture
```

`KITTY_BENCH_CHATS` (a folder of exported `.chatml` chats) adds a run over
real chats that prints counts only.

On LFM3 1.7B (GPU, December 2026), across the three chats: decisions 7 of 9,
overruled choices gone 3 of 3, facts about the user 3 of 3, identifiers 5 of
5, files written 3 of 3, and a task state about the last request every time;
37 of 47 quoted items survived the quote check, at about 19 s a note in a
debug build. The first runs found what the code rules now handle: a
question taken for a decision, a topic naming two things ("spelling, word
limit") that hid a changed choice, an `open` saying nothing is open, the
instructions echoed back as `asked`, a URL's scheme read as a drive letter,
and facts about the user the model skipped (now also taken by code from "I
run…", "I'm a…", "we're both…").

## Later

A separate decomposition (orchestrator) model is a possible next step: not
now.

# Plan: memory noise, tool overuse, the hidden error, overthinking, chat titles

Status: built in 1.7.2, December 2026. Results are at the end.

## Where this comes from

One exported chat (13 turns, 125 tool calls, a self-hosted 95B model), checked
against the code. Its worst turn asked the model to check a section of an essay
against a reference library:

| Measured in that turn | |
|---|---|
| Tool calls | 93, of which 53 were library searches |
| Search text returned | 725 KB, 60% of it already shown earlier in the turn |
| Searches that returned only items already seen | 16 of the 52 that ran |
| Calls made after the plan was marked finished | 22 |
| Reasoning | 284,000 characters |
| Reasoning about the memory block | about 7% |

The rules for every part:

- No tool is refused, removed or capped by this plan.
- No limit on reasoning, and no change to anyone's thinking level.
- Cartridge runs, the built-in ones (`/deepresearch`, `/critique`) and any added
  later, get none of the new notes, wording, trimming or reasoning changes: a
  cartridge's prompts and conditions are tested as they are. The switch is the
  `META_RUN` mark every cartridge stage carries, never a list of names, so a new
  cartridge is covered without doing anything.
- The memory block stays a function of stored state and the message, so the
  prompt cache holds.

## 1. The hidden error

**Cause.** The engine stores a failed call as `[Tool 'name' error: …]`. Kitty's
`tool_result_is_error` (`src-tauri/src/bigtiny/stream.rs`) looks for `Error`,
`[Tool error` or a JSON error, so on reload and in exports the failure shows as
a success. The live view uses the engine's own flag and is right.

**Change.**
1. Recognize the engine's wording, plus its "Not run:" and "cancelled" results.
   This also corrects chats already saved.
2. Store the flag with the message (one additive column) and prefer it over
   reading the text. A file that happens to start with "Error" stops being
   marked as failed.

**Tests.** Every failure wording the engine writes, through reload and export; a
successful read of text starting with "Error".

## 2. Memory

**Causes.**
- The learning model may mark two beliefs as "in tension" and nothing checks
  that they conflict (`learn/mod.rs`, `record_relations`).
- `tension_line` (`engine.rs`) shows the oldest open tension touching any
  selected belief. The other side need not relate to the message, and there is
  no pause between showings.
- The wording tells the model to name the tension and ask about it.
- Nothing keeps account details out of learning or recall.

**Changes.**
1. **Only views and preferences can be in tension.** Facts about a person's
   situation or background are not opposites; a changed fact is a correction,
   which already has its own path. The learner must also state why both cannot
   hold, or the tension is dropped.
2. **Both sides must bear on the message**, using the `topical` set that
   `[Worth challenging]` already uses. The same tension waits at least 10 turns
   in a chat, tracked in stored state.
3. **Quieter wording.** "If this changes your answer, say so in a sentence.
   Otherwise do not mention it."
4. **Close old false tensions** with rule 1, once, at start-up. They are marked
   resolved, not deleted.
5. **Keep identifiers out.** Email addresses, usernames, phone and account
   numbers are neither learned nor sent to the chat model. Beliefs already
   stored stay visible in Settings, where the user can delete them.
6. **One-task beliefs.** Add the seen failure ("is working on a task that …")
   to the learner's drop examples.
7. **`[Worth challenging]` stops demanding a section.** Today it asks for "the
   strongest honest counter-argument, plainly labelled" every time, which added
   an unrequested section to answers. New wording: include it only where it
   would change the advice, in a sentence or two.
8. **Factual memory** stops inviting look-ups: "Look any item up in full" becomes
   "Only if you will rely on an item, read it in full".

**Tests.** The false pairs above as made-up equivalents; a real conflict of
preferences still shown; the wait between showings; the same message rendering
the same block twice; identifiers blocked in both directions.

## 3. Tool overuse

**Causes.**
- Searches overlap heavily and nothing tells the model so.
- The engine's signals did not fire. The note for five steps with one tool never
  appeared, and no checkpoint shows in the export: many calls went out side by
  side, so 93 calls stayed under the 20-*step* mark.
- The checkpoint knows about web pages and `outputs/` only, and asks for more
  steps rather than offering to answer.

**Changes.**
1. **Do not resend what is already in front of the model.** When a result is a
   JSON list whose items have an id, an item already returned this turn comes
   back as its id, title and whatever changed, marked "shown above". Only when
   the earlier copy is still in the conversation, not trimmed. In the measured
   turn this is up to 60% of the search text.
2. **State what a search added.** When it adds nothing: "All 10 items were
   already returned this turn." A fact, not an instruction, on that result only.
3. **Count calls as well as steps.** At 40 calls, and every 40 after, one line of
   facts: calls so far by tool, and how many new items the last ten searches
   brought. It does not pause the turn.
4. **The checkpoint offers both ways on**: answer now if there is enough, or call
   `request_more_steps`. It reports searches of any server, not only web pages.
5. **After the plan is finished**, the first further call carries one line: the
   plan is complete; if something is missing, add a step for it.

**Why tools stay available.** Every change is a fact added to a result or a
shorter copy of text the model already has. A search that finds new material
gets no note at all, so real research is not discouraged. `/deepresearch` is
untouched.

**Tests.** A trimmed earlier copy means the item is sent in full; results that
are not lists pass through byte for byte; parallel calls in one step; no new note
in a cartridge run; existing cartridge conformance tests unchanged.

## 4. Overthinking, without limiting reasoning

**What the reasoning was spent on.** The model began again from "I need to
respond to the user" eight times in the worst turn, restating the request and
redrafting its answer before the next search. It also spent about 5,000
characters weighing what the bracketed instructions wanted.

**Changes, in the order they should be tried.**
1. **Fewer instructions to weigh.** Parts 2 and 3 remove most of them: no
   irrelevant tensions, no required counter-argument, facts in place of orders.
2. **Less to re-read.** Part 3's shorter results.
3. **A place to keep a conclusion.** `plan` `done` takes an optional one-line
   `finding`, returned with the next step. What the model has settled then sits
   beside its current step instead of being worked out again.
4. **Trial: send the model its own reasoning back within a turn.** Kitty does
   this for hosted services but not self-hosted servers
   (`provider/reasoning_echo.rs`), on the assumption that their prompt formats
   drop it. This server's format keeps it, and the server does read it. But a
   short trial on made-up data (four runs each way, two or three steps) showed
   **no difference** in reasoning length: about 2,800 characters after the first
   step either way. It may still matter over 15 or more steps, and it costs
   context: the worst turn's reasoning is roughly 70,000 tokens. So it is
   switched on only if the replay below shows a gain.

5. **Trial: judicious-use wording on search tools.** Three lines on a search
   tool's description: use it for a source not seen yet, not for an item already
   returned; one short search per source; stop when each is found or has come up
   empty. It asks, and blocks nothing. Tools from other programs write their own
   descriptions, so the engine would add the lines when it lists the tools, and
   never in a cartridge run, built-in or new. Kept only if the replay shows a gain.

**Tried and not planned: a line ahead of the user's prompt** ("think as much as
the problem needs, but only once …"). Two tests on the same self-hosted model, with
a made-up essay and library and the user's own prompt in place:

| Median reasoning, characters (searches) | 6 sources, all present | 8 sources, 2 missing |
|---|---|---|
| Today | 15,300 (6.7) | 16,400 (12.7) |
| Line ahead of the prompt | 8,900 (7.3) | 21,200 (13.7) |
| Tool wording | 12,400 (6.0) | 11,600 (10.7) |

Three runs each, so these are hints. The line helped in one test and hurt in the
other, and one of its runs missed a planted error. The tool wording was a little
lower both times, but its runs overlap with today's. That opening line
(`BASE_PERSONA`) is also shared by every app on the engine and by cartridge stages.

**In the user's hands.** The setup used in the measured chat has its own prompt,
which asks the model to break each request down, reason before drafting, and
search actively rather than trust itself. That pushes toward both long reasoning
and many searches. It is the user's text, so this plan does not change it; the
replay should run once with a lighter version to show how much it matters.

## 5. Chat titles

**Causes** (`agent/loop_.rs`, `derive_and_set_title`, `summarizer_title`).
- A chat is titled once, from its first message alone. A chat that opens with
  "Are you able to read …?" is named after that question for good, though the
  second and third messages say what it is about.
- For a long paste, the titler reads the first 2,000 characters. The typed
  request comes after the paste, so it may never be read.
- A message with an image is stored as JSON, and the titler is given that JSON.
- Attached files arrive as full paths under "Files provided by the user:", which
  is not removed.
- Anything over five words is cut mid-phrase, as in "Fix broken page links on…".

**Changes.**
1. **Give the titler the right text**: what the user typed, first; then file names
   without their folders; then the opening of any paste; the first few hundred
   characters of the reply only when nothing was typed (beside a question, the
   local model titled the answer instead: "… not found in documents").
   Text only, never the stored JSON.
2. **Look again once the subject is clear.** After the third user message the
   titler sees the current title and the user's messages so far, and either keeps
   the title or replaces it. Once per chat, in the background, so titles do not
   keep moving.
3. **Never touch a name the user chose.** Record whether a title was made
   automatically; a rename marks it as the user's. Chats named before this change
   have no record and are left alone, as are names set by other apps, specialists
   and cartridge runs.
4. **Whole phrases.** Ask for three to six words and allow eight. If a title is
   still too long, cut it before a trailing "on", "for", "of" or "the", with no
   ellipsis.

The title still comes from the model chosen in Settings → Helper Models, and a
failure still falls back to the first line of what the user typed.

**Tests.** Each cause above as a made-up message; a rename before and after the
second look; a chat that ends after one message; a second look that keeps the
title. Then retitle a sample of real chats on this PC, without saving, and compare
old and new side by side.

## 6. The final answer starts a new paragraph

A turn's text before, between and after its tool calls is shown as one message.
When the model does not open its final answer with a line break, the answer runs
on from its last remark. A paragraph break is added where text resumes after a
tool call, only if neither side has one already. It is added where the text is
put together for display, live and on reload, so the stored messages and the
prompt sent to the model stay as they were.

## 7. Measuring it

A replay of the measured turn, kept on this PC and out of the repository because
the chat is private. A stand-in library answers searches from the 108 items the
real one returned. The `evals/ab` runner is not touched.

- Compare: today; parts 1 to 3 and steps 4.1 to 4.3; the same plus step 4.4; the
  same plus step 4.5.
- At least three runs each, since runs vary.
- Record: calls, repeated text, reasoning characters, time, and whether the
  answer finds the same problems, judged against a fixed list written first.
- **Keep** a change only if the answers are as good. Fewer calls with a worse
  answer is a failure.
- Then one `/deepresearch` run to confirm its prompts and tools are unchanged.

## 8. Order

1. The hidden error.
2. Memory.
3. Tool results, notes and the checkpoint.
4. The plan's `finding`.
5. Chat titles.
6. The replay, and both trials (4.4, 4.5) with it.
7. Rebuild the bundled programs and the installer, and test again.

If a trial is unclear, it stays off.

## Results (1.7.2)

Seven replays of the measured turn. The user ended them there, so each condition
has two runs (one for 4.5) and not three; the lighter-prompt run and the live
`/deepresearch` run were not made. Runs vary a lot: read these as directions.

| | Minutes | Calls | Searches (nothing new) | Tool text, KB | Reasoning, characters | Checklist, of 9 |
|---|---|---|---|---|---|---|
| Before | 10.7, 11.0 | 50, 47 | 29 (10), 28 (12) | 773, 590 | 123,900, 139,600 | 8, 8.5 |
| Parts 1–3, 4.1–4.3 | 13.6, 9.3 | 54, 37 | 30 (6), 17 (2) | 370, 369 | 210,800, 131,300 | 6.5, 7.5 |
| … and 4.4, own reasoning back | 6.4, 5.5 | 50, 41 | 27 (7), 22 (3) | 357, 295 | 73,300, 61,100 | 8.5, 9 |
| … and 4.5, search wording | 12.4 | 50 | 19 (3) | 262 | 193,200 | 6.5 |

The checklist was written before any answer was read, but one reader scored the
answers knowing which run was which.

- **Shorter results halve the tool text.** They did not by themselves reduce
  calls or reasoning, and those two answers missed a little more.
- **4.4 is kept.** Without its earlier thinking the model drafts the whole answer
  again at each late step (33,000, 35,000, then 39,000 characters in one run);
  with it, the last step took 6,000. The short trial above had too few steps to
  show this. A self-hosted server now gets it when the chat template it reports
  keeps it (`reasoning_echo::template_keeps`); services that already had it are
  unchanged.
- **4.5 is dropped**: no sign of a gain.
- **Cartridges**: the conformance tests confirm the same prompts and tools, and
  that a run of 45 calls gets no note. 4.4 does not reach them either
  (`SamplingParams::own_reasoning`).
- **Titles**: 24 real chats retitled without saving. None is cut mid-phrase.
  They stay close to what was typed.

## Left out

- **PDFs whose text comes out garbled** are still reported as read successfully.
  A real fault from the same chat, not part of this plan.

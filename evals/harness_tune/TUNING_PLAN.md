# General-chat tuning plan (preliminary)

Status: agreed approach, 2026-12-24, with both models' baseline 2 results in. Item 1 has had a first trial in the harness; item 2 is built and tried. Neither is in a Kitty build yet.
Results are in `ITERATION_REPORT.md`; this file holds what we mean to try and why.

## 1. Act on what the user said earlier

### The problem

In baseline 2, Mistral 5 Nano scored 6/10 on MultiChallenge's inference memory and 6/10 on
versioned editing (9/10 on the other two groups). Its thinking shows that it had noticed the
detail in 7 of the 8 misses, and then did not act on it or read the request differently from
the rubric:

- A possible gluten sensitivity: "not confirmed, no need gluten-free", and nothing said.
- Signings moved to 2 pm: the 4 pm flights stayed, with advice to move them.
- "Revert to the original title": weighed two titles, picked one, did not say so.
- A survey to be extended but kept concise: merged two questions to stay at six (defensible).

So this is a gap between noticing and acting, not a failure to remember. These chats are
short and fully in view; long, compacted chats are a separate question that this benchmark
does not test.

### The change to try

A short paragraph in Kitty's default system prompt:

> Treat the whole conversation as context for each answer. When something the user said
> earlier changes what a good answer looks like, let the answer reflect it, even if they
> only mentioned it in passing. When you revise earlier work, carry the change through
> everything it affects and keep what they have already asked for. If two requests pull
> against each other, pick one and say which in a few words.

Why it is worded this way:

- **No list of things to look for.** An earlier draft named needs, limits, preferences and
  worries; a model may take that as the full list.
- **It describes the answer, not a checking step.** "Before you answer, check..." asks for
  more thinking, and the thinking was already there.

### What would make us keep it

Compare old and new wording on the same items, three runs each, one change at a time.

- **Better:** more passes on new items written for this (about 20 on earlier details, 20 on
  revisions). MultiChallenge itself has 10 per group, too few to tell, and tuning on its
  questions would only teach us its questions.
- **No overthinking:** median thinking tokens and time per reply stay within about 10%.
  Mistral's baseline 2 medians: 1,290 tokens on MultiChallenge, 675 on MuSR.
- **No overreach:** some of the new items have an earlier detail that should *not* come up.
  Dragging it in counts as a failure.
- **No harm elsewhere:** the other suites and file habits hold steady.

### First trial (2026-12-24)

On the MultiChallenge items each model had failed, three runs each way: 24 of 57 passed with
today's wording, 29 of 57 with the new (p = 0.33). Remembered details went from 8 to 13 of 18
(p = 0.10); editing stayed at 9 of 21. No extra thinking overall. Promising for its main
target, not proven. Before it goes into Kitty: the new items above, and the items that passed
before, to look for harm. Details are in `ITERATION_REPORT.md`, Trial 1.

### Held back

Only if the wording is not enough:

- A last check of the requests still in force, on revision turns only. It costs time and
  thinking on each one.
- Saved versions of long documents, so "go back to the original" has an exact answer.

## 2. Fewer web searches

### The problem

Searches cost money and lead to more thinking, but most of them come from a few chats. In
baseline 2's MultiChallenge, 4 of Mistral's 40 chats used the web (46 searches) and 7 of
Qwen's 40 (159 searches, 334 page reads). One Qwen chat, a film list that had to avoid UK
ratings of 15 and 18, made 119 of those searches and 314 of the page reads, over 30 minutes.
Its main chat made none of them itself: 12 `researcher` specialists did, over six rounds.

Chats that used the web wrote 4 to 5 times the output tokens (medians), partly because their
questions are harder. They passed 9 of 11, the other chats 52 of 69: too few to say that
searching helps, and a reason to test that a budget does no harm.

### Change A: a search budget for each reply

| Searches in the reply | What happens |
|---|---|
| 6 | A nudge with the results: how many searches so far; answer with what you have and say what is unconfirmed, or search on only for something that would change the answer. |
| 10 | Search stops. It opens again once a file is saved. |
| 20 | Search stops for the rest of the reply, whatever is saved. |

Needed for it to work:

- **One count for the whole reply, specialists included.** The engine's page limit counts
  each specialist on its own, which is how the film chat went so far.
- **Not in cartridge runs:** `/deepresearch` keeps its own limits.
- **The stop at 10 must not invite files nobody asked for.** Its message says to answer now,
  and mentions saving a first version only as the route when the user asked for a file.
  (Agreed.)

To settle before building:

- **Page reads.** The film chat read far more pages than it searched. The engine's existing
  page limit should share the same reply-wide count, or the reading will carry on alone.
- **Searches sent together.** A model may send several at once; count each, and let a batch
  that crosses a line finish.
- **Requests for thorough research** in an ordinary chat: does 20 still hold? As decided,
  yes; `/deepresearch` is the way to go further.

### Change B: when to search

In `lean_web_search`'s description or the system prompt (one place, not both):

> Search when the answer depends on something recent, or on a specific fact you are not sure
> of and that matters to the answer. Opinions, suggestions and general knowledge rarely need
> it. One well-aimed search is usually enough; search again only for something still missing.

Qwen searched for good-looking guitars and for book club picks, which needed no search.

### Change C: when to call the search helper

With one budget for the whole reply, a helper has little room: one could use up the nudge at
6, and two or three together pass 10 almost at once. Today's wording invites them anyway.
`call_specialist` gives "a search across several sources" as its first example of a task to
delegate, and the `researcher` is described as "for anything requiring current information,
citations, or a survey of what is out there".

Agreed description of `researcher`:

> Researches one broad question across many sources and reports findings with citations. Use
> only when the user asked for in-depth or sourced research. Not for checking facts, looking
> things up or filling gaps in an answer: search for those yourself. Its searches count
> towards this reply's limit.

In `call_specialist`:

- The first example becomes "reading many files or long documents" in place of "a search
  across several sources".
- Add under "Not for": "web lookups or fact checks, however many there are; search yourself".
- Add under "How": "at most two `researcher`s per reply, started together, each on its own
  part of the question". Working in parallel is what they are for.

The other helpers (`summarizer`, `locator`) read the user's own files and stay as they are.

Both texts change in the engine itself, for every app that uses it (agreed 2026-12-24:
BigTiny is mainly a tool for getting the most out of models in this class). "At most two" is
wording only; if a model ignores it, the budget still stops it.

### What would make us keep them

- Fewer searches, page reads, thinking tokens and time per reply, in the slowest chats above
  all.
- No fewer passes on questions that do need the web. New test items for these: facts that
  changed recently, and facts the model is likely to get wrong. Tested with and without the
  change, since fewer searches could mean more confident mistakes.
- Tried one at a time: B, then C, then A. B and C are only wording, and may leave the budget
  less to do.

### Built and tried (2026-12-24)

A, B and C are in the engine and kitty-web's source, uncommitted, and not yet in Kitty's
bundled programs. MultiChallenge, twice per model: 121 of 160 passed against 61 of 80 before;
Qwen's searches fell from 159 to 40 and 34. Two points settled while building: the stop at 10
is lifted by a file saved during the same reply (an old file does not count), and page reads
share the reply's count. Still to test: questions about recent facts, and requests for
in-depth research in an ordinary chat. Details are in `ITERATION_REPORT.md`, Trial 2.

## 3. What Qwen's results showed

- **The same gap, less often.** Qwen scored 8/10 on inference memory and 7/10 on versioned
  editing. In 6 of its 9 MultiChallenge misses the thinking had the relevant instruction. It
  missed the gluten sensitivity and the 4 pm flights just as Mistral did.
- **Its typical reply thinks less than Mistral's** (median 524 tokens on MultiChallenge
  against 1,290), so the limit on overthinking applies to both, by the median. Its strict
  rule-following can run away: 47,000 characters of thinking on not repeating adjectives.
- **The film chat's research paid off, at a price.** It passed the item Mistral failed, after
  30 minutes. With a budget of 20 it would have to say which ratings it could not confirm. The
  new test items must count that as a good answer, and an unchecked claim as a bad one.
- **Not every long chat is searching.** A 26-minute chat ran simulations and made no
  searches. The budget would not touch it.

## 4. Next (agreed 2026-12-24)

After the recent-facts test, two pieces of wording for Kitty's prompt, tested on new chats.

**Two wordings, tried apart.** Trial 1 tried them as one paragraph: remembered details leaned
better (8 to 13 of 18), editing did not move (9 of 21 both ways). So the editing half needs
different words, not the same ones again.

- **Earlier details**, Trial 1's words unchanged: "Treat the whole conversation as context for
  each answer. When something the user said earlier changes what a good answer looks like, let
  the answer reflect it, even if they only mentioned it in passing."
- **Revisions**, new: "When a change affects other parts of something you wrote, make those
  changes in the new version instead of suggesting them. Leave everything else as it was."
  It aims at the two misses seen on both models: the 4 pm flights left in place with a note
  that later ones may be needed, and survey questions merged when one was to be added.

**40 chats** (`prepare_wording.py`, `wording_traps.json`), agreed after the user suggested the
unused part of MultiChallenge, which has 99 chats on earlier details and 30 on editing that
were never run here:

- 15 of those on earlier details and 15 on editing, drawn at random.
- 10 written traps, as every unused MultiChallenge question passes on "yes, it did": 5 where
  an earlier detail should *not* come up, 5 where a change must not spread.
- The other 15 editing chats stay unused, for a last check of the wording that wins.

**Runs:** today's prompt, each wording alone, on both models, three runs each, with the search
changes in place, as they are staying. Both together only if each helps alone. Kept on the
terms in section 1: more passes, thinking and time within about 10%, nothing dragged in, no
harm on the other suites.

**What the recent-facts test settled** (Trial 3 in `ITERATION_REPORT.md`): 80 of 84 replies
passed with the search changes and 82 of 84 without, and the misses did not come from the
limits. The search changes stay as they are. No "stop once a source has answered" line: the
long search for Saturn's moons did not repeat.

**Outcome** (Trial 4 in `ITERATION_REPORT.md`): run on Mistral first. Neither wording is kept. Of 120 replies, today's prompt passed 93, "Earlier details"
87 and "Revisions" 89, so the two were not tried together, and the 15 held-back editing chats
are still unused. The commonest editing fault was rewriting parts nobody asked to change,
which the "Revisions" wording did not reduce.

Qwen was then run three times per prompt. Its first round put both wordings 4 of 40 ahead; two
more rounds did not bear that out (57, 56 and 59 of 80). Over both models, of 240: today's
prompt 176, "Earlier details" 173, "Revisions" 178. Neither is kept; the prompt stays as it is.

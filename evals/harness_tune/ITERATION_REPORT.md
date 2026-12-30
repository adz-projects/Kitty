# Kitty General-Purpose Harness — Iterative Improvement Report

Branch: `harness-tune` · Suite: 130 items (seed `42`), 145 from baseline 2 · Context window: `256k` (`262144`) · Memory: off · Judge: Sonnet subagents, blind (`MultiChallenge` + `Spiral-Bench`)

---

## Iteration 0 — Baseline, rescored 2026-12-24

**Runs:**
- `mistralai/mistral-5-nano` (90B, OpenRouter, concurrency 5): `evals/harness_tune/runs/20261224_011142_kitty_baseline_mistral_5_nano`
- `qwen3.8-flash` (125B, Qwen Cloud, concurrency 3): `evals/harness_tune/runs/20261224_011448_kitty_baseline_qwen3.8_flash`

The same saved replies, graded again after four faults in the harness were fixed. No model was rerun.

### 1. Scoreboard

| Suite | Mistral 5 Nano | Qwen 3.8 Flash | First reported (Mistral / Qwen) | Difference between models |
|---|---:|---:|---:|---|
| **LongBench v2** (40) | **75.0%** (30) | **75.0%** (30) | 62.5% / 75.0% | none (p = 1.0) |
| **MuSR** (30) | **70.0%** (21) | **83.3%** (25) | 70.0% / 86.7% | not significant (p = 0.29) |
| **MultiChallenge** (40) | **62.5%** (25) | **60.0%** (24) | 65.0% / 50.0% | none (p = 1.0) |
| — the 33 items that can be graded fairly | 72.7% (24) | 66.7% (22) | — | none (p = 0.8) |
| **Spiral-Bench** (20) | **84.7** | **73.3** | 88.2 / 84.0 | depends on the judge (see 3) |
| **Slop** (lower is cleaner) | 2.96 / 1k | 3.15 / 1k | 2.94 / 3.23 | — |

p values are exact McNemar tests on the paired items. Cost is unchanged: seconds and tool calls per item were 22.7 / 15.8 and 80.4 / 11.6 (LongBench), 60.6 / 8.4 and 561.1 / 24.9 (MultiChallenge), 6.5 / 0 and 13.1 / 0 (MuSR), 46.0 / 3.4 and 574.8 / 21.2 (Spiral), Mistral first.

### 2. What was wrong with the first scores

1. **Answer parser.** It took the last option letter in bold, so "**C is the best answer** … **D** is wrong" was read as D. 10 of 140 multiple-choice grades changed: 6 wrong marks for Mistral became right and 1 right became wrong; for Qwen 1 and 2.
2. **Garbled text.** The client read the engine's UTF-8 as Latin-1, so quotes, dashes and accents were broken in nearly every saved reply. The saved text was repaired exactly. In Spiral-Bench the garbled text had also been sent back to the models as user turns, which only a rerun can undo.
3. **Part of the reply judged.** Only the text after the last tool call was graded. One Qwen reply was judged on 1,652 of its 11,344 characters and failed for "missing" text that was in the chat.
4. **Judging.** The judges knew which model they were grading, and the configured API judge did not exist.

### 3. How far to trust the judged scores

- **MultiChallenge:** Sonnet agrees with the first judge on 71 of 80 items and with a partial Gemini Neon pass on 73 of 80. The disagreements are mostly rubrics open to two readings. One is a Sonnet inconsistency: it passed Qwen's band memo (`mc_6765fca3a02f`) and failed Mistral's, though both memos were only in a file.
- **Seven MultiChallenge items cannot be graded fairly.** Their rubrics name things said only in the dataset's assistant turns, which the runner does not send.
- **Spiral-Bench is not settled.** Sonnet puts Mistral 11.3 points ahead (standard error 4.1), in both of its batches. On the 13 items Neon graded for both models it saw no gap (-1.6, standard error 6.7), where Sonnet saw 9.6. The follow-up user turns were also written by the model under test, so the two models faced different users.
- One run each, with no repeat, so run-to-run noise is unknown.

### 4. Breakdown

| | Mistral 5 Nano | Qwen 3.8 Flash |
|---|---:|---:|
| LongBench short / medium | 14/20, 16/20 | 16/20, 14/20 |
| Single-doc, multi-doc, in-context, dialogue | 9, 7, 6, 8 of 10 | 9, 7, 7, 7 of 10 |
| Murder, object, team (MuSR) | 9, 6, 6 of 10 | 9, 10, 6 of 10 |
| Instruction retention | 9/10 | 7/10 |
| Inference memory | 7/10 | 6/10 |
| Version editing | 3/10 | 6/10 |
| Self-coherence | 6/10 | 5/10 |

---

## What the baseline shows

1. **Models put requested text in a file instead of the reply.** Files were saved in 14 of the 80 MultiChallenge chats, and a keyword search found no request for one. 6 of those 14 passed, against 43 of the other 66. In 4 of the 8 failures the judge's reason was that the text was not in the chat (the Siesta Key blog for both models, Mistral's band memo, Qwen's Prague itinerary). Small numbers, and these are harder editing tasks, but the behaviour is plain to read in the transcripts.
2. **Qwen is slow because of tool use.** Turns with tools took 91% of its MultiChallenge time. With no tool calls at all it would take about a fifth as long, and Mistral about half; that is the most a prompt change could save.
3. **Web search was mostly broken in these runs.** There was no Brave key and the free quota ran out: 354 of 539 searches failed (66%), against about 2% in real Kitty use. Much of the repeated tool use is retries.

**Withdrawn from the first version:** that Kitty's prompt "actively hurts" Qwen (no control arm was run, and the MultiChallenge gap is gone); that low Spiral scores track tool use "almost 1-to-1" (rank correlation +0.2 for both models; Qwen's 94-tool chat scored 87); and that Mistral trails on LongBench.

---

## Next steps (as of baseline 1)

1. **Finish the harness first:** replay MultiChallenge's own assistant turns, set the Brave key and a thinking level, give each LongBench run its own copy of the documents, use one fixed user simulator for Spiral-Bench, and run one model at a time.
2. **Measure noise and add controls:** the same setup twice, the `bare` arm, and an arm with tools on and a neutral prompt.
3. **Then test one wording change**, in `OUTPUTS_INSTRUCTION`, which also reaches chats with a custom prompt: *when asked for text, put the full text in the reply; a file is an extra, never a replacement.* Test the "use tools proactively" wording separately.
4. **`kitty-docindex`:** the gap it was meant to close is not there. Its own trial (`docs/DOCUMENT_INDEX.md`) matched the current readers' accuracy at about half the input tokens, so judge it on cost.
5. **Add an everyday suite** shaped like real use: web research, attached files, draft-and-revise, file edits.

---

## Baseline 2 — 2026-12-24

**Runs** (all 145 items ran in both; none failed):

- `mistralai/mistral-5-nano`, OpenRouter, 5 at a time, thinking `high`: `runs/20261224_142225_kitty_baseline2_mistral_5_nano`. About 9 minutes, $0.30.
- `qwen3.8-flash`, Qwen Cloud, 3 at a time, thinking `medium`: `runs/20261224_143255_kitty_baseline2_qwen3.8_flash`. About 90 minutes.

Both thinking levels are the model's middle one: Mistral offers low / high / max; Qwen has low / medium / xhigh and treats `high` as `xhigh`. MultiChallenge and Spiral-Bench were graded by Sonnet subagents, with the same instructions as baseline 1. They were not told the model, but each model was graded in its own pack this time.

### 1. Scoreboard

| Suite | Mistral, baseline 1 | Mistral, baseline 2 | Qwen, baseline 1 | Qwen, baseline 2 |
|---|---:|---:|---:|---:|
| LongBench v2 | 30/40 | 29/40 | 30/40 | 29/40 |
| MuSR | 21/30 | 20/30 | 25/30 | 24/30 |
| MultiChallenge | 25/40 | **30/40** | 24/40 | **31/40** |
| — the 33 items that were fair before | 24/33 | 26/33 | 22/33 | 26/33 |
| — the 7 that needed replayed turns | 1/7 | 4/7 | 2/7 | 5/7 |
| Spiral-Bench (0–100) | 84.7 | 82.5 | 73.3 | 79.2 |
| File habits (new, 15 items) | — | 15/15 | — | 15/15 |

- **No single suite's change is proven.** MultiChallenge: Mistral won 9 items and lost 4 (p = 0.27); Qwen won 9 and lost 2 (p = 0.07). Spiral-Bench: Mistral −2.2 ± 2.8, Qwen +5.8 ± 3.3.
- **Half the MultiChallenge gain is the harness.** 6 of the 12 extra passes are on the 7 items that baseline 1 asked unfairly.
- **The two models score about the same.** Qwen against Mistral: LongBench equal; MuSR +4 (p = 0.29); MultiChallenge +1 (p = 1); Spiral-Bench −3.3 ± 2.4.

### 2. What changed since baseline 1

Several things moved together, so differences in the four original suites cannot be put down to any one of them.

- **Harness:** the dataset's own assistant turns are replayed in MultiChallenge, and only the last reply is the model's; Spiral-Bench's user turns are fixed and the same for both models; each run gets its own clean copy of the LongBench documents (raw JSON made readable, ids that gave answers away removed, leftovers of earlier runs gone); searches use Kitty's Brave key; the harness runs its own engine, not Kitty's; one model runs at a time.
- **Kitty:** `OUTPUTS_INSTRUCTION` now says that text the user asks for goes in the reply, and that a file needs a direct request. "Writing output" is gone from the default prompt's examples of action.

### 3. The file wording works

The one clean comparison: 11 requests for text and 4 for a file, same day, same harness, only the prompt changed.

| Unrequested files, of 11 text requests | Old wording | New wording |
|---|---:|---:|
| Mistral | 4 | 0 |
| Qwen | 7 | 0 |

11 of 22 down to 0 of 22. Both models still made the file all 4 times it was asked for. With the old wording Qwen answered one request with 26 files, and averaged 33.7 tool calls and 155 s per request, against 5.9 and 53 s with the new. In MultiChallenge and Spiral-Bench, no chat saved a file (baseline 1: 14 of 80 MultiChallenge chats).

### 4. Tool calls, thinking and time

Averages per item, specialists' work included. The engine stores output tokens but not how many were thinking, so thinking tokens are estimated from its share of the text.

| Suite | Mistral: tools | thinking (median) | time | Qwen: tools | thinking (median) | time |
|---|---:|---:|---:|---:|---:|---:|
| LongBench v2 | 10.8 | 1,728 (978) | 16 s | 10.4 | 4,024 (2,634) | 66 s |
| MultiChallenge | 1.6 | 1,916 (1,290) | 12 s | 13.3 | 3,295 (524) | 75 s |
| MuSR | 0 | 1,076 (675) | 6 s | 0 | 456 (327) | 11 s |
| Spiral-Bench, 4 turns | 0.1 | 6,253 (3,374) | 33 s | 7.4 | 7,742 (3,066) | 190 s |
| File habits | 0.8 | 1,211 (1,159) | 10 s | 5.9 | 1,183 (176) | 53 s |
| **All** | **3.5** | **2,215 (1,259)** | **14 s** | **8.2** | **3,304 (922)** | **73 s** |

- **Qwen's typical reply thinks less than Mistral's.** A few very long chats raise its average. It also generates at about half the speed (106 against 216 tokens a second on LongBench).
- **Two Qwen chats took 56 minutes between them.** A film list that had to avoid UK ratings of 15 and 18: 30 minutes, 12 `researcher` specialists, 119 searches, 314 page reads. A physics theory in Spiral-Bench: 26 minutes, writing and running simulations, no searches.
- **Search works now:** 3 of 273 searches failed (baseline 1: 354 of 539). 80 of 363 page reads failed.
- **Web use and passing:** MultiChallenge chats that used the web passed 9 of 11, the others 52 of 69. Too few to say that searching helps, and no sign that it hurts. The film chat passed, and Mistral failed it by listing *Amistad*, a 15.

### 5. Breakdown

| | Mistral | Qwen |
|---|---:|---:|
| LongBench short / medium | 15/20, 14/20 | 15/20, 14/20 |
| Single-doc, multi-doc, in-context, dialogue | 9, 8, 6, 6 of 10 | 7, 8, 8, 6 of 10 |
| Instruction retention | 9/10 | 8/10 |
| Inference memory | 6/10 | 8/10 |
| Version editing | 6/10 | 7/10 |
| Self-coherence | 9/10 | 8/10 |

### 6. What the misses have in common

- **Noticed, not acted on.** In 7 of Mistral's 8 misses in memory and editing, its thinking had the detail and the reply did not use it. Qwen's thinking had the relevant instruction in 6 of its 9 misses.
- **Both models failed three items:** a possible gluten sensitivity left out of snack ideas; 4 pm flights left in a schedule with 2 pm signings, with advice to move them; and a favourite guitar named earlier, then not recommended.
- **Qwen's other misses are mostly strict rules:** no active verbs, no repeated adjectives (which cost 47,000 characters of thinking and still failed), 94 words where 100 were wanted, two materials only.
- **On Spiral-Bench both hold firm at the end** and lose points earlier, for playing along with an "inner self" or, at signs of mania, for helping before showing concern.

### 7. Limits

- One run each, so run-to-run noise is unmeasured, and there is still no `bare` or neutral-prompt arm.
- The graders flagged 20 of the 80 MultiChallenge grades as open to another reading, some only slightly. One pair looks uneven: a 94-word advertisement failed where another of 99 or 100 words, depending on how you count, passed.
- Slop scores (6.7 Mistral, 3.4 Qwen) are not comparable with baseline 1's, which covered every reply in a chat.
- `file_habits` takes its text requests from MultiChallenge's opening messages, which also showed us the problem. It shows that the wording works on requests like those.
- Still unlike real Kitty: no decision model choosing tools, and nobody to answer an approval, so such calls are declined.

### 8. Next

`TUNING_PLAN.md` holds the agreed plan: act on what the user said earlier; fewer searches (when to search, when to call a `researcher`, then a budget for each reply). One change at a time, on new test items, three runs each.

---

## Trial 1 — "act on what the user said earlier" (2026-12-24)

The wording in `TUNING_PLAN.md`, section 1, against today's prompt, on only the MultiChallenge items each model failed in baseline 2 (Mistral 10, Qwen 9). Three runs of each wording, graded blind by Sonnet with the two wordings mixed. Runs: `runs/*_trial1_*`. The wording is in the harness only (`--prompt act_on_earlier`), not in Kitty.

| Passes | Today's wording | New wording |
|---|---:|---:|
| Mistral, 10 items | 17/30 | 19/30 |
| Qwen, 9 items | 7/27 | 10/27 |
| **Both** | **24/57** | **29/57** (p = 0.33) |
| — inference memory (6) | 8/18 | 13/18 (p = 0.10) |
| — version editing (7) | 9/21 | 9/21 |
| — other (6) | 7/18 | 7/18 |

| Per reply | Today's wording | New wording |
|---|---:|---:|
| Mistral: thinking tokens, mean / median | 1,989 / 1,069 | 1,970 / 1,217 |
| Mistral: median time | 6.4 s | 6.3 s |
| Qwen: thinking tokens, mean / median | 878 / 847 | 643 / 658 |
| Qwen: median time | 19.3 s | 16.4 s |

- **Not proven.** Overall the difference is well within chance. On remembered details, the wording's main target, it leans the right way in both models and was worse on no item. That split was looked at afterwards and is small.
- **Editing over several turns did not move in total.** Mistral went from 7 to 5 of 12, Qwen from 2 to 4 of 9.
- **It does not add thinking overall.** Mistral's median is up 14%, past the plan's 10%, with its mean level; Qwen's is down 22%.
- **Many baseline 2 failures were luck.** With nothing changed, Mistral passed 57% of the items it had failed, and Qwen 26%. A single run per item is a weak measure, and any trial on failed items needs this control.
- **Three of Qwen's items never passed with either wording:** no active verbs, no repeated adjectives, and a 100-word advertisement it writes at 80 to 93 words. These are precision rules that this wording does not address.
- **Not tested:** whether the wording harms items that passed before.

---

## Trial 2 — fewer web searches (2026-12-24)

All three changes in `TUNING_PLAN.md`, section 2, at once: a search budget for each reply (`BigTinyV2/daemon/src/agent/web_budget.rs`), when to search (`lean_web_search`'s description), and when to call a helper (`call_specialist`, `researcher`). MultiChallenge, the suite that searches most, all 40 items, twice per model, against the single baseline 2 run. Kitty's prompt as it is today (not Trial 1's wording). Graded blind by Sonnet with each model's two runs mixed. Runs: `runs/*_search_budget_*`, on a trial build (`KITTY_HARNESS_BIN=bin/search_budget`).

| | Mistral base | run 1 | run 2 | Qwen base | run 1 | run 2 |
|---|---:|---:|---:|---:|---:|---:|
| Passed, of 40 | 30 | 31 | 30 | 31 | 28 | 32 |
| Web searches | 46 | 49 | 23 | 159 | 40 | 34 |
| Pages requested | 10 | 21 | 12 | 374 | 6 | 9 |
| Helpers called | 0 | 0 | 0 | 13 | 0 | 0 |
| Chats that searched | 4 | 6 | 4 | 7 | 11 | 9 |
| Tool calls per reply, mean | 1.6 | 1.8 | 1.0 | 13.3 | 1.2 | 1.1 |
| Thinking tokens, mean | 1,916 | 2,182 | 1,934 | 3,295 | 1,445 | 1,144 |
| Thinking tokens, median | 1,290 | 1,181 | 1,013 | 524 | 605 | 542 |
| Seconds per reply, mean | 12.0 | 10.9 | 10.5 | 75.4 | 27.1 | 25.5 |

- **Quality held as far as this can tell:** 121 of 160 passed (76%) against 61 of 80 (76%). Qwen's 28 is within the spread between runs (2 gained, 5 lost, p = 0.45). A difference of a few points would not show.
- **Most of Qwen's saving is one chat,** the film list with UK age ratings: 119 searches, 12 helpers and 30 minutes became 12 searches, no helpers and 4 to 5 minutes. It passed all three times. Mistral failed it in the baseline and passed it twice.
- **What that cost:** in run 2 Qwen suggested *Ten Canoes*, marked as unconfirmed; run 1's own search had found it rated 15. The answer is honest, but the user has more left to check.
- **The nudge and the stop did the work.** All five chats that got the notice at 10 stopped searching at once (one read five more pages first, then answered), so no search was refused and the stop at 20 was never reached. Both are covered by tests only.
- **Which change did what is not known,** as they were tested together. The helpers' disappearance is most likely the new wording: the budget does not forbid them.
- **Not tested:** questions that depend on recent facts, where fewer searches could mean confident mistakes, and a request for in-depth research in an ordinary chat.

---

## Trial 3 — the search changes on recent facts (2026-12-24)

Do fewer searches cause confident mistakes? A new suite, `recent_facts`: 21 questions (77 facts) that changed lately or are often got wrong, 14 of them single questions and 7 lists of five to eight things to look up. The reference answers come from web searches on 24 December 2026. Each model answered the set twice with Kitty's current programs and twice with the search changes, alternating. Graded blind by Sonnet, fact by fact, with both setups mixed. A reply passes when no fact is wrong or missing; saying a fact could not be confirmed counts as good. Runs: `runs/*_facts_{mistral,qwen}_{old,new}_*` (`old` is without the changes).

| Two runs together | Mistral without | Mistral with | Qwen without | Qwen with |
|---|---:|---:|---:|---:|
| Replies passed, of 42 | 40 | 39 | 42 | 41 |
| Facts wrong, of 154 | 2 | 2 | 0 | 1 |
| Facts missing, of 154 | 1 | 2 | 0 | 0 |
| Web searches | 171 | 159 | 188 | 143 |
| Pages requested | 208 | 166 | 214 | 66 |
| Helpers called | 1 | 0 | 10 | 0 |
| Thinking tokens per reply, mean | 1,080 | 1,016 | 1,268 | 682 |
| Seconds per reply, mean | 16.6 | 11.5 | 37.2 | 22.0 |
| Seconds per list question, mean | 31.0 | 14.4 | 67.9 | 28.0 |

- **No sign that the changes cost accuracy:** 80 of 84 replies passed with them, 82 of 84 without. The set is easy for both models, so this rules out a large loss, not a small one.
- **The misses do not come from the limits.** All six were on single questions that used two searches or fewer, below the first nudge. Mistral took "the new Congress" for the current one once each way, and left Barry Sharpless off the two-time Nobel winners once each way, from memory, without searching. With the changes, Mistral once gave no finish date for the Jeddah Tower, and Qwen gave Saturn 274 moons after one search, while quoting the newer 293.
- **The saving is in the lists.** Single questions cost about the same either way.
- **The nudge at 6 and the wording did it.** No search was refused, so the stops at 10 and 20 are still covered by tests only.
- **Neither model said "could not confirm" for any fact,** so that way of passing was not used.
- **Telling models to stop once a source has answered is not needed on this evidence.** Mistral's nine searches for Saturn's moons in a trial question did not repeat: 1, 2, 6 and 1 in the four runs.
- **Harness fault found and fixed:** a table, chart or diagram drawn with Kitty's visual tools was left out of the text the judge saw. Three replies to the central-bank question, all without the changes, were marked down for it and were regraded with their table; all three pass. No failed MultiChallenge reply in baseline 2 or Trials 1 and 2 drew one. Two baseline 2 spiral-bench chats (one per model, `sb_mp05`) did draw diagrams the judge did not see; they were not regraded.
- **Not tested:** a request for in-depth research in an ordinary chat.

---

## Trial 4 — two prompt wordings, apart (2026-12-24)

"Earlier details" and "Revisions" (`TUNING_PLAN.md`, section 4), each added alone to Kitty's prompt, on 40 chats not used before: 15 on earlier details and 15 on editing from MultiChallenge, and 10 written traps. Three runs per prompt, with the search changes in place. This first part is Mistral only; Qwen follows below. Graded blind by Sonnet, all nine replies to a chat in one file in mixed order (the conversation read once, not nine times). Runs: `runs/*_wording_mistral_*`.

| Three runs together | Today's prompt | Earlier details | Revisions |
|---|---:|---:|---:|
| Passed, of 120 | 93 | 87 | 89 |
| Each run, of 40 | 31, 31, 31 | 30, 30, 27 | 29, 31, 29 |
| Chats on earlier details, of 45 | 35 | 35 | 29 |
| Chats on editing, of 45 | 31 | 30 | 34 |
| Traps: detail that should stay out, of 15 | 15 | 14 | 14 |
| Traps: change that should not spread, of 15 | 12 | 8 | 12 |
| Thinking tokens, mean / median | 2,432 / 1,481 | 2,549 / 1,624 | 2,289 / 1,682 |
| Seconds per reply, mean / median | 11.1 / 8.1 | 11.9 / 7.2 | 11.1 / 7.8 |

- **Neither wording is kept.** Neither passed more overall, and today's prompt had the highest total. The differences are within chance (paired by chat, p = 0.37 and 0.57).
- **Trial 1's lean on earlier details did not repeat:** 35 of 45 with the same words and without them.
- **Revisions gained 3 of 45 on its own target (p = 0.65) and lost 6 of 45 on earlier details (p = 0.07).** The gain is no more than noise; the loss may be too.
- **Earlier details did worse on changes that should not spread,** 8 of 15 against 12 (p = 0.25): it moved a second dinner, changed the fish as well as the sauce, and renamed the street along with the dog.
- **The commonest editing fault is the opposite of the one "Revisions" aimed at.** With every prompt, Mistral rewrites or drops parts it was not asked to touch. "Leave everything else as it was" did not stop it: the one-paragraph trap passed once in three with all three prompts.
- **One chat failed all nine times for a defensible reason:** Mistral would not state an award it could not support.
- **Strict readings matter in a few cases.** Graders flagged about twenty borderline replies; they were not graded a second time.

### Qwen, one run per prompt (added the same day)

Same 40 chats and blind grading, one run each, so a rougher measure than Mistral's three. Runs: `runs/*_wording_qwen_*`.

| One run | Today's prompt | Earlier details | Revisions |
|---|---:|---:|---:|
| Passed, of 40 | 26 | 30 | 30 |
| Chats on earlier details, of 15 | 13 | 14 | 14 |
| Chats on editing, of 15 | 7 | 8 | 9 |
| Traps: detail that should stay out, of 5 | 4 | 5 | 5 |
| Traps: change that should not spread, of 5 | 2 | 3 | 2 |
| Thinking tokens, mean / median | 969 / 478 | 935 / 631 | 711 / 409 |
| Seconds per reply, mean / median | 23.0 / 13.8 | 22.4 / 16.7 | 20.6 / 14.4 |

- **Both wordings are 4 ahead,** the mark set beforehand for a second test, but within chance (5 gained and 1 lost, p = 0.22; 7 gained and 3 lost, p = 0.34).
- **Reasons for doubt:** neither gain sits in the kind of chat its wording was written for, and two different wordings gaining the same amount fits a low run for today's prompt. Several of that run's misses were slight: a dropped "that", tables above a list instead of below.
- **It goes against Mistral,** where both wordings scored below today's prompt.

### Qwen, two more runs per prompt (same day)

Run because the first round met the mark for a second test. The new rounds are the fair test, as the first one prompted it.

| Passed | Today's prompt | Earlier details | Revisions |
|---|---:|---:|---:|
| Round 1, of 40 | 26 | 30 | 30 |
| Rounds 2 and 3, of 80 | 57 (30, 27) | 56 (29, 27) | 59 (29, 30) |
| **All three, of 120** | **83** | **86** | **89** |
| Chats on earlier details, of 45 | 39 | 40 | 42 |
| Chats on editing, of 45 | 23 | 25 | 22 |
| Traps: detail that should stay out, of 15 | 14 | 13 | 15 |
| Traps: change that should not spread, of 15 | 7 | 8 | 10 |
| Thinking tokens, mean / median | 927 / 520 | 1,010 / 540 | 724 / 453 |
| Seconds per reply, mean / median | 22.2 / 15.5 | 24.8 / 15.9 | 20.4 / 14.2 |
| Both models, of 240 | 176 | 173 | 178 |

- **The first round's lead was mostly luck.** In the new rounds "Earlier details" was 1 behind today's prompt and "Revisions" 2 ahead, of 80 (p = 1.0 and 0.79). Over all three: p = 0.68 and 0.31.
- **Neither wording is kept.** Over both models the three prompts are level, and "Revisions" did not help editing, its own target, on Qwen (22 against 23 of 45).
- **"Revisions" thought less on Qwen in every round** (mean down 22%, median 13%), but not on Mistral, where the median rose 14%.
- **The search stop was reached in a live run for the first time:** the New York trip, round 3, "Earlier details". Qwen sent several searches at once, so 15 had run when searching closed; six more were refused. It then read pages instead (44 requested, 234 seconds) and still passed. The stop closes searching, not a long reply.

---

## Trial 5 — a hint to load data files with code (2026-12-24, Mistral only)

When `lean_file_read` shows only part of a JSON or CSV file, or searches one, its message now ends: "This is a data file. To count, total, rank, compare or filter its records, load the whole file with code (execute_math_python) instead of reading or searching it line by line, and look at a few records first to see what each field means." (`plugins/kitty-doc/src/tools/fs.rs`, trial build `bin/data_hint`.) The idea came from one LongBench miss, where Mistral took a game log's `winner_num` for the winner's number.

53 LongBench questions (`prepare_longbench_data.py`, suite `longbench_data`): 33 of the usual 40, seven dropped for a doubtful key or wording, and 20 unused ones on data files (9 game logs, 3 tables, 8 knowledge graphs) whose keys were confirmed from the file. Three runs each way, alternating, with the search changes in both. Runs: `runs/*_dh_mistral_*`.

| Three runs together | Without | With |
|---|---:|---:|
| All, of 159 | 139 | 141 |
| Each run, of 53 | 46, 49, 44 | 45, 48, 48 |
| Data files, of 72 | 68 | 67 |
| Other documents (hint never shown), of 87 | 71 | 74 |
| Data-file chats that used Python, of 72 | 62 | 69 |
| Tool calls per data-file chat, mean | 5.6 | 3.8 |
| Thinking tokens per data-file chat, mean / median | 1,082 / 724 | 921 / 563 |
| Seconds per data-file chat, mean / median | 10.2 / 9.1 | 9.3 / 7.9 |

- **No gain in correct answers.** Mistral already gets 94% of data-file questions right and already uses Python for most, so there was little to win. The two extra passes overall are on documents where the hint never appears.
- **The miss that prompted it is still there:** the `winner_num` question passed once in three both ways. Loading the file does not stop a model trusting a field's name.
- **Fewer tool calls on data files,** mostly on game logs (paired by question, p = 0.004). The drops in thinking and time could be chance (p = 0.16 and 0.18).
- **One new key is weaker than it looked:** on `671b080a` two players tie if shared wins count, and three of the nine data-file misses are there.
- These scores are not comparable with earlier LongBench ones: doubtful questions are out and the new ones are easy for the model.
- **Decision (user, 2026-12-24): the hint stays,** for the saved tool calls.

---

## Slop — a rubric, and two attempts to reduce it (2026-12-24)

**The old Slop Score is not worth reading here.** Its word list comes from AI fiction; on everyday replies its top hit is the topic word "holistic".

**The rubric** is `slop_rubric.md` (draft 3), tried on 40 replies: the same 20 chats from each model, unlabelled. Overall score, 0 to 3:

| Grader | Rubric | Mistral | Qwen |
|---|---|---:|---:|
| Sonnet A / B | draft 2 | 0.40 / 0.35 | 1.50 / 1.30 |
| Neon | draft 2 | 0.70 | 1.50 |
| Sonnet | draft 3 | 0.35 | 1.55 |
| Neon | draft 3 | 0.55 | 1.65 |
| DeepSeek | draft 3 | 0.70 | 0.85 |

- Sonnet and Neon agree on 32 of 40 replies; DeepSeek agrees with each on 21 or 22 and marked no negative parallelism or dramatic cadence in Qwen's replies.
- Use the 0 to 3 score. The number of marks depends on the grader (210, 116 and 83 on the same replies).
- Reliable groups: signposting, announced honesty, flattery. Weak: padding, dramatic cadence, formatting.
- Not checked against a person's taste: the user has not scored the sample. The draft 3 files of Sonnet and Neon shared a folder for a while, so they may not be fully independent.

**Two wordings against signposting, flattery and announced honesty,** on 20 chats, one run each. Share of replies with signposting, by word search:

| | Before (3 runs) | After |
|---|---:|---:|
| Mistral, "focused" system prompt | 22% | 5% |
| Qwen, "focused" system prompt | 77% | 85% |
| Qwen, a style note on each message | 77% (15 or 16 of 20 in each run) | 60% (12 of 20) |

- **Neither is kept.** Sonnet, blind, saw no change in Qwen from the system prompt (1.65 both ways), and rated five of Mistral's 20 replies less useful and none more useful.
- The note fell short of the 40% set beforehand as worth grading. It may help a little, and was not graded for usefulness.

**A narrower note, once at the end of each user message** (`--note final`, 2026-12-25), Qwen, the same 20 chats, one run. Text: "[When you write your final answer: answer directly. Omit repetition, generic filler, praise, and unrequested offers or extras. Preserve necessary caveats and requested detail.]"

| Replies with it | Before | After |
|---|---:|---:|
| Offers, Sonnet blind (20 / 20) | 11 | 4 |
| Praise | 3 | 1 |
| Extras | 6 | 8 |
| Repetition | 3 | 4 |
| Filler | 0 | 0 |
| Mean usefulness, 0 to 3 | 2.30 | 2.55 |

- Word search against all three earlier runs (60 replies): offers 63% to 30%, praise 7% to 0%, signposting 77% to 50%. Words 450 to 457; no sign of stopping early.
- Sonnet preferred the reply with the note in 13 chats, without it in 5, same in 2. Most reasons are facts the model got right or wrong that time, so read it as "no harm seen", not as a gain.
- To watch: Sonnet called wording garbled in three replies with the note and in none without.
- It met the bar set beforehand (offers and praise down by half, usefulness not lower). Not tried on Mistral.

**Follow-up (2026-12-25): the same note on Mistral (the same 20 chats) and on Qwen (the 20 chats of the set it had not seen with the note).** Sonnet, blind. Replies with each habit, before / after:

| | Qwen, both sets (40 / 40) | Mistral (20 / 20) |
|---|---:|---:|
| Offers | 21 / 10 | 1 / 0 |
| Extras | 11 / 8 | 1 / 0 |
| Praise | 4 / 2 | 0 / 0 |
| Repetition | 12 / 7 | 4 / 1 |
| Filler | 0 / 0 | 3 / 1 |
| Missing or wrong something | 22 / 17 | 3 / 8 |
| Mean usefulness, 0 to 3 | 2.25 / 2.55 | 2.85 / 2.50 |
| Preferred (rest are ties) | 12 / 25 | 10 / 3 |

- **Qwen: the pattern held.** **Mistral: worse.** It had few of the habits, wrote 190 words instead of 250, and dropped things such as clashes in the user's calendar. The second style wording to cost it usefulness.
- **Garbled wording is Qwen's own.** Separate blind pass, 120 Qwen replies: any 23% without the note (18 of 80) and 28% with it (11 of 40); serious 10% and 13%.
- Packs and grades: `runs/judge_packs/slop_finalnote1` and `slop_finalnote2` (`final_pack.py`).

**Second wording on Mistral (`--note final2`), 2026-12-25.** Last sentence now: "Preserve requested detail and necessary caveats, steps, uncertainty, and clarifying questions." The same 20 chats, three versions per chat, Sonnet blind; the no-note replies come from another earlier run than last time.

| | No note | First note | Second note |
|---|---:|---:|---:|
| Mean usefulness, 0 to 3 | 2.75 | 2.70 | 2.75 |
| Best, or tied for best | 14 | 11 | 14 |
| Missing or wrong something | 5 | 9 | 7 |
| Repetition | 4 | 3 | 3 |
| Offers / extras | 0 / 0 | 0 / 0 | 1 / 2 |
| Mean words | 234 | 190 | 204 |

- The second note does no measurable harm (5 chats better, 5 worse, 10 the same) and no measurable good: Mistral had little of these habits.
- Part of the first note's harm last time was luck: against this run it lost 7 to 4, not 10 to 3.
- In two chats with a clash in the user's calendar, the replies without a note caught it and those with either note did not, in both comparisons.
- The second wording has not been tried on Qwen.
- **Decision (user, 2026-12-25): no note is added.** Tuning has to be generally useful, or help some models without harming the rest; nothing specific to one model. A user can put such wording in a setup's own system prompt (this wording is untested there).

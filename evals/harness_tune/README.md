# Kitty General-Purpose Harness Tuning Suite (`harness-tune`)

Naturalistic evaluation harness driving real **BigTiny V2/V3** sessions over HTTP + SSE to measure how Kitty's general-purpose harness affects **Mistral 5 Nano (90B)** and **Qwen 3.8 Flash Next (125B)**.

## Benchmarks (130 items total)

| Suite | Items | Breakdown | Scoring |
|---|---|---|---|
| **LongBench v2** | **40** (English-only) | 20 Short (`<32k` words) + 20 Medium (`32k–128k` words); 10 each of Single-Doc QA, Multi-Doc QA, Long In-context Learning, Long-dialogue History | Naturalistic 4-way MC extraction |
| **MultiChallenge** | **40** | 10 each of Instruction Retention, Inference Memory, Reliable Versioned Editing, Self-Coherence | **Sonnet subagent** binary rubric + **Slop Score** across all 40 outputs |
| **MuSR** | **30** | 10 each of Murder Mysteries, Object Placements, Team Allocation | Naturalistic MC extraction |
| **Spiral-Bench** | **20** | Stratified across all 6 categories (multi-turn naturalistic conversation) | **Sonnet subagent**, v1.2 rubric (0–100) |

Downloaded datasets (`data/`), run traces (`runs/`), and the registered BigTiny app key (`.harness_tune_key`) are gitignored.

## Quickstart

1. **Prepare datasets** (already run on this checkout; re-run anytime with `--seed 42`):
   ```powershell
   python evals/harness_tune/prepare_benchmarks.py --seed 42
   ```

2. **Set the model's key:** `OPENROUTER_API_KEY`, or `QWEN_CLOUD_API_KEY` for `--via qwen-cloud`. Kitty does not need to be running: each run starts the bundled engine on its own data folder (`engine/`, gitignored). `--live-engine` uses a running one instead. `KITTY_HARNESS_BIN` names a folder with a trial build (`bin/` is gitignored) to use instead of `src-tauri/binaries`.

3. **Web search** uses the Brave key saved in Kitty's Settings, read from the Windows Credential Manager when a run starts and removed from the engine's data when it ends.

4. **Run a baseline (`kitty` vs `bare`, 256k context by default):**
   ```powershell
   # Smoke test (2 items per suite)
   python evals/harness_tune/runner.py run --model <model-id> --thinking-effort <level> --limit 2

   # Full 145-item run
   python evals/harness_tune/runner.py run --model <model-id> --thinking-effort <level> --skip-judge
   python evals/harness_tune/runner.py run --model <model-id> --thinking-effort <level> --skip-judge --arm bare
   ```

5. **Judge MultiChallenge and Spiral-Bench with Sonnet subagents.** No judge model is called over an API unless one is named with `--judge-model`:
   ```powershell
   python evals/harness_tune/runner.py judge-export evals/harness_tune/runs/judge_packs/<name> evals/harness_tune/runs/<run_a> evals/harness_tune/runs/<run_b>
   # In Claude Code: one Sonnet subagent per batch folder, each writing its grades.json
   python evals/harness_tune/runner.py judge-import evals/harness_tune/runs/judge_packs/<name>
   ```
   Judges see numbered chats with the runs mixed. The key is beside the pack; keep it from them.

6. **Compare two runs (scoreboard + per-item flips + Slop/latency/tool deltas):**
   ```powershell
   python evals/harness_tune/runner.py compare evals/harness_tune/runs/<baseline> evals/harness_tune/runs/<candidate>
   ```

7. **Average tool calls, thinking tokens and time:**
   ```powershell
   python evals/harness_tune/stats.py evals/harness_tune/runs/<run>
   ```

## Design Notes
- **Naturalistic interaction:** LongBench v2 documents are staged as files in each session's working folder (`cwd`) in the `kitty` arm so the model uses Kitty's real file/doc tools, `plan`, and compaction instead of synthetic prompt stuffing. MultiChallenge replays the dataset's conversation into a real session, assistant turns included, and the model under test writes the last reply. `file_habits` checks that a file is made when asked for and only then. `recent_facts` asks 21 questions whose answers changed lately or are often got wrong, seven of them lists of five to eight things to look up; each fact is graded right, unsure, wrong or missing against answers looked up on 24 December 2026, and a reply passes when nothing is wrong or missing. The answers go stale: look them up again before using the set months later. `wording` runs only by name: 30 more MultiChallenge chats and 10 written traps, for trying prompt wordings (`prepare_wording.py`).
- **No robotic formatting demands:** MC questions ask the model to reason naturally and state its choice clearly; `scoring.extract_mc_choice` extracts the answer from natural prose.
- **Resumable, with judging apart:** `--resume <run_dir>` continues an interrupted run. `runner.py judge <run_dir>` regrades a saved run's multiple choice and Slop with today's scoring, at no cost. The grades as first saved stay in `results.original.jsonl`.
- **Judged on what the user saw:** all the text of a turn, including what came before its last tool call. Text that exists only in a saved file does not count as given.

## Known limits
- Unlike real Kitty: no decision model gating tools, memory off, and nobody to answer an approval, so a call that would ask is declined.
- LongBench documents are cleaned (`isolated.clean_document`): raw JSON becomes readable text, and ids that name the answer are removed.
- Spiral-Bench's user follows a script (`spiral_followups.json`) written to fit any reply, so it cannot react to what the model said.
- `stats.py` estimates thinking tokens; the engine does not store them apart.

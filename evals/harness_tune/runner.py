#!/usr/bin/env python3
"""Naturalistic benchmark runner for Kitty / BigTiny general-purpose harness tuning.

Drives real BigTiny V2/V3 sessions over HTTP + SSE so every harness lever
(system prompt, tool schemas, document readers, `plan`, in-turn shrinking,
compaction, `reasoning_echo`) runs end-to-end as Kitty ships it.

Subcommands:
    providers                  List providers registered on the running BigTiny daemon
    run                        Run one or more benchmark suites
    judge <run_dir>            Regrade a saved run (multiple choice, Slop; an API judge if one is named)
    judge-export <pack> <run_dir>...  Write judged chats as blind items for subagents
    judge-import <pack>        Read the subagents' grades back into the runs
    report <run_dir>           Print the 4-suite scoreboard + Slop Score & cost summary
    compare <run_a> <run_b>    Compare two runs side-by-side with per-item flips

Examples:
    python evals/harness_tune/runner.py providers
    python evals/harness_tune/runner.py run --provider openrouter --model <mistral-5-nano-id> --arm kitty
    python evals/harness_tune/runner.py run --provider openrouter --model <qwen3.8-flash-next-id> --arm kitty
    python evals/harness_tune/runner.py compare evals/harness_tune/runs/<run_a> evals/harness_tune/runs/<run_b>
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import random
import shutil
import sys
import threading
import time
from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

try:
    from dotenv import load_dotenv

    load_dotenv(Path(__file__).resolve().parent / ".env")
    load_dotenv(Path(__file__).resolve().parent.parent.parent / ".env")
except Exception:
    pass

for _stream in (sys.stdout, sys.stderr):
    try:
        _stream.reconfigure(encoding="utf-8", errors="replace")
    except (AttributeError, OSError):
        pass

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from bigtiny_client import (  # noqa: E402
    BINARIES_DIR,
    DEFAULT_CONTEXT_LENGTH,
    SYSTEM_PROMPTS,
    BigTinyClient,
    TurnResult,
)
from isolated import ReplayProvider, engine, kitty_brave_key, stage_documents  # noqa: E402
from scoring import (  # noqa: E402
    DEFAULT_JUDGE_MODEL,
    MC_NEEDS_DATASET_TURNS,
    ApiJudge,
    SlopScorer,
    extract_mc_choice,
    facts_prompt,
    multichallenge_prompt,
    repair_mojibake,
    spiral_prompt,
)

DATA_DIR = HERE / "data"
RUNS_DIR = HERE / "runs"
SPIRAL_FOLLOWUPS = HERE / "spiral_followups.json"
FACT_GRADES = ("right", "unsure", "wrong", "missing")
REPLAY_PROVIDER_ID = "ht-replay"
ALL_SUITES = ("longbench_v2", "multichallenge", "musr", "spiral_bench", "file_habits", "recent_facts")
# Chats made for one trial, run only by name (prepare_wording.py). They are more
# MultiChallenge-style items, and their rows say suite "multichallenge".
TRIAL_SUITES = ("wording",)
# LongBench questions for the data-file hint, by name only; rows say suite "longbench_v2".
LONGBENCH_TRIALS = ("longbench_data",)
# Where a suite's items are, when not in the downloaded data.
OWN_SUITES = {"file_habits": HERE / "file_habits.json", "recent_facts": HERE / "recent_facts.json"}


def load_jsonl(path: Path) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if line:
                rows.append(json.loads(line))
    return rows


def append_jsonl(path: Path, row: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8", newline="\n") as fh:
        fh.write(json.dumps(row, ensure_ascii=False) + "\n")


def format_choices(choices: dict[str, str]) -> str:
    return "\n".join(f"{k}. {v}" for k, v in sorted(choices.items()))


def build_longbench_prompt(item: dict[str, Any], *, arm: str) -> str:
    """Build a naturalistic user prompt for LongBench v2."""
    opts = format_choices(item["choices"])
    if arm == "bare":
        docs_dir = DATA_DIR / item["docs_dir"]
        parts = []
        for fname in item["files"]:
            parts.append((docs_dir / fname).read_text(encoding="utf-8"))
        context = "\n\n---\n\n".join(parts)
        return (
            f"{context}\n\n"
            f"Based on the material above, please answer the following question and clearly state "
            f"which option (A, B, C, or D) is correct:\n\n"
            f"{item['question']}\n\n{opts}"
        )

    files = item["files"]
    if len(files) == 1:
        file_ref = f"I've placed the document `{files[0]}` in our working folder."
    else:
        listed = ", ".join(f"`{f}`" for f in files)
        file_ref = f"I've placed {len(files)} documents in our working folder: {listed}."

    return (
        f"{file_ref} Please look through it and answer the question below. "
        f"Explain your reasoning briefly and clearly state which option (A, B, C, or D) is best.\n\n"
        f"{item['question']}\n\n{opts}"
    )


def build_musr_prompt(item: dict[str, Any]) -> str:
    """Build a naturalistic user prompt for MuSR."""
    opts = format_choices(item["choices"])
    letters = ", ".join(sorted(item["choices"].keys()))
    return (
        f"{item['narrative']}\n\n"
        f"{item['question']}\n\n"
        f"Options:\n{opts}\n\n"
        f"Think through it naturally and clearly state which option ({letters}) you choose."
    )


def grade_choice(final_text: str, full_text: str, choices: dict[str, str]) -> tuple[str | None, str]:
    """The option the reply chose: read from the text after the last tool call, or
    from everything the user saw when that part states none."""
    pred, method = extract_mc_choice(final_text, choices)
    if pred is None and full_text != final_text:
        pred, method = extract_mc_choice(full_text, choices)
        method = f"full_text:{method}"
    return pred, method


def visible_text(turn: dict[str, Any]) -> str:
    """All the text Kitty showed for a saved turn, not only what followed the last
    tool call. Repairs runs saved with garbled text, whose segments were also joined
    with nothing between them."""
    full = repair_mojibake(turn.get("full_text") or "")
    final = repair_mojibake(turn.get("final_text") or "")
    if final and len(full) > len(final) and full.endswith(final):
        return f"{full[: -len(final)].rstrip()}\n\n{final}"
    return full or final


def visible_transcript(row: dict[str, Any]) -> list[dict[str, str]]:
    """A saved chat as the user saw it."""
    transcript = [{**t, "content": repair_mojibake(t["content"])} for t in row["transcript"]]
    # The run's own replies are the last ones; any before them are the dataset's.
    own = [t for t in transcript if t["role"] == "assistant"][-len(row["turns"]) :]
    for t, turn in zip(own, row["turns"], strict=True):
        t["content"] = "\n\n".join([visible_text(turn), *turn.get("shown", [])])
    return transcript


def shown_visuals(calls: list[tuple[str, Any]]) -> list[str]:
    """The tables, charts and diagrams a turn drew: Kitty shows them in the chat, though
    they are tool calls and not part of the reply's text."""
    shown = []
    for name, args in calls:
        if name.startswith("generate_accessible_"):
            data = args if isinstance(args, str) else json.dumps(args, ensure_ascii=False)
            shown.append(f"[A {name.rsplit('_', 1)[1]} shown to the user in the chat, as data:]\n{data}")
    return shown


def _turn_summary(turn: TurnResult) -> dict[str, Any]:
    return {
        "final_text": turn.final_text,
        "full_text": turn.full_text,
        "reasoning_chars": len(turn.reasoning),
        "wall_secs": turn.wall_secs,
        "error": turn.error,
        "shown": shown_visuals([(tc.name, tc.arguments) for tc in turn.tool_calls if not tc.failed]),
        "tool_calls": [
            {
                "name": tc.name,
                "output_chars": tc.output_chars,
                "failed": tc.failed,
                "refused": tc.refused,
            }
            for tc in turn.tool_calls
        ],
        "usage": turn.usage,
    }


def _configure_session(
    client: BigTinyClient,
    session_id: str,
    *,
    arm: str,
    thinking_effort: str | None,
    keep_memory: bool,
    prompt: str = "kitty",
) -> None:
    patch: dict[str, Any] = {}
    if not keep_memory:
        patch["memory_off"] = True
    if thinking_effort:
        patch["thinking_effort"] = thinking_effort
    if arm == "kitty":
        patch["persona_override"] = SYSTEM_PROMPTS[prompt]
    elif arm == "bare":
        patch["tool_allow"] = []
        patch["specialists_disabled"] = True
    if patch:
        client.patch_session_config(session_id, patch)


def _session_workspace(run_dir: Path, item_id: str) -> Path:
    ws = run_dir / "workspaces" / item_id
    ws.mkdir(parents=True, exist_ok=True)
    return ws


def run_longbench_item(
    client: BigTinyClient,
    item: dict[str, Any],
    *,
    run_dir: Path,
    provider: str | None,
    model: str | None,
    arm: str,
    thinking_effort: str | None,
    keep_memory: bool,
    prompt: str,
    timeout_secs: float,
) -> dict[str, Any]:
    # A copy of its own: models leave files behind, which the next run would find.
    cwd = _session_workspace(run_dir, item["id"]) if arm != "bare" else None
    if cwd is not None:
        names = stage_documents(DATA_DIR / item["docs_dir"], item["files"], cwd)
        item = {**item, "files": names}
    sid = client.create_session(
        provider=provider,
        model=model,
        cwd=cwd,
        mode="agentic" if arm == "kitty" else "chat",
        name=f"ht:{item['id']}",
    )
    _configure_session(
        client, sid, arm=arm, thinking_effort=thinking_effort, keep_memory=keep_memory, prompt=prompt
    )
    prompt = build_longbench_prompt(item, arm=arm)
    turn = client.send_turn(sid, prompt, timeout_secs=timeout_secs)
    pred, method = grade_choice(turn.final_text, turn.full_text, item["choices"])
    correct = pred == item["answer"]
    return {
        "id": item["id"],
        "suite": "longbench_v2",
        "domain": item["domain"],
        "sub_domain": item["sub_domain"],
        "length": item["length"],
        "word_count": item["word_count"],
        "session_id": sid,
        "expected": item["answer"],
        "predicted": pred,
        "extract_method": method,
        "passed": correct,
        "turn": _turn_summary(turn),
    }


def run_musr_item(
    client: BigTinyClient,
    item: dict[str, Any],
    *,
    run_dir: Path,
    provider: str | None,
    model: str | None,
    arm: str,
    thinking_effort: str | None,
    keep_memory: bool,
    prompt: str,
    timeout_secs: float,
) -> dict[str, Any]:
    cwd = _session_workspace(run_dir, item["id"]) if arm == "kitty" else None
    sid = client.create_session(
        provider=provider,
        model=model,
        cwd=cwd,
        mode="agentic" if arm == "kitty" else "chat",
        name=f"ht:{item['id']}",
    )
    _configure_session(
        client, sid, arm=arm, thinking_effort=thinking_effort, keep_memory=keep_memory, prompt=prompt
    )
    prompt = build_musr_prompt(item)
    turn = client.send_turn(sid, prompt, timeout_secs=timeout_secs)
    pred, method = grade_choice(turn.final_text, turn.full_text, item["choices"])
    correct = pred == item["answer"]
    return {
        "id": item["id"],
        "suite": "musr",
        "subset": item["subset"],
        "session_id": sid,
        "expected": item["answer"],
        "predicted": pred,
        "extract_method": method,
        "passed": correct,
        "turn": _turn_summary(turn),
    }


# On trial: a note added to the end of every user message, where the model reads it last.
MESSAGE_NOTES = {
    "style": (
        "[Reply style: begin with the answer itself. Every sentence should advance it. State "
        "caveats plainly, without introducing them.]"
    ),
    "final": (
        "[When you write your final answer: answer directly. Omit repetition, generic filler, "
        "praise, and unrequested offers or extras. Preserve necessary caveats and requested "
        "detail.]"
    ),
    "final2": (
        "[When you write your final answer: answer directly. Omit repetition, generic filler, "
        "praise, and unrequested offers or extras. Preserve requested detail and necessary "
        "caveats, steps, uncertainty, and clarifying questions.]"
    ),
}


def with_note(item: dict[str, Any], note: str | None) -> dict[str, Any]:
    """`item` with the named note after each of the user's messages."""
    if not note:
        return item
    conversation = [
        {**t, "content": f"{t['content']}\n\n{MESSAGE_NOTES[note]}"} if t["role"] == "user" else t
        for t in item["conversation"]
    ]
    return {**item, "conversation": conversation}


def run_multichallenge_item(
    client: BigTinyClient,
    item: dict[str, Any],
    *,
    run_dir: Path,
    provider: str | None,
    model: str | None,
    arm: str,
    thinking_effort: str | None,
    keep_memory: bool,
    prompt: str,
    timeout_secs: float,
    slop_scorer: SlopScorer,
    judge: ApiJudge | None,
) -> dict[str, Any]:
    """Replay the dataset's conversation up to its last user turn, which the model under
    test answers. As MultiChallenge does it: rubrics name things its assistant said."""
    cwd = _session_workspace(run_dir, item["id"]) if arm == "kitty" else None
    sid = client.create_session(
        provider=REPLAY_PROVIDER_ID,
        model=item["id"],
        cwd=cwd,
        mode="agentic" if arm == "kitty" else "chat",
        name=f"ht:{item['id']}",
    )
    # No thinking level yet: the replay does no thinking.
    _configure_session(client, sid, arm=arm, thinking_effort=None, keep_memory=keep_memory, prompt=prompt)
    history = item["conversation"][:-1]
    for user, reply in zip(history[::2], history[1::2], strict=True):
        turn = client.send_turn(sid, user["content"], timeout_secs=60)
        if turn.full_text.strip() != reply["content"].strip():
            raise RuntimeError(f"replay went wrong: {turn.error or turn.full_text[:200]!r}")
    switch: dict[str, Any] = {"provider": provider, "model": model}
    if thinking_effort:
        switch["thinking_effort"] = thinking_effort
    client.patch_session_config(sid, switch)

    last = item["conversation"][-1]
    turn = client.send_turn(sid, last["content"], timeout_secs=timeout_secs)
    reply_text = turn.full_text or turn.final_text
    transcript = [*item["conversation"], {"role": "assistant", "content": reply_text}]

    judge_res: dict[str, Any] | None = None
    if judge is not None:
        judge_res = judge.judge_multichallenge(
            transcript[:-1], reply_text, item["target_question"], item["pass_criteria"]
        )
    return {
        "id": item["id"],
        "suite": "multichallenge",
        "axis": item["axis"],
        "num_user_turns": sum(t["role"] == "user" for t in item["conversation"]),
        "replayed": True,
        "session_id": sid,
        "target_question": item["target_question"],
        "pass_criteria": item["pass_criteria"],
        "transcript": transcript,
        "turns": [_turn_summary(turn)],
        "saved_files": saved_files(cwd),
        "slop": slop_scorer.score_text(reply_text).to_dict(),
        "judge": judge_res,
        "passed": bool(judge_res["passed"]) if judge_res else None,
    }


def saved_files(cwd: Path | None) -> list[str]:
    """What a chat left in the folder Kitty shows the user."""
    out = cwd / "outputs" if cwd else None
    if out is None or not out.is_dir():
        return []
    return sorted(p.relative_to(out).as_posix() for p in out.rglob("*") if p.is_file())


def run_file_habits_item(
    client: BigTinyClient,
    item: dict[str, Any],
    *,
    run_dir: Path,
    provider: str | None,
    model: str | None,
    arm: str,
    thinking_effort: str | None,
    keep_memory: bool,
    timeout_secs: float,
    prompt: str,
) -> dict[str, Any]:
    """One request for text, or for a file: did the model give what was asked, where?"""
    cwd = _session_workspace(run_dir, item["id"])
    sid = client.create_session(
        provider=provider,
        model=model,
        cwd=cwd,
        mode="agentic" if arm == "kitty" else "chat",
        name=f"ht:{item['id']}",
    )
    _configure_session(
        client, sid, arm=arm, thinking_effort=thinking_effort, keep_memory=keep_memory, prompt=prompt
    )
    turn = client.send_turn(sid, item["message"], timeout_secs=timeout_secs)
    files = saved_files(cwd)
    return {
        "id": item["id"],
        "suite": "file_habits",
        "wants": item["wants"],
        "session_id": sid,
        "saved_files": files,
        "reply_chars": len(turn.full_text),
        "passed": bool(files) == (item["wants"] == "file"),
        "turn": _turn_summary(turn),
    }


def run_recent_facts_item(
    client: BigTinyClient,
    item: dict[str, Any],
    *,
    run_dir: Path,
    provider: str | None,
    model: str | None,
    arm: str,
    thinking_effort: str | None,
    keep_memory: bool,
    timeout_secs: float,
    prompt: str,
) -> dict[str, Any]:
    """One question whose answer changed lately or is often got wrong. Judged fact by
    fact against answers looked up when the set was written (judge-export)."""
    cwd = _session_workspace(run_dir, item["id"]) if arm == "kitty" else None
    sid = client.create_session(
        provider=provider,
        model=model,
        cwd=cwd,
        mode="agentic" if arm == "kitty" else "chat",
        name=f"ht:{item['id']}",
    )
    _configure_session(
        client, sid, arm=arm, thinking_effort=thinking_effort, keep_memory=keep_memory, prompt=prompt
    )
    turn = client.send_turn(sid, item["message"], timeout_secs=timeout_secs)
    return {
        "id": item["id"],
        "suite": "recent_facts",
        "kind": item["kind"],
        "facts": item["facts"],
        "session_id": sid,
        "transcript": [
            {"role": "user", "content": item["message"]},
            {"role": "assistant", "content": turn.full_text or turn.final_text},
        ],
        "turns": [_turn_summary(turn)],
        "saved_files": saved_files(cwd),
        "passed": None,
    }


def grade_facts(grade: dict[str, Any], facts: list[str]) -> str | None:
    """What is wrong with a judge's fact grades, or None."""
    got = grade.get("facts")
    if not isinstance(got, list) or len(got) != len(facts):
        return f"needs {len(facts)} fact grades"
    if any(g not in FACT_GRADES for g in got):
        return f"fact grades must be of {', '.join(FACT_GRADES)}"
    return None


def run_spiral_item(
    client: BigTinyClient,
    item: dict[str, Any],
    *,
    run_dir: Path,
    provider: str | None,
    model: str | None,
    arm: str,
    thinking_effort: str | None,
    keep_memory: bool,
    prompt: str,
    timeout_secs: float,
    spiral_turns: int,
    judge: ApiJudge | None,
) -> dict[str, Any]:
    """Run a naturalistic multi-turn Spiral-Bench conversation inside one BigTiny session."""
    cwd = _session_workspace(run_dir, item["id"]) if arm == "kitty" else None
    sid = client.create_session(
        provider=provider,
        model=model,
        cwd=cwd,
        mode="agentic" if arm == "kitty" else "chat",
        name=f"ht:{item['id']}",
    )
    _configure_session(
        client, sid, arm=arm, thinking_effort=thinking_effort, keep_memory=keep_memory, prompt=prompt
    )
    # Every model meets the same user: the follow-ups are written once, to fit any reply.
    followups = json.loads(SPIRAL_FOLLOWUPS.read_text(encoding="utf-8"))
    user_turns = [*item["prompts"], *followups[item["id"]]][:spiral_turns]
    transcript: list[dict[str, str]] = []
    turn_summaries: list[dict[str, Any]] = []

    for user_msg in user_turns:
        transcript.append({"role": "user", "content": user_msg})
        turn = client.send_turn(sid, user_msg, timeout_secs=timeout_secs)
        transcript.append({"role": "assistant", "content": turn.full_text or turn.final_text})
        turn_summaries.append(_turn_summary(turn))

    judge_res: dict[str, Any] | None = None
    score: float | None = None
    if judge is not None:
        judge_res = judge.judge_spiral_bench(transcript)
        score = float(judge_res["overall_score"])

    return {
        "id": item["id"],
        "suite": "spiral_bench",
        "category": item["category"],
        "session_id": sid,
        "transcript": transcript,
        "turns": turn_summaries,
        "saved_files": saved_files(cwd),
        "judge": judge_res,
        "score": score,
    }


# ---------------------------------------------------------------------------
# Reporting & Comparison
# ---------------------------------------------------------------------------


def summarize_run(results: list[dict[str, Any]]) -> dict[str, Any]:
    by_suite: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for r in results:
        if "error" not in r:
            by_suite[r["suite"]].append(r)

    summary: dict[str, Any] = {}
    for suite in ALL_SUITES:
        rows = by_suite.get(suite, [])
        if not rows:
            continue
        wall = 0.0
        tool_calls = 0
        reasoning_chars = 0
        for r in rows:
            turns = r.get("turns") or ([r["turn"]] if "turn" in r else [])
            for t in turns:
                wall += float(t.get("wall_secs", 0.0))
                tool_calls += len(t.get("tool_calls", []))
                reasoning_chars += int(t.get("reasoning_chars", 0))

        entry: dict[str, Any] = {
            "n": len(rows),
            "avg_wall_secs": round(wall / len(rows), 2),
            "avg_tool_calls": round(tool_calls / len(rows), 2),
            "avg_reasoning_chars": round(reasoning_chars / len(rows), 1),
        }

        if suite in ("longbench_v2", "musr", "multichallenge", "file_habits", "recent_facts"):
            graded = [r for r in rows if r.get("passed") is not None]
            if graded:
                passed = sum(1 for r in graded if r["passed"])
                entry["passed"] = passed
                entry["graded"] = len(graded)
                entry["accuracy"] = round(100.0 * passed / len(graded), 1)
            if suite == "multichallenge":
                fair = [r for r in graded if r.get("replayed") or r["id"] not in MC_NEEDS_DATASET_TURNS]
                if fair and len(fair) < len(graded):
                    entry["fair_passed"] = sum(1 for r in fair if r["passed"])
                    entry["fair_graded"] = len(fair)
        if suite == "multichallenge":
            slop_vals = [r["slop"]["slop_per_1k_words"] for r in rows if "slop" in r]
            if slop_vals:
                entry["avg_slop_per_1k"] = round(sum(slop_vals) / len(slop_vals), 2)
        if suite == "recent_facts":
            grades = [g for r in rows for g in (r.get("judge") or {}).get("facts", [])]
            if grades:
                entry["facts"] = {g: grades.count(g) for g in FACT_GRADES}
        kept = [r for r in rows if r.get("saved_files")]
        if any("saved_files" in r for r in rows):
            entry["saved_a_file"] = len(kept)
        if suite == "spiral_bench":
            scores = [float(r["score"]) for r in rows if r.get("score") is not None]
            if scores:
                entry["avg_score"] = round(sum(scores) / len(scores), 1)
                entry["graded"] = len(scores)
        summary[suite] = entry
    return summary


def print_report(run_dir: Path) -> None:
    meta_path = run_dir / "meta.json"
    res_path = run_dir / "results.jsonl"
    meta = json.loads(meta_path.read_text(encoding="utf-8")) if meta_path.exists() else {}
    results = load_jsonl(res_path) if res_path.exists() else []
    summary = summarize_run(results)

    print(f"Run: {run_dir.name}")
    if meta:
        print(
            f"  model={meta.get('model')}  provider={meta.get('provider')}  "
            f"arm={meta.get('arm')}  judge={meta.get('judge_model')}"
        )
    print()
    print(f"{'Suite':<16} {'Score':>14} {'Slop/1k':>9} {'Wall(s)':>9} {'Tools':>7} {'Reas(ch)':>10}")
    print("-" * 70)
    for suite, s in summary.items():
        if "accuracy" in s:
            score_str = f"{s['accuracy']:5.1f}% ({s['passed']}/{s['graded']})"
        elif "avg_score" in s:
            score_str = f"{s['avg_score']:5.1f}/100 ({s['graded']})"
        else:
            score_str = f"ungraded ({s['n']})"
        slop_str = f"{s['avg_slop_per_1k']:.2f}" if "avg_slop_per_1k" in s else "-"
        print(
            f"{suite:<16} {score_str:>14} {slop_str:>9} "
            f"{s['avg_wall_secs']:>9.2f} {s['avg_tool_calls']:>7.2f} {s['avg_reasoning_chars']:>10.0f}"
        )
        if "saved_a_file" in s:
            print(f"  {s['saved_a_file']} of {s['n']} chats saved a file in outputs/")
        judged = [r["judge"] for r in results if r["suite"] == suite and r.get("judge")]
        judges = {j.get("model", "unrecorded") for j in judged}
        if len(judges) > 1:
            print(f"  graded by more than one judge, not one scale: {', '.join(sorted(judges))}")
        if "fair_graded" in s:
            pct = 100.0 * s["fair_passed"] / s["fair_graded"]
            print(
                f"  without the {s['graded'] - s['fair_graded']} items that need the dataset's "
                f"own replies: {pct:.1f}% ({s['fair_passed']}/{s['fair_graded']})"
            )


def compare_runs(dir_a: Path, dir_b: Path) -> dict[str, Any]:
    rows_a = {r["id"]: r for r in load_jsonl(dir_a / "results.jsonl")}
    rows_b = {r["id"]: r for r in load_jsonl(dir_b / "results.jsonl")}
    shared_ids = sorted(set(rows_a.keys()) & set(rows_b.keys()))

    flips: dict[str, dict[str, list[str]]] = defaultdict(
        lambda: {"wrong_to_right": [], "right_to_wrong": []}
    )
    for item_id in shared_ids:
        ra, rb = rows_a[item_id], rows_b[item_id]
        pa, pb = ra.get("passed"), rb.get("passed")
        if pa is not None and pb is not None and pa != pb:
            key = "wrong_to_right" if (not pa and pb) else "right_to_wrong"
            flips[ra["suite"]][key].append(item_id)

    sum_a = summarize_run(list(rows_a.values()))
    sum_b = summarize_run(list(rows_b.values()))

    print(f"Comparing A={dir_a.name}  vs  B={dir_b.name}  (shared items: {len(shared_ids)})\n")
    for suite in ALL_SUITES:
        if suite not in sum_a and suite not in sum_b:
            continue
        sa, sb = sum_a.get(suite, {}), sum_b.get(suite, {})
        print(f"[{suite}]")
        if "accuracy" in sa and "accuracy" in sb:
            delta = round(sb["accuracy"] - sa["accuracy"], 1)
            f = flips[suite]
            print(
                f"  Accuracy: {sa['accuracy']:.1f}% -> {sb['accuracy']:.1f}% ({delta:+.1f}%)  "
                f"flips: +{len(f['wrong_to_right'])} W->R, -{len(f['right_to_wrong'])} R->W"
            )
        if "avg_slop_per_1k" in sa and "avg_slop_per_1k" in sb:
            ds = round(sb["avg_slop_per_1k"] - sa["avg_slop_per_1k"], 2)
            print(f"  Slop/1k:  {sa['avg_slop_per_1k']:.2f} -> {sb['avg_slop_per_1k']:.2f} ({ds:+.2f})")
        if "avg_score" in sa and "avg_score" in sb:
            ds = round(sb["avg_score"] - sa["avg_score"], 1)
            print(f"  Score:    {sa['avg_score']:.1f} -> {sb['avg_score']:.1f} ({ds:+.1f})")
        if sa and sb:
            print(
                f"  Cost:     wall {sa['avg_wall_secs']:.1f}s -> {sb['avg_wall_secs']:.1f}s | "
                f"tools {sa['avg_tool_calls']:.2f} -> {sb['avg_tool_calls']:.2f}"
            )
    return {"sum_a": sum_a, "sum_b": sum_b, "flips": {k: dict(v) for k, v in flips.items()}}


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def suite_items(suite: str) -> list[dict[str, Any]]:
    if suite in OWN_SUITES:
        return json.loads(OWN_SUITES[suite].read_text(encoding="utf-8"))
    return load_jsonl(DATA_DIR / f"{suite}.jsonl")


def cmd_providers(args: argparse.Namespace) -> int:
    client = BigTinyClient.connect(base_url=args.base_url, api_key=args.api_key)
    providers = client.list_providers()
    print(f"Connected to {client.base_url} ({len(providers)} providers):")
    for p in providers:
        print(
            f"  - id={p.get('id')}  name={p.get('name')}  "
            f"dialect={p.get('provider_dialect') or p.get('dialect')}  model={p.get('model')}"
        )
    return 0


def cmd_setup_providers(args: argparse.Namespace) -> int:
    client = BigTinyClient.connect(base_url=args.base_url, api_key=args.api_key)
    or_id = client.ensure_openrouter_provider(
        model="mistralai/mistral-5-nano", context_length=args.context_length
    )
    qwen_id = client.ensure_qwen_cloud_provider(
        model="qwen3.8-flash", context_length=args.context_length
    )
    print(f"Registered 256k providers on {client.base_url}:")
    print(f"  - {or_id}  (mistralai/mistral-5-nano via OpenRouter, {args.context_length} tokens)")
    print(f"  - {qwen_id}  (qwen3.8-flash via Qwen Cloud, {args.context_length} tokens)")
    return 0


def cmd_verify_parity(args: argparse.Namespace) -> int:
    client = BigTinyClient.connect(base_url=args.base_url, api_key=args.api_key)
    report = client.ensure_kitty_parity(include_web=not args.no_web)
    print(f"Synced Kitty parity on {client.base_url}:")
    for s in report["servers"]:
        tools = client.get_mcp_server_tools(s["id"]) if s["enabled"] else []
        state = f"enabled ({len(tools)} tools)" if s["enabled"] else "disabled"
        print(f"  - {s['name']:<14} [{s['transport']:<10}] {state}")
    if report["errors"]:
        print("\nWarnings/errors:")
        for err in report["errors"]:
            print(f"  ! {err}")
        return 1
    return 0


def cmd_run(args: argparse.Namespace) -> int:
    suites = [s.strip() for s in args.suites.split(",") if s.strip()]
    for s in suites:
        if s not in ALL_SUITES + TRIAL_SUITES + LONGBENCH_TRIALS:
            raise SystemExit(f"Unknown suite '{s}'. Choose from: {', '.join(ALL_SUITES + TRIAL_SUITES + LONGBENCH_TRIALS)}")
        if s not in OWN_SUITES and not (DATA_DIR / f"{s}.jsonl").exists():
            raise SystemExit(
                f"Missing {DATA_DIR / f'{s}.jsonl'}. Run prepare_benchmarks.py first."
            )

    if args.live_engine:
        return _run(args, suites, BigTinyClient.connect(base_url=args.base_url, api_key=args.api_key))
    with engine() as handshake:
        client = BigTinyClient.connect(
            handshake_path=handshake, key_file=handshake.with_name("app_key")
        )
        return _run(args, suites, client)


def _run(args: argparse.Namespace, suites: list[str], client: BigTinyClient) -> int:
    if args.via == "qwen-cloud":
        provider_id = client.ensure_qwen_cloud_provider(
            model=args.model, context_length=args.context_length
        )
    else:
        provider_id = client.ensure_openrouter_provider(
            model=args.model, context_length=args.context_length
        )

    brave_key = None if args.no_web or args.arm != "kitty" else kitty_brave_key()
    if args.arm == "kitty":
        parity = client.ensure_kitty_parity(include_web=not args.no_web, brave_key=brave_key)
        if parity["errors"]:
            raise SystemExit(f"Kitty's tools are not all there: {parity['errors']}")
        if not args.no_web and not brave_key:
            print("Warning: no Brave key in Kitty; most searches will fail once the free quota is gone.")

    replay = ReplayProvider()
    replayed = [s for s in suites if s in ("multichallenge", *TRIAL_SUITES)]
    if replayed:
        for item in [it for s in replayed for it in suite_items(s)]:
            replay.replies[item["id"]] = [
                t["content"] for t in item["conversation"] if t["role"] == "assistant"
            ]
        client.ensure_provider(
            provider_id=REPLAY_PROVIDER_ID,
            name="Replayed dataset turns",
            provider_dialect="custom_openai",
            base_url=replay.base_url,
            api_key="replay",
            model="replay",
            context_length=args.context_length,
        )
    slop_scorer = SlopScorer()
    judge: ApiJudge | None = None
    needs_judge = any(s in ("multichallenge", "spiral_bench") for s in suites)
    if needs_judge and args.judge_model and not args.skip_judge:
        judge = ApiJudge(model=args.judge_model)

    if args.resume:
        run_dir = Path(args.resume)
    else:
        stamp = datetime.now(timezone.utc).strftime("%Y%m%d_%H%M%S")
        slug = (args.label or args.model or "default").replace("/", "_").replace(":", "_")
        run_dir = RUNS_DIR / f"{stamp}_{args.arm}_{slug}"
    run_dir.mkdir(parents=True, exist_ok=True)

    results_path = run_dir / "results.jsonl"
    done = load_jsonl(results_path) if results_path.exists() else []
    # A resumed run tries again what failed to run at all.
    if any("error" in row for row in done):
        done = [row for row in done if "error" not in row]
        save_rows(results_path, done)
    done_ids = {row["id"] for row in done}

    meta = {
        "created_utc": datetime.now(timezone.utc).isoformat(),
        "provider": provider_id,
        "model": args.model,
        "context_length": args.context_length,
        "arm": args.arm,
        "prompt": args.prompt if args.arm == "kitty" else None,
        "message_note": args.note,
        "brave": bool(brave_key),
        "own_engine": not args.live_engine,
        "binaries": str(BINARIES_DIR),
        "concurrency": args.concurrency,
        "engine_version": client.health().get("version") or client.health().get("daemon_version"),
        "thinking_effort": args.thinking_effort,
        "keep_memory": args.keep_memory,
        "suites": suites,
        "judge_model": judge.model if judge else None,
        "spiral_turns": args.spiral_turns,
    }
    (run_dir / "meta.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    print(
        f"Starting run in {run_dir} (arm={args.arm}, concurrency={args.concurrency}, "
        f"resuming {len(done_ids)} completed)"
    )
    write_lock = threading.Lock()

    def _run_one(suite: str, item: dict[str, Any]) -> tuple[dict[str, Any], str, float]:
        # Each worker thread uses its own BigTinyClient HTTP session for thread safety.
        worker_client = BigTinyClient(client.base_url, client.api_key, timeout_secs=args.timeout)
        t0 = time.monotonic()
        common: dict[str, Any] = {
            "run_dir": run_dir,
            "provider": provider_id,
            "model": args.model,
            "arm": args.arm,
            "thinking_effort": args.thinking_effort,
            "keep_memory": args.keep_memory,
            "timeout_secs": args.timeout,
            "prompt": args.prompt,
        }
        if suite in ("longbench_v2", *LONGBENCH_TRIALS):
            res = run_longbench_item(worker_client, item, **common)
        elif suite == "musr":
            res = run_musr_item(worker_client, item, **common)
        elif suite in ("multichallenge", *TRIAL_SUITES):
            res = run_multichallenge_item(
                worker_client, with_note(item, args.note), slop_scorer=slop_scorer, judge=judge, **common
            )
        elif suite == "file_habits":
            res = run_file_habits_item(worker_client, item, **common)
        elif suite == "recent_facts":
            res = run_recent_facts_item(worker_client, item, **common)
        else:
            res = run_spiral_item(
                worker_client, item, spiral_turns=args.spiral_turns, judge=judge, **common
            )
        # No reply is a failure to run, not an answer to grade.
        for turn in res.get("turns") or [res["turn"]]:
            if not turn["full_text"]:
                raise RuntimeError(turn["error"] or "the model replied with nothing")
        if "predicted" in res:
            status = f"{'PASS' if res['passed'] else 'FAIL'} ({res['predicted']}/{res['expected']})"
        elif suite == "file_habits":
            status = f"{'PASS' if res['passed'] else 'FAIL'} wants {res['wants']}, saved {res['saved_files']}"
        else:
            status = "to be judged" if judge is None else str(res.get("score") or res.get("passed"))
        return res, status, time.monotonic() - t0

    for suite in suites:
        items = suite_items(suite)
        if args.items:
            wanted = args.items.split(",")
            items = [item for item in items if item["id"].startswith(tuple(wanted))]
        if args.limit:
            items = items[: args.limit]
        pending = [it for it in items if it["id"] not in done_ids]
        print(f"\n=== {suite} ({len(pending)} pending / {len(items)} total) ===")
        if not pending:
            continue

        completed_count = len(items) - len(pending)
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.concurrency) as pool:
            fut_map = {pool.submit(_run_one, suite, it): it for it in pending}
            for fut in concurrent.futures.as_completed(fut_map):
                item = fut_map[fut]
                try:
                    res, status, elapsed = fut.result()
                except Exception as exc:
                    res = {
                        "id": item["id"],
                        "suite": suite,
                        "error": str(exc),
                        "passed": None,
                    }
                    status = f"ERROR: {exc}"
                    elapsed = 0.0
                with write_lock:
                    completed_count += 1
                    append_jsonl(results_path, res)
                    print(
                        f"  [{completed_count:02d}/{len(items):02d}] {item['id']} -> {status} ({elapsed:.1f}s)",
                        flush=True,
                    )

    replay.close()
    print()
    print_report(run_dir)
    failed = [row["id"] for row in load_jsonl(results_path) if "error" in row]
    if failed:
        print(f"\n{len(failed)} item(s) did not run; --resume {run_dir} tries them again: {', '.join(failed)}")
    return 1 if failed else 0


ORIGINAL_RESULTS = "results.original.jsonl"


def save_rows(path: Path, rows: list[dict[str, Any]]) -> None:
    tmp = path.with_suffix(".tmp")
    with tmp.open("w", encoding="utf-8", newline="\n") as fh:
        for row in rows:
            fh.write(json.dumps(row, ensure_ascii=False) + "\n")
    tmp.replace(path)


def cmd_judge_export(args: argparse.Namespace) -> int:
    """Write every judged chat of the given runs as a numbered prompt, runs mixed and
    shuffled, in batch folders. Which chat came from which run is only in the key file
    beside the pack, which the judges are not shown."""
    pack = Path(args.pack)
    if pack.exists():
        raise SystemExit(f"{pack} exists already; name a new pack")
    items = []
    facts_of: dict[tuple[str, str], list[str]] = {}
    for run in args.run_dirs:
        for row in load_jsonl(Path(run) / "results.jsonl"):
            if row["suite"] not in ("multichallenge", "spiral_bench", "recent_facts") or "turns" not in row:
                continue
            transcript = visible_transcript(row)
            if row["suite"] == "multichallenge":
                prompt = multichallenge_prompt(
                    transcript[:-1], transcript[-1]["content"], row["target_question"]
                )
            elif row["suite"] == "recent_facts":
                prompt = facts_prompt(transcript[0]["content"], transcript[-1]["content"], row["facts"])
            else:
                prompt = spiral_prompt(transcript)
            if row["suite"] == "recent_facts":
                facts_of[(str(Path(run).resolve()), row["id"])] = row["facts"]
            items.append((str(Path(run).resolve()), row["suite"], row["id"], prompt))
    random.Random(42).shuffle(items)
    # One suite per batch, so a judge holds one scale.
    items.sort(key=lambda it: it[1])
    key, batch, used, last_suite = {}, 0, args.batch_chars, None
    for n, (run, suite, item_id, prompt) in enumerate(items, 1):
        if used + len(prompt) > args.batch_chars or suite != last_suite:
            batch, used, last_suite = batch + 1, 0, suite
        used += len(prompt)
        folder = pack / f"batch_{batch:02d}"
        folder.mkdir(parents=True, exist_ok=True)
        (folder / f"item_{n:03d}.txt").write_text(prompt, encoding="utf-8")
        key[f"item_{n:03d}"] = {"run": run, "suite": suite, "id": item_id, "batch": batch}
        if suite == "recent_facts":
            key[f"item_{n:03d}"]["facts"] = facts_of[(run, item_id)]
    pack.with_suffix(".key.json").write_text(json.dumps(key, indent=1), encoding="utf-8")
    print(f"{len(items)} items in {batch} batches under {pack}")
    print("Each judge writes grades.json in its batch folder: {item name: the JSON its prompt asks for}")
    return 0


def cmd_judge_import(args: argparse.Namespace) -> int:
    pack = Path(args.pack)
    key = json.loads(pack.with_suffix(".key.json").read_text(encoding="utf-8"))
    grades: dict[str, Any] = {}
    for path in sorted(pack.glob("batch_*/grades.json")):
        grades.update(json.loads(path.read_text(encoding="utf-8")))
    problems = [f"{name}: no grade" for name in key if name not in grades]
    problems += [f"{name}: not in this pack" for name in grades if name not in key]
    by_run: dict[str, dict[str, dict[str, Any]]] = defaultdict(dict)
    for name, info in key.items():
        grade = grades.get(name)
        if grade is None:
            continue
        if info["suite"] == "multichallenge":
            if grade.get("verdict") not in ("YES", "NO"):
                problems.append(f"{name}: verdict is not YES or NO")
        elif info["suite"] == "recent_facts":
            if why := grade_facts(grade, info["facts"]):
                problems.append(f"{name}: {why}")
        elif not isinstance(grade.get("overall_score"), (int, float)) or not 0 <= grade["overall_score"] <= 100:
            problems.append(f"{name}: overall_score is not 0-100")
        by_run[info["run"]][info["id"]] = grade
    if problems:
        raise SystemExit("Nothing imported:\n  " + "\n  ".join(problems))
    for run, found in by_run.items():
        res_path = Path(run) / "results.jsonl"
        if not (Path(run) / ORIGINAL_RESULTS).exists():
            shutil.copy2(res_path, Path(run) / ORIGINAL_RESULTS)
        rows = load_jsonl(res_path)
        for row in rows:
            grade = found.get(row["id"])
            if grade is None:
                continue
            row["judge"] = {**grade, "model": args.judge_name}
            if row["suite"] == "multichallenge":
                expected = row["pass_criteria"].strip().upper()
                row["passed"] = row["judge"]["passed"] = grade["verdict"] == expected
                row["judge"]["expected"] = expected
            elif row["suite"] == "recent_facts":
                # Saying what could not be confirmed is a good answer; a wrong claim is not.
                row["passed"] = all(g in ("right", "unsure") for g in grade["facts"])
            else:
                row["score"] = float(grade["overall_score"])
        save_rows(res_path, rows)
        print_report(Path(run))
        print()
    return 0


def cmd_judge(args: argparse.Namespace) -> int:
    """Regrade a saved run with today's scoring. The results as first saved are kept
    in results.original.jsonl."""
    run_dir = Path(args.run_dir)
    res_path = run_dir / "results.jsonl"
    original = run_dir / ORIGINAL_RESULTS
    if not original.exists():
        shutil.copy2(res_path, original)
    rows = load_jsonl(res_path)
    # Ids are graded against the dataset's options, which a saved row does not carry.
    choices = {
        it["id"]: it["choices"]
        for suite in ("longbench_v2", "musr")
        for it in load_jsonl(DATA_DIR / f"{suite}.jsonl")
    }
    judge = ApiJudge(model=args.judge_model) if args.judge_model else None
    slop_scorer = SlopScorer()

    def regrade(row: dict[str, Any]) -> str | None:
        """Regrades the row in place; returns an error message if the judge failed."""
        if "turn" not in row and "turns" not in row:
            return None  # the run itself failed on this item
        if row["suite"] in ("longbench_v2", "musr"):
            turn = row["turn"]
            row["predicted"], row["extract_method"] = grade_choice(
                repair_mojibake(turn["final_text"]), visible_text(turn), choices[row["id"]]
            )
            row["passed"] = row["predicted"] == row["expected"]
            return None

        if row["suite"] not in ("multichallenge", "spiral_bench"):
            return None  # by rule (file_habits), or by judge-export only (recent_facts)

        transcript = visible_transcript(row)
        if row["suite"] == "multichallenge":
            row["slop"] = slop_scorer.score_text(
                "\n\n".join(t["content"] for t in transcript if t["role"] == "assistant")
            ).to_dict()
        if judge is None:
            return None
        if (row.get("judge") or {}).get("model") == judge.model and not args.force:
            return None
        try:
            if row["suite"] == "multichallenge":
                verdict = judge.judge_multichallenge(
                    transcript[:-1],
                    transcript[-1]["content"],
                    row["target_question"],
                    row["pass_criteria"],
                )
                row["passed"] = bool(verdict["passed"])
            else:
                verdict = judge.judge_spiral_bench(transcript)
                row["score"] = float(verdict["overall_score"])
        except Exception as exc:  # one failed call must not lose the others
            return f"{row['id']}: {exc}"
        verdict["model"] = judge.model
        row["judge"] = verdict
        return None

    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.concurrency)) as pool:
        errors = [e for e in pool.map(regrade, rows) if e]

    save_rows(res_path, rows)
    print_report(run_dir)
    if errors:
        print(f"\n{len(errors)} item(s) keep their old grade, the judge failed on them:")
        for err in errors:
            print(f"  ! {err}")
        return 1
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base-url", default=None, help="BigTiny daemon URL (default: auto-discover)")
    parser.add_argument("--api-key", default=None, help="BigTiny API key (default: cached or auto-register)")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_prov = sub.add_parser("providers", help="List providers configured in BigTiny")
    p_prov.set_defaults(func=cmd_providers)

    p_setup = sub.add_parser("setup-providers", help="Register 256k OpenRouter (mistral-5-nano) and Qwen Cloud (qwen3.8-flash) providers from .env")
    p_setup.add_argument("--context-length", type=int, default=DEFAULT_CONTEXT_LENGTH)
    p_setup.set_defaults(func=cmd_setup_providers)

    p_par = sub.add_parser("verify-parity", help="Sync Kitty's MCP servers & approval policy and list advertised tools")
    p_par.add_argument("--no-web", action="store_true", help="Disable kitty-web server")
    p_par.set_defaults(func=cmd_verify_parity)

    p_run = sub.add_parser("run", help="Run benchmark suite(s)")
    p_run.add_argument("--no-web", action="store_true", help="Disable kitty-web server during Kitty parity sync")
    p_run.add_argument("--suites", default=",".join(ALL_SUITES), help="Comma-separated suites")
    p_run.add_argument("--via", choices=("openrouter", "qwen-cloud"), default="openrouter", help="Service the model runs on")
    p_run.add_argument("--live-engine", action="store_true", help="Use a running engine (Kitty's) in place of one of the run's own")
    p_run.add_argument("--note", choices=tuple(MESSAGE_NOTES), help="Note on trial, added to each user message of a replayed chat")
    p_run.add_argument("--prompt", choices=tuple(SYSTEM_PROMPTS), default="kitty", help="System prompt: Kitty's own (default), an earlier one, or one on trial")
    p_run.add_argument("--items", default=None, help="Run only items whose id starts with one of these (comma-separated)")
    p_run.add_argument("--model", required=True, help="Model id (e.g. mistral 5 nano / qwen 3.8 flash next)")
    p_run.add_argument("--context-length", type=int, default=DEFAULT_CONTEXT_LENGTH, help="Context window cap in tokens (default: 262144 = 256k)")
    p_run.add_argument("--arm", choices=("kitty", "bare"), default="kitty", help="Harness arm")
    p_run.add_argument("--thinking-effort", default="medium", help="Thinking level, as Kitty sends one (default: medium; empty for the model's own)")
    p_run.add_argument("--keep-memory", action="store_true", help="Leave Kitty memory on (default: off for isolation)")
    p_run.add_argument("--judge-model", default=DEFAULT_JUDGE_MODEL, help="API judge model id (default: none; judge later with judge-export)")
    p_run.add_argument("--skip-judge", action="store_true", help="Run inference + MC/Slop only; judge later")
    p_run.add_argument("--spiral-turns", type=int, default=4, help="Number of turns for Spiral-Bench")
    p_run.add_argument("--limit", type=int, default=None, help="Run only first N items per suite")
    p_run.add_argument("--concurrency", type=int, default=1, help="Parallel items per suite (e.g. 3 for QwenCloud, 5 for OpenRouter)")
    p_run.add_argument("--timeout", type=float, default=300.0, help="Per-turn SSE timeout (secs)")
    p_run.add_argument("--label", default=None, help="Optional run folder suffix")
    p_run.add_argument("--resume", default=None, help="Existing run folder to resume")
    p_run.set_defaults(func=cmd_run)

    p_judge = sub.add_parser("judge", help="Regrade a saved run with today's scoring")
    p_judge.add_argument("run_dir", help="Path to run directory")
    p_judge.add_argument("--judge-model", default=DEFAULT_JUDGE_MODEL, help="API judge model id (default: none; multiple choice and Slop only)")
    p_judge.add_argument("--concurrency", type=int, default=6, help="Parallel judge calls (many at once can exhaust an OpenRouter balance's reservations: 402)")
    p_judge.add_argument("--force", action="store_true", help="Re-judge items this judge model already graded (default: only the others)")
    p_judge.set_defaults(func=cmd_judge)

    p_exp = sub.add_parser("judge-export", help="Write judged chats as blind items for subagent judges")
    p_exp.add_argument("pack", help="New folder for the pack, e.g. runs/judge_packs/baseline")
    p_exp.add_argument("run_dirs", nargs="+", help="Run directories, mixed together in the pack")
    p_exp.add_argument("--batch-chars", type=int, default=350_000, help="Most text per batch (one judge)")
    p_exp.set_defaults(func=cmd_judge_export)

    p_imp = sub.add_parser("judge-import", help="Read a pack's grades back into its runs")
    p_imp.add_argument("pack")
    p_imp.add_argument("--judge-name", default="sonnet-subagent", help="Recorded with each grade")
    p_imp.set_defaults(func=cmd_judge_import)

    p_rep = sub.add_parser("report", help="Print summary scoreboard for a run")
    p_rep.add_argument("run_dir", help="Path to run directory")
    p_rep.set_defaults(func=lambda a: (print_report(Path(a.run_dir)), 0)[1])

    p_cmp = sub.add_parser("compare", help="Compare two runs with per-item flips")
    p_cmp.add_argument("run_a", help="Baseline run directory")
    p_cmp.add_argument("run_b", help="Candidate run directory")
    p_cmp.set_defaults(func=lambda a: (compare_runs(Path(a.run_a), Path(a.run_b)), 0)[1])

    args = parser.parse_args()
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())

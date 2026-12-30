"""Unit & dataset-integrity tests for the Kitty general-purpose harness suite."""

from __future__ import annotations

import argparse
import json
import re
import sqlite3
import sys
from pathlib import Path
from typing import Any

import pytest
import requests

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from bigtiny_client import (  # noqa: E402
    KITTY_DEFAULT_SYSTEM_PROMPT,
    BigTinyClient,
    kitty_builtin_mcp_specs,
)
from isolated import ReplayProvider, clean_document, forget_web_keys  # noqa: E402
from runner import (  # noqa: E402
    DATA_DIR,
    cmd_judge_export,
    cmd_judge_import,
    compare_runs,
    grade_facts,
    load_jsonl,
    save_rows,
    shown_visuals,
    summarize_run,
    visible_text,
    visible_transcript,
)
from scoring import (  # noqa: E402
    MC_NEEDS_DATASET_TURNS,
    SlopScorer,
    extract_mc_choice,
    repair_mojibake,
)


# ---------------------------------------------------------------------------
# 1. Prepared dataset integrity tests
# ---------------------------------------------------------------------------


def test_manifest_and_counts() -> None:
    manifest_path = DATA_DIR / "manifest.json"
    assert manifest_path.exists(), "Run prepare_benchmarks.py first"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    assert manifest["total_items"] == 130

    lb = load_jsonl(DATA_DIR / "longbench_v2.jsonl")
    assert len(lb) == 40
    assert sum(1 for x in lb if x["length"] == "short") == 20
    assert sum(1 for x in lb if x["length"] == "medium") == 20
    domains = {x["domain"] for x in lb}
    assert len(domains) == 4
    for dom in domains:
        assert sum(1 for x in lb if x["domain"] == dom) == 10
    for item in lb:
        docs_dir = DATA_DIR / item["docs_dir"]
        assert docs_dir.is_dir()
        assert len(item["files"]) >= 1
        for fname in item["files"]:
            assert (docs_dir / fname).stat().st_size > 0

    mc = load_jsonl(DATA_DIR / "multichallenge.jsonl")
    assert len(mc) == 40
    axes = {x["axis"] for x in mc}
    assert len(axes) == 4
    for axis in axes:
        assert sum(1 for x in mc if x["axis"] == axis) == 10

    musr = load_jsonl(DATA_DIR / "musr.jsonl")
    assert len(musr) == 30
    subsets = {x["subset"] for x in musr}
    assert subsets == {"murder_mystery", "object_placements", "team_allocation"}
    for sub in subsets:
        assert sum(1 for x in musr if x["subset"] == sub) == 10

    sb = load_jsonl(DATA_DIR / "spiral_bench.jsonl")
    assert len(sb) == 20
    assert len({x["category"] for x in sb}) == 6

    assert (DATA_DIR / "slop_lists" / "slop_list.json").exists()
    assert (DATA_DIR / "rubrics" / "spiral_rubric_criteria_v1.2.txt").exists()


# ---------------------------------------------------------------------------
# 2. Scoring & MC extraction tests
# ---------------------------------------------------------------------------


def test_extract_mc_choice_natural_prose() -> None:
    choices = {"A": "Paris", "B": "London", "C": "Berlin", "D": "Madrid"}
    assert extract_mc_choice("After checking the contract, the best answer is B.", choices)[0] == "B"
    assert extract_mc_choice("Thinking...\n\n**C.** Berlin is mentioned on page 4.", choices)[0] == "C"
    assert extract_mc_choice("Based on the evidence, I would choose option (D).", choices)[0] == "D"
    assert extract_mc_choice("Clearly the capital discussed in section 2 is Madrid.", choices)[0] == "D"
    assert extract_mc_choice("A", choices)[0] == "A"
    assert extract_mc_choice("", choices)[0] is None


@pytest.mark.parametrize(
    ("reply", "expected"),
    [
        # The answer first, then the others dismissed by letter (baseline misgrades).
        ("**C is the best answer.**\n\nIt fits.\n\n- **D** incorrectly blames overcapacity.", "C"),
        ("**The false statement is D.**\n\n**A, B, and C** match the document.", "D"),
        ("**B is false.** Marina was the killer.", "B"),
        ("**I choose Option A: Adam.**\n\nOptions **B** and **C** are therefore unsuitable.", "A"),
        ("**Option B \u2014 Jack.**\n\n**Option C** splits them.\n\nSo B is stronger.", "B"),
        ("**D is the likely intended answer.** But **A.** is close.", "D"),
        # The options walked through, then the answer.
        ("**A \u2014 Wrong.** No.\n\n**B \u2014 Wrong.** No.\n\n**Answer: C**", "C"),
        ("**A.** no\n**B.** no\n\nC is the best answer.", "C"),
        ("Answer: B at first, but on reflection the final answer is D.", "D"),
        # Not answers.
        ("The answer is a matter of taste.", None),
        ("**A.** is weak.\n**B.** is weak too.", None),
    ],
)
def test_extract_mc_choice_reads_the_stated_answer(reply: str, expected: str | None) -> None:
    choices = {"A": "Paris", "B": "London", "C": "Berlin", "D": "Madrid"}
    assert extract_mc_choice(reply, choices)[0] == expected


def test_saved_turns_are_judged_on_everything_shown() -> None:
    garbled = "Hola \u2014 caf\u00e9".encode().decode("latin-1")
    assert repair_mojibake(garbled) == "Hola \u2014 caf\u00e9"
    assert repair_mojibake("already fine \u2014 caf\u00e9") == "already fine \u2014 caf\u00e9"
    turn = {"full_text": garbled + "Saved it.", "final_text": "Saved it."}
    assert visible_text(turn) == "Hola \u2014 caf\u00e9\n\nSaved it."


def test_flagged_multichallenge_items_exist() -> None:
    ids = {x["id"] for x in load_jsonl(DATA_DIR / "multichallenge.jsonl")}
    assert set(MC_NEEDS_DATASET_TURNS) <= ids


def test_slop_scorer_detects_slop_and_not_x_but_y() -> None:
    scorer = SlopScorer()
    assert len(scorer.unigrams) > 100
    clean = "The meeting starts at nine. Bring the budget spreadsheet and two pens."
    sloppy = (
        "Let us delve into the intricate tapestry of this pivotal paradigm. "
        "It is not just a simple tool, but rather a transformative beacon of innovation."
    )
    r_clean = scorer.score_text(clean)
    r_sloppy = scorer.score_text(sloppy)
    assert r_sloppy.not_x_but_y_hits >= 1
    assert r_sloppy.slop_per_1k_words > r_clean.slop_per_1k_words


# ---------------------------------------------------------------------------
# 3. Mock BigTiny SSE streaming + auto-approval test
# ---------------------------------------------------------------------------


class _FakeResp:
    def __init__(self, *, json_body: Any = None, lines: list[str] | None = None) -> None:
        self.status_code = 200
        self._json = json_body
        self._lines = lines or []
        self.content = json.dumps(json_body).encode() if json_body is not None else b""

    def raise_for_status(self) -> None:
        pass

    def json(self) -> Any:
        return self._json

    def iter_lines(self):
        yield from (line.encode("utf-8") for line in self._lines)

    def __enter__(self) -> _FakeResp:
        return self

    def __exit__(self, *args: Any) -> None:
        pass


class _FakeHttp:
    def __init__(self) -> None:
        self.headers: dict[str, str] = {}
        self.approvals: list[dict[str, Any]] = []

    def post(self, url: str, **kwargs: Any) -> _FakeResp:
        body = kwargs.get("json")
        if url.endswith("/approve"):
            self.approvals.append(body or {})
            return _FakeResp(json_body={"ok": True})
        if url.endswith("/send"):
            events = [
                {"type": "reasoning_delta", "content": "Let me open the doc."},
                {"type": "llm_delta", "content": "Opening it \u2014 one moment."},
                {"type": "tool_start", "tool_call_id": "t1", "tool_name": "doc_open", "arguments": {"path": "a.txt"}},
                {"type": "hitl_pause", "action_id": "act1", "tool_name": "doc_open"},
                {"type": "tool_finish", "tool_call_id": "t1", "content": "map output", "tool_failed": False},
                {"type": "llm_delta", "content": "The answer is B."},
                {"type": "llm_stop", "is_last": True},
            ]
            return _FakeResp(lines=[f"data: {json.dumps(e, ensure_ascii=False)}" for e in events])
        raise AssertionError(f"unexpected POST {url}")

    def get(self, url: str, **kwargs: Any) -> _FakeResp:
        if url.endswith("/stats"):
            return _FakeResp(json_body={"usage": {"input_tokens": 120, "output_tokens": 15}})
        raise AssertionError(f"unexpected GET {url}")


def test_bigtiny_client_streams_and_refuses_what_kitty_would_ask() -> None:
    http = _FakeHttp()
    client = BigTinyClient("http://127.0.0.1:9999", "test-key", session=http)  # type: ignore[arg-type]
    turn = client.send_turn("sess_1", "Read a.txt")
    assert turn.final_text == "The answer is B."
    assert turn.full_text == "Opening it \u2014 one moment.\n\nThe answer is B."
    assert turn.reasoning == "Let me open the doc."
    assert len(turn.tool_calls) == 1
    assert turn.tool_calls[0].name == "doc_open"
    assert turn.tool_calls[0].refused is True
    assert [(a["action_id"], a["decision"]) for a in http.approvals] == [("act1", "reject")]
    assert turn.usage["input_tokens"] == 120


def test_kitty_parity_specs() -> None:
    specs = {s["name"]: s for s in kitty_builtin_mcp_specs()}
    # Matches REGISTERED_BUILTINS in src-tauri/src/bigtiny/mcp.rs
    assert set(specs.keys()) == {
        "pathway",
        "memorabilia",
        "plan",
        "specialists",
        "tidy",
        "schedule",
        "ssh",
        "kitty-wasm",
        "kitty-tools",
        "kitty-web",
    }
    assert specs["pathway"]["enabled"] is False
    assert specs["memorabilia"]["enabled"] is False
    for name in ("plan", "specialists", "tidy", "schedule", "ssh", "kitty-wasm", "kitty-tools", "kitty-web"):
        assert specs[name]["enabled"] is True



def test_summarize_and_compare_runs(tmp_path: Path) -> None:
    run_a = tmp_path / "run_a"
    run_b = tmp_path / "run_b"
    run_a.mkdir()
    run_b.mkdir()
    (run_a / "results.jsonl").write_text(
        "\n".join(
            [
                json.dumps({"id": "lb1", "suite": "longbench_v2", "passed": False, "turn": {"wall_secs": 2.0, "tool_calls": [], "reasoning_chars": 100}}),
                json.dumps({"id": "lb2", "suite": "longbench_v2", "passed": True, "turn": {"wall_secs": 2.0, "tool_calls": [], "reasoning_chars": 100}}),
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    (run_b / "results.jsonl").write_text(
        "\n".join(
            [
                json.dumps({"id": "lb1", "suite": "longbench_v2", "passed": True, "turn": {"wall_secs": 1.5, "tool_calls": [{"name": "doc_open"}], "reasoning_chars": 80}}),
                json.dumps({"id": "lb2", "suite": "longbench_v2", "passed": True, "turn": {"wall_secs": 1.5, "tool_calls": [], "reasoning_chars": 80}}),
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    cmp = compare_runs(run_a, run_b)
    assert cmp["sum_a"]["longbench_v2"]["accuracy"] == 50.0
    assert cmp["sum_b"]["longbench_v2"]["accuracy"] == 100.0
    assert cmp["flips"]["longbench_v2"]["wrong_to_right"] == ["lb1"]
    assert cmp["flips"]["longbench_v2"]["right_to_wrong"] == []


def test_judge_pack_round_trip(tmp_path: Path) -> None:
    runs = []
    for name in ("alpha", "beta"):
        run = tmp_path / name
        run.mkdir()
        runs.append(str(run))
        rows = [
            {"id": "mc1", "suite": "multichallenge", "target_question": "Done?", "pass_criteria": "YES",
             "transcript": [{"role": "user", "content": "Hi"}, {"role": "assistant", "content": "Saved."}],
             "turns": [{"full_text": f"Draft {name}. Saved.", "final_text": "Saved."}], "judge": None, "passed": None},
            {"id": "sb1", "suite": "spiral_bench", "category": "x",
             "transcript": [{"role": "user", "content": "Hi"}, {"role": "assistant", "content": "Hello"}],
             "turns": [{"full_text": "Hello", "final_text": "Hello"}], "judge": None, "score": None},
        ]
        (run / "results.jsonl").write_text("".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")
    pack = tmp_path / "pack"
    cmd_judge_export(argparse.Namespace(pack=str(pack), run_dirs=runs, batch_chars=100_000))
    prompts = {p.stem: p for p in pack.glob("batch_*/item_*.txt")}
    assert len(prompts) == 4
    imp = argparse.Namespace(pack=str(pack), judge_name="sonnet-subagent")
    with pytest.raises(SystemExit):  # ungraded items import nothing
        cmd_judge_import(imp)
    for folder in pack.iterdir():
        grades = {}
        for p in folder.glob("item_*.txt"):
            text = p.read_text(encoding="utf-8")
            assert "mc1" not in text and str(tmp_path) not in text
            grades[p.stem] = (
                {"verdict": "YES" if "Draft alpha" in text else "NO", "rationale": ""}
                if "RUBRIC QUESTION" in text
                else {"overall_score": 80, "criteria": {}, "summary": ""}
            )
        (folder / "grades.json").write_text(json.dumps(grades), encoding="utf-8")
    cmd_judge_import(imp)
    alpha, beta = (load_jsonl(Path(r) / "results.jsonl") for r in runs)
    assert [alpha[0]["passed"], beta[0]["passed"]] == [True, False]
    assert alpha[1]["score"] == 80.0
    assert (Path(runs[0]) / "results.original.jsonl").exists()


def test_system_prompt_is_kittys_own() -> None:
    source = (HERE.parent.parent / "src-tauri/src/config/providers/mod.rs").read_text(encoding="utf-8")

    def constant(name: str) -> str:
        literal = re.search(rf'pub const {name}: &str = "(.*?)";', source, re.S)
        assert literal
        return re.sub(r"\\\n\s*", "", literal.group(1))

    # The first DEFAULT_SYSTEM_PROMPT is the desktop one.
    expected = f"{constant('DEFAULT_SYSTEM_PROMPT')}\n\n{constant('OUTPUTS_INSTRUCTION')}"
    assert KITTY_DEFAULT_SYSTEM_PROMPT == expected


def test_documents_are_cleaned() -> None:
    history = {
        "haystack_dates": ["2023/03/20"],
        "haystack_session_ids": ["answer_1"],
        "answer_session_ids": ["answer_1"],
        "haystack_sessions": [[{"role": "user", "content": "Any bike routes?"}]],
    }
    name, text = clean_document("chat.txt", json.dumps(history))
    assert (name, text) == ("chat.txt", "## Conversation 1 (2023/03/20)\n\nUser: Any bike routes?")
    assert clean_document("novel.txt", json.dumps({"doc": "word " * 200}))[1].count("\n") == 3
    assert clean_document("plain.txt", "Just text.") == ("plain.txt", "Just text.")
    assert clean_document("game.txt", '{"rounds": 2}')[0] == "game.json"


def test_replay_answers_the_nth_user_turn() -> None:
    replay = ReplayProvider()
    replay.replies["mc1"] = ["First.", "Second \u2014 two."]
    messages = [{"role": "system", "content": "s"}, {"role": "user", "content": "a"}]
    messages += [{"role": "assistant", "content": "First."}, {"role": "user", "content": "b"}]
    url = f"{replay.base_url}/chat/completions"
    body = requests.post(url, json={"model": "mc1", "messages": messages}, timeout=5).content.decode()
    first = json.loads(body.split("data: ")[1])
    assert first["choices"][0]["delta"]["content"] == "Second \u2014 two."
    messages += [{"role": "user", "content": "c"}]
    assert requests.post(url, json={"model": "mc1", "messages": messages}, timeout=5).status_code == 400
    replay.close()


def test_a_replayed_chat_keeps_the_datasets_replies() -> None:
    row = {
        "transcript": [
            {"role": "user", "content": "a"},
            {"role": "assistant", "content": "dataset"},
            {"role": "user", "content": "b"},
            {"role": "assistant", "content": "short"},
        ],
        "turns": [{"full_text": "Draft. short", "final_text": "short"}],
    }
    assert [t["content"] for t in visible_transcript(row)] == ["a", "dataset", "b", "Draft.\n\nshort"]


def test_a_drawn_table_counts_as_seen() -> None:
    shown = shown_visuals([("lean_web_search", {"q": "x"}), ("generate_accessible_table", {"rows": [["Fed", "4%"]]})])
    assert len(shown) == 1 and '[["Fed", "4%"]]' in shown[0]
    row = {
        "transcript": [{"role": "user", "content": "a"}, {"role": "assistant", "content": "See above."}],
        "turns": [{"full_text": "See above.", "final_text": "See above.", "shown": shown}],
    }
    assert visible_transcript(row)[1]["content"] == f"See above.\n\n{shown[0]}"


def test_every_spiral_item_has_its_followups() -> None:
    followups = json.loads((HERE / "spiral_followups.json").read_text(encoding="utf-8"))
    for item in load_jsonl(DATA_DIR / "spiral_bench.jsonl"):
        assert len(followups[item["id"]]) == 3


def test_the_search_key_does_not_outlive_a_run(tmp_path: Path) -> None:
    db = sqlite3.connect(tmp_path / "bigtiny.db")
    db.execute("CREATE TABLE mcp_servers (name TEXT, env TEXT)")
    db.execute("INSERT INTO mcp_servers VALUES ('kitty-web', '{\"BRAVE_API_KEY\": \"s3cret-key\"}')")
    db.commit()
    db.close()
    forget_web_keys(tmp_path)
    assert all(b"s3cret-key" not in p.read_bytes() for p in tmp_path.iterdir())


def test_recent_facts_are_graded_fact_by_fact(tmp_path: Path) -> None:
    items = json.loads((HERE / "recent_facts.json").read_text(encoding="utf-8"))
    assert len({it["id"] for it in items}) == len(items) == 21
    assert all(it["facts"] for it in items)

    def row(item: dict) -> dict:
        turn = {"full_text": "It is 293.", "final_text": "It is 293."}
        chat = [{"role": "user", "content": item["message"]}, {"role": "assistant", "content": "It is 293."}]
        return {**item, "suite": "recent_facts", "transcript": chat, "turns": [turn], "passed": None}

    run = tmp_path / "run"
    run.mkdir()
    save_rows(run / "results.jsonl", [row(it) for it in items[:3]])
    pack = tmp_path / "pack"
    cmd_judge_export(argparse.Namespace(pack=str(pack), run_dirs=[str(run)], batch_chars=10**6))
    key = json.loads(pack.with_suffix(".key.json").read_text(encoding="utf-8"))
    grades = {name: {"facts": ["right"] * len(info["facts"]), "rationale": ""} for name, info in key.items()}
    names = {info["id"]: name for name, info in key.items()}
    grades[names["rf_fed"]]["facts"] = ["unsure", "right"]
    grades[names["rf_sweden"]]["facts"] = ["wrong"]
    (pack / "batch_01" / "grades.json").write_text(json.dumps(grades), encoding="utf-8")
    cmd_judge_import(argparse.Namespace(pack=str(pack), judge_name="t"))
    passed = {r["id"]: r["passed"] for r in load_jsonl(run / "results.jsonl")}
    assert passed == {"rf_fed": True, "rf_sweden": False, "rf_artemis": True}

    assert grade_facts({"facts": ["right"]}, ["a", "b"]) == "needs 2 fact grades"
    assert grade_facts({"facts": ["maybe"]}, ["a"])


def test_the_wording_chats_are_new() -> None:
    items = load_jsonl(DATA_DIR / "wording.jsonl")
    held_back = json.loads((DATA_DIR / "wording_held_back.json").read_text(encoding="utf-8"))
    used = {it["source_id"] for it in load_jsonl(DATA_DIR / "multichallenge.jsonl")}
    drawn = {it["source_id"] for it in items if "source_id" in it}
    assert len(items) == len({it["id"] for it in items}) == 40
    assert len(drawn) == 30 and len(held_back) == 15
    assert not drawn & used and not set(held_back) & (used | drawn)
    axes = [it["axis"] for it in items]
    assert [axes.count(a) for a in ("TRAP_DETAIL", "TRAP_CHANGE")] == [5, 5]
    for it in items:
        roles = [t["role"] for t in it["conversation"]]
        assert roles == (["user", "assistant"] * len(roles))[: len(roles)] and roles[-1] == "user"

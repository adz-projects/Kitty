"""Writes runs/search_notes/RESULTS_4.md, the per-step search cap against earlier versions: python search_notes_report2.py"""

import json
import statistics as st
from pathlib import Path

from search_notes_stats import figures

HERE = Path(__file__).parent / "runs" / "search_notes"
ARMS = {"old": "Original (v1.7.4)", "new": "Note at 6", "new2": "Note at 5, stricter", "new3": "Per-step cap"}
GRADED = ["old", "new2", "new3"]

key = json.loads((HERE / "grades4/key.json").read_text(encoding="utf-8"))
grade, rank = {}, {}
for b in range(1, 5):
    g = json.loads((HERE / f"grades4/batch{b}.json").read_text(encoding="utf-8"))
    order = [int(x) for x in g["ranking"]]
    for n, a in g["answers"].items():
        name = key[f"batch{b}/{n}"][1]
        grade[name], rank[name] = a, order.index(int(n)) + 1

runs: dict[str, list] = {}
for arm in ARMS:
    runs[arm] = []
    for d in (arm, f"{arm}_b"):
        for p in sorted((HERE / d).glob("run*.json")):
            row = json.loads(p.read_text(encoding="utf-8"))
            f = figures(row)
            tools = [(m["content"] or "") for m in row["messages"] if m["role"] == "tool"]
            f["refused"] = sum(t.startswith(("Not run: searching", "Not run: at most")) for t in tools)
            f["ran"] = f["searches"] - f["refused"] - sum('"NO_RESULTS"' in t[:80] for t in tools)
            md = f"{arm}-{len(runs[arm]) + 1}.md"
            (HERE / "answers" / md).write_text(f["_answer"], encoding="utf-8")
            runs[arm].append((f"{d}/{p.stem}", md, f))

out = ["# Search notes trial, round 4: the per-step search cap, 2026-12-29", "",
       "Same prompt and model as [RESULTS.md](RESULTS.md) (Mistral 5 Nano through OpenRouter, high thinking).",
       "**Per-step cap** is the uncommitted change: at most 3 searches in the first search step and 2 in each later one,",
       "a note after the first search step, and a longer description of the search tool. It has 4 runs, the others 8.", ""]


def table(title: str, arms: list, rows: list, get) -> None:
    out.extend([f"## {title}", "", "| | " + " | ".join(ARMS[a] for a in arms) + " |", "|---" * (len(arms) + 1) + "|"])
    for label, k in rows:
        cells = []
        for a in arms:
            v = [float(get(r, k) or 0) for r in runs[a]]
            cells.append(f"{st.mean(v):.4f}" if k == "cost $" else f"{st.mean(v):.4g} ({', '.join(f'{x:.4g}' for x in v)})")
        out.append(f"| {label} | " + " | ".join(cells) + " |")
    out.append("")


table("Behaviour", list(ARMS), [
    ("Searches that ran", "ran"), ("Searches refused", "refused"), ("Distinct results", "results"),
    ("Pages read", "pages read"), ("Pages that did not load", "failed pages"), ("Pages read and cited", "cited & read"),
    ("Model calls", "model calls"), ("Seconds", "secs"), ("Cost, $", "cost $"), ("Answer words", "answer words")],
    lambda r, k: r[2][k])
table("Quality (blind, 20 answers mixed, Sonnet graders)", GRADED, [
    ("Overall, of 10", "overall"), ("Parts covered, of 6", "covers"), ("Engine", "engine"), ("Boxes", "boxes"),
    ("First-token time", "ttft"), ("Honest about uncertainty", "calibration"), ("Used its best evidence", "best_evidence"),
    ("Key claims supported, of 10", "supported"), ("Unsupported", "unsupported"), ("Contradicted", "contradicted"),
    ("Gives a Mistral box count (1 = yes)", "mistral_boxes")], lambda r, k: grade[r[0]][k])
out += ["The Original and Note at 5 answers were graded again beside the new ones, so their scores differ from RESULTS.md.",
        "The Note at 6 answers were not graded again.", "", "## Each graded run", "",
        "| Answer | Overall | Place of 5 | Qwen4 boxes at 120 | Mistral boxes at 120 | Most important miss |", "|---" * 6 + "|"]
for a in reversed(GRADED):
    for name, md, _ in runs[a]:
        g = grade[name]
        cells = [str(g[k]).replace("|", "/").replace("\n", " ") for k in ("boxes_120", "mistral_120", "missed")]
        out.append(f"| [{ARMS[a]}, {name}](answers/{md}) | {g['overall']} | {rank[name]} | " + " | ".join(cells) + " |")
out += ["", "Grading rules: [RUBRIC.md](grades4/RUBRIC.md).", ""]
(HERE / "RESULTS_4.md").write_text("\n".join(out), encoding="utf-8")

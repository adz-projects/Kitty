"""Writes runs/search_notes/RESULTS.md and one readable answer per run: python search_notes_report.py"""

import json
import statistics as st
from pathlib import Path

from search_notes_stats import figures

HERE = Path(__file__).parent / "runs" / "search_notes"
ARMS = {"old": "Original (v1.7.4)", "new": "Note at 6", "new2": "Note at 5, stricter"}

key = json.loads((HERE / "grades/key.json").read_text(encoding="utf-8"))
grade, rank = {}, {}
for b in range(1, 5):
    g = json.loads((HERE / f"grades/batch{b}.json").read_text(encoding="utf-8"))
    order = [int(x) for x in g["ranking"]]
    for n, a in g["answers"].items():
        grade[key[f"batch{b}/{n}"][1]] = a
        rank[key[f"batch{b}/{n}"][1]] = order.index(int(n)) + 1

runs = {}
(HERE / "answers").mkdir(exist_ok=True)
for arm in ARMS:
    runs[arm] = []
    for d in (arm, f"{arm}_b"):
        for p in sorted((HERE / d).glob("run*.json")):
            row = json.loads(p.read_text(encoding="utf-8"))
            f = figures(row)
            name = f"{d}/{p.stem}"
            tools = [(m["content"] or "") for m in row["messages"] if m["role"] == "tool"]
            f["refused"] = sum(t.startswith("Not run: searching") for t in tools)
            f["ran"] = f["searches"] - f["refused"] - sum('"NO_RESULTS"' in t[:80] for t in tools)
            md = f"{arm}-{len(runs[arm]) + 1}.md"
            (HERE / "answers" / md).write_text(f["_answer"], encoding="utf-8")
            runs[arm].append((name, md, f, grade[name], rank[name]))

out = ["# Search notes trial, 2026-12-29", "",
       "One prompt (the community LLM server question), Mistral 5 Nano through OpenRouter at high thinking,",
       "8 runs per version. Averages, with each run's value in brackets.", "",
       "- **Original (v1.7.4):** the shipped notes after 6 and 10 searches.",
       "- **Note at 6:** counts of results and pages read after 6 and 10; before the answer, results that came up",
       "  in more than one search.",
       "- **Note at 5, stricter:** first note after 5, asking for one or two pages; the check that every question",
       "  is answered before the answer. This is the version now in the engine.", ""]


def table(title: str, rows: list, get) -> None:
    out.extend([f"## {title}", "", "| | " + " | ".join(ARMS.values()) + " |", "|---" * 4 + "|"])
    for label, k in rows:
        cells = []
        for arm in ARMS:
            v = [float(get(r, k) or 0) for r in runs[arm]]
            cells.append(f"{st.mean(v):.4g} ({', '.join(f'{x:g}' for x in v)})" if k != "cost $" else f"{st.mean(v):.4f}")
        out.append(f"| {label} | " + " | ".join(cells) + " |")
    out.append("")


table("Behaviour", [("Searches that ran", "ran"), ("Searches refused after closing", "refused"),
                    ("Distinct results", "results"), ("Pages read", "pages read"), ("Pages that did not load", "failed pages"),
                    ("Pages read and cited", "cited & read"), ("Cited though not loaded", "cited, failed"),
                    ("All tool calls", "tool calls"), ("Tool output, KB", "tool text KB"), ("Seconds", "secs"),
                    ("Cost, $", "cost $"), ("Answer words", "answer words")],
      lambda r, k: round(r[2][k] or 0, 1) if k == "secs" else r[2][k])
table("Quality (blind, all 24 answers mixed, Sonnet graders)",
      [("Overall, of 10", "overall"), ("Parts covered, of 6", "covers"), ("Engine", "engine"), ("Boxes", "boxes"),
       ("First-token time", "ttft"), ("Honest about uncertainty", "calibration"), ("Used its best evidence", "best_evidence"),
       ("Key claims supported, of 10", "supported"), ("Unsupported", "unsupported"), ("Contradicted", "contradicted"),
       ("Gives a Mistral box count (1 = yes)", "mistral_boxes")], lambda r, k: r[3][k])
out += ["None of the quality differences is large enough to rule out chance with 8 runs each. The makers' product page",
        "refused to load (HTTP 429) in most runs of the last version, so its failed-page count is not a fair comparison.", "",
        "## Each run", "", "| Answer | Overall | Place of 6 | Qwen4 boxes at 120 | Mistral boxes at 120 | Most important miss |", "|---" * 6 + "|"]
for arm in ARMS:
    for name, md, f, g, r in runs[arm]:
        cells = [str(g[k]).replace("|", "/").replace("\n", " ") for k in ("boxes_120", "mistral_120", "missed")]
        out.append(f"| [{ARMS[arm]}, {name}](answers/{md}) | {g['overall']} | {r} | " + " | ".join(cells) + " |")
out += ["", "Grading rules: [RUBRIC.md](grades/RUBRIC.md). Known measurements the graders had: [reference.md](grades/reference.md).",
        "Whole conversations, tool results included, are in each version's `run*.json` files (`old`, `old_b`, `new`, ...).", ""]
(HERE / "RESULTS.md").write_text("\n".join(out), encoding="utf-8")

"""Figures for `doc_index_ab.py`: python doc_index_report.py <run_dir> [grades.json]"""

import json
import statistics as st
import sys
from collections import Counter
from pathlib import Path

NEW = {"doc_open", "doc_find", "doc_read"}


def figures(row: dict) -> dict:
    names, failed, chars, answer = Counter(), 0, 0, ""
    ids: dict[str, str] = {}
    for m in row["messages"]:
        if m["role"] == "assistant":
            answer = m["content"] or answer
            for t in json.loads(m["tool_calls"] or "[]"):
                ids[t["id"]] = t["function"]["name"]
        elif m["role"] == "tool":
            names[ids.get(m["tool_call_id"], "?")] += 1
            chars += len(m["content"] or "")
            failed += bool(m.get("tool_failed"))
    llm = row["llm"]
    return {
        "input K": sum(r["prompt_tokens"] or 0 for r in llm) / 1000,
        "output K": sum(r["completion_tokens"] or 0 for r in llm) / 1000,
        "cost ¢": 100 * sum(r["cost_usd"] or 0 for r in llm),
        "secs": row.get("wall_secs") or 0,
        "calls": sum(names.values()),
        "failed calls": failed,
        "tool text K": chars / 1000,
        "scrapes": names["lean_web_scrape"],
        "searches": names["lean_web_search"],
        "new tools": sum(names[n] for n in NEW),
        "_names": dict(names), "_answer": answer, "_error": row.get("error"),
    }


def main() -> None:
    sys.stdout.reconfigure(encoding="utf-8")
    root = Path(sys.argv[1])
    rows = [json.loads(f.read_text(encoding="utf-8")) for a in ("off", "on") for f in sorted((root / a).glob("*-*.json"))]
    figs = [(r["arm"], r["case"], r["n"], figures(r)) for r in rows]
    keys = [k for k in figs[0][3] if not k.startswith("_")]
    cases = sorted({c for _, c, _, _ in figs})
    for case in [*cases, "ALL"]:
        print(f"\n{case}")
        for arm in ("off", "on"):
            some = [f for a, c, _, f in figs if a == arm and case in (c, "ALL")]
            print(f"  {arm:3} n={len(some)} " + "  ".join(f"{k} {st.mean(f[k] for f in some):.1f}" for k in keys))
    print()
    for a, c, n, f in figs:
        print(a, c, n, f["_names"], "ERROR " + str(f["_error"]) if f["_error"] else "", f"{len(f['_answer'].split())}w")


if __name__ == "__main__":
    main()

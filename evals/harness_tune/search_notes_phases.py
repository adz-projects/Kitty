"""What each arm did before the first note, between the notes, and after searching closed:
python search_notes_phases.py <arm>...   (`old` reads runs/search_notes/old and old_b)"""

import json
import re
import statistics as st
import sys
from pathlib import Path

from search_notes_stats import figures, first_json, key

HERE = Path(__file__).parent / "runs" / "search_notes"
FIRST = ("Before you search again", "That makes 6 searches")


def phases(row: dict) -> tuple[list[dict], str]:
    ids, phase, seen, found, seq = {}, 0, set(), set(), []
    out = [{"searches": 0, "pages": set(), "from results": 0, "KB": 0.0} for _ in range(3)]
    for m in row["messages"]:
        text = m["content"] or ""
        if m["role"] == "assistant":
            calls = json.loads(m["tool_calls"] or "[]")
            for t in calls:
                a = t["function"]["arguments"]
                ids[t["id"]] = (t["function"]["name"], json.loads(a) if isinstance(a, str) else a)
            names = [t["function"]["name"] for t in calls]
            s, g, f = (names.count(n) for n in ("lean_web_search", "lean_web_scrape", "lean_file_read"))
            o = len(names) - s - g - f
            seq.append("".join(f"{n}{c}" for n, c in ((s, "S"), (g, "R"), (f, "f"), (o, "o")) if n) or "ANSWER")
        if m["role"] != "tool":
            continue
        name, args = ids[m["tool_call_id"]]
        now = out[phase]
        now["KB"] += len(text) / 1000
        v = first_json(text)
        if name == "lean_web_search":
            now["searches"] += 1
            for x in (v.get("data") or []) if isinstance(v, dict) else []:
                if isinstance(x, dict) and x.get("url"):
                    found.add(key(x["url"]))
        if name == "lean_web_scrape" and '"success"' in text[:30]:
            for u in filter(None, [args.get("url"), *(args.get("urls") or [])]):
                if key(u) not in seen:
                    seen.add(key(u))
                    now["pages"].add(key(u))
                    now["from results"] += key(u) in found
        for line, tag, to in ((FIRST[0], "<1st>", 1), (FIRST[1], "<1st>", 1), ("earching is now closed", "<10>", 2)):
            if "[note]" in text and line in text:
                phase = to
                seq.append(tag)
        if "[note]" in text and ("Came up in more than one" in text or "Before you answer, reread" in text):
            seq.append("<ans>")
    answer = figures(row)["_answer"]
    cited = {key(u) for u in re.findall(r"https?://[^\s)\]>\"'`]+", answer)}
    for p in out:
        p["cited"] = len(p["pages"] & cited)
        p["pages"] = len(p["pages"])
    return out, " ".join(seq)


for arm in sys.argv[1:]:
    files = [p for d in (arm, f"{arm}_b") for p in sorted((HERE / d).glob("run*.json"))]
    rows = [phases(json.loads(p.read_text(encoding="utf-8"))) for p in files]
    print(f"\n== {arm} ({len(rows)} runs)")
    for i, label in enumerate(("before 1st note", "1st note to 10", "after 10")):
        print(f"{label:16}", *(f"{k} {st.mean(r[0][i][k] for r in rows):.1f} {[round(r[0][i][k]) for r in rows]} " for k in rows[0][0][0]))
    for p, r in zip(files, rows):
        print(f"  {p.parent.name}/{p.stem}: {r[1]}")

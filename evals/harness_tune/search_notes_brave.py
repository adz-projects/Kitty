"""Which engines answered each search of the saved runs: python search_notes_brave.py <run_dir>..."""

import json
import re
import sys
from collections import Counter
from pathlib import Path

for d in sys.argv[1:]:
    for p in sorted(Path(d).glob("run*.json")):
        row = json.loads(p.read_text(encoding="utf-8"))
        names, engines, odd = {}, Counter(), []
        for m in row.get("messages", []):
            text = m["content"] or ""
            if m["role"] == "assistant":
                names.update({t["id"]: t["function"]["name"] for t in json.loads(m["tool_calls"] or "[]")})
            if m["role"] != "tool" or names.get(m["tool_call_id"]) != "lean_web_search":
                continue
            if text.startswith("Not run"):
                engines["refused by the engine"] += 1
                continue
            by = re.search(r'"results_by_engine":(\{[^}]*\})', text)
            used = "+".join(sorted(json.loads(by.group(1)))) if by else "none"
            engines[used] += 1
            if used != "brave":
                odd.append(re.sub(r"\s+", " ", text[:160] + " ... " + text[-400:]))
        print(p.parent.name, p.stem, dict(engines))
        for o in odd:
            print("    ", o)

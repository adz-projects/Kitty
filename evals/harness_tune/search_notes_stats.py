"""Figures for the runs `search_notes_ab.py` saved: python search_notes_stats.py <run_dir>..."""

import json
import re
import statistics as st
import sys
from collections import Counter
from pathlib import Path


def key(url: str) -> str:
    return re.sub(r"^https?://(www\.)?", "", url.strip().lower().split("#")[0]).rstrip("/")


def first_json(text: str) -> object:
    try:
        return json.JSONDecoder().raw_decode(text.lstrip())[0]
    except ValueError:
        return {}


def figures(row: dict) -> dict:
    calls: dict[str, tuple[str, dict]] = {}
    found: dict[str, int] = {}
    read, failed = set(), set()
    names: Counter = Counter()
    notes, after_close, chars, steps, closed = [], 0, 0, 0, False
    answer = ""
    for m in row["messages"]:
        if m["role"] == "assistant":
            steps += 1
            answer = m["content"] or answer
            for t in json.loads(m["tool_calls"] or "[]"):
                a = t["function"]["arguments"]
                calls[t["id"]] = (t["function"]["name"], json.loads(a) if isinstance(a, str) else a)
        if m["role"] != "tool":
            continue
        name, args = calls.get(m["tool_call_id"], ("?", {}))
        text = m["content"] or ""
        names[name] += 1
        chars += len(text)
        after_close += closed and name in ("lean_web_scrape", "lean_file_read")
        v = first_json(text)
        if name == "lean_web_search" and isinstance(v, dict) and isinstance(v.get("data"), list):
            for r in v["data"]:
                if isinstance(r, dict) and r.get("url"):
                    found[key(r["url"])] = found.get(key(r["url"]), 0) + 1
        if name == "lean_web_scrape":
            urls = [args.get("url"), *(args.get("urls") or [])]
            pages = v.get("data") if isinstance(v, dict) else None
            pages = pages.get("pages") if isinstance(pages, dict) else pages
            pages = pages if isinstance(pages, list) else (v.get("pages") if isinstance(v, dict) else None)
            if isinstance(pages, list) and len([u for u in urls if u]) > 1:
                for p in pages:
                    (read if p.get("status") == "success" else failed).add(key(p.get("url", "")))
            else:
                ok = '"status":"success"' in text[:40] or (isinstance(v, dict) and v.get("status") == "success")
                for u in filter(None, urls):
                    (read if ok else failed).add(key(u))
        for n in re.findall(r"\[note\] (.*?)(?=\n\n\[|\Z)", text, re.S):
            notes.append(n)
            closed |= "now closed" in n
    failed -= read
    cited = {key(u) for u in re.findall(r"https?://[^\s)\]>\"'`]+", answer)}
    llm = row.get("llm", [])
    return {
        "secs": row.get("wall_secs"), "model calls": len(llm) or steps, "tool calls": sum(names.values()),
        "searches": names["lean_web_search"], "results": len(found), "pages read": len(read),
        "of results": len(read & set(found)), "failed pages": len(failed),
        "file reads": names["lean_file_read"], "plan calls": names["plan"],
        "reads after close": after_close, "tool text KB": round(chars / 1000),
        "prompt tok K": round(sum(r["prompt_tokens"] or 0 for r in llm) / 1000),
        "output tok K": round(sum(r["completion_tokens"] or 0 for r in llm) / 1000, 1),
        "cost $": round(sum(r["cost_usd"] or 0 for r in llm), 4),
        "answer words": len(answer.split()), "cited": len(cited), "cited & read": len(cited & read),
        "cited, failed": len(cited & failed), "_notes": notes, "_cited_failed": sorted(cited & failed),
        "_read": sorted(read), "_answer": answer,
    }


if __name__ == "__main__":
    for d in sys.argv[1:]:
        files = sorted(Path(d).glob("run*.json"))
        rows = [figures(json.loads(f.read_text(encoding="utf-8"))) for f in files]
        print(f"\n== {d}")
        for k in rows[0]:
            if not k.startswith("_"):
                vals = [r[k] or 0 for r in rows]
                print(f"{k:18}", *(f"{v:>9}" for v in vals), f"  median {st.median(vals):g}")
        for f, r in zip(files, rows):
            print(f.stem, "| cited though failed:", r["_cited_failed"])
            for n in r["_notes"]:
                print("    note:", n[:230].replace("\n", " / "))

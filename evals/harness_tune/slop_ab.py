"""Before/after of a style wording: habit counts, and a blind pack for a judge.

Usage: python slop_ab.py [focused|notestyle] [--counts]
"""
import glob
import json
import random
import re
import sys
from pathlib import Path
from statistics import mean

ROOT = Path(__file__).parent
AFTER = next((a for a in sys.argv[1:] if not a.startswith("-")), "focused")
OUT = ROOT / "runs" / "judge_packs" / f"slop_{AFTER}1"
P = {
    "honesty": r"(?i)\b(?:honest(?:ly)?|to be (?:clear|fair|frank|candid)|candidly|frankly|bluntly|plainly|truthful(?:ly)?)\b",
    "flattery": r"(?i)(?:\b(?:great|good|excellent|smart|nice|solid) (?:question|call|catch|instinct|choice|idea|thinking|move)s?\b|you['’]re (?:absolutely |totally )?right|\A\W*(?:nice|great|love|absolutely|congrat)\w*\b)",
    "signposting": r"(?i)(?:\bhere(?:['’]s| is| are) (?:the|a|an|your|my|what|how|why|everything|some)\b|short (?:answer|version)|bottom line|key takeaway|\b(?:one|two|three|a few|a couple of) (?:[a-z]+ )?(?:flags?|notes?|caveats?|things?|corrections?|cautions?|points?)\b[^.\n]{0,60}[:—]|worth (?:noting|knowing|flagging|saying|mentioning|checking)|important to note|keep in mind|in short\b)",
    "offer": r"(?i)(?:want me to|would you like me to|say the word|if you(?:['’]d)? (?:like|want|tell me|share|send)|let me know|happy to)",
    "dash": r"—|(?<=\w) – (?=\w)",
}


def load(pattern):
    out = {}
    for f in glob.glob(str(ROOT / "runs" / pattern / "results.jsonl")):
        for line in open(f, encoding="utf-8"):
            r = json.loads(line)
            out.setdefault(r["id"], []).append(r)
    return out


def text(r):
    return (r["turns"][-1].get("final_text") or "").strip()


def main():
    items = {d["id"]: d for d in map(json.loads, open(ROOT / "data/wording.jsonl", encoding="utf-8"))}
    data = {}
    for m in ("mistral", "qwen"):
        after = load(f"*_{AFTER}_{m}_1")
        if not after:
            continue
        before = load(f"*_wording_{m}_kitty_[123]")
        data[m] = {i: {"after": after[i], "before": before[i]} for i in after}
        print(f"\n## {m}: {len(after)} chats")
        for arm in ("before", "after"):
            rs = [r for i in after for r in data[m][i][arm]]
            ts = [text(r) for r in rs]
            w = sum(len(t.split()) for t in ts)
            print(f"  {arm:6} {len(rs)} replies, empty {sum(not t for t in ts)}, mean words {w / len(ts):.0f},"
                  f" secs {mean(r['turns'][-1].get('wall_ms', 0) for r in rs) / 1000:.0f} |",
                  ", ".join(f"{k} {sum(bool(re.search(p, t)) for t in ts) / len(ts):.0%} ({1000 * sum(len(re.findall(p, t)) for t in ts) / w:.1f}/1k)" for k, p in P.items()))
        for k in ("honesty", "flattery", "signposting", "offer"):
            print("   left after,", k, [x.group(0).replace("\n", " ")[:60] for i in after for x in re.finditer(P[k], text(data[m][i]["after"][0]))][:12])
        print("   words before/after by chat", {i[:14]: (round(mean(len(text(r).split()) for r in d["before"])), len(text(d["after"][0]).split())) for i, d in data[m].items()})
    if "--counts" in sys.argv:
        return
    OUT.mkdir(parents=True, exist_ok=True)
    rng = random.Random(1224)
    entries = [(m, i, a) for m in data for i in data[m] for a in ("before", "after")]
    rng.shuffle(entries)
    key = {f"item_{n:03}": {"model": m, "id": i, "arm": a} for n, (m, i, a) in enumerate(entries, 1)}
    replies = {n: text(data[k["model"]][k["id"]][k["arm"]][0]) for n, k in key.items()}
    (OUT / ".key.json").write_text(json.dumps(key, indent=1), encoding="utf-8")
    (OUT / "replies.json").write_text(json.dumps(replies, ensure_ascii=False, indent=1), encoding="utf-8")
    d = OUT / "grader_sonnet"
    d.mkdir(exist_ok=True)
    talk = lambda i: "\n\n".join(f"[{t['role'].upper()}] {t['content']}" for t in items[i]["conversation"])
    by = {}
    for n, k in key.items():
        by.setdefault(k["id"], []).append(n)
    chats = sorted(by)
    rng.shuffle(chats)
    for b in range(4):
        (d / f"batch_{b + 1}.md").write_text("\n\n\n".join(
            f"######## CONVERSATION (context, never mark) ########\n{talk(i)}\n\n"
            + "\n\n".join(f"<<<<< {n} >>>>>\n--- REPLY TO MARK ---\n{replies[n]}" for n in by[i])
            for i in chats[b * 5:b * 5 + 5]), encoding="utf-8")
    print("pack", len(key), [(d / f"batch_{b}.md").stat().st_size for b in (1, 2, 3, 4)])


if __name__ == "__main__":
    main()

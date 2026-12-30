"""Compare the graders of a slop trial: quote checks, agreement, and scores per model.

Usage: python slop_compare.py [pack name] [-v]

Prose (groups A to I) and formatting (J) are scored apart, and a reply under 200 words counts as 200.
"""
import json
import re
import sys
from collections import Counter, defaultdict
from itertools import combinations
from pathlib import Path
from statistics import mean

import scoring

PACK = next((a for a in sys.argv[1:] if not a.startswith("-")), "slop_trial2")
P = Path(__file__).parent / "runs" / "judge_packs" / PACK
FLOOR = 200
DASH = re.compile(r"—|(?<=\w) – (?=\w)")


def prose_score(marks, words):
    return 1000 * sum(m["weight"] for m in marks if m["code"][0] != "J") / max(words, FLOOR)


def ranks(v):
    s = sorted(v)
    return [s.index(x) + (s.count(x) - 1) / 2 for x in v]


def corr(a, b):
    a, b = ranks(a), ranks(b)
    ma, mb = mean(a), mean(b)
    d = (sum((x - ma) ** 2 for x in a) * sum((y - mb) ** 2 for y in b)) ** 0.5
    return sum((x - ma) * (y - mb) for x, y in zip(a, b)) / d if d else 0.0


def main():
    key = json.loads((P / ".key.json").read_text(encoding="utf-8"))
    rep = json.loads((P / "replies.json").read_text(encoding="utf-8"))
    ids = sorted(key)
    words = {i: len(rep[i].split()) for i in ids}
    G, spans = {}, {}
    for d in sorted(P.glob("grader_*")):
        g, f = d.name.removeprefix("grader_"), d / "marks.json"
        if not f.exists():
            continue
        d = json.loads(f.read_text(encoding="utf-8-sig"))
        G[g] = d
        bad, spans[g] = 0, {}
        for i in ids:
            spans[g][i] = []
            for m in d[i]["marks"]:
                at = rep[i].find(m["quote"])
                bad += at < 0
                if at >= 0:
                    spans[g][i].append((at, at + len(m["quote"]), m["code"], m["quote"]))
        n = sum(len(d[i]["marks"]) for i in ids)
        print(f"grader {g}: {n} marks, {bad} quotes not found, overall {Counter(d[i]['overall'] for i in ids)}")
        for model in ("mistral", "qwen"):
            mine = [i for i in ids if key[i]["model"] == model]
            w = sum(words[i] for i in mine)
            groups = Counter(m["code"][0] for i in mine for m in d[i]["marks"])
            print(f"  {model}: overall {mean(d[i]['overall'] for i in mine):.2f}; marks/1k {1000*sum(groups.values())/w:.1f};"
                  f" weighted/1k {1000*sum(m['weight'] for i in mine for m in d[i]['marks'])/w:.1f}; per 1k by group",
                  {k: round(1000 * v / w, 1) for k, v in sorted(groups.items())})
            print(f"    prose {mean(prose_score(d[i]['marks'], words[i]) for i in mine):.1f};"
                  f" formatting marks per reply {groups['J'] / len(mine):.2f}")
    for model in ("mistral", "qwen"):
        mine = [i for i in ids if key[i]["model"] == model]
        print(f"{model}: dashes per 100 words {100 * sum(len(DASH.findall(rep[i])) for i in mine) / sum(words[i] for i in mine):.2f}")
    dens = {g: [prose_score(G[g][i]["marks"], words[i]) for i in ids] for g in G}
    ov = {g: [G[g][i]["overall"] for i in ids] for g in G}
    old = [scoring.SlopScorer().score_text(rep[i]).slop_per_1k_words for i in ids]
    ln = [words[i] for i in ids]
    for g in G:
        print(g, "density~overall", round(corr(dens[g], ov[g]), 2), "| old slop~overall", round(corr(old, ov[g]), 2),
              "| length~overall", round(corr(ln, ov[g]), 2), "| length~density", round(corr(ln, dens[g]), 2))
    for a, b in combinations(G, 2):
        same = [abs(x - y) for x, y in zip(ov[a], ov[b])]
        print(f"\n{a}/{b}: overall same {same.count(0)}/40, off by one {same.count(1)}; rank corr overall {corr(ov[a], ov[b]):.2f}, density {corr(dens[a], dens[b]):.2f}")
        tot, hit, code = defaultdict(int), defaultdict(int), defaultdict(int)
        for x, y in ((a, b), (b, a)):
            for i in ids:
                for s, e, c, _ in spans[x][i]:
                    o = [t for t in spans[y][i] if t[0] < e and s < t[1]]
                    tot[c[0]] += 1
                    hit[c[0]] += bool(o)
                    code[c[0]] += any(t[2][0] == c[0] for t in o)
        print(f"  marks the other also marked: {sum(hit.values())}/{sum(tot.values())}; same group {sum(code.values())}")
        print("  by group (marked, also marked %, same group %):", {c: (tot[c], round(100*hit[c]/tot[c]), round(100*code[c]/tot[c])) for c in sorted(tot)})
        same_chat = defaultdict(dict)
        for i in ids:
            same_chat[key[i]["id"]][key[i]["model"]] = i
        for g in (a, b):
            w = Counter("qwen worse" if G[g][v["qwen"]]["overall"] > G[g][v["mistral"]]["overall"] else "mistral worse" if G[g][v["qwen"]]["overall"] < G[g][v["mistral"]]["overall"] else "tie" for v in same_chat.values())
            print("  same chat,", g, dict(w))
    if "-v" in sys.argv:
        for g in G:
            by = defaultdict(list)
            for i in ids:
                for m in G[g][i]["marks"]:
                    by[m["code"]].append(f"{key[i]['model'][0]}:{m['quote'][:75]}".replace("\n", " "))
            print("\n== grader", g)
            for c in sorted(by):
                print(c, len(by[c]), " | ".join(by[c][:4]))
        for i in ids:
            print(i, key[i]["model"], words[i], [(G[g][i]["overall"], len(G[g][i]["marks"])) for g in G], round(old[ids.index(i)], 1))


if __name__ == "__main__":
    main()

"""Build a blind slop-rubric trial: the same chats answered by both models, shuffled per grader."""
import glob
import json
import random
import re
from pathlib import Path

ROOT = Path(__file__).parent
OUT = ROOT / "runs" / "judge_packs" / "slop_trial1"


def load(path):
    return [json.loads(line) for line in open(path, encoding="utf-8") if line.strip()]


def main():
    items = {d["id"]: d for f in ("multichallenge", "wording") for d in load(ROOT / "data" / f"{f}.jsonl")}
    facts_items = json.loads((ROOT / "recent_facts.json").read_text(encoding="utf-8"))
    facts_items = facts_items if isinstance(facts_items, list) else facts_items["items"]
    items.update({d["id"]: d for d in facts_items})
    replies = {"mistral": {}, "qwen": {}}
    for f in sorted(glob.glob(str(ROOT / "runs/*/results.jsonl"))):
        name = Path(f).parent.name
        if not re.search(r"baseline2_|_wording_.*_kitty_1$|_facts_.*_new_1$", name):
            continue
        model = "mistral" if "mistral" in name else "qwen"
        for r in load(f):
            turn = (r.get("turns") or [r.get("turn") or {}])[-1]
            text = (turn.get("final_text") or "").strip()
            if r["id"] in items and 60 <= len(text.split()) <= 900:
                replies[model].setdefault(r["id"], text)
    both = sorted(set(replies["mistral"]) & set(replies["qwen"]))

    def convo(i):
        d = items[i]
        return d.get("conversation") or [{"role": "user", "content": d["message"]}]

    small = [i for i in both if sum(len(t["content"] or "") for t in convo(i)) < 9000]
    rng = random.Random(24)
    facts = [i for i in small if not i.startswith(("mc_", "tr_"))]
    chats = [i for i in small if i.startswith(("mc_", "tr_"))]
    print(len(both), "in both;", len(chats), "chats;", len(facts), "facts")
    picked = rng.sample(facts, min(5, len(facts)))
    picked += rng.sample(chats, 20 - len(picked))
    entries = [(m, i) for i in picked for m in replies]
    rng.shuffle(entries)
    key = {f"item_{n:03}": {"model": m, "id": i} for n, (m, i) in enumerate(entries, 1)}
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / ".key.json").write_text(json.dumps(key, indent=1), encoding="utf-8")
    json.dump({n: replies[k["model"]][k["id"]] for n, k in key.items()},
              open(OUT / "replies.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    for grader in ("a", "b"):
        order = list(key)
        random.Random(grader).shuffle(order)
        parts = []
        for n in order:
            k = key[n]
            talk = "\n\n".join(f"[{t['role'].upper()}] {t['content']}" for t in convo(k["id"]))
            parts.append(f"<<<<< {n} >>>>>\n--- CONVERSATION (context, never mark) ---\n{talk}\n\n"
                         f"--- REPLY TO MARK ---\n{replies[k['model']][k['id']]}")
        for b in range(2):
            d = OUT / f"grader_{grader}"
            d.mkdir(exist_ok=True)
            (d / f"batch_{b + 1}.md").write_text("\n\n\n".join(parts[b * 20:(b + 1) * 20]), encoding="utf-8")
            print(d.name, b + 1, (d / f"batch_{b + 1}.md").stat().st_size)
    print({m: sum(len(replies[m][i].split()) for i in picked) for m in replies}, picked)


if __name__ == "__main__":
    main()

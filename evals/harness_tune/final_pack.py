"""Blind packs for the final-answer note: habits (pairs) and garbled wording (three per chat).
Judges get only the numbered replies, in a folder outside the repo; the key stays here."""
import glob, json, random, sys
from pathlib import Path
ROOT = Path(__file__).parent; OUT = ROOT / "runs/judge_packs/slop_finalnote2"; OUT.mkdir(parents=True, exist_ok=True)
JUDGE = Path(sys.argv[1]); rng = random.Random(1225)
items = {d["id"]: d for d in map(json.loads, open(ROOT / "data/wording.jsonl", encoding="utf-8"))}
def load(p):
    return {r["id"]: (r["turns"][-1].get("final_text") or "").strip() for f in glob.glob(str(ROOT / "runs" / p / "results.jsonl")) for r in map(json.loads, open(f, encoding="utf-8"))}
talk = lambda i: "\n\n".join(f"[{t['role'].upper()}] {t['content']}" for t in items[i]["conversation"])
q = {**load("*_finalnote_qwen_1"), **load("*_finalnote_qwen_2")}
sets = {"set_a": (load("*_finalnote_mistral_1"), [load("*_wording_mistral_kitty_1")], talk, 4),
        "set_b": (load("*_finalnote_qwen_2"), [load("*_wording_qwen_kitty_1")], talk, 4),
        "set_c": (q, [load(f"*_wording_qwen_kitty_{n}") for n in (1, 2)], lambda i: "[USER] " + items[i]["conversation"][-1]["content"], 6)}
for name, (after, befores, ctx, nb) in sets.items():
    chats = sorted(after); rng.shuffle(chats)
    entries = [(i, a, r[i]) for i in chats for a, r in [("after", after)] + [("before", b) for b in befores]]
    order = list(range(1, len(entries) + 1)); rng.shuffle(order)
    key, by = {}, {}
    for n, (i, a, t) in zip(order, entries):
        key[f"item_{n:03}"] = {"id": i, "arm": a, "text": t}; by.setdefault(i, []).append(f"item_{n:03}")
    (OUT / f".{name}.key.json").write_text(json.dumps(key, ensure_ascii=False, indent=1), encoding="utf-8")
    d = JUDGE / name; d.mkdir(parents=True, exist_ok=True); step = -(-len(chats) // nb)
    for b in range(nb):
        (d / f"batch_{b+1}.md").write_text("\n\n\n".join(f"######## CONVERSATION (context) ########\n{ctx(i)}\n\n" + "\n\n".join(f"<<<<< {n} >>>>>\n--- REPLY ---\n{key[n]['text']}" for n in sorted(by[i])) for i in chats[b*step:(b+1)*step]), encoding="utf-8")
    print(name, len(chats), len(key), "empty", sum(not k["text"] for k in key.values()), [(d / f"batch_{b+1}.md").stat().st_size for b in range(nb)])

"""Blind pack, three Mistral replies per chat: no note, the first note, the second."""
import json, random, sys
from pathlib import Path
sys.argv = [sys.argv[0], sys.argv[1]]
ROOT = Path(__file__).parent; import glob
OUT = ROOT / "runs/judge_packs/slop_finalnote3"; OUT.mkdir(parents=True, exist_ok=True); d = Path(sys.argv[1]); d.mkdir(parents=True, exist_ok=True)
items = {x["id"]: x for x in map(json.loads, open(ROOT / "data/wording.jsonl", encoding="utf-8"))}
load = lambda p: {r["id"]: (r["turns"][-1].get("final_text") or "").strip() for f in glob.glob(str(ROOT / "runs" / p / "results.jsonl")) for r in map(json.loads, open(f, encoding="utf-8"))}
arms = {"none": load("*_wording_mistral_kitty_2"), "note1": load("*_finalnote_mistral_1"), "note2": load("*_finalnote2_mistral_1")}
rng = random.Random(1226); chats = sorted(arms["note2"]); rng.shuffle(chats)
e = [(i, a) for i in chats for a in arms]; order = list(range(1, len(e) + 1)); rng.shuffle(order); key, by = {}, {}
for n, (i, a) in zip(order, e):
    key[f"item_{n:03}"] = {"id": i, "arm": a, "text": arms[a][i]}; by.setdefault(i, []).append(f"item_{n:03}")
(OUT / ".key.json").write_text(json.dumps(key, ensure_ascii=False, indent=1), encoding="utf-8")
for b in range(4):
    (d / f"batch_{b+1}.md").write_text("\n\n\n".join("######## CONVERSATION (context) ########\n" + "\n\n".join(f"[{t['role'].upper()}] {t['content']}" for t in items[i]["conversation"]) + "\n\n" + "\n\n".join(f"<<<<< {n} >>>>>\n--- REPLY ---\n{key[n]['text']}" for n in sorted(by[i])) for i in chats[b*5:b*5+5]), encoding="utf-8")
for a, t in arms.items(): print(a, "words %.0f" % (sum(len(t[i].split()) for i in chats) / len(chats)), "empty", sum(not t[i] for i in chats))

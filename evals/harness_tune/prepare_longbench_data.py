"""Build `data/longbench_data.jsonl`: LongBench v2 for the data-file hint.

33 of the original 40 questions (seven dropped: their key or wording is doubtful) and 20
unused ones about a data file, whose keys were confirmed by computing the answer from the
file. Questions whose file holds two records that disagree were left out.
"""

import json
from pathlib import Path

DATA = Path(__file__).resolve().parent / "data"
DOUBTFUL = {
    "6719bc01bb02136c067d43fa",  # the file's two records give different winners
    "66f6b623bb02136c067c2646",  # keyed "accidental fall"; the document reports suicide alleged
    "66f590fa821e116aacb33f35",  # another option nearly quotes the paper
    "66f9625fbb02136c067c5456",  # the guide's next step is not among the options
    "67189156bb02136c067d3b8d",  # the user asks for easy-care plants; keyed otherwise
    "66ec4370821e116aacb1c905",  # the guide supports three of the options
    "6703bed0bb02136c067cd381",  # a matter of opinion
}
NEW = {
    "game": "671b3cab 671b2c67 671b17d5 671b3d1b 671b3e0c 671b2c05 671b170c 671b2b57 671b080a",
    "table": "66f2a59d 66f2b5ec 66f2a46d",
    "graph": "67285e1d 67249705 672494e5 6724938f 6724c1d4 67237d8e 672861af 6724c4aa",
}


def main() -> None:
    rows = [json.loads(x) for x in (DATA / "longbench_v2.jsonl").open(encoding="utf-8")]
    kept = [r | {"group": "original"} for r in rows if r["source_id"] not in DOUBTFUL]
    assert len(kept) == len(rows) - len(DOUBTFUL)
    raw = json.loads((DATA / "raw" / "longbench_v2.json").read_text(encoding="utf-8"))
    for group, prefixes in NEW.items():
        for prefix in prefixes.split():
            (item,) = [x for x in raw if x["_id"].startswith(prefix)]
            item_id = f"lb2_{item['_id']}"
            assert item_id not in {r["id"] for r in kept}
            folder = DATA / "docs" / item_id
            folder.mkdir(parents=True, exist_ok=True)
            name = {"game": "game_log.json", "table": "table.csv", "graph": "knowledge_graph.json"}[group]
            (folder / name).write_text(item["context"], encoding="utf-8", newline="\n")
            kept.append(
                {
                    "id": item_id,
                    "source_id": item["_id"],
                    "suite": "longbench_v2",
                    "group": group,
                    "domain": item["domain"],
                    "sub_domain": item["sub_domain"],
                    "difficulty": item["difficulty"],
                    "length": item["length"],
                    "word_count": len(item["context"].split()),
                    "question": item["question"],
                    "choices": {c: item[f"choice_{c}"] for c in "ABCD"},
                    "answer": item["answer"].strip().upper(),
                    "docs_dir": f"docs/{item_id}",
                    "files": [name],
                }
            )
    out = DATA / "longbench_data.jsonl"
    out.write_text("".join(json.dumps(r, ensure_ascii=False) + "\n" for r in kept), encoding="utf-8")
    print(f"{len(kept)} questions, {len(kept) - 33} new -> {out}")


if __name__ == "__main__":
    main()

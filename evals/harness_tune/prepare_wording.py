"""Builds data/wording.jsonl, the chats for the two prompt wordings on trial
(TUNING_PLAN.md, 4): 15 MultiChallenge chats on earlier details and 15 on editing, none of
them among the 40 in the multichallenge suite, and the 10 in wording_traps.json, where the
earlier detail should not come up or the change should not spread.

The 15 editing chats left over are for a last check of the wording that wins; their ids are
in data/wording_held_back.json. Do not look at how a model does on them before then.
"""

from __future__ import annotations

import json
import random
from typing import Any

import pyarrow.parquet as pq

from prepare_benchmarks import DATA_DIR, HERE, RAW_DIR, write_jsonl

AXES = ("INFERENCE_MEMORY", "RELIABLE_VERSION_EDITING")
PER_AXIS = 15


def main() -> None:
    used = {
        json.loads(line)["source_id"]
        for line in (DATA_DIR / "multichallenge.jsonl").read_text(encoding="utf-8").splitlines()
    }
    rows = pq.read_table(RAW_DIR / "multichallenge.parquet").to_pylist()
    rng = random.Random(2026)
    items: list[dict[str, Any]] = []
    held_back: list[str] = []
    for axis in AXES:
        pool = sorted(
            (r for r in rows if r["axis"] == axis and r["question_id"] not in used),
            key=lambda r: r["question_id"],
        )
        rng.shuffle(pool)
        for row in pool[:PER_AXIS]:
            items.append(
                {
                    "id": f"mc_{row['question_id']}",
                    "source_id": row["question_id"],
                    "axis": axis,
                    "conversation": [
                        {"role": role, "content": content}
                        for role, content in zip(
                            row["conversation"]["role"], row["conversation"]["content"], strict=True
                        )
                    ],
                    "target_question": row["target_question"],
                    "pass_criteria": str(row["pass_criteria"]).strip().upper(),
                }
            )
        if axis == "RELIABLE_VERSION_EDITING":
            held_back = [r["question_id"] for r in pool[PER_AXIS:]]
    items += json.loads((HERE / "wording_traps.json").read_text(encoding="utf-8"))
    write_jsonl(DATA_DIR / "wording.jsonl", items)
    (DATA_DIR / "wording_held_back.json").write_text(json.dumps(held_back, indent=1), encoding="utf-8")
    print(f"{len(items)} chats, {len(held_back)} held back")


if __name__ == "__main__":
    main()

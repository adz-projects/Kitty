"""Average tool calls and thinking tokens per item: `python stats.py <run_dir>...`

The engine stores each call's output tokens but not how many were thinking, so a chat's
output tokens are split by the share of its characters that were thinking (an estimate).
Work a chat hands to specialists counts towards it."""

from __future__ import annotations

import collections
import json
import sqlite3
import sys
from pathlib import Path
from statistics import mean, median

from isolated import ENGINE_DIR


def main() -> None:
    db = sqlite3.connect(f"file:{(ENGINE_DIR / 'bigtiny.db').as_posix()}?mode=ro", uri=True)
    for run in map(Path, sys.argv[1:]):
        suites: dict[str, list[tuple[float, ...]]] = collections.defaultdict(list)
        missing = 0
        for line in (run / "results.jsonl").read_text(encoding="utf-8").splitlines():
            row = json.loads(line)
            if "error" in row:
                missing += 1
                continue
            sid = row["session_id"]
            out, cost = db.execute(
                "select sum(completion_tokens), sum(cost_usd) from llm_usage"
                " where session_id in (select id from sessions where ? in (id, parent_session_id)) and provider_id<>'ht-replay'", (sid,)
            ).fetchone()
            thought, other = db.execute(
                "select sum(length(coalesce(reasoning,''))),"
                " sum(length(coalesce(content,''))+length(coalesce(tool_calls,'')))"
                " from messages where session_id in (select id from sessions where ? in (id, parent_session_id)) and role='assistant'"
                " and coalesce(provider_id,'')<>'ht-replay'", (sid,)
            ).fetchone()
            tools, failed = db.execute(
                "select count(*), sum(tool_failed) from messages where session_id in (select id from sessions where ? in (id, parent_session_id)) and role='tool'", (sid,)
            ).fetchone()
            turns = row.get("turns") or [row["turn"]]
            share = (thought or 0) / max(1, (thought or 0) + (other or 0))
            seconds = sum(t["wall_secs"] for t in turns)
            suites[row["suite"]].append(
                (tools, failed or 0, (out or 0) * share, out or 0, seconds, cost or 0, len(turns))
            )
        everything = [r for rows in suites.values() for r in rows]
        print(f"\n{run.name}  ({missing} did not run)")
        print(f"{'suite':16}{'n':>4}{'tools':>8}{'failed':>8}{'thought':>9}{'median':>8}{'output':>8}{'secs':>8}{'cost $':>8}")
        for name, rows in [*suites.items(), ("ALL", everything)]:
            col = list(zip(*rows))
            print(
                f"{name:16}{len(rows):4}{mean(col[0]):8.1f}{sum(col[1]):8}{mean(col[2]):9.0f}"
                f"{median(col[2]):8.0f}{mean(col[3]):8.0f}{mean(col[4]):8.1f}{sum(col[5]):8.2f}"
            )


if __name__ == "__main__":
    main()

"""One research prompt, several runs, on the engine `KITTY_HARNESS_BIN` names: the trial of
the notes after the 6th and 10th search and before the answer (`agent/web_budget.rs`).

    python search_notes_ab.py <case.json> <run_dir> <runs> [concurrency]

`case.json` holds `message` and `persona` (the chat's own system prompt). Each run's whole
conversation, tool results included, is copied out of the engine's database afterwards."""

import concurrent.futures
import contextlib
import json
import os
import sqlite3
import sys
from pathlib import Path

from bigtiny_client import BigTinyClient
from isolated import engine, kitty_brave_key
from runner import _turn_summary

MODEL = "mistralai/mistral-5-nano"


def main() -> None:
    case = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
    run_dir = Path(sys.argv[2]).resolve()
    runs, workers = int(sys.argv[3]), int(sys.argv[4]) if len(sys.argv) > 4 else 2
    env = Path(__file__).with_name(".env")
    for line in env.read_text(encoding="utf-8").splitlines():
        k, _, v = line.partition("=")
        if v and not k.startswith("#"):
            os.environ.setdefault(k.strip(), v.strip().strip('"'))
    data = run_dir / "engine"
    brave = kitty_brave_key()
    print("brave key:", bool(brave))
    with engine(data) as handshake:
        client = BigTinyClient.connect(handshake_path=handshake, key_file=data / "app_key")
        provider = client.ensure_openrouter_provider(model=MODEL)
        parity = client.ensure_kitty_parity(brave_key=brave)
        if parity["errors"]:
            raise SystemExit(parity["errors"])

        def one(n: int) -> None:
            c = BigTinyClient(client.base_url, client.api_key, timeout_secs=900)
            cwd = run_dir / f"work{n}"
            cwd.mkdir(parents=True, exist_ok=True)
            sid = c.create_session(provider=provider, model=MODEL, cwd=cwd, name=f"notes {n}")
            c.patch_session_config(
                sid,
                {"memory_off": True, "thinking_effort": "high", "persona_override": case["persona"]},
            )
            turn = c.send_turn(sid, case["message"], timeout_secs=900)
            row = {"n": n, "session_id": sid, **_turn_summary(turn)}
            (run_dir / f"run{n}.json").write_text(json.dumps(row, indent=1), encoding="utf-8")
            print(f"run {n}: {turn.wall_secs:.0f}s, {len(turn.tool_calls)} calls, error={turn.error}", flush=True)

        with concurrent.futures.ThreadPoolExecutor(workers) as pool:
            list(pool.map(one, range(1, runs + 1)))
    with contextlib.closing(sqlite3.connect(data / "bigtiny.db")) as db:
        db.row_factory = sqlite3.Row
        for f in run_dir.glob("run*.json"):
            row = json.loads(f.read_text(encoding="utf-8"))
            for key, table in (("messages", "messages"), ("llm", "llm_usage")):
                q = f"select * from {table} where session_id=? order by rowid"
                row[key] = [dict(r) for r in db.execute(q, (row["session_id"],))]
            f.write_text(json.dumps(row, indent=1), encoding="utf-8")


main()

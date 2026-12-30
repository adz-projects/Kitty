"""The document-index trial: `doc_open`/`doc_find`/`doc_read` and saved long pages, off and on,
on the build `KITTY_HARNESS_BIN` names.

    python doc_index_ab.py <run_dir> <off|on> <runs> [workers] [case ...]

No Brave key is given: the questions carry their own addresses."""

import concurrent.futures
import contextlib
import json
import os
import sqlite3
import subprocess
import sys
from pathlib import Path

import bigtiny_client
from bigtiny_client import BigTinyClient
from doc_index_cases import CASES
from isolated import ENGINE_EXE, engine
from runner import _turn_summary

MODEL = "mistralai/mistral-5-nano"


def main() -> None:
    run_dir, arm, runs = Path(sys.argv[1]).resolve() / sys.argv[2], sys.argv[2], int(sys.argv[3])
    workers = int(sys.argv[4]) if len(sys.argv) > 4 else 3
    cases = sys.argv[5:] or list(CASES)
    env = Path(__file__).with_name(".env")
    for line in env.read_text(encoding="utf-8").splitlines():
        k, _, v = line.partition("=")
        if v and not k.startswith("#"):
            os.environ.setdefault(k.strip(), v.strip().strip('"'))
    os.environ.pop("BRAVE_API_KEY", None)
    specs = bigtiny_client.kitty_builtin_mcp_specs

    def with_switch(**kw):
        out = specs(**kw)
        for s in out:
            if s["name"] == "kitty-tools" and arm == "on":
                s["env"] = {**(s.get("env") or {}), "KITTY_DOCINDEX_ENABLED": "1"}
        return out

    bigtiny_client.kitty_builtin_mcp_specs = with_switch
    # The engine takes port 8080 unless told; the two arms run side by side.
    popen = subprocess.Popen

    def on_own_port(argv, *a, **kw):
        if arm == "on" and argv == [str(ENGINE_EXE)]:
            argv = [*argv, "--port", "8097"]
        return popen(argv, *a, **kw)

    subprocess.Popen = on_own_port
    persona = json.loads((Path(__file__).parent / "runs/search_notes/case.json").read_text(encoding="utf-8"))["persona"]
    data = run_dir / "engine"
    with engine(data) as handshake:
        client = BigTinyClient.connect(handshake_path=handshake, key_file=data / "app_key")
        provider = client.ensure_openrouter_provider(model=MODEL)
        parity = client.ensure_kitty_parity(brave_key=None)
        if parity["errors"]:
            raise SystemExit(parity["errors"])

        def one(job: tuple[int, str]) -> None:
            n, case = job
            c = BigTinyClient(client.base_url, client.api_key, timeout_secs=900)
            cwd = run_dir / f"work-{case}-{n}"
            cwd.mkdir(parents=True, exist_ok=True)
            sid = c.create_session(provider=provider, model=MODEL, cwd=cwd, name=f"{case} {n}")
            c.patch_session_config(sid, {"memory_off": True, "thinking_effort": "high", "persona_override": persona})
            turn = c.send_turn(sid, CASES[case]["message"], timeout_secs=900)
            row = {"n": n, "case": case, "arm": arm, "session_id": sid, **_turn_summary(turn)}
            (run_dir / f"{case}-{n}.json").write_text(json.dumps(row, indent=1), encoding="utf-8")
            print(f"{arm} {case} {n}: {turn.wall_secs:.0f}s, {len(turn.tool_calls)} calls, error={turn.error}", flush=True)

        jobs = [(n, case) for n in range(1, runs + 1) for case in cases]
        with concurrent.futures.ThreadPoolExecutor(workers) as pool:
            list(pool.map(one, jobs))
    with contextlib.closing(sqlite3.connect(data / "bigtiny.db")) as db:
        db.row_factory = sqlite3.Row
        for f in run_dir.glob("*-*.json"):
            row = json.loads(f.read_text(encoding="utf-8"))
            for key, table in (("messages", "messages"), ("llm", "llm_usage")):
                q = f"select * from {table} where session_id=? order by rowid"
                row[key] = [dict(r) for r in db.execute(q, (row["session_id"],))]
            f.write_text(json.dumps(row, indent=1), encoding="utf-8")


main()

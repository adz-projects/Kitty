"""What the Harness sends an engine for a cartridge run, recorded without one.

Runs the Harness's own `trainer.runner.CartridgeRunner.run` with a client that
talks to no engine: it records every session it is asked to create, every
config patch and every message, and answers each turn with "reply N" (N
counting from 1 across the run). The engine's conformance test
(`BigTinyV2/daemon/tests/cartridge_conformance.rs`) runs the same cases
through the cartridge runner against a model that answers the same way, and
compares what each stage sent.

    python scripts/harness_conformance.py --harness ..\\Harness < cases.json

`cases.json` is a list of `{"name", "cartridge", "mode", "prompt"}`, where
`mode` is the Harness's mode override (`direct` for a one-turn run) or null,
and `prompt` is exactly what the Harness passed to `run`. The output is
`{name: [call, ...]}` with calls in order:

    {"op": "create", "session": "s1", "body": {...}}          POST /api/chat/
    {"op": "patch", "session": "s1", "patch": {...}}          PATCH /api/chat/{id}/config
    {"op": "send", "session": "s1", "message": "...",         POST /api/chat/{id}/send
     "max_tool_calls": 16, "auto_approve": [...], "timeout_secs": 600}

Provider "mock", model "gpt-test" and thinking effort "high" (the Harness's
`.env` for every scored run) stand in for the Harness's configuration.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any

PROVIDER = "mock"
MODEL = "gpt-test"
EFFORT = "high"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--harness", type=Path, required=True)
    args = parser.parse_args()
    harness = args.harness.resolve()
    sys.path.insert(0, str(harness))

    from trainer.bigtiny import BigTinyClient, TurnResult  # noqa: PLC0415
    from trainer.cartridge import load_cartridge  # noqa: PLC0415
    from trainer.runner import CartridgeRunner  # noqa: PLC0415

    class Response:
        def __init__(self, body: Any) -> None:
            self.status_code = 200
            self._body = body
            self.content = json.dumps(body).encode()
            self.text = self.content.decode()

        def json(self) -> Any:
            return self._body

    class Http:
        """Stands in for httpx: only the calls session setup makes."""

        def __init__(self, calls: list[dict[str, Any]]) -> None:
            self.calls = calls
            self.sessions = 0

        def post(self, path: str, json: dict[str, Any]) -> Response:  # noqa: A002
            if path != "/api/chat/":
                raise AssertionError(f"unexpected POST {path}")
            self.sessions += 1
            sid = f"s{self.sessions}"
            self.calls.append({"op": "create", "session": sid, "body": json})
            return Response({"session_id": sid})

        def patch(self, path: str, json: dict[str, Any]) -> Response:  # noqa: A002
            sid = path.split("/")[3]
            self.calls.append({"op": "patch", "session": sid, "patch": json})
            return Response({"ok": True})

        def close(self) -> None:
            pass

    class Recorder(BigTinyClient):
        # The real create_session and patch_session_config run unchanged, over
        # the recording Http.
        def __init__(self) -> None:  # noqa: D107
            self.calls: list[dict[str, Any]] = []
            self._http = Http(self.calls)
            self.replies = 0

        def resolve_provider_id(self, spec: str, cfg: Any = None) -> str:
            return spec

        def get_session(self, session_id: str) -> dict[str, Any]:
            return {}

        def send_turn(
            self,
            session_id: str,
            message: str,
            *,
            auto_approve_tools: set[str] | None = None,
            max_tool_calls: int | None = None,
            timeout_secs: float = 300.0,
        ) -> TurnResult:
            self.replies += 1
            self.calls.append(
                {
                    "op": "send",
                    "session": session_id,
                    "message": message,
                    "max_tool_calls": max_tool_calls,
                    "auto_approve": sorted(auto_approve_tools or []),
                    "timeout_secs": timeout_secs,
                }
            )
            return TurnResult(session_id=session_id, text=f"reply {self.replies}", reasoning="")

    cfg = SimpleNamespace(
        bigtiny_provider=PROVIDER,
        bigtiny_model=MODEL,
        bigtiny_thinking_effort=EFFORT,
    )
    cases = json.loads(sys.stdin.read())
    out: dict[str, list[dict[str, Any]]] = {}
    # The runner prints its progress; keep stdout for the result.
    stdout, sys.stdout = sys.stdout, sys.stderr
    for case in cases:
        client = Recorder()
        cartridge = load_cartridge(harness / "cartridges" / case["cartridge"])
        CartridgeRunner(client, cfg).run(  # type: ignore[arg-type]
            cartridge,
            case["prompt"],
            task_id=case["name"],
            mode_override=case.get("mode"),
        )
        out[case["name"]] = client.calls
    sys.stdout = stdout
    sys.stdout.reconfigure(encoding="utf-8")  # type: ignore[union-attr]
    json.dump(out, sys.stdout, ensure_ascii=False)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

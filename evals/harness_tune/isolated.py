"""What a run needs that is not Kitty's live engine: an engine of its own, a stand-in
provider that replays a dataset's assistant turns, Kitty's Brave key, and clean
copies of the documents."""

from __future__ import annotations

import contextlib
import ctypes
import json
import os
import re
import sqlite3
import subprocess
import sys
import textwrap
import threading
import time
from collections.abc import Iterator
from ctypes import wintypes
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import requests

from bigtiny_client import BINARIES_DIR

HERE = Path(__file__).resolve().parent
ENGINE_EXE = BINARIES_DIR / "bigtiny2-daemon-x86_64-pc-windows-msvc.exe"
ENGINE_DIR = HERE / "engine"


# ---------------------------------------------------------------------------
# An engine of the harness's own
# ---------------------------------------------------------------------------


@contextlib.contextmanager
def engine(data_dir: Path = ENGINE_DIR) -> Iterator[Path]:
    """Run the repo's engine on its own data folder, and end it afterwards. Yields the
    handshake file's path. Kitty's engine, chats and quotas are not involved.

    The data folder is always passed: started bare, the engine opens the live data."""
    data_dir.mkdir(parents=True, exist_ok=True)
    handshake = data_dir / "daemon.json"
    handshake.unlink(missing_ok=True)
    # The model can run shell commands, which inherit this environment.
    env = {k: v for k, v in os.environ.items() if not re.search(r"(?i)api_?key|token|secret", k)}
    env["BIGTINYV2_DATA_DIR"] = str(data_dir)
    env["BIGTINYV2_IDLE_EXIT_MINS"] = "30"
    with (data_dir / "stdout.log").open("ab") as log:
        proc = subprocess.Popen(
            [str(ENGINE_EXE)], env=env, cwd=data_dir, stdout=log, stderr=log, stdin=subprocess.DEVNULL
        )
    try:
        deadline = time.monotonic() + 60
        while True:
            if proc.poll() is not None:
                raise RuntimeError(f"The engine exited at start-up; see {data_dir}")
            with contextlib.suppress(OSError, ValueError, KeyError, requests.RequestException):
                info = json.loads(handshake.read_text(encoding="utf-8"))
                url = f"http://{info['host']}:{info['port']}/api/health"
                if info["pid"] == proc.pid and requests.get(url, timeout=2).ok:
                    break
            if time.monotonic() > deadline:
                raise RuntimeError("The engine did not answer within 60 seconds")
            time.sleep(0.3)
        yield handshake
    finally:
        proc.terminate()
        proc.wait(timeout=30)
        forget_web_keys(data_dir)


def forget_web_keys(data_dir: Path) -> None:
    """Take the search server's keys back out of a stopped engine's database, which keeps
    a server's environment as plain text. Every run registers the server afresh."""
    path = data_dir / "bigtiny.db"
    if not path.exists():
        return
    with contextlib.closing(sqlite3.connect(path, isolation_level=None)) as db:
        db.execute("PRAGMA secure_delete = ON")
        db.execute("UPDATE mcp_servers SET env = '{}' WHERE name = 'kitty-web'")
        db.execute("VACUUM")
        db.execute("PRAGMA wal_checkpoint(TRUNCATE)")


# ---------------------------------------------------------------------------
# Replaying a dataset's assistant turns
# ---------------------------------------------------------------------------


class ReplayProvider:
    """An OpenAI-compatible server on localhost that answers the n-th user message of a
    chat with the n-th assistant turn it was given. The chat is told apart by its model
    name, so the history is made by the engine itself, exactly as a real chat's is."""

    def __init__(self) -> None:
        self.replies: dict[str, list[str]] = {}
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                turn = sum(1 for m in body["messages"] if m["role"] == "user")
                replies = owner.replies.get(body["model"], [])
                if not 1 <= turn <= len(replies):
                    self.send_error(400, f"no reply {turn} for {body['model']}")
                    return
                base = {"id": "replay", "object": "chat.completion.chunk", "model": body["model"]}
                delta = {"role": "assistant", "content": replies[turn - 1]}
                usage = {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                chunks = [
                    {**base, "choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
                    {**base, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": usage},
                ]
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream; charset=utf-8")
                self.end_headers()
                for chunk in chunks:
                    self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
                self.wfile.write(b"data: [DONE]\n\n")

            def log_message(self, *args: Any) -> None:
                pass

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base_url = f"http://127.0.0.1:{self._server.server_port}/v1"
        threading.Thread(target=self._server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self._server.shutdown()


# ---------------------------------------------------------------------------
# Kitty's Brave key
# ---------------------------------------------------------------------------


class _Credential(ctypes.Structure):
    _fields_ = [
        ("Flags", wintypes.DWORD),
        ("Type", wintypes.DWORD),
        ("TargetName", wintypes.LPWSTR),
        ("Comment", wintypes.LPWSTR),
        ("LastWritten", wintypes.FILETIME),
        ("CredentialBlobSize", wintypes.DWORD),
        ("CredentialBlob", ctypes.POINTER(ctypes.c_ubyte)),
        ("Persist", wintypes.DWORD),
        ("AttributeCount", wintypes.DWORD),
        ("Attributes", ctypes.c_void_p),
        ("TargetAlias", wintypes.LPWSTR),
        ("UserName", wintypes.LPWSTR),
    ]


def kitty_brave_key() -> str | None:
    """The Brave key saved in Kitty's Settings, from the Windows Credential Manager.
    Held in memory only: never print it or write it to a run."""
    if sys.platform != "win32":
        return None
    api = ctypes.WinDLL("advapi32", use_last_error=True)
    found = ctypes.POINTER(_Credential)()
    # The `keyring` crate names an entry "<account>.<service>"; type 1 is generic.
    if not api.CredReadW("brave-mcp-search.kitty", 1, 0, ctypes.byref(found)):
        return None
    try:
        blob = ctypes.string_at(found.contents.CredentialBlob, found.contents.CredentialBlobSize)
    finally:
        api.CredFree(found)
    return blob.decode("utf-16-le" if b"\0" in blob else "utf-8").strip() or None


# ---------------------------------------------------------------------------
# Documents
# ---------------------------------------------------------------------------


def clean_document(name: str, text: str) -> tuple[str, str]:
    """`(name, text)` as a person would have the document. The dataset keeps some as raw
    JSON under a .txt name: a novel on one line, or a chat history whose ids say which
    sessions hold the answer."""
    try:
        data = json.loads(text)
    except ValueError:
        return name, text
    if isinstance(data, dict) and set(data) == {"doc"}:
        lines = (textwrap.wrap(line, 300) or [""] for line in data["doc"].splitlines())
        return name, "\n".join(part for group in lines for part in group)
    if isinstance(data, dict) and "haystack_sessions" in data:
        parts = []
        sessions = zip(data["haystack_dates"], data["haystack_sessions"], strict=True)
        for n, (date, turns) in enumerate(sessions, 1):
            parts.append(f"## Conversation {n} ({date})")
            parts += [f"{t['role'].capitalize()}: {t['content']}" for t in turns]
        return name, "\n\n".join(parts)
    if isinstance(data, list) and all(isinstance(pair, list) for pair in data):
        parts = []
        for n, pair in enumerate(data, 1):
            parts.append(f"### Example {n}")
            parts += [f"{t['role'].capitalize()}: {t['content']}" for t in pair]
        return name, "\n\n".join(parts)
    return f"{Path(name).stem}.json", text


def stage_documents(source: Path, files: list[str], dest: Path) -> list[str]:
    """Copy just the dataset's own files, cleaned, into a run's folder."""
    dest.mkdir(parents=True, exist_ok=True)
    names = []
    for file in files:
        name, text = clean_document(file, (source / file).read_text(encoding="utf-8"))
        (dest / name).write_text(text, encoding="utf-8", newline="\n")
        names.append(name)
    return names

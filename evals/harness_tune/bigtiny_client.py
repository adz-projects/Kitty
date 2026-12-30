"""Thin client for driving BigTiny V2/V3 sessions over HTTP + SSE with full Kitty parity.

Follows `BigTinyV2/API.md` (api_version >= 3) and mirrors Kitty's own setup
(`src-tauri/src/bigtiny/mcp.rs`, `sessions.rs`, `kitty_specialists.rs`,
`approvals.rs`, `lifecycle/app_events.rs`, `config/providers/mod.rs`), leaving
`pathway` and `memorabilia` off as requested:

- Finds the engine by its handshake file: a run's own (`isolated.engine`) or a
  running daemon's, `%APPDATA%/BigTinyV2/daemon.json`
  (or `~/.bigtiny-v2/daemon.json`, or an explicit `--base-url`).
- Registers a dedicated `kitty-harness-tune` app once and caches its key
  in `evals/harness_tune/.harness_tune_key` (gitignored), unless
  `BIGTINY_API_KEY` is provided.
- `ensure_kitty_parity()` upserts Kitty's MCP servers (`plan`, `specialists`,
  `tidy`, `schedule`, `ssh`, `kitty-wasm`, `kitty-tools`, `kitty-web`, with
  `pathway` and `memorabilia` disabled), applies Kitty's server-side approval
  policy (`PUT /api/apps/me/approval-policy`), and disables the built-in
  specialists Kitty retires (`extractor`, `analyst`).
- Creates sessions in `mode="agentic"` with a real `cwd` and Kitty's exact
  `DEFAULT_SYSTEM_PROMPT + OUTPUTS_INSTRUCTION` as `persona_override`.
"""

from __future__ import annotations

import json
import os
import re
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import requests

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent.parent
# `KITTY_HARNESS_BIN` names a folder holding a trial build, laid out the same way.
BINARIES_DIR = Path(
    os.environ.get("KITTY_HARNESS_BIN") or REPO_ROOT / "src-tauri" / "binaries"
).resolve()
RESOURCES_DIR = REPO_ROOT / "src-tauri" / "resources"
DEFAULT_KEY_FILE = HERE / ".harness_tune_key"
APP_ID = "kitty-harness-tune"
APP_DISPLAY_NAME = "Kitty Harness Tune"
DEFAULT_CONTEXT_LENGTH = 262_144  # 256k tokens, mirroring a local setup

# `DEFAULT_SYSTEM_PROMPT` + `OUTPUTS_INSTRUCTION`, verbatim from
# `src-tauri/src/config/providers/mod.rs` (a test compares them).
KITTY_DEFAULT_SYSTEM_PROMPT = (
    "You are a capable, direct agentic assistant. You have filesystem and shell tools "
    "scoped to this conversation's own working directory. Use tools proactively rather "
    "than describing what you would do \u2014 take the action. When you create or save a "
    "file, use a relative path inside the working directory rather than an absolute "
    "path elsewhere. Be direct about assumptions and uncertainty rather than glossing "
    "over them, and prefer verifiable action (running a command, reading a file) over "
    "speculation.\n\n"
    "Answer in the chat. When the user asks you to write, draft, revise or summarize "
    "something (an email, a memo, a post, a plan, a report), put the full text in your "
    "reply, every time it changes; do not put it in a file instead. Create a file for the "
    "user only when they directly ask for one: they say to save, export or download "
    "something, ask for a file or a format such as Word, Excel or PDF, or ask you to change "
    "a file they gave you. If a file might help and they did not ask, offer it in one "
    "sentence and wait. Files they asked for go in the `outputs/` folder inside the working "
    "directory (create it if it does not exist). Working files you need along the way "
    "(scripts, scratch notes, caches, intermediate data) stay outside it."
)

# As Kitty shipped until December 2026 and as baseline 1 ran.
BASELINE_1_SYSTEM_PROMPT = (
    "You are a capable, direct agentic assistant. You have filesystem and shell tools "
    "scoped to this conversation's own working directory. Use tools proactively rather "
    "than describing what you would do — take the action. When you create or save a "
    "file, use a relative path inside the working directory rather than an absolute "
    "path elsewhere. Be direct about assumptions and uncertainty rather than glossing "
    "over them, and prefer verifiable action (running a command, reading a file, "
    "writing output) over speculation.\n\n"
    "Files the user asked you to produce — a document, a report, a dataset, a folder "
    "of downloads — go in the `outputs/` folder inside the working directory (create "
    "it if it does not exist). Working files you make along the way — scripts, scratch "
    "notes, caches, intermediate data — stay outside it. Only put something in "
    "`outputs/` if the user asked for it."
)

# On trial (TUNING_PLAN.md, 1): goes between the default prompt and the outputs instruction.
ACT_ON_EARLIER = (
    "Treat the whole conversation as context for each answer. When something the user said "
    "earlier changes what a good answer looks like, let the answer reflect it, even if they "
    "only mentioned it in passing. When you revise earlier work, carry the change through "
    "everything it affects and keep what they have already asked for. If two requests pull "
    "against each other, pick one and say which in a few words."
)
# On trial (TUNING_PLAN.md, 4): its two halves apart, the second in new words.
EARLIER_DETAILS = (
    "Treat the whole conversation as context for each answer. When something the user said "
    "earlier changes what a good answer looks like, let the answer reflect it, even if they "
    "only mentioned it in passing."
)
REVISIONS = (
    "When a change affects other parts of something you wrote, make those changes in the new "
    "version instead of suggesting them. Leave everything else as it was."
)
# On trial (slop): against signposting, flattery and announced honesty. The
# default prompt's "Be direct about assumptions..." clause is replaced too (_SAY_ASSUMED).
FOCUSED = (
    "Start with the answer or the work itself, and stop when it is done. The reader doesn't "
    "need handholding: every sentence should substantially advance your answer. Don't announce "
    "what you are about to say, comment on the user's question or idea, or describe your own "
    "honesty. Put a caveat in a plain sentence next to the thing it affects."
)
_DEFAULT, _OUTPUTS = KITTY_DEFAULT_SYSTEM_PROMPT.split("\n\n")
_BE_DIRECT = (
    "Be direct about assumptions and uncertainty rather than glossing over them, and prefer "
    "verifiable action"
)
assert _DEFAULT.count(_BE_DIRECT) == 1
_SAY_ASSUMED = _DEFAULT.replace(
    _BE_DIRECT, "Say what you assumed and what you are unsure of. Prefer verifiable action"
)
SYSTEM_PROMPTS = {
    "kitty": KITTY_DEFAULT_SYSTEM_PROMPT,
    "baseline1": BASELINE_1_SYSTEM_PROMPT,
    "act_on_earlier": f"{_DEFAULT}\n\n{ACT_ON_EARLIER}\n\n{_OUTPUTS}",
    "earlier_details": f"{_DEFAULT}\n\n{EARLIER_DETAILS}\n\n{_OUTPUTS}",
    "revisions": f"{_DEFAULT}\n\n{REVISIONS}\n\n{_OUTPUTS}",
    "focused": f"{_SAY_ASSUMED}\n\n{FOCUSED}\n\n{_OUTPUTS}",
}

# Verbatim from `src-tauri/src/approvals.rs`
SECURITY_SENSITIVE_PATTERN: str = (
    r"(?i)"
    r"\b(ssh|scp|sftp|sudo|su|runas|chmod|chown|icacls|takeown|cacls|netsh|iptables|"
    r"shutdown|diskpart|nc|ncat|telnet|taskkill|schtasks|bcdedit|vssadmin|cipher|"
    r"Stop-Computer|Restart-Computer|Set-ExecutionPolicy)\b"
    r"|\bformat(?:\.com)?\s+[a-zA-Z]:"
    r"|\brm\s+(?:-\S*\s+)*-\S*[rRf]"
    r"|\brm\s+--(?:recursive|force)\b"
    r"|\b(del|erase)(?:\s+(?:\S+\s+)*?|\S*)/[sqfSQF]\b"
    r"|\b(del|erase)\s+[^|;&]*-(Recurse|Force)\b"
    r"|\b(rd|rmdir)(?:\s+(?:\S+\s+)*?|\S*)/[sS]\b"
    r"|\b(Remove-Item|ri)\b[^|;&]*-(Recurse|Force)\b"
    r"|\b(reg)\s+(delete|add|import)\b"
    r"|\bcurl\b[^|;&]*\s(?:-[a-zA-Z]*[oO]\S*|--output(?:=|\s))|\bwget\b[^|;&]*\s(?:-O\S*|--output-document)"
    r"|\b(Invoke-WebRequest|iwr|Start-BitsTransfer|certutil)\b[^|;&]*(-OutFile|-urlcache|Destination)"
    r"|\b(powershell|pwsh)(\.exe)?\b[^|;&]*\s-(e|en|ec|enc|encodedcommand)\b"
)

KITTY_RETIRED_SPECIALISTS: tuple[str, ...] = ("extractor", "analyst")


def _resolve_bundled_exe(logical: str) -> tuple[str, str]:
    """Find the desktop sidecar binary under `src-tauri/binaries/`, else fall back to in_process."""
    candidates = [
        BINARIES_DIR / f"{logical}-x86_64-pc-windows-msvc.exe",
        BINARIES_DIR / f"{logical}.exe",
        BINARIES_DIR / logical,
    ]
    for path in candidates:
        if path.is_file() and path.stat().st_size > 1024:
            return "stdio", str(path.resolve())
    return "in_process", logical


def kitty_builtin_mcp_specs(
    *, include_web: bool = True, include_viz: bool = True, brave_key: str | None = None
) -> list[dict[str, Any]]:
    """Return the exact MCP server specs Kitty registers (minus pathway & memorabilia)."""
    wasm_transport, wasm_cmd = _resolve_bundled_exe("kitty-wasm")
    wasm_env: dict[str, str] = {}
    guest_wasm = RESOURCES_DIR / "python-3.12.0.wasm"
    if guest_wasm.is_file():
        wasm_env["KITTY_WASM_PYTHON"] = str(guest_wasm.resolve())

    tools_transport, tools_cmd = _resolve_bundled_exe("kitty-tools")
    tools_env: dict[str, str] = {"KITTY_VIZ_ENABLED": "1"} if include_viz else {}

    web_transport, web_cmd = _resolve_bundled_exe("kitty-web")
    web_env: dict[str, str] = {}
    if brave_key or os.environ.get("BRAVE_API_KEY"):
        web_env["BRAVE_API_KEY"] = brave_key or os.environ["BRAVE_API_KEY"]
    if os.environ.get("FIRECRAWL_API_KEY"):
        web_env["FIRECRAWL_API_KEY"] = os.environ["FIRECRAWL_API_KEY"]

    return [
        # Explicitly keep memory engines off per harness-tune spec
        {"name": "pathway", "transport": "in_process", "command": "pathway", "args": [], "env": {}, "enabled": False},
        {"name": "memorabilia", "transport": "in_process", "command": "memorabilia", "args": [], "env": {}, "enabled": False},
        # Core Kitty in-process servers
        {"name": "plan", "transport": "in_process", "command": "plan", "args": [], "env": {}, "timeout_s": 30, "enabled": True},
        {"name": "specialists", "transport": "in_process", "command": "specialists", "args": [], "env": {}, "timeout_s": 930, "enabled": True},
        {"name": "tidy", "transport": "in_process", "command": "tidy", "args": [], "env": {}, "timeout_s": 60, "enabled": True},
        {"name": "schedule", "transport": "in_process", "command": "schedule", "args": [], "env": {}, "timeout_s": 60, "enabled": True},
        {"name": "ssh", "transport": "in_process", "command": "ssh", "args": [], "env": {}, "timeout_s": 60, "enabled": True},
        # Bundled Kitty servers
        {"name": "kitty-wasm", "transport": wasm_transport, "command": wasm_cmd, "args": [], "env": wasm_env, "timeout_s": 600, "enabled": True},
        {"name": "kitty-tools", "transport": tools_transport, "command": tools_cmd, "args": [], "env": tools_env, "enabled": True},
        {"name": "kitty-web", "transport": web_transport, "command": web_cmd, "args": [], "env": web_env, "enabled": include_web},
    ]


# The engine approves by itself everything Kitty would approve unasked. What still
# pauses is what Kitty puts to the user (a command reaching outside the chat's folders,
# a proposal card), and nobody is there to look at it on this computer.
UNATTENDED_REPLY = (
    "The user is away and did not approve this. Continue without it, inside this chat's folder."
)


@dataclass
class ToolCallRecord:
    tool_call_id: str
    name: str
    arguments: Any = None
    output_chars: int = 0
    failed: bool = False
    refused: bool = False


@dataclass
class TurnResult:
    session_id: str
    final_text: str
    full_text: str
    reasoning: str
    tool_calls: list[ToolCallRecord] = field(default_factory=list)
    wall_secs: float = 0.0
    error: str | None = None
    usage: dict[str, Any] = field(default_factory=dict)


def default_handshake_path() -> Path:
    appdata = os.environ.get("APPDATA")
    if appdata:
        return Path(appdata) / "BigTinyV2" / "daemon.json"
    return Path.home() / ".bigtiny-v2" / "daemon.json"


def discover_daemon(handshake_path: Path | None = None) -> dict[str, Any]:
    path = handshake_path or default_handshake_path()
    if not path.exists():
        raise FileNotFoundError(
            f"BigTiny handshake not found at {path}. "
            "Start Kitty (or `bigtiny2-daemon`) first, or pass --base-url and --api-key."
        )
    data = json.loads(path.read_text(encoding="utf-8"))
    if "url" not in data and "port" in data:
        host = data.get("host", "127.0.0.1")
        data["url"] = f"http://{host}:{data['port']}"
    return data


class BigTinyClient:
    """Minimal BigTiny V2/V3 HTTP + SSE client with Kitty environment parity."""

    def __init__(
        self,
        base_url: str,
        api_key: str,
        *,
        timeout_secs: float = 300.0,
        session: requests.Session | None = None,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self.api_key = api_key
        self.timeout_secs = timeout_secs
        self._http = session or requests.Session()
        self._http.headers.update({"X-API-Key": api_key})

    @classmethod
    def connect(
        cls,
        *,
        base_url: str | None = None,
        api_key: str | None = None,
        key_file: Path = DEFAULT_KEY_FILE,
        handshake_path: Path | None = None,
    ) -> BigTinyClient:
        handshake: dict[str, Any] = {}
        if not base_url:
            handshake = discover_daemon(handshake_path)
            base_url = str(handshake["url"]).rstrip("/")
        else:
            base_url = base_url.rstrip("/")

        health = requests.get(f"{base_url}/api/health", timeout=10)
        health.raise_for_status()
        hdata = health.json()
        if hdata.get("api_version", 0) < 3:
            raise RuntimeError(
                f"BigTiny daemon at {base_url} reports api_version={hdata.get('api_version')}; "
                "expected >= 3."
            )

        resolved_key = api_key or os.environ.get("BIGTINY_API_KEY")
        if not resolved_key and key_file.exists():
            resolved_key = key_file.read_text(encoding="utf-8").strip()

        if not resolved_key:
            if not handshake:
                handshake = discover_daemon(handshake_path)
            reg_token = handshake.get("registration_token")
            if not reg_token:
                raise RuntimeError(
                    "No API key available and daemon handshake has no registration_token. "
                    "Set BIGTINY_API_KEY or pass --api-key."
                )
            reg = requests.post(
                f"{base_url}/api/apps/register",
                headers={"X-Registration-Token": reg_token},
                json={"app_id": APP_ID, "display_name": APP_DISPLAY_NAME},
                timeout=15,
            )
            if reg.status_code == 409:
                raise RuntimeError(
                    f"App '{APP_ID}' is already registered on this daemon, but {key_file} "
                    "is missing. Set BIGTINY_API_KEY or pass --api-key."
                )
            reg.raise_for_status()
            resolved_key = reg.json()["api_key"]
            key_file.write_text(resolved_key + "\n", encoding="utf-8")

        return cls(base_url, resolved_key)

    def health(self) -> dict[str, Any]:
        resp = self._http.get(f"{self.base_url}/api/health", timeout=10)
        resp.raise_for_status()
        return resp.json()

    def list_providers(self) -> list[dict[str, Any]]:
        resp = self._http.get(f"{self.base_url}/api/providers", timeout=15)
        resp.raise_for_status()
        data = resp.json()
        return data if isinstance(data, list) else data.get("providers", [])

    def ensure_provider(
        self,
        *,
        provider_id: str,
        name: str,
        provider_dialect: str,
        base_url: str,
        api_key: str,
        model: str,
        context_length: int = DEFAULT_CONTEXT_LENGTH,
        provider_type: str = "openai_compat",
    ) -> str:
        """Upsert an app-private provider pinned to `context_length` (default 256k)."""
        existing = next(
            (p for p in self.list_providers() if str(p.get("id")) == provider_id and not p.get("shared")),
            None,
        )
        cfg = {
            "model": model,
            "provider_dialect": provider_dialect,
            "context_length": context_length,
            "supports_tools": True,
        }
        if existing is None:
            body: dict[str, Any] = {
                "id": provider_id,
                "name": name,
                "provider_type": provider_type,
                "base_url": base_url.rstrip("/"),
                "api_key": api_key,
                "config": cfg,
            }
            resp = self._http.post(f"{self.base_url}/api/providers", json=body, timeout=15)
            resp.raise_for_status()
            return str(resp.json().get("id") or provider_id)

        existing_cfg = existing.get("config")
        if isinstance(existing_cfg, str):
            try:
                existing_cfg = json.loads(existing_cfg)
            except json.JSONDecodeError:
                existing_cfg = {}
        patch = {
            "name": name,
            "base_url": base_url.rstrip("/"),
            "api_key": api_key,
            "config": {**(existing_cfg or {}), **cfg},
        }
        resp = self._http.patch(f"{self.base_url}/api/providers/{provider_id}", json=patch, timeout=15)
        resp.raise_for_status()
        return provider_id

    def ensure_openrouter_provider(
        self,
        *,
        model: str,
        context_length: int = DEFAULT_CONTEXT_LENGTH,
        api_key: str | None = None,
        provider_id: str | None = None,
    ) -> str:
        """Upsert an app-private OpenRouter provider pinned to `context_length` (default 256k)."""
        key = api_key or os.environ.get("OPENROUTER_API_KEY")
        if not key:
            raise RuntimeError(
                "OPENROUTER_API_KEY is required to create an app-private 256k OpenRouter provider."
            )
        slug = re.sub(r"[^a-zA-Z0-9._-]+", "-", model).strip("-")
        pid = provider_id or f"ht-openrouter-{slug}-{context_length // 1024}k"
        return self.ensure_provider(
            provider_id=pid,
            name=f"OpenRouter ({model}, {context_length // 1024}k)",
            provider_dialect="openrouter",
            base_url="https://openrouter.ai/api/v1",
            api_key=key,
            model=model,
            context_length=context_length,
        )

    def ensure_qwen_cloud_provider(
        self,
        *,
        model: str = "qwen3.8-flash",
        context_length: int = DEFAULT_CONTEXT_LENGTH,
        api_key: str | None = None,
        base_url: str | None = None,
        provider_id: str | None = None,
    ) -> str:
        """Upsert an app-private Qwen Cloud provider pinned to `context_length` (default 256k)."""
        key = api_key or os.environ.get("QWEN_CLOUD_API_KEY") or os.environ.get("DASHSCOPE_API_KEY")
        url = base_url or os.environ.get("QWEN_CLOUD_BASE_URL") or "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"
        if not key:
            raise RuntimeError(
                "QWEN_CLOUD_API_KEY is required to create an app-private 256k Qwen Cloud provider."
            )
        slug = re.sub(r"[^a-zA-Z0-9._-]+", "-", model).strip("-")
        pid = provider_id or f"ht-qwen-cloud-{slug}-{context_length // 1024}k"
        return self.ensure_provider(
            provider_id=pid,
            name=f"Qwen Cloud ({model}, {context_length // 1024}k)",
            provider_dialect="custom_openai",
            base_url=url,
            api_key=key,
            model=model,
            context_length=context_length,
        )

    def ensure_provider_context(
        self,
        provider_id: str,
        context_length: int = DEFAULT_CONTEXT_LENGTH,
    ) -> int | None:
        """Ensure `provider_id` has `context_length` set; returns effective context length."""
        prov = next((p for p in self.list_providers() if str(p.get("id")) == str(provider_id)), None)
        if prov is None:
            return None
        cfg = prov.get("config")
        if isinstance(cfg, str):
            try:
                cfg = json.loads(cfg)
            except json.JSONDecodeError:
                cfg = {}
        cfg = dict(cfg or {})
        if cfg.get("context_length") == context_length:
            return context_length
        cfg["context_length"] = context_length
        resp = self._http.patch(
            f"{self.base_url}/api/providers/{provider_id}",
            json={"config": cfg},
            timeout=15,
        )
        if resp.status_code == 403:
            # Shared provider owned by another app (e.g. Kitty); report its actual value.
            orig = prov.get("config")
            if isinstance(orig, str):
                orig = json.loads(orig)
            return (orig or {}).get("context_length")
        resp.raise_for_status()
        return context_length

    def list_mcp_servers(self) -> list[dict[str, Any]]:
        resp = self._http.get(f"{self.base_url}/api/mcp/servers", timeout=15)
        resp.raise_for_status()
        data = resp.json()
        return data if isinstance(data, list) else data.get("servers", [])

    def get_mcp_server_tools(self, server_id: str) -> list[dict[str, Any]]:
        resp = self._http.get(f"{self.base_url}/api/mcp/servers/{server_id}/tools", timeout=15)
        if resp.status_code == 404:
            return []
        resp.raise_for_status()
        data = resp.json()
        return data if isinstance(data, list) else data.get("tools", [])

    def ensure_kitty_parity(
        self,
        *,
        include_web: bool = True,
        include_viz: bool = True,
        brave_key: str | None = None,
    ) -> dict[str, Any]:
        """Register Kitty's exact MCP servers, approval policy, and specialist state.

        Leaves `pathway` and `memorabilia` disabled (clean benchmark isolation).
        """
        existing = {s["name"]: s for s in self.list_mcp_servers()}
        synced: list[dict[str, Any]] = []
        errors: list[str] = []

        for spec in kitty_builtin_mcp_specs(
            include_web=include_web, include_viz=include_viz, brave_key=brave_key
        ):
            name = spec["name"]
            row = existing.get(name)
            try:
                if row is None:
                    resp = self._http.post(f"{self.base_url}/api/mcp/servers", json=spec, timeout=20)
                    resp.raise_for_status()
                    server_id = str(resp.json()["id"])
                else:
                    server_id = str(row["id"])
                    # Replace if transport changed (e.g. stdio vs in_process), else patch
                    if row.get("transport") != spec["transport"]:
                        self._http.delete(f"{self.base_url}/api/mcp/servers/{server_id}", timeout=15).raise_for_status()
                        resp = self._http.post(f"{self.base_url}/api/mcp/servers", json=spec, timeout=20)
                        resp.raise_for_status()
                        server_id = str(resp.json()["id"])
                    else:
                        patch = {k: v for k, v in spec.items() if k != "name"}
                        self._http.patch(
                            f"{self.base_url}/api/mcp/servers/{server_id}", json=patch, timeout=20
                        ).raise_for_status()

                if spec["enabled"]:
                    c = self._http.post(
                        f"{self.base_url}/api/mcp/servers/{server_id}/connect", json={}, timeout=30
                    )
                    c.raise_for_status()
                synced.append({"name": name, "id": server_id, "enabled": spec["enabled"], "transport": spec["transport"]})
            except Exception as exc:
                errors.append(f"{name}: {exc}")

        # Apply Kitty's server-side approval policy (`lifecycle/app_events.rs`)
        approval_body = {
            "auto_allow": True,
            "shell_sensitive_pattern": SECURITY_SENSITIVE_PATTERN,
            "shell_read_scope": "chat",
            "protected_paths": [],
        }
        try:
            self._http.put(
                f"{self.base_url}/api/apps/me/approval-policy", json=approval_body, timeout=15
            ).raise_for_status()
        except Exception as exc:
            errors.append(f"approval-policy: {exc}")

        # Match Kitty's retired built-in specialists (`extractor`, `analyst`)
        try:
            sp_resp = self._http.get(f"{self.base_url}/api/specialists", timeout=15)
            sp_resp.raise_for_status()
            sp_data = sp_resp.json()
            specialists = sp_data if isinstance(sp_data, list) else sp_data.get("specialists", [])
            for sp in specialists:
                if sp.get("name") in KITTY_RETIRED_SPECIALISTS and sp.get("builtin") and sp.get("enabled", True):
                    disable_body = {
                        "name": sp["name"],
                        "description": sp.get("description", ""),
                        "system_prompt": sp.get("system_prompt", ""),
                        "tool_allow": sp.get("tool_allow", []),
                        "enabled": False,
                    }
                    self._http.post(f"{self.base_url}/api/specialists", json=disable_body, timeout=15)
        except Exception as exc:
            errors.append(f"specialists-retire: {exc}")

        return {"servers": synced, "errors": errors}

    def create_session(
        self,
        *,
        provider: str | None = None,
        model: str | None = None,
        cwd: str | Path | None = None,
        name: str | None = None,
        mode: str = "agentic",
    ) -> str:
        body: dict[str, Any] = {"mode": mode}
        if provider:
            body["provider"] = provider
        if model:
            body["model"] = model
        if cwd:
            body["cwd"] = str(Path(cwd).resolve())
        if name:
            body["name"] = name
        resp = self._http.post(f"{self.base_url}/api/chat/", json=body, timeout=20)
        resp.raise_for_status()
        return str(resp.json()["session_id"])

    def patch_session_config(self, session_id: str, patch: dict[str, Any]) -> dict[str, Any]:
        resp = self._http.patch(
            f"{self.base_url}/api/chat/{session_id}/config", json=patch, timeout=15
        )
        resp.raise_for_status()
        return resp.json() if resp.content else {"ok": True}

    def approve_tool(
        self,
        session_id: str,
        action_id: str,
        *,
        decision: str = "allow",
        message: str | None = None,
    ) -> None:
        body: dict[str, Any] = {"action_id": action_id, "decision": decision}
        if message:
            body["message"] = message
        resp = self._http.post(
            f"{self.base_url}/api/chat/{session_id}/approve", json=body, timeout=15
        )
        resp.raise_for_status()

    def get_stats(self, session_id: str) -> dict[str, Any]:
        resp = self._http.get(f"{self.base_url}/api/chat/{session_id}/stats", timeout=15)
        resp.raise_for_status()
        return resp.json()

    def delete_session(self, session_id: str) -> None:
        resp = self._http.delete(f"{self.base_url}/api/chat/{session_id}", timeout=15)
        if resp.status_code not in (200, 204, 404):
            resp.raise_for_status()

    def send_turn(
        self,
        session_id: str,
        message: str,
        *,
        timeout_secs: float | None = None,
    ) -> TurnResult:
        """Send one user turn and stream the SSE response until terminal frame."""
        t0 = time.monotonic()
        full_chunks: list[str] = []
        after_tool_chunks: list[str] = []
        last_nonempty_segment = ""
        reasoning_chunks: list[str] = []
        tools_by_id: dict[str, ToolCallRecord] = {}
        tools_order: list[ToolCallRecord] = []
        error_msg: str | None = None

        timeout = timeout_secs or self.timeout_secs
        with self._http.post(
            f"{self.base_url}/api/chat/{session_id}/send",
            json={"message": message},
            stream=True,
            timeout=(15, timeout),
        ) as resp:
            resp.raise_for_status()
            # Decoded here: requests reads an event stream without a charset as Latin-1,
            # which garbles every curly quote and dash, and splits lines inside characters.
            for raw_bytes in resp.iter_lines():
                raw_line = raw_bytes.decode("utf-8", errors="replace")
                if not raw_line or not raw_line.startswith("data:"):
                    continue
                payload_str = raw_line[5:].strip()
                if not payload_str or payload_str == "[DONE]":
                    continue
                try:
                    ev = json.loads(payload_str)
                except json.JSONDecodeError:
                    continue

                ev_type = ev.get("type") or ev.get("event") or ""
                if ev_type == "llm_delta":
                    delta = ev.get("content") or ev.get("delta") or ""
                    if delta:
                        full_chunks.append(delta)
                        after_tool_chunks.append(delta)
                elif ev_type == "reasoning_delta":
                    delta = ev.get("content") or ev.get("delta") or ""
                    if delta:
                        reasoning_chunks.append(delta)
                elif ev_type == "tool_start":
                    seg = "".join(after_tool_chunks).strip()
                    if seg:
                        last_nonempty_segment = seg
                        full_chunks.append("\n\n")
                    after_tool_chunks.clear()
                    tc_id = str(ev.get("tool_call_id") or ev.get("id") or f"tc_{len(tools_order)}")
                    rec = ToolCallRecord(
                        tool_call_id=tc_id,
                        name=str(ev.get("tool_name") or ev.get("name") or ""),
                        arguments=ev.get("tool_args"),
                    )
                    tools_by_id[tc_id] = rec
                    tools_order.append(rec)
                elif ev_type == "tool_finish":
                    tc_id = str(ev.get("tool_call_id") or ev.get("id") or "")
                    rec = tools_by_id.get(tc_id)
                    if rec is not None:
                        content = ev.get("content") or ev.get("result") or ""
                        rec.output_chars = len(str(content))
                        rec.failed = bool(ev.get("tool_failed") or ev.get("is_error") or ev.get("error"))
                elif ev_type == "hitl_pause":
                    action_id = str(ev.get("action_id") or "")
                    tool_name = str(ev.get("tool_name") or ev.get("name") or "")
                    if action_id:
                        self.approve_tool(
                            session_id, action_id, decision="reject", message=UNATTENDED_REPLY
                        )
                        for rec in reversed(tools_order):
                            if rec.name == tool_name:
                                rec.refused = True
                                break
                elif ev_type in ("error", "provider_error"):
                    error_msg = str(ev.get("message") or ev.get("content") or ev)

                if ev.get("is_last") is True:
                    break

        wall = time.monotonic() - t0
        final_text = "".join(after_tool_chunks).strip() or last_nonempty_segment
        full_text = "".join(full_chunks).strip()
        reasoning = "".join(reasoning_chunks).strip()

        usage: dict[str, Any] = {}
        try:
            usage = self.get_stats(session_id).get("usage", {})
        except Exception:
            pass

        return TurnResult(
            session_id=session_id,
            final_text=final_text,
            full_text=full_text,
            reasoning=reasoning,
            tool_calls=tools_order,
            wall_secs=round(wall, 3),
            error=error_msg,
            usage=usage,
        )

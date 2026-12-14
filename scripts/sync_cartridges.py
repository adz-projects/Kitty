#!/usr/bin/env python3
"""Keep the engine's built-in cartridges in step with the Harness (docs/CARTRIDGES.md §8).

The prompts and capability cards of BigTinyV2/cartridges/ are copied from Harness cartridges and never
edited here; each cartridge.toml is written by hand. SOURCES.json records where every copied file came
from and its SHA-256, plus each source cartridge's version and the hash of its cartridge.toml.

    python scripts/sync_cartridges.py            copy from the Harness, update SOURCES.json
    python scripts/sync_cartridges.py --check    validate, and fail on drift (CI)

Copies are byte for byte except that CRLF becomes LF (the repository is LF, and the Harness read its
prompts with universal newlines, so the text it sent is the same either way).

Without the Harness (CI), --check still validates every built-in and fails if a copied file no longer
matches SOURCES.json, i.e. it was edited here.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import tomllib
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
CARTRIDGES = REPO / "BigTinyV2" / "cartridges"
SOURCES_JSON = CARTRIDGES / "SOURCES.json"
DEFAULT_HARNESS = REPO.parent / "Harness"
PLUGIN_SRC = [REPO / "plugins" / p / "src" for p in ("kitty-web", "kitty-tools", "kitty-wasm")]

# Engine folder (relative to BigTinyV2/cartridges) <- Harness cartridge id, and the files copied.
MAPPING: list[tuple[str, str, list[str]]] = [
    ("critique", "critique", ["capability.md", "prompts/system_head.md", "prompts/oneshot.md"]),
    (
        "critique/variants/factcheck",
        "critique-verify",
        ["capability.md", "prompts/system_head.md", "prompts/oneshot.md"],
    ),
    (
        "deepresearch",
        "scholarly-research",
        [
            "capability.md",
            "prompts/system_head.md",
            "prompts/oneshot.md",
            "prompts/search.md",
            "prompts/write.md",
        ],
    ),
]

# Engine cartridge id -> the Harness cartridges whose version it must carry.
VERSIONS: dict[str, list[str]] = {
    "critique": ["critique", "critique-verify"],
    "deepresearch": ["scholarly-research"],
}

SLUG = re.compile(r"^[a-z0-9][a-z0-9-]*$")
SEMVER = re.compile(r"^\d+\.\d+\.\d+$")
PLACEHOLDER = re.compile(r"\{\{([A-Za-z0-9_]+)\}\}")
INPUTS = {"text", "draft"}
EFFORTS = {"off", "low", "medium", "high"}


def normalized(path: Path) -> bytes:
    return path.read_bytes().replace(b"\r\n", b"\n")


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def known_tools() -> set[str]:
    names: set[str] = set()
    for root in PLUGIN_SRC:
        for f in root.rglob("*.rs"):
            names.update(re.findall(r'"(lean_[a-z0-9_]+)"', f.read_text(encoding="utf-8")))
    return names


# --------------------------------------------------------------------------------------------- validate


def prompt_text(folder: Path, rel: str) -> str:
    return (folder / rel).read_text(encoding="utf-8").replace("\r\n", "\n").strip()


def validate(folder: Path, tools: set[str]) -> list[str]:
    """Check one cartridge folder against docs/CARTRIDGES.md §6. Returns its errors."""
    errs: list[str] = []
    name = folder.name
    try:
        c = tomllib.loads((folder / "cartridge.toml").read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as e:
        return [f"{name}: cartridge.toml: {e}"]

    def err(msg: str) -> None:
        errs.append(f"{name}: {msg}")

    def file_ok(rel: object, what: str) -> bool:
        if not isinstance(rel, str) or not rel:
            err(f"{what}: missing path")
            return False
        p = (folder / rel).resolve()
        if folder.resolve() not in p.parents:
            err(f"{what}: {rel} is outside the cartridge folder")
            return False
        if not p.is_file():
            err(f"{what}: {rel} does not exist")
            return False
        if not prompt_text(folder, rel):
            err(f"{what}: {rel} is empty")
            return False
        return True

    if c.get("id") != name or not SLUG.match(str(c.get("id", ""))):
        err(f"id {c.get('id')!r} must be a slug equal to the folder name")
    if not SEMVER.match(str(c.get("version", ""))):
        err(f"version {c.get('version')!r} is not MAJOR.MINOR.PATCH")
    for key in ("name", "description"):
        if not str(c.get(key, "")).strip():
            err(f"{key} is missing")
    file_ok("capability.md", "capability")

    cmd = c.get("command", {})
    if not SLUG.match(str(cmd.get("name", ""))):
        err(f"[command].name {cmd.get('name')!r} is not a slug")
    if cmd.get("input") not in INPUTS:
        err(f"[command].input must be one of {sorted(INPUTS)}")

    session = c.get("session", {})
    file_ok(session.get("persona"), "[session].persona")
    if session.get("thinking_effort") not in EFFORTS:
        err(f"[session].thinking_effort must be one of {sorted(EFFORTS)}")
    if session.get("memory") not in {"off", "app"}:
        err("[session].memory must be \"off\" or \"app\"")
    if session.get("folder") not in {"none", "chat"}:
        err("[session].folder must be \"none\" or \"chat\"")

    stages: dict = c.get("stages", {})
    variants: dict = c.get("variants", {})
    if not variants:
        err("no variants")
    if cmd.get("default_variant") not in variants:
        err(f"[command].default_variant {cmd.get('default_variant')!r} is not a variant")

    def tool_list(sid: str) -> list[str] | None:
        t = stages.get(sid, {}).get("tools")
        if isinstance(t, str) and t.startswith("@"):
            ref = stages.get(t[1:], {}).get("tools")
            return ref if isinstance(ref, list) else None
        return t if isinstance(t, list) else None

    for sid, s in stages.items():
        where = f"[stages.{sid}]"
        file_ok(s.get("prompt"), f"{where}.prompt")
        if "persona" in s:
            file_ok(s["persona"], f"{where}.persona")
        raw = s.get("tools")
        if isinstance(raw, str):
            ref = stages.get(raw[1:]) if raw.startswith("@") else None
            if ref is None or not isinstance(ref.get("tools"), list):
                err(f"{where}.tools {raw!r} must name a stage with a literal tool list")
        elif not isinstance(raw, list):
            err(f"{where}.tools must be a list or \"@<stage>\"")
        for t in tool_list(sid) or []:
            if t not in tools:
                err(f"{where}: unknown tool {t!r}")
        if not isinstance(s.get("max_steps"), int) or s["max_steps"] < 1:
            err(f"{where}.max_steps must be an integer of at least 1")
        cap = s.get("max_tool_calls")
        if cap is not None and (not isinstance(cap, int) or cap < 0):
            err(f"{where}.max_tool_calls must be an integer of at least 0")
        timeout = s.get("timeout_secs")
        if timeout is not None and (not isinstance(timeout, int) or timeout < 1):
            err(f"{where}.timeout_secs must be an integer of at least 1")
        vars_ = s.get("vars", {})
        if not all(isinstance(v, str) for v in vars_.values()):
            err(f"{where}.vars values must be strings")

    seen_triggers: dict[str, str] = {}
    for vid, v in variants.items():
        where = f"[variants.{vid}]"
        persona = v.get("persona", session.get("persona"))
        if "persona" in v:
            file_ok(v["persona"], f"{where}.persona")
        if "capability" in v:
            file_ok(v["capability"], f"{where}.capability")
        for t in v.get("triggers", []):
            if not isinstance(t, str) or not t.strip():
                err(f"{where}: empty trigger")
            elif t.lower() in seen_triggers and seen_triggers[t.lower()] != vid:
                err(f"{where}: trigger {t!r} is also in variant {seen_triggers[t.lower()]!r}")
            else:
                seen_triggers[t.lower()] = vid
        order: list[str] = v.get("stages", [])
        if not order:
            err(f"{where} lists no stages")
            continue
        ran: list[str] = []
        filled: set[str] = set()
        session_of: dict[str, tuple[object, object]] = {}
        for i, sid in enumerate(order):
            s = stages.get(sid)
            if s is None:
                err(f"{where}: stage {sid!r} does not exist")
                continue
            sess = s.get("session")
            stage_persona = s.get("persona", persona)
            if i == 0 and sess != "new":
                err(f"{where}: first stage {sid!r} must use session = \"new\"")
            if sess != "new":
                if sess not in ran:
                    err(f"{where}: stage {sid!r} continues {sess!r}, which has not run before it")
                elif session_of[sess] != (stage_persona, tool_list(sid)):
                    err(f"{where}: stage {sid!r} continues {sess!r} with a different persona or tools")
            session_of[sid] = (
                (stage_persona, tool_list(sid)) if sess == "new" else session_of.get(sess, (None, None))
            )
            if isinstance(s.get("prompt"), str) and (folder / s["prompt"]).is_file():
                have = {"task"} | set(s.get("vars", {})) | filled
                for ph in sorted(set(PLACEHOLDER.findall(prompt_text(folder, s["prompt"])))):
                    if ph not in have:
                        err(f"{where}: stage {sid!r} prompt uses {{{{{ph}}}}}, which nothing fills")
            if s.get("collect"):
                filled.add(s["collect"])
            ran.append(sid)

    out = c.get("output", {})
    if out.get("deliverable") != "last":
        err("[output].deliverable must be \"last\"")
    if not isinstance(out.get("file", False), bool):
        err("[output].file must be true or false")
    return errs


# ------------------------------------------------------------------------------------------- sync/check


def load_sources() -> dict:
    if SOURCES_JSON.is_file():
        return json.loads(SOURCES_JSON.read_text(encoding="utf-8"))
    return {"files": [], "harness_cartridges": {}}


def engine_version(cid: str) -> str | None:
    p = CARTRIDGES / cid / "cartridge.toml"
    return tomllib.loads(p.read_text(encoding="utf-8")).get("version") if p.is_file() else None


def harness_info(harness: Path) -> dict[str, dict[str, str]]:
    info = {}
    for _, hid, _ in MAPPING:
        toml_path = harness / "cartridges" / hid / "cartridge.toml"
        info[hid] = {
            "version": tomllib.loads(toml_path.read_text(encoding="utf-8"))["version"],
            "cartridge_toml_sha256": sha256(normalized(toml_path)),
        }
    return info


def sync(harness: Path) -> int:
    old = load_sources()
    old_info = old.get("harness_cartridges", {})
    files = []
    changed = []
    for target_dir, hid, rels in MAPPING:
        for rel in rels:
            src = harness / "cartridges" / hid / rel
            dst = CARTRIDGES / target_dir / rel
            data = normalized(src)
            if not dst.is_file() or dst.read_bytes() != data:
                dst.parent.mkdir(parents=True, exist_ok=True)
                dst.write_bytes(data)
                changed.append(f"{target_dir}/{rel}")
            files.append(
                {"target": f"{target_dir}/{rel}", "source": f"{hid}/{rel}", "sha256": sha256(data)}
            )
    info = harness_info(harness)
    SOURCES_JSON.write_text(
        json.dumps({"harness_cartridges": info, "files": files}, indent=2) + "\n",
        encoding="utf-8",
        newline="\n",
    )
    for f in changed:
        print(f"copied  {f}")
    for hid, now in info.items():
        was = old_info.get(hid)
        if was and was["cartridge_toml_sha256"] != now["cartridge_toml_sha256"]:
            print(f"review  Harness {hid}/cartridge.toml changed: check the run settings by hand")
    status = 0
    for cid, hids in VERSIONS.items():
        for hid in hids:
            if engine_version(cid) != info[hid]["version"]:
                print(
                    f"update  {cid}/cartridge.toml version is {engine_version(cid)}, "
                    f"Harness {hid} is {info[hid]['version']}"
                )
                status = 1
    print("SOURCES.json updated." if not changed else f"{len(changed)} file(s) copied; SOURCES.json updated.")
    return status


def check(harness: Path | None) -> int:
    problems: list[str] = []
    tools = known_tools()
    for folder in sorted(p for p in CARTRIDGES.iterdir() if p.is_dir()):
        problems += validate(folder, tools)

    recorded = load_sources()
    for entry in recorded["files"]:
        dst = CARTRIDGES / entry["target"]
        if not dst.is_file():
            problems.append(f"{entry['target']}: missing (listed in SOURCES.json)")
        elif sha256(dst.read_bytes()) != entry["sha256"]:
            problems.append(
                f"{entry['target']}: differs from SOURCES.json. Copied files are edited in the Harness and synced, "
                "never edited here"
            )
    expected = {f"{t}/{r}" for t, _, rels in MAPPING for r in rels}
    listed = {e["target"] for e in recorded["files"]}
    for missing in sorted(expected - listed):
        problems.append(f"{missing}: not recorded in SOURCES.json; run the sync")

    info = recorded.get("harness_cartridges", {})
    for cid, hids in VERSIONS.items():
        for hid in hids:
            want = info.get(hid, {}).get("version")
            if engine_version(cid) != want:
                problems.append(f"{cid}: version {engine_version(cid)} but its source {hid} was synced at {want}")

    if harness is None:
        print("Harness not found: drift against the Harness not checked.")
    else:
        for entry in recorded["files"]:
            src = harness / "cartridges" / entry["source"]
            if not src.is_file():
                problems.append(f"Harness {entry['source']}: missing")
            elif sha256(normalized(src)) != entry["sha256"]:
                problems.append(f"Harness {entry['source']}: changed since the last sync")
        for hid, now in harness_info(harness).items():
            was = info.get(hid, {})
            if was.get("version") != now["version"]:
                problems.append(f"Harness {hid}: version {now['version']}, synced at {was.get('version')}")
            elif was.get("cartridge_toml_sha256") != now["cartridge_toml_sha256"]:
                problems.append(f"Harness {hid}/cartridge.toml: changed since the last sync; review run settings")

    for p in problems:
        print(f"error   {p}")
    if problems:
        return 1
    print(f"ok      {len(list(CARTRIDGES.glob('*/cartridge.toml')))} cartridge(s), {len(recorded['files'])} synced file(s)")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--check", action="store_true", help="validate and fail on drift; copy nothing")
    ap.add_argument("--harness", type=Path, default=DEFAULT_HARNESS, help="the Harness folder")
    args = ap.parse_args(argv)
    harness = args.harness if (args.harness / "cartridges").is_dir() else None
    if args.check:
        return check(harness)
    if harness is None:
        print(f"Harness not found at {args.harness}", file=sys.stderr)
        return 2
    return sync(harness)


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Fail unless Kitty's version numbers agree within each of their two groups.

Two groups, each in lockstep:

* the app -- `src-tauri/Cargo.toml`, `package.json`, `tauri.conf.json`, all
  carrying the release version (Kitty 1.6.0);
* its plugins -- the three bundled MCP servers and the two memory engines
  linked into the daemon (2.x as of Kitty 1.6).

BigTinyV2 is deliberately excluded -- it is shared with other apps and
versions on its own 3.x line -- and so are the library crates (kitty-doc,
office-check, shell-policy), which version on their own.

Usage: python scripts/check_versions.py [--set X.Y.Z] [--set-plugins X.Y.Z]
  --set          rewrites the app's files to X.Y.Z (the release bump);
  --set-plugins  rewrites the plugins' Cargo.toml files to X.Y.Z;
  then re-checks.
"""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

APP_CARGO_TOMLS = ["src-tauri/Cargo.toml"]
PLUGIN_CARGO_TOMLS = [
    "plugins/kitty-tools/Cargo.toml",
    "plugins/kitty-web/Cargo.toml",
    "plugins/kitty-wasm/Cargo.toml",
    "plugins/adaptive-pathway_rust/Cargo.toml",
    "plugins/memorabilia_rust/Cargo.toml",
]
JSON_FILES = ["package.json", "src-tauri/tauri.conf.json"]

# The first `version = "..."` inside [package] -- never a dependency's.
PKG_VERSION = re.compile(r'(\[package\][^\[]*?\nversion\s*=\s*")([^"]+)(")', re.S)
JSON_VERSION = re.compile(r'("version"\s*:\s*")[^"]+(")')


def _read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def _write(path: Path, text: str) -> None:
    # Always LF: the repo's .gitattributes normalises to LF, and on Windows
    # plain text-mode writes would otherwise turn every line into CRLF.
    path.write_text(text, encoding="utf-8", newline="\n")


def read_versions(cargo_tomls: list[str], json_files: list[str]) -> dict[str, str]:
    found: dict[str, str] = {}
    for rel in cargo_tomls:
        m = PKG_VERSION.search(_read(ROOT / rel))
        if not m:
            sys.exit(f"{rel}: no [package] version")
        found[rel] = m.group(2)
    for rel in json_files:
        found[rel] = json.loads(_read(ROOT / rel))["version"]
    return found


def set_version(version: str, cargo_tomls: list[str], json_files: list[str]) -> None:
    for rel in cargo_tomls:
        path = ROOT / rel
        _write(path, PKG_VERSION.sub(lambda m: m.group(1) + version + m.group(3), _read(path), 1))
    for rel in json_files:
        path = ROOT / rel
        # Rewritten in place rather than re-serialised, so key order and
        # formatting stay exactly as the file had them.
        _write(path, JSON_VERSION.sub(lambda m: m.group(1) + version + m.group(2), _read(path), 1))


GROUPS = {
    "app": (APP_CARGO_TOMLS, JSON_FILES),
    "plugin": (PLUGIN_CARGO_TOMLS, []),
}


def main() -> int:
    args = sys.argv[1:]
    flags = {"--set": "app", "--set-plugins": "plugin"}
    while args:
        if args[0] in flags and len(args) >= 2:
            set_version(args[1], *GROUPS[flags[args[0]]])
            args = args[2:]
        else:
            sys.exit(__doc__)
    failed = False
    for name, (tomls, jsons) in GROUPS.items():
        found = read_versions(tomls, jsons)
        distinct = set(found.values())
        if len(distinct) == 1:
            print(f"All Kitty {name} versions are {distinct.pop()}.")
            continue
        failed = True
        print(f"Kitty {name} versions disagree:")
        for rel, v in found.items():
            print(f"  {v:>10}  {rel}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())

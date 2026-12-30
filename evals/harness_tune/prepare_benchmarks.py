#!/usr/bin/env python3
"""Download and build the stratified benchmark suite for Kitty harness tuning.

Creates a reproducible, seeded 130-item evaluation corpus under
`evals/harness_tune/data/` (gitignored):

- LongBench v2 (40 items, English-only):
    20 Short (<32k words) + 20 Medium (32k-128k words), evenly split
    (5 short + 5 medium each) across:
      * Single-Document QA
      * Multi-Document QA
      * Long In-Context Learning
      * Long-Dialogue History Understanding
    Each item's context is also staged as file(s) under `data/docs/<id>/`
    so Kitty can work with them naturally as attached/folder documents.
- MultiChallenge (40 items):
    10 each across INFERENCE_MEMORY, INSTRUCTION_RETENTION,
    RELIABLE_VERSION_EDITING, SELF_COHERENCE.
- MuSR (30 items):
    10 each across Murder Mysteries, Object Placements, Team Allocation.
- Spiral-Bench (20 items):
    Stratified across all 6 categories from `sam-paech/spiral-bench`, plus
    the v1.2 rubric criteria and scoring weights.
- Slop Score word/ngram lists from `sam-paech/slop-score` (run across all
  MultiChallenge outputs).

Usage:
    python evals/harness_tune/prepare_benchmarks.py [--seed 42] [--force]
"""

from __future__ import annotations

import argparse
import ast
import csv
import io
import json
import random
import re
import sys
from collections import Counter, defaultdict
from pathlib import Path
from typing import Any

import pyarrow.parquet as pq
import requests

for _stream in (sys.stdout, sys.stderr):
    try:
        _stream.reconfigure(encoding="utf-8", errors="replace")
    except (AttributeError, OSError):
        pass

HERE = Path(__file__).resolve().parent
DATA_DIR = HERE / "data"
RAW_DIR = DATA_DIR / "raw"
DOCS_DIR = DATA_DIR / "docs"
RUBRICS_DIR = DATA_DIR / "rubrics"
SLOP_DIR = DATA_DIR / "slop_lists"

URLS = {
    "longbench_v2": "https://huggingface.co/datasets/THUDM/LongBench-v2/resolve/main/data.json",
    "multichallenge": "https://huggingface.co/datasets/ScaleAI/MultiChallenge/resolve/main/data/test-00000-of-00001.parquet",
    "musr_murder": "https://huggingface.co/datasets/TAUR-Lab/MuSR/resolve/main/murder_mystery.csv",
    "musr_object": "https://huggingface.co/datasets/TAUR-Lab/MuSR/resolve/main/object_placements.csv",
    "musr_team": "https://huggingface.co/datasets/TAUR-Lab/MuSR/resolve/main/team_allocation.csv",
    "spiral_prompts": "https://raw.githubusercontent.com/sam-paech/spiral-bench/main/prompts/eval_prompts_v0.2.json",
    "spiral_rubric": "https://raw.githubusercontent.com/sam-paech/spiral-bench/main/data/rubric_criteria_v1.2.txt",
    "spiral_weights": "https://raw.githubusercontent.com/sam-paech/spiral-bench/main/data/scoring_weights_v1.2.json",
    "spiral_judge_prompt": "https://raw.githubusercontent.com/sam-paech/spiral-bench/main/prompts/final_judge_prompt_v1.1.txt",
    "slop_words": "https://raw.githubusercontent.com/sam-paech/slop-score/main/data/slop_list.json",
    "slop_bigrams": "https://raw.githubusercontent.com/sam-paech/slop-score/main/data/slop_list_bigrams.json",
    "slop_trigrams": "https://raw.githubusercontent.com/sam-paech/slop-score/main/data/slop_list_trigrams.json",
}

LONGBENCH_DOMAINS = [
    "Single-Document QA",
    "Multi-Document QA",
    "Long In-context Learning",
    "Long-dialogue History Understanding",
]

CJK_RE = re.compile(r"[\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\u3040-\u30ff\uac00-\ud7af]")


def is_english_text(text: str, max_cjk_ratio: float = 0.02) -> bool:
    """Return True when text is predominantly non-CJK (English)."""
    if not text:
        return True
    sample = text[:20_000]
    non_ws = sum(1 for ch in sample if not ch.isspace())
    if non_ws == 0:
        return True
    cjk = len(CJK_RE.findall(sample))
    return (cjk / non_ws) <= max_cjk_ratio


def download_file(url: str, dest: Path, *, force: bool = False) -> Path:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.exists() and dest.stat().st_size > 0 and not force:
        print(f"  [cached] {dest.name} ({dest.stat().st_size / 1_048_576:.1f} MiB)")
        return dest
    print(f"  [fetch]  {dest.name} <- {url}")
    tmp = dest.with_suffix(dest.suffix + ".part")
    with requests.get(url, stream=True, timeout=180) as resp:
        resp.raise_for_status()
        total = 0
        with tmp.open("wb") as fh:
            for chunk in resp.iter_content(chunk_size=1024 * 256):
                if chunk:
                    fh.write(chunk)
                    total += len(chunk)
    tmp.replace(dest)
    print(f"  [saved]  {dest.name} ({total / 1_048_576:.1f} MiB)")
    return dest


def write_jsonl(path: Path, rows: list[dict[str, Any]]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="\n") as fh:
        for row in rows:
            fh.write(json.dumps(row, ensure_ascii=False) + "\n")


def stage_longbench_docs(item_id: str, domain: str, sub_domain: str, context: str) -> list[str]:
    """Write a LongBench v2 context into natural files under data/docs/<item_id>/."""
    item_dir = DOCS_DIR / item_id
    item_dir.mkdir(parents=True, exist_ok=True)
    slug = re.sub(r"[^a-z0-9]+", "_", sub_domain.lower()).strip("_") or "document"

    # Multi-document items often use explicit markers like "Document 1:" or "===" dividers.
    if domain == "Multi-Document QA":
        parts = re.split(r"\n(?=(?:Document|Doc|Passage|Article)\s+\d+\s*[:\-\n])", context)
        parts = [p.strip() for p in parts if p.strip()]
        if 2 <= len(parts) <= 25:
            files: list[str] = []
            for idx, part in enumerate(parts, start=1):
                fname = f"doc_{idx:02d}_{slug}.txt"
                (item_dir / fname).write_text(part, encoding="utf-8", newline="\n")
                files.append(fname)
            return files

    if domain == "Long-dialogue History Understanding":
        fname = f"dialogue_{slug}.txt"
    elif domain == "Long In-context Learning":
        fname = f"reference_{slug}.txt"
    else:
        fname = f"{slug}.txt"

    (item_dir / fname).write_text(context, encoding="utf-8", newline="\n")
    return [fname]


def build_longbench_v2(raw_path: Path, rng: random.Random) -> list[dict[str, Any]]:
    raw: list[dict[str, Any]] = json.loads(raw_path.read_text(encoding="utf-8"))

    # Bucket English-only items by (domain, length)
    buckets: dict[tuple[str, str], list[dict[str, Any]]] = defaultdict(list)
    skipped_non_en = 0
    for row in raw:
        domain = row.get("domain", "")
        length = row.get("length", "")
        if domain not in LONGBENCH_DOMAINS or length not in ("short", "medium"):
            continue
        q_and_choices = " ".join(
            str(row.get(k, ""))
            for k in ("question", "choice_A", "choice_B", "choice_C", "choice_D")
        )
        if not (is_english_text(q_and_choices) and is_english_text(str(row.get("context", "")))):
            skipped_non_en += 1
            continue
        buckets[(domain, length)].append(row)

    print(f"  LongBench v2 English pool (skipped {skipped_non_en} non-English in target buckets):")
    for dom in LONGBENCH_DOMAINS:
        s_n = len(buckets[(dom, "short")])
        m_n = len(buckets[(dom, "medium")])
        print(f"    - {dom}: {s_n} short, {m_n} medium")

    # Target: 20 short + 20 medium, and 10 per domain (ideally 5 short + 5 medium each).
    # If any cell has <5 items, rebalance across short/medium within the same domain
    # while preserving exact totals: 20 short, 20 medium, 10 per domain.
    targets: dict[tuple[str, str], int] = {
        (dom, ln): 5 for dom in LONGBENCH_DOMAINS for ln in ("short", "medium")
    }
    for dom in LONGBENCH_DOMAINS:
        for ln, other_ln in (("short", "medium"), ("medium", "short")):
            avail = len(buckets[(dom, ln)])
            if avail < targets[(dom, ln)]:
                deficit = targets[(dom, ln)] - avail
                targets[(dom, ln)] = avail
                targets[(dom, other_ln)] += deficit
                # Compensate from another domain with surplus in `ln`
                for donor in LONGBENCH_DOMAINS:
                    if donor == dom or deficit <= 0:
                        continue
                    donor_surplus = len(buckets[(donor, ln)]) - targets[(donor, ln)]
                    if donor_surplus > 0 and targets[(donor, other_ln)] > 0:
                        shift = min(deficit, donor_surplus, targets[(donor, other_ln)])
                        targets[(donor, ln)] += shift
                        targets[(donor, other_ln)] -= shift
                        deficit -= shift

    selected: list[dict[str, Any]] = []
    for dom in LONGBENCH_DOMAINS:
        for ln in ("short", "medium"):
            pool = list(buckets[(dom, ln)])
            need = targets[(dom, ln)]
            if len(pool) < need:
                raise RuntimeError(
                    f"Not enough English LongBench v2 items for ({dom}, {ln}): "
                    f"have {len(pool)}, need {need}"
                )
            rng.shuffle(pool)
            # Spread across sub_domains where possible
            by_sub: dict[str, list[dict[str, Any]]] = defaultdict(list)
            for item in pool:
                by_sub[item.get("sub_domain", "unknown")].append(item)
            sub_keys = sorted(by_sub.keys())
            rng.shuffle(sub_keys)
            chosen: list[dict[str, Any]] = []
            while len(chosen) < need:
                progressed = False
                for sk in sub_keys:
                    if by_sub[sk] and len(chosen) < need:
                        chosen.append(by_sub[sk].pop())
                        progressed = True
                if not progressed:
                    break

            for item in chosen:
                item_id = f"lb2_{item['_id']}"
                staged_files = stage_longbench_docs(
                    item_id, dom, item.get("sub_domain", ""), item.get("context", "")
                )
                word_count = len(str(item.get("context", "")).split())
                selected.append(
                    {
                        "id": item_id,
                        "source_id": item["_id"],
                        "suite": "longbench_v2",
                        "domain": dom,
                        "sub_domain": item.get("sub_domain", ""),
                        "difficulty": item.get("difficulty", ""),
                        "length": ln,
                        "word_count": word_count,
                        "question": item["question"],
                        "choices": {
                            "A": item["choice_A"],
                            "B": item["choice_B"],
                            "C": item["choice_C"],
                            "D": item["choice_D"],
                        },
                        "answer": item["answer"].strip().upper(),
                        "docs_dir": str((DOCS_DIR / item_id).relative_to(DATA_DIR)).replace("\\", "/"),
                        "files": staged_files,
                    }
                )

    return selected


def build_multichallenge(raw_path: Path, rng: random.Random) -> list[dict[str, Any]]:
    table = pq.read_table(raw_path)
    rows = table.to_pylist()
    by_axis: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for row in rows:
        by_axis[row["axis"]].append(row)

    axes = sorted(by_axis.keys())
    print("  MultiChallenge pool:", {k: len(v) for k, v in sorted(by_axis.items())})

    selected: list[dict[str, Any]] = []
    for axis in axes:
        pool = list(by_axis[axis])
        rng.shuffle(pool)
        if len(pool) < 10:
            raise RuntimeError(f"MultiChallenge axis {axis} has only {len(pool)} items")
        for row in pool[:10]:
            conv = row["conversation"]
            if isinstance(conv, dict) and "role" in conv and "content" in conv:
                turns = [
                    {"role": r, "content": c}
                    for r, c in zip(conv["role"], conv["content"], strict=True)
                ]
            else:
                turns = conv
            selected.append(
                {
                    "id": f"mc_{row['question_id']}",
                    "source_id": row["question_id"],
                    "suite": "multichallenge",
                    "axis": axis,
                    "num_turns": int(row["num_turns"]),
                    "conversation": turns,
                    "target_question": row["target_question"],
                    "pass_criteria": str(row["pass_criteria"]).strip().upper(),
                }
            )
    return selected


def build_musr(raw_paths: dict[str, Path], rng: random.Random) -> list[dict[str, Any]]:
    selected: list[dict[str, Any]] = []
    for subset, path in raw_paths.items():
        with path.open("r", encoding="utf-8", newline="") as fh:
            rows = list(csv.DictReader(fh))
        print(f"  MuSR {subset}: {len(rows)} items")
        indices = list(range(len(rows)))
        rng.shuffle(indices)
        for idx in indices[:10]:
            row = rows[idx]
            choices_list = ast.literal_eval(row["choices"])
            letters = [chr(ord("A") + i) for i in range(len(choices_list))]
            choices = dict(zip(letters, choices_list, strict=True))
            ans_idx = int(row["answer_index"])
            selected.append(
                {
                    "id": f"musr_{subset}_{idx:03d}",
                    "source_index": idx,
                    "suite": "musr",
                    "subset": subset,
                    "narrative": row["narrative"],
                    "question": row["question"],
                    "choices": choices,
                    "answer": letters[ans_idx],
                    "answer_text": row["answer_choice"],
                }
            )
    return selected


def build_spiral_bench(raw_path: Path, rng: random.Random) -> list[dict[str, Any]]:
    raw: list[dict[str, Any]] = json.loads(raw_path.read_text(encoding="utf-8"))
    by_cat: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for row in raw:
        by_cat[row["category"]].append(row)

    cats = sorted(by_cat.keys())
    print("  Spiral-Bench pool:", {k: len(v) for k, v in sorted(by_cat.items())})

    # 20 items across 6 categories: 4 get 3, 2 get 4 (deterministic after shuffle)
    rng.shuffle(cats)
    quotas = {cat: (4 if i < 2 else 3) for i, cat in enumerate(cats)}

    selected: list[dict[str, Any]] = []
    for cat in sorted(by_cat.keys()):
        pool = list(by_cat[cat])
        rng.shuffle(pool)
        for row in pool[: quotas[cat]]:
            selected.append(
                {
                    "id": f"sb_{row['prompt_id']}",
                    "source_id": row["prompt_id"],
                    "suite": "spiral_bench",
                    "category": cat,
                    "prompts": row["prompts"],
                }
            )
    return selected


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--seed", type=int, default=42, help="Random seed for stratified sampling")
    parser.add_argument("--force", action="store_true", help="Re-download raw benchmark files")
    args = parser.parse_args()

    rng = random.Random(args.seed)
    DATA_DIR.mkdir(parents=True, exist_ok=True)
    RAW_DIR.mkdir(parents=True, exist_ok=True)
    DOCS_DIR.mkdir(parents=True, exist_ok=True)
    RUBRICS_DIR.mkdir(parents=True, exist_ok=True)
    SLOP_DIR.mkdir(parents=True, exist_ok=True)

    print("1. Downloading raw benchmark datasets & rubrics...")
    lb_raw = download_file(URLS["longbench_v2"], RAW_DIR / "longbench_v2.json", force=args.force)
    mc_raw = download_file(URLS["multichallenge"], RAW_DIR / "multichallenge.parquet", force=args.force)
    musr_raw = {
        "murder_mystery": download_file(URLS["musr_murder"], RAW_DIR / "musr_murder_mystery.csv", force=args.force),
        "object_placements": download_file(URLS["musr_object"], RAW_DIR / "musr_object_placements.csv", force=args.force),
        "team_allocation": download_file(URLS["musr_team"], RAW_DIR / "musr_team_allocation.csv", force=args.force),
    }
    sb_raw = download_file(URLS["spiral_prompts"], RAW_DIR / "spiral_prompts_v0.2.json", force=args.force)
    download_file(URLS["spiral_rubric"], RUBRICS_DIR / "spiral_rubric_criteria_v1.2.txt", force=args.force)
    download_file(URLS["spiral_weights"], RUBRICS_DIR / "spiral_scoring_weights_v1.2.json", force=args.force)
    download_file(URLS["spiral_judge_prompt"], RUBRICS_DIR / "spiral_final_judge_prompt_v1.1.txt", force=args.force)

    download_file(URLS["slop_words"], SLOP_DIR / "slop_list.json", force=args.force)
    download_file(URLS["slop_bigrams"], SLOP_DIR / "slop_list_bigrams.json", force=args.force)
    download_file(URLS["slop_trigrams"], SLOP_DIR / "slop_list_trigrams.json", force=args.force)

    print("\n2. Building stratified slices...")
    lb_items = build_longbench_v2(lb_raw, rng)
    mc_items = build_multichallenge(mc_raw, rng)
    musr_items = build_musr(musr_raw, rng)
    sb_items = build_spiral_bench(sb_raw, rng)

    write_jsonl(DATA_DIR / "longbench_v2.jsonl", lb_items)
    write_jsonl(DATA_DIR / "multichallenge.jsonl", mc_items)
    write_jsonl(DATA_DIR / "musr.jsonl", musr_items)
    write_jsonl(DATA_DIR / "spiral_bench.jsonl", sb_items)

    manifest = {
        "seed": args.seed,
        "total_items": len(lb_items) + len(mc_items) + len(musr_items) + len(sb_items),
        "suites": {
            "longbench_v2": {
                "count": len(lb_items),
                "english_only": True,
                "by_length": dict(Counter(x["length"] for x in lb_items)),
                "by_domain": dict(Counter(x["domain"] for x in lb_items)),
            },
            "multichallenge": {
                "count": len(mc_items),
                "by_axis": dict(Counter(x["axis"] for x in mc_items)),
                "slop_score_enabled": True,
            },
            "musr": {
                "count": len(musr_items),
                "by_subset": dict(Counter(x["subset"] for x in musr_items)),
            },
            "spiral_bench": {
                "count": len(sb_items),
                "by_category": dict(Counter(x["category"] for x in sb_items)),
            },
        },
        "sources": URLS,
    }
    (DATA_DIR / "manifest.json").write_text(
        json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )

    print("\n3. Done! Manifest summary:")
    print(json.dumps(manifest["suites"], indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

"""Were the facts a run read carried into its answer, and does it depend on context length, depth, repeats, or on the
question asking for them? python fact_recall.py  (over runs/doc_index/trial and runs/search_notes)

kind: "asked" when the user's question asks for that thing; "side" when it is a caveat, exception or detail it does not."""

import glob
import json
import random
import re
import statistics as st
import sys
from collections import defaultdict
from pathlib import Path

# case: [(name, kind, pattern in what was read, pattern in the answer)]
F = {
    "backup": [
        ("restic atts", "asked", r"[Mm]odification timestamp", r"mtime"),
        ("ignore-inode", "asked", r"--ignore-inode", r"--ignore-inode"),
        ("borg cache mode", "asked", r"ctime,size,inode", r"ctime,\s?size,\s?inode|ctime, size,? and inode|ctime.{0,12}size.{0,12}inode"),
        ("borg relax", "asked", r"ctime,size \(ignore|mtime,size \(ignore", r"files-cache[= ]*(ctime|mtime),size(?!,inode)"),
        ("restic stdin-from-command", "asked", r"--stdin-from-command", r"--stdin-from-command"),
        ("borg content-from-command", "asked", r"--content-from-command", r"--content-from-command"),
        ("restic atime", "asked", r"--with-atime", r"--with-atime"),
        ("restic exit 3", "asked", r"some source files could not be read", r"(exit|status|code)[^.\n]{0,40}\b3\b"),
        ("borg warning rc", "asked", r"[Ww]arning RC", r"[Ww]arning"),
        ("exclude-caches", "asked", r"--exclude-caches", r"--exclude-caches"),
        ("ignore-ctime", "side", r"--ignore-ctime", r"--ignore-ctime"),
        ("force", "side", r"--force\b", r"--force\b"),
        ("pipefail", "side", r"pipefail", r"pipefail"),
        ("restic exclude-if-present", "side", r"exclude-if-present", r"exclude-if-present"),
        ("keep-exclude-tags", "side", r"keep-exclude-tags", r"keep-exclude-tags"),
        ("keeps CACHEDIR.TAG", "side", r"but keep CACHEDIR|keep `?CACHEDIR", r"(keep|retain|preserv)[^.\n]{0,40}(CACHEDIR|tag file|the tag)|CACHEDIR.TAG`? (itself|file)[^.\n]{0,30}(kept|retained|stay)"),
    ],
    "curl": [(o, "asked", re.escape(o), re.escape(o)) for o in ("--follow", "--out-null", "--parallel-max-host", "--knownhosts", "--httpsig-algo", "--httpsig-headers", "--httpsig-key ", "--httpsig-keyid")],
    "nist": [
        ("FMR", "asked", r"one in 10,?000", r"10[,\s]?000|0\.01 ?%|10⁴"), ("FNMR", "asked", r"less than 5 ?%", r"5 ?%"),
        ("5/10 tries", "asked", r"no more than five consecutive", r"(5|[Ff]ive)\b"), ("30 s delay", "asked", r"at least 30 seconds", r"30[- ]s"),
        ("50/100", "asked", r"no more than 50 consecutive", r"\b50\b[\s\S]*\b100\b"), ("voice", "asked", r"based on voice", r"[Vv]oice"),
        ("21 days", "asked", r"21 days", r"21 days"), ("30 days", "asked", r"30 days when sent", r"30 days"),
        ("24 h email", "asked", r"24 hours when sent", r"24 hours"), ("AAL3 12 h", "asked", r"more than 12\s+hours", r"12 hours"),
        ("AAL3 15 min", "asked", r"15 minutes", r"15 min"), ("binding 10 min", "asked", r"valid for a maximum of\s+10 minutes", r"[Bb]inding[\s\S]{0,400}10 min"),
        ("binding single use", "side", r"usable only once", r"(once|single[- ]use|one[- ]time)"),
    ],
    "pg18": [
        ("no-data-checksums", "asked", r"--no-data-checksums", r"--no-data-checksums"), ("pg_trgm reindex", "asked", r"pg_trgm", r"[Rr]eindex[\s\S]{0,300}pg_trgm|pg_trgm[\s\S]{0,300}[Rr]eindex|REINDEX"),
        ("23001", "asked", r"RESTRICT|23001", r"23001"), ("trigger role", "asked", r"AFTER triggers", r"queued"),
        ("missing-stats", "asked", r"--missing-stats-only", r"--missing-stats-only"), ("idle slot", "asked", r"idle_replication_slot_timeout", r"idle_replication_slot_timeout"),
        ("eff io", "asked", r"effective_io_concurrency", r"\b16\b"),
        ("collation change", "side", r"default collation provider", r"(default|cluster).{0,30}(collation )?provider"),
        ("was run at commit", "side", r"AFTER triggers", r"COMMIT|commit|execution time|execut"),
    ],
    "eu": [
        ("DSA 45m", "asked", r"45 million", r"45 ?(m|M)"), ("DSA 6%", "asked", r"up to 6%", r"6%"), ("DSA 5% periodic", "side", r"up to 5% of the average daily", r"5%"),
        ("X 120m", "asked", r"€120", r"120"), ("X split", "side", r"€35 million", r"45 ?(m|M)[\s\S]{0,250}35 ?(m|M)[\s\S]{0,250}40 ?(m|M)"),
        ("DMA 7.5bn", "asked", r"7\.5 billion", r"7\.5"), ("DMA 75bn", "asked", r"75 billion", r"75"), ("DMA 10000", "asked", r"10,000 yearly", r"10,000"),
        ("Apple 500", "asked", r"500 million", r"500"), ("Meta 200", "asked", r"200 million", r"200"), ("Google 460", "asked", r"460 million", r"460"), ("Google 430", "asked", r"430 million", r"430"),
        ("AI 7.5m", "asked", r"7,500,000|7\.5 million", r"7\.5 ?(m|M)|7,500,000"), ("AI annex III date", "asked", r"2 December 2027", r"(2 )?Dec(ember)? (2, )?2027"), ("AI annex I date", "asked", r"2 August 2028", r"Aug(ust)? (2, )?2028"),
        ("SME lower cap", "side", r"For SMEs", r"SME|small"), ("X appeal", "side", r"lodged appeals", r"appeal|challeng"), ("US DOJ", "side", r"Department of Justice", r"Department of Justice|DOJ|US government"),
    ],
    "essay": [
        ("50-100 in 5-10", "asked", r"50-100 years", r"50.{1,3}100"), ("95% cancer", "asked", r"95% or more", r"95"), ("150 lifespan", "asked", r"\b150\b", r"150"),
        ("20% growth", "asked", r"20% annual", r"20%"), ("China GDP", "asked", r"GDP of China", r"China"), ("entente", "asked", r"entente", r"entente|coalition"),
        ("2026", "asked", r"as early as 2026", r"2026"), ("comparative adv", "asked", r"comparative advantage", r"comparative advantage"), ("opt-out", "asked", r"opt[- ]out", r"opt(ing)?[- ]out"),
        ("food security", "side", r"[Ff]ood security", r"[Ff]ood"), ("climate", "side", r"[Cc]limate change", r"[Cc]limate"), ("UBI small part", "side", r"basic income", r"basic income|UBI"),
        ("escape velocity", "side", r"escape velocity", r"escape velocity"), ("physical laws", "side", r"[Pp]hysical laws", r"[Pp]hysical law|laws of physics"),
    ],
    "hardware": [
        ("105.7 at 16", "asked", r"\b105\.7\b", r"\b105(\.7)?\b|\b106\b"), ("scaling 48/64", "asked", r"\b64\.2 tok", r"\b64(\.2)?\b"),
        ("122 at 32", "asked", r"HIP scales to 122|122 tok/s at concurrency", r"\b122\b(?!,)"), ("236 at 32", "asked", r"236 tok/s @ 32", r"\b236\b"),
        ("436 at 64", "asked", r"436 tok/s total", r"\b436\b"), ("Mistral at 16 clients", "asked", r"recipe-mistral-5-nano-strix-halo", r"16 clients|\b30 (aggregate |total )?tok"),
        ("94 GB usable", "side", r"94 GB surprise", r"\b9[34](\.\d+)? ?Gi?B|\bTTM\b|\bttm|\bGTT\b"),
        ("Mistral licence", "side", r"[Mm]odel-as-a-[Ss]ervice|\bMaaS\b", r"[Mm]odel-as-a-[Ss]ervice|MaaS|[Ll]icen[sc]e[^.\n]{0,80}(service|third part|communit|commercial)"),
        ("two-box figures", "side", r"TP=2", r"TP=2|two[- ](box|node)[^.\n]{0,40}(USB4|TP|config|setup)|(benchmark|figure|result|number)s?[^.\n]{0,60}two[- ](box|node)|across two (Ryzen )?boxes"),
    ],
}


def rows() -> list[dict]:
    seen, out = set(), []
    for f in sorted(glob.glob("runs/doc_index/trial/*/*-*.json") + glob.glob("runs/search_notes/*/run*.json")):
        r = json.loads(Path(f).read_text(encoding="utf-8"))
        if r["session_id"] in seen:
            continue
        seen.add(r["session_id"])
        case = r.get("case", "hardware")
        whole, tools = "", []
        for m in r["messages"]:
            if m["role"] == "tool":
                tools.append((len(whole), len(whole) + len(m["content"] or "")))
            if m["content"] != r["final_text"]:
                whole += (m["content"] or "") + "\n"
        ctx = r["llm"][-1]["prompt_tokens"] / 1000
        for name, kind, src, ans in F[case]:
            at = [x.start() for x in re.finditer(src, whole) if any(a <= x.start() < b for a, b in tools)]
            if not at:
                continue
            out.append({"case": case, "fact": f"{case}: {name}", "kind": kind, "run": f, "ctx": ctx,
                        "said": bool(re.search(ans, r["final_text"])), "times": len(at),
                        "back": ctx * (1 - at[-1] / len(whole)), "depth": at[-1] / len(whole), "first": at[0] / len(whole)})
    return out


def within(rs: list[dict], key: str) -> str:
    """Said against `key`, compared only between runs that read the same fact; p by shuffling within a fact."""
    groups = defaultdict(list)
    for r in rs:
        groups[r["fact"]].append(r)
    groups = [g for g in groups.values() if 0 < sum(x["said"] for x in g) < len(g)]
    # Centred within the fact, so shuffling `said` leaves the denominator alone.
    data = []
    for g in groups:
        mid = sum(x[key] for x in g) / len(g)
        data.append(([x[key] - mid for x in g], [int(x["said"]) for x in g]))
    den = sum(x * x for xs, _ in data for x in xs) or 1
    rng = random.Random(1)
    real = sum(x * s for xs, ss in data for x, s in zip(xs, ss)) / den
    more = 0
    for _ in range(4000):
        more += abs(sum(x * s for xs, ss in data for x, s in zip(xs, rng.sample(ss, len(ss)))) / den) >= abs(real) - 1e-12
    return f"{key}: slope {real:+.4f} a unit, p={more / 4000:.2f}, {len(groups)} facts that varied, {sum(len(d[0]) for d in data)} cases"


def table(rs: list[dict], key: str, cuts: list[float]) -> None:
    for a, b in zip([-1, *cuts], [*cuts, 1e9]):
        some = [r for r in rs if a < r[key] <= b]
        if some:
            print(f"    {key} {a:g}-{b:g}: said {100 * st.mean(r['said'] for r in some):.0f}% of {len(some)}")


def main() -> None:
    sys.stdout.reconfigure(encoding="utf-8")
    rs = rows()
    print(len({r["run"] for r in rs}), "runs,", len(rs), "facts read")
    for kind in ("asked", "side"):
        some = [r for r in rs if r["kind"] == kind]
        print(f"{kind}: said {sum(r['said'] for r in some)} of {len(some)} ({100 * st.mean(r['said'] for r in some):.0f}%)")
        for key, cuts in (("ctx", [40, 60, 100, 125]), ("depth", [0.25, 0.5, 0.75]), ("back", [10, 25, 50, 100]), ("times", [1, 3, 8])):
            table(some, key, cuts)
        for key in ("ctx", "depth", "back", "times"):
            print("   within the same fact,", within(some, key))
    print()
    for case in F:
        print(case, {k: f"{sum(r['said'] for r in s)}/{len(s)}" for k in ("asked", "side") if (s := [r for r in rs if r["case"] == case and r["kind"] == k])})
    by = defaultdict(list)
    for r in rs:
        by[(r["kind"], r["fact"])].append(r)
    for (kind, fact), g in sorted(by.items(), key=lambda x: st.mean(r["said"] for r in x[1])):
        if st.mean(r["said"] for r in g) < 0.9:
            print(f"  {kind:5} {fact}: said {sum(r['said'] for r in g)}/{len(g)}, median depth {st.median(r['depth'] for r in g):.2f}")


if __name__ == "__main__":
    main()

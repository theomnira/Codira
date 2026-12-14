#!/usr/bin/env python3
"""Measures proof time over the whole corpus: the standard library, the
examples, the evaluation workloads and the programs embedded in the tests.

    python3 scripts/proof_corpus.py                     # cold, warm, no cache
    python3 scripts/proof_corpus.py --portfolio          # + every installed solver
    python3 scripts/proof_corpus.py --stability 8        # + the stability sweep
    python3 scripts/proof_corpus.py --codira target/release/codira --json out.json

Each unit is a directory of sources `codira check --path` can read. The
tests' programs are the raw string literals of `crates/*/tests/*.rs` that
use contract syntax; they are written to a temporary directory, one package
per program. For every unit the script runs `codira check` with no cache,
with an empty cache (cold) and again with that cache (warm), and sums what
the verifier reports: the time spent deciding obligations, and how many.
Solver time is the sum of Z3 work, which is the same in a debug and a
release build of `codira`; the front end's share is not counted.
"""

import argparse
import json
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CONTRACT = re.compile(r"\b(ensures|requires|invariant|decreases)\b")
RAW = re.compile(r'r(#+)"(.*?)"\1', re.DOTALL)
TOOK = re.compile(r"deciding (\d+) obligation\(s\) took ([0-9.]+)s")
CACHE = re.compile(r"(\d+) replayed, (\d+) not cached, (\d+) brittle, (\d+) stored")


STR = re.compile(r'"((?:[^"\\\\]|\\\\.)*)"', re.DOTALL)
COUNTER = "\n    class Counter { n: i64 }\n    class Other { m: i64 }\n"


def heap_units(tmp: Path):
    """The sources of the heap-model tests: ordinary string literals that
    declare functions with contracts."""
    path = ROOT / "crates/codira_hir/src/verify/heap_tests.rs"
    if not path.exists():
        return []
    found = []
    for i, m in enumerate(STR.finditer(path.read_text())):
        body = bytes(m.group(1), "utf-8").decode("unicode_escape", errors="ignore")
        if "func " in body and CONTRACT.search(body) or "modifies" in body:
            if "Counter" in body and "class Counter" not in body:
                body = COUNTER + body
            d = tmp / f"heap_{i}" / "src"
            d.mkdir(parents=True)
            (d / "mod.code").write_text(body)
            found.append((f"heap#{i}", d))
    return found


def units(tmp: Path):
    found = [("std", ROOT / "std")]
    for example in sorted((ROOT / "examples").glob("*/")):
        for src in sorted(example.glob("**/src")):
            found.append((f"examples/{example.name}", src))
    for src in sorted((ROOT / "eval/workloads").glob("*/v*/src")):
        found.append((f"eval/{src.parent.parent.name}/{src.parent.name}", src))
    found += heap_units(tmp)
    count = 0
    for path in sorted(ROOT.glob("crates/*/tests/*.rs")):
        for i, m in enumerate(RAW.finditer(path.read_text())):
            body = m.group(2)
            if CONTRACT.search(body) and "func " in body:
                d = tmp / f"{path.stem}_{i}" / "src"
                d.mkdir(parents=True)
                (d / "mod.code").write_text(body)
                found.append((f"tests/{path.stem}#{i}", d))
                count += 1
    return found


def run(codira, src, extra):
    started = time.monotonic()
    out = subprocess.run(
        [codira, "check", "--path", str(src), "--no-counterexample-tests", "--proof-stats", *extra],
        capture_output=True,
        text=True,
    )
    wall = time.monotonic() - started
    m = TOOK.search(out.stdout)
    c = CACHE.search(out.stdout)
    return {
        "obligations": int(m.group(1)) if m else 0,
        "proof_s": float(m.group(2)) if m else 0.0,
        "wall_s": wall,
        "cache": [int(x) for x in c.groups()] if c else None,
    }


def total(rows, key):
    return sum(r[key] for r in rows)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--codira", default=str(ROOT / "target/debug/codira"))
    ap.add_argument("--portfolio", action="store_true", help="also time the fallback portfolio")
    ap.add_argument("--stability", type=int, default=0)
    ap.add_argument("--min-cost", type=int, default=0,
                    help="store only proofs costing at least this many Z3 resource units")
    ap.add_argument("--json", help="write the per-unit numbers here")
    ap.add_argument("--cache-dir", help="keep the proof cache here (default: a temporary directory)")
    ap.add_argument("--ci", action="store_true",
                    help="exit non-zero on a brittle replay in the warm run, or any unstable query "
                         "(needs --stability)")
    args = ap.parse_args()

    result = {}
    with tempfile.TemporaryDirectory() as t:
        tmp = Path(t)
        all_units = units(tmp)
        for label, src in all_units:
            base = Path(args.cache_dir) if args.cache_dir else tmp / "cache"
            cache = base / label.replace("/", "_").replace("#", "_")
            row = {"none": run(args.codira, src, [])}
            cached = ["--proof-cache", str(cache), "--proof-cache-min-cost", str(args.min_cost)]
            row["cold"] = run(args.codira, src, cached)
            row["warm"] = run(args.codira, src, cached)
            if args.portfolio:
                row["portfolio"] = run(args.codira, src, ["--portfolio", "auto"])
            result[label] = row

        live = {k: v for k, v in result.items() if v["none"]["obligations"] > 0}
        print(f"{len(result)} units, {len(live)} with proof obligations")
        print(f"{'mode':<12}{'obligations':>12}{'proof s':>10}{'wall s':>10}")
        for mode in ("none", "cold", "warm", "portfolio"):
            rows = [v[mode] for v in live.values() if mode in v]
            if rows:
                print(
                    f"{mode:<12}{total(rows, 'obligations'):>12}"
                    f"{total(rows, 'proof_s'):>10.3f}{total(rows, 'wall_s'):>10.2f}"
                )
        bad = 0
        replayed = sum(v["warm"]["cache"][0] for v in live.values() if v["warm"]["cache"])
        brittle = sum(v["warm"]["cache"][2] for v in live.values() if v["warm"]["cache"])
        print(f"warm run: {replayed} proofs replayed, {brittle} brittle")
        for label in result:
            if result[label]["none"]["obligations"] == 0 and label == "std":
                print("std has no proof obligations of its own to decide")
        if args.stability:
            for label, src in all_units:
                if result[label]["none"]["obligations"] == 0:
                    continue
                out = subprocess.run(
                    [args.codira, "check", "--path", str(src), "--no-counterexample-tests",
                     "--stability", str(args.stability)],
                    capture_output=True, text=True)
                for line in out.stdout.splitlines():
                    if line.startswith("unstable:"):
                        bad += 1
                        print(f"{label}: {line}")
            print(f"stability sweep x{args.stability}: {bad} unstable queries")
    if args.json:
        Path(args.json).write_text(json.dumps(result, indent=1))
    if args.ci:
        failed = brittle > 0 or (args.stability and bad > 0)
        print("proof gate:", "FAIL" if failed else "pass")
        return 1 if failed else 0
    return 0


if __name__ == "__main__":
    sys.exit(main())

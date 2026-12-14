#!/usr/bin/env python3
# Copyright (c) 2026 Omnira CJSC
# Author: Tunjay Akbarli
# Date: December 14, 2026
#
# Functionality:
# - Measures Cascade's ownership operations (`codira build --cascade`)
#   against the same program built without them, on AURORA kernels
#   (`benches/aurora/`): each workload is built twice with the same compiler,
#   both builds run under the same AURORA host and heap cap, interleaved in
#   a shuffled order every round, and the check values must agree.
# - Reports, per kernel and build, the median time with a bootstrap 95%
#   interval and the on/off ratio, the peak resident set, the peak GC heap,
#   the collection count, the bytes allocated, and what Cascade released
#   (objects, bytes, refusals).
#
#   python3 scripts/cascade_ab.py                        # the default kernels
#   python3 scripts/cascade_ab.py --only graph. --runs 5
#
# Needs a release `codira` (`cargo build --release -p codira`); builds the
# AURORA host itself. Standard library only.

import argparse
import json
import os
import random
import shutil
import statistics
import subprocess
import sys
import time
import tomllib

ROOT = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
SUITE = os.path.join(ROOT, "benches", "aurora")

DEFAULT_KERNELS = [
    "graph.binary_trees", "graph.cyclic_graph", "graph.linked_list",
    "server.requests", "server.long_run_heap_128",
    "regions.list_heap", "regions.scratch_arrays_heap",
    "collections.map_filter_sum_eager", "collections.map_collect",
    "collections.filter_collect", "collections.push_10m",
]


def log(*a):
    print(*a, file=sys.stderr, flush=True)


def kernels_of(suite, wanted):
    defaults = suite["defaults"]
    out = []
    for w in suite["workload"]:
        for k in w["kernels"]:
            kid = f"{w['name']}.{k['name']}"
            if "codira" in k.get("expected_failure", {}):
                continue  # known not to complete (see suite.toml)
            if any(kid == x or (x.endswith(".") and kid.startswith(x)) for x in wanted):
                out.append({
                    "id": kid, "workload": w["name"],
                    "entry": k.get("entry", k["name"]),
                    "args": [str(a) for a in k.get("args", [])],
                    "limit": k.get("heap_limit_mb", w.get("heap_limit_mb", defaults["heap_limit_mb"])),
                })
    return out


def build(codira, workload, cascade, work):
    wdir = os.path.join(SUITE, workload)
    env = dict(os.environ, CODIRA_CASCADE="1" if cascade else "0")
    cmd = [codira, "build", "-O", "3", "--manifest-path", os.path.join(wdir, "codira.toml")]
    p = subprocess.run(cmd, env=env, capture_output=True, text=True)
    if p.returncode != 0:
        sys.exit(f"{workload} ({'on' if cascade else 'off'}) does not build:\n{p.stderr[-2000:]}")
    dst = os.path.join(work, f"{workload}-{'on' if cascade else 'off'}")
    shutil.rmtree(dst, ignore_errors=True)
    shutil.copytree(os.path.join(wdir, "target"), dst,
                    ignore=shutil.ignore_patterns(".codira*", "*.codira-tmp"))
    return os.path.join(dst, "mod.codiralib")


def run(host, lib, k, timeout):
    env = dict(os.environ, AURORA_HEAP_LIMIT_MB=str(k["limit"]))
    start = time.monotonic()
    p = subprocess.Popen([host, lib, k["entry"]] + k["args"], env=env,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        out, err = p.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        p.kill()
        return None, "timed out"
    if p.returncode != 0:
        return None, f"exit status {p.returncode}: {err.decode(errors='replace')[-400:]}"
    values = {}
    for line in out.decode(errors="replace").splitlines():
        if line.startswith("@@"):
            for pair in line[2:].split():
                key, _, value = pair.partition("=")
                values[key] = value
    values["wall_s"] = time.monotonic() - start
    return values, None


def ci(xs, rng, n=2000):
    meds = sorted(statistics.median(rng.choices(xs, k=len(xs))) for _ in range(n))
    return meds[int(0.025 * n)], meds[int(0.975 * n) - 1]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", action="append", default=[])
    ap.add_argument("--runs", type=int, default=7)
    ap.add_argument("--codira", default=os.path.join(ROOT, "target", "release", "codira"))
    ap.add_argument("--work", default=os.path.join(ROOT, "target", "cascade_ab"))
    ap.add_argument("--timeout", type=float, default=600)
    ap.add_argument("--seed", type=int, default=20261214)
    ap.add_argument("--json", help="write every sample here")
    args = ap.parse_args()
    rng = random.Random(args.seed)
    suite = tomllib.load(open(os.path.join(SUITE, "suite.toml"), "rb"))
    kernels = kernels_of(suite, args.only or DEFAULT_KERNELS)
    if not kernels:
        sys.exit("no kernel matches")
    os.makedirs(args.work, exist_ok=True)

    env = dict(os.environ, CARGO_TARGET_DIR=os.path.join(ROOT, "target"))
    env.setdefault("LLVM_SYS_221_PREFIX", "/usr/lib/llvm-22")
    log("building the AURORA host")
    subprocess.run(["cargo", "build", "--release", "--manifest-path",
                    os.path.join(SUITE, "host", "Cargo.toml")], env=env, check=True,
                   capture_output=True)
    host = os.path.join(ROOT, "target", "release", "aurora_host")

    libs = {}
    for w in sorted({k["workload"] for k in kernels}):
        for cascade in (False, True):
            log(f"building {w} ({'on' if cascade else 'off'})")
            libs[(w, cascade)] = build(args.codira, w, cascade, args.work)

    samples = {(k["id"], c): [] for k in kernels for c in (False, True)}
    jobs = [(k, c) for k in kernels for c in (False, True)]
    for rnd in range(-1, args.runs):
        order = list(jobs)
        rng.shuffle(order)
        for k, c in order:
            values, error = run(host, libs[(k["workload"], c)], k, args.timeout)
            if error:
                sys.exit(f"{k['id']} ({'on' if c else 'off'}): {error}")
            if rnd >= 0:
                samples[(k["id"], c)].append(values)
        log(f"round {rnd + 1}/{args.runs} done" if rnd >= 0 else "warm-up done")

    def med(xs, key):
        vals = [float(x[key]) for x in xs if key in x]
        return statistics.median(vals) if vals else float("nan")

    print("| kernel | time off (ms) | time on (ms) | on/off [95% CI] | peak RSS off/on (MiB) | "
          "peak GC heap off/on (MiB) | collections off/on | released (objects, MiB) |")
    print("|---|---|---|---|---|---|---|---|")
    for k in kernels:
        off, on = samples[(k["id"], False)], samples[(k["id"], True)]
        checks = {x.get("check") for x in off} | {x.get("check") for x in on}
        if len(checks) != 1:
            sys.exit(f"{k['id']}: check values differ: {checks}")
        a = [float(x["ns"]) for x in off]
        b = [float(x["ns"]) for x in on]
        lo, hi = ci([y / statistics.median(a) for y in b], rng)
        print(f"| {k['id']} | {statistics.median(a) / 1e6:.1f} | {statistics.median(b) / 1e6:.1f} | "
              f"{statistics.median(b) / statistics.median(a):.3f} [{lo:.3f}, {hi:.3f}] | "
              f"{med(off, 'rss_peak_kb') / 1024:.1f} / {med(on, 'rss_peak_kb') / 1024:.1f} | "
              f"{med(off, 'gc_peak_heap_bytes') / 2**20:.1f} / {med(on, 'gc_peak_heap_bytes') / 2**20:.1f} | "
              f"{med(off, 'gc_collections'):.0f} / {med(on, 'gc_collections'):.0f} | "
              f"{med(on, 'cascade_released'):.0f}, {med(on, 'cascade_released_bytes') / 2**20:.1f} "
              f"(refused {med(on, 'cascade_refused'):.0f}) |")
    if args.json:
        json.dump({f"{kid}:{'on' if c else 'off'}": s for (kid, c), s in samples.items()},
                  open(args.json, "w"), indent=1)


if __name__ == "__main__":
    main()

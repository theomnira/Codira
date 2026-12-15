#!/usr/bin/env python3
"""Measures the update case studies: proof time and re-check time.

    python3 examples/updates/measure.py <path to the codira binary> [out_dir]

Each update is proved PROVE_RUNS times and its certificate re-checked
CHECK_RUNS times, interleaved; the table reports the minimum and the median
of the times the commands print themselves ("proved in", "re-checked in"),
which exclude building the two versions. Prints a Markdown table.
"""
import json
import os
import re
import statistics
import subprocess
import sys
import tempfile

PROVE_RUNS = 10
CHECK_RUNS = 25
HERE = os.path.dirname(os.path.abspath(__file__))
UPDATES = [
    ("Rate limiter: bug fix (v1 to v2)", "rate_limiter/v1", "rate_limiter/v2"),
    ("Rate limiter: wrong cleanup (v2 to v3)", "rate_limiter/v2", "rate_limiter/v3_offbyone"),
    ("Rate limiter: cosmetic (v2 to v4)", "rate_limiter/v2", "rate_limiter/v4_cosmetic"),
    ("Ledger: layout change (v1 to v2)", "ledger/v1", "ledger/v2"),
    ("Ledger: units change (v1 to v3)", "ledger/v1", "ledger/v3_units"),
    ("Ledger: heap refactor (v1 to v4)", "ledger/v1", "ledger/v4_refactor"),
    ("Ledger: changed write (v1 to v5)", "ledger/v1", "ledger/v5_bonus"),
]


def run(args):
    out = subprocess.run(args, capture_output=True, text=True)
    return out.returncode, out.stdout + out.stderr


def ms(pattern, text):
    m = re.search(pattern, text)
    return float(m.group(1)) if m else None


def fmt(values):
    if not values:
        return "n/a"
    return f"{min(values):.0f} / {statistics.median(values):.0f}"


def main():
    codira = os.path.abspath(sys.argv[1])
    root = sys.argv[2] if len(sys.argv) > 2 else tempfile.mkdtemp()
    print("| Update | Outcome | Obligations (identity / queries) | Level | Prove (ms) | Re-check (ms) | Certificate |")
    print("|:--|:--|--:|--:|--:|--:|--:|")
    for label, old, new in UPDATES:
        out_dir = os.path.join(root, new.replace("/", "_"))
        prove_ms, check_ms, build_ms = [], [], []
        status = None
        for i in range(max(PROVE_RUNS, CHECK_RUNS)):
            if i < PROVE_RUNS:
                status, text = run([codira, "update", "prove", os.path.join(HERE, old),
                                    os.path.join(HERE, new), "-o", out_dir])
                prove_ms.append(ms(r"proved in ([0-9.]+) ms", text))
                build_ms.append(ms(r"built both versions in ([0-9.]+) ms", text))
            if status == 0:
                _, text = run([codira, "update", "check", os.path.join(out_dir, "update.cert.json")])
                check_ms.append(ms(r"re-checked in ([0-9.]+) ms", text))
        cert_path = os.path.join(out_dir, "update.cert.json")
        cert = json.load(open(cert_path))
        obligations = cert["obligations"]
        identical = sum(1 for o in obligations if o.get("identical"))
        queries = sum(len(o["queries"]) for o in obligations)
        outcome = "certified" if status == 0 else "refused: " + cert["rejections"][0]["reason"]["why"]
        print(f"| {label} | {outcome} | {len(obligations)} ({identical} / {queries}) | {cert['level']} "
              f"| {fmt(prove_ms)} | {fmt(check_ms) if status == 0 else 'n/a'} "
              f"| {os.path.getsize(cert_path) / 1024:.1f} KiB |")
        print(f"<!-- {label}: building both versions {fmt(build_ms)} ms -->")


if __name__ == "__main__":
    main()

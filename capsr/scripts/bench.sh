#!/usr/bin/env bash
# Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Benchmark: startup time and distinct physical page count for K = 2, 8 and 32 synthetic runtime versions, capsr shared loading versus naive per-version file mapping; prints a table and writes JSON.
#
# Usage: scripts/bench.sh [--k 2,8,32] [--runs N] [--json-out FILE]
#   --runs N          loads timed per mode and K (default 21, median reported)
#   --json-out FILE   JSON results (default target/capsr-bench.json)
#   CAPSR_SKIP_BUILD=1  do not rebuild first
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ks="2,8,32"
args=()
json="$root/target/capsr-bench.json"
while [ $# -gt 0 ]; do
    case "$1" in
        --k) shift; ks="${1:?--k needs a list}" ;;
        --json-out) shift; json="${1:?--json-out needs a file}" ;;
        -h|--help) sed -n '2,8p' "$0"; exit 0 ;;
        *) args+=("$1") ;;
    esac
    shift
done
maxk="$(echo "$ks" | tr ',' '\n' | sort -n | tail -1)"

if [ -z "${CAPSR_SKIP_BUILD:-}" ]; then
    "$root/scripts/build_all.sh" --synthetic "$maxk" --no-check >/dev/null
fi

parent="${CAPSR_WORK:-${TMPDIR:-/tmp}/capsr-work}"
mkdir -p "$parent" "$(dirname "$json")"
exec "$root/target/release/capsr-verify" bench --k "$ks" --json-out "$json" --workdir "$parent" ${args[@]+"${args[@]}"}

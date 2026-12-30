#!/usr/bin/env bash
# Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Builds everything and runs every automated check of the prototype: static runtime proofs, cargo tests, capsr-verify all, the 64 MiB big-binary smoke test and a quick benchmark.
#
# Usage: scripts/run_all.sh [--no-tests] [--no-bench] [--bigbin-size SIZE]
#   --bigbin-size SIZE   size for the big-binary step (default 64M; use 1G for the full run)
# Exit status is 0 only if every step passed.
set -uo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tests=1
bench=1
bigsize=64M
while [ $# -gt 0 ]; do
    case "$1" in
        --no-tests) tests=0 ;;
        --no-bench) bench=0 ;;
        --bigbin-size) shift; bigsize="${1:?--bigbin-size needs a value}" ;;
        -h|--help) sed -n '2,7p' "$0"; exit 0 ;;
        *) echo "run_all.sh: unknown argument $1" >&2; exit 2 ;;
    esac
    shift
done

names=()
codes=()
step() {
    local name="$1"; shift
    echo
    echo "=================== $name"
    "$@"
    local c=$?
    names+=("$name"); codes+=("$c")
    return 0
}

export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
export RUSTFLAGS="${CAPSR_RUSTFLAGS:-}"

step "build (runtime, static proofs, workspace, 8 synthetic versions)" "$root/scripts/build_all.sh" --synthetic 8
if [ "$tests" = 1 ]; then
    step "cargo test --workspace" bash -c "cd '$root' && cargo test --release --workspace"
fi
step "capsr-verify all" "$root/target/release/capsr-verify" all
step "bigbin ($bigsize)" env CAPSR_SKIP_BUILD=1 "$root/scripts/bigbin.sh" --size "$bigsize"
if [ "$bench" = 1 ]; then
    step "bench (K=2,8)" env CAPSR_SKIP_BUILD=1 "$root/scripts/bench.sh" --k 2,8 --runs 7
fi

echo
echo "=================== summary"
fail=0
for i in "${!names[@]}"; do
    if [ "${codes[$i]}" = 0 ]; then s=ok; else s="FAILED (exit ${codes[$i]})"; fail=1; fi
    printf '  %-62s %s\n' "${names[$i]}" "$s"
done
exit "$fail"

#!/usr/bin/env bash
# Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Builds everything: the mock runtime images (rt_v22, rt_v30, optional synthetic set), their static proofs, and the cargo workspace in release mode.
#
# Usage: scripts/build_all.sh [--synthetic K] [--no-check]
# The cargo build is isolated from any cargo config of enclosing directories
# by setting RUSTFLAGS explicitly (override with CAPSR_RUSTFLAGS).
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
synthetic=0
check=1
while [ $# -gt 0 ]; do
    case "$1" in
        --synthetic) shift; synthetic="${1:?--synthetic needs K}" ;;
        --no-check) check=0 ;;
        -h|--help) sed -n '2,7p' "$0"; exit 0 ;;
        *) echo "build_all.sh: unknown argument $1" >&2; exit 2 ;;
    esac
    shift
done

echo "== rt: real versions"
"$root/rt/build.sh" 22 30
if [ "$synthetic" != 0 ]; then
    echo "== rt: $synthetic synthetic versions"
    "$root/rt/build.sh" --synthetic "$synthetic"
fi
if [ "$check" = 1 ]; then
    echo "== rt: static and dlopen checks"
    "$root/rt/check.sh" "$root/rt/build"
fi

echo "== cargo build --release"
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0
export RUSTFLAGS="${CAPSR_RUSTFLAGS:-}"
(cd "$root" && cargo build --release --locked --workspace)
echo "build_all.sh: done; binaries in $root/target/release"

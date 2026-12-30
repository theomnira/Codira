#!/usr/bin/env bash
# Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Runs the big-binary test (capsr-verify bigbin): two generated images with 90% page overlap are packed, served and loaded; prints a compact summary and one JSON line, then removes every temporary file.
#
# Usage: scripts/bigbin.sh [--smoke] [--size SIZE] [capsr-verify bigbin options...]
#   SIZE=2G scripts/bigbin.sh        size of each image's executable segment (default 1G)
#   --smoke                          64M images (fast check)
#   CAPSR_WORK=DIR                   where temporary files go (needs about 3.5 x SIZE
#                                    free; default $TMPDIR/capsr-work)
#   CAPSR_SKIP_BUILD=1               do not rebuild first
# Exit status is 0 only if every check passed.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
size="${SIZE:-1G}"
args=()
while [ $# -gt 0 ]; do
    case "$1" in
        --smoke) size=64M ;;
        --size) shift; size="${1:?--size needs a value}" ;;
        -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
        *) args+=("$1") ;;
    esac
    shift
done

if [ -z "${CAPSR_SKIP_BUILD:-}" ]; then
    "$root/scripts/build_all.sh" --no-check >/dev/null
fi

parent="${CAPSR_WORK:-${TMPDIR:-/tmp}/capsr-work}"
mkdir -p "$parent"
work="$(mktemp -d "$parent/bigbin.XXXXXX")"
cleanup() { rm -rf "$work"; }
trap cleanup EXIT INT TERM

echo "bigbin.sh: size $size per image, work dir $work"
status=0
"$root/target/release/capsr-verify" bigbin --size "$size" --workdir "$work" ${args[@]+"${args[@]}"} || status=$?
rm -rf "$work"
echo "bigbin.sh: temporary files removed (exit $status)"
exit "$status"

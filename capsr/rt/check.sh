#!/usr/bin/env bash
# Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Static and dynamic proofs for the mock runtime images (core identity, placement, relocation freedom, shim divergence, DWARF + build-id, dlopen behaviour).
#
# Usage: rt/check.sh [BUILD_DIR]   (expects rt_v22.so and rt_v30.so built by build.sh)
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
b="${1:-$here/build}"
a="$b/rt_v22.so"
c="$b/rt_v30.so"
fail=0
ok() { echo "PASS  $*"; }
bad() { echo "FAIL  $*"; fail=1; }

sec() { # file section -> "offset addr size" in decimal (mawk has no strtonum)
    local off addr size
    read -r off addr size <<<"$(readelf -SW "$1" | awk -v want="$2" '/^ *\[ *[0-9]+\]/ { sub(/^ *\[ *[0-9]+\] */, ""); if ($1 == want) { print $4, $3, $5; exit } }')"
    [ -n "$size" ] || { echo "section $2 missing in $1" >&2; exit 1; }
    echo "$((16#$off)) $((16#$addr)) $((16#$size))"
}

read -r aoff aaddr asize <<<"$(sec "$a" .capsr_core)"
read -r coff caddr csize <<<"$(sec "$c" .capsr_core)"
echo "v22 .capsr_core: offset=$aoff vaddr=$aaddr size=$asize"
echo "v30 .capsr_core: offset=$coff vaddr=$caddr size=$csize"
if [ "$aoff" = "$coff" ] && [ "$aaddr" = "$caddr" ] && [ "$asize" = "$csize" ] && [ $((aoff % 4096)) = 0 ] && [ "$aoff" = "$aaddr" ]; then
    ok "core at the same page-aligned file offset and vaddr in both images"
else
    bad "core placement differs"
fi
[ "$asize" -ge 131072 ] && ok "core is $asize bytes ($((asize / 4096)) pages) >= 128 KiB" || bad "core too small"

if cmp -s <(head -c $((aoff + asize)) "$a" | tail -c "$asize") <(head -c $((coff + csize)) "$c" | tail -c "$csize"); then
    ok "core bytes identical (cmp over $asize bytes)"
else
    bad "core bytes differ"
fi

# The core segment must hold nothing but .capsr_core.
core_seg="$(readelf -lW "$a" | awk '/Section to Segment mapping/ {m=1; next} m && $1 == "01" {print $2, $3}')"
[ "$core_seg" = ".capsr_core " ] || [ "$core_seg" = ".capsr_core" ] && ok "PT_LOAD #1 contains only .capsr_core" || bad "core segment has: $core_seg"

# Dynamic relocations: only R_X86_64_RELATIVE, none inside the core.
for f in "$a" "$c"; do
    types="$(readelf -rW "$f" | awk '/R_X86_64_/ {print $3}' | sort -u | tr '\n' ' ')"
    [ "$types" = "R_X86_64_RELATIVE " ] && ok "$(basename "$f"): relocation types: $types" || bad "$(basename "$f"): relocation types: $types"
    inside=0
    for o in $(readelf -rW "$f" | awk '/R_X86_64_/ {print $1}'); do
        o=$((16#$o))
        if [ $((o + 8)) -gt "$aaddr" ] && [ "$o" -lt $((aaddr + asize)) ]; then inside=$((inside + 1)); fi
    done
    [ "$inside" = 0 ] && ok "$(basename "$f"): no dynamic relocation targets the core" || bad "$(basename "$f"): $inside relocations hit the core"
    readelf -SW "$f" | grep -Eq ' \.(got|plt|got\.plt) ' && bad "$(basename "$f") has GOT/PLT" || ok "$(basename "$f"): no GOT/PLT"
    n="$(readelf --dyn-syms -W "$f" | awk '$5 == "GLOBAL" || $5 == "WEAK" {print $8}' | tr '\n' ' ')"
    [ "$n" = "capsr_entry " ] && ok "$(basename "$f"): only exported dynsym is capsr_entry" || bad "$(basename "$f"): exports: $n"
done

# The core object itself: no rodata/data/bss, no undefined symbols.
if grep -Eq ' \.rodata' <<<"$(readelf -SW "$b/core.o")"; then bad "core.o has .rodata"; else ok "core.o has no .rodata section"; fi
[ -z "$(nm -u "$b/core.o")" ] && ok "core.o has no undefined symbols (no libc, no GOT)" || bad "core.o has undefined symbols"

# CJT: 64 slots x 16 bytes, jmp rel32 + int3 padding.
first="$(objdump -d --start-address="$aaddr" --stop-address=$((aaddr + 32)) "$a" | grep -E '^\s+[0-9a-f]+:' | sed -n '1,3p')"
echo "$first"
grep -qE 'e9( [0-9a-f]{2}){4}\s+jmp' <<<"${first%%$'\n'*}" && ok "CJT slot 0 is jmp rel32" || bad "CJT slot 0 encoding"
slots="$(objdump -d --start-address="$aaddr" --stop-address=$((aaddr + 1024)) "$a" | grep -cE '^\s+[0-9a-f]+:\s+e9 ')"
[ "$slots" = 64 ] && ok "CJT has 64 jmp rel32 slots in the first 1024 bytes" || bad "CJT slot count $slots"

# Shim pages differ.
read -r toff _ tsize <<<"$(sec "$a" .text)"
if cmp -s <(head -c $((toff + tsize)) "$a" | tail -c "$tsize") <(head -c $((toff + tsize)) "$c" | tail -c "$tsize"); then
    bad "shim .text identical"
else
    ok "shim .text differs between v22 and v30"
fi

# DWARF and build-id.
for v in 22 30; do
    so="$b/rt_v$v.so"; dbg="$b/rt_v$v.debug"
    id_so="$(readelf -n "$so" | awk '/Build ID/ {print $3}')"
    id_dbg="$(readelf -n "$dbg" | awk '/Build ID/ {print $3}')"
    [ -n "$id_so" ] && [ "$id_so" = "$id_dbg" ] && ok "rt_v$v build-id $id_so preserved in .debug" || bad "rt_v$v build-id mismatch"
    grep -q '\.debug_info' <<<"$(readelf -SW "$dbg")" && ok "rt_v$v.debug has .debug_info" || bad "rt_v$v.debug lacks DWARF"
done

# Behaviour under plain dlopen.
oa="$("$b/dlopen_check" "$a" 7)"; oc="$("$b/dlopen_check" "$c" 7)"
echo "$oa"; echo "$oc"
echo "$oa" | grep -q '"version":22' && echo "$oc" | grep -q '"version":30' && [ "$oa" != "$oc" ] \
    && ok "dlopen: v22 and v30 report distinct behaviour" || bad "dlopen behaviour"

# Synthetic shims (if built) must carry the very same core bytes.
for s in "$b"/rt_s[0-9][0-9].so; do
    [ -e "$s" ] || continue
    read -r soff saddr ssize <<<"$(sec "$s" .capsr_core)"
    if [ "$soff" = "$aoff" ] && [ "$saddr" = "$aaddr" ] && [ "$ssize" = "$asize" ] \
        && cmp -s <(head -c $((aoff + asize)) "$a" | tail -c "$asize") <(head -c $((soff + ssize)) "$s" | tail -c "$ssize"); then
        ok "$(basename "$s"): core identical to rt_v22.so"
    else
        bad "$(basename "$s"): core differs from rt_v22.so"
    fi
done

[ "$fail" = 0 ] && echo "rt/check.sh: all checks passed" || { echo "rt/check.sh: FAILURES"; exit 1; }

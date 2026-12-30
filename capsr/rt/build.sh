#!/usr/bin/env bash
# Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Builds the mock runtime images: rt_v22.so / rt_v30.so (+ .debug with DWARF) or K synthetic shims over the same immutable core.
#
# Usage:
#   rt/build.sh [22] [30]          real versions (default: 22 30)
#   rt/build.sh --synthetic K      rt_s01.so .. rt_sKK.so (K <= 99)
# Environment:
#   CAPSR_RT_OUT   output directory (default: rt/build)
#   CAPSR_PAGE     core alignment in bytes (default 4096; use 16384/65536 on
#                  ARM64 kernels with larger pages)
#   CC, OBJCOPY, READELF, NM
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
out="${CAPSR_RT_OUT:-$here/build}"
page="${CAPSR_PAGE:-4096}"
CC="${CC:-gcc}"
OBJCOPY="${OBJCOPY:-objcopy}"
READELF="${READELF:-readelf}"
NM="${NM:-nm}"

arch="$(uname -m)"
if [ "$arch" != "x86_64" ]; then
    # The CJT encoding and the -m flags below are x86_64 specific; see rt/README.md ("Porting").
    echo "build.sh: only x86_64 is implemented (this machine is $arch)" >&2
    exit 1
fi

die() { echo "build.sh: $*" >&2; exit 1; }

page_hex="$(printf '0x%x' "$page")"
case "$page" in 4096|16384|65536) ;; *) die "CAPSR_PAGE must be 4096, 16384 or 65536" ;; esac

synthetic=0
versions=()
while [ $# -gt 0 ]; do
    case "$1" in
        --synthetic) shift; [ $# -gt 0 ] || die "--synthetic needs K"; synthetic="$1" ;;
        -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
        *) versions+=("$1") ;;
    esac
    shift
done
if [ "$synthetic" != 0 ]; then
    [[ "$synthetic" =~ ^[0-9]+$ ]] && [ "$synthetic" -ge 1 ] && [ "$synthetic" -le 99 ] \
        || die "--synthetic K must be 1..99"
elif [ ${#versions[@]} -eq 0 ]; then
    versions=(22 30)
fi

mkdir -p "$out"

# x86-isms: -mgeneral-regs-only keeps SSE constant pools (.rodata.cst*) out of
# the core; -fcf-protection=none drops endbr64. ARM64 equivalents are
# -mgeneral-regs-only and -mbranch-protection=none (or bti, see rt/README.md).
common_cflags=(-O2 -g -fPIC -ffreestanding -fno-builtin -fno-stack-protector -fcf-protection=none
    -fvisibility=hidden -fno-plt -fno-jump-tables -fno-asynchronous-unwind-tables -fno-unwind-tables
    -fno-tree-loop-distribute-patterns -fno-reorder-blocks-and-partition -fno-common
    -mgeneral-regs-only -Wall -Wextra -Werror -std=c11 -I"$here"
    -ffile-prefix-map="$here"=rt -ffile-prefix-map="$out"=rt/build)
# Build from a fixed directory so DWARF (and therefore the build-id) does not
# depend on the caller's working directory.
cd "$here"

# ---------------------------------------------------------------- core
core_o="$out/core.o"
"$CC" "${common_cflags[@]}" -fno-function-sections -fno-data-sections -c "$here/core.c" -o "$out/core.raw.o"
# Every allocated section of the core object must be code we know about.
# Empty .data/.bss stubs that gcc always emits are ignored (size 0).
alloc_sections="$("$READELF" -SW "$out/core.raw.o" | awk '/^ *\[ *[0-9]+\]/ { sub(/^ *\[ *[0-9]+\] */, ""); if ($7 ~ /A/ && $5 !~ /^0+$/) print $1 }')"
for s in $alloc_sections; do
    case "$s" in
        .text|.capsr_core.cjt) ;;
        *) die "core.o has forbidden allocated section '$s' (core must have no .rodata/.data/.bss)" ;;
    esac
done
undef="$("$NM" -u "$out/core.raw.o" || true)"
[ -z "$undef" ] || die "core.o references external symbols: $undef"
"$OBJCOPY" --rename-section .text=.capsr_core.text "$out/core.raw.o" "$core_o"
rm -f "$out/core.raw.o"

sed "s/@PAGE@/$page_hex/g" "$here/capsr.ld.in" > "$out/capsr.ld"

ldflags=(-nostdlib -shared -fPIC -Wl,-T,"$out/capsr.ld" -Wl,--version-script="$here/exports.map"
    -Wl,-Bsymbolic -Wl,-z,separate-code -Wl,-z,norelro -Wl,-z,noexecstack -Wl,--hash-style=gnu
    -Wl,--build-id=sha1 -Wl,-z,max-page-size="$page" -Wl,-z,common-page-size="$page" -Wl,-z,defs
    -Wl,--no-gc-sections)

# Section header lookup: prints "offset addr size" (hex, no 0x) of a section.
section_info() {
    "$READELF" -SW "$1" | awk -v want="$2" '/^ *\[ *[0-9]+\]/ { sub(/^ *\[ *[0-9]+\] */, ""); if ($1 == want) { print $4, $3, $5; exit } }'
}

link_image() { # name shim_object
    local name="$1" obj="$2" full="$out/$1.full.so"
    "$CC" "${ldflags[@]}" "$obj" "$core_o" -o "$full"
    "$OBJCOPY" --only-keep-debug "$full" "$out/$name.debug"
    "$OBJCOPY" --strip-debug --add-gnu-debuglink="$out/$name.debug" "$full" "$out/$name.so"
    rm -f "$full" "$obj"
    local info off addr size
    info="$(section_info "$out/$name.so" .capsr_core)"
    [ -n "$info" ] || die "$name.so: no .capsr_core section"
    read -r off addr size <<<"$info"
    [ $((16#$off)) -eq "$page" ] && [ $((16#$addr)) -eq "$page" ] \
        || die "$name.so: .capsr_core at offset 0x$off vaddr 0x$addr, expected $page_hex"
    [ $((16#$size % page)) -eq 0 ] || die "$name.so: .capsr_core size 0x$size not page aligned"
    [ $((16#$size)) -ge $((128 * 1024)) ] || die "$name.so: core is only 0x$size bytes (< 128 KiB)"
    # Reproducible core (R5.1): every image of this run must carry exactly the
    # bytes of the first one. (Byte equality implies equal BLAKE3; b3sum is
    # printed when installed.)
    head -c $((16#$off + 16#$size)) "$out/$name.so" | tail -c $((16#$size)) > "$out/$name.core.bin"
    if [ -z "${core_ref:-}" ]; then
        core_ref="$out/$name.core.bin"
        cp "$core_ref" "$out/core.bin"
    elif ! cmp -s "$out/core.bin" "$out/$name.core.bin"; then
        die "$name.so: .capsr_core bytes differ from the first image of this build"
    fi
    rm -f "$out/$name.core.bin"
    # Read all of readelf before looking: `grep -q` at the end of a pipe would
    # leave early, and the check would pass a section it had just found.
    sections="$("$READELF" -SW "$out/$name.so")"
    if grep -q ' \.got' <<<"$sections"; then die "$name.so: has a GOT"; fi
    if grep -q ' \.plt' <<<"$sections"; then die "$name.so: has a PLT"; fi
    echo "built $out/$name.so (core 0x$size bytes at 0x$off)"
}

if [ "$synthetic" != 0 ]; then
    for i in $(seq 1 "$synthetic"); do
        tag="$(printf '%02d' "$i")"
        "$CC" "${common_cflags[@]}" -DCAPSR_SYNTH_ID="${i}u" -DCAPSR_SYNTH_TAG="\"$tag\"" \
            -c "$here/shim_synth.c" -o "$out/shim_s$tag.o"
        link_image "rt_s$tag" "$out/shim_s$tag.o"
    done
else
    for v in "${versions[@]}"; do
        [ -f "$here/shim_v$v.c" ] || die "no shim source rt/shim_v$v.c"
        "$CC" "${common_cflags[@]}" -c "$here/shim_v$v.c" -o "$out/shim_v$v.o"
        link_image "rt_v$v" "$out/shim_v$v.o"
    done
fi

if command -v b3sum >/dev/null 2>&1; then
    echo "core BLAKE3: $(b3sum --no-names "$out/core.bin")"
else
    echo "core sha256: $(sha256sum "$out/core.bin" | cut -d' ' -f1) (b3sum not installed)"
fi

# Plain-dlopen oracle used by check.sh (links libc, unlike the images).
"$CC" -O2 -Wall -Wextra -Werror -std=c11 -I"$here" "$here/dlopen_check.c" -o "$out/dlopen_check" -ldl

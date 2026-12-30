<!--
Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Usage, output, exit statuses, fallback codes and safety boundary of capsr-host (broker and loader client).
-->

# capsr-host

Runtime page broker (`serve`) and loader client (`run`). The normative text
is SPEC.md S2.4, S4, S9 and S10; this file is the practical summary.

## Broker

```
capsr-host serve --store DIR --socket PATH [--pool NAME] [--corrupt-page N]
                 [--no-seal] [--verify-store]
```

1. Validates `DIR/manifest.json`, then copies `store.pages` into one memfd
   (`capsr:<pool>`, `MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_EXEC`, retried
   without `MFD_EXEC` on `EINVAL`/`EACCES`, which covers old kernels and
   `vm.memfd_noexec = 2`). Every page is re-hashed against `store.hashes`
   and the store root is recomputed; `--verify-store` also compares that root
   with the manifest.
2. `--corrupt-page N` (test only) flips byte 2048 of store page `N` after the
   check and before sealing.
3. Seals `F_SEAL_EXEC` (best effort), then `SHRINK | GROW | WRITE | SEAL`
   (skipped with `--no-seal`).
4. Re-opens the memfd `O_RDONLY` through `/proc/self/fd` and keeps no
   writable descriptor.
5. Binds the socket under a temporary name, sets it to mode 0600 and renames
   it into place, so the path only appears once the broker accepts. If the
   socket directory is missing it is created with mode 0700. If it exists and
   is owned by the broker's uid, it is tightened to 0700. A directory owned
   by another uid, or one that is world-writable or sticky (such as `/tmp`),
   is refused. A live socket at the path is refused, and a stale one is
   replaced.
6. Prints one JSON line on stdout:
   `{"event":"ready","pid",..,"socket",..,"pool",..,"store_pages",..,"store_root",..,"manifest_digest",..,"seals",..,"memfd_exec",..,"fd":"rdonly","corrupt_page",..,"fill_ms",..}`.

Serving uses one thread per connection, with at most 64 at a time; extra
connections are closed at once. Each request has a 2 s deadline, request
size is capped at 16 + 64 bytes, and HELLO parsing is strict. The broker
checks `SO_PEERCRED`: a peer whose uid is neither the broker's euid nor 0
gets `status = 3` and no fd. SIGINT, SIGTERM and SIGHUP unlink the socket
(only if it is still the broker's own inode) and exit 0.

Exit statuses: 0 clean shutdown, 1 manifest or store invalid (including a
page hash mismatch), 2 usage, 3 memfd or seals unsupported, 4 socket setup.

## Loader client

```
capsr-host run --store DIR --image NAME (--socket PATH | --no-broker)
               [--mode shared|private|naive] [--hold] [--hotpatch PAGE]
               [--verify full|sample|none] [--workload SEED] [--vma-budget N]
```

Defaults: `--mode shared`, `--verify full`, `--workload 1`, `--vma-budget 4096`.
`--no-broker` implies `private`. `naive` maps the `.so` segment by segment
from its own headers, like the system loader, and needs neither flag.

The client prints one JSON line:

```
{"pid","image","version","result","base","mapped_extents","shared_pages",
 "private_pages","fallbacks":[{"reason",...}],
 "timings_us":{"connect","map","reloc","entry","verify","workload"},
 "mode","verify","plan":"manifest|elf","behaviour","header_size","layout_id",
 "epoch","feature"?,"seed","span","build_id","verified_pages","vma_estimate",
 "hotpatch"?}
```

The fields up to `timings_us` are the fixed contract. The rest are
additions, so readers should ignore fields they do not know. With
`--hold`, the client prints the line and then waits for a line or EOF on
stdin, which keeps its mappings alive while `/proc/PID/{maps,smaps,pagemap}`
is inspected.

`--hotpatch PAGE` remaps one shared page `MAP_PRIVATE` read-write from the
same memfd offset, writes one byte and restores the protection. The byte is
chosen so that it is never executed: slot 0's int3 padding (byte 15) on the
first core page, else the last byte of the page when that byte lies past the
segment's memory image. When neither exists, byte 0 is rewritten with its
own value, which still breaks sharing for that page. The report's `hotpatch`
object gives the offset, old and new byte. The patched page counts as
private.

Exit statuses: 0 success (with or without fallbacks), 2 usage, 3 the image
cannot be loaded. Exit 3 also prints one JSON line,
`{"pid","image","error":<code>,"detail","fallbacks"}`. Its codes are
`unsupported_image`, `shim_mismatch`, `image_not_found`, `manifest_invalid`
(no usable path), `enomem` and `map_failed`.

### Fallback reasons (`fallbacks[].reason`)

| reason | scope | when |
|---|---|---|
| `broker_unavailable` | image | connect/send/receive failed or timed out (2 s) |
| `protocol_error` | image | short or malformed reply, `MSG_CTRUNC`, non-zero status, not exactly one fd |
| `root_mismatch` | image | reply store pages, store root or manifest digest differ from the client's manifest |
| `seal_missing` | image | received fd lacks `SHRINK`, `GROW` or `WRITE`, or its size is not `store_pages x 4096` |
| `vma_budget` | image | `2 x extents + regions + 1` exceeds `--vma-budget` or the `max_map_count` headroom (`needed`, `budget`) |
| `manifest_invalid` | image | manifest fails validation or disagrees with the ELF; also used when `store.hashes` is unusable |
| `version_skew` | image | file size or build-id differs from the manifest; the manifest is then ignored |
| `hash_mismatch` | extent | a verified page differs from `store.hashes` (`va_page`, `npages`) |
| `noexec_policy` | extent and all later ones | `mmap(PROT_EXEC)` of the memfd failed with `EACCES`/`EPERM` |
| `enomem` / `map_failed` | extent | `mmap` of the memfd failed for another reason |

Every whole-image fallback maps all pages `MAP_PRIVATE` from the original
`.so`. Every per-extent fallback remaps only that extent from the file, over
the same range and with `MAP_FIXED`. Either way the bytes are the ones the
system loader would have placed there (SPEC R4.6).

### What the client trusts

Nothing that comes from the manifest or the broker. The manifest must pass
`Manifest::validate` (bounds, overflow, tiling, store range, no relocation in
a shared page). Its segments, span, entry and relocation list must also be
identical to what the ELF file's own headers say. After those checks the
manifest supplies only the va-page to store-page mapping, and that mapping
is checked by hashing through the final mapping before anything executes.
The reply is checked against the client's own manifest, and the fd is
checked for seals and size. Shim-table pointers are checked to lie inside
the image, and calls only go to pages tracked as executable. `layout_id`
and `epoch` from the shim table must equal the manifest's, so images must be
packed with their real values (`--image s01=rt_s01.so,layout_id=101,epoch=1`
for synthetic shim `n`, `layout_id = 100 + n`).

`--verify sample` hashes the first, the last and up to 8 random pages of
each extent. It catches accidental corruption, but not a deliberately
corrupted page it happens to skip: with `--corrupt-page` on a core page,
`sample` and `none` can execute the corrupted code, and the process then
dies with SIGILL. Only `full` defends against a tampering broker (SPEC S7.5).

## Safety boundary

* `src/sys.rs` is the only module with `unsafe` code (crate root:
  `deny(unsafe_code)`). Every `unsafe` block has a `SAFETY` comment. File
  descriptors are `OwnedFd`/`File`, and the address-space reservation is an
  RAII `Reservation` that unmaps on drop.
* `Reservation` reserves the span `PROT_NONE` at a kernel-chosen address and
  maps only `MAP_FIXED` inside it. It tracks every page's protection and
  backing, and refuses the following: reads of unmapped or unreadable
  pages, writes outside private writable pages, `PROT_WRITE` on shared
  pages, and calls into non-executable pages.
* Host callbacks (`alloc`, `log`, `ticks`) are plain Rust. Allocation is
  zeroed, 16-byte aligned and capped at 256 MiB.
* Foreign code (Bun/JS, any FFI callee) never runs in, or is called from,
  the shared pages. The loader maps only Codira-built images described by
  the manifest. Interop with foreign runtimes goes through an unsafe FFI
  bridge or an IPC/worker boundary outside this crate (SPEC S8).

## Porting notes (x86-isms)

* Instruction cache: x86_64 needs no flush after writing code bytes. On
  ARM64, `sys::flush_icache` must clear the range before a written page
  becomes executable. It is a `compile_error!` on other architectures so
  the port cannot forget it.
* The `--hotpatch` byte choice assumes the x86_64 CJT slot encoding
  (`E9 rel32` + 11 x `CC`, SPEC S4.8).
* The loader refuses to run when `sysconf(_SC_PAGESIZE) != 4096`
  (`unsupported_image`, SPEC S11.1).
* `R_X86_64_RELATIVE` is the only relocation type that reaches the loader,
  via `capsr-common`.

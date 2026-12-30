<!--
Copyright (c) 2026 Omnira CJSC
Author: Tunjay Akbarli
Date: December 21, 2026

Functionality: Normative technical specification of CAPSR (Content-Addressed
Page-Shared Runtimes).
-->

# CAPSR: Content-Addressed Page-Shared Runtimes

Specification, revision 1 (format version 1, wire protocol version 1).

The key words MUST, MUST NOT, REQUIRED, SHALL, SHALL NOT, SHOULD, SHOULD NOT,
RECOMMENDED, MAY and OPTIONAL are to be interpreted as described in RFC 2119
and RFC 8174 when, and only when, they appear in capitals.

Requirements carry identifiers such as **[R4.2]** (section 4, item 2). Code,
tests and reviews cite them by that identifier; S12 maps every one of them to
the part of the prototype that implements it.

Facts about the Linux kernel that the design depends on are marked
**(measured)** when they were checked by a probe program in the reference
container (Linux 6.18.44, x86_64, 4 CPUs, 16 GB RAM, gcc 13, rustc 1.97,
`vm.max_map_count = 65530`, `vm.memfd_noexec = 0`). Everything else about the
kernel is cited from its documented behaviour and is marked **(documented)**.

---

## Contents

1. Overview, goals and non-goals
2. Architecture
3. Content-addressed page identity
4. Memory and mapping model
5. Versioning and compatibility
6. Extremely large binaries
7. Threat model
8. Codira safe, unsafe and Bun boundary rules
9. Failure modes and fallbacks
10. Wire protocol and file formats
11. Portability
12. Conformance table
13. Integration plan for Codira
14. Open questions

Appendix A: constants. Appendix B: measured kernel facts.

---

## 1. Overview, goals and non-goals

### 1.1 Problem statement

A Codira deployment that keeps old programs running has two bad options
today:

* **One runtime for everything (DLL hell).** Every program is forced onto
  the newest runtime. A layout change (an object header growing from 16 to
  24 bytes, a different hash mixing function) silently changes the behaviour
  of programs that were built and tested against the old one.
* **One runtime per program version (duplication).** Every program carries
  its own runtime. Behaviour is exact, but memory scales with the number of
  versions alive at once:

```
resident runtime text  =  K versions  x  core size
```

  With K = 100 runtime versions alive on a host and a 200 MiB runtime core,
  that is 100 x 200 MiB = 20,000 MiB (about 19.5 GiB) of code, nearly all of
  it byte-identical between versions. With K = 32 and a 64 MiB core it is
  2 GiB. The duplication factor is exactly K for the shared part.

Linux already shares the page cache of *one* file among all processes that
map it. It does not share identical pages of *different* files: `rt_v22.so`
and `rt_v30.so` are separate inodes, so their identical core pages are
cached twice (documented; S4.12 explains why KSM does not help either: it
only merges anonymous memory).

CAPSR keeps one runtime per version (exact behaviour) while storing each
physically identical, immutable page once:

```
resident runtime text  ~=  core size  +  K x (shim size)
```

### 1.2 Goals

* G1. Several runtime versions coexist in separate processes, each with its
  own exact behaviour.
* G2. Identical, immutable code pages of those versions occupy one physical
  page each, whatever the number of processes and versions.
* G3. Every failure degrades to private mapping of the original file: a
  slower start or more memory, never a wrong result or a crash.
* G4. Scales to multi-GB images with bounded packer memory and a bounded
  number of mappings.
* G5. Linux x86_64 first; every architecture-specific choice is isolated so
  that ARM64 is a port, not a redesign.

### 1.3 Non-goals

* N1. Sharing mutable memory of any kind (data, `.bss`, heaps, GOT, anything
  relocated). Never.
* N2. Sharing between mutually distrusting tenants by default (S7).
* N3. Replacing the system dynamic linker for general shared libraries.
  CAPSR loads images built to the CAPSR ABI (S2.3, S5) only.
* N4. Deduplicating foreign code (JavaScript, Bun, JIT output). Never (S8).
* N5. Merging pages after load (scan-and-merge, as KSM does). Sharing is
  decided at load time from content addresses only.

### 1.4 Hard design rules

These four rules override everything else in this document.

* **[R1.1]** Only content of non-writable `PT_LOAD` segments MAY be shared.
  Writable segments, `.bss`, heaps, the GOT and every page that carries a
  dynamic relocation target MUST be private.
* **[R1.2]** Shared pages MUST NOT contain, and MUST NOT call, foreign
  (non-Codira, non-core) code. Foreign interop happens only through an
  unsafe FFI bridge or an IPC/worker boundary (S8).
* **[R1.3]** Every failure (broker down, hash mismatch, seal missing, kernel
  without memfd or seals, VMA budget exceeded, ...) MUST degrade to a
  private mapping of the original image file, or to a clean error exit when
  even that is impossible. It MUST NOT produce a wrong result and MUST NOT
  crash.
* **[R1.4]** Every x86_64-specific constant or encoding MUST live behind a
  named constant or a single module, and S11 MUST list it.

---

## 2. Architecture

### 2.1 Components

| Component | What it is | Mutable? | Shared? |
|---|---|---|---|
| Immutable Core | Relocation-free, globals-free, libc-free machine code in section `.capsr_core`, identical bytes in every runtime version. Entered only through the Core Jump Table (CJT). | No | Yes |
| Versioned Shim | Per-version code and data around the core: behaviour, layout parameters, the shim table, the exported `capsr_entry`. | Its data is | Its text only if identical (rare) |
| Packer (`capsr-pack`) | Offline: parses images, canonicalizes pages, hashes them, writes the store and manifest. | n/a | n/a |
| Runtime Page Broker (`capsr-host serve`) | Long-lived process: loads the store into one sealed memfd and hands it out over a unix socket. | No (after sealing) | n/a |
| Loader client (`capsr-host run`) | In the process that runs the runtime: reserves address space, maps shared extents from the memfd and private parts from the original file, relocates, calls `capsr_entry`. | n/a | n/a |
| Verifier (`capsr-verify`) | Test harness: behaviour, physical sharing, fallbacks, large images. | n/a | n/a |

### 2.2 Image layout (x86_64, 4 KiB pages)

Every CAPSR image is an ELF64 shared object linked with `rt/capsr.ld.in`:

```
 file offset == vaddr          PT_LOAD   flags  contents
 0x0000 .. 0x1000     hdr      R         ELF header, phdrs, build-id note
 0x1000 .. C_END      core     R X       .capsr_core: CJT (1 KiB) + core text,
                                         int3-padded to a page boundary
 C_END  .. T_END      text     R X       shim .text
 T_END  .. M_END      meta     R         .gnu.hash .dynsym .dynstr .rela.dyn .rodata
 M_END  .. D_END      data     R W       .data.rel.ro .dynamic .got .data .bss
```

* **[R2.1]** The core MUST be a `PT_LOAD` of its own, containing only
  `.capsr_core`, starting at the same vaddr and file offset (`CORE_VADDR`,
  one page on x86_64) in every image of a family, and its length MUST be a
  multiple of the page size, padded with the architecture trap byte (0xCC on
  x86_64).
* **[R2.2]** The core MUST NOT reference anything outside itself except
  through the `struct capsr_ctx` pointer passed as an argument. It has no
  globals, no `.rodata`, no `.data`, no `.bss`, no GOT, no PLT, no string
  literals, no jump tables and no dynamic relocations.
* **[R2.3]** Shims MUST call the core only through CJT slots, as direct
  PC-relative calls resolved by the static linker.

The same vaddr in every image is not needed for byte identity (the core is
position-independent and only refers to itself), but it is REQUIRED because
it makes one debug file symbolize the core of every version (S5.7) and keeps
the page boundaries of the core identical in every image.

### 2.3 Runtime ABI (normative summary; the C definitions are in `rt/core.h`)

```c
struct capsr_ctx {                       /* built by the shim, passed to every core call */
    void *user;
    void *(*alloc)(void *user, uint64_t size);
    void (*log)(void *user, uint64_t event, uint64_t value);
    uint64_t (*ticks)(void *user);
};
struct capsr_host_api {                  /* passed by the host to capsr_entry */
    uint32_t abi;                        /* CAPSR_HOST_ABI = 1 */
    uint32_t size;                       /* sizeof(struct capsr_host_api) */
    void *user;
    void *(*alloc)(void *user, uint64_t size);
    void (*log)(void *user, uint64_t event, uint64_t value);
    uint64_t (*ticks)(void *user);
};
struct capsr_shim_table {                /* returned by capsr_entry; lives in .data.rel.ro */
    uint64_t magic;                      /* "CAPSRSHM" little endian = 0x4d48535253504143 */
    uint32_t version;                    /* 22, 30, or 100+n for synthetic shims */
    uint32_t layout_id;                  /* object layout generation */
    uint64_t epoch;                      /* release epoch of this shim */
    uint32_t core_abi;                   /* CJT revision the shim was linked against */
    uint32_t nfuncs;                     /* non-NULL function pointers below */
    const char *(*behaviour)(void);
    uint64_t (*object_header_size)(void);
    uint64_t (*run_workload)(uint64_t seed);
    uint64_t (*feature)(uint64_t x);     /* NULL when the version lacks it */
};
const struct capsr_shim_table *capsr_entry(const struct capsr_host_api *);
```

* **[R2.4]** `capsr_entry` MUST be the only exported dynamic symbol of an
  image. It MUST return NULL (not crash) when the host API is NULL, has the
  wrong `abi`, a too-small `size`, a NULL callback, or when the core reports
  a different `core_abi`.
* **[R2.5]** The host MUST check `magic`, `version`, `layout_id`, `epoch`
  and `core_abi` of the returned table against the manifest (S5.2) before
  calling any function in it; a mismatch is `version_skew` (S9).
* **[R2.6]** Callbacks in `capsr_host_api` MUST point to host code that is
  inside the Codira proof boundary (S8). They MUST NOT point to JIT output
  or foreign-language code.

### 2.4 Process model

```
                       +--------------------------------------+
   offline             | capsr-pack                           |
   (build host)        |  rt_v22.so rt_v30.so ... -> DIR/     |
                       |  manifest.json store.pages           |
                       |  store.hashes                        |
                       +------------------+-------------------+
                                          | files (read-only)
                                          v
   +--------------------------------------------------------------------+
   | capsr-host serve  (broker, one per pool; uid U)                    |
   |  1. read store.pages, re-hash every page against store.hashes      |
   |  2. memfd_create("capsr:<pool>", CLOEXEC|ALLOW_SEALING[|EXEC])     |
   |  3. fill, then F_ADD_SEALS SHRINK|GROW|WRITE|SEAL (+EXEC)          |
   |  4. listen on unix socket in a 0700 directory                      |
   +-----------+--------------------------------------+-----------------+
               | HELLO / reply + SCM_RIGHTS(memfd)     |
               v                                      v
   +-------------------------+          +-------------------------+
   | process A (v22)         |          | process B (v30)         |
   |  capsr-host run         |          |  capsr-host run         |
   |  [PROT_NONE reservation]|          |  [PROT_NONE reservation]|
   |   core: MAP_SHARED RX --+--+   +---+-- core: MAP_SHARED RX  |
   |   shim text: shared RX  |  |   |   |   shim text: shared RX |
   |   data: MAP_PRIVATE RW  |  |   |   |   data: MAP_PRIVATE RW |
   |   (from rt_v22.so)      |  |   |   |   (from rt_v30.so)     |
   +-------------------------+  |   |   +-------------------------+
                                v   v
                    +--------------------------+
                    | sealed memfd (shmem)     |  one physical copy of
                    | store page 0..N-1        |  each unique page
                    +--------------------------+
```

The broker is not on the execution path: once a client has mapped the memfd,
the mapping holds its own reference, and the broker may exit or crash without
affecting running clients (documented: a VMA holds a reference on its file).

### 2.5 Trust zones

| Zone | Contents | Trusted for |
|---|---|---|
| Z0 kernel | page tables, memfd seals, `SO_PEERCRED` | everything |
| Z1 build/packer | compiler, linker script, `capsr-pack`, the store directory | producing correct images and a correct manifest; the store directory MUST be writable only by its owner |
| Z2 broker | `capsr-host serve` | availability only; clients do not trust it for content: they check the seals and the hashes themselves |
| Z3 client | the runtime process | its own private memory |
| Z4 foreign | Bun, JavaScript, any FFI callee | nothing; outside the proof boundary (S8) |

**[R2.7]** A client MUST treat everything it receives from the broker
(reply fields and the memfd content) as untrusted until it has checked the
seals (S4.2) and the hashes (S3.7, S4.11).

---

## 3. Content-addressed page identity

### 3.1 Units

| Unit | Size | Role |
|---|---|---|
| page (leaf) | 4096 bytes | unit of identity, deduplication and verification |
| node | 2 MiB = 512 leaves | Merkle interior level; unit of streaming in the packer; candidate unit for huge-page backing (S4.10) |
| root | whole sequence | identity of a store or of an image |

**[R3.1]** The page size of identity MUST be 4096 bytes on every
architecture, so that hashes are portable. A kernel with larger pages maps
groups of leaves (S11.1).

### 3.2 Hashes and domain separation

All hashes are BLAKE3 in its default (unkeyed) mode with 256-bit output.
Text form is 64 lowercase hexadecimal digits.

```
leaf(page)            = BLAKE3( 0x00 || page[0..4096] )
node(l_0 .. l_{m-1})  = BLAKE3( 0x01 || l_0 || ... || l_{m-1} )      1 <= m <= 512
root(n_0 .. n_{k-1})  = BLAKE3( 0x02 || n_0 || ... || n_{k-1} || u64le(total_len) )
manifest_digest(b)    = BLAKE3( 0x03 || b )                          b = manifest.json bytes
```

* **[R3.2]** Implementations MUST use exactly these prefixes. A leaf can
  never be confused with a node or a root, because the first byte differs.
* Leaves are grouped into nodes in sequence order, 512 at a time; the last
  node holds the remainder (1..512 leaves). `total_len` is the number of
  bytes covered (pages x 4096). An empty sequence has no nodes and its root
  is `BLAKE3(0x02 || u64le(0))`.

### 3.3 Canonicalization of ELF pages

For each `PT_LOAD` segment `s` with page size `P = 4096`:

```
first_page = floor(s.p_vaddr / P)
last_page  = ceil((s.p_vaddr + s.p_memsz) / P) - 1
canonical page j (first_page <= j <= last_page), byte k (0 <= k < P):
    v = j*P + k
    if s.p_vaddr <= v < s.p_vaddr + s.p_filesz:  byte = file[s.p_offset + (v - s.p_vaddr)]
    else:                                         byte = 0
```

That is: the segment's file bytes at their virtual positions, with
everything before the segment start (in its first page) and after
`p_filesz` (in its last page) zero. Pages beyond `ceil(p_filesz)` but within
`p_memsz` are zero-fill (`.bss`) pages.

* **[R3.3]** The parser MUST reject (error, not panic) any image where
  `p_offset mod P != p_vaddr mod P`, `p_filesz > p_memsz`, a segment
  extends past the end of the file, two `PT_LOAD`s overlap in vaddr, the
  segments are not in ascending vaddr order, `e_machine` is not the target
  machine, or any offset or length arithmetic overflows `u64`.
* **[R3.4]** A page is **shared-eligible** if and only if: (a) its segment
  lacks `PF_W`; (b) no dynamic relocation target `[r_offset, r_offset + 8)`
  overlaps it; (c) it lies within `ceil(p_filesz)` of its segment; (d) no
  other `PT_LOAD` overlaps the same page. Every other page is **private**
  and MUST NOT enter the store.
* **[R3.5]** If any page of the core range (the `.capsr_core` section, found
  through the section headers) fails (a) or (b), the packer MUST refuse the
  whole image with an error that names the page and the relocation, instead
  of silently making it private. A relocated core page means the core build
  is broken, and sharing would be silently lost.
* **[R3.6]** The packer MUST read relocations from `PT_DYNAMIC`
  (`DT_RELA`, `DT_RELASZ`, `DT_RELAENT`, `DT_JMPREL`, `DT_PLTRELSZ`, and
  `DT_RELR`/`DT_RELRSZ`/`DT_RELRENT`), not from section headers. Only
  `R_X86_64_RELATIVE` (type 8) is supported in revision 1; any other type
  MUST make the packer refuse the image. A `DT_RELR` entry is an implicit
  RELATIVE relocation whose addend is read from the file at its target, and
  it is recorded in the manifest like any other. `DT_REL`
  (without addend) MUST be refused on x86_64. `DT_TEXTREL` MUST be refused.

### 3.4 Why relocation-free text is required

A page is shared only if every process wants exactly the same bytes in it.
Under ASLR each process loads the image at a different base `B`. A page that
holds an absolute address (a relocated pointer, a GOT entry, a
non-PIC call) contains `B + addend`, which differs per process: the page is
not identical across processes even for the same version. Therefore:

* Core code MUST be position-independent and refer to itself only
  PC-relatively (`call rel32`, `lea rip+disp32`). Those encodings do not
  depend on `B`, so the bytes are the same at every base. **[R3.7]**
* Everything that needs `B` (function pointers in the shim table, the
  `.dynamic` section) lives in the private writable segment and is relocated
  there.
* `-fno-plt`, `-fvisibility=hidden`, `-Bsymbolic` and the absence of imports
  guarantee that no PLT/GOT is needed; `-fno-jump-tables` and the absence of
  `.rodata` guarantee no absolute data references; `-fcf-protection=none`
  avoids per-build differences in landing pads (S11.3 covers CET/BTI).

### 3.5 Store identity and deduplication

The store is the set of unique shared-eligible pages of all images packed
together. A page's store index is the position of its first occurrence.
**[R3.8]** Two pages MUST share a store index if and only if their leaf
hashes are equal.

### 3.6 Merkle roots

* **Store root**: the leaves are `store.hashes[0..N)` in store order;
  `total_len = N x 4096`.
* **Image root**: the leaves are the canonical pages of all of the image's
  `PT_LOAD` segments from `first_page` to `ceil(p_filesz)` (that is, file
  backed pages only, shared and private alike, before relocation), segments
  in program-header order, pages in ascending vaddr; nodes span segment
  boundaries.

**[R3.9]** The manifest MUST carry the store root and every image root;
the broker reply MUST carry the store root (S10.2).

### 3.7 Collision and tamper policy

* **Algorithm choice.** BLAKE3-256 gives 128-bit collision resistance and
  has no length extension. It is a tree hash, so a single large buffer
  hashes in parallel, and it is fast without special CPU instructions
  (ARM64 without the SHA-2 extensions, older x86). On the reference CPU,
  which has SHA-NI, measured single-thread throughput for 4 KiB inputs was:
  BLAKE3 (`blake3` crate 1.x, `0x00 || page` leaves) 1466 to 1490 MB/s;
  SHA-256 (`openssl speed -evp sha256 -bytes 4096`) 1769 MB/s. So BLAKE3 is
  not faster per page on this machine; it was chosen for portability of
  performance and for its tree and keyed modes, not for raw speed here.
  **(measured)**
* **Agility.** **[R3.10]** The manifest MUST name its hash algorithm
  (`"hash_alg": "blake3-256"`). A reader MUST refuse a manifest whose
  algorithm it does not implement (the image then loads privately, S9). The
  name `"sha256"` is reserved for an environment that requires FIPS
  algorithms; with it, the same prefixes and tree shape apply. A store holds
  one algorithm; changing algorithm means re-packing.
* **Collisions.** A BLAKE3-256 collision between two distinct pages is
  treated as not occurring (probability about `n^2 / 2^257` for `n`
  pages). The packer SHOULD nevertheless compare bytes when a hash is found
  again and the earlier page is cheaply readable; a byte mismatch MUST stop
  the packer with an error.
* **Tamper.** Any difference between a page's bytes and its recorded hash
  (on disk, in the memfd, or in the client's mapping) is a **mismatch**. The
  broker refuses to serve a store with a mismatch (S4.3); a client that
  finds one maps the affected extent privately (S4.11). Nothing ever "repairs"
  a page in place.

---

## 4. Memory and mapping model

### 4.1 The memfd

**[R4.1]** The broker MUST create exactly one memfd per pool with
`memfd_create("capsr:<pool>", MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_EXEC)`.
If that fails with `EINVAL` (kernel older than 6.3, flag unknown) or
`EACCES` (`vm.memfd_noexec = 2`), it MUST retry once without `MFD_EXEC`.

`vm.memfd_noexec` (Linux 6.3+, per PID namespace) controls the executable
*permission bits* of a memfd, which matter for `execve`/`fexecve`. It does not
govern `mmap(PROT_EXEC)`. Measured in the reference container, each mode in
a fresh PID namespace:

| `vm.memfd_noexec` | `MFD_EXEC` | no flag | `mmap(PROT_READ\|PROT_EXEC, MAP_SHARED)` of the memfd |
|---|---|---|---|
| 0 | ok | ok, seals 0x0 | ok |
| 1 | ok | ok, `F_SEAL_EXEC` (0x20) set implicitly | ok |
| 2 | `EACCES` | ok, `F_SEAL_EXEC` set implicitly | ok |

**(measured)** So the retry without `MFD_EXEC` always yields a usable memfd
on this kernel. A Linux Security Module (SELinux `execute` on tmpfs, or an
`execmem`-style policy) MAY still forbid `PROT_EXEC` on shmem; the client
then gets `EACCES`/`EPERM` from `mmap` and falls back (`noexec_policy`, S9).

### 4.2 Seals

**[R4.2]** After filling the memfd, the broker MUST add
`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL`, and SHOULD add
`F_SEAL_EXEC` (Linux 6.3+; ignore `EINVAL`). The broker MUST NOT keep a
writable shared mapping open when sealing (`F_SEAL_WRITE` fails with `EBUSY`
otherwise).

**[R4.3]** A client MUST read `F_GET_SEALS` on the received fd and MUST
treat the memfd as unusable (`seal_missing`) unless
`SHRINK | GROW | WRITE` are all set, and MUST check `fstat().st_size ==
store_pages x 4096`. It MUST NOT trust the `seals` field of the broker's
reply for this.

Why seals are required: the client verifies hashes once and then executes
the pages for its lifetime. Without `F_SEAL_WRITE`, anyone holding the fd
(the broker, or another client) could change a page after verification. With
it, the content is immutable for the life of the memfd. Measured on a sealed
memfd **(measured)**:

| Operation | Result |
|---|---|
| `mmap(PROT_READ\|PROT_EXEC, MAP_SHARED)` | ok |
| `mmap(PROT_READ\|PROT_WRITE, MAP_SHARED)` | `EPERM` |
| `mprotect(PROT_READ\|PROT_WRITE)` on the RX shared mapping | `EACCES` |
| `pwrite` | `EPERM` |
| `mmap(PROT_READ\|PROT_WRITE, MAP_PRIVATE)` | ok (copy-on-write) |
| the same, through an `O_RDONLY` re-open via `/proc/self/fd/N` | ok, seals visible (0xf) |

### 4.3 Filling and checking the store

**[R4.4]** The broker MUST hash every page it copies into the memfd and
compare it with `store.hashes`; any mismatch, short file or size not a
multiple of 4096 MUST make it exit with a non-zero status before listening.
With `--verify-store` it MUST also recompute the store root and compare it
with the manifest.

`--corrupt-page N` (test only) flips one byte of store page `N` in the
memfd after the check and before sealing, to simulate a compromised or
faulty broker. It MUST be refused unless `N < store_pages`.

### 4.4 Address-space reservation and layout-preserving map

**[R4.5]** The client MUST reserve the whole image span
(`[0, ceil(max(p_vaddr + p_memsz)))` rounded to the page size) with one
`mmap(NULL, span, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE)`,
letting the kernel pick a randomized base `B` (ASLR is preserved). Every
later mapping MUST be `MAP_FIXED` inside that reservation and nowhere else.

**[R4.6]** Layout-preserving invariant: after loading, for every vaddr `v`
of every `PT_LOAD`, the byte at `B + v` MUST equal what the plain system
loader would have placed there (canonical file byte, relocated where a
relocation applies, zero in `.bss`). Sharing changes which physical page
holds the byte, never the byte. This invariant is why correctness does not
depend on what other versions share.

Mapping rules:

| Region | Mapping | Protection |
|---|---|---|
| shared extent | `MAP_SHARED \| MAP_FIXED`, memfd, offset `store_page x 4096` | segment protection (R or RX), never W |
| private page of a non-writable segment | `MAP_PRIVATE \| MAP_FIXED`, original file | RW while relocating, then segment protection |
| writable segment | `MAP_PRIVATE \| MAP_FIXED`, original file | RW (as `p_flags`) |
| zero tail of a writable segment (`.bss`) | in-page tail zeroed with `memset`; whole pages `MAP_PRIVATE \| MAP_ANONYMOUS \| MAP_FIXED` | RW |

**[R4.7]** Shared extents MUST NOT be mapped writable, and the client MUST
NOT call `mprotect` adding `PROT_WRITE` on them (the kernel refuses it
anyway, S4.2).

### 4.5 Relocation and entry

**[R4.8]** The client MUST apply every `R_X86_64_RELATIVE` relocation
(`*(u64*)(B + r_offset) = B + r_addend`) and MUST check, before writing,
that the target lies entirely in a private page of the image. A relocation
target in a shared page is a manifest error (`manifest_invalid`): the client
MUST then load the whole image privately.

The client then calls `capsr_entry` at `B + entry.vaddr`, checks the
returned table (R2.5) and runs the workload.

### 4.6 Modes

| `--mode` | Shared extents | Private parts | Purpose |
|---|---|---|---|
| `shared` (default) | from the memfd | from the original file | CAPSR |
| `private` | from the original file, `MAP_PRIVATE` | from the original file | the fallback path, forced |
| `naive` | none: the whole file mapped `MAP_PRIVATE` segment by segment exactly like the system loader | | baseline for benchmarks |

`--no-broker` implies `private`.

### 4.7 Copy-on-write hot-patching

`--hotpatch PAGE` (vaddr page index inside a shared extent) replaces that one
page with a process-private copy:

```
mmap(B + PAGE*4096, 4096, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_FIXED, memfd, off)
write the patch bytes
mprotect(B + PAGE*4096, 4096, original protection)       (+ icache flush on ARM64)
```

**[R4.9]** A hot patch MUST be a `MAP_PRIVATE` mapping: the patch is visible
only in the patching process. Measured: after the first write the private
page's PFN differs from the shared page's PFN and the shared mapping still
shows the original byte **(measured)**. The patched page counts as private
in the client report.

### 4.8 Core Jump Table and thunk ABI

```
 core page 0 (CORE_VADDR)
 +--------+--------+--------+-- ... --+---------+-------------------
 | slot 0 | slot 1 | slot 2 |         | slot 63 | core text ...
 +--------+--------+--------+-- ... --+---------+-------------------
 slot (16 bytes, x86_64):  E9 <rel32 to target>  CC CC CC CC CC CC CC CC CC CC CC
```

* **[R4.10]** The CJT MUST have 64 slots of 16 bytes at the first byte of
  the core. Slot `i` MUST be `jmp rel32` (0xE9) to the implementation,
  followed by 11 bytes of `int3` (0xCC). Unassigned slots MUST jump to a
  function that returns all ones (`core_unassigned_slot`), never to
  arbitrary code.
* **[R4.11]** Slot indices are the ABI. Slots are append-only: an assigned
  slot's index and meaning MUST NOT change; a new function takes the next
  free slot.

Why a table instead of direct calls into core functions: shims are linked
against slot addresses, which never move; core functions behind them may be
reordered or rewritten in a later core build without relinking any shim
(at the price of a new core page set, S5.3). And the slot table is the
single, auditable list of entry points into shared code.

### 4.9 `layout_id` and `epoch`

* `layout_id`: generation of object layout parameters (header size, field
  order). v22 = 1 (16-byte header), v30 = 2 (24-byte header).
* `epoch`: release identifier of the shim (v22 = 2201, v30 = 3001).
* `core_abi`: revision of the CJT (1 in revision 1).

They are tags for compatibility checks, not part of page identity: sharing
is decided by hashes alone. **[R4.12]** The packer MUST record `layout_id`
and `epoch` per image (from `--image ...,layout_id=N,epoch=N`), and the
loader MUST compare them with the shim table (R2.5).

### 4.10 VMA budget, THP and the 2 MiB node

Each mapping inside the reservation is one VMA, and the reservation around
it splits into further VMAs. Measured: mapping isolated 4 KiB pages
`MAP_FIXED` into a `PROT_NONE` reservation failed with `ENOMEM` after 32,754
mappings, that is, at about 65,508 VMAs = `vm.max_map_count` (65,530): each
isolated mapping cost two VMAs (itself plus the split reservation remainder)
**(measured)**. The kernel merges adjacent VMAs with the same file, flags
and contiguous offsets (documented), which is what extent coalescing (S6.3)
relies on.

* **[R4.13]** Before mapping, the client MUST compute the number of VMAs the
  image will need (`2 x extents + private regions + 1`) and MUST map the
  whole image privately (`vma_budget`) if it exceeds the per-image budget
  (default 4096, `--vma-budget N`) or exceeds
  `vm.max_map_count - (current lines of /proc/self/maps) - 1024` headroom.
* THP: the memfd is shmem. This container has
  `shmem_enabled = never` and `enabled = madvise` **(measured)**, so all
  sharing is in 4 KiB pages. A 2 MiB huge page can only be shared if all 512
  leaves of a 2 MiB-aligned run are shared and contiguous in the store; the
  node level of the Merkle tree is the unit where that is decided. Huge-page
  backing is NOT IMPLEMENTED in the prototype (S14).

### 4.11 Client-side verification

**[R4.14]** Before using an extent the client MUST verify it according to
`--verify`:

* `full` (default in the prototype): hash every page of the extent through
  the shared mapping and compare it with `store.hashes`.
* `sample`: hash the first and the last page of each extent and
  `min(8, npages)` further pages chosen with a seed from `getrandom`.
* `none`: no hashing (seals and the store root are still checked).

A mismatch MUST unmap that extent and map the same va range privately from
the original file (`hash_mismatch`, one entry per extent). Verification
reads through the final shared mapping, after the seal check, so the bytes
verified are the bytes executed. `sample` detects accidental corruption;
only `full` defends against a broker that tampers deliberately (S7).

### 4.12 Demand paging, physical sharing and KSM

Shared extents are demand-paged: `mmap` costs O(1) per extent (measured:
256 pages mapped in 1.7 us), and each page faults in on first touch as a
minor fault, because the broker already holds it in RAM. Two processes that
map the same memfd page get the same physical frame. Measured with two
processes: identical PFN in `/proc/PID/pagemap`, `/proc/kpagecount = 2`,
and `Pss` = half of `Rss` for the memfd mapping in `/proc/PID/smaps`
(1024 kB Rss, 512 kB Pss) **(measured)**.

KSM is not an alternative for text: it only scans anonymous memory marked
`MADV_MERGEABLE` (documented), not file-backed or shmem mappings; it shares
after the fact by scanning (CPU cost, timing channel, S7); and it gives no
control over what is shared. KSM was off here (`/sys/kernel/mm/ksm/run = 0`).

---

## 5. Versioning and compatibility

### 5.1 How a version binds to shared pages

```
rt_v22.so: [hdr][core C][shim22 text][meta22][data22]
rt_v30.so: [hdr][core C][shim30 text][meta30][data30]
                  ^^^^^ identical bytes at identical vaddrs
                        -> identical leaf hashes -> same store pages
```

A version does not "link" to the store. Each image is packed on its own;
pages that happen to hash the same are stored once. The binding is the
manifest's extent list for that image, and it is checked by hash.

### 5.2 Compatibility checks at load

The loader MUST (R2.5, R4.12): match `build_id` and `file_size` of the
original file against the manifest (else `version_skew`: the loader ignores
the manifest and loads the file privately from its own headers); match the
shim table's `magic`, `version`, `layout_id`, `epoch` and `core_abi` with the
manifest (else error exit: the image itself disagrees with how it was
packed).

### 5.3 What breaks page identity

| Change | Effect |
|---|---|
| any byte of core code changes (new function, compiler upgrade, different flags) | every core page from the first changed byte on is new, unless sizes line up again |
| inserting a CJT slot in the middle | shifts all later code: every core page changes. Forbidden by R4.11 |
| appending a CJT slot | changes core page 0 only (the slot is in reserved space); the rest stays shared if implementations were appended at the end |
| core grows | pages after the old end are new; earlier pages stay |
| shim change | only shim pages change; the core stays shared |
| different `CORE_VADDR` or page size | rel32 values do not change, but page boundaries do: no page is shared |
| `-fcf-protection` on in one build, off in another | landing pads (`endbr64`) shift code: nothing is shared |

**[R5.1]** The core build MUST be reproducible: same source and flags give
the same bytes. `rt/build.sh` MUST check that the `.capsr_core` bytes of
every image it builds are identical (a byte comparison; it MAY also print a
digest of them), and fail otherwise.

### 5.4 Deprecation

A runtime version is retired by unpinning its image (S5.5). Processes that
already mapped it keep their mappings. Clients of a retired image get
`version_skew` or an image-not-found error and SHOULD be routed to the
private path by their launcher.

### 5.5 Page garbage collection

The store is append-only within a generation. Revision 1 defines the
policy; the prototype implements none of it (NOT IMPLEMENTED):

* Each image in the manifest is **pinned** (`"pinned": true`). A page's
  reference count is the number of pinned images whose extents cover it.
* Unpinning sets `"pinned": false` and an `"unpinned_at"` time. After a
  grace period (RECOMMENDED: 24 h, and never less than the longest expected
  process lifetime), pages whose count is zero MAY be dropped by writing a
  new store generation (compacted `store.pages`, renumbered extents, new
  store root). Sealed memfds are never modified: the broker starts serving
  the new generation in a new memfd; the old memfd is freed by the kernel
  when the last client mapping goes away.

### 5.6 Build-id

**[R5.2]** Every image MUST carry an `NT_GNU_BUILD_ID` note
(`--build-id=sha1`), and the packer MUST record it. The build-id identifies
the whole image (core plus shim), so v22 and v30 have different build-ids
although they share core pages.

### 5.7 DWARF symbolication of shared pages

The `.so` files are stripped of DWARF; `rt/build.sh` keeps it in
`rt_vNN.debug` (`objcopy --only-keep-debug`, with a `.gnu_debuglink` in the
`.so`). Symbolizing a PC in a process:

1. Find the image the process loaded and its base `B` (the client reports
   `base`; a tool can read the `capsr:<pool>` memfd ranges and the private
   file ranges in `/proc/PID/maps`).
2. `vaddr = PC - B`.
3. Look up the debug file by the image's build-id, debuginfod style:
   `<debugdir>/.build-id/<xx>/<rest>.debug` or a debuginfod server's
   `/buildid/<build-id>/debuginfo`.
4. Symbolize `vaddr` with that file (`addr2line -e rt_v30.debug 0x...`).

Because the core sits at the same vaddr with the same bytes in every image,
the debug file of any version symbolizes core PCs of every version. The
image root of the core range could serve as a version-independent debug key
(S14). Tools that look at `/proc/PID/maps` see a memfd, not the `.so`, for
shared ranges; a perf map file or a `gdb add-symbol-file ... -o B` step is
needed. NOT IMPLEMENTED in the prototype beyond reporting `base` and
`build_id`.

---

## 6. Extremely large binaries

"Extremely big binary" is interpreted here as **multi-GB images with high
cross-version overlap**: for example two to dozens of versions of a 1 to 8 GiB
runtime image (large statically linked runtimes, embedded model weights or
tables in read-only segments), where most pages are identical between
versions.

### 6.1 Streaming packer with bounded memory

**[R6.1]** The packer MUST read each segment in blocks of at most 2 MiB
(512 pages) and MUST NOT hold more than O(1) blocks per image in memory. Its
only data structure that grows with input is
`HashMap<[u8; 32], u64>` from leaf hash to store index: 40 bytes of payload
per *unique* page (hash table overhead roughly doubles it in practice). Leaf
hashes for the image Merkle tree are folded into node hashes as soon as 512
are available, so the tree costs 32 bytes per 2 MiB.

**[R6.2]** The packer MUST report its peak RSS (`VmHWM` from
`/proc/self/status`) in `peak_rss_kib`.

### 6.2 64-bit everything

**[R6.3]** Every offset, length, page index and count in the formats and in
the code MUST be `u64` (never `u32` or `usize` truncated through `as`), and
arithmetic on values read from files MUST be checked.

### 6.3 Coalesced extents

**[R6.4]** An extent is a maximal run of consecutive vaddr pages of one
segment whose store pages are also consecutive: `(va_page, store_page,
npages)`. The manifest MUST contain only coalesced extents, never a
per-page list. Its size is proportional to the number of runs, not to the
image size. Packing versions in order means the second version's identical
regions map onto the first version's contiguous store runs, so a region
identical between versions is one extent.

### 6.4 Expected numbers (arithmetic, not measurements)

For two 4 GiB images with 90% identical pages:

| Quantity | Value |
|---|---|
| pages per image | 1,048,576 |
| unique pages | 1,048,576 x 1.1 = 1,153,434 |
| `store.pages` | 4.4 GiB |
| `store.hashes` | 1,153,434 x 32 B = 36,909,888 B (35.2 MiB) |
| packer map payload | 1,153,434 x 40 B = 46.1 MB (about 50 to 100 MB with table overhead) |
| Merkle nodes per image | 2048 (64 KiB of node hashes) |
| extents per image | about 2 x (number of differing runs) + 1; with 1000 differing islands about 2001 extents, under the 4096 default budget |
| full verification per 4 GiB image | 4.29 GB / 1.48 GB/s = about 2.9 s on one core (from the measured BLAKE3 rate, S3.7) |
| sample verification | 10 pages per extent, about 20,000 pages = about 55 ms |
| broker fill check | 4.4 GiB x 1 hash = about 3.2 s on one core |
| resident memory, 2 processes, both fully touched | about 4.4 GiB (capsr) vs 8 GiB (naive) |

The prototype's `capsr-verify gen-big` / `bigbin` generate such images under
a scratch work directory and report real numbers; those, not this table,
are the measurements.

### 6.5 VMA budget with private fallback

Highly fragmented sharing (a page differing every few pages) creates many
small extents. Each costs up to two VMAs (S4.10). Past the budget (R4.13) the
image is mapped privately as a whole; partial sharing of the largest extents
first is a refinement (S14).

### 6.6 Demand paging and readahead

Shared extents are not touched at load, except by verification. With
`--verify full` every shared page is read once at load, which faults the
whole image in; GB-scale images SHOULD use `sample` and rely on the seals
plus a broker the client trusts for the rest. Private file mappings use the
normal page-cache readahead; the client MAY `madvise(MADV_WILLNEED)` the
private text it knows it will run.

### 6.7 Store growth

The broker's memfd holds the whole store in RAM (shmem, swappable only to
swap). For a GB-scale store that is resident memory whether or not any
process maps a given page: the price of sealed, verifiable sharing. Adding a
version appends its unique pages; with `F_SEAL_GROW` the running memfd
cannot grow, so a store update is a new generation (S5.5).

---

## 7. Threat model

### 7.1 Assets

A1 integrity of the code a runtime executes; A2 confidentiality of what code
a tenant runs and when (which version, which code paths); A3 ASLR secrecy of
each process; A4 availability of runtime start; A5 confidentiality of tenant
data processed by shared code.

### 7.2 Adversaries

* E1 a local unprivileged process of another tenant (other uid) on the host.
* E2 a co-tenant with the same uid (another program of the same user).
* E3 a compromised or buggy broker.
* E4 an attacker able to modify the store directory.
* E5 a foreign (Bun/JS) component in the same process (S8).

### 7.3 Side channels of cross-process sharing

* **Flush+Reload** (Yarom and Falkner, 2014) needs exactly what CAPSR
  provides: a physical page shared between attacker and victim. The attacker
  flushes a line of shared code and times its reload to learn whether the
  victim executed it. On shared *code* this leaks control flow: classic
  targets are square-and-multiply and table-driven crypto. Prime+Probe and
  other cache attacks do not need sharing; Flush+Reload does.
* **Page-cache / residency probing** (Gruss et al., 2019, page cache
  attacks): `mincore` on a mapping reveals which pages are resident. Linux
  restricts `mincore` on file mappings to callers that own the file or could
  open it for writing (documented). Measured: `mincore` on the memfd mapping
  succeeds for its owner uid **(measured)**. Same-uid clients (E2) can
  therefore see which store pages anyone has touched.
* **Dedup timing channels** (Suzaki et al., 2011; Bosman et al., "Dedup Est
  Machina", 2016; Razavi et al., "Flip Feng Shui", 2016): with scan-based
  merging (KSM, cross-VM dedup) an attacker writes to a merged page and
  times the copy-on-write fault to learn whether a page with given content
  exists elsewhere; Flip Feng Shui uses Rowhammer on a deduplicated page to
  flip bits in a victim's page. CAPSR does not merge by scanning, and shared
  pages are never writable, so the write-timing oracle does not exist. What
  remains is the knowledge that a store contains a page, which is the public
  runtime code itself. Rowhammer on a shared code page is still possible in
  principle (hardware bypasses seals; verification happens only at load).
* **ASLR.** Each client picks its own base (R4.5); shared physical pages do
  not imply shared virtual addresses. A cache side channel on shared code
  can, however, help an attacker who already knows its own layout to infer
  that a victim executed a given function, not where.
* **PFN exposure.** `/proc/PID/pagemap` shows PFNs only to
  `CAP_SYS_ADMIN` and `/proc/kpagecount` is root-only. Measured: as uid
  65534 the PFN field read 0 and opening `/proc/kpagecount` was denied
  **(measured)**. The verifier's PFN check (S12) therefore needs root and
  falls back to `Pss` otherwise. PFN knowledge helps Rowhammer targeting,
  which is why the kernel hides it.

### 7.4 Mitigations

* **[R7.1]** Per-tenant pools: a broker serves one pool; pools are not
  shared across trust domains. The default deployment is one broker per uid
  (pool = uid); cross-uid sharing MUST be an explicit, opt-in configuration.
* **[R7.2]** The broker MUST check `SO_PEERCRED` of every connection and
  MUST refuse (close without sending an fd) any peer whose uid is neither
  the broker's effective uid nor 0. Allowing further uids is a deployment
  option of a production broker; the prototype has none.
* **[R7.3]** The socket MUST live in a directory of mode 0700 owned by the
  broker uid; the socket itself SHOULD be 0600.
* **[R7.4]** The broker SHOULD pass an `O_RDONLY` re-open of the memfd
  (`open("/proc/self/fd/N", O_RDONLY)`), which still supports `MAP_SHARED`
  RX and `MAP_PRIVATE` RW mappings **(measured)** and removes
  write-permission-based capabilities from clients.
* Seals (R4.2, R4.3) and client-side hashing (R4.14) make E3 and E4 unable
  to change what a client executes without detection (with `full`).
* Secret-dependent code (crypto, comparison of secrets) SHOULD NOT be
  placed in shared pages unless it is constant-time; Codira's
  `--check-constant-time` analysis is the gate (S13).
* Sandboxed clients: seccomp filters MUST allow `connect`, `recvmsg`,
  `mmap`, `mprotect`, `fcntl(F_GET_SEALS)`; namespaces (mount, user) MUST
  make the socket path visible only to the intended pool.

### 7.5 Threat, mitigation, residual risk

| Threat | Mitigation | Residual risk |
|---|---|---|
| E3/E4 changes code before mapping | hashes re-checked by broker (R4.4) and client (`full`, R4.14); store root and manifest digest match | with `sample`/`none`, deliberate tampering of unsampled pages is not detected |
| E3 changes code after verification | `F_SEAL_WRITE` checked by client (R4.3) | none known short of a kernel bug |
| E1 Flush+Reload on shared code | per-uid pools by default (R7.1) | E2 (same uid) can still do it; same exposure as today's shared libc |
| E2 residency probing via `mincore` | per-tenant pools; `O_RDONLY` fd (R7.4) | owner uid can still probe; accepted |
| Rowhammer on a shared page | ECC memory; per-tenant pools; PFNs hidden from non-root | a bit flip after load is not detected |
| E1 connects to another tenant's broker | `SO_PEERCRED` (R7.2), 0700 dir (R7.3) | root is trusted |
| E1 learns which versions are in use | per-tenant pools | inside a pool, store contents are visible to members |
| E5 foreign code in the process | shared pages are RX-only; foreign code reaches Codira only through the bridge (S8) | foreign code in the same address space can read anything; it is outside the proof boundary by definition |
| broker DoS | private fallback (R1.3) | slower start, more memory |

---

## 8. Codira safe, unsafe and Bun boundary rules

### 8.1 What may be shared

**[R8.1]** Shared pages MUST contain only: (a) the Immutable Core, compiled
from Codira-controlled sources under R2.2; (b) read-only, non-relocated
pages of a Codira-built image (shim text and read-only metadata). They MUST
NOT contain foreign object code, JIT output, data of any process, or any
page that a process writes.

### 8.2 Why shared pages cannot hold foreign code

1. **Proof boundary.** The verifier and the Codira compiler reason about
   Codira code. Shared pages run in every process of a pool: a foreign
   function in them would execute unverified code in every tenant at once.
2. **Immutability.** Foreign runtimes (Bun's JavaScriptCore, any JIT)
   generate and patch code at run time and keep mutable state next to it;
   that violates R1.1.
3. **No outbound calls.** The core calls only through `capsr_ctx`, whose
   entries point into host code inside the proof boundary (R2.6). A shared
   page that called foreign code would make every process's behaviour depend
   on foreign code it may not have loaded.

### 8.3 Safe, unsafe and foreign code

| Kind | Examples | May be in shared pages | How it reaches the core |
|---|---|---|---|
| Safe Codira | user code, std library | as image text, if immutable and relocation-free (R8.1) | through the shim / runtime |
| Unsafe Codira (runtime internals, `unsafe` blocks, `extern` declarations) | GC, allocator glue, capi | Core only if it obeys R2.2 and is reviewed; otherwise private shim text | CJT |
| C linked into a Codira package | native sources | NO (private) | through the shim |
| Foreign runtime (Bun/JS, Python, ...) | `codira-bun`, `bun:ffi` | NEVER | IPC/worker or an unsafe FFI bridge only |

### 8.4 IPC/worker versus unsafe bridge

* **IPC/worker (preferred).** The foreign runtime lives in its own process
  and talks to a Codira process over a socket or pipe. CAPSR shares pages
  among Codira processes only; the foreign process never maps the pool.
  Isolation is the process boundary.
* **Unsafe FFI bridge.** The foreign runtime loads a Codira library into its
  own process (today: `bun:ffi` over a `.codiralib`, generated by
  `codira bindgen --runtime bun`). **[R8.2]** In that process the runtime
  MUST be loaded privately (the plain system loader); a foreign-runtime
  process MUST NOT connect to a CAPSR broker in revision 1. Callbacks from
  Codira into JS go through bridge code in private pages, never through
  `capsr_ctx` of a shared core.

### 8.5 What the verifier's proof boundary covers

`capsr-verify` proves, by running them, the following properties of the
prototype on the host where it runs: behaviour equals the plain-`dlopen`
oracle; core pages are physically shared; the fallbacks give the right
answer. It does not prove anything about foreign code, about processes that
do not use the CAPSR loader, or about side channels (S7).

---

## 9. Failure modes and fallbacks

**[R9.1]** Every row below MUST end in either a private mapping with the
right result, or a clean exit with a JSON error line and a non-zero status.
The `fallbacks` array of the client report MUST name each fallback taken,
with the reason code from this table.

| Code | Condition | Detection | Action | Observable signal |
|---|---|---|---|---|
| `broker_unavailable` | socket missing, `ECONNREFUSED`, broker killed, timeout (2 s) | `connect`/`recvmsg` error | whole image private | `fallbacks:[{reason:"broker_unavailable"}]`, `shared_pages:0` |
| `protocol_error` | short or malformed reply, wrong magic or version, no fd, more than one fd | reply parsing | whole image private; close any received fds | same |
| `root_mismatch` | reply store root or manifest digest differs from the client's manifest | compare | whole image private | same |
| `seal_missing` | `F_GET_SEALS` lacks SHRINK, GROW or WRITE (`--no-seal`), or size wrong | `fcntl`, `fstat` | whole image private | same |
| `memfd_unsupported` | broker: `memfd_create` `ENOSYS`/`EINVAL` without `MFD_EXEC`, or `F_ADD_SEALS` `EINVAL` | syscall error | broker exits non-zero; clients see `broker_unavailable` | broker stderr |
| `noexec_policy` | `mmap(PROT_EXEC)` of the memfd fails with `EACCES`/`EPERM` | `mmap` error | that extent private (and all later ones) | per-extent entries |
| `hash_mismatch` | page of an extent differs from `store.hashes` (`--corrupt-page`) | client verification | that extent private | `{reason:"hash_mismatch", va_page, npages}` |
| `vma_budget` | VMAs needed exceed the budget or `max_map_count` headroom | R4.13 | whole image private | `{reason:"vma_budget", needed, budget}` |
| `enomem` | `mmap` of a shared extent fails with `ENOMEM` | `mmap` error | that extent private; if the private map fails too, clean exit 3 | per-extent entry |
| `manifest_invalid` | manifest JSON invalid, unknown `format_version` or `hash_alg`, extents overlapping or outside segments, relocation target in a shared page | parse and validate | image loaded privately from the ELF file's own headers | `{reason:"manifest_invalid", detail}` |
| `version_skew` | file `build_id`/size differ from manifest | compare after parsing the file | manifest ignored, image loaded privately from its own headers | `{reason:"version_skew"}` |
| `shim_mismatch` | shim table magic/version/layout_id/epoch/core_abi differs from manifest, or `capsr_entry` returned NULL | R2.5 | clean exit 3: the image does not match what it claims to be | JSON error line |
| `unsupported_image` | wrong machine, unsupported relocation type, malformed ELF | parser | clean exit 3 | JSON error line |
| store corrupt on broker | page differs from `store.hashes` at fill | R4.4 | broker refuses to start | broker exit status, clients `broker_unavailable` |

Exit statuses of `capsr-host run`: 0 success (with or without fallbacks), 2
usage error, 3 image cannot be loaded at all. The loader MUST NOT install
signal handlers to hide crashes; R1.3 is met by validating before mapping.

---

## 10. Wire protocol and file formats

### 10.1 Transport

`AF_UNIX`, `SOCK_STREAM`, path given by `--socket`. One request and one reply
per connection; the broker closes the connection after replying. All
integers little endian.

### 10.2 HELLO

Request (client to broker), 16 + `pool_len` bytes:

| Offset | Size | Field | Value |
|---|---|---|---|
| 0 | 8 | magic | ASCII `CAPSRQ01` |
| 8 | 4 | proto | 1 |
| 12 | 4 | pool_len | 0..64 |
| 16 | pool_len | pool | UTF-8 pool name; empty = whatever this socket serves |

Reply (broker to client), exactly 96 bytes, sent with one `sendmsg` carrying
one `SCM_RIGHTS` fd when `status = 0` and none otherwise:

| Offset | Size | Field | Value |
|---|---|---|---|
| 0 | 8 | magic | ASCII `CAPSRA01` |
| 8 | 4 | proto | 1 |
| 12 | 4 | status | 0 ok, 1 bad request, 2 unknown pool, 3 peer refused, 4 internal |
| 16 | 8 | store_pages | number of 4 KiB pages in the memfd |
| 24 | 32 | store_root | S3.6 |
| 56 | 32 | manifest_digest | `BLAKE3(0x03 \|\| manifest.json bytes)` as the broker read them |
| 88 | 4 | seals | `F_GET_SEALS` as the broker saw it (informational, R4.3) |
| 92 | 4 | reserved | 0 |

**[R10.1]** The client MUST receive with a control buffer large enough for
several fds, MUST close every fd beyond the first, MUST use
`MSG_CMSG_CLOEXEC`, and MUST treat a reply that is short, has `MSG_CTRUNC`,
or has a wrong magic/proto as `protocol_error`. A broker with a peer it
refuses (R7.2) SHOULD reply `status = 3` without an fd.

### 10.3 Store files

| File | Content |
|---|---|
| `store.pages` | `N x 4096` bytes: unique pages in store order, no header |
| `store.hashes` | `N x 32` bytes: `store.hashes[i] = leaf(store.pages[i])`, no header |
| `manifest.json` | UTF-8 JSON, S10.4 |

**[R10.2]** `len(store.pages) / 4096 == len(store.hashes) / 32 ==
manifest.store.pages`, else the store is invalid.

### 10.4 `manifest.json` (format version 1)

```json
{
  "format": "capsr-manifest",
  "format_version": 1,
  "hash_alg": "blake3-256",
  "page_size": 4096,
  "node_pages": 512,
  "arch": "x86_64",
  "store": { "pages": 61, "root": "<hex64>" },
  "images": [
    {
      "name": "v22",
      "path": "/abs/path/rt/build/rt_v22.so",
      "file_size": 151552,
      "build_id": "<hex of NT_GNU_BUILD_ID>",
      "layout_id": 1,
      "epoch": 2201,
      "pinned": true,
      "entry": { "symbol": "capsr_entry", "vaddr": 8192 },
      "span": 155648,
      "core": { "vaddr": 4096, "size": 135168 },
      "merkle_root": "<hex64>",
      "segments": [
        {
          "vaddr": 4096, "memsz": 135168, "filesz": 135168, "file_offset": 4096,
          "flags": 5, "kind": "shared",
          "extents": [ { "va_page": 1, "store_page": 0, "npages": 33 } ],
          "private_runs": []
        },
        {
          "vaddr": 147456, "memsz": 8200, "filesz": 520, "file_offset": 147456,
          "flags": 6, "kind": "private", "extents": [], "private_runs": [[36, 3]]
        }
      ],
      "relocs": [[147456, 8192], [147464, 8256]]
    }
  ]
}
```

(The numbers above illustrate the shape; they are not the prototype's
output.)

Field rules:

* All numbers are unsigned 64-bit integers written as JSON integers (no
  floats, no strings). Readers MUST reject values above `2^64 - 1` and
  SHOULD reject values above `2^53` unless their JSON parser keeps `u64`
  exactly. **[R10.3]**
* `flags` is `p_flags` (`PF_X = 1`, `PF_W = 2`, `PF_R = 4`). `kind` is
  `"shared"` for a non-writable segment (even if some pages are private) and
  `"private"` for a writable one.
* `extents` are sorted by `va_page`, non-overlapping, coalesced (R6.4), and
  lie within the segment's pages; `va_page` is `vaddr / 4096` relative to
  the image base. `private_runs` lists `[va_page, npages]` runs of the
  segment's file-backed pages that are not in an extent. Extents plus
  private runs cover every file-backed page of the segment exactly once.
* `relocs` is the list of `[r_offset, r_addend]` of all `R_X86_64_RELATIVE`
  relocations, in file order. (Revision 1 inlines them; S14 discusses large
  relocation tables.)
* `span` is the reservation size in bytes (multiple of 4096). `core` is
  `null` for an image without a `.capsr_core` section.
* Unknown fields MUST be ignored; a missing required field is
  `manifest_invalid`.

### 10.5 Tool output

`capsr-pack` prints one JSON object (with `--json`, only that):

```json
{"total_pages":..,"unique_pages":..,"shared_pages":..,"dedup_ratio":..,
 "extents":..,"peak_rss_kib":..,"elapsed_ms":..}
```

`total_pages` counts shared-eligible pages over all images;
`shared_pages` counts those whose store page is referenced by more than one
image-page; `dedup_ratio = total_pages / unique_pages` (the one float).

`capsr-host run` prints one line:

```json
{"pid":..,"image":"v30","version":30,"result":..,"base":"0x7f..","mapped_extents":..,
 "shared_pages":..,"private_pages":..,"fallbacks":[..],
 "timings_us":{"connect":..,"map":..,"reloc":..,"entry":..}}
```

`capsr-verify` prints human-readable lines and then one JSON summary
`{"checks":[{"name":..,"status":"pass|fail|skip","detail":..}],"ok":bool}`;
its exit status is 0 only if no check failed. **[R10.4]** A check MUST report
`skip` with the reason (not `fail`) when the kernel lacks the feature it
needs (memfd, seals, pagemap PFNs as non-root, `kpagecount`).

---

## 11. Portability

### 11.1 Page size

The identity page is 4 KiB everywhere (R3.1). On a kernel with page size
`K` (ARM64: 4, 16 or 64 KiB), the mapping unit is `K`:

* The linker script MUST align segments and the core to `max(K)` the build
  targets (`@PAGE@` in `rt/capsr.ld.in`, `-z max-page-size`).
* The packer, given `--map-unit K`, emits extents only for runs aligned to
  `K` in both vaddr and store offset, and stores groups of `K / 4096` leaves
  contiguously so a group can be mapped as one kernel page. A group is
  shared only if all its leaves are shared-eligible; one relocated 4 KiB
  leaf makes the whole `K` unit private. Expect less sharing with 64 KiB
  pages. NOT IMPLEMENTED (the prototype supports `K = 4096` only and MUST
  refuse to run, `unsupported_image`, when `sysconf(_SC_PAGESIZE) != 4096`).

### 11.2 Instruction cache

x86_64 keeps instruction and data caches coherent; no flush is needed after
relocating or hot-patching. ARM64 does not: after writing a code page (hot
patch, or relocating a private text page) the loader MUST call
`__builtin___clear_cache(start, end)` before executing it. Pages that only
arrive by `mmap` of the memfd need no user flush (the kernel maintains
coherence when it maps a page executable).

### 11.3 BTI, PAC, CET

* ARM64 BTI: images built with BTI carry `GNU_PROPERTY_AARCH64_FEATURE_1_BTI`;
  the loader MUST then map their executable pages with `PROT_BTI`. Direct
  `b`/`bl` into CJT slots need no landing pad; indirect targets (shim table
  functions, host callbacks) need `bti c`.
* ARM64 PAC (`pac-ret`): return-address signing uses per-process keys held
  in registers, not code bytes, so identical code is still identical. No
  effect on sharing.
* x86 CET/IBT: revision 1 builds with `-fcf-protection=none`. Enabling IBT
  adds `endbr64` at indirect-call targets, and every image of a family must
  use the same setting (S5.3).

### 11.4 Thunk encoding

| Arch | Slot (16 bytes) | Reach |
|---|---|---|
| x86_64 | `E9 rel32` + 11 x `CC` | +-2 GiB |
| ARM64 | `b imm26` (4 B) + 3 x `brk #0`; with BTI: `bti c; b imm26; brk; brk`; far: `adrp x16; add x16; br x16; brk` | +-128 MiB for `b`; 4 GiB for `adrp` |

### 11.5 Where the x86-isms live (R1.4)

| x86_64 item | Location | ARM64 change |
|---|---|---|
| `PAGE = 4096` mapping unit | `capsr-common` constants | `sysconf` + map-unit groups |
| `EM_X86_64` (62) check | `capsr-common` ELF parser | `EM_AARCH64` (183) |
| `R_X86_64_RELATIVE` (8) | `capsr-common` relocation reader, `capsr-host` loader | `R_AARCH64_RELATIVE` (1027) |
| CJT encoding, trap byte 0xCC | `rt/core.c`, `rt/capsr.ld.in` | S11.4, `brk` fill |
| `-fcf-protection=none` | `rt/build.sh` | `-mbranch-protection=` policy |
| no icache flush | `capsr-host` `sys.rs` hot patch | `__builtin___clear_cache` |
| `MFD_EXEC`, syscalls via libc | `capsr-host` `sys.rs` | none (generic Linux) |

### 11.6 Other kernels

* Linux < 3.17: no `memfd_create`; < 6.3: no `MFD_EXEC`/`F_SEAL_EXEC`
  (handled by the retry, R4.1).
* FreeBSD: `memfd_create` and `F_ADD_SEALS` exist (documented in
  `memfd_create(2)` of FreeBSD 13); not tested.
* macOS: no memfd or seals; a port would use `shm_open` + `mach_vm`
  read-only memory entries and is out of scope.
* Windows: shared sections (`CreateFileMapping` with `SEC_IMAGE`) are a
  different design; out of scope.

---

## 12. Conformance table

Prototype locations refer to the layout of `capsr/` (crates
`capsr-common`, `capsr-pack`, `capsr-host`, `capsr-verify`; `rt/`). Status
values: **P** = implemented by the prototype at the named location and
exercised by the named check; **NOT IMPLEMENTED** = specified, but absent from
the prototype. This table was re-checked against the finished prototype; the
verifier's own output is the authority on what passes.

| Req | Summary | Prototype location / check | Status |
|---|---|---|---|
| R1.1 | only non-writable, unrelocated pages shared | `capsr-common` canonicalization; `capsr-pack`; verify `sharing` | P |
| R1.2 | no foreign code in shared pages | `rt/` build rules; S8 (design) | P (by construction) |
| R1.3 | every failure falls back privately or exits cleanly | `capsr-host` loader; verify `fallback` | P |
| R1.4 | x86-isms isolated | S11.5 locations | P |
| R2.1 | core own PT_LOAD at same vaddr/offset, page-padded | `rt/capsr.ld.in`; `capsr-pack` core check | P |
| R2.2 | core has no globals/rodata/relocs | `rt/build.sh` checks on `core.o`; R3.5 in packer | P |
| R2.3 | shims call core only via CJT | `rt/core.h`, `rt/shim_*.c` | P |
| R2.4 | only `capsr_entry` exported; NULL on bad host | `rt/exports.map`, `rt/shim_glue.h` | P |
| R2.5 | host checks shim table against manifest | `capsr-host` loader | P |
| R2.6 | host callbacks inside proof boundary | `capsr-host` (Rust callbacks) | P |
| R2.7 | broker output untrusted until checked | `capsr-host` client | P |
| R3.1 | 4 KiB identity page | `capsr-common` constants | P |
| R3.2 | domain-separated BLAKE3 | `capsr-common` hashing, unit tests | P |
| R3.3 | strict, bounds-checked ELF validation | `capsr-common` ELF parser, unit tests | P |
| R3.4 | shared-eligibility rule | `capsr-common` canonicalization | P |
| R3.5 | refuse relocated core page | `capsr-pack`; unit test | P |
| R3.6 | relocs from PT_DYNAMIC; RELATIVE only | `capsr-common` ELF parser | P |
| R3.7 | core PIC, self-relative only | `rt/build.sh` flags and object checks | P |
| R3.8 | same store index iff same hash | `capsr-pack` | P |
| R3.9 | roots in manifest and reply | `capsr-common` Merkle; `capsr-host` HELLO | P |
| R3.10 | `hash_alg` named; unknown refused | `capsr-common` manifest | P (only `blake3-256`; `sha256` NOT IMPLEMENTED) |
| R4.1 | memfd flags and `MFD_EXEC` retry | `capsr-host` `sys.rs` | P |
| R4.2 | seals applied | `capsr-host` broker | P |
| R4.3 | client checks seals and size | `capsr-host` client; verify `fallback` (`--no-seal`) | P |
| R4.4 | broker re-hashes store | `capsr-host` broker | P |
| R4.5 | PROT_NONE reservation, MAP_FIXED inside | `capsr-host` `sys.rs` | P |
| R4.6 | layout-preserving invariant | verify `behaviour` (oracle equality) | P |
| R4.7 | shared extents never writable | `capsr-host` loader | P |
| R4.8 | RELATIVE relocs only into private pages | `capsr-host` loader | P |
| R4.9 | hot patch is MAP_PRIVATE | `capsr-host --hotpatch`; verify `fallback` hotpatch check | P |
| R4.10 | CJT shape | `rt/core.c`; `rt/build.sh` byte check | P |
| R4.11 | CJT append-only | `rt/core.c` reserved slots; review rule | P (no automated history check) |
| R4.12 | layout_id/epoch recorded and checked | `capsr-pack`, `capsr-host` | P |
| R4.13 | VMA budget | `capsr-host` loader (`--vma-budget`) | P |
| R4.14 | client verification modes | `capsr-host --verify`; verify `fallback` (`--corrupt-page`) | P |
| R5.1 | reproducible core, same core hash in all images | `rt/build.sh` | P |
| R5.2 | build-id present and recorded | `rt/build.sh` (`--build-id=sha1`), `capsr-pack` | P |
| S5.5 | page GC, pinning, grace period | none | NOT IMPLEMENTED |
| S5.7 | perf map / debugger integration | none (only `base`, `build_id` reported) | NOT IMPLEMENTED |
| R6.1 | streaming, bounded memory packer | `capsr-pack`; verify `gen-big`/`bigbin` | P |
| R6.2 | peak RSS reported | `capsr-pack` | P |
| R6.3 | u64 everywhere, checked arithmetic | all crates; parser unit tests | P |
| R6.4 | coalesced extents only | `capsr-pack` | P |
| R7.1 | per-tenant pools, opt-in cross-uid | `--pool` names the memfd; one broker per pool | P (no multi-pool broker) |
| R7.2 | `SO_PEERCRED` check | `capsr-host` broker | P |
| R7.3 | 0700 socket dir | `capsr-host` broker | P |
| R7.4 | `O_RDONLY` memfd re-open | `capsr-host` broker (ready line reports `"fd":"rdonly"`) | P (SHOULD) |
| S7.4 | seccomp / namespace profiles | none | NOT IMPLEMENTED |
| R8.1 | only Codira-built immutable code shared | `rt/` and packer rules | P |
| R8.2 | foreign-runtime processes load privately | integration (S13) | NOT IMPLEMENTED (no Codira integration yet) |
| R9.1 | every fallback reported with its code | `capsr-host` client report | P |
| R10.1 | HELLO receive rules | `capsr-host` `sys.rs` | P |
| R10.2 | store file sizes consistent | `capsr-common` store reader | P |
| R10.3 | u64 JSON integers | `capsr-common` manifest | P |
| R10.4 | skip, not fail, on missing kernel features | `capsr-verify` | P |
| S11.1 | 16K/64K map units | none; prototype refuses non-4K kernels | NOT IMPLEMENTED |
| S11.2-11.4 | ARM64 icache, BTI, thunks | none | NOT IMPLEMENTED |
| S4.10 | huge-page (2 MiB) backing | none | NOT IMPLEMENTED |

Checks of `capsr-verify` and what they establish:

| Check | Establishes |
|---|---|
| `behaviour` | each of v22 and v30 run through `capsr-host run` prints its own behaviour string and `result` equal to a plain `dlopen` of the same `.so` in a child process (R4.6); v22 and v30 results differ |
| `sharing` | two live clients (v22, v30, `--hold`): every resident core page has the same PFN in both `/proc/PID/pagemap` and `kpagecount >= 2` (root); otherwise `Pss < Rss` for the memfd mapping; total distinct physical pages of both processes' image ranges is well below `--mode naive` |
| `fallback` | `--corrupt-page` on a core page: that extent is reported `hash_mismatch` and the result still equals the oracle; broker killed: `broker_unavailable` and correct result; `--no-seal`: `seal_missing`; `--hotpatch` in A: B's bytes unchanged and A's PFN differs from B's |
| `gen-big`, `bigbin` | streaming packer on multi-GB synthetic images: bounded `peak_rss_kib`, extents within budget, demand-paged map, `sample` verification time |

---

## 13. Integration plan for Codira

### 13.1 How things work today

Read from the Codira sources:

* `crates/codira/src/bin/codira-launcher.rs` calls
  `codira::exe::run_embedded()`; the launcher binary *is* the runtime: it
  links `codira_runtime` statically.
* `crates/codira_launcher/src/exe.rs`: `codira build --exe` appends a payload
  `[entry][count]{[name][bytes]}...[payload offset: u64][CODIRAX1]` to the
  launcher. At start the launcher unpacks the `.codiralib` files into
  `$TMPDIR/codira-exe/<hash>/` once, then calls
  `Runtime::builder(dir/"mod.codiralib").finish()` and invokes the entry.
* `crates/codira/src/ops/build.rs`: compiles the package, then calls
  `exe::bundle(find_launcher(), output_dir, "main", output)` when `--exe`
  is given.
* `crates/codira_abi`: the compiler/runtime ABI. `ABI_VERSION = 00_04_00`;
  a `.codiralib` exports `get_version`, `get_info` (an `AssemblyInfo` with a
  `DispatchTable` of prototypes and mutable function pointers) and
  `set_allocator_handle`; `runtime_functions::CATALOGUE` lists the 97
  runtime functions generated code may call, with their effects.
* `crates/codira_runtime`: loads libraries through `codira_libloader`
  (`libloading`, i.e. `dlopen`), fills dispatch tables
  (`link_all_functions`), owns the GC, hot reload and the `native_*`
  services. `crates/codira_runtime_capi`: the C API (`codira_alloc`,
  `codira_gc_*`, `codira_runtime_create`, `codira_runtime_update`, ...).
* Bun: `bindings/bun` (`codira-bun`) builds a package and loads the library
  into Bun with `bun:ffi`, using bindings from `codira bindgen --runtime
  bun`.

### 13.2 Selecting a runtime version from a built executable

1. `codira build --exe` writes a second trailer record before the payload
   offset: `[runtime record: u64 len][json]` with
   `{"runtime_version":"26.12","abi_version":400,"layout_id":N,"epoch":N,
   "core_abi":N,"build_id":"..","core_root":".."}`, and a new magic
   `CODIRAX2` so that old launchers reject it instead of misreading it.
   Executables with `CODIRAX1` keep today's behaviour (statically linked
   runtime).
2. The launcher splits in two: a small **loader launcher** (no runtime
   inside, `#![forbid(unsafe_code)]` except a `sys` module as in
   `capsr-host`) and the runtime as an image `rt_<version>.so` built to this
   spec, installed under `$CODIRA_HOME/runtimes/<version>/`.
3. In `exe::run_embedded`, after `read_payload` and `unpack` and before
   `Runtime::builder`: if the payload has a runtime record and
   `CODIRA_CAPSR` is not `0`, call the CAPSR client
   (`capsr_host::load(store, image, socket)`) to map
   `rt_<version>.so`; on any fallback the same call maps it privately. The
   result is a `capsr_shim_table`-like runtime table whose `create`,
   `load_library` and `invoke` replace the direct `Runtime` calls. With no
   runtime installed for that version the launcher MUST exit with an error
   naming the version (never run on a different runtime silently: that is
   the DLL-hell this design removes).
4. The broker socket is `$XDG_RUNTIME_DIR/capsr/<pool>.sock` (pool = uid by
   default), started on demand by the launcher or by a user service.

### 13.3 What the compiler must emit

* In `AssemblyInfo` (an `ABI_VERSION` bump to 00_05_00): the required
  `layout_id`, `epoch` range and `core_abi` of the runtime, so the runtime
  can refuse a library compiled for another object layout (today the header
  layout is implicit in the runtime version).
* A **core ABI slot map**: give every `RuntimeFunction` in
  `runtime_functions::CATALOGUE` a stable `slot: u16`, and commit a
  `core_slots.lock` listing `slot name signature`. A test in
  `codira_abi/tests` (next to `runtime_catalogue.rs`) fails if any existing
  line changed or was removed (R4.11, append-only); new functions append.
* Generated code keeps calling runtime functions through the dispatch
  table it already has; the shim fills those entries with CJT slot addresses
  (for core functions) or shim functions (for stateful ones). No change to
  the code generators beyond the metadata.

Done so far: the slot map is `crates/codira_abi/core_slots.lock`, and
`crates/codira_abi/tests/core_slots.rs` keeps it: every catalogued function
has one slot with its present signature, and a digest of the released lines
stops one being edited or removed. It is a list of names and signatures only;
nothing calls through slots yet. The `layout_id`/`epoch` fields are not in
`AssemblyInfo`.

### 13.4 Splitting the runtime and C API into core and shim

| Goes to the Immutable Core (CJT) | Stays in the versioned shim (private data, may be shared text) |
|---|---|
| pure algorithms over caller-provided memory: string comparison and search, UTF-8 validation, formatting of integers and floats, array growth arithmetic, hashing (`native_hash` non-secret parts), JSON tokenizing, GC mark/sweep loops written against a heap descriptor passed in the context | everything with state or environment access: `Runtime` itself, dispatch-table linking, hot reload (`codira_runtime_update`, update gate, probation), allocator handle, GC roots/pins (`codira_gc_root`, `codira_gc_pin`), threads and preemption signals, `native_fs`, `native_net`, `native_process`, `native_time`, TLS and database services |
| constant-time crypto primitives that pass `--check-constant-time` | non-constant-time or table-driven crypto (Flush+Reload, S7.3) |

The capi functions keep their names and signatures; their bodies live in the
shim and call core slots for the algorithmic parts. Rust code in the core
must be built `#![no_std]`, without `alloc`, with
`-C relocation-model=pic`, no statics, and its output checked by the same
`core.o` rules as `rt/` (R2.2): a Rust core is the main porting work and is
the riskiest phase.

### 13.5 Keeping Bun/TS outside

* `codira-bun` keeps loading libraries with `bun:ffi` and a privately loaded
  runtime (R8.2). It never connects to a broker.
* For workloads where many Bun processes call Codira, the RECOMMENDED shape
  is a Codira worker process (shared runtime pages via CAPSR) that Bun
  talks to over IPC; `codira bindgen` can generate the IPC stubs later.

### 13.6 Rollout

| Phase | Content | Exit criterion |
|---|---|---|
| 0 | this prototype (`capsr/`, mock runtime) | `capsr-verify all` passes |
| 1 | slot map + lock test in `codira_abi`; no behaviour change (done) | test in CI |
| 2 | runtime record in `--exe` payloads (`CODIRAX2`); launcher reads it but still uses the built-in runtime | old and new executables run |
| 3 | runtime core as a freestanding image on Linux x86_64, loaded privately by the launcher behind `CODIRA_CAPSR=1` | full test suite under the flag |
| 4 | broker per uid, opt-in sharing; `codira doctor`-style report of sharing and fallbacks | memory measured on K >= 8 versions |
| 5 | default on for same-uid on Linux x86_64 | no regression in start time |
| 6 | ARM64 (S11), GC of pages (S5.5), multi-tenant pools | |

---

## 14. Open questions

* **Surviving insertions.** One added instruction early in the core shifts
  every later page. Packing the core in fixed-size, page-aligned units
  (functions bucketed by name hash, each bucket padded to a page boundary,
  calls between buckets through the CJT) would confine a change to its
  bucket at the cost of padding. Content-defined chunking does not help for
  mapping because mappings need page alignment.
* **2 MiB huge-page backing** of fully shared, aligned node runs
  (`shmem_enabled = within_size` or `MFD_HUGETLB`, which supports seals since
  Linux 4.16): fewer TLB misses and VMAs, but all-or-nothing per 2 MiB.
* **KSM comparison.** Measure KSM over anonymous copies of the same images
  (`MADV_MERGEABLE`) against CAPSR: merge latency, CPU, and the timing
  channel.
* **fs-verity instead of a memfd.** A `store.pages` file with fs-verity
  enabled is read-only and verified by the kernel per page on read, and its
  page cache is evictable, unlike the memfd's shmem. Mapping it directly
  would remove the broker's RAM cost (S6.7) but needs a filesystem with
  fs-verity and loses the per-pool isolation the fd gives.
* **io_uring broker.** One request per connection is enough at start
  rates; an io_uring loop matters only for thousands of starts per second.
* **eBPF telemetry.** Count faults on shared ranges and fallbacks per
  reason without instrumenting clients.
* **Large relocation tables.** Revision 1 inlines relocations in the
  manifest; for images with millions of relocations, reference the file's
  own `.rela.dyn` (offset, size, digest) instead.
* **Partial sharing under the VMA budget.** Map the largest extents shared
  and the rest privately instead of all-or-nothing.
* **Debug key.** Use the image root of the core range as a
  version-independent debuginfod key.

---

## Appendix A. Constants

| Name | Value | Where |
|---|---|---|
| `PAGE` | 4096 | identity page, x86_64 map unit |
| `NODE_PAGES` | 512 (2 MiB) | Merkle node, packer block |
| `CORE_VADDR` | one page (0x1000 on x86_64) | `rt/capsr.ld.in` |
| `CJT_SLOTS`, `CJT_SLOT_SIZE` | 64, 16 | `rt/core.h` |
| `CAPSR_HOST_ABI`, `CAPSR_CORE_ABI` | 1, 1 | `rt/core.h` |
| `CAPSR_SHIM_MAGIC` | 0x4d48535253504143 (`CAPSRSHM`) | `rt/core.h` |
| request / reply magic | `CAPSRQ01` / `CAPSRA01` | S10.2 |
| domain bytes | leaf 0x00, node 0x01, root 0x02, manifest 0x03 | S3.2 |
| default VMA budget | 4096 per image | R4.13 |
| `MFD_EXEC`, `MFD_NOEXEC_SEAL`, `F_SEAL_EXEC` | 0x10, 0x8, 0x20 | Linux UAPI |
| broker connect/receive timeout | 2 s | S9 |

## Appendix B. Measured kernel facts

Probe programs (small C files) were compiled with gcc 13 and run as root
in the reference container unless noted.

| Fact | Result |
|---|---|
| page size | 4096 |
| `vm.max_map_count` | 65530 |
| `vm.memfd_noexec` | 0 (outer namespace) |
| `memfd_create(MFD_CLOEXEC\|MFD_ALLOW_SEALING\|MFD_EXEC)` | ok |
| `MFD_NOEXEC_SEAL` memfd | seals 0x20; `mmap(PROT_EXEC, MAP_SHARED)` still ok |
| `memfd_noexec = 1` / `2` (fresh PID namespace) | 1: `MFD_EXEC` ok, no flag gives seals 0x20; 2: `MFD_EXEC` `EACCES`, no flag ok; RX mmap ok in both |
| add `SHRINK\|GROW\|WRITE\|EXEC\|SEAL` | ok, seals 0x3f |
| sealed: RX `MAP_SHARED` / RW `MAP_SHARED` / `mprotect` W / `pwrite` | ok / `EPERM` / `EACCES` / `EPERM` |
| sealed: RW `MAP_PRIVATE`, write | ok; PFN diverges from shared page, shared byte unchanged |
| `O_RDONLY` re-open via `/proc/self/fd` | RX shared and RW private mappings ok, seals readable |
| `MAP_FIXED` into a `PROT_NONE` reservation | ok; `MAP_FIXED_NOREPLACE` over it gives `EEXIST` |
| isolated 4 KiB mappings in one reservation | `ENOMEM` after 32,754 (2 VMAs each) |
| two processes, same memfd page | same PFN, `kpagecount = 2`, `Pss` 512 kB of `Rss` 1024 kB |
| PFN as uid 65534 | 0; `/proc/kpagecount` open denied |
| mmap of a 256-page extent | 1.7 us |
| `mincore` on the memfd mapping (owner) | ok |
| THP | `enabled = madvise`, `shmem_enabled = never` |
| KSM | `run = 0` |
| BLAKE3 leaf hashing, 4 KiB pages, one thread | 1466 to 1490 MB/s |
| SHA-256, 4 KiB blocks, one thread (`openssl speed`) | 1769 MB/s |

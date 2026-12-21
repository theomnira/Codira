//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Loader client (`capsr-host run`): gets the sealed memfd from the broker, maps shared extents and private segments into one reservation, verifies, relocates, enters the runtime and reports one JSON line.
//!
//! Order of operations (SPEC S4.4 to S4.11, S9):
//! 1. parse the manifest (hostile input) and the ELF file; check build-id
//!    and size (`version_skew`), cross-check the manifest against the ELF
//!    (`manifest_invalid`); either failure loads the image privately from
//!    its own headers;
//! 2. VMA budget (`vma_budget`), store hashes, HELLO, root / digest
//!    comparison, seals and size of the received fd: any failure maps the
//!    whole image privately;
//! 3. reserve the span `PROT_NONE`, then map region by region with
//!    `MAP_FIXED` inside it. Each shared extent is verified through its final
//!    mapping before anything executes; a mismatch (or an `mmap` failure)
//!    remaps just that extent privately from the original file;
//! 4. zero `.bss` tails, apply `R_X86_64_RELATIVE` relocations into private
//!    writable pages only, restore final protections;
//! 5. optional copy-on-write hot patch;
//! 6. call `capsr_entry`, check the shim table against the manifest, run the
//!    workload, print the report, optionally hold.
//!
//! Exit statuses: 0 success (with or without fallbacks), 2 usage error,
//! 3 the image cannot be loaded at all (JSON error line on stdout).

use std::{
    fs::File,
    io::{self, BufRead, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::{FileExt, MetadataExt},
    },
    path::Path,
    time::{Duration, Instant},
};

use capsr_common::{
    canon::{plan_image, ImagePlan},
    consts::{HASH_LEN, MANIFEST_FILE, PAGE_SIZE, STORE_HASHES_FILE},
    elf::FileSource,
    hash::{leaf_hash, to_hex},
    manifest::{Image, Manifest},
    Hash32,
};
use serde::Serialize;

use crate::{
    cli::{Mode, RunArgs, Verify},
    hostapi::{ShimTable, CORE_ABI, HOST_API, SHIM_MAGIC, SHIM_TABLE_SIZE},
    plan::{LoadPlan, Origin, Region, Source},
    proto::{self, Reply},
    sys::{self, Backing, Prot, Reservation},
};

/// Broker connect / reply timeout (SPEC S9 `broker_unavailable`).
pub const BROKER_TIMEOUT: Duration = Duration::from_secs(2);
/// VMAs kept free for the rest of the process (SPEC R4.13).
pub const VMA_HEADROOM: u64 = 1024;
/// Extra pages hashed per extent by `--verify sample`.
pub const SAMPLE_PAGES: u64 = 8;
/// Longest behaviour string accepted.
const MAX_BEHAVIOUR: u64 = 4096;

/// One fallback entry of the report (SPEC S9 reason codes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fallback {
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub va_page: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub npages: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Fallback {
    fn new(reason: &'static str, detail: impl Into<String>) -> Self {
        Fallback {
            reason,
            va_page: None,
            npages: None,
            needed: None,
            budget: None,
            detail: Some(detail.into()),
        }
    }

    fn extent(reason: &'static str, r: &Region, detail: impl Into<String>) -> Self {
        Fallback {
            va_page: Some(r.va_page),
            npages: Some(r.npages),
            ..Fallback::new(reason, detail)
        }
    }
}

/// `timings_us`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Timings {
    pub connect: u64,
    pub map: u64,
    pub reloc: u64,
    pub entry: u64,
    pub verify: u64,
    pub workload: u64,
}

/// Result of `--hotpatch`.
#[derive(Debug, Clone, Serialize)]
pub struct Hotpatch {
    pub va_page: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new: Option<u8>,
    pub detail: String,
}

/// The one JSON line `capsr-host run` prints (SPEC S10.5; the fields after
/// `timings_us` are additions).
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub pid: u32,
    pub image: String,
    pub version: u32,
    pub result: u64,
    pub base: String,
    pub mapped_extents: u64,
    pub shared_pages: u64,
    pub private_pages: u64,
    pub fallbacks: Vec<Fallback>,
    pub timings_us: Timings,
    pub mode: &'static str,
    pub verify: &'static str,
    pub plan: &'static str,
    pub behaviour: String,
    pub header_size: u64,
    pub layout_id: u32,
    pub epoch: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature: Option<u64>,
    pub seed: u64,
    pub span: u64,
    pub build_id: String,
    pub verified_pages: u64,
    pub vma_estimate: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotpatch: Option<Hotpatch>,
}

/// A failure that ends the run (exit 3, or 2 for usage).
#[derive(Debug)]
struct Fatal {
    status: i32,
    code: &'static str,
    detail: String,
}

fn fatal<T>(code: &'static str, detail: impl Into<String>) -> Result<T, Fatal> {
    Err(Fatal {
        status: 3,
        code,
        detail: detail.into(),
    })
}

fn us(t: Instant) -> u64 {
    t.elapsed().as_micros() as u64
}

/// Lenient lookup of an image path in a manifest that failed validation.
fn lenient_path(store: &Path, name: &str) -> Option<String> {
    let bytes = std::fs::read(store.join(MANIFEST_FILE)).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v.get("images")?
        .as_array()?
        .iter()
        .find(|i| i.get("name").and_then(|n| n.as_str()) == Some(name))?
        .get("path")?
        .as_str()
        .map(String::from)
}

/// HELLO exchange; returns the checked memfd.
fn connect_broker(path: &Path, m: &Manifest, digest: Hash32) -> Result<File, Fallback> {
    let unavailable = |d: String| Fallback::new("broker_unavailable", d);
    let protocol = |d: String| Fallback::new("protocol_error", d);
    let deadline = Instant::now() + BROKER_TIMEOUT;
    let stream = sys::connect_unix(path, BROKER_TIMEOUT)
        .map_err(|e| unavailable(format!("connect {}: {e}", path.display())))?;
    let req = proto::encode_request("").ok_or_else(|| protocol("request".into()))?;
    stream
        .set_write_timeout(Some(BROKER_TIMEOUT))
        .and_then(|()| (&stream).write_all(&req))
        .map_err(|e| unavailable(format!("send HELLO: {e}")))?;
    let mut buf = [0u8; proto::REPLY_LEN];
    let mut got = 0usize;
    let mut fds: Vec<OwnedFd> = Vec::new();
    while got < buf.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(unavailable("reply timed out".into()));
        }
        stream
            .set_read_timeout(Some(left))
            .map_err(|e| unavailable(e.to_string()))?;
        let r = match sys::recv_with_fds(&stream, &mut buf[got..]) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(unavailable(format!("receive reply: {e}"))),
        };
        fds.extend(r.fds);
        if r.ctrunc {
            return Err(protocol("control data truncated (MSG_CTRUNC)".into()));
        }
        if r.len == 0 {
            return Err(protocol(format!("short reply ({got} of {} bytes)", buf.len())));
        }
        got += r.len;
    }
    let reply = Reply::decode(&buf).map_err(protocol)?;
    if reply.status != 0 {
        return Err(protocol(format!("broker status {}", reply.status)));
    }
    if fds.len() != 1 {
        return Err(protocol(format!("reply carried {} fds, expected 1", fds.len())));
    }
    let fd = fds.swap_remove(0);
    if reply.store_pages != m.store.pages
        || reply.store_root != m.store.root
        || reply.manifest_digest != digest
    {
        return Err(Fallback::new(
            "root_mismatch",
            format!(
                "broker serves {} pages root {} manifest {}; client has {} pages root {} manifest {digest}",
                reply.store_pages, reply.store_root, reply.manifest_digest, m.store.pages, m.store.root
            ),
        ));
    }
    let seals =
        sys::get_seals(fd.as_fd()).map_err(|e| Fallback::new("seal_missing", format!("F_GET_SEALS: {e}")))?;
    let need = sys::F_SEAL_SHRINK | sys::F_SEAL_GROW | sys::F_SEAL_WRITE;
    if seals & need != need {
        return Err(Fallback::new(
            "seal_missing",
            format!("seals {seals:#x} lack SHRINK|GROW|WRITE ({need:#x})"),
        ));
    }
    let file = File::from(fd);
    let size = file
        .metadata()
        .map_err(|e| Fallback::new("seal_missing", format!("fstat: {e}")))?
        .len();
    if Some(size) != m.store.pages.checked_mul(PAGE_SIZE) {
        return Err(Fallback::new(
            "seal_missing",
            format!("memfd is {size} bytes, expected {} pages", m.store.pages),
        ));
    }
    Ok(file)
}

/// Opens `store.hashes` and checks its size.
fn open_hashes(store: &Path, pages: u64) -> Result<File, String> {
    let p = store.join(STORE_HASHES_FILE);
    let f = File::open(&p).map_err(|e| format!("open {}: {e}", p.display()))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    if Some(len) != pages.checked_mul(HASH_LEN as u64) {
        return Err(format!("{} is {len} bytes, expected {pages} hashes", p.display()));
    }
    Ok(f)
}

/// `vm.max_map_count - lines of /proc/self/maps - VMA_HEADROOM`.
fn vma_headroom() -> u64 {
    let max = std::fs::read_to_string("/proc/sys/vm/max_map_count")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(65530);
    let used =
        std::fs::read("/proc/self/maps").map_or(0, |b| b.iter().filter(|&&c| c == b'\n').count() as u64);
    max.saturating_sub(used).saturating_sub(VMA_HEADROOM)
}

/// splitmix64 step.
fn next_rand(s: &mut u64) -> u64 {
    *s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Relative page indices of an `npages` extent to hash (SPEC R4.14).
pub fn pages_to_check(npages: u64, mode: Verify, seed: &mut u64) -> Vec<u64> {
    match mode {
        Verify::None => Vec::new(),
        Verify::Full => (0..npages).collect(),
        Verify::Sample => {
            let mut v = vec![0, npages.saturating_sub(1)];
            for _ in 0..SAMPLE_PAGES.min(npages) {
                v.push(next_rand(seed) % npages.max(1));
            }
            v.sort_unstable();
            v.dedup();
            v.retain(|&p| p < npages);
            v
        }
    }
}

/// Hashes the selected pages of a mapped store extent through the mapping.
fn verify_extent(
    res: &Reservation,
    r: &Region,
    store_page: u64,
    hashes: &File,
    pages: &[u64],
) -> Result<u64, String> {
    let mut hb = vec![0u8; HASH_LEN * 512];
    let mut i = 0;
    while i < pages.len() {
        // Read the expected hashes of a contiguous run in one call.
        let mut j = i + 1;
        while j < pages.len() && j - i < 512 && pages[j] == pages[j - 1] + 1 {
            j += 1;
        }
        let n = j - i;
        let first = store_page + pages[i];
        hashes
            .read_exact_at(&mut hb[..n * HASH_LEN], first * HASH_LEN as u64)
            .map_err(|e| format!("read store.hashes: {e}"))?;
        for k in 0..n {
            let va = (r.va_page + pages[i + k]) * PAGE_SIZE;
            let bytes = res
                .bytes(va, PAGE_SIZE)
                .map_err(|e| format!("page {:#x} unreadable: {e}", va / PAGE_SIZE))?;
            if leaf_hash(bytes).0[..] != hb[k * HASH_LEN..(k + 1) * HASH_LEN] {
                return Err(format!(
                    "va page {:#x} (store page {}) does not match store.hashes",
                    va / PAGE_SIZE,
                    first + k as u64
                ));
            }
        }
        i = j;
    }
    Ok(pages.len() as u64)
}

/// What mapping produced.
#[derive(Debug, Default)]
struct Mapped {
    /// Regions mapped shared from the memfd (after verification).
    shared: Vec<Region>,
    private_pages: u64,
    verified_pages: u64,
    verify_us: u64,
    /// Regions mapped writable for loading, with their final protection.
    restore: Vec<(u64, u64, Prot)>,
}

struct MapCtx<'a> {
    plan: &'a LoadPlan,
    file: &'a File,
    shm: Option<&'a File>,
    hashes: Option<&'a File>,
    verify: Verify,
    seed: u64,
}

fn map_private(res: &mut Reservation, cx: &MapCtx<'_>, r: &Region, out: &mut Mapped) -> Result<(), Fatal> {
    let fin = Prot::from_pflags(cx.plan.segments[r.seg].flags);
    let writes = cx.plan.needs_write(r.va_page, r.npages);
    // W^X while loading: writable but not executable until relocated.
    let prot = if writes { Prot::READ | Prot::WRITE } else { fin };
    let res_map = match r.file_page {
        Some(fp) if !matches!(r.source, Source::Anon) => {
            res.map_file(r.va_page, r.npages, cx.file.as_fd(), fp * PAGE_SIZE, prot, false)
        }
        _ => res.map_anon(r.va_page, r.npages, prot),
    };
    if let Err(e) = res_map {
        let code = if e.raw_os_error() == Some(libc::ENOMEM) {
            "enomem"
        } else {
            "map_failed"
        };
        return fatal(
            code,
            format!("private map of pages {:#x}+{}: {e}", r.va_page, r.npages),
        );
    }
    if writes && prot != fin {
        out.restore.push((r.va_page, r.npages, fin));
    }
    out.private_pages += r.npages;
    Ok(())
}

fn map_all(res: &mut Reservation, cx: &MapCtx<'_>, fallbacks: &mut Vec<Fallback>) -> Result<Mapped, Fatal> {
    let mut out = Mapped::default();
    let mut seed = cx.seed;
    let mut noexec = false;
    let mut seg_done = 0usize;
    let zero_tail = |res: &mut Reservation, seg: usize| -> Result<(), Fatal> {
        if let Some((a, b)) = cx.plan.segments[seg].zero {
            // A shared (canonical) page already has zeros after p_filesz.
            if !matches!(res.page_state(a / PAGE_SIZE), Some((Backing::Shared, _))) {
                let zeros = vec![0u8; (b - a) as usize];
                res.write(a, &zeros).map_err(|e| Fatal {
                    status: 3,
                    code: "map_failed",
                    detail: format!("zero .bss tail at {a:#x}: {e}"),
                })?;
            }
        }
        Ok(())
    };
    for r in &cx.plan.regions {
        while seg_done < r.seg {
            zero_tail(res, seg_done)?;
            seg_done += 1;
        }
        let Source::Store(sp) = r.source else {
            map_private(res, cx, r, &mut out)?;
            continue;
        };
        let Some(shm) = cx.shm.filter(|_| !noexec) else {
            map_private(res, cx, r, &mut out)?;
            continue;
        };
        let prot = Prot::from_pflags(cx.plan.segments[r.seg].flags);
        match res.map_file(r.va_page, r.npages, shm.as_fd(), sp * PAGE_SIZE, prot, true) {
            Ok(()) => {}
            Err(e) => {
                let reason = match e.raw_os_error() {
                    Some(libc::EACCES | libc::EPERM) => {
                        noexec = true;
                        "noexec_policy"
                    }
                    Some(libc::ENOMEM) => "enomem",
                    _ => "map_failed",
                };
                fallbacks.push(Fallback::extent(reason, r, format!("mmap of the memfd: {e}")));
                map_private(res, cx, r, &mut out)?;
                continue;
            }
        }
        let t = Instant::now();
        let checked = match cx.hashes {
            Some(h) => {
                let pages = pages_to_check(r.npages, cx.verify, &mut seed);
                verify_extent(res, r, sp, h, &pages)
            }
            None => Ok(0),
        };
        out.verify_us += us(t);
        match checked {
            Ok(n) => {
                out.verified_pages += n;
                out.shared.push(*r);
            }
            Err(d) => {
                // Replace exactly this extent with the original file bytes.
                fallbacks.push(Fallback::extent("hash_mismatch", r, d));
                map_private(res, cx, r, &mut out)?;
            }
        }
    }
    while seg_done < cx.plan.segments.len() {
        zero_tail(res, seg_done)?;
        seg_done += 1;
    }
    Ok(out)
}

/// Picks a byte of `page` that is never executed or read by the runtime,
/// so a hot patch is observable but harmless: a CJT slot's int3 padding on
/// the first core page, else a byte past the segment's memory image.
fn patch_offset(plan: &LoadPlan, elf: &ImagePlan, page: u64, seg: usize) -> Option<u64> {
    let start = page * PAGE_SIZE;
    if let Some((cs, _)) = elf.core {
        if cs == start {
            // Slot 0 = E9 rel32 + 11 x CC (x86-ism, SPEC S4.8): byte 15 is padding.
            return Some(15);
        }
    }
    let s = &plan.segments[seg];
    let mem_end = s.vaddr.checked_add(s.memsz)?;
    let last = start + PAGE_SIZE - 1;
    (last >= mem_end).then_some(PAGE_SIZE - 1)
}

fn hotpatch(
    res: &mut Reservation,
    plan: &LoadPlan,
    elf: &ImagePlan,
    shm: Option<&File>,
    mapped: &mut Mapped,
    page: u64,
) -> Hotpatch {
    let mut h = Hotpatch {
        va_page: page,
        ok: false,
        offset: None,
        old: None,
        new: None,
        detail: String::new(),
    };
    let region = mapped
        .shared
        .iter()
        .position(|r| r.va_page <= page && page < r.end());
    let (Some(ri), Some(shm)) = (region, shm) else {
        h.detail = "page is not mapped shared from the memfd".into();
        return h;
    };
    let r = mapped.shared[ri];
    let Source::Store(sp) = r.source else {
        h.detail = "not a store region".into();
        return h;
    };
    let Some((_, prot)) = res.page_state(page) else {
        h.detail = "page not tracked".into();
        return h;
    };
    let off = (sp + page - r.va_page) * PAGE_SIZE;
    // SPEC S4.7: MAP_PRIVATE copy of the same memfd page, write, restore.
    if let Err(e) = res.map_file(page, 1, shm.as_fd(), off, Prot::READ | Prot::WRITE, false) {
        h.detail = format!("private remap: {e}");
        return h;
    }
    let (o, noop) = match patch_offset(plan, elf, page, r.seg) {
        Some(o) => (o, false),
        None => (0, true),
    };
    let at = page * PAGE_SIZE + o;
    let old = res.bytes(at, 1).map_or(0, |b| b[0]);
    let new = if noop {
        old
    } else if old == 0xcc {
        0xf4
    } else {
        old ^ 0xff
    };
    let wrote = res.write(at, &[new]);
    let restored = res.protect(page, 1, prot);
    // The page is now process-private: account it as such.
    mapped.shared.remove(ri);
    if r.va_page < page {
        mapped.shared.push(Region {
            npages: page - r.va_page,
            ..r
        });
    }
    if page + 1 < r.end() {
        mapped.shared.push(Region {
            va_page: page + 1,
            npages: r.end() - page - 1,
            source: Source::Store(sp + page + 1 - r.va_page),
            ..r
        });
    }
    mapped.private_pages += 1;
    match (wrote, restored) {
        (Ok(()), Ok(())) => {
            h.ok = true;
            h.offset = Some(o);
            h.old = Some(old);
            h.new = Some(new);
            h.detail = if noop {
                "no unused byte on this page: rewrote byte 0 unchanged (copy-on-write still taken)".into()
            } else {
                "patched an unused byte in a private copy-on-write copy".into()
            };
        }
        (w, p) => h.detail = format!("write: {w:?}, restore protection: {p:?}"),
    }
    h
}

/// Loaded image and what it returned.
struct Ran {
    table: ShimTable,
    behaviour: String,
    header_size: u64,
    result: u64,
    feature: Option<u64>,
    entry_us: u64,
    workload_us: u64,
}

fn enter(
    res: &mut Reservation,
    plan: &LoadPlan,
    expect: Option<(u64, u64)>,
    seed: u64,
) -> Result<Ran, Fatal> {
    let base = res.base();
    let span = plan.span;
    let rel = |addr: u64, what: &str| -> Result<u64, Fatal> {
        match addr.checked_sub(base) {
            Some(o) if o < span => Ok(o),
            _ => fatal("shim_mismatch", format!("{what} {addr:#x} is outside the image")),
        }
    };
    let t = Instant::now();
    let tp = res
        .call_ptr_arg(plan.entry, &HOST_API)
        .or_else(|e| fatal("unsupported_image", format!("capsr_entry: {e}")))?;
    if tp == 0 {
        return fatal("shim_mismatch", "capsr_entry returned NULL");
    }
    let to = rel(tp, "shim table")?;
    if to % 8 != 0 {
        return fatal("shim_mismatch", "shim table is misaligned");
    }
    let table = res
        .bytes(to, SHIM_TABLE_SIZE)
        .ok()
        .and_then(ShimTable::decode)
        .ok_or_else(|| Fatal {
            status: 3,
            code: "shim_mismatch",
            detail: "shim table unreadable".into(),
        })?;
    if table.magic != SHIM_MAGIC {
        return fatal("shim_mismatch", format!("magic {:#x}", table.magic));
    }
    if table.core_abi != CORE_ABI {
        return fatal(
            "shim_mismatch",
            format!("core_abi {} (host speaks {CORE_ABI})", table.core_abi),
        );
    }
    if table.nfuncs != table.non_null()
        || table.behaviour == 0
        || table.object_header_size == 0
        || table.run_workload == 0
    {
        return fatal("shim_mismatch", "shim table function pointers are inconsistent");
    }
    if let Some((layout_id, epoch)) = expect {
        if u64::from(table.layout_id) != layout_id || table.epoch != epoch {
            return fatal(
                "shim_mismatch",
                format!(
                    "shim reports layout_id {} epoch {}, manifest says {layout_id} / {epoch}",
                    table.layout_id, table.epoch
                ),
            );
        }
    }
    let call_err = |e: io::Error| Fatal {
        status: 3,
        code: "shim_mismatch",
        detail: format!("shim function: {e}"),
    };
    let bp = res
        .call_ptr(rel(table.behaviour, "behaviour")?)
        .map_err(call_err)?;
    let bo = rel(bp, "behaviour string")?;
    let avail = res.readable_from(bo).min(MAX_BEHAVIOUR);
    let bytes = res.bytes(bo, avail).map_err(call_err)?;
    let Some(nul) = bytes.iter().position(|&c| c == 0) else {
        return fatal("shim_mismatch", "behaviour string is not NUL-terminated");
    };
    let behaviour = String::from_utf8_lossy(&bytes[..nul]).into_owned();
    let header_size = res
        .call_u64(rel(table.object_header_size, "object_header_size")?)
        .map_err(call_err)?;
    let entry_us = us(t);
    let t = Instant::now();
    let result = res
        .call_u64_u64(rel(table.run_workload, "run_workload")?, seed)
        .map_err(call_err)?;
    let feature = if table.feature != 0 {
        Some(
            res.call_u64_u64(rel(table.feature, "feature")?, seed)
                .map_err(call_err)?,
        )
    } else {
        None
    };
    Ok(Ran {
        table,
        behaviour,
        header_size,
        result,
        feature,
        entry_us,
        workload_us: us(t),
    })
}

/// Everything decided before mapping.
struct Prepared {
    file: File,
    elf: ImagePlan,
    plan: LoadPlan,
    /// `(layout_id, epoch)` to check, when the manifest describes this file.
    expect: Option<(u64, u64)>,
    manifest: Option<(Manifest, Hash32)>,
}

fn prepare(args: &RunArgs, fallbacks: &mut Vec<Fallback>) -> Result<Prepared, Fatal> {
    if sys::page_size() != PAGE_SIZE {
        return fatal(
            "unsupported_image",
            format!(
                "kernel page size {} (this prototype maps 4096-byte pages only)",
                sys::page_size()
            ),
        );
    }
    let (manifest, img): (Option<(Manifest, Hash32)>, Option<Image>) =
        match Manifest::load_with_digest(&args.store) {
            Ok((m, d)) => {
                let Some(img) = m.image(&args.image).cloned() else {
                    return fatal(
                        "image_not_found",
                        format!("no image {:?} in the manifest", args.image),
                    );
                };
                (Some((m, d)), Some(img))
            }
            Err(e) => {
                fallbacks.push(Fallback::new("manifest_invalid", e.to_string()));
                (None, None)
            }
        };
    let path = match &img {
        Some(i) => i.path.clone(),
        None => match lenient_path(&args.store, &args.image) {
            Some(p) => p,
            None => return fatal("manifest_invalid", "cannot find the image path in the manifest"),
        },
    };
    let file = File::open(&path).or_else(|e| fatal("unsupported_image", format!("open {path}: {e}")))?;
    let src = FileSource::open(&path).or_else(|e| fatal("unsupported_image", e.to_string()))?;
    let same = match (file.metadata(), std::fs::metadata(&path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino() && a.len() == src_size(&src),
        _ => false,
    };
    if !same {
        return fatal("unsupported_image", format!("{path} changed while it was opened"));
    }
    let elf = plan_image(&src).or_else(|e| fatal("unsupported_image", e.to_string()))?;
    let from_elf = |elf: &ImagePlan| LoadPlan::from_elf(elf).or_else(|d| fatal("unsupported_image", d));
    let mut expect = None;
    let plan = match (&img, args.mode) {
        (_, Mode::Naive) | (None, _) => from_elf(&elf)?,
        (Some(i), _) => {
            let bid = elf.build_id.as_deref().map(to_hex).unwrap_or_default();
            if i.file_size != src_size(&src) || !bid.eq_ignore_ascii_case(&i.build_id) {
                fallbacks.push(Fallback::new(
                    "version_skew",
                    format!(
                        "file has size {} build-id {bid:?}; manifest says {} / {:?}",
                        src_size(&src),
                        i.file_size,
                        i.build_id
                    ),
                ));
                from_elf(&elf)?
            } else {
                expect = Some((i.layout_id, i.epoch));
                match LoadPlan::from_manifest(i, &elf) {
                    Ok(p) => p,
                    Err(d) => {
                        fallbacks.push(Fallback::new("manifest_invalid", d));
                        from_elf(&elf)?
                    }
                }
            }
        }
    };
    Ok(Prepared {
        file,
        elf,
        plan,
        expect,
        manifest,
    })
}

fn src_size(s: &FileSource) -> u64 {
    use capsr_common::elf::ReadAt;
    s.size()
}

fn execute(args: &RunArgs, fallbacks: &mut Vec<Fallback>) -> Result<(Report, Reservation), Fatal> {
    let mut timings = Timings::default();
    let Prepared {
        file,
        elf,
        mut plan,
        expect,
        manifest,
    } = prepare(args, fallbacks)?;
    if let Some(p) = args.hotpatch {
        if p >= plan.span / PAGE_SIZE {
            return Err(Fatal {
                status: 2,
                code: "usage",
                detail: format!("--hotpatch {p}: the image has {} pages", plan.span / PAGE_SIZE),
            });
        }
    }

    // Decide where shared extents come from.
    let mut shm: Option<File> = None;
    let mut hashes: Option<File> = None;
    let want_shared = args.mode == Mode::Shared && !args.no_broker && plan.extent_count() > 0;
    if want_shared {
        let (m, digest) = manifest.as_ref().expect("a manifest plan implies a manifest");
        let needed = plan.vma_estimate();
        let headroom = vma_headroom();
        if needed > args.vma_budget || needed > headroom {
            fallbacks.push(Fallback {
                needed: Some(needed),
                budget: Some(args.vma_budget.min(headroom)),
                ..Fallback::new(
                    "vma_budget",
                    format!(
                        "{needed} VMAs needed, budget {} headroom {headroom}",
                        args.vma_budget
                    ),
                )
            });
        } else {
            match (args.verify, open_hashes(&args.store, m.store.pages)) {
                (Verify::None, _) => {}
                (_, Ok(h)) => hashes = Some(h),
                (_, Err(d)) => fallbacks.push(Fallback::new("manifest_invalid", d)),
            }
            if args.verify == Verify::None || hashes.is_some() {
                let t = Instant::now();
                let sock = args.socket.as_deref().expect("parse_run requires --socket");
                match connect_broker(sock, m, *digest) {
                    Ok(f) => shm = Some(f),
                    Err(fb) => fallbacks.push(fb),
                }
                timings.connect = us(t);
            }
        }
    }
    if shm.is_none() {
        plan.privatize();
    }

    let t = Instant::now();
    let mut res = Reservation::new(plan.span)
        .or_else(|e| fatal("enomem", format!("reserve {:#x} bytes: {e}", plan.span)))?;
    let cx = MapCtx {
        plan: &plan,
        file: &file,
        shm: shm.as_ref(),
        hashes: hashes.as_ref(),
        verify: args.verify,
        seed: sys::random_u64().unwrap_or(0x5eed),
    };
    let mut mapped = map_all(&mut res, &cx, fallbacks)?;
    timings.verify = mapped.verify_us;
    timings.map = us(t).saturating_sub(mapped.verify_us);

    let t = Instant::now();
    let base = res.base();
    for (off, addend) in &plan.relocs {
        let v = base.wrapping_add(*addend);
        res.write(*off, &v.to_le_bytes())
            .or_else(|e| fatal("unsupported_image", format!("relocation at {off:#x}: {e}")))?;
    }
    for (va, n, prot) in std::mem::take(&mut mapped.restore) {
        res.protect(va, n, prot)
            .or_else(|e| fatal("map_failed", format!("mprotect {va:#x}+{n}: {e}")))?;
    }
    timings.reloc = us(t);

    let hot = args
        .hotpatch
        .map(|p| hotpatch(&mut res, &plan, &elf, shm.as_ref(), &mut mapped, p));

    let ran = enter(&mut res, &plan, expect, args.seed)?;
    timings.entry = ran.entry_us;
    timings.workload = ran.workload_us;

    let shared_pages: u64 = mapped.shared.iter().map(|r| r.npages).sum();
    let report = Report {
        pid: std::process::id(),
        image: args.image.clone(),
        version: ran.table.version,
        result: ran.result,
        base: format!("{base:#x}"),
        mapped_extents: mapped.shared.len() as u64,
        shared_pages,
        private_pages: mapped.private_pages,
        fallbacks: std::mem::take(fallbacks),
        timings_us: timings,
        mode: if args.mode == Mode::Shared && args.no_broker {
            "private"
        } else {
            args.mode.name()
        },
        verify: args.verify.name(),
        plan: match plan.origin {
            Origin::Manifest => "manifest",
            Origin::ElfHeaders => "elf",
        },
        behaviour: ran.behaviour,
        header_size: ran.header_size,
        layout_id: ran.table.layout_id,
        epoch: ran.table.epoch,
        feature: ran.feature,
        seed: args.seed,
        span: plan.span,
        build_id: elf.build_id.as_deref().map(to_hex).unwrap_or_default(),
        verified_pages: mapped.verified_pages,
        vma_estimate: plan.vma_estimate(),
        hotpatch: hot,
    };
    Ok((report, res))
}

/// `capsr-host run`: returns the process exit status.
pub fn run(args: &RunArgs) -> i32 {
    let mut fallbacks = Vec::new();
    match execute(args, &mut fallbacks) {
        Ok((report, reservation)) => {
            let line = match serde_json::to_string(&report) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("capsr-host run: {e}");
                    return 3;
                }
            };
            let mut out = io::stdout().lock();
            if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                return 3;
            }
            drop(out);
            if args.hold {
                // Keep the mappings alive for /proc/PID inspection until
                // stdin delivers a line or EOF.
                let mut s = String::new();
                let _ = io::stdin().lock().read_line(&mut s);
            }
            drop(reservation);
            0
        }
        Err(f) => {
            let line = serde_json::json!({
                "pid": std::process::id(),
                "image": args.image,
                "error": f.code,
                "detail": f.detail,
                "fallbacks": fallbacks,
            });
            println!("{line}");
            eprintln!("capsr-host run: {}: {}", f.code, f.detail);
            f.status
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_selection() {
        let mut s = 42;
        assert!(pages_to_check(10, Verify::None, &mut s).is_empty());
        assert_eq!(pages_to_check(3, Verify::Full, &mut s), vec![0, 1, 2]);
        let v = pages_to_check(1000, Verify::Sample, &mut s);
        assert!(v.contains(&0) && v.contains(&999));
        assert!(v.len() <= 10 && v.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(pages_to_check(1, Verify::Sample, &mut s), vec![0]);
    }

    #[test]
    fn fallback_json_shape() {
        let f = Fallback {
            needed: Some(9),
            budget: Some(4),
            ..Fallback::new("vma_budget", "x")
        };
        let v = serde_json::to_value(&f).unwrap();
        assert_eq!(v["reason"], "vma_budget");
        assert_eq!(v["needed"], 9);
        assert!(v.get("va_page").is_none());
    }
}

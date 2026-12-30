//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Generator of valid synthetic ELF64 shared objects with a very large read-only executable segment of deterministic pseudo-random pages, written streaming, with a configurable page overlap between two images and a tiny real `capsr_entry` so the loader can run them.
//!
//! Layout of every generated image (file offset == vaddr):
//!
//! ```text
//! 0x0000            R    ELF header and program headers
//! 0x1000            R W  shim table (3 RELATIVE relocations), .dynamic, bss
//! 0x2000 .. +SIZE   R X  page 0: machine-code stub (capsr_entry, behaviour,
//!                        object_header_size, run_workload); pages 1..: random
//! META_VA           R    dynstr, dynsym, GNU hash, RELA, build-id note
//! ```
//!
//! The writable segment sits directly below the executable one so that the
//! stub reaches the shim table with a short RIP-relative displacement however
//! large the executable segment is (disp32 spans only +-2 GiB).
//!
//! Pages of the executable segment come in two kinds. A *common* page has the
//! same bytes in image A and image B; a *differing* page has different
//! bytes. Differing pages form `islands` runs spread evenly through the
//! segment, so a packed pair has exactly `2 * islands + 1` extents in B.

use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
};

use capsr_common::{
    consts::PAGE_SIZE,
    elf::{
        gnu_hash, DT_GNU_HASH, DT_NULL, DT_RELA, DT_RELAENT, DT_RELASZ, DT_STRSZ, DT_STRTAB, DT_SYMENT,
        DT_SYMTAB, EM_X86_64, ET_DYN, NT_GNU_BUILD_ID, PF_R, PF_W, PF_X, PT_DYNAMIC, PT_LOAD, PT_NOTE,
        R_X86_64_RELATIVE,
    },
};

/// Virtual address (and file offset) of the executable segment.
/// Virtual address of the writable data segment (one page below the executable one).
pub const DATA_VA: u64 = 0x1000;
/// Virtual address (and file offset) of the executable segment.
pub const RX_VA: u64 = 0x2000;
const PT_GNU_STACK: u32 = 0x6474_e551;
/// `"CAPSRSHM"` as a little-endian u64 (SPEC S2.3).
const SHIM_MAGIC: u64 = 0x4d48_5352_5350_4143;
/// `capsr_shim_table.core_abi` the loader expects (CJT revision 1).
const CORE_ABI: u32 = 1;

/// Parameters of a generated pair.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    /// Bytes of the executable segment (rounded up to whole pages).
    pub size: u64,
    /// Requested fraction of identical pages between A and B, 0.0 ..= 1.0.
    pub overlap: f64,
    /// Number of separate runs of differing pages.
    pub islands: u64,
    /// Seed of the page stream.
    pub seed: u64,
}

/// A maximal run of pages of one kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub start: u64,
    pub len: u64,
    pub diff: bool,
}

/// Which pages of the executable segment are common or differing.
#[derive(Debug, Clone)]
pub struct Plan {
    /// Pages of the executable segment.
    pub pages: u64,
    pub runs: Vec<Run>,
    pub diff_pages: u64,
    pub islands: u64,
    pub seed: u64,
}

impl Plan {
    /// Lays out the islands. Page 0 (the code stub) and at least one page on
    /// each side of every island are always common.
    pub fn new(spec: &Spec) -> Result<Plan, String> {
        let pages = spec.size.div_ceil(PAGE_SIZE);
        if pages < 8 {
            return Err(format!(
                "--size must cover at least 8 pages ({} bytes)",
                8 * PAGE_SIZE
            ));
        }
        if !(0.0..=1.0).contains(&spec.overlap) {
            return Err("--overlap must be between 0 and 1".into());
        }
        let body = pages - 1;
        let mut diff = (((1.0 - spec.overlap) * body as f64).round() as u64).min(body.saturating_sub(2));
        let common_body = body - diff;
        let islands = spec.islands.min(diff).min(common_body.saturating_sub(1));
        if islands == 0 {
            diff = 0;
        }
        let mut runs = Vec::new();
        let mut at = 0u64;
        if islands == 0 {
            runs.push(Run {
                start: 0,
                len: pages,
                diff: false,
            });
            at = pages;
        } else {
            let (gq, gr) = (common_body / (islands + 1), common_body % (islands + 1));
            let (dq, dr) = (diff / islands, diff % islands);
            for k in 0..=islands {
                // Gap 0 also carries the stub page.
                let gap = gq + u64::from(k < gr) + u64::from(k == 0);
                runs.push(Run {
                    start: at,
                    len: gap,
                    diff: false,
                });
                at += gap;
                if k < islands {
                    let len = dq + u64::from(k < dr);
                    runs.push(Run {
                        start: at,
                        len,
                        diff: true,
                    });
                    at += len;
                }
            }
        }
        debug_assert_eq!(at, pages);
        Ok(Plan {
            pages,
            runs,
            diff_pages: diff,
            islands,
            seed: spec.seed,
        })
    }

    /// Pages identical in A and B (the stub included).
    pub fn common_pages(&self) -> u64 {
        self.pages - self.diff_pages
    }

    /// Whether page `p` differs between A and B.
    pub fn is_diff(&self, p: u64) -> bool {
        let i = self.runs.partition_point(|r| r.start <= p);
        i > 0 && self.runs[i - 1].diff
    }

    /// Overlap actually produced (common pages / pages).
    pub fn overlap(&self) -> f64 {
        self.common_pages() as f64 / self.pages as f64
    }

    /// Extents the packer must find in the executable segment of image B once
    /// A is packed first.
    pub fn expected_extents_b(&self) -> u64 {
        2 * self.islands + 1
    }
}

/// Per-image identity values; they must also be given to `capsr-pack`.
#[derive(Debug, Clone, Copy)]
pub struct ImageParams {
    /// 0 for image A, 1 for image B.
    pub which: u8,
    pub version: u32,
    pub layout_id: u32,
    pub epoch: u64,
}

impl ImageParams {
    /// Defaults for the two images of a pair.
    pub fn pair() -> [ImageParams; 2] {
        [
            ImageParams {
                which: 0,
                version: 101,
                layout_id: 1,
                epoch: 1001,
            },
            ImageParams {
                which: 1,
                version: 102,
                layout_id: 2,
                epoch: 1002,
            },
        ]
    }
}

/// What the generated `run_workload(seed)` returns.
pub fn expected_result(seed: u64) -> u64 {
    seed.wrapping_mul(i64::from(0x9e37_79b1_u32 as i32) as u64)
        .wrapping_add(12345)
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Fills `buf` (a multiple of 8 bytes) with the page stream of `key`.
fn fill_stream(buf: &mut [u8], key: u64) {
    let mut s = splitmix(key) | 1;
    for w in buf.chunks_exact_mut(8) {
        s ^= s >> 12;
        s ^= s << 25;
        s ^= s >> 27;
        w.copy_from_slice(&s.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes());
    }
}

fn put32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// One program header (file offset equals `va`).
struct Ph {
    ty: u32,
    flags: u32,
    va: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
}

/// A fully laid out image, ready to be streamed to disk or sampled.
pub struct Image {
    plan: Plan,
    params: ImageParams,
    head: Vec<u8>,
    stub: Vec<u8>,
    data_page: Vec<u8>,
    tail: Vec<u8>,
    meta_pages: u64,
    file_len: u64,
}

impl Image {
    /// Computes headers, stub, meta and data for `plan`.
    pub fn new(plan: &Plan, params: ImageParams) -> Image {
        let rx_len = plan.pages * PAGE_SIZE;
        let meta_va = RX_VA + rx_len;
        // ---- meta: dynstr, dynsym, gnu hash, rela, note
        let mut meta: Vec<u8> = Vec::new();
        let align = |m: &mut Vec<u8>, a: usize| {
            while !m.len().is_multiple_of(a) {
                m.push(0);
            }
        };
        let dynstr_off = meta.len();
        meta.extend_from_slice(b"\0capsr_entry\0");
        let dynstr_size = meta.len() - dynstr_off;
        align(&mut meta, 8);
        let dynsym_off = meta.len();
        meta.extend_from_slice(&[0u8; 24]);
        let mut sym = [0u8; 24];
        put32(&mut sym, 0, 1);
        sym[4] = 0x12; // STB_GLOBAL | STT_FUNC
        sym[6..8].copy_from_slice(&1u16.to_le_bytes());
        sym[8..16].copy_from_slice(&RX_VA.to_le_bytes());
        meta.extend_from_slice(&sym);
        let hash_off = meta.len();
        for v in [1u32, 1, 1, 6] {
            meta.extend_from_slice(&v.to_le_bytes()); // nbuckets, symoffset, bloom_size, bloom_shift
        }
        meta.extend_from_slice(&u64::MAX.to_le_bytes()); // bloom: everything may match
        meta.extend_from_slice(&1u32.to_le_bytes()); // bucket 0 -> symbol 1
        meta.extend_from_slice(&((gnu_hash(b"capsr_entry") & !1) | 1).to_le_bytes());
        align(&mut meta, 8);
        let rela_off = meta.len();
        // Three RELA entries for the function pointers of the shim table;
        // their offsets depend on data_va, so they are patched in below.
        meta.extend_from_slice(&[0u8; 72]);
        align(&mut meta, 4);
        let note_off = meta.len();
        let mut build_id = [0u8; 20];
        fill_stream(
            &mut build_id[..16],
            plan.seed ^ u64::from(params.which) ^ (plan.pages << 8),
        );
        build_id[16..].copy_from_slice(&params.epoch.to_le_bytes()[..4]);
        meta.extend_from_slice(&4u32.to_le_bytes());
        meta.extend_from_slice(&20u32.to_le_bytes());
        meta.extend_from_slice(&NT_GNU_BUILD_ID.to_le_bytes());
        meta.extend_from_slice(b"GNU\0");
        meta.extend_from_slice(&build_id);
        let note_len = meta.len() - note_off;
        let meta_pages = (meta.len() as u64).div_ceil(PAGE_SIZE);
        let data_va = DATA_VA;

        // ---- stub code (page 0 of the executable segment)
        let mut stub = vec![0xccu8; PAGE_SIZE as usize];
        let lea = |code: &mut [u8], at: usize, from_va: u64, target_va: u64| {
            let disp = (target_va as i64 - (from_va as i64 + 7)) as i32;
            code[at..at + 3].copy_from_slice(&[0x48, 0x8d, 0x05]);
            code[at + 3..at + 7].copy_from_slice(&disp.to_le_bytes());
            code[at + 7] = 0xc3; // ret
        };
        let (entry_va, behaviour_va, hdr_va, work_va, str_va) =
            (RX_VA, RX_VA + 0x10, RX_VA + 0x20, RX_VA + 0x30, RX_VA + 0x100);
        lea(&mut stub, 0, entry_va, data_va); // capsr_entry: lea rax,[table]; ret
        lea(&mut stub, 0x10, behaviour_va, str_va); // behaviour: lea rax,[str]; ret
        stub[0x20..0x26].copy_from_slice(&[0xb8, 16, 0, 0, 0, 0xc3]); // mov eax,16; ret
        let work: [u8; 14] = [
            0x48, 0x69, 0xc7, 0xb1, 0x79, 0x37, 0x9e, // imul rax, rdi, 0x9e3779b1
            0x48, 0x05, 0x39, 0x30, 0x00, 0x00, // add rax, 12345
            0xc3, // ret
        ];
        stub[0x30..0x30 + work.len()].copy_from_slice(&work);
        let text = b"capsr-bigbin synthetic image\0";
        stub[0x100..0x100 + text.len()].copy_from_slice(text);

        // ---- patch the three RELATIVE relocations into meta
        for (i, (slot, target)) in [(32u64, behaviour_va), (40, hdr_va), (48, work_va)]
            .iter()
            .enumerate()
        {
            let o = rela_off + i * 24;
            put64(&mut meta, o, data_va + slot);
            put64(&mut meta, o + 8, u64::from(R_X86_64_RELATIVE));
            put64(&mut meta, o + 16, *target);
        }

        // ---- data segment: shim table (64 bytes) then .dynamic
        let mut data = vec![0u8; 64];
        put64(&mut data, 0, SHIM_MAGIC);
        put32(&mut data, 8, params.version);
        put32(&mut data, 12, params.layout_id);
        put64(&mut data, 16, params.epoch);
        put32(&mut data, 24, CORE_ABI);
        put32(&mut data, 28, 3);
        let dyn_off = data.len();
        let dyns: [(u64, u64); 9] = [
            (DT_GNU_HASH, meta_va + hash_off as u64),
            (DT_STRTAB, meta_va + dynstr_off as u64),
            (DT_SYMTAB, meta_va + dynsym_off as u64),
            (DT_STRSZ, dynstr_size as u64),
            (DT_SYMENT, 24),
            (DT_RELA, meta_va + rela_off as u64),
            (DT_RELASZ, 72),
            (DT_RELAENT, 24),
            (DT_NULL, 0),
        ];
        for (t, v) in dyns {
            data.extend_from_slice(&t.to_le_bytes());
            data.extend_from_slice(&v.to_le_bytes());
        }
        let dyn_len = data.len() - dyn_off;

        // ---- program headers
        let phs = [
            Ph {
                ty: PT_LOAD,
                flags: PF_R,
                va: 0,
                filesz: PAGE_SIZE,
                memsz: PAGE_SIZE,
                align: PAGE_SIZE,
            },
            Ph {
                ty: PT_LOAD,
                flags: PF_R | PF_W,
                va: data_va,
                filesz: data.len() as u64,
                memsz: PAGE_SIZE,
                align: PAGE_SIZE,
            },
            Ph {
                ty: PT_LOAD,
                flags: PF_R | PF_X,
                va: RX_VA,
                filesz: rx_len,
                memsz: rx_len,
                align: PAGE_SIZE,
            },
            Ph {
                ty: PT_LOAD,
                flags: PF_R,
                va: meta_va,
                filesz: meta.len() as u64,
                memsz: meta.len() as u64,
                align: PAGE_SIZE,
            },
            Ph {
                ty: PT_DYNAMIC,
                flags: PF_R | PF_W,
                va: data_va + dyn_off as u64,
                filesz: dyn_len as u64,
                memsz: dyn_len as u64,
                align: 8,
            },
            Ph {
                ty: PT_NOTE,
                flags: PF_R,
                va: meta_va + note_off as u64,
                filesz: note_len as u64,
                memsz: note_len as u64,
                align: 4,
            },
            Ph {
                ty: PT_GNU_STACK,
                flags: PF_R | PF_W,
                va: 0,
                filesz: 0,
                memsz: 0,
                align: 16,
            },
        ];
        let mut head = vec![0u8; PAGE_SIZE as usize];
        head[0..4].copy_from_slice(b"\x7fELF");
        head[4] = 2; // ELFCLASS64
        head[5] = 1; // little endian
        head[6] = 1; // EV_CURRENT
        head[16..18].copy_from_slice(&ET_DYN.to_le_bytes());
        head[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        put32(&mut head, 20, 1);
        put64(&mut head, 32, 64); // e_phoff
        head[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        head[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        head[56..58].copy_from_slice(&(phs.len() as u16).to_le_bytes());
        head[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
        for (i, p) in phs.iter().enumerate() {
            let b = 64 + i * 56;
            put32(&mut head, b, p.ty);
            put32(&mut head, b + 4, p.flags);
            put64(&mut head, b + 8, p.va); // p_offset == p_vaddr
            put64(&mut head, b + 16, p.va);
            put64(&mut head, b + 24, p.va);
            put64(&mut head, b + 32, p.filesz);
            put64(&mut head, b + 40, p.memsz);
            put64(&mut head, b + 48, p.align);
        }

        // ---- the data page precedes the executable segment; meta ends the file
        let mut data_page = data;
        data_page.resize(PAGE_SIZE as usize, 0);
        let tail = meta;
        let file_len = meta_va + tail.len() as u64;
        Image {
            plan: plan.clone(),
            params,
            head,
            stub,
            data_page,
            tail,
            meta_pages,
            file_len,
        }
    }

    /// Size of the file in bytes.
    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    /// Pages of the read-only metadata segment (dynsym, hash, RELA, note).
    pub fn meta_pages(&self) -> u64 {
        self.meta_pages
    }

    /// Bytes of page `p` (0-based) of the executable segment.
    pub fn rx_page(&self, p: u64, out: &mut [u8]) {
        if p == 0 {
            out.copy_from_slice(&self.stub);
            return;
        }
        let key = if self.plan.is_diff(p) {
            self.plan.seed
                ^ (0xd1ff_u64 << 48)
                ^ (u64::from(self.params.which) + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        } else {
            self.plan.seed
        };
        fill_stream(out, key ^ p.wrapping_mul(0x2545_f491_4f6c_dd1d));
    }

    /// Streams the image to `path`; memory use is one 1 MiB block.
    pub fn write_to(&self, path: &Path) -> io::Result<u64> {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(path)?);
        w.write_all(&self.head)?;
        w.write_all(&self.data_page)?;
        let mut block = vec![0u8; 1 << 20];
        let per = block.len() as u64 / PAGE_SIZE;
        let mut p = 0u64;
        while p < self.plan.pages {
            let n = per.min(self.plan.pages - p);
            for i in 0..n {
                let o = (i * PAGE_SIZE) as usize;
                self.rx_page(p + i, &mut block[o..o + PAGE_SIZE as usize]);
            }
            w.write_all(&block[..(n * PAGE_SIZE) as usize])?;
            p += n;
        }
        w.write_all(&self.tail)?;
        w.flush()?;
        Ok(self.file_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use capsr_common::canon::plan_image;

    fn spec(size: u64, overlap: f64, islands: u64) -> Spec {
        Spec {
            size,
            overlap,
            islands,
            seed: 42,
        }
    }

    #[test]
    fn plan_covers_every_page_and_counts_match() {
        for (pages, ov, isl) in [
            (64u64, 0.9, 3u64),
            (64, 0.5, 20),
            (1000, 0.9, 8),
            (16, 1.0, 5),
            (16, 0.0, 3),
            (9, 0.5, 100),
        ] {
            let p = Plan::new(&spec(pages * PAGE_SIZE, ov, isl)).unwrap();
            let mut at = 0;
            let mut diff = 0;
            for r in &p.runs {
                assert_eq!(r.start, at);
                assert!(r.len > 0);
                at += r.len;
                if r.diff {
                    diff += r.len;
                }
            }
            assert_eq!(at, pages);
            assert_eq!(diff, p.diff_pages);
            assert!(!p.is_diff(0) && !p.is_diff(pages - 1), "ends are common");
            let counted = (0..pages).filter(|&q| p.is_diff(q)).count() as u64;
            assert_eq!(counted, p.diff_pages);
            assert_eq!(p.runs.iter().filter(|r| r.diff).count() as u64, p.islands);
        }
    }

    #[test]
    fn pair_parses_and_overlaps_as_planned() {
        let plan = Plan::new(&spec(64 * PAGE_SIZE, 0.75, 3)).unwrap();
        let [pa, pb] = ImageParams::pair();
        let (a, b) = (Image::new(&plan, pa), Image::new(&plan, pb));
        let dir = std::env::temp_dir().join(format!("capsr-genbig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (fa, fb) = (dir.join("a.so"), dir.join("b.so"));
        assert_eq!(a.write_to(&fa).unwrap(), a.file_len());
        b.write_to(&fb).unwrap();
        let (da, db) = (std::fs::read(&fa).unwrap(), std::fs::read(&fb).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(da.len() as u64, a.file_len());
        let ip = plan_image(&da[..]).unwrap();
        assert_eq!(ip.entry.as_ref().unwrap().value, RX_VA);
        assert_eq!(ip.relocs.len(), 3);
        assert!(ip.build_id.is_some());
        assert_ne!(ip.build_id, plan_image(&db[..]).unwrap().build_id);
        let mut same = 0;
        for p in 0..plan.pages {
            let o = (RX_VA + p * PAGE_SIZE) as usize;
            let eq = da[o..o + 4096] == db[o..o + 4096];
            assert_eq!(eq, !plan.is_diff(p), "page {p}");
            same += u64::from(eq);
        }
        assert_eq!(same, plan.common_pages());
        // All pages of one image are distinct.
        let mut seen = std::collections::HashSet::new();
        for p in 0..plan.pages {
            let o = (RX_VA + p * PAGE_SIZE) as usize;
            assert!(seen.insert(da[o..o + 4096].to_vec()), "duplicate page {p}");
        }
    }

    #[test]
    fn workload_formula_matches_the_encoded_stub() {
        // imul rax, rdi, 0x9e3779b1 (sign-extended) ; add rax, 12345
        assert_eq!(expected_result(0), 12345);
        assert_eq!(expected_result(1), 12345u64.wrapping_sub(0x61c8_864f));
    }
}

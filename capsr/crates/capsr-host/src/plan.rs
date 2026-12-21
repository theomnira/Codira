//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Load plan: turns a (hostile) manifest image, cross-checked against the ELF file's own headers, or the ELF headers alone, into an ordered list of page regions to map, relocations to apply and `.bss` tails to zero.
//!
//! Pure computation, no system calls, so every check is unit-tested.
//!
//! A manifest image is accepted only if, beyond `Manifest::validate`
//! (bounds, overflow, tiling, store range, no relocation in a shared page),
//! its segments, span, entry and relocations are *identical* to what the
//! ELF file itself says. The manifest then contributes exactly one thing:
//! which store page backs which shared va page, and that is checked by hash
//! at load time (SPEC S4.11). Anything else is `manifest_invalid` and the
//! image is loaded privately from its own headers.

use capsr_common::{
    canon::ImagePlan,
    consts::{ENTRY_SYMBOL, PAGE_SIZE},
    manifest::{Image, SegmentKind},
    num::{add, page_ceil, page_of, pages_spanned, sub},
};

/// One `PT_LOAD` as the loader needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegInfo {
    pub vaddr: u64,
    pub memsz: u64,
    pub filesz: u64,
    pub file_offset: u64,
    /// ELF `p_flags`.
    pub flags: u32,
    /// Byte range `[start, end)` to zero after mapping (the in-page tail
    /// after `p_filesz` of a segment with `p_memsz > p_filesz`).
    pub zero: Option<(u64, u64)>,
}

/// Where a region's bytes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Store page number (memfd offset / 4096).
    Store(u64),
    /// File page number (file offset / 4096) of the original image.
    File(u64),
    /// Zero pages.
    Anon,
}

/// A run of image pages with one source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub va_page: u64,
    pub npages: u64,
    pub source: Source,
    /// File page holding the same bytes (the private fallback of a store
    /// region); `None` only for anonymous regions.
    pub file_page: Option<u64>,
    /// Index into [`LoadPlan::segments`].
    pub seg: usize,
}

impl Region {
    /// One past the last page.
    pub fn end(&self) -> u64 {
        self.va_page + self.npages
    }
}

/// Where the plan came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Manifest extents, cross-checked against the ELF.
    Manifest,
    /// The ELF file's own program headers.
    ElfHeaders,
}

/// Everything the loader maps and patches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadPlan {
    pub origin: Origin,
    /// Bytes to reserve.
    pub span: u64,
    /// Image-relative vaddr of `capsr_entry`.
    pub entry: u64,
    pub segments: Vec<SegInfo>,
    /// Regions in segment order, va-sorted within each segment.
    pub regions: Vec<Region>,
    /// `[r_offset, addend]`; the loader writes `B + addend` (wrapping).
    pub relocs: Vec<(u64, u64)>,
    /// Sorted pages written during loading (relocation targets, zero tails).
    pub write_pages: Vec<u64>,
}

type R<T> = Result<T, String>;

fn e(err: capsr_common::Error) -> String {
    err.to_string()
}

/// Zero tail of a segment: from the end of its file bytes to the end of
/// that page, clipped at the next segment if it starts on the same page.
fn zero_tail(s: &SegInfo, next_vaddr: Option<u64>) -> R<Option<(u64, u64)>> {
    if s.memsz <= s.filesz || s.filesz == 0 {
        return Ok(None);
    }
    let start = add(s.vaddr, s.filesz, "file end").map_err(e)?;
    if start % PAGE_SIZE == 0 {
        return Ok(None);
    }
    let mut end = page_ceil(start, "zero tail").map_err(e)?;
    if let Some(n) = next_vaddr {
        end = end.min(n.max(start));
    }
    Ok((end > start).then_some((start, end)))
}

impl LoadPlan {
    /// Plan from the ELF headers alone (private, naive, fallback).
    pub fn from_elf(elf: &ImagePlan) -> R<LoadPlan> {
        let entry = elf
            .entry
            .ok_or_else(|| format!("image has no dynamic symbol {ENTRY_SYMBOL}"))?
            .value;
        let relocs = elf_relocs(elf)?;
        let mut segments = Vec::with_capacity(elf.segments.len());
        let mut regions = Vec::new();
        for (i, sp) in elf.segments.iter().enumerate() {
            let p = sp.phdr;
            let mut s = SegInfo {
                vaddr: p.vaddr,
                memsz: p.memsz,
                filesz: p.filesz,
                file_offset: p.offset,
                flags: p.flags,
                zero: None,
            };
            s.zero = zero_tail(&s, elf.segments.get(i + 1).map(|n| n.phdr.vaddr))?;
            if sp.file_pages > 0 {
                let fp = page_of(p.offset);
                regions.push(Region {
                    va_page: sp.first_page,
                    npages: sp.file_pages,
                    source: Source::File(fp),
                    file_page: Some(fp),
                    seg: i,
                });
            }
            push_anon(&mut regions, sp.first_page, sp.file_pages, sp.mem_pages, i)?;
            segments.push(s);
        }
        Self::finish(Origin::ElfHeaders, elf.span, entry, segments, regions, relocs)
    }

    /// Plan from a manifest image after checking it against the ELF file.
    pub fn from_manifest(img: &Image, elf: &ImagePlan) -> R<LoadPlan> {
        if img.span != elf.span {
            return Err(format!(
                "span {:#x} differs from the ELF ({:#x})",
                img.span, elf.span
            ));
        }
        let entry = elf
            .entry
            .ok_or_else(|| format!("image has no dynamic symbol {ENTRY_SYMBOL}"))?
            .value;
        if img.entry.symbol != ENTRY_SYMBOL || img.entry.vaddr != entry {
            return Err(format!(
                "entry {}@{:#x} differs from the ELF ({ENTRY_SYMBOL}@{entry:#x})",
                img.entry.symbol, img.entry.vaddr
            ));
        }
        let relocs = elf_relocs(elf)?;
        if img.relocs != relocs {
            return Err(format!(
                "relocations differ from the ELF ({} in manifest, {} in file)",
                img.relocs.len(),
                relocs.len()
            ));
        }
        if img.segments.len() != elf.segments.len() {
            return Err(format!(
                "{} segments, the ELF has {} PT_LOADs",
                img.segments.len(),
                elf.segments.len()
            ));
        }
        let mut segments = Vec::with_capacity(img.segments.len());
        let mut regions = Vec::new();
        for (i, (ms, es)) in img.segments.iter().zip(&elf.segments).enumerate() {
            let p = es.phdr;
            if (ms.vaddr, ms.memsz, ms.filesz, ms.file_offset, ms.flags)
                != (p.vaddr, p.memsz, p.filesz, p.offset, p.flags)
            {
                return Err(format!("segment {i} differs from PT_LOAD #{}", p.index));
            }
            if (ms.kind == SegmentKind::Shared) == p.writable() {
                return Err(format!("segment {i}: kind does not match PF_W"));
            }
            let mut s = SegInfo {
                vaddr: ms.vaddr,
                memsz: ms.memsz,
                filesz: ms.filesz,
                file_offset: ms.file_offset,
                flags: ms.flags,
                zero: None,
            };
            s.zero = zero_tail(&s, img.segments.get(i + 1).map(|n| n.vaddr))?;
            let first = page_of(ms.vaddr);
            let file_pages = pages_spanned(ms.vaddr, ms.filesz, "file pages").map_err(e)?;
            let mem_pages = pages_spanned(ms.vaddr, ms.memsz, "mem pages").map_err(e)?;
            let file_base = page_of(ms.file_offset);
            let file_of = |va: u64| -> R<u64> {
                add(file_base, sub(va, first, "va page").map_err(e)?, "file page").map_err(e)
            };
            let mut runs = Vec::with_capacity(ms.extents.len() + ms.private_runs.len());
            for x in &ms.extents {
                runs.push(Region {
                    va_page: x.va_page,
                    npages: x.npages,
                    source: Source::Store(x.store_page),
                    file_page: Some(file_of(x.va_page)?),
                    seg: i,
                });
            }
            for r in &ms.private_runs {
                let fp = file_of(r.va_page)?;
                runs.push(Region {
                    va_page: r.va_page,
                    npages: r.npages,
                    source: Source::File(fp),
                    file_page: Some(fp),
                    seg: i,
                });
            }
            runs.sort_by_key(|r| r.va_page);
            // Re-check the tiling here so this function is safe on its own.
            let mut cursor = first;
            for r in &runs {
                if r.npages == 0 || r.va_page != cursor {
                    return Err(format!("segment {i}: runs do not tile its file pages"));
                }
                cursor = add(cursor, r.npages, "run end").map_err(e)?;
            }
            if cursor != add(first, file_pages, "file end").map_err(e)? {
                return Err(format!("segment {i}: runs do not cover its file pages"));
            }
            regions.extend(runs);
            push_anon(&mut regions, first, file_pages, mem_pages, i)?;
            segments.push(s);
        }
        Self::finish(Origin::Manifest, img.span, entry, segments, regions, relocs)
    }

    fn finish(
        origin: Origin,
        span: u64,
        entry: u64,
        segments: Vec<SegInfo>,
        regions: Vec<Region>,
        relocs: Vec<(u64, u64)>,
    ) -> R<LoadPlan> {
        if span == 0 || !span.is_multiple_of(PAGE_SIZE) {
            return Err(format!("span {span:#x}"));
        }
        let span_pages = span / PAGE_SIZE;
        if regions.iter().any(|r| r.end() > span_pages) {
            return Err("a region ends past the span".into());
        }
        let mut write_pages = Vec::new();
        for (off, _) in &relocs {
            let end = add(*off, 8, "reloc end").map_err(e)?;
            if end > span {
                return Err(format!("relocation at {off:#x} outside the span"));
            }
            write_pages.push(page_of(*off));
            write_pages.push(page_of(end - 1));
        }
        for s in &segments {
            if let Some((a, _)) = s.zero {
                write_pages.push(page_of(a));
            }
        }
        write_pages.sort_unstable();
        write_pages.dedup();
        let mut p = LoadPlan {
            origin,
            span,
            entry,
            segments,
            regions,
            relocs,
            write_pages,
        };
        p.coalesce();
        Ok(p)
    }

    /// Turns every store region into a private file region (whole-image
    /// private fallback, `--mode private`).
    pub fn privatize(&mut self) {
        for r in &mut self.regions {
            if let (Source::Store(_), Some(fp)) = (r.source, r.file_page) {
                r.source = Source::File(fp);
            }
        }
        self.coalesce();
    }

    /// Merges adjacent regions of one segment with contiguous sources.
    fn coalesce(&mut self) {
        let mut out: Vec<Region> = Vec::with_capacity(self.regions.len());
        for r in self.regions.drain(..) {
            if let Some(last) = out.last_mut() {
                let contiguous = last.seg == r.seg
                    && last.end() == r.va_page
                    && match (last.source, r.source) {
                        (Source::File(a), Source::File(b)) => a.checked_add(last.npages) == Some(b),
                        (Source::Anon, Source::Anon) => true,
                        _ => false,
                    };
                if contiguous {
                    last.npages += r.npages;
                    continue;
                }
            }
            out.push(r);
        }
        self.regions = out;
    }

    /// Store regions (shared extents).
    pub fn extent_count(&self) -> u64 {
        self.regions
            .iter()
            .filter(|r| matches!(r.source, Source::Store(_)))
            .count() as u64
    }

    /// VMAs the image will need (SPEC R4.13): every shared extent splits the
    /// reservation around it, so it counts twice.
    pub fn vma_estimate(&self) -> u64 {
        let ext = self.extent_count();
        2 * ext + (self.regions.len() as u64 - ext) + 1
    }

    /// True when any page of `[va, va + n)` is written during loading.
    pub fn needs_write(&self, va: u64, n: u64) -> bool {
        let i = self.write_pages.partition_point(|&p| p < va);
        self.write_pages.get(i).is_some_and(|&p| p < va + n)
    }
}

fn push_anon(regions: &mut Vec<Region>, first: u64, file_pages: u64, mem_pages: u64, seg: usize) -> R<()> {
    if mem_pages > file_pages {
        regions.push(Region {
            va_page: add(first, file_pages, "bss page").map_err(e)?,
            npages: mem_pages - file_pages,
            source: Source::Anon,
            file_page: None,
            seg,
        });
    }
    Ok(())
}

/// `[offset, addend]` of every relocation of the ELF (all RELATIVE after
/// `plan_image`); the addend is required.
fn elf_relocs(elf: &ImagePlan) -> R<Vec<(u64, u64)>> {
    elf.relocs
        .iter()
        .map(|r| {
            r.addend
                .map(|a| (r.offset, a as u64))
                .ok_or_else(|| format!("relocation at {:#x} has no addend", r.offset))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use capsr_common::{
        canon::plan_image,
        elfbuild::{ElfBuilder, SegSpec},
        hash::{leaf_hash, to_hex},
        manifest::{push_extent, push_run, Entry, Extent, Segment},
        Hash32,
    };

    /// RO text (3 pages, the middle one relocated), RW data with .bss.
    fn fixture() -> Vec<u8> {
        let mut b = ElfBuilder::new();
        b.segment(SegSpec::new(0x1000, 5, vec![0x90; 3 * 4096]))
            .segment(SegSpec::new(0x4000, 4, vec![1; 100]))
            .segment(SegSpec::new(0x6000, 6, vec![2; 0x40]).memsz(0x3000))
            .reloc_relative(0x6008, 0x1000)
            .reloc_relative(0x2010, 0x1010)
            .symbol(ENTRY_SYMBOL, 0x1000)
            .build_id(&[0xab; 20]);
        b.build()
    }

    /// Manifest image the way capsr-pack builds it (store = page index).
    fn image_of(bytes: &[u8]) -> Image {
        let plan = plan_image(bytes).unwrap();
        let mut segments = Vec::new();
        let mut store: Vec<Hash32> = Vec::new();
        for sp in &plan.segments {
            let mut extents: Vec<Extent> = Vec::new();
            let mut private_runs = Vec::new();
            for rel in 0..sp.file_pages {
                let va = sp.first_page + rel;
                if sp.private_reason(va).is_some() {
                    push_run(&mut private_runs, va);
                } else {
                    let mut page = vec![0u8; 4096];
                    sp.read_canonical(bytes, rel, &mut page).unwrap();
                    let h = leaf_hash(&page);
                    let n = store.iter().position(|x| *x == h).unwrap_or_else(|| {
                        store.push(h);
                        store.len() - 1
                    });
                    push_extent(&mut extents, va, n as u64);
                }
            }
            segments.push(Segment {
                vaddr: sp.phdr.vaddr,
                memsz: sp.phdr.memsz,
                filesz: sp.phdr.filesz,
                file_offset: sp.phdr.offset,
                flags: sp.phdr.flags,
                kind: if sp.writable() {
                    SegmentKind::Private
                } else {
                    SegmentKind::Shared
                },
                extents,
                private_runs,
            });
        }
        Image {
            name: "t".into(),
            path: "/x".into(),
            file_size: bytes.len() as u64,
            build_id: to_hex(&plan.build_id.clone().unwrap()),
            layout_id: 1,
            epoch: 1,
            pinned: true,
            entry: Entry {
                symbol: ENTRY_SYMBOL.into(),
                vaddr: plan.entry.unwrap().value,
            },
            span: plan.span,
            core: None,
            merkle_root: Hash32::default(),
            segments,
            relocs: plan
                .relocs
                .iter()
                .map(|r| (r.offset, r.addend.unwrap() as u64))
                .collect(),
        }
    }

    #[test]
    fn manifest_plan_matches_elf_and_privatizes() {
        let bytes = fixture();
        let elf = plan_image(&bytes).unwrap();
        let img = image_of(&bytes);
        let p = LoadPlan::from_manifest(&img, &elf).unwrap();
        assert_eq!(p.origin, Origin::Manifest);
        // Page 2 (reloc at 0x2010) is a private file run between two extents.
        let text: Vec<_> = p.regions.iter().filter(|r| r.seg == 0).collect();
        assert_eq!(text.len(), 3);
        assert!(matches!(text[0].source, Source::Store(_)));
        assert_eq!(text[1].source, Source::File(2));
        assert!(matches!(text[2].source, Source::Store(_)));
        // .bss: one file page, two anonymous pages, tail zeroed.
        let data: Vec<_> = p.regions.iter().filter(|r| r.seg == 2).collect();
        assert_eq!(data[0].source, Source::File(6));
        assert_eq!(
            (data[1].source, data[1].va_page, data[1].npages),
            (Source::Anon, 7, 2)
        );
        assert_eq!(p.segments[2].zero, Some((0x6040, 0x7000)));
        assert!(p.needs_write(6, 1) && p.needs_write(2, 1) && !p.needs_write(1, 1));
        let vma = p.vma_estimate();
        let ext = p.extent_count();
        assert!(ext >= 3);

        let mut q = p.clone();
        q.privatize();
        assert_eq!(q.extent_count(), 0);
        let text: Vec<_> = q.regions.iter().filter(|r| r.seg == 0).collect();
        assert_eq!(text.len(), 1, "contiguous file pages coalesce: {text:?}");
        assert!(q.vma_estimate() < vma);

        let e = LoadPlan::from_elf(&elf).unwrap();
        assert_eq!(e.origin, Origin::ElfHeaders);
        assert_eq!(e.extent_count(), 0);
        assert_eq!(e.relocs, p.relocs);
        assert_eq!(e.segments, p.segments);
        assert_eq!(e.regions, q.regions);
    }

    #[test]
    fn hostile_manifest_values_are_rejected() {
        type Mutation = Box<dyn Fn(&mut Image)>;
        let bytes = fixture();
        let elf = plan_image(&bytes).unwrap();
        let cases: Vec<(&str, Mutation)> = vec![
            ("span", Box::new(|i| i.span += 4096)),
            ("entry", Box::new(|i| i.entry.vaddr += 1)),
            ("entry symbol", Box::new(|i| i.entry.symbol = "main".into())),
            ("reloc addend", Box::new(|i| i.relocs[0].1 ^= 1)),
            ("extra reloc", Box::new(|i| i.relocs.push((0x6010, 0)))),
            ("segment vaddr", Box::new(|i| i.segments[0].vaddr += 4096)),
            ("segment flags", Box::new(|i| i.segments[0].flags = 7)),
            ("file offset", Box::new(|i| i.segments[2].file_offset += 4096)),
            (
                "missing segment",
                Box::new(|i| {
                    i.segments.pop();
                }),
            ),
            ("kind", Box::new(|i| i.segments[2].kind = SegmentKind::Shared)),
            ("gap", Box::new(|i| i.segments[0].private_runs.clear())),
            ("overlap", Box::new(|i| i.segments[0].extents[0].npages = 2)),
            ("zero run", Box::new(|i| i.segments[0].extents[0].npages = 0)),
            (
                "overflow",
                Box::new(|i| i.segments[0].extents[0].va_page = u64::MAX),
            ),
        ];
        for (why, f) in cases {
            let mut img = image_of(&bytes);
            f(&mut img);
            assert!(
                LoadPlan::from_manifest(&img, &elf).is_err(),
                "accepted hostile {why}"
            );
        }
    }

    #[test]
    fn zero_tail_rules() {
        let s = |vaddr, filesz, memsz| SegInfo {
            vaddr,
            memsz,
            filesz,
            file_offset: vaddr,
            flags: 6,
            zero: None,
        };
        assert_eq!(zero_tail(&s(0x1000, 0x10, 0x10), None).unwrap(), None);
        assert_eq!(zero_tail(&s(0x1000, 0, 0x2000), None).unwrap(), None);
        assert_eq!(zero_tail(&s(0x1000, 0x1000, 0x2000), None).unwrap(), None);
        assert_eq!(
            zero_tail(&s(0x1000, 0x10, 0x20), None).unwrap(),
            Some((0x1010, 0x2000))
        );
        assert_eq!(
            zero_tail(&s(0x1000, 0x10, 0x20), Some(0x1800)).unwrap(),
            Some((0x1010, 0x1800))
        );
    }
}

//! Copyright (c) 2026 Omnira CJSC. All rights reserved.
//!
//! Author: Tunjay Akbarli 
//! Date: December 21, 2026 
//! Functionality: Page canonicalization and sharing eligibility: decides, 
//! * per `PT_LOAD` page, whether it may enter the shared store or must stay private.
//!
//! Rules (normative, see SPEC.md "Canonicalization"):
//! * Pages are indexed by image virtual address (`va_page = vaddr / 4096`).
//! * The canonical bytes of a segment page are the `PT_LOAD` file bytes placed
//!   at their virtual offset, with everything before `p_vaddr` and after
//!   `p_vaddr + p_filesz` in that page zeroed.
//! * A page is PRIVATE when its segment has `PF_W`, when any dynamic
//!   relocation target overlaps it, or when another `PT_LOAD` shares the page.
//! * A relocation overlapping the immutable core section is an error: the
//!   packer refuses the image instead of silently making core pages private.
//! * Relocation policy (SPEC R3.6): only the machine's RELATIVE type is
//!   accepted; any other type, `DT_REL` tables on `x86_64` and `DT_TEXTREL`
//!   make the image unsupported. RELR entries are accepted and expanded to
//!   RELATIVE relocations whose addend is the value stored in place.

use crate::{
    consts::{CORE_SECTION, ENTRY_SYMBOL, PAGE_SIZE},
    elf::{
        is_relative, reloc_end, Elf, ProgramHeader, ReadAt, Reloc, RelocTable, Symbol, DF_TEXTREL, DT_FLAGS,
        DT_PLTREL, DT_REL, DT_TEXTREL, EM_X86_64,
    },
    error::{Error, Result},
    num::{add, mul, page_of, page_off, pages_spanned, sub, to_usize},
};

/// Why a page is private.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateReason {
    Writable,
    Relocation,
    SegmentOverlap,
}

/// Sharing plan of one `PT_LOAD`.
#[derive(Debug, Clone)]
pub struct SegmentPlan {
    pub phdr: ProgramHeader,
    /// `page_of(p_vaddr)`.
    pub first_page: u64,
    /// Pages holding file bytes (`0` when `p_filesz == 0`).
    pub file_pages: u64,
    /// Pages of the memory image (`>= file_pages`).
    pub mem_pages: u64,
    /// Sorted va pages (within the file pages) that must stay private in a
    /// non-writable segment. A writable segment is private as a whole.
    pub private_pages: Vec<(u64, PrivateReason)>,
}

impl SegmentPlan {
    /// The whole segment is private (`PF_W`).
    pub fn writable(&self) -> bool {
        self.phdr.writable()
    }

    /// Why `va_page` is private, or `None` if it is share-eligible.
    pub fn private_reason(&self, va_page: u64) -> Option<PrivateReason> {
        if self.writable() {
            return Some(PrivateReason::Writable);
        }
        self.private_pages
            .binary_search_by_key(&va_page, |(p, _)| *p)
            .ok()
            .map(|i| self.private_pages[i].1)
    }

    /// Fills `buf` (a whole number of pages) with the canonical bytes of the
    /// segment's file pages starting at `rel_page` (relative to `first_page`).
    pub fn read_canonical<R: ReadAt + ?Sized>(&self, src: &R, rel_page: u64, buf: &mut [u8]) -> Result<()> {
        let len = buf.len() as u64;
        if !len.is_multiple_of(PAGE_SIZE) {
            return Err(Error::Usage("canonical read buffer must be page sized".into()));
        }
        let npages = len / PAGE_SIZE;
        if add(rel_page, npages, "canonical range")? > self.file_pages {
            return Err(Error::OutOfBounds {
                what: "canonical pages",
                offset: rel_page,
                len: npages,
                size: self.file_pages,
            });
        }
        buf.fill(0);
        // Canonical stream position of the first file byte.
        let head = page_off(self.phdr.vaddr);
        let start = mul(rel_page, PAGE_SIZE, "canonical start")?;
        let end = add(start, len, "canonical end")?;
        let data_end = add(head, self.phdr.filesz, "segment data end")?;
        let lo = start.max(head);
        let hi = end.min(data_end);
        if lo < hi {
            let file_off = add(self.phdr.offset, lo - head, "segment file offset")?;
            let b0 = to_usize(lo - start, "buffer offset")?;
            let b1 = to_usize(hi - start, "buffer end")?;
            src.read_at(file_off, &mut buf[b0..b1])?;
        }
        Ok(())
    }
}

/// Sharing plan of a whole image.
#[derive(Debug, Clone)]
pub struct ImagePlan {
    pub elf: Elf,
    pub segments: Vec<SegmentPlan>,
    pub relocs: Vec<Reloc>,
    pub entry: Option<Symbol>,
    pub build_id: Option<Vec<u8>>,
    /// `[start, end)` of the immutable core section, when present.
    pub core: Option<(u64, u64)>,
    pub span: u64,
}

impl ImagePlan {
    /// Total file-backed pages over all `PT_LOADs`.
    pub fn file_pages(&self) -> u64 {
        self.segments.iter().map(|s| s.file_pages).sum()
    }
}

/// Parses `src` and computes the sharing plan.
pub fn plan_image<R: ReadAt + ?Sized>(src: &R) -> Result<ImagePlan> {
    let elf = Elf::parse(src)?;
    let core = match elf.section(src, CORE_SECTION)? {
        Some(s) if s.size > 0 => Some((s.addr, add(s.addr, s.size, "core section")?)),
        _ => None,
    };
    if let Some((cs, ce)) = core {
        if !elf.vaddr_mapped(cs, ce - cs) {
            return Err(Error::BadElf(format!(
                "{CORE_SECTION} [{cs:#x}, {ce:#x}) is not inside a PT_LOAD"
            )));
        }
        if let Some(p) = elf.loads().find(|p| cs >= p.vaddr && cs < p.vaddr + p.memsz) {
            if p.writable() {
                return Err(Error::BadElf(format!(
                    "{CORE_SECTION} lies in a writable PT_LOAD"
                )));
            }
        }
    }

    if elf.dyn_value(DT_TEXTREL).is_some() || elf.dyn_value(DT_FLAGS).is_some_and(|f| f & DF_TEXTREL != 0) {
        return Err(Error::Unsupported(
            "DT_TEXTREL (relocations in read-only segments)".into(),
        ));
    }
    if elf.machine == EM_X86_64
        && (elf.dyn_value(DT_REL).is_some() || elf.dyn_value(DT_PLTREL) == Some(DT_REL))
    {
        return Err(Error::Unsupported("DT_REL relocation tables on x86_64".into()));
    }
    let mut relocs = Vec::new();
    let mut reloc_pages: Vec<u64> = Vec::new();
    elf.visit_relocations(src, |mut r| {
        if !is_relative(elf.machine, r.rtype) {
            return Err(Error::Unsupported(format!(
                "relocation type {} at {:#x} (only RELATIVE is supported)",
                r.rtype, r.offset
            )));
        }
        let end = reloc_end(&r)?;
        if let Some((cs, ce)) = core {
            if r.offset < ce && end > cs {
                return Err(Error::RelocInCore {
                    reloc_offset: r.offset,
                    core_start: cs,
                    core_end: ce,
                });
            }
        }
        if !elf.vaddr_mapped(r.offset, r.width()) {
            return Err(Error::BadElf(format!(
                "relocation target {:#x} is outside every PT_LOAD",
                r.offset
            )));
        }
        if r.table == RelocTable::Relr {
            let off = elf.vaddr_to_offset(r.offset, 8)?;
            let mut b = [0u8; 8];
            src.read_at(off, &mut b)?;
            r.addend = Some(i64::from_le_bytes(b));
        }
        let first = page_of(r.offset);
        let last = page_of(end - 1);
        for p in first..=last {
            if reloc_pages.last() != Some(&p) {
                reloc_pages.push(p);
            }
        }
        relocs.push(r);
        Ok(())
    })?;
    reloc_pages.sort_unstable();
    reloc_pages.dedup();

    let loads: Vec<ProgramHeader> = elf.loads().copied().collect();
    let mut segments = Vec::with_capacity(loads.len());
    for (i, p) in loads.iter().enumerate() {
        let first_page = page_of(p.vaddr);
        let file_pages = pages_spanned(p.vaddr, p.filesz, "segment file pages")?;
        let mem_pages = pages_spanned(p.vaddr, p.memsz, "segment memory pages")?;
        let mut private_pages = Vec::new();
        if !p.writable() && file_pages > 0 {
            let last = add(first_page, file_pages - 1, "segment last page")?;
            // Pages shared with the neighbouring PT_LOADs.
            let prev_last = if i > 0 {
                let q = &loads[i - 1];
                Some(page_of(sub(add(q.vaddr, q.memsz, "prev end")?, 1, "prev end")?))
            } else {
                None
            };
            let next_first = loads.get(i + 1).map(|q| page_of(q.vaddr));
            let lo = reloc_pages.partition_point(|&x| x < first_page);
            let hi = reloc_pages.partition_point(|&x| x <= last);
            let mut marks: Vec<(u64, PrivateReason)> = reloc_pages[lo..hi]
                .iter()
                .map(|&x| (x, PrivateReason::Relocation))
                .collect();
            if prev_last == Some(first_page) {
                marks.push((first_page, PrivateReason::SegmentOverlap));
            }
            if next_first == Some(last) {
                marks.push((last, PrivateReason::SegmentOverlap));
            }
            marks.sort_by_key(|(x, _)| *x);
            marks.dedup_by_key(|(x, _)| *x);
            private_pages = marks;
        }
        segments.push(SegmentPlan {
            phdr: *p,
            first_page,
            file_pages,
            mem_pages,
            private_pages,
        });
    }

    let entry = elf.lookup_dynsym(src, ENTRY_SYMBOL)?;
    let build_id = elf.build_id(src)?;
    let span = elf.image_span()?;
    Ok(ImagePlan {
        elf,
        segments,
        relocs,
        entry,
        build_id,
        core,
        span,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elfbuild::{ElfBuilder, SegSpec};

    #[test]
    fn canonical_zeroes_head_and_tail() {
        let mut b = ElfBuilder::new();
        b.segment(SegSpec::new(0x1000, 5, vec![0xab; 0x10]).file_align_offset(0x123));
        let img = b.build();
        let plan = plan_image(&img).unwrap();
        let seg = plan.segments.iter().find(|s| s.phdr.vaddr == 0x1123).unwrap();
        assert_eq!(seg.file_pages, 1);
        let mut page = vec![0xffu8; 4096];
        seg.read_canonical(&img, 0, &mut page).unwrap();
        assert!(page[..0x123].iter().all(|&x| x == 0));
        assert!(page[0x123..0x133].iter().all(|&x| x == 0xab));
        assert!(page[0x133..].iter().all(|&x| x == 0));
        let mut two = vec![0u8; 8192];
        assert!(seg.read_canonical(&img, 0, &mut two).is_err());
    }
}

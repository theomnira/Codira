//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Bounds-checked ELF64 little-endian parser: program headers, `PT_DYNAMIC`, dynamic relocations (RELA, REL, JMPREL, RELR), dynsym lookup (GNU hash, `SysV` hash, section fallback), build-id note and section lookup.
//!
//! The parser never trusts a value read from the file: every offset is
//! checked against the input size, every multiplication and addition is
//! checked, and every table walk has an explicit iteration bound. Input is
//! read through [`ReadAt`], so a GB-scale image is never loaded whole.

use std::{fs::File, os::unix::fs::FileExt};

use crate::{
    consts::{
        MAX_DYNAMIC_ENTRIES, MAX_HASH_CHAIN_STEPS, MAX_NOTE_BYTES, MAX_PHNUM, MAX_SHNUM, MAX_SYMBOL_NAME,
        PAGE_SIZE, TARGET_MACHINE,
    },
    error::{Error, Result},
    num::{add, mul, page_off, to_usize},
};

pub const ELFCLASS64: u8 = 2;
pub const ELFDATA2LSB: u8 = 1;
pub const ET_DYN: u16 = 3;
pub const EM_X86_64: u16 = 62;
pub const EM_AARCH64: u16 = 183;

pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;
pub const PT_NOTE: u32 = 4;
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

pub const DT_NULL: u64 = 0;
pub const DT_PLTRELSZ: u64 = 2;
pub const DT_HASH: u64 = 4;
pub const DT_STRTAB: u64 = 5;
pub const DT_SYMTAB: u64 = 6;
pub const DT_RELA: u64 = 7;
pub const DT_RELASZ: u64 = 8;
pub const DT_RELAENT: u64 = 9;
pub const DT_STRSZ: u64 = 10;
pub const DT_SYMENT: u64 = 11;
pub const DT_REL: u64 = 17;
pub const DT_RELSZ: u64 = 18;
pub const DT_RELENT: u64 = 19;
pub const DT_PLTREL: u64 = 20;
pub const DT_TEXTREL: u64 = 22;
pub const DT_FLAGS: u64 = 30;
pub const DF_TEXTREL: u64 = 0x4;
pub const DT_JMPREL: u64 = 23;
pub const DT_RELRSZ: u64 = 35;
pub const DT_RELR: u64 = 36;
pub const DT_RELRENT: u64 = 37;
pub const DT_GNU_HASH: u64 = 0x6fff_fef5;

pub const R_X86_64_NONE: u32 = 0;
pub const R_X86_64_RELATIVE: u32 = 8;
pub const R_AARCH64_RELATIVE: u32 = 1027;

pub const NT_GNU_BUILD_ID: u32 = 3;
pub const SHT_DYNSYM: u32 = 11;

const EHDR_SIZE: u64 = 64;
const PHDR_SIZE: u64 = 56;
const SHDR_SIZE: u64 = 64;
const DYN_SIZE: u64 = 16;
const RELA_SIZE: u64 = 24;
const REL_SIZE: u64 = 16;
const SYM_SIZE: u64 = 24;
const RELOC_CHUNK: u64 = 4096;

/// Random-access input. Implementations must fail (not short-read) when the
/// range is outside the input.
pub trait ReadAt {
    /// Total input size in bytes.
    fn size(&self) -> u64;
    /// Fills `buf` from `offset`.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
}

fn check_range(what: &'static str, offset: u64, len: u64, size: u64) -> Result<()> {
    match offset.checked_add(len) {
        Some(end) if end <= size => Ok(()),
        _ => Err(Error::OutOfBounds {
            what,
            offset,
            len,
            size,
        }),
    }
}

impl ReadAt for [u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_range("read", offset, buf.len() as u64, self.size())?;
        let start = to_usize(offset, "read offset")?;
        let end = start + buf.len();
        buf.copy_from_slice(&self[start..end]);
        Ok(())
    }
}

impl ReadAt for Vec<u8> {
    fn size(&self) -> u64 {
        self.as_slice().size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.as_slice().read_at(offset, buf)
    }
}

/// A file with its size captured at open time.
#[derive(Debug)]
pub struct FileSource {
    file: File,
    size: u64,
    path: String,
}

impl FileSource {
    /// Opens `path` read-only.
    pub fn open(path: &str) -> Result<Self> {
        let file = File::open(path).map_err(|e| Error::io(format!("open {path}"), e))?;
        let size = file
            .metadata()
            .map_err(|e| Error::io(format!("stat {path}"), e))?
            .len();
        Ok(FileSource {
            file,
            size,
            path: path.to_string(),
        })
    }

    /// The path it was opened with.
    pub fn path(&self) -> &str {
        &self.path
    }
}

impl ReadAt for FileSource {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_range("read", offset, buf.len() as u64, self.size)?;
        self.file
            .read_exact_at(buf, offset)
            .map_err(|e| Error::io(format!("read {} at {offset:#x}", self.path), e))
    }
}

fn read_vec<R: ReadAt + ?Sized>(src: &R, what: &'static str, offset: u64, len: u64) -> Result<Vec<u8>> {
    check_range(what, offset, len, src.size())?;
    let mut v = vec![0u8; to_usize(len, what)?];
    src.read_at(offset, &mut v)?;
    Ok(v)
}

fn u16_at(b: &[u8], o: usize) -> Result<u16> {
    let s = b.get(o..o + 2).ok_or(Error::OutOfBounds {
        what: "u16",
        offset: o as u64,
        len: 2,
        size: b.len() as u64,
    })?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], o: usize) -> Result<u32> {
    let s = b.get(o..o + 4).ok_or(Error::OutOfBounds {
        what: "u32",
        offset: o as u64,
        len: 4,
        size: b.len() as u64,
    })?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn u64_at(b: &[u8], o: usize) -> Result<u64> {
    let s = b.get(o..o + 8).ok_or(Error::OutOfBounds {
        what: "u64",
        offset: o as u64,
        len: 8,
        size: b.len() as u64,
    })?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Ok(u64::from_le_bytes(a))
}

fn read_u32<R: ReadAt + ?Sized>(src: &R, offset: u64) -> Result<u32> {
    let mut b = [0u8; 4];
    src.read_at(offset, &mut b)?;
    Ok(u32::from_le_bytes(b))
}

/// One program header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramHeader {
    pub index: u32,
    pub p_type: u32,
    pub flags: u32,
    pub offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}

impl ProgramHeader {
    /// `PF_W` set.
    pub fn writable(&self) -> bool {
        self.flags & PF_W != 0
    }
    /// `PF_X` set.
    pub fn executable(&self) -> bool {
        self.flags & PF_X != 0
    }
}

/// One dynamic relocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reloc {
    /// Target virtual address (image relative).
    pub offset: u64,
    /// Machine relocation type.
    pub rtype: u32,
    /// Symbol index (0 for RELATIVE).
    pub sym: u32,
    /// Explicit addend (RELA) or `None` (REL/RELR: addend is in place).
    pub addend: Option<i64>,
    /// Where it came from.
    pub table: RelocTable,
}

/// Source table of a relocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelocTable {
    Rela,
    Rel,
    JmpRel,
    Relr,
}

impl Reloc {
    /// Bytes the relocation writes (conservative: 8 for every type).
    pub const fn width(&self) -> u64 {
        8
    }
}

/// A dynamic symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Symbol {
    pub index: u64,
    pub value: u64,
    pub size: u64,
    pub info: u8,
    pub shndx: u16,
}

/// A section header (names resolved by [`Elf::section`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionHeader {
    pub index: u32,
    pub sh_type: u32,
    pub flags: u64,
    pub addr: u64,
    pub offset: u64,
    pub size: u64,
}

/// Parsed ELF64 image metadata.
#[derive(Debug, Clone)]
pub struct Elf {
    pub file_size: u64,
    pub machine: u16,
    pub e_type: u16,
    pub phdrs: Vec<ProgramHeader>,
    pub dynamic: Vec<(u64, u64)>,
    shoff: u64,
    shnum: u16,
    shstrndx: u16,
}

impl Elf {
    /// Parses and validates the headers of `src`.
    pub fn parse<R: ReadAt + ?Sized>(src: &R) -> Result<Self> {
        let size = src.size();
        if size < EHDR_SIZE {
            return Err(Error::BadElf(format!(
                "file is {size} bytes, smaller than an ELF64 header"
            )));
        }
        let eh = read_vec(src, "ELF header", 0, EHDR_SIZE)?;
        if eh[0..4] != *b"\x7fELF" {
            return Err(Error::BadElf("bad magic".into()));
        }
        if eh[4] != ELFCLASS64 {
            return Err(Error::Unsupported(format!(
                "ELF class {} (only ELFCLASS64)",
                eh[4]
            )));
        }
        if eh[5] != ELFDATA2LSB {
            return Err(Error::Unsupported("big-endian ELF".into()));
        }
        if eh[6] != 1 {
            return Err(Error::BadElf(format!("EI_VERSION {}", eh[6])));
        }
        let e_type = u16_at(&eh, 16)?;
        let machine = u16_at(&eh, 18)?;
        if e_type != ET_DYN {
            return Err(Error::Unsupported(format!(
                "e_type {e_type} (only ET_DYN shared objects)"
            )));
        }
        if machine != TARGET_MACHINE {
            return Err(Error::Unsupported(format!(
                "e_machine {machine} (this build handles {TARGET_MACHINE} only)"
            )));
        }
        let phoff = u64_at(&eh, 32)?;
        let shoff = u64_at(&eh, 40)?;
        let ehsize = u16_at(&eh, 52)?;
        let phentsize = u16_at(&eh, 54)?;
        let phnum = u16_at(&eh, 56)?;
        let shentsize = u16_at(&eh, 58)?;
        let shnum = u16_at(&eh, 60)?;
        let shstrndx = u16_at(&eh, 62)?;
        if u64::from(ehsize) != EHDR_SIZE {
            return Err(Error::BadElf(format!("e_ehsize {ehsize}")));
        }
        if phnum == 0 || phnum > MAX_PHNUM {
            return Err(Error::BadElf(format!("e_phnum {phnum} (1..={MAX_PHNUM})")));
        }
        if u64::from(phentsize) != PHDR_SIZE {
            return Err(Error::BadElf(format!("e_phentsize {phentsize}")));
        }
        // Section headers are optional; when present they must be sane.
        let (shoff, shnum) = if shoff == 0 || shnum == 0 {
            (0, 0)
        } else {
            if u64::from(shentsize) != SHDR_SIZE {
                return Err(Error::BadElf(format!("e_shentsize {shentsize}")));
            }
            if shnum > MAX_SHNUM {
                return Err(Error::BadElf(format!("e_shnum {shnum} > {MAX_SHNUM}")));
            }
            check_range(
                "section headers",
                shoff,
                mul(u64::from(shnum), SHDR_SIZE, "shnum")?,
                size,
            )?;
            if shstrndx >= shnum {
                return Err(Error::BadElf(format!("e_shstrndx {shstrndx} >= e_shnum {shnum}")));
            }
            (shoff, shnum)
        };

        let ph_len = mul(u64::from(phnum), PHDR_SIZE, "phnum")?;
        let ph = read_vec(src, "program headers", phoff, ph_len)?;
        let mut phdrs = Vec::with_capacity(usize::from(phnum));
        for i in 0..usize::from(phnum) {
            let b = i * PHDR_SIZE as usize;
            let p = ProgramHeader {
                index: i as u32,
                p_type: u32_at(&ph, b)?,
                flags: u32_at(&ph, b + 4)?,
                offset: u64_at(&ph, b + 8)?,
                vaddr: u64_at(&ph, b + 16)?,
                filesz: u64_at(&ph, b + 32)?,
                memsz: u64_at(&ph, b + 40)?,
                align: u64_at(&ph, b + 48)?,
            };
            if p.p_type == PT_LOAD || p.p_type == PT_DYNAMIC || p.p_type == PT_NOTE {
                check_range("segment file range", p.offset, p.filesz, size)?;
                add(p.vaddr, p.memsz, "segment vaddr + memsz")?;
            }
            if p.p_type == PT_LOAD {
                if p.filesz > p.memsz {
                    return Err(Error::BadElf(format!(
                        "PT_LOAD #{i}: filesz {:#x} > memsz {:#x}",
                        p.filesz, p.memsz
                    )));
                }
                if p.memsz == 0 {
                    return Err(Error::BadElf(format!("PT_LOAD #{i}: memsz is 0")));
                }
                if page_off(p.offset) != page_off(p.vaddr) {
                    return Err(Error::BadElf(format!(
                        "PT_LOAD #{i}: offset {:#x} and vaddr {:#x} are not congruent modulo {PAGE_SIZE}",
                        p.offset, p.vaddr
                    )));
                }
                if p.align != 0 && !p.align.is_power_of_two() {
                    return Err(Error::BadElf(format!("PT_LOAD #{i}: p_align {:#x}", p.align)));
                }
            }
            phdrs.push(p);
        }
        let loads: Vec<&ProgramHeader> = phdrs.iter().filter(|p| p.p_type == PT_LOAD).collect();
        if loads.is_empty() {
            return Err(Error::BadElf("no PT_LOAD segment".into()));
        }
        for w in loads.windows(2) {
            let prev_end = w[0].vaddr + w[0].memsz; // checked above
            if w[1].vaddr < prev_end {
                return Err(Error::BadElf(format!(
                    "PT_LOAD #{} at {:#x} overlaps or precedes PT_LOAD #{} ending at {prev_end:#x}",
                    w[1].index, w[1].vaddr, w[0].index
                )));
            }
        }

        let mut elf = Elf {
            file_size: size,
            machine,
            e_type,
            phdrs,
            dynamic: Vec::new(),
            shoff,
            shnum,
            shstrndx,
        };
        let dyns: Vec<ProgramHeader> = elf
            .phdrs
            .iter()
            .filter(|p| p.p_type == PT_DYNAMIC)
            .copied()
            .collect();
        if dyns.len() > 1 {
            return Err(Error::BadElf("more than one PT_DYNAMIC".into()));
        }
        if let Some(d) = dyns.first() {
            let n = (d.filesz / DYN_SIZE).min(MAX_DYNAMIC_ENTRIES);
            let raw = read_vec(src, "dynamic section", d.offset, n * DYN_SIZE)?;
            let mut terminated = false;
            for i in 0..n as usize {
                let tag = u64_at(&raw, i * 16)?;
                let val = u64_at(&raw, i * 16 + 8)?;
                if tag == DT_NULL {
                    terminated = true;
                    break;
                }
                elf.dynamic.push((tag, val));
            }
            if !terminated {
                return Err(Error::BadElf(
                    "dynamic section has no DT_NULL terminator within bounds".into(),
                ));
            }
        }
        Ok(elf)
    }

    /// `PT_LOAD` headers in file order.
    pub fn loads(&self) -> impl Iterator<Item = &ProgramHeader> {
        self.phdrs.iter().filter(|p| p.p_type == PT_LOAD)
    }

    /// First value of a dynamic tag.
    pub fn dyn_value(&self, tag: u64) -> Option<u64> {
        self.dynamic.iter().find(|(t, _)| *t == tag).map(|(_, v)| *v)
    }

    /// Image span: end of the highest `PT_LOAD` rounded up to a page.
    pub fn image_span(&self) -> Result<u64> {
        let mut end = 0u64;
        for p in self.loads() {
            end = end.max(add(p.vaddr, p.memsz, "span")?);
        }
        crate::num::page_ceil(end, "image span")
    }

    /// Maps `[vaddr, vaddr + len)` to a file offset; the range must lie in
    /// the file-backed part of one `PT_LOAD`.
    pub fn vaddr_to_offset(&self, vaddr: u64, len: u64) -> Result<u64> {
        let end = add(vaddr, len, "vaddr range")?;
        for p in self.loads() {
            let fend = p.vaddr + p.filesz; // checked in parse (filesz <= memsz)
            if vaddr >= p.vaddr && end <= fend {
                return add(p.offset, vaddr - p.vaddr, "file offset");
            }
        }
        Err(Error::BadElf(format!(
            "vaddr range [{vaddr:#x}, {end:#x}) is not file-backed by any PT_LOAD"
        )))
    }

    /// True when `[vaddr, vaddr+len)` lies in the memory image of a `PT_LOAD`.
    pub fn vaddr_mapped(&self, vaddr: u64, len: u64) -> bool {
        let Some(end) = vaddr.checked_add(len) else {
            return false;
        };
        self.loads().any(|p| vaddr >= p.vaddr && end <= p.vaddr + p.memsz)
    }

    /// Calls `f` for every dynamic relocation (RELA, REL, JMPREL, RELR).
    /// Returns the number of relocations visited.
    pub fn visit_relocations<R, F>(&self, src: &R, mut f: F) -> Result<u64>
    where
        R: ReadAt + ?Sized,
        F: FnMut(Reloc) -> Result<()>,
    {
        let mut count = 0u64;
        if let Some(addr) = self.dyn_value(DT_RELA) {
            let sz = self
                .dyn_value(DT_RELASZ)
                .ok_or_else(|| Error::BadElf("DT_RELA without DT_RELASZ".into()))?;
            let ent = self.dyn_value(DT_RELAENT).unwrap_or(RELA_SIZE);
            if ent != RELA_SIZE {
                return Err(Error::BadElf(format!("DT_RELAENT {ent}")));
            }
            count += self.visit_table(src, addr, sz, RelocTable::Rela, &mut f)?;
        }
        if let Some(addr) = self.dyn_value(DT_REL) {
            let sz = self
                .dyn_value(DT_RELSZ)
                .ok_or_else(|| Error::BadElf("DT_REL without DT_RELSZ".into()))?;
            let ent = self.dyn_value(DT_RELENT).unwrap_or(REL_SIZE);
            if ent != REL_SIZE {
                return Err(Error::BadElf(format!("DT_RELENT {ent}")));
            }
            count += self.visit_table(src, addr, sz, RelocTable::Rel, &mut f)?;
        }
        if let Some(addr) = self.dyn_value(DT_JMPREL) {
            let sz = self
                .dyn_value(DT_PLTRELSZ)
                .ok_or_else(|| Error::BadElf("DT_JMPREL without DT_PLTRELSZ".into()))?;
            let kind = match self.dyn_value(DT_PLTREL) {
                Some(DT_RELA) | None => RelocTable::JmpRel,
                Some(DT_REL) => RelocTable::Rel,
                Some(o) => return Err(Error::BadElf(format!("DT_PLTREL {o}"))),
            };
            count += self.visit_table(src, addr, sz, kind, &mut f)?;
        }
        if let Some(addr) = self.dyn_value(DT_RELR) {
            let sz = self
                .dyn_value(DT_RELRSZ)
                .ok_or_else(|| Error::BadElf("DT_RELR without DT_RELRSZ".into()))?;
            let ent = self.dyn_value(DT_RELRENT).unwrap_or(8);
            if ent != 8 {
                return Err(Error::BadElf(format!("DT_RELRENT {ent}")));
            }
            count += self.visit_relr(src, addr, sz, &mut f)?;
        }
        Ok(count)
    }

    fn visit_table<R, F>(&self, src: &R, addr: u64, sz: u64, table: RelocTable, f: &mut F) -> Result<u64>
    where
        R: ReadAt + ?Sized,
        F: FnMut(Reloc) -> Result<()>,
    {
        let ent = if matches!(table, RelocTable::Rel) {
            REL_SIZE
        } else {
            RELA_SIZE
        };
        if !sz.is_multiple_of(ent) {
            return Err(Error::BadElf(format!(
                "relocation table size {sz:#x} is not a multiple of {ent}"
            )));
        }
        let base = self.vaddr_to_offset(addr, sz)?;
        let n = sz / ent;
        let mut done = 0u64;
        while done < n {
            let chunk = (n - done).min(RELOC_CHUNK);
            let off = add(base, done * ent, "reloc offset")?;
            let raw = read_vec(src, "relocation table", off, chunk * ent)?;
            for i in 0..chunk as usize {
                let b = i * ent as usize;
                let r_offset = u64_at(&raw, b)?;
                let info = u64_at(&raw, b + 8)?;
                let addend = if ent == RELA_SIZE {
                    Some(u64_at(&raw, b + 16)? as i64)
                } else {
                    None
                };
                f(Reloc {
                    offset: r_offset,
                    rtype: info as u32,
                    sym: (info >> 32) as u32,
                    addend,
                    table,
                })?;
            }
            done += chunk;
        }
        Ok(n)
    }

    fn visit_relr<R, F>(&self, src: &R, addr: u64, sz: u64, f: &mut F) -> Result<u64>
    where
        R: ReadAt + ?Sized,
        F: FnMut(Reloc) -> Result<()>,
    {
        if !sz.is_multiple_of(8) {
            return Err(Error::BadElf(format!("DT_RELRSZ {sz:#x} is not a multiple of 8")));
        }
        let rtype = if self.machine == EM_AARCH64 {
            R_AARCH64_RELATIVE
        } else {
            R_X86_64_RELATIVE
        };
        let base = self.vaddr_to_offset(addr, sz)?;
        let n = sz / 8;
        let mut where_: Option<u64> = None;
        let mut count = 0u64;
        let mut done = 0u64;
        while done < n {
            let chunk = (n - done).min(RELOC_CHUNK);
            let raw = read_vec(src, "RELR table", add(base, done * 8, "relr offset")?, chunk * 8)?;
            for i in 0..chunk as usize {
                let e = u64_at(&raw, i * 8)?;
                if e & 1 == 0 {
                    f(Reloc {
                        offset: e,
                        rtype,
                        sym: 0,
                        addend: None,
                        table: RelocTable::Relr,
                    })?;
                    count += 1;
                    where_ = Some(add(e, 8, "relr address")?);
                } else {
                    let w =
                        where_.ok_or_else(|| Error::BadElf("RELR bitmap before any address entry".into()))?;
                    let mut bits = e >> 1;
                    let mut k = 0u64;
                    while bits != 0 {
                        if bits & 1 != 0 {
                            let o = add(w, k * 8, "relr bitmap")?;
                            f(Reloc {
                                offset: o,
                                rtype,
                                sym: 0,
                                addend: None,
                                table: RelocTable::Relr,
                            })?;
                            count += 1;
                        }
                        bits >>= 1;
                        k += 1;
                    }
                    where_ = Some(add(w, 63 * 8, "relr bitmap advance")?);
                }
            }
            done += chunk;
        }
        Ok(count)
    }

    /// Looks up a defined dynamic symbol by name.
    pub fn lookup_dynsym<R: ReadAt + ?Sized>(&self, src: &R, name: &str) -> Result<Option<Symbol>> {
        if name.is_empty() || name.len() > MAX_SYMBOL_NAME {
            return Err(Error::Usage(format!("symbol name length {}", name.len())));
        }
        let Some(symtab) = self.dyn_value(DT_SYMTAB) else {
            return Ok(None);
        };
        let strtab = self
            .dyn_value(DT_STRTAB)
            .ok_or_else(|| Error::BadElf("DT_SYMTAB without DT_STRTAB".into()))?;
        let strsz = self
            .dyn_value(DT_STRSZ)
            .ok_or_else(|| Error::BadElf("DT_STRTAB without DT_STRSZ".into()))?;
        let syment = self.dyn_value(DT_SYMENT).unwrap_or(SYM_SIZE);
        if syment != SYM_SIZE {
            return Err(Error::BadElf(format!("DT_SYMENT {syment}")));
        }
        let strtab_off = self.vaddr_to_offset(strtab, strsz)?;
        let tables = SymTables {
            symtab,
            strtab_off,
            strsz,
        };
        if let Some(gh) = self.dyn_value(DT_GNU_HASH) {
            return self.gnu_lookup(src, &tables, gh, name);
        }
        if let Some(h) = self.dyn_value(DT_HASH) {
            return self.sysv_lookup(src, &tables, h, name);
        }
        // Fallback: linear scan bounded by the .dynsym section size.
        if let Some(sec) = self.section_by_type(src, SHT_DYNSYM)? {
            let n = sec.size / SYM_SIZE;
            for idx in 0..n.min(MAX_HASH_CHAIN_STEPS) {
                if let Some(s) = self.symbol_if_named(src, &tables, idx, name)? {
                    return Ok(Some(s));
                }
            }
        }
        Ok(None)
    }

    fn read_symbol<R: ReadAt + ?Sized>(&self, src: &R, t: &SymTables, idx: u64) -> Result<(u32, Symbol)> {
        let va = add(t.symtab, mul(idx, SYM_SIZE, "symbol index")?, "symbol address")?;
        let off = self.vaddr_to_offset(va, SYM_SIZE)?;
        let raw = read_vec(src, "symbol", off, SYM_SIZE)?;
        let st_name = u32_at(&raw, 0)?;
        Ok((
            st_name,
            Symbol {
                index: idx,
                info: raw[4],
                shndx: u16_at(&raw, 6)?,
                value: u64_at(&raw, 8)?,
                size: u64_at(&raw, 16)?,
            },
        ))
    }

    fn symbol_if_named<R: ReadAt + ?Sized>(
        &self,
        src: &R,
        t: &SymTables,
        idx: u64,
        name: &str,
    ) -> Result<Option<Symbol>> {
        let (st_name, sym) = self.read_symbol(src, t, idx)?;
        let want = name.len() as u64 + 1;
        let st_name = u64::from(st_name);
        if st_name >= t.strsz || t.strsz - st_name < want {
            return Ok(None);
        }
        let raw = read_vec(
            src,
            "symbol name",
            add(t.strtab_off, st_name, "name offset")?,
            want,
        )?;
        if &raw[..name.len()] == name.as_bytes() && raw[name.len()] == 0 && sym.shndx != 0 {
            return Ok(Some(sym));
        }
        Ok(None)
    }

    fn gnu_lookup<R: ReadAt + ?Sized>(
        &self,
        src: &R,
        t: &SymTables,
        gh: u64,
        name: &str,
    ) -> Result<Option<Symbol>> {
        let hoff = self.vaddr_to_offset(gh, 16)?;
        let hdr = read_vec(src, "GNU hash header", hoff, 16)?;
        let nbuckets = u64::from(u32_at(&hdr, 0)?);
        let symoffset = u64::from(u32_at(&hdr, 4)?);
        let bloom_size = u64::from(u32_at(&hdr, 8)?);
        if nbuckets == 0 {
            return Ok(None);
        }
        let buckets_va = add(
            add(gh, 16, "gnu hash")?,
            mul(bloom_size, 8, "bloom size")?,
            "gnu buckets",
        )?;
        let chain_va = add(buckets_va, mul(nbuckets, 4, "nbuckets")?, "gnu chain")?;
        let h = gnu_hash(name.as_bytes());
        let b_off = self.vaddr_to_offset(add(buckets_va, (u64::from(h) % nbuckets) * 4, "bucket")?, 4)?;
        let mut idx = u64::from(read_u32(src, b_off)?);
        if idx == 0 || idx < symoffset {
            return Ok(None);
        }
        for _ in 0..MAX_HASH_CHAIN_STEPS {
            let c_va = add(chain_va, mul(idx - symoffset, 4, "chain index")?, "chain entry")?;
            let h2 = read_u32(src, self.vaddr_to_offset(c_va, 4)?)?;
            if (h | 1) == (h2 | 1) {
                if let Some(s) = self.symbol_if_named(src, t, idx, name)? {
                    return Ok(Some(s));
                }
            }
            if h2 & 1 != 0 {
                return Ok(None);
            }
            idx = add(idx, 1, "chain walk")?;
        }
        Err(Error::BadElf("GNU hash chain exceeds the walk bound".into()))
    }

    fn sysv_lookup<R: ReadAt + ?Sized>(
        &self,
        src: &R,
        t: &SymTables,
        hv: u64,
        name: &str,
    ) -> Result<Option<Symbol>> {
        let hoff = self.vaddr_to_offset(hv, 8)?;
        let hdr = read_vec(src, "SysV hash header", hoff, 8)?;
        let nbucket = u64::from(u32_at(&hdr, 0)?);
        let nchain = u64::from(u32_at(&hdr, 4)?);
        if nbucket == 0 {
            return Ok(None);
        }
        let buckets = add(hv, 8, "sysv buckets")?;
        let chains = add(buckets, mul(nbucket, 4, "nbucket")?, "sysv chains")?;
        let h = u64::from(sysv_hash(name.as_bytes()));
        let mut idx = u64::from(read_u32(
            src,
            self.vaddr_to_offset(add(buckets, (h % nbucket) * 4, "bucket")?, 4)?,
        )?);
        let mut steps = 0u64;
        while idx != 0 {
            if idx >= nchain || steps > nchain.min(MAX_HASH_CHAIN_STEPS) {
                return Err(Error::BadElf("SysV hash chain out of range or cyclic".into()));
            }
            if let Some(s) = self.symbol_if_named(src, t, idx, name)? {
                return Ok(Some(s));
            }
            let c = add(chains, mul(idx, 4, "chain")?, "chain entry")?;
            idx = u64::from(read_u32(src, self.vaddr_to_offset(c, 4)?)?);
            steps += 1;
        }
        Ok(None)
    }

    /// GNU build-id bytes from the first `PT_NOTE` that carries one.
    pub fn build_id<R: ReadAt + ?Sized>(&self, src: &R) -> Result<Option<Vec<u8>>> {
        for p in self.phdrs.iter().filter(|p| p.p_type == PT_NOTE) {
            if p.filesz > MAX_NOTE_BYTES {
                return Err(Error::BadElf(format!("PT_NOTE of {:#x} bytes", p.filesz)));
            }
            let align: usize = if p.align == 8 { 8 } else { 4 };
            let raw = read_vec(src, "note", p.offset, p.filesz)?;
            let mut o = 0usize;
            while o + 12 <= raw.len() {
                let namesz = u32_at(&raw, o)? as usize;
                let descsz = u32_at(&raw, o + 4)? as usize;
                let ntype = u32_at(&raw, o + 8)?;
                let name_start = o + 12;
                let name_end = name_start
                    .checked_add(namesz)
                    .ok_or(Error::Overflow("note name"))?;
                let desc_start = round_up(name_end, align).ok_or(Error::Overflow("note desc"))?;
                let desc_end = desc_start
                    .checked_add(descsz)
                    .ok_or(Error::Overflow("note desc"))?;
                if desc_end > raw.len() {
                    return Err(Error::BadElf("note extends past PT_NOTE".into()));
                }
                if ntype == NT_GNU_BUILD_ID && &raw[name_start..name_end] == b"GNU\0" {
                    return Ok(Some(raw[desc_start..desc_end].to_vec()));
                }
                o = round_up(desc_end, align).ok_or(Error::Overflow("note next"))?;
            }
        }
        Ok(None)
    }

    fn section_header<R: ReadAt + ?Sized>(&self, src: &R, idx: u16) -> Result<SectionHeader> {
        let off = add(self.shoff, u64::from(idx) * SHDR_SIZE, "section header")?;
        let raw = read_vec(src, "section header", off, SHDR_SIZE)?;
        Ok(SectionHeader {
            index: u32::from(idx),
            sh_type: u32_at(&raw, 4)?,
            flags: u64_at(&raw, 8)?,
            addr: u64_at(&raw, 16)?,
            offset: u64_at(&raw, 24)?,
            size: u64_at(&raw, 32)?,
        })
    }

    fn section_name_offset<R: ReadAt + ?Sized>(&self, src: &R, idx: u16) -> Result<u32> {
        let off = add(self.shoff, u64::from(idx) * SHDR_SIZE, "section header")?;
        read_u32(src, off)
    }

    fn section_by_type<R: ReadAt + ?Sized>(&self, src: &R, sh_type: u32) -> Result<Option<SectionHeader>> {
        for i in 0..self.shnum {
            let s = self.section_header(src, i)?;
            if s.sh_type == sh_type {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    /// Finds a section by name. Returns `None` when the file has no section
    /// headers (stripped images are valid inputs).
    pub fn section<R: ReadAt + ?Sized>(&self, src: &R, name: &str) -> Result<Option<SectionHeader>> {
        if self.shnum == 0 {
            return Ok(None);
        }
        let strsec = self.section_header(src, self.shstrndx)?;
        check_range("section name table", strsec.offset, strsec.size, src.size())?;
        let want = name.len() as u64 + 1;
        for i in 0..self.shnum {
            let no = u64::from(self.section_name_offset(src, i)?);
            if no >= strsec.size || strsec.size - no < want {
                continue;
            }
            let raw = read_vec(src, "section name", add(strsec.offset, no, "section name")?, want)?;
            if &raw[..name.len()] == name.as_bytes() && raw[name.len()] == 0 {
                return Ok(Some(self.section_header(src, i)?));
            }
        }
        Ok(None)
    }
}

struct SymTables {
    symtab: u64,
    strtab_off: u64,
    strsz: u64,
}

fn round_up(v: usize, a: usize) -> Option<usize> {
    Some(v.checked_add(a - 1)? & !(a - 1))
}

/// GNU symbol hash (DJB2 variant).
pub fn gnu_hash(name: &[u8]) -> u32 {
    name.iter()
        .fold(5381u32, |h, &c| h.wrapping_mul(33).wrapping_add(u32::from(c)))
}

/// `SysV` ELF symbol hash.
pub fn sysv_hash(name: &[u8]) -> u32 {
    let mut h = 0u32;
    for &c in name {
        h = (h << 4).wrapping_add(u32::from(c));
        let g = h & 0xf000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

/// Relocation target range end (exclusive), checked.
pub fn reloc_end(r: &Reloc) -> Result<u64> {
    add(r.offset, r.width(), "relocation target")
}

/// `true` if the relocation type is the machine's RELATIVE type.
pub fn is_relative(machine: u16, rtype: u32) -> bool {
    match machine {
        EM_X86_64 => rtype == R_X86_64_RELATIVE,
        EM_AARCH64 => rtype == R_AARCH64_RELATIVE,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_match_reference_values() {
        // Values from the ELF gABI / glibc for well-known names.
        assert_eq!(gnu_hash(b""), 5381);
        assert_eq!(gnu_hash(b"printf"), 0x156b_2bb8);
        assert_eq!(sysv_hash(b"printf"), 0x077905a6);
    }

    #[test]
    fn slice_reader_bounds() {
        let v = vec![1u8, 2, 3];
        let mut b = [0u8; 2];
        assert!(v.read_at(1, &mut b).is_ok());
        assert!(v.read_at(2, &mut b).is_err());
        assert!(v.read_at(u64::MAX, &mut b).is_err());
    }
}

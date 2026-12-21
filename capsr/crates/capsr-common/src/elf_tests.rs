//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: ELF parser tests: well-formed fixtures, targeted malicious headers and tables, and randomized mutation (no panic, no overflow, always an error or a valid result).

use crate::{
    canon::plan_image,
    elf::{Elf, ReadAt, RelocTable, DT_RELA, DT_RELAENT, DT_RELASZ, PF_R, PF_W, PF_X},
    elfbuild::{ElfBuilder, SegSpec},
    error::Error,
};

fn base() -> ElfBuilder {
    let mut b = ElfBuilder::new();
    b.segment(SegSpec::new(0x1000, PF_R | PF_X, vec![0x90; 0x1800]))
        .segment(SegSpec::new(0x3000, PF_R | PF_W, vec![1; 0x100]).memsz(0x1800))
        .symbol("helper", 0x1100)
        .symbol("capsr_entry", 0x1200)
        .reloc_relative(0x3008, 0x1000)
        .build_id(&[0xaa, 0xbb, 0xcc, 0xdd])
        .section(".capsr_core", 0x1000, 0x1000);
    b
}

fn put_u16(v: &mut [u8], o: usize, x: u16) {
    v[o..o + 2].copy_from_slice(&x.to_le_bytes());
}
fn put_u32(v: &mut [u8], o: usize, x: u32) {
    v[o..o + 4].copy_from_slice(&x.to_le_bytes());
}
fn put_u64(v: &mut [u8], o: usize, x: u64) {
    v[o..o + 8].copy_from_slice(&x.to_le_bytes());
}
fn get_u64(v: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(v[o..o + 8].try_into().unwrap())
}

/// Program header field offsets.
const PH: usize = 64;
const PH_SZ: usize = 56;
const P_OFFSET: usize = 8;
const P_VADDR: usize = 16;
const P_FILESZ: usize = 32;
const P_MEMSZ: usize = 40;

#[test]
fn parses_well_formed_image() {
    let img = base().build();
    let elf = Elf::parse(&img).unwrap();
    assert_eq!(elf.loads().count(), 3);
    let e = elf.lookup_dynsym(&img, "capsr_entry").unwrap().unwrap();
    assert_eq!(e.value, 0x1200);
    assert_eq!(elf.lookup_dynsym(&img, "helper").unwrap().unwrap().value, 0x1100);
    assert!(elf.lookup_dynsym(&img, "missing").unwrap().is_none());
    assert_eq!(elf.build_id(&img).unwrap().unwrap(), vec![0xaa, 0xbb, 0xcc, 0xdd]);
    let mut rs = Vec::new();
    elf.visit_relocations(&img, |r| {
        rs.push(r);
        Ok(())
    })
    .unwrap();
    assert_eq!(rs.len(), 1);
    assert_eq!(
        (rs[0].offset, rs[0].rtype, rs[0].addend),
        (0x3008, 8, Some(0x1000))
    );
    let core = elf.section(&img, ".capsr_core").unwrap().unwrap();
    assert_eq!((core.addr, core.size), (0x1000, 0x1000));
    assert!(elf.section(&img, ".nope").unwrap().is_none());
    assert_eq!(
        elf.image_span().unwrap(),
        elf.loads()
            .last()
            .map(|p| (p.vaddr + p.memsz + 0xfff) & !0xfff)
            .unwrap()
    );

    let plan = plan_image(&img).unwrap();
    assert_eq!(plan.core, Some((0x1000, 0x2000)));
    assert!(plan.segments[1].writable());
}

#[test]
fn sysv_hash_and_section_fallback_lookup() {
    let mut b = base();
    b.hash_tables(false, true);
    let img = b.build();
    let elf = Elf::parse(&img).unwrap();
    assert_eq!(
        elf.lookup_dynsym(&img, "capsr_entry").unwrap().unwrap().value,
        0x1200
    );
    assert!(elf.lookup_dynsym(&img, "zzz").unwrap().is_none());

    let mut b = base();
    b.hash_tables(false, false);
    let img = b.build();
    let elf = Elf::parse(&img).unwrap();
    assert_eq!(
        elf.lookup_dynsym(&img, "capsr_entry").unwrap().unwrap().value,
        0x1200
    );
}

#[test]
fn relr_decoding() {
    let mut b = base();
    // Address 0x3010, then bitmap marking 0x3018 and 0x3028 (bits 1 and 3).
    b.relr(vec![0x3010, (0b101 << 1) | 1]);
    let img = b.build();
    let elf = Elf::parse(&img).unwrap();
    let mut got = Vec::new();
    elf.visit_relocations(&img, |r| {
        if r.table == RelocTable::Relr {
            got.push(r.offset);
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(got, vec![0x3010, 0x3018, 0x3028]);

    let mut b = base();
    b.relr(vec![(1 << 1) | 1]); // bitmap without a preceding address
    let img = b.build();
    let elf = Elf::parse(&img).unwrap();
    assert!(elf.visit_relocations(&img, |_| Ok(())).is_err());
}

fn expect_err(img: &[u8], why: &str) {
    let v = img.to_vec();
    match plan_image(&v) {
        Err(_) => {}
        Ok(_) => panic!("hostile input accepted: {why}"),
    }
}

#[test]
fn malicious_headers() {
    let good = base().build();
    let m = |f: &dyn Fn(&mut Vec<u8>)| {
        let mut v = good.clone();
        f(&mut v);
        v
    };
    expect_err(&[], "empty");
    expect_err(&good[..63], "short header");
    expect_err(&m(&|v| v[0] = 0), "magic");
    expect_err(&m(&|v| v[4] = 1), "ELFCLASS32");
    expect_err(&m(&|v| v[5] = 2), "big endian");
    expect_err(&m(&|v| put_u16(v, 16, 2)), "ET_EXEC");
    expect_err(&m(&|v| put_u16(v, 18, 3)), "EM_386");
    expect_err(&m(&|v| put_u16(v, 56, 0)), "phnum 0");
    expect_err(&m(&|v| put_u16(v, 56, 0xffff)), "phnum 0xffff");
    expect_err(&m(&|v| put_u16(v, 54, 32)), "phentsize");
    expect_err(&m(&|v| put_u64(v, 32, u64::MAX - 8)), "phoff overflow");
    expect_err(&m(&|v| put_u64(v, 32, 1 << 40)), "phoff past end");
    expect_err(&m(&|v| put_u64(v, 40, u64::MAX - 8)), "shoff overflow");
    expect_err(&m(&|v| put_u16(v, 62, 0xfff0)), "shstrndx");
    expect_err(&m(&|v| put_u16(v, 58, 40)), "shentsize");
}

#[test]
fn malicious_segments() {
    let good = base().build();
    let m = |f: &dyn Fn(&mut Vec<u8>)| {
        let mut v = good.clone();
        f(&mut v);
        v
    };
    let ph0 = PH;
    expect_err(&m(&|v| put_u64(v, ph0 + P_FILESZ, 1 << 40)), "filesz past end");
    expect_err(
        &m(&|v| put_u64(v, ph0 + P_OFFSET, u64::MAX - 0xfff)),
        "offset overflow",
    );
    expect_err(&m(&|v| put_u64(v, ph0 + P_MEMSZ, 0x10)), "filesz > memsz");
    expect_err(
        &m(&|v| put_u64(v, ph0 + P_MEMSZ, u64::MAX)),
        "vaddr + memsz overflow",
    );
    expect_err(
        &m(&|v| put_u64(v, ph0 + P_VADDR, 0x1001)),
        "incongruent offset/vaddr",
    );
    expect_err(
        &m(&|v| put_u64(v, ph0 + P_VADDR, u64::MAX - 0xfff)),
        "vaddr overflow",
    );
    expect_err(
        &m(&|v| put_u64(v, PH + PH_SZ + P_VADDR, 0x2000)),
        "overlapping PT_LOADs",
    );
    expect_err(&m(&|v| put_u64(v, PH + PH_SZ + P_MEMSZ, 0)), "memsz 0");
}

#[test]
fn malicious_dynamic_tables() {
    // Huge RELASZ, wrong RELAENT, RELA outside the image.
    for (tag, val, why) in [
        (DT_RELASZ, u64::MAX - 7, "RELASZ huge"),
        (DT_RELASZ, 25, "RELASZ not a multiple"),
        (DT_RELAENT, 16, "RELAENT"),
        (DT_RELA, 0xdead_0000, "RELA unmapped"),
        (DT_RELA, u64::MAX - 4, "RELA overflow"),
    ] {
        let mut img = base().build();
        // Find the dynamic table and replace the first matching tag.
        let elf = Elf::parse(&img).unwrap();
        let dynp = elf
            .phdrs
            .iter()
            .find(|p| p.p_type == crate::elf::PT_DYNAMIC)
            .unwrap();
        let mut o = dynp.offset as usize;
        loop {
            let t = get_u64(&img, o);
            if t == tag {
                put_u64(&mut img, o + 8, val);
                break;
            }
            assert_ne!(t, 0, "tag {tag} not present");
            o += 16;
        }
        expect_err(&img, why);
    }

    // Dynamic table without DT_NULL inside PT_DYNAMIC.
    let mut img = base().build();
    let elf = Elf::parse(&img).unwrap();
    let dynp = *elf
        .phdrs
        .iter()
        .find(|p| p.p_type == crate::elf::PT_DYNAMIC)
        .unwrap();
    let last = (dynp.offset + dynp.filesz - 16) as usize;
    put_u64(&mut img, last, 0x1234);
    assert!(Elf::parse(&img).is_err());
}

#[test]
fn malicious_hash_and_names() {
    let img = base().build();
    let elf = Elf::parse(&img).unwrap();
    let gh = elf.dyn_value(crate::elf::DT_GNU_HASH).unwrap();
    let gh_off = elf.vaddr_to_offset(gh, 16).unwrap() as usize;
    // Bloom size huge: bucket address leaves the image.
    let mut v = img.clone();
    put_u32(&mut v, gh_off + 8, u32::MAX);
    let e = Elf::parse(&v).unwrap();
    assert!(e.lookup_dynsym(&v, "capsr_entry").is_err());
    // nbuckets huge.
    let mut v = img.clone();
    put_u32(&mut v, gh_off, u32::MAX);
    let e = Elf::parse(&v).unwrap();
    assert!(e.lookup_dynsym(&v, "capsr_entry").is_err());
    // symoffset larger than bucket value.
    let mut v = img.clone();
    put_u32(&mut v, gh_off + 4, 1000);
    let e = Elf::parse(&v).unwrap();
    assert!(e.lookup_dynsym(&v, "capsr_entry").unwrap().is_none());
    // Symbol name offset outside the string table -> not found, no panic.
    let symtab = elf.dyn_value(crate::elf::DT_SYMTAB).unwrap();
    let so = elf.vaddr_to_offset(symtab + 24 * 2, 24).unwrap() as usize;
    let mut v = img.clone();
    put_u32(&mut v, so, u32::MAX);
    let e = Elf::parse(&v).unwrap();
    assert!(e.lookup_dynsym(&v, "capsr_entry").unwrap().is_none());
    // Empty or absurd names are rejected up front.
    assert!(elf.lookup_dynsym(&img, "").is_err());
    assert!(elf.lookup_dynsym(&img, &"x".repeat(10_000)).is_err());
}

#[test]
fn malicious_note() {
    let img = base().build();
    let elf = Elf::parse(&img).unwrap();
    let note = *elf
        .phdrs
        .iter()
        .find(|p| p.p_type == crate::elf::PT_NOTE)
        .unwrap();
    let mut v = img.clone();
    put_u32(&mut v, note.offset as usize, u32::MAX); // namesz
    let e = Elf::parse(&v).unwrap();
    assert!(e.build_id(&v).is_err());
    let mut v = img;
    put_u32(&mut v, note.offset as usize + 4, 0x7fff_ffff); // descsz
    let e = Elf::parse(&v).unwrap();
    assert!(e.build_id(&v).is_err());
}

#[test]
fn reloc_outside_image_rejected() {
    let mut b = base();
    b.reloc_relative(0x9_0000, 0);
    assert!(matches!(plan_image(&b.build()), Err(Error::BadElf(_))));
    let mut b = base();
    b.reloc_relative(u64::MAX - 3, 0);
    assert!(plan_image(&b.build()).is_err());
}

struct XorShift(u64);
impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Exercises every entry point on `v`; must never panic.
fn exercise(v: &Vec<u8>) {
    if let Ok(elf) = Elf::parse(v) {
        let _ = elf.lookup_dynsym(v, "capsr_entry");
        let _ = elf.build_id(v);
        let _ = elf.section(v, ".capsr_core");
        let _ = elf.visit_relocations(v, |_| Ok(()));
        let _ = elf.image_span();
    }
    if let Ok(plan) = plan_image(v) {
        let mut page = vec![0u8; 4096];
        for s in &plan.segments {
            for p in 0..s.file_pages.min(4) {
                let _ = s.read_canonical(v, p, &mut page);
            }
        }
    }
}

fn mutate_and_exercise(seed: u64, orig: &[u8], rounds: usize, hot_len: usize) {
    let mut rng = XorShift(seed);
    let interesting = [
        0u64,
        1,
        0xfff,
        0x1000,
        0x7fff_ffff,
        0xffff_ffff,
        u64::MAX,
        u64::MAX - 7,
        1 << 63,
    ];
    for _ in 0..rounds {
        let mut v = orig.to_vec();
        let edits = 1 + rng.next() % 4;
        for _ in 0..edits {
            let len = v.len().max(1);
            let pos = (rng.next() as usize) % hot_len.min(len);
            match rng.next() % 4 {
                0 => {
                    if pos < v.len() {
                        v[pos] ^= 1 << (rng.next() % 8);
                    }
                }
                1 if pos + 8 <= v.len() => {
                    let x = interesting[(rng.next() as usize) % interesting.len()];
                    put_u64(&mut v, pos & !7, x);
                }
                2 if pos + 4 <= v.len() => {
                    put_u32(&mut v, pos & !3, rng.next() as u32);
                }
                _ => v.truncate((rng.next() as usize) % len),
            }
        }
        exercise(&v);
    }
}

#[test]
fn randomized_mutation_never_panics() {
    let img = base().build();
    mutate_and_exercise(0x9e37_79b9_7f4a_7c15, &img, 20_000, img.len());
}

#[test]
fn randomized_mutation_of_real_image() {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rt/build/rt_v22.so");
    let Ok(img) = std::fs::read(&p) else {
        eprintln!(
            "SKIP randomized_mutation_of_real_image: {} not built",
            p.display()
        );
        return;
    };
    assert!(plan_image(&img).is_ok());
    // Mutate headers, the meta page and the RW page; plus section headers at the end.
    mutate_and_exercise(0x1234_5678_9abc_def1, &img, 3_000, img.len());
    let hot = 0x1000usize.min(img.len());
    mutate_and_exercise(0x0bad_cafe_f00d_0001, &img, 5_000, hot);
    assert!(img.as_slice().size() > 0);
}

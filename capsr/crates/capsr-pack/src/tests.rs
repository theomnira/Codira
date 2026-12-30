//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Packer tests: dedup across images, coalesced extents, relocation-page exclusion, core relocation refusal and the real `rt_v22/rt_v30` images when built.

use std::{
    fs,
    path::{Path, PathBuf},
};

use capsr_common::{
    consts::PAGE_USIZE,
    elf::{PF_R, PF_W, PF_X},
    elfbuild::{ElfBuilder, SegSpec},
    error::Error,
    manifest::{Manifest, SegmentKind},
    store::StoreReader,
};

use crate::pack::{pack, ImageSpec};

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("capsr-pack-test-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn core_bytes(pages: usize) -> Vec<u8> {
    (0..pages * PAGE_USIZE)
        .map(|i| (i % 251) as u8 ^ (i / PAGE_USIZE) as u8)
        .collect()
}

/// Image: core (RX, 0x1000..), shim text (RX, one page, version byte), RW
/// data with one RELATIVE relocation, entry symbol in the shim.
fn image(version: u8, core_pages: usize, extra_reloc: Option<u64>) -> Vec<u8> {
    let core_va = 0x1000u64;
    let shim_va = core_va + (core_pages * PAGE_USIZE) as u64;
    let data_va = shim_va + 0x1000;
    let mut b = ElfBuilder::new();
    b.segment(SegSpec::new(core_va, PF_R | PF_X, core_bytes(core_pages)))
        .segment(SegSpec::new(shim_va, PF_R | PF_X, vec![version; 0x800]))
        .segment(SegSpec::new(data_va, PF_R | PF_W, vec![0; 0x40]).memsz(0x2000))
        .reloc_relative(data_va + 8, shim_va as i64)
        .symbol("capsr_entry", shim_va + 0x10)
        .build_id(&[version; 20])
        .section(".capsr_core", core_va, (core_pages * PAGE_USIZE) as u64);
    if let Some(off) = extra_reloc {
        b.reloc_relative(off, 0);
    }
    b.build()
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, bytes).unwrap();
    p
}

fn spec(name: &str, path: &Path) -> ImageSpec {
    ImageSpec {
        name: name.into(),
        path: path.to_path_buf(),
        layout_id: 1,
        epoch: 2,
    }
}

#[test]
fn two_versions_share_core_pages_once() {
    let d = tmp("dedup");
    let a = write(&d, "a.so", &image(22, 8, None));
    let b = write(&d, "b.so", &image(30, 8, None));
    let out = d.join("store");
    let st = pack(&out, &[spec("a", &a), spec("b", &b)]).unwrap();
    let m = Manifest::load(&out).unwrap();
    let r = StoreReader::open(&out, m.store.pages).unwrap();
    assert_eq!(r.verify_all().unwrap(), m.store.root);

    let core_ext = |img: &str| {
        let i = m.image(img).unwrap();
        let s = i.segments.iter().find(|s| s.vaddr == 0x1000).unwrap();
        assert_eq!(s.kind, SegmentKind::Shared);
        s.extents.clone()
    };
    // The 8 core pages coalesce into one extent and map to the same store pages.
    assert_eq!(core_ext("a").len(), 1);
    assert_eq!(core_ext("a")[0].npages, 8);
    assert_eq!(core_ext("a"), core_ext("b"));
    // Data segment is private, without extents.
    for img in ["a", "b"] {
        let i = m.image(img).unwrap();
        let ds = i.segments.iter().find(|s| s.flags & PF_W != 0).unwrap();
        assert_eq!(ds.kind, SegmentKind::Private);
        assert!(ds.extents.is_empty());
        assert_eq!(i.relocs.len(), 1);
        assert_eq!(i.layout_id, 1);
        assert_eq!(i.build_id.len(), 40);
    }
    assert!(st.per_image[1].new_unique_pages < st.per_image[0].new_unique_pages);
    // Eligible: 2 x (8 core + 1 shim + 1 meta); unique: 8 core + 2 shim + 2
    // meta; referenced more than once: the 8 core pages, twice each.
    assert_eq!((st.total_pages, st.unique_pages, st.shared_pages), (20, 12, 16));
    assert!(st.dedup_ratio > 1.0);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn relocated_readonly_page_is_private() {
    let d = tmp("relocpage");
    // Relocation into the shim text page (a text relocation): that page must
    // be private, the core stays shared.
    let shim_va = 0x1000 + 4 * 0x1000;
    let a = write(&d, "a.so", &image(22, 4, Some(shim_va + 0x100)));
    let out = d.join("store");
    let st = pack(&out, &[spec("a", &a)]).unwrap();
    let m = Manifest::load(&out).unwrap();
    let i = m.image("a").unwrap();
    let shim = i.segments.iter().find(|s| s.vaddr == shim_va).unwrap();
    assert_eq!(shim.kind, SegmentKind::Shared);
    assert!(shim.extents.is_empty());
    assert_eq!(shim.private_runs.len(), 1);
    assert_eq!(shim.private_runs[0].va_page, shim_va / 4096);
    assert_eq!(i.relocs.len(), 2);
    assert!(st.private_pages >= 2);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn relocation_in_core_is_refused() {
    let d = tmp("reloccore");
    let a = write(&d, "a.so", &image(22, 4, Some(0x1000 + 0x2ff8)));
    let err = pack(&d.join("store"), &[spec("a", &a)]).unwrap_err();
    assert!(matches!(err, Error::RelocInCore { .. }), "{err}");
    assert!(err.to_string().contains("refusing to share core pages"));
    // Straddling the core end also counts.
    let a = write(&d, "b.so", &image(22, 4, Some(0x1000 + 0x4000 - 4)));
    assert!(matches!(
        pack(&d.join("store2"), &[spec("b", &a)]),
        Err(Error::RelocInCore { .. })
    ));
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn unsupported_relocations_and_missing_build_id_are_refused() {
    let d = tmp("unsupported");
    // R_X86_64_64 against symbol 1 in the data segment.
    let mut b = ElfBuilder::new();
    b.segment(SegSpec::new(0x1000, PF_R | PF_X, vec![0x90; 64]))
        .segment(SegSpec::new(0x2000, PF_R | PF_W, vec![0; 64]))
        .reloc_raw(0x2000, (1 << 32) | 1, 0)
        .symbol("capsr_entry", 0x1000)
        .build_id(&[1; 20]);
    let p = write(&d, "abs.so", &b.build());
    let e = pack(&d.join("s"), &[spec("a", &p)]).unwrap_err();
    assert!(matches!(e, Error::Unsupported(_)), "{e}");
    // DT_TEXTREL.
    let mut b = ElfBuilder::new();
    b.segment(SegSpec::new(0x1000, PF_R | PF_X, vec![0x90; 64]))
        .symbol("capsr_entry", 0x1000)
        .build_id(&[1; 20])
        .dynamic(capsr_common::elf::DT_TEXTREL, 0);
    let p = write(&d, "textrel.so", &b.build());
    assert!(matches!(
        pack(&d.join("s"), &[spec("a", &p)]),
        Err(Error::Unsupported(_))
    ));
    // No build-id note.
    let mut b = ElfBuilder::new();
    b.segment(SegSpec::new(0x1000, PF_R | PF_X, vec![0x90; 64]))
        .symbol("capsr_entry", 0x1000);
    let p = write(&d, "noid.so", &b.build());
    let e = pack(&d.join("s"), &[spec("a", &p)]).unwrap_err();
    assert!(e.to_string().contains("NT_GNU_BUILD_ID"), "{e}");
    assert!(
        !d.join("s").join("store.pages.tmp").exists(),
        "temporary files are removed on error"
    );
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn relr_addends_are_read_in_place() {
    let d = tmp("relr");
    let mut data = vec![0u8; 64];
    data[16..24].copy_from_slice(&0x1234u64.to_le_bytes());
    let mut b = ElfBuilder::new();
    b.segment(SegSpec::new(0x1000, PF_R | PF_X, vec![0x90; 64]))
        .segment(SegSpec::new(0x2000, PF_R | PF_W, data))
        .relr(vec![0x2010])
        .symbol("capsr_entry", 0x1000)
        .build_id(&[2; 20]);
    let p = write(&d, "relr.so", &b.build());
    let out = d.join("s");
    pack(&out, &[spec("a", &p)]).unwrap();
    let m = Manifest::load(&out).unwrap();
    assert_eq!(m.image("a").unwrap().relocs, vec![(0x2010, 0x1234)]);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn spec_parsing() {
    let s = ImageSpec::parse("v22=/a/b.so,layout_id=3,epoch=9").unwrap();
    assert_eq!((s.name.as_str(), s.layout_id, s.epoch), ("v22", 3, 9));
    assert!(ImageSpec::parse("noequals").is_err());
    assert!(ImageSpec::parse("bad/name=/x").is_err());
    assert!(ImageSpec::parse("a=").is_err());
    assert!(ImageSpec::parse("a=/x,layout_id=-1").is_err());
    assert!(ImageSpec::parse("a=/x,colour=1").is_err());
    assert!(pack(Path::new("/nonexistent/x"), &[]).is_err());
}

#[test]
fn hostile_inputs_fail_cleanly() {
    let d = tmp("hostile");
    let good = image(22, 2, None);
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", vec![]),
        ("truncated", good[..100].to_vec()),
        ("not-elf", vec![0x55; 8192]),
    ];
    for (n, bytes) in cases {
        let p = write(&d, n, &bytes);
        assert!(pack(&d.join("s"), &[spec("x", &p)]).is_err(), "{n}");
    }
    fs::remove_dir_all(&d).unwrap();
}

fn rt_build() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rt/build")
}

#[test]
fn real_runtime_images() {
    let dir = rt_build();
    let (a, b) = (dir.join("rt_v22.so"), dir.join("rt_v30.so"));
    if !a.exists() || !b.exists() {
        eprintln!("SKIP real_runtime_images: run rt/build.sh 22 30 first");
        return;
    }
    let d = tmp("real");
    let out = d.join("store");
    let st = pack(&out, &[spec("v22", &a), spec("v30", &b)]).unwrap();
    let m = Manifest::load(&out).unwrap();
    let core22 = m.image("v22").unwrap().core.unwrap();
    let core30 = m.image("v30").unwrap().core.unwrap();
    assert_eq!(core22, core30);
    let ext = |n: &str| {
        let i = m.image(n).unwrap();
        i.segments
            .iter()
            .find(|s| s.vaddr == core22.vaddr)
            .unwrap()
            .extents
            .clone()
    };
    assert_eq!(
        ext("v22"),
        ext("v30"),
        "core extents must map the same store pages"
    );
    assert_eq!(ext("v22").len(), 1, "core pages coalesce into one extent");
    assert_eq!(ext("v22")[0].npages, core22.size / 4096);
    // Shim text differs.
    let shim = |n: &str| {
        let i = m.image(n).unwrap();
        i.segments
            .iter()
            .find(|s| s.vaddr == core22.vaddr + core22.size)
            .unwrap()
            .extents
            .clone()
    };
    assert_ne!(shim("v22")[0].store_page, shim("v30")[0].store_page);
    for n in ["v22", "v30"] {
        let i = m.image(n).unwrap();
        assert!(!i.relocs.is_empty());
        assert!(i
            .segments
            .iter()
            .filter(|s| s.flags & PF_W != 0)
            .all(|s| s.kind == SegmentKind::Private));
    }
    eprintln!("real images: {}", serde_json::to_string(&st).unwrap());
    fs::remove_dir_all(&d).unwrap();
}

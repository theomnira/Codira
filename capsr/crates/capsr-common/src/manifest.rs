//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: `manifest.json` schema (format version 1, SPEC S10.4): images, segments, coalesced extents, private runs, relocations, Merkle roots, and its structural validation.
//!
//! A manifest never lists pages one by one: shared pages are described by
//! coalesced extents `{va_page, store_page, npages}`, private pages by runs
//! `[va_page, npages]`. All numbers are u64 JSON integers.

use std::{fs, path::Path};

use serde::{Deserialize, Serialize};

use crate::{
    consts::{
        ARCH_NAME, HASH_ALGORITHM, LEAVES_PER_NODE, MANIFEST_FILE, MANIFEST_FORMAT, MANIFEST_VERSION,
        PAGE_SIZE,
    },
    error::{Error, Result},
    hash::{manifest_digest, Hash32},
    num::{add, mul, page_of, pages_spanned},
};

/// Top-level manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: String,
    pub format_version: u64,
    pub hash_alg: String,
    pub page_size: u64,
    pub node_pages: u64,
    pub arch: String,
    pub store: StoreInfo,
    pub images: Vec<Image>,
}

/// Describes `store.pages` / `store.hashes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreInfo {
    /// Number of unique pages.
    pub pages: u64,
    /// Merkle root over the store pages in store order.
    pub root: Hash32,
}

/// One runtime image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub name: String,
    /// Absolute path of the original .so (the private-fallback source).
    pub path: String,
    pub file_size: u64,
    /// Lowercase hex GNU build-id.
    pub build_id: String,
    pub layout_id: u64,
    pub epoch: u64,
    /// Reference for page garbage collection (always true in revision 1).
    pub pinned: bool,
    pub entry: Entry,
    /// Bytes of VA to reserve (page aligned).
    pub span: u64,
    /// The immutable core section, `null` when the image has none.
    pub core: Option<CoreRange>,
    /// Merkle root over the canonical file pages of all `PT_LOAD`s, in order.
    pub merkle_root: Hash32,
    pub segments: Vec<Segment>,
    /// `[r_offset, r_addend]` of every `R_X86_64_RELATIVE` relocation in
    /// file order. The addend is stored as its u64 two's-complement bit
    /// pattern; the loader writes `base + addend` (wrapping).
    pub relocs: Vec<(u64, u64)>,
}

/// Entry symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub symbol: String,
    /// Image-relative vaddr.
    pub vaddr: u64,
}

/// Core section range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreRange {
    pub vaddr: u64,
    pub size: u64,
}

/// Sharing kind of a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SegmentKind {
    /// Non-writable; pages come from the store except `private_runs`.
    Shared,
    /// Writable; mapped privately from the file.
    Private,
}

/// One `PT_LOAD`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub vaddr: u64,
    pub memsz: u64,
    pub filesz: u64,
    pub file_offset: u64,
    /// ELF `p_flags` (`PF_R` = 4, `PF_W` = 2, `PF_X` = 1).
    pub flags: u32,
    pub kind: SegmentKind,
    pub extents: Vec<Extent>,
    /// File-backed pages of the segment that are not in an extent.
    pub private_runs: Vec<PageRun>,
}

/// Coalesced run of shared pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extent {
    pub va_page: u64,
    pub store_page: u64,
    pub npages: u64,
}

/// Coalesced run of private pages, serialized as `[va_page, npages]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "(u64, u64)", into = "(u64, u64)")]
pub struct PageRun {
    pub va_page: u64,
    pub npages: u64,
}

impl From<(u64, u64)> for PageRun {
    fn from((va_page, npages): (u64, u64)) -> Self {
        PageRun { va_page, npages }
    }
}

impl From<PageRun> for (u64, u64) {
    fn from(r: PageRun) -> Self {
        (r.va_page, r.npages)
    }
}

impl Manifest {
    /// Empty manifest for a store.
    pub fn new(store: StoreInfo) -> Self {
        Manifest {
            format: MANIFEST_FORMAT.into(),
            format_version: MANIFEST_VERSION,
            hash_alg: HASH_ALGORITHM.into(),
            page_size: PAGE_SIZE,
            node_pages: LEAVES_PER_NODE,
            arch: ARCH_NAME.into(),
            store,
            images: Vec::new(),
        }
    }

    /// Parses and validates manifest bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let m: Manifest = serde_json::from_slice(bytes)?;
        m.validate()?;
        Ok(m)
    }

    /// Reads and validates `dir/manifest.json`; also returns its digest
    /// `BLAKE3(0x03 || bytes)`.
    pub fn load_with_digest(dir: &Path) -> Result<(Self, Hash32)> {
        let p = dir.join(MANIFEST_FILE);
        let bytes = fs::read(&p).map_err(|e| Error::io(format!("read {}", p.display()), e))?;
        Ok((Self::from_bytes(&bytes)?, manifest_digest(&bytes)))
    }

    /// Reads and validates `dir/manifest.json`.
    pub fn load(dir: &Path) -> Result<Self> {
        Ok(Self::load_with_digest(dir)?.0)
    }

    /// Image by name.
    pub fn image(&self, name: &str) -> Option<&Image> {
        self.images.iter().find(|i| i.name == name)
    }

    /// Structural validation with checked arithmetic. A manifest that passes
    /// never makes the loader map outside the store or outside the image.
    pub fn validate(&self) -> Result<()> {
        let bad = |m: String| Err(Error::BadManifest(m));
        if self.format != MANIFEST_FORMAT || self.format_version != MANIFEST_VERSION {
            return bad(format!(
                "format {:?} version {}",
                self.format, self.format_version
            ));
        }
        if self.hash_alg != HASH_ALGORITHM {
            return bad(format!("unsupported hash_alg {:?}", self.hash_alg));
        }
        if self.page_size != PAGE_SIZE || self.node_pages != LEAVES_PER_NODE {
            return bad(format!(
                "page_size {} node_pages {}",
                self.page_size, self.node_pages
            ));
        }
        if self.arch != ARCH_NAME {
            return bad(format!("arch {:?} (this build handles {ARCH_NAME})", self.arch));
        }
        mul(self.store.pages, PAGE_SIZE, "store size")?;
        let mut names = std::collections::HashSet::new();
        for img in &self.images {
            if !valid_name(&img.name) || !names.insert(img.name.as_str()) {
                return bad(format!("bad or duplicate image name {:?}", img.name));
            }
            img.validate(self.store.pages)?;
        }
        Ok(())
    }
}

impl Image {
    fn validate(&self, store_pages: u64) -> Result<()> {
        let bad = |m: String| Err(Error::BadManifest(format!("image {}: {m}", self.name)));
        if self.span == 0 || !self.span.is_multiple_of(PAGE_SIZE) {
            return bad(format!("span {:#x}", self.span));
        }
        let span_pages = self.span / PAGE_SIZE;
        if self.entry.vaddr >= self.span {
            return bad(format!("entry vaddr {:#x} outside span", self.entry.vaddr));
        }
        if let Some(c) = self.core {
            if add(c.vaddr, c.size, "core range")? > self.span {
                return bad("core range outside span".into());
            }
        }
        crate::hash::from_hex(&self.build_id)?;
        let mut prev_end_page = 0u64;
        let mut shared_pages: Vec<(u64, u64)> = Vec::new();
        for (i, s) in self.segments.iter().enumerate() {
            if s.filesz > s.memsz {
                return bad(format!("segment {i}: filesz > memsz"));
            }
            add(s.file_offset, s.filesz, "segment file range")?;
            let first = page_of(s.vaddr);
            let mem_pages = pages_spanned(s.vaddr, s.memsz, "segment pages")?;
            let file_pages = pages_spanned(s.vaddr, s.filesz, "segment file pages")?;
            let end_page = add(first, mem_pages, "segment end page")?;
            if end_page > span_pages {
                return bad(format!("segment {i} ends past span"));
            }
            if i > 0 && first < prev_end_page {
                return bad(format!("segment {i} overlaps or precedes the previous segment"));
            }
            prev_end_page = end_page;
            let writable = s.flags & crate::elf::PF_W != 0;
            match (s.kind, writable) {
                (SegmentKind::Shared, true) => return bad(format!("writable segment {i} marked shared")),
                (SegmentKind::Private, false) => return bad(format!("read-only segment {i} marked private")),
                _ => {}
            }
            if s.kind == SegmentKind::Private && !s.extents.is_empty() {
                return bad(format!("private segment {i} carries extents"));
            }
            for w in s.extents.windows(2) {
                if w[1].va_page <= w[0].va_page {
                    return bad(format!("segment {i}: extents not sorted by va_page"));
                }
            }
            // Extents and private runs must tile the file pages exactly once.
            let mut runs: Vec<(u64, u64)> = s
                .extents
                .iter()
                .map(|e| (e.va_page, e.npages))
                .chain(s.private_runs.iter().map(|r| (r.va_page, r.npages)))
                .collect();
            runs.sort_unstable();
            let mut cursor = first;
            for (va, n) in &runs {
                if *n == 0 || *va != cursor {
                    return bad(format!(
                        "segment {i}: extents/private runs do not tile its pages at {va:#x}"
                    ));
                }
                cursor = add(cursor, *n, "run end")?;
            }
            if cursor != add(first, file_pages, "file end page")? {
                return bad(format!(
                    "segment {i}: runs cover {} of {file_pages} file pages",
                    cursor - first
                ));
            }
            for e in &s.extents {
                if add(e.store_page, e.npages, "extent")? > store_pages {
                    return bad(format!("extent at va_page {} points past the store", e.va_page));
                }
                shared_pages.push((e.va_page, e.npages));
            }
        }
        // No relocation may target a shared page.
        shared_pages.sort_unstable();
        for (off, _) in &self.relocs {
            let end = add(*off, 8, "reloc")?;
            if end > self.span {
                return bad(format!("relocation at {off:#x} outside span"));
            }
            for p in page_of(*off)..=page_of(end - 1) {
                let i = shared_pages.partition_point(|(va, _)| *va <= p);
                if i > 0 {
                    let (va, n) = shared_pages[i - 1];
                    if p < va + n {
                        return bad(format!("relocation at {off:#x} targets shared page {p:#x}"));
                    }
                }
            }
        }
        Ok(())
    }

    /// Total number of extents.
    pub fn extent_count(&self) -> u64 {
        self.segments.iter().map(|s| s.extents.len() as u64).sum()
    }
}

/// Image names: 1..=64 chars of `[A-Za-z0-9_.-]`.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

/// Appends a page to a coalescing extent list.
pub fn push_extent(v: &mut Vec<Extent>, va_page: u64, store_page: u64) {
    if let Some(last) = v.last_mut() {
        if last.va_page.checked_add(last.npages) == Some(va_page)
            && last.store_page.checked_add(last.npages) == Some(store_page)
        {
            last.npages += 1;
            return;
        }
    }
    v.push(Extent {
        va_page,
        store_page,
        npages: 1,
    });
}

/// Appends a page to a coalescing run list.
pub fn push_run(v: &mut Vec<PageRun>, va_page: u64) {
    if let Some(last) = v.last_mut() {
        if last.va_page.checked_add(last.npages) == Some(va_page) {
            last.npages += 1;
            return;
        }
    }
    v.push(PageRun { va_page, npages: 1 });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extents_coalesce() {
        let mut v = Vec::new();
        for (va, sp) in [(1, 10), (2, 11), (3, 12), (5, 13), (6, 3)] {
            push_extent(&mut v, va, sp);
        }
        assert_eq!(
            v,
            vec![
                Extent {
                    va_page: 1,
                    store_page: 10,
                    npages: 3
                },
                Extent {
                    va_page: 5,
                    store_page: 13,
                    npages: 1
                },
                Extent {
                    va_page: 6,
                    store_page: 3,
                    npages: 1
                },
            ]
        );
        let mut r = Vec::new();
        for va in [4, 5, 9] {
            push_run(&mut r, va);
        }
        assert_eq!(
            r,
            vec![
                PageRun {
                    va_page: 4,
                    npages: 2
                },
                PageRun {
                    va_page: 9,
                    npages: 1
                }
            ]
        );
    }

    fn sample() -> Manifest {
        let mut m = Manifest::new(StoreInfo {
            pages: 4,
            root: Hash32::default(),
        });
        m.images.push(Image {
            name: "a".into(),
            path: "/x/a.so".into(),
            file_size: 0x3000,
            build_id: "abcd".into(),
            layout_id: 1,
            epoch: 0,
            pinned: true,
            entry: Entry {
                symbol: "capsr_entry".into(),
                vaddr: 0x1000,
            },
            span: 0x3000,
            core: Some(CoreRange {
                vaddr: 0,
                size: 0x2000,
            }),
            merkle_root: Hash32::default(),
            segments: vec![
                Segment {
                    vaddr: 0,
                    memsz: 0x2000,
                    filesz: 0x2000,
                    file_offset: 0,
                    flags: 5,
                    kind: SegmentKind::Shared,
                    extents: vec![Extent {
                        va_page: 0,
                        store_page: 0,
                        npages: 2,
                    }],
                    private_runs: vec![],
                },
                Segment {
                    vaddr: 0x2000,
                    memsz: 0x1000,
                    filesz: 0x10,
                    file_offset: 0x2000,
                    flags: 6,
                    kind: SegmentKind::Private,
                    extents: vec![],
                    private_runs: vec![PageRun {
                        va_page: 2,
                        npages: 1,
                    }],
                },
            ],
            relocs: vec![(0x2000, 16)],
        });
        m
    }

    #[test]
    fn json_shape_matches_spec() {
        let v: serde_json::Value = serde_json::to_value(sample()).unwrap();
        assert_eq!(v["format_version"], 1);
        assert_eq!(v["hash_alg"], "blake3-256");
        assert_eq!(v["node_pages"], 512);
        assert_eq!(v["images"][0]["entry"]["symbol"], "capsr_entry");
        assert_eq!(
            v["images"][0]["segments"][1]["private_runs"][0],
            serde_json::json!([2, 1])
        );
        assert_eq!(v["images"][0]["relocs"][0], serde_json::json!([0x2000, 16]));
        assert_eq!(v["images"][0]["core"]["size"], 0x2000);
        let mut m = sample();
        m.images[0].core = None;
        let v: serde_json::Value = serde_json::to_value(m).unwrap();
        assert!(v["images"][0]["core"].is_null());
    }

    #[test]
    fn validate_accepts_good_and_rejects_bad() {
        type Mutation = Box<dyn Fn(&mut Manifest)>;
        let m = sample();
        m.validate().unwrap();
        let text = serde_json::to_string(&m).unwrap();
        assert_eq!(Manifest::from_bytes(text.as_bytes()).unwrap(), m);
        // Unknown fields are ignored; missing required fields are errors.
        let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
        v["future_field"] = serde_json::json!(1);
        Manifest::from_bytes(v.to_string().as_bytes()).unwrap();
        v.as_object_mut().unwrap().remove("store");
        assert!(Manifest::from_bytes(v.to_string().as_bytes()).is_err());
        assert!(Manifest::from_bytes(b"{").is_err());
        assert!(Manifest::from_bytes(text.replace("blake3-256", "md5").as_bytes()).is_err());
        assert!(Manifest::from_bytes(text.replace("\"pages\":4", "\"pages\":-4").as_bytes()).is_err());
        assert!(Manifest::from_bytes(
            text.replace("\"pages\":4", "\"pages\":18446744073709551616")
                .as_bytes()
        )
        .is_err());

        let cases: Vec<(&str, Mutation)> = vec![
            (
                "extent past store",
                Box::new(|m| m.images[0].segments[0].extents[0].store_page = 3),
            ),
            (
                "gap in tiling",
                Box::new(|m| m.images[0].segments[0].extents[0].npages = 1),
            ),
            (
                "store_page overflow",
                Box::new(|m| m.images[0].segments[0].extents[0].store_page = u64::MAX),
            ),
            (
                "writable shared",
                Box::new(|m| m.images[0].segments[1].kind = SegmentKind::Shared),
            ),
            (
                "missing private run",
                Box::new(|m| m.images[0].segments[1].private_runs.clear()),
            ),
            (
                "reloc overflow",
                Box::new(|m| m.images[0].relocs[0].0 = u64::MAX - 3),
            ),
            (
                "reloc in shared page",
                Box::new(|m| m.images[0].relocs[0].0 = 0x1ff8),
            ),
            ("duplicate name", Box::new(|m| m.images.push(m.images[0].clone()))),
            ("path name", Box::new(|m| m.images[0].name = "../etc".into())),
            ("bad build id", Box::new(|m| m.images[0].build_id = "xyz".into())),
            ("span unaligned", Box::new(|m| m.images[0].span = 0x3001)),
            ("format version", Box::new(|m| m.format_version = 2)),
        ];
        for (why, f) in cases {
            let mut b = sample();
            f(&mut b);
            assert!(b.validate().is_err(), "accepted: {why}");
        }
    }
}

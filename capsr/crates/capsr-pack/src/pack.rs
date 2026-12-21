//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Streaming packer core: canonicalizes `PT_LOAD` pages in 2 MiB blocks, deduplicates share-eligible pages into the store and emits a manifest of coalesced extents.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

use capsr_common::{
    canon::{plan_image, ImagePlan},
    consts::{
        ENTRY_SYMBOL, MANIFEST_FILE, PAGE_SIZE, PAGE_USIZE, READ_BLOCK, STORE_HASHES_FILE, STORE_PAGES_FILE,
    },
    elf::FileSource,
    error::{Error, Result},
    hash::{leaf_hash, to_hex},
    manifest::{
        push_extent, push_run, valid_name, CoreRange, Entry, Image, Manifest, Segment, SegmentKind, StoreInfo,
    },
    merkle::MerkleBuilder,
    num::{page_of, to_usize},
    rss::peak_rss_kib,
    store::{commit_store, StoreWriter},
};
use serde::Serialize;

/// One `--image NAME=PATH[,layout_id=N][,epoch=N]` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSpec {
    pub name: String,
    pub path: PathBuf,
    pub layout_id: u64,
    pub epoch: u64,
}

impl ImageSpec {
    /// Parses `NAME=PATH[,layout_id=N][,epoch=N]`.
    pub fn parse(s: &str) -> Result<Self> {
        let (name, rest) = s.split_once('=').ok_or_else(|| {
            Error::Usage(format!(
                "--image {s:?}: expected NAME=PATH[,layout_id=N][,epoch=N]"
            ))
        })?;
        if !valid_name(name) {
            return Err(Error::Usage(format!(
                "--image: invalid name {name:?} (use [A-Za-z0-9_.-], <= 64 chars)"
            )));
        }
        let mut parts = rest.split(',');
        let path = parts.next().unwrap_or_default();
        if path.is_empty() {
            return Err(Error::Usage(format!("--image {s:?}: empty path")));
        }
        let mut spec = ImageSpec {
            name: name.to_string(),
            path: PathBuf::from(path),
            layout_id: 0,
            epoch: 0,
        };
        for kv in parts {
            let (k, v) = kv
                .split_once('=')
                .ok_or_else(|| Error::Usage(format!("--image: bad option {kv:?}")))?;
            let n: u64 = v
                .parse()
                .map_err(|e| Error::Usage(format!("--image: {k} must be a u64, got {v:?}: {e}")))?;
            match k {
                "layout_id" => spec.layout_id = n,
                "epoch" => spec.epoch = n,
                _ => return Err(Error::Usage(format!("--image: unknown option {k:?}"))),
            }
        }
        Ok(spec)
    }
}

/// Per-image statistics.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ImageStats {
    pub name: String,
    /// File-backed `PT_LOAD` pages (shared-eligible + private).
    pub file_pages: u64,
    /// Shared-eligible pages (each maps to a store page).
    pub eligible_pages: u64,
    pub private_pages: u64,
    pub new_unique_pages: u64,
    pub extents: u64,
    pub private_runs: u64,
    pub relocs: u64,
}

/// Packer statistics (printed as JSON; the first seven fields are the ones
/// SPEC S10.5 defines).
#[derive(Debug, Clone, Default, Serialize)]
pub struct Stats {
    /// Shared-eligible pages over all images.
    pub total_pages: u64,
    /// Pages in the store after deduplication.
    pub unique_pages: u64,
    /// Shared-eligible pages whose store page is referenced by more than one
    /// image page.
    pub shared_pages: u64,
    /// `total_pages / unique_pages`.
    pub dedup_ratio: f64,
    /// Coalesced extents over all images.
    pub extents: u64,
    pub peak_rss_kib: u64,
    pub elapsed_ms: u64,
    pub images: u64,
    /// File-backed pages over all images (shared-eligible + private).
    pub file_pages: u64,
    /// Pages that stay private (writable, relocated, segment overlap).
    pub private_pages: u64,
    pub store_bytes: u64,
    pub manifest_bytes: u64,
    pub bytes_read: u64,
    pub per_image: Vec<ImageStats>,
}

/// Packs `specs` into `out` and returns the statistics. On error no partial
/// temporary files are left behind and an existing store in `out` is kept.
pub fn pack(out: &Path, specs: &[ImageSpec]) -> Result<Stats> {
    let r = pack_inner(out, specs);
    if r.is_err() {
        for f in [STORE_PAGES_FILE, STORE_HASHES_FILE, MANIFEST_FILE] {
            let _ = fs::remove_file(out.join(format!("{f}.tmp")));
        }
    }
    r
}

struct Packer {
    store: StoreWriter,
    /// References per store page (4 bytes per unique page).
    refs: Vec<u32>,
    block: Vec<u8>,
    bytes_read: u64,
}

fn pack_inner(out: &Path, specs: &[ImageSpec]) -> Result<Stats> {
    let t0 = Instant::now();
    if specs.is_empty() {
        return Err(Error::Usage("at least one --image is required".into()));
    }
    let mut seen = std::collections::HashSet::new();
    for s in specs {
        if !seen.insert(s.name.as_str()) {
            return Err(Error::Usage(format!("duplicate image name {:?}", s.name)));
        }
    }
    let mut p = Packer {
        store: StoreWriter::create(out)?,
        refs: Vec::new(),
        block: vec![0u8; READ_BLOCK as usize],
        bytes_read: 0,
    };
    let mut images = Vec::with_capacity(specs.len());
    let mut stats = Stats::default();
    for spec in specs {
        let (img, is) = p.pack_one(spec)?;
        stats.total_pages += is.eligible_pages;
        stats.file_pages += is.file_pages;
        stats.private_pages += is.private_pages;
        stats.extents += is.extents;
        stats.per_image.push(is);
        images.push(img);
    }
    let Packer {
        store,
        refs,
        bytes_read,
        ..
    } = p;
    let (unique, root) = store.finish()?;
    let mut manifest = Manifest::new(StoreInfo { pages: unique, root });
    manifest.images = images;
    manifest.validate()?;
    let text = serde_json::to_string_pretty(&manifest)?;
    let tmp = out.join(format!("{MANIFEST_FILE}.tmp"));
    fs::write(&tmp, text.as_bytes()).map_err(|e| Error::io(format!("write {}", tmp.display()), e))?;
    commit_store(out)?;
    fs::rename(&tmp, out.join(MANIFEST_FILE)).map_err(|e| Error::io("rename manifest", e))?;

    stats.images = specs.len() as u64;
    stats.unique_pages = unique;
    stats.shared_pages = refs.iter().filter(|&&r| r > 1).map(|&r| u64::from(r)).sum();
    stats.dedup_ratio = if unique == 0 {
        0.0
    } else {
        stats.total_pages as f64 / unique as f64
    };
    stats.store_bytes = unique * PAGE_SIZE;
    stats.manifest_bytes = text.len() as u64;
    stats.bytes_read = bytes_read;
    stats.peak_rss_kib = peak_rss_kib().unwrap_or(0);
    stats.elapsed_ms = t0.elapsed().as_millis() as u64;
    Ok(stats)
}

impl Packer {
    fn pack_one(&mut self, spec: &ImageSpec) -> Result<(Image, ImageStats)> {
        let abs = fs::canonicalize(&spec.path)
            .map_err(|e| Error::io(format!("resolve {}", spec.path.display()), e))?;
        let path_str = abs
            .to_str()
            .ok_or_else(|| Error::Usage(format!("non-UTF-8 path {}", abs.display())))?;
        let src = FileSource::open(path_str)?;
        let plan = plan_image(&src).map_err(|e| with_image(&spec.name, e))?;
        check_core_shared(&spec.name, &plan)?;
        let entry = plan.entry.ok_or_else(|| {
            Error::BadElf(format!(
                "image {}: no defined dynamic symbol {ENTRY_SYMBOL}",
                spec.name
            ))
        })?;
        let build_id = plan
            .build_id
            .as_deref()
            .ok_or_else(|| Error::BadElf(format!("image {}: no NT_GNU_BUILD_ID note", spec.name)))?;

        let mut st = ImageStats {
            name: spec.name.clone(),
            relocs: plan.relocs.len() as u64,
            ..Default::default()
        };
        let mut merkle = MerkleBuilder::new();
        let mut segments = Vec::with_capacity(plan.segments.len());
        let block_pages = (self.block.len() / PAGE_USIZE) as u64;
        for seg in &plan.segments {
            let writable = seg.writable();
            let mut extents = Vec::new();
            let mut runs = Vec::new();
            let mut rel = 0u64;
            while rel < seg.file_pages {
                let n = (seg.file_pages - rel).min(block_pages);
                let buf = &mut self.block[..to_usize(n * PAGE_SIZE, "block")?];
                seg.read_canonical(&src, rel, buf)?;
                self.bytes_read += n * PAGE_SIZE;
                for (i, page) in buf.chunks_exact(PAGE_USIZE).enumerate() {
                    let va_page = seg.first_page + rel + i as u64;
                    let h = leaf_hash(page);
                    merkle.push_leaf(h);
                    st.file_pages += 1;
                    if seg.private_reason(va_page).is_some() {
                        push_run(&mut runs, va_page);
                        st.private_pages += 1;
                    } else {
                        let (sp, new) = self.store.insert(page, h)?;
                        if new {
                            self.refs.push(1);
                        } else if let Some(r) = self.refs.get_mut(to_usize(sp, "store page")?) {
                            *r = r.saturating_add(1);
                        }
                        push_extent(&mut extents, va_page, sp);
                        st.eligible_pages += 1;
                        st.new_unique_pages += u64::from(new);
                    }
                }
                rel += n;
            }
            st.extents += extents.len() as u64;
            st.private_runs += runs.len() as u64;
            segments.push(Segment {
                vaddr: seg.phdr.vaddr,
                memsz: seg.phdr.memsz,
                filesz: seg.phdr.filesz,
                file_offset: seg.phdr.offset,
                flags: seg.phdr.flags,
                kind: if writable {
                    SegmentKind::Private
                } else {
                    SegmentKind::Shared
                },
                extents,
                private_runs: runs,
            });
        }
        // Addends are stored as their u64 bit pattern (SPEC S10.4).
        let relocs = plan
            .relocs
            .iter()
            .map(|r| (r.offset, r.addend.unwrap_or(0) as u64))
            .collect();
        let img = Image {
            name: spec.name.clone(),
            path: path_str.to_string(),
            file_size: plan.elf.file_size,
            build_id: to_hex(build_id),
            layout_id: spec.layout_id,
            epoch: spec.epoch,
            pinned: true,
            entry: Entry {
                symbol: ENTRY_SYMBOL.into(),
                vaddr: entry.value,
            },
            span: plan.span,
            core: plan.core.map(|(start, end)| CoreRange {
                vaddr: start,
                size: end - start,
            }),
            merkle_root: merkle.finish(),
            segments,
            relocs,
        };
        Ok((img, st))
    }
}

fn with_image(name: &str, e: Error) -> Error {
    match e {
        Error::BadElf(m) => Error::BadElf(format!("image {name}: {m}")),
        Error::Unsupported(m) => Error::Unsupported(format!("image {name}: {m}")),
        other => other,
    }
}

/// Every page of the core section must be share-eligible.
fn check_core_shared(name: &str, plan: &ImagePlan) -> Result<()> {
    let Some((cs, ce)) = plan.core else { return Ok(()) };
    for seg in &plan.segments {
        let seg_end = seg.phdr.vaddr + seg.phdr.memsz;
        if ce <= seg.phdr.vaddr || cs >= seg_end {
            continue;
        }
        if ce > seg.phdr.vaddr + seg.phdr.filesz {
            return Err(Error::BadElf(format!(
                "image {name}: core section extends past its segment's file bytes"
            )));
        }
        for p in page_of(cs)..=page_of(ce - 1) {
            if let Some(r) = seg.private_reason(p) {
                return Err(Error::Usage(format!(
                    "image {name}: refusing to pack: core page {p:#x} would be private ({r:?})"
                )));
            }
        }
    }
    Ok(())
}

//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Content-addressed page store: streaming writer with an in-memory dedup index (32-byte hash -> page number) and a bounds-checked reader/verifier.
//!
//! On disk: `store.pages` is the concatenation of unique 4 KiB pages,
//! `store.hashes` holds the 32-byte leaf hash of page i at offset 32 * i.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufWriter, Write},
    os::unix::fs::FileExt,
    path::Path,
};

use crate::{
    consts::{HASH_LEN, PAGE_SIZE, PAGE_USIZE, STORE_HASHES_FILE, STORE_PAGES_FILE},
    error::{Error, Result},
    hash::{leaf_hash, Hash32},
    merkle::MerkleBuilder,
    num::mul,
};

/// Streaming store writer. Memory is O(unique pages): one 32-byte key and
/// one u64 per unique page in the dedup index.
#[derive(Debug)]
pub struct StoreWriter {
    pages: BufWriter<File>,
    hashes: BufWriter<File>,
    index: HashMap<Hash32, u64>,
    merkle: MerkleBuilder,
    count: u64,
}

const TMP_SUFFIX: &str = ".tmp";

impl StoreWriter {
    /// Creates `dir` (if needed) and starts writing temporary store files;
    /// [`StoreWriter::finish`] renames them into place.
    pub fn create(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir).map_err(|e| Error::io(format!("create {}", dir.display()), e))?;
        let open = |name: &str| -> Result<BufWriter<File>> {
            let p = dir.join(format!("{name}{TMP_SUFFIX}"));
            let f = File::create(&p).map_err(|e| Error::io(format!("create {}", p.display()), e))?;
            Ok(BufWriter::with_capacity(1 << 20, f))
        };
        Ok(StoreWriter {
            pages: open(STORE_PAGES_FILE)?,
            hashes: open(STORE_HASHES_FILE)?,
            index: HashMap::new(),
            merkle: MerkleBuilder::new(),
            count: 0,
        })
    }

    /// Inserts a canonical page whose leaf hash is `h`. Returns the store
    /// page number and whether the page was new.
    pub fn insert(&mut self, page: &[u8], h: Hash32) -> Result<(u64, bool)> {
        if page.len() != PAGE_USIZE {
            return Err(Error::Usage("store pages are exactly 4096 bytes".into()));
        }
        if let Some(&n) = self.index.get(&h) {
            return Ok((n, false));
        }
        let n = self.count;
        self.pages
            .write_all(page)
            .map_err(|e| Error::io("write store.pages", e))?;
        self.hashes
            .write_all(&h.0)
            .map_err(|e| Error::io("write store.hashes", e))?;
        self.index.insert(h, n);
        self.merkle.push_leaf(h);
        self.count += 1;
        Ok((n, true))
    }

    /// Unique pages so far.
    pub fn pages(&self) -> u64 {
        self.count
    }

    /// Flushes and fsyncs the temporary files; returns (unique pages, store
    /// Merkle root). The files only replace a previous store when
    /// [`commit_store`] is called, so a caller can write the manifest first.
    pub fn finish(self) -> Result<(u64, Hash32)> {
        let StoreWriter {
            pages,
            hashes,
            merkle,
            count,
            ..
        } = self;
        for (w, name) in [(pages, STORE_PAGES_FILE), (hashes, STORE_HASHES_FILE)] {
            let f = w
                .into_inner()
                .map_err(|e| Error::io(format!("flush {name}"), e.into_error()))?;
            f.sync_all().map_err(|e| Error::io(format!("sync {name}"), e))?;
        }
        Ok((count, merkle.finish()))
    }
}

/// Renames the temporary store files written by [`StoreWriter`] into place.
pub fn commit_store(dir: &Path) -> Result<()> {
    for name in [STORE_PAGES_FILE, STORE_HASHES_FILE] {
        let tmp = dir.join(format!("{name}{TMP_SUFFIX}"));
        fs::rename(&tmp, dir.join(name)).map_err(|e| Error::io(format!("rename {}", tmp.display()), e))?;
    }
    Ok(())
}

/// Read-only view of a store directory.
#[derive(Debug)]
pub struct StoreReader {
    pages: File,
    hashes: File,
    count: u64,
}

impl StoreReader {
    /// Opens `dir/store.pages` and `dir/store.hashes` and checks that their
    /// sizes agree with each other and with `expected_pages`.
    pub fn open(dir: &Path, expected_pages: u64) -> Result<Self> {
        let open = |name: &str| -> Result<(File, u64)> {
            let p = dir.join(name);
            let f = File::open(&p).map_err(|e| Error::io(format!("open {}", p.display()), e))?;
            let len = f
                .metadata()
                .map_err(|e| Error::io(format!("stat {}", p.display()), e))?
                .len();
            Ok((f, len))
        };
        let (pages, plen) = open(STORE_PAGES_FILE)?;
        let (hashes, hlen) = open(STORE_HASHES_FILE)?;
        if plen % PAGE_SIZE != 0 || hlen % HASH_LEN as u64 != 0 || plen / PAGE_SIZE != hlen / HASH_LEN as u64
        {
            return Err(Error::BadManifest(format!(
                "store.pages ({plen} bytes) and store.hashes ({hlen} bytes) disagree"
            )));
        }
        let count = plen / PAGE_SIZE;
        if count != expected_pages {
            return Err(Error::BadManifest(format!(
                "store has {count} pages, manifest says {expected_pages}"
            )));
        }
        Ok(StoreReader { pages, hashes, count })
    }

    /// Number of pages.
    pub fn pages(&self) -> u64 {
        self.count
    }

    /// Reads page `n` into `buf` (4096 bytes).
    pub fn read_page(&self, n: u64, buf: &mut [u8]) -> Result<()> {
        if n >= self.count || buf.len() != PAGE_USIZE {
            return Err(Error::OutOfBounds {
                what: "store page",
                offset: n,
                len: 1,
                size: self.count,
            });
        }
        self.pages
            .read_exact_at(buf, mul(n, PAGE_SIZE, "store offset")?)
            .map_err(|e| Error::io("read store.pages", e))
    }

    /// Reads `npages` pages starting at `first` into `buf`.
    pub fn read_pages(&self, first: u64, buf: &mut [u8]) -> Result<()> {
        let n = buf.len() as u64 / PAGE_SIZE;
        if !(buf.len() as u64).is_multiple_of(PAGE_SIZE)
            || first.checked_add(n).is_none_or(|e| e > self.count)
        {
            return Err(Error::OutOfBounds {
                what: "store pages",
                offset: first,
                len: n,
                size: self.count,
            });
        }
        self.pages
            .read_exact_at(buf, mul(first, PAGE_SIZE, "store offset")?)
            .map_err(|e| Error::io("read store.pages", e))
    }

    /// Expected leaf hash of page `n`.
    pub fn hash(&self, n: u64) -> Result<Hash32> {
        if n >= self.count {
            return Err(Error::OutOfBounds {
                what: "store hash",
                offset: n,
                len: 1,
                size: self.count,
            });
        }
        let mut h = [0u8; HASH_LEN];
        self.hashes
            .read_exact_at(&mut h, mul(n, HASH_LEN as u64, "hash offset")?)
            .map_err(|e| Error::io("read store.hashes", e))?;
        Ok(Hash32(h))
    }

    /// Re-hashes every page and recomputes the store root. Returns the root,
    /// or the first mismatching page.
    pub fn verify_all(&self) -> Result<Hash32> {
        let mut merkle = MerkleBuilder::new();
        let mut buf = vec![0u8; PAGE_USIZE * 512];
        let mut hb = vec![0u8; HASH_LEN * 512];
        let mut n = 0u64;
        while n < self.count {
            let k = (self.count - n).min(512);
            let bytes = (k as usize) * PAGE_USIZE;
            self.read_pages(n, &mut buf[..bytes])?;
            self.hashes
                .read_exact_at(&mut hb[..k as usize * HASH_LEN], n * HASH_LEN as u64)
                .map_err(|e| Error::io("read store.hashes", e))?;
            for i in 0..k as usize {
                let got = leaf_hash(&buf[i * PAGE_USIZE..(i + 1) * PAGE_USIZE]);
                if got.0[..] != hb[i * HASH_LEN..(i + 1) * HASH_LEN] {
                    return Err(Error::HashMismatch { page: n + i as u64 });
                }
                merkle.push_leaf(got);
            }
            n += k;
        }
        Ok(merkle.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("capsr-store-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn write_dedup_read_verify_and_detect_tamper() {
        let d = tmpdir("rw");
        let mut w = StoreWriter::create(&d).unwrap();
        let a = vec![1u8; 4096];
        let b = vec![2u8; 4096];
        assert_eq!(w.insert(&a, leaf_hash(&a)).unwrap(), (0, true));
        assert_eq!(w.insert(&b, leaf_hash(&b)).unwrap(), (1, true));
        assert_eq!(w.insert(&a, leaf_hash(&a)).unwrap(), (0, false));
        assert!(w.insert(&a[..100], leaf_hash(&a)).is_err());
        let (n, root) = w.finish().unwrap();
        assert_eq!(n, 2);
        assert!(StoreReader::open(&d, 2).is_err(), "not visible before commit");
        commit_store(&d).unwrap();
        let r = StoreReader::open(&d, 2).unwrap();
        assert!(StoreReader::open(&d, 3).is_err());
        assert_eq!(r.verify_all().unwrap(), root);
        let mut p = vec![0u8; 4096];
        r.read_page(1, &mut p).unwrap();
        assert_eq!(p, b);
        assert!(r.read_page(2, &mut p).is_err());
        assert!(r.read_pages(u64::MAX, &mut p).is_err());
        assert_eq!(r.hash(0).unwrap(), leaf_hash(&a));

        // Flip one byte of page 1.
        let f = fs::OpenOptions::new()
            .write(true)
            .open(d.join(STORE_PAGES_FILE))
            .unwrap();
        f.write_all_at(&[0xff], 4096 + 7).unwrap();
        let r = StoreReader::open(&d, 2).unwrap();
        assert!(matches!(r.verify_all(), Err(Error::HashMismatch { page: 1 })));
        fs::remove_dir_all(&d).unwrap();
    }
}

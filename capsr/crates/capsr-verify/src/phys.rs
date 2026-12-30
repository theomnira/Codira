//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Physical-memory accounting through /proc: pagemap PFNs, kpagecount, maps, smaps (Pss) and process memory reads, all with safe std file I/O.

use std::{collections::HashSet, fs::File, io, os::unix::fs::FileExt};

use capsr_common::consts::PAGE_SIZE;

/// True when the effective uid is 0 (pagemap PFNs and kpagecount need it).
pub fn is_root() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2).map(|v| v == "0"))
        })
        .unwrap_or(false)
}

/// One line of `/proc/PID/maps`.
#[derive(Debug, Clone)]
pub struct Vma {
    pub start: u64,
    pub end: u64,
    pub perms: String,
    pub path: String,
}

impl Vma {
    /// Readable by the process (anything but `---`).
    pub fn readable(&self) -> bool {
        self.perms.starts_with('r')
    }
}

fn parse_vma_line(line: &str) -> Option<Vma> {
    let mut it = line.split_whitespace();
    let range = it.next()?;
    let perms = it.next()?.to_string();
    let _offset = it.next()?;
    let _dev = it.next()?;
    let _inode = it.next()?;
    let path = it.collect::<Vec<_>>().join(" ");
    let (a, b) = range.split_once('-')?;
    Some(Vma {
        start: u64::from_str_radix(a, 16).ok()?,
        end: u64::from_str_radix(b, 16).ok()?,
        perms,
        path,
    })
}

/// All mappings of `pid`.
pub fn maps(pid: u32) -> io::Result<Vec<Vma>> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/maps"))?;
    Ok(text.lines().filter_map(parse_vma_line).collect())
}

/// Number of mappings that intersect `[start, end)`.
pub fn vmas_in(pid: u32, start: u64, end: u64) -> io::Result<u64> {
    Ok(maps(pid)?
        .iter()
        .filter(|v| v.start < end && v.end > start)
        .count() as u64)
}

/// Rss and Pss of one mapping (kB).
#[derive(Debug, Clone)]
pub struct VmaMem {
    pub vma: Vma,
    pub rss_kb: u64,
    pub pss_kb: u64,
}

/// Parses `/proc/PID/smaps` (Rss and Pss per mapping).
pub fn smaps(pid: u32) -> io::Result<Vec<VmaMem>> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/smaps"))?;
    let mut out: Vec<VmaMem> = Vec::new();
    for line in text.lines() {
        if let Some(v) = parse_vma_line(line) {
            out.push(VmaMem {
                vma: v,
                rss_kb: 0,
                pss_kb: 0,
            });
        } else if let Some(cur) = out.last_mut() {
            let mut it = line.split_whitespace();
            match (it.next(), it.next().and_then(|v| v.parse::<u64>().ok())) {
                (Some("Rss:"), Some(v)) => cur.rss_kb = v,
                (Some("Pss:"), Some(v)) => cur.pss_kb = v,
                _ => {}
            }
        }
    }
    Ok(out)
}

/// `VmRSS` and `RssShmem` of a process in KiB, from `/proc/PID/status`.
pub fn rss_status(pid: u32) -> io::Result<(u64, u64)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let get = |key: &str| {
        text.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    Ok((get("VmRSS:"), get("RssShmem:")))
}

/// System-wide `Shmem` in KiB.
pub fn meminfo_shmem_kb() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    text.lines()
        .find(|l| l.starts_with("Shmem:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
}

/// Page frame number of a pagemap entry, if the page is present and the
/// kernel revealed the number (it reports 0 to unprivileged readers).
pub fn pfn_of(entry: u64) -> Option<u64> {
    let present = entry >> 63 & 1 == 1;
    let pfn = entry & ((1u64 << 55) - 1);
    (present && pfn != 0).then_some(pfn)
}

/// Handles on one live process: pagemap and, when permitted, its memory.
pub struct Proc {
    pub pid: u32,
    pagemap: File,
    mem: Option<File>,
}

impl Proc {
    /// Opens `/proc/PID/pagemap` (required) and `/proc/PID/mem` (optional).
    pub fn open(pid: u32) -> io::Result<Proc> {
        Ok(Proc {
            pid,
            pagemap: File::open(format!("/proc/{pid}/pagemap"))?,
            mem: File::open(format!("/proc/{pid}/mem")).ok(),
        })
    }

    /// Whether reads of the process memory are possible.
    pub fn can_read_mem(&self) -> bool {
        self.mem.is_some()
    }

    /// Pagemap entries of `npages` pages starting at `va` (page aligned).
    pub fn pagemap(&self, va: u64, npages: u64) -> io::Result<Vec<u64>> {
        let mut out = Vec::with_capacity(usize::try_from(npages).unwrap_or(0));
        let mut done = 0u64;
        let mut buf = vec![0u8; 8 * 4096];
        while done < npages {
            let n = (npages - done).min(4096);
            let off = ((va / PAGE_SIZE) + done) * 8;
            let bytes = &mut buf[..(n * 8) as usize];
            self.pagemap.read_exact_at(bytes, off)?;
            out.extend(bytes.chunks_exact(8).map(|c| {
                let mut a = [0u8; 8];
                a.copy_from_slice(c);
                u64::from_le_bytes(a)
            }));
            done += n;
        }
        Ok(out)
    }

    /// Reads `len` bytes at `va` from the process; faults the pages in.
    pub fn read(&self, va: u64, len: usize) -> io::Result<Vec<u8>> {
        let f = self
            .mem
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "/proc/PID/mem not readable"))?;
        let mut v = vec![0u8; len];
        f.read_exact_at(&mut v, va)?;
        Ok(v)
    }

    /// Faults in every page of `[va, va + npages * 4096)` by reading it in
    /// 1 MiB blocks (errors ignored: an unreadable block is simply skipped).
    /// Returns the number of bytes read.
    pub fn touch(&self, va: u64, npages: u64) -> u64 {
        let Some(f) = self.mem.as_ref() else { return 0 };
        let mut buf = vec![0u8; 1 << 20];
        let end = va + npages * PAGE_SIZE;
        let mut at = va;
        let mut total = 0u64;
        while at < end {
            let n = (end - at).min(buf.len() as u64) as usize;
            if f.read_exact_at(&mut buf[..n], at).is_ok() {
                total += n as u64;
            } else {
                // Fall back to page by page so one bad page does not hide the rest.
                let mut p = at;
                while p < at + n as u64 {
                    if f.read_exact_at(&mut buf[..1], p).is_ok() {
                        total += 1;
                    }
                    p += PAGE_SIZE;
                }
            }
            at += n as u64;
        }
        total
    }

    /// Faults in and returns `(va, pfn)` for every present page of every
    /// readable mapping that intersects `[start, end)`. Pages whose PFN the
    /// kernel hides are omitted (check [`is_root`] before relying on this).
    pub fn resident_pfns(&self, start: u64, end: u64) -> io::Result<Vec<(u64, u64)>> {
        let mut out = Vec::new();
        for v in maps(self.pid)? {
            if !v.readable() || v.end <= start || v.start >= end {
                continue;
            }
            let (a, b) = (v.start.max(start), v.end.min(end));
            let npages = (b - a) / PAGE_SIZE;
            self.touch(a, npages);
            for (i, e) in self.pagemap(a, npages)?.into_iter().enumerate() {
                if let Some(pfn) = pfn_of(e) {
                    out.push((a + i as u64 * PAGE_SIZE, pfn));
                }
            }
        }
        Ok(out)
    }
}

/// `/proc/kpagecount`: how many page-table entries map each frame.
pub struct KPageCount(File);

impl KPageCount {
    /// Opens the file (root only); `None` when unavailable.
    pub fn open() -> Option<KPageCount> {
        let f = File::open("/proc/kpagecount").ok()?;
        // A readable file may still return EPERM on read; probe frame 1.
        let mut b = [0u8; 8];
        f.read_exact_at(&mut b, 8).ok()?;
        Some(KPageCount(f))
    }

    /// Mapcount of frame `pfn`.
    pub fn count(&self, pfn: u64) -> io::Result<u64> {
        let mut b = [0u8; 8];
        self.0.read_exact_at(&mut b, pfn * 8)?;
        Ok(u64::from_le_bytes(b))
    }
}

/// Number of distinct frames among several processes' `(va, pfn)` lists.
pub fn distinct_pfns<'a>(lists: impl IntoIterator<Item = &'a Vec<(u64, u64)>>) -> u64 {
    let mut set = HashSet::new();
    for l in lists {
        set.extend(l.iter().map(|&(_, pfn)| pfn));
    }
    set.len() as u64
}

/// Sum of Pss (kB) over the mappings of `pid` that intersect `[start, end)`.
pub fn pss_in(pid: u32, start: u64, end: u64) -> io::Result<u64> {
    Ok(smaps(pid)?
        .iter()
        .filter(|m| m.vma.start < end && m.vma.end > start)
        .map(|m| m.pss_kb)
        .sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_maps_lines() {
        let v =
            parse_vma_line("7f0000001000-7f0000003000 r-xs 00001000 00:01 1234   /memfd:capsr:x (deleted)")
                .unwrap();
        assert_eq!(v.start, 0x7f00_0000_1000);
        assert_eq!(v.end, 0x7f00_0000_3000);
        assert_eq!(v.perms, "r-xs");
        assert_eq!(v.path, "/memfd:capsr:x (deleted)");
        let anon = parse_vma_line("7f0000003000-7f0000004000 ---p 00000000 00:00 0").unwrap();
        assert!(anon.path.is_empty());
        assert!(!anon.readable());
    }

    #[test]
    fn pfn_entry_decoding() {
        assert_eq!(pfn_of((1 << 63) | 0x1234), Some(0x1234));
        assert_eq!(pfn_of(0x1234), None, "not present");
        assert_eq!(pfn_of(1 << 63), None, "hidden pfn");
    }

    #[test]
    fn own_pagemap_and_maps_are_readable() {
        let p = Proc::open(std::process::id()).unwrap();
        let stack_probe = 0u64;
        let va = (std::ptr::addr_of!(stack_probe) as u64) & !(PAGE_SIZE - 1);
        let e = p.pagemap(va, 1).unwrap();
        assert!(e[0] >> 63 & 1 == 1);
        assert!(maps(std::process::id())
            .unwrap()
            .iter()
            .any(|v| v.start <= va && va < v.end));
        if is_root() {
            assert!(pfn_of(e[0]).is_some());
        }
    }
}

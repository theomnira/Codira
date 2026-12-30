//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: The `struct capsr_host_api` the loader passes to `capsr_entry`, its callbacks (alloc, log, ticks) written in safe Rust, and the layout of `struct capsr_shim_table`.
//!
//! The callbacks are host code inside the proof boundary (SPEC R2.6): plain
//! Rust functions with a C calling convention, no JIT, no foreign code.
//! Memory handed out by `alloc` is zeroed, 16-byte aligned, owned by a
//! process-wide arena and never freed before exit (the mock runtime has no
//! `free`); total allocation is capped so a misbehaving image cannot exhaust
//! memory through the host.

use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::Instant,
};

/// `CAPSR_HOST_ABI`.
pub const HOST_ABI: u32 = 1;
/// `CAPSR_CORE_ABI` (CJT revision).
pub const CORE_ABI: u32 = 1;
/// `CAPSR_SHIM_MAGIC` ("CAPSRSHM" little endian).
pub const SHIM_MAGIC: u64 = 0x4d48_5352_5350_4143;
/// Size of `struct capsr_shim_table` (`x86_64` / LP64 layout).
pub const SHIM_TABLE_SIZE: u64 = 64;
/// Cap on the bytes the image may allocate through the host.
pub const ALLOC_LIMIT: u64 = 256 << 20;

/// `struct capsr_host_api` (rt/core.h). `user` is a pointer-sized integer
/// (always 0 here), which keeps the static `Sync`.
#[repr(C)]
#[derive(Debug)]
pub struct HostApi {
    pub abi: u32,
    pub size: u32,
    pub user: usize,
    pub alloc: extern "C" fn(usize, u64) -> *mut c_void,
    pub log: extern "C" fn(usize, u64, u64),
    pub ticks: extern "C" fn(usize) -> u64,
}

/// The one host API instance; `'static` because the shim keeps the pointer.
pub static HOST_API: HostApi = HostApi {
    abi: HOST_ABI,
    size: std::mem::size_of::<HostApi>() as u32,
    user: 0,
    alloc: host_alloc,
    log: host_log,
    ticks: host_ticks,
};

static ARENA: Mutex<Vec<Box<[u128]>>> = Mutex::new(Vec::new());
static ALLOCATED: AtomicU64 = AtomicU64::new(0);
static LOG_EVENTS: AtomicU64 = AtomicU64::new(0);
static START: OnceLock<Instant> = OnceLock::new();

extern "C" fn host_alloc(_user: usize, size: u64) -> *mut c_void {
    let units = size.max(1).div_ceil(16);
    let bytes = units.saturating_mul(16);
    let reserve = ALLOCATED.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
        cur.checked_add(bytes).filter(|&t| t <= ALLOC_LIMIT)
    });
    if reserve.is_err() {
        return std::ptr::null_mut();
    }
    let Ok(n) = usize::try_from(units) else {
        return std::ptr::null_mut();
    };
    let mut block = vec![0u128; n].into_boxed_slice();
    let p = block.as_mut_ptr().cast::<c_void>();
    match ARENA.lock() {
        Ok(mut a) => a.push(block),
        Err(_) => return std::ptr::null_mut(),
    }
    p
}

extern "C" fn host_log(_user: usize, _event: u64, _value: u64) {
    LOG_EVENTS.fetch_add(1, Ordering::Relaxed);
}

extern "C" fn host_ticks(_user: usize) -> u64 {
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// Log events received so far.
pub fn log_events() -> u64 {
    LOG_EVENTS.load(Ordering::Relaxed)
}

/// Bytes handed out by `alloc` so far.
pub fn allocated_bytes() -> u64 {
    ALLOCATED.load(Ordering::Relaxed).min(ALLOC_LIMIT)
}

/// Decoded `struct capsr_shim_table`; function pointers are absolute
/// addresses (0 = NULL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShimTable {
    pub magic: u64,
    pub version: u32,
    pub layout_id: u32,
    pub epoch: u64,
    pub core_abi: u32,
    pub nfuncs: u32,
    pub behaviour: u64,
    pub object_header_size: u64,
    pub run_workload: u64,
    pub feature: u64,
}

impl ShimTable {
    /// Decodes the 64 table bytes.
    pub fn decode(b: &[u8]) -> Option<ShimTable> {
        if b.len() != SHIM_TABLE_SIZE as usize {
            return None;
        }
        let u64_at = |o: usize| {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[o..o + 8]);
            u64::from_le_bytes(a)
        };
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        Some(ShimTable {
            magic: u64_at(0),
            version: u32_at(8),
            layout_id: u32_at(12),
            epoch: u64_at(16),
            core_abi: u32_at(24),
            nfuncs: u32_at(28),
            behaviour: u64_at(32),
            object_header_size: u64_at(40),
            run_workload: u64_at(48),
            feature: u64_at(56),
        })
    }

    /// Number of non-NULL function pointers.
    pub fn non_null(&self) -> u32 {
        [
            self.behaviour,
            self.object_header_size,
            self.run_workload,
            self.feature,
        ]
        .iter()
        .filter(|&&p| p != 0)
        .count() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_api_layout_matches_c() {
        // struct capsr_host_api: u32, u32, void*, 3 function pointers.
        assert_eq!(std::mem::size_of::<HostApi>(), 40);
        assert_eq!(HOST_API.size, 40);
    }

    #[test]
    fn alloc_is_zeroed_aligned_and_capped() {
        let p = host_alloc(0, 100);
        assert!(!p.is_null());
        assert_eq!(p as usize % 16, 0);
        assert!(host_alloc(0, ALLOC_LIMIT + 1).is_null());
        host_log(0, 1, 2);
        assert!(log_events() >= 1);
        let a = host_ticks(0);
        assert!(host_ticks(0) >= a);
    }

    #[test]
    fn shim_table_decode() {
        let mut b = vec![0u8; 64];
        b[0..8].copy_from_slice(&SHIM_MAGIC.to_le_bytes());
        b[8..12].copy_from_slice(&30u32.to_le_bytes());
        b[56..64].copy_from_slice(&0x1234u64.to_le_bytes());
        let t = ShimTable::decode(&b).unwrap();
        assert_eq!(t.magic, SHIM_MAGIC);
        assert_eq!(t.version, 30);
        assert_eq!(t.feature, 0x1234);
        assert_eq!(t.non_null(), 1);
        assert!(ShimTable::decode(&b[..63]).is_none());
    }
}

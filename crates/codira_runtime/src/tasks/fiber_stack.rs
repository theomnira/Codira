//! Copyright (c) 2027 Omnira CJSC. All rights reserved.
//! Author: Tunjay Akbarli
//! Date: January 1, 2027
//!
//! Functionality:
//! - The stacks of tasks that run as fibers on Linux.
//!
//! Linux allows a process about 65,530 mappings (`vm.max_map_count`). A
//! guard page made with `mprotect` splits its stack's mapping in two, so
//! about 32,000 fibers used them all and the next one could not be made.
//! Since Linux 6.13 `MADV_GUARD_INSTALL` puts the guard inside the mapping:
//! neighbouring stacks then merge into few mappings, and the number of
//! waiting tasks is bounded by memory. Older kernels keep the `mprotect`
//! guard, and its limit.

use std::io;

use corosensei::stack::{Stack, StackPointer};

/// `MADV_GUARD_INSTALL` (Linux 6.13), which `libc` does not name yet.
const MADV_GUARD_INSTALL: libc::c_int = 102;

/// A fiber's stack: one anonymous mapping whose lowest page faults.
pub(super) struct FiberStack {
    /// The lowest address of the mapping, where the guard page is.
    low: usize,
    len: usize,
}

impl FiberStack {
    /// Maps a stack of `size` usable bytes above a guard page of `page`
    /// bytes. Memory is committed as the stack is used.
    pub(super) fn new(size: usize, page: usize) -> io::Result<Self> {
        let len = size.next_multiple_of(page) + page;
        // SAFETY: a new private anonymous mapping, at an address the kernel
        // picks.
        let low = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                // `MAP_STACK` also keeps huge pages off, or a merged run of
                // stacks could commit 2 MiB for each page touched.
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if low == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let stack = Self {
            low: low as usize,
            len,
        };
        // SAFETY: the page is the first of the mapping just made, which
        // nothing uses yet.
        let guarded = unsafe {
            libc::madvise(low, page, MADV_GUARD_INSTALL) == 0
                || libc::mprotect(low, page, libc::PROT_NONE) == 0
        };
        if !guarded {
            return Err(io::Error::last_os_error());
        }
        Ok(stack)
    }
}

// SAFETY: the mapping lives as long as the value, both ends are page
// aligned, and the lowest page faults on any access.
unsafe impl Stack for FiberStack {
    fn base(&self) -> StackPointer {
        StackPointer::new(self.low + self.len).expect("a mapping does not end at zero")
    }

    fn limit(&self) -> StackPointer {
        StackPointer::new(self.low).expect("a mapping does not start at zero")
    }
}

impl Drop for FiberStack {
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made, which no fiber runs on once its
        // stack is dropped.
        unsafe {
            libc::munmap(self.low as *mut libc::c_void, self.len);
        }
    }
}

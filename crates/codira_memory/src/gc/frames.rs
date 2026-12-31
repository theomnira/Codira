//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: November 6, 2026
//!
//! Functionality:
//! - The runtime half of precise stack roots: the per-thread chain of frame
//!   records compiled code links itself into, the hooks a loaded library is
//!   given (`set_gc_hooks`), the poll word and poll entry point loop back-edges
//!   call, the choice between precise and conservative stack scanning, and the
//!   stress mode that collects at every safepoint.
//!
//! The record layout and the compiler's side of the contract are described
//! in `codira_codegen::gc_roots`. In short: a record names the stack slots
//! and spill words of one function activation that may hold references at
//! a safepoint call, and the machine frame `[lo, hi)` the activation
//! occupies. The collector reads the slots precisely, and leaves the frame
//! (minus the 64 bytes at its top where the prologue saved the caller's
//! callee-saved registers) out of the conservative scan of the thread's
//! stack. Everything else on the stack -- host frames, foreign frames,
//! frames of code compiled without records -- is still scanned
//! conservatively.

use std::{
    cell::Cell,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
};

/// The header of a frame record (see `codira_codegen::gc_roots`).
#[repr(C)]
pub struct FrameRecord {
    /// The next record up the stack.
    prev: *const FrameRecord,
    /// `MAGIC << 48 | regions << 24 | words`.
    header: u64,
    /// The stack pointer of the activation after its prologue.
    lo: usize,
    /// The address of the activation's return address, or 0 if unknown.
    hi: usize,
}

/// `header >> 48` of every record.
const MAGIC: u64 = 0xC0DA;

/// Bytes at the top of a precise machine frame that stay in the
/// conservative scan: the callee-saved registers the prologue pushed.
const SAVED_REGISTERS: usize = 64;

thread_local! {
    /// The innermost frame record of this thread. No destructor: compiled
    /// code may unlink its records while thread-local storage is being torn
    /// down.
    static CHAIN: Cell<*const FrameRecord> = const { Cell::new(std::ptr::null()) };
    /// The chain head compiled code links into when it is not the thread's
    /// own [`CHAIN`]: the head of the fiber running on the thread
    /// (`safepoint::FiberMutator`); null otherwise.
    static SLOT: Cell<*mut *const FrameRecord> = const { Cell::new(std::ptr::null_mut()) };
}

/// Returns the address of the chain head of the code running on this
/// thread: the thread's own, or that of the fiber running on it. Compiled
/// code calls it (through `codira.gc.chain_fn`) at the entry of every
/// function with a frame record, and unlinks through the same address at
/// its exit: a fiber only ever resumes on the thread it started on, so the
/// address stays the fiber's for the activation's whole life.
pub extern "C" fn codira_gc_chain_slot() -> *mut *const FrameRecord {
    let slot = SLOT.with(Cell::get);
    if slot.is_null() {
        CHAIN.with(|chain| chain.as_ptr())
    } else {
        slot
    }
}

/// The address of the current thread's own chain head (not a fiber's), as
/// an integer the thread registry keeps.
pub(crate) fn chain_slot_address() -> usize {
    CHAIN.with(|chain| chain.as_ptr()) as usize
}

/// The slot [`codira_gc_chain_slot`] returns other than the thread's own:
/// a running fiber's head, or null.
pub(crate) fn slot_override() -> *mut *const FrameRecord {
    SLOT.with(Cell::get)
}

/// Sets [`slot_override`]: on a switch to a fiber (its head) or back
/// (null).
pub(crate) fn set_slot_override(slot: *mut *const FrameRecord) {
    SLOT.with(|current| current.set(slot));
}

/// The innermost record of the code running on this thread.
pub(crate) fn chain_head() -> *const FrameRecord {
    // Safety: the slot is the thread's own head or a live fiber's.
    unsafe { *codira_gc_chain_slot() }
}

/// Replaces the innermost record of the code running on this thread (after
/// a non-local exit abandoned the frames above it).
pub(crate) fn set_chain_head(head: *const FrameRecord) {
    // Safety: as in `chain_head`.
    unsafe { *codira_gc_chain_slot() = head };
}

/// Non-zero while compiled code must call [`codira_gc_poll`] at its next
/// poll: a stop is requested, or stress mode is on.
pub(crate) static POLL_WORD: AtomicU8 = AtomicU8::new(0);

/// The poll bytes of the loaded libraries (addresses): each library polls
/// its own byte, one load of a module-local global, and the runtime keeps
/// every byte equal to [`POLL_WORD`].
static POLL_BYTES: parking_lot::Mutex<Vec<usize>> = parking_lot::const_mutex(Vec::new());

/// Stores `value` into [`POLL_WORD`] and every registered poll byte.
pub(crate) fn store_poll_word(value: u8) {
    POLL_WORD.store(value, Ordering::SeqCst);
    for &byte in POLL_BYTES.lock().iter() {
        // Safety: a registered byte belongs to a loaded library; it is
        // unregistered (under this lock) before the library is unloaded.
        unsafe { (*(byte as *const AtomicU8)).store(value, Ordering::SeqCst) };
    }
}

/// Keeps a library's poll byte (what its `set_gc_hooks` returned) equal to
/// the poll word until dropped. Drop it before the library is unloaded.
/// It also registers the library's code for preemption (`gc::preempt`).
#[must_use = "the poll byte stops being written when the guard is dropped"]
pub struct PollByte(usize, #[allow(dead_code)] super::preempt::CodeRanges);

/// Registers `byte`, a library's poll byte; `None` for a null address (a
/// library without polls).
///
/// # Safety
///
/// `byte` must be the address of a byte that stays valid, and is written
/// by nothing else, until the returned guard is dropped.
pub unsafe fn register_poll_byte(byte: *mut u8) -> Option<PollByte> {
    if byte.is_null() {
        return None;
    }
    let code = super::preempt::register_library_of(byte as usize);
    POLL_BYTES.lock().push(byte as usize);
    // Bring it up to date (a stop may be in progress).
    super::safepoint::refresh_poll_word();
    Some(PollByte(byte as usize, code))
}

impl Drop for PollByte {
    fn drop(&mut self) {
        let mut bytes = POLL_BYTES.lock();
        if let Some(index) = bytes.iter().position(|&byte| byte == self.0) {
            bytes.swap_remove(index);
        }
    }
}

/// What a loaded library is given through its `set_gc_hooks` export.
#[derive(Clone, Copy, Debug)]
pub struct GcHooks {
    /// `codira_gc_chain_slot`.
    pub chain_fn: *const std::ffi::c_void,
    /// The poll word.
    pub poll_word: *const std::ffi::c_void,
    /// `codira_gc_poll`.
    pub poll_fn: *const std::ffi::c_void,
}

/// Returns the hooks every library compiled with frame records and polls
/// must be given before its code runs.
pub fn hooks() -> GcHooks {
    GcHooks {
        chain_fn: codira_gc_chain_slot as *const std::ffi::c_void,
        poll_word: POLL_WORD.as_ptr() as *const std::ffi::c_void,
        poll_fn: codira_gc_poll as *const std::ffi::c_void,
    }
}

/// The poll compiled code calls from loop back-edges
/// when the poll word is set. The whole thread is then scanned
/// conservatively: spill words need not be up to date at a poll.
pub extern "C" fn codira_gc_poll() {
    super::safepoint::poll_from_code();
    let hook = POLL_HOOK.load(Ordering::Acquire);
    if hook != 0 {
        // Safety: only `set_poll_hook` stores it, from a `fn()`.
        let hook: fn() = unsafe { std::mem::transmute::<usize, fn()>(hook) };
        hook();
    }
}

/// What every poll calls after the collector's part, or 0.
static POLL_HOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Has compiled code call `hook` at its polls while they are armed (see
/// [`arm_polls`]). The hook may leave by `siglongjmp`: a poll holds no lock
/// and nothing with a destructor.
pub fn set_poll_hook(hook: fn()) {
    POLL_HOOK.store(hook as usize, Ordering::Release);
}

/// Makes compiled code poll until the matching [`disarm_polls`].
pub fn arm_polls() {
    super::safepoint::arm_polls(true);
}

/// Undoes one [`arm_polls`].
pub fn disarm_polls() {
    super::safepoint::arm_polls(false);
}

/// How stacks are scanned for roots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootMode {
    /// Frame records are read precisely and the machine frames they
    /// describe are left out of the conservative scan; everything else is
    /// scanned conservatively. The default.
    Precise,
    /// Every word of every stack is scanned conservatively (frame records
    /// included). Nothing a compiled frame holds can be missed by the
    /// compiler's analysis, at the cost of integers retaining objects.
    Conservative,
}

const MODE_UNSET: u8 = 0;
const MODE_PRECISE: u8 = 1;
const MODE_CONSERVATIVE: u8 = 2;

static MODE: AtomicU8 = AtomicU8::new(MODE_UNSET);

/// Returns how stacks are scanned: [`set_root_mode`], else the
/// `CODIRA_GC_ROOTS` environment variable (`precise` or `conservative`),
/// else [`RootMode::Precise`].
pub fn root_mode() -> RootMode {
    match MODE.load(Ordering::Relaxed) {
        MODE_PRECISE => RootMode::Precise,
        MODE_CONSERVATIVE => RootMode::Conservative,
        _ => {
            let mode = match std::env::var("CODIRA_GC_ROOTS").as_deref() {
                Ok("conservative") => RootMode::Conservative,
                _ => RootMode::Precise,
            };
            set_root_mode(mode);
            mode
        }
    }
}

/// Selects how stacks are scanned from the next collection on.
pub fn set_root_mode(mode: RootMode) {
    let value = match mode {
        RootMode::Precise => MODE_PRECISE,
        RootMode::Conservative => MODE_CONSERVATIVE,
    };
    MODE.store(value, Ordering::Relaxed);
}

/// 0: not read yet; 1: off; n + 1: collect at every n-th safepoint.
static STRESS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Safepoints this thread passed since its last stress collection.
    static STRESS_COUNT: Cell<usize> = const { Cell::new(0) };
}

/// Returns whether stress mode is on: safepoints (allocations and polls)
/// collect. [`set_stress`], else `CODIRA_GC_STRESS=<n>` (collect at every
/// n-th safepoint of a thread; `1` is every one).
pub fn stress() -> bool {
    stress_period() != 0
}

/// The stress period, 0 when off.
fn stress_period() -> usize {
    match STRESS.load(Ordering::Relaxed) {
        0 => {
            let period = std::env::var("CODIRA_GC_STRESS")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            set_stress(period);
            period
        }
        value => value - 1,
    }
}

/// The stress period, for tests that change it and put it back.
#[cfg(test)]
pub(crate) fn stress_period_for_tests() -> usize {
    stress_period()
}

/// Returns true if stress mode wants this safepoint of the current thread
/// to collect.
#[inline]
pub(crate) fn stress_due() -> bool {
    // The common case, one load: stress mode was read and is off.
    if STRESS.load(Ordering::Relaxed) == 1 {
        return false;
    }
    stress_due_slow()
}

#[cold]
#[inline(never)]
fn stress_due_slow() -> bool {
    let period = stress_period();
    if period == 0 {
        return false;
    }
    STRESS_COUNT.with(|count| {
        let next = count.get() + 1;
        if next >= period {
            count.set(0);
            true
        } else {
            count.set(next);
            false
        }
    })
}

type StressCollector = std::sync::Arc<dyn Fn(bool) -> bool + Send + Sync>;

static STRESS_COLLECTORS: parking_lot::Mutex<Vec<StressCollector>> =
    parking_lot::const_mutex(Vec::new());

/// Adds what a poll calls to collect in stress mode: a runtime's collector.
/// Called with `true` it collects; either way it returns `false` once its
/// collector is gone, and is then dropped. Polls collect every registered heap
/// (a poll does not know whose code it is in).
pub fn add_stress_collector(collect: StressCollector) {
    STRESS_COLLECTORS.lock().push(collect);
}

/// Collects every registered heap; returns whether there was any.
pub(crate) fn stress_collect_all() -> bool {
    let collectors: Vec<StressCollector> = STRESS_COLLECTORS.lock().clone();
    let mut any = false;
    let mut gone = false;
    for collect in &collectors {
        if collect(true) {
            any = true;
        } else {
            gone = true;
        }
    }
    if gone {
        // Drop the collectors whose heaps are gone.
        let mut list = STRESS_COLLECTORS.lock();
        let mut live = Vec::with_capacity(list.len());
        for collect in list.drain(..) {
            if collect(false) {
                live.push(collect);
            }
        }
        *list = live;
    }
    any
}

/// Sets stress mode: collect at every `period`-th safepoint of a thread
/// (0 turns it off).
pub fn set_stress(period: usize) {
    STRESS.store(period + 1, Ordering::Relaxed);
    super::safepoint::refresh_poll_word();
}

/// The roots a stopped thread's stack holds.
#[derive(Default, Debug)]
pub(crate) struct StackRoots {
    /// Words of the stack that are not inside a precise frame: may or may
    /// not be references.
    pub conservative: Vec<usize>,
    /// Words of frame records' slots: hold references, or pointers that are
    /// not GC references, or zero -- never integers that look like
    /// references.
    pub precise: Vec<usize>,
}

/// One parked thread as the collector sees it.
pub(crate) struct ParkedStack {
    /// The frozen range `[low, high)` of its stack.
    pub low: usize,
    pub high: usize,
    /// Its innermost frame record.
    pub head: *const FrameRecord,
    /// It parked at a poll: scan it conservatively throughout.
    pub conservative: bool,
}

/// Reads `[from, to)` word by word, through the scan's own read (which an
/// AddressSanitizer build leaves uninstrumented, see `stack_scan`).
///
/// # Safety
///
/// The range must be mapped and readable.
unsafe fn push_words(out: &mut Vec<usize>, from: usize, to: usize) {
    let word = std::mem::size_of::<usize>();
    let mut address = (from + word - 1) & !(word - 1);
    while address + word <= to {
        out.push(super::stack_scan::read_stack_word(address));
        address += word;
    }
}

impl ParkedStack {
    /// Collects the roots of this stack into `out`.
    ///
    /// # Safety
    ///
    /// The thread must be parked, so `[low, high)` and every record in it
    /// are frozen.
    pub(crate) unsafe fn roots(&self, mode: RootMode, out: &mut StackRoots) {
        let word = std::mem::size_of::<usize>();
        let mut skip: Vec<(usize, usize)> = Vec::new();
        let mut record = self.head;
        let mut walked = 0usize;
        while !record.is_null() {
            let address = record as usize;
            // A record lives in a frame of this stack, above the park
            // point. Anything else means the chain is not what the compiler
            // promised: stop trusting it (everything is scanned
            // conservatively anyway).
            if address < self.low || address + std::mem::size_of::<FrameRecord>() > self.high {
                skip.clear();
                break;
            }
            let header = std::ptr::read_volatile(std::ptr::addr_of!((*record).header));
            if header >> 48 != MAGIC {
                skip.clear();
                break;
            }
            let regions = ((header >> 24) & 0xFF_FFFF) as usize;
            let words = (header & 0xFF_FFFF) as usize;
            let base = address + std::mem::size_of::<FrameRecord>();
            for index in 0..regions {
                let descriptor = base + index * 2 * word;
                let start = std::ptr::read_volatile(descriptor as *const usize);
                let size = std::ptr::read_volatile((descriptor + word) as *const usize);
                if start >= self.low && start.saturating_add(size) <= self.high {
                    push_words(&mut out.precise, start, start + size);
                }
            }
            let spill = base + regions * 2 * word;
            if spill + words * word > self.high {
                skip.clear();
                break;
            }
            push_words(&mut out.precise, spill, spill + words * word);

            let lo = std::ptr::read_volatile(std::ptr::addr_of!((*record).lo));
            let hi = std::ptr::read_volatile(std::ptr::addr_of!((*record).hi));
            if hi != 0 && lo >= self.low && hi <= self.high && lo + SAVED_REGISTERS < hi {
                skip.push((lo, hi - SAVED_REGISTERS));
            }
            record = std::ptr::read_volatile(std::ptr::addr_of!((*record).prev));
            walked += 1;
            if walked > (self.high - self.low) / std::mem::size_of::<FrameRecord>() {
                // A cycle: not a chain the compiler built.
                skip.clear();
                break;
            }
        }
        if mode == RootMode::Conservative
            || self.conservative
            || !cfg!(all(target_arch = "x86_64", target_os = "linux"))
        {
            skip.clear();
        }
        skip.sort_unstable();
        let mut cursor = self.low;
        for (start, end) in skip {
            if start > cursor {
                push_words(&mut out.conservative, cursor, start);
            }
            cursor = cursor.max(end);
        }
        if cursor < self.high {
            push_words(&mut out.conservative, cursor, self.high);
        }
    }
}

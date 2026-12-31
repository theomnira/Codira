//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - The runtime half of lazily initialised module-level `let`s (see
//!   `codira_hir::Const`): the cells that hold their values across hot reloads,
//!   and the state machine that makes the initializer run once.
//!
//! A *cell* is runtime-owned memory with a stable address: a 16-byte header
//! (the state and the owner of a running initialisation) and room for the
//! value, which compiled code reads and writes as the `let`'s own type. A
//! library gets the address of its cell in a `codira.lazy:<hash>|<size>|<key>`
//! dispatch-table slot when it is linked, exactly as function values get their
//! cells (`fn_cells`). The cell memory is a GC root span: the references a
//! value holds (a `String`, a frozen object) keep what they point to alive.
//!
//! States: `UNINIT` -> `RUNNING` (one reader won the race and runs the
//! initializer) -> `DONE` (the value is in place, released to every reader) or
//! `POISONED` (the initializer failed where a failure does not end the
//! process; every later read reports it). A reader that finds `RUNNING` waits
//! in `safepoint::blocking`, so it never holds up a collection. Before it
//! waits it follows the chain *the owner of this cell is waiting for the owner
//! of that cell* through the table of waiting threads: if the chain leads back
//! to the reader there is an initialisation cycle (two tasks each reading the
//! `let` the other is computing, or one task reading its own), which is
//! reported as a panic naming the cycle instead of a hang.
//!
//! Hot reload: every link refreshes the slot with the cell for the key. A
//! cell keeps its value when the new library's *hash* (of the type and of the
//! initializer's whole call closure, computed by the compiler) equals the one
//! it was created with, and goes back to `UNINIT` otherwise, so the next
//! read re-runs an initializer that changed, however deep the change. Readers
//! that already hold the old value keep it.

use std::{
    collections::HashMap,
    ffi::c_void,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
};

use codira_memory::gc::{root_region::RootSpan, safepoint};
use parking_lot::Mutex;

use crate::tasks::WaitQueue;

const UNINIT: u32 = 0;
const RUNNING: u32 = 1;
const DONE: u32 = 2;
const POISONED: u32 = 3;

/// The bytes before the value in a cell.
const HEADER: usize = 16;

/// The header of a cell.
#[repr(C)]
struct Header {
    state: AtomicU32,
    _pad: u32,
    /// The thread that is running the initializer, while `RUNNING`.
    owner: AtomicU64,
}

/// One cell: its memory, the span that makes it a GC root, and what the
/// library that linked it said about it.
struct Cell {
    words: Box<[u128]>,
    _span: RootSpan,
    hash: u64,
    size: usize,
}

impl Cell {
    fn new(hash: u64, size: usize) -> Cell {
        let words = vec![0u128; (HEADER + size).div_ceil(16)].into_boxed_slice();
        // Safety: the box is never moved or freed while the cell lives (a
        // cell is only ever dropped with its runtime), and is word-aligned.
        let span = unsafe { RootSpan::register(words.as_ptr().cast(), words.len() * 16) };
        Cell {
            words,
            _span: span,
            hash,
            size,
        }
    }

    fn address(&self) -> usize {
        self.words.as_ptr() as usize
    }
}

/// The cells of one runtime.
#[derive(Default)]
pub(crate) struct LazyCells {
    cells: HashMap<String, Cell>,
    /// Cells a library of another size replaced: readers of the old library
    /// may still hold their addresses, so they are never freed.
    retired: Vec<Cell>,
}

/// What a cell's address stands for, for messages.
static NAMES: Mutex<Option<HashMap<usize, String>>> = Mutex::new(None);

fn remember(address: usize, key: &str) {
    NAMES
        .lock()
        .get_or_insert_with(HashMap::new)
        .insert(address, key.to_owned());
}

fn name_of(address: usize) -> String {
    NAMES
        .lock()
        .as_ref()
        .and_then(|names| names.get(&address).cloned())
        .unwrap_or_else(|| "a lazily initialised `let`".to_owned())
}

impl LazyCells {
    /// The address of the cell for a slot's `spec` (`<hash>|<size>|<key>`),
    /// creating it, and sending it back to `UNINIT` when the library that
    /// links it computes another hash than the cell was made with.
    pub(crate) fn cell_for(&mut self, spec: &str) -> *const c_void {
        let mut parts = spec.splitn(3, '|');
        let (Some(hash), Some(size), Some(key)) = (parts.next(), parts.next(), parts.next()) else {
            panic!("malformed lazy cell slot `{spec}`");
        };
        let hash = u64::from_str_radix(hash, 16).expect("a hexadecimal hash");
        let size: usize = size.parse().expect("a size");
        match self.cells.get_mut(key) {
            Some(cell) if cell.size == size => {
                if cell.hash != hash {
                    cell.hash = hash;
                    // Forget the value: the next read runs the new initializer.
                    for word in cell.words.iter_mut() {
                        *word = 0;
                    }
                }
            }
            Some(_) => {
                let old = self.cells.remove(key).expect("present");
                self.retired.push(old);
                self.cells.insert(key.to_owned(), Cell::new(hash, size));
            }
            None => {
                self.cells.insert(key.to_owned(), Cell::new(hash, size));
            }
        }
        let cell = &self.cells[key];
        remember(cell.address(), key);
        cell.address() as *const c_void
    }
}

fn header<'a>(cell: *mut u8) -> &'a Header {
    // Safety: the address was handed out by `cell_for` and is never freed.
    unsafe { &*cell.cast::<Header>() }
}

/// The identity that owns an initialisation: the running task's fiber when
/// tasks run as fibers (a worker runs other fibers while one waits, so the
/// thread is not who is initialising), else the thread. Fiber identities
/// have the top bit set, so the two never collide.
fn me() -> u64 {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static ME: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    match crate::tasks::fiber_identity() {
        Some(fiber) => fiber | 1 << 63,
        None => ME.with(|me| *me),
    }
}

/// The threads that are waiting for a cell to be initialised, by the address
/// of the cell they wait for.
static WAITING: Mutex<Option<HashMap<u64, usize>>> = Mutex::new(None);

/// Held while checking and waiting for a state change, so a wake-up is never
/// lost.
static WAKE: Mutex<()> = Mutex::new(());
/// Where readers wait for a running initialisation: a fiber suspends (its
/// worker runs other fibers, the initializer's among them), a thread waits.
static CHANGED: WaitQueue = WaitQueue::new();

fn fatal(message: String) -> ! {
    crate::builtins::report_panic(message, "lazy initialisation", 0, 0)
}

thread_local! {
    /// The cells this thread is initialising, outermost first.
    static CLAIMED: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// How many cells this thread is initialising.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn claimed() -> usize {
    CLAIMED.with(|claimed| claimed.borrow().len())
}

/// A fault is abandoning the frames that initialise the cells claimed since
/// `claimed` returned `mark`: they are not computed, and the next reader runs
/// the initializer again, which has no effects to repeat.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn abandon_since(mark: usize) {
    let abandoned = CLAIMED.with(|claimed| {
        let mut claimed = claimed.borrow_mut();
        let at = mark.min(claimed.len());
        claimed.split_off(at)
    });
    if abandoned.is_empty() {
        return;
    }
    let _guard = WAKE.lock();
    for cell in abandoned {
        header(cell as *mut u8)
            .state
            .store(UNINIT, Ordering::Release);
    }
    CHANGED.notify_all();
}

/// What a read does before it uses the value: `0` when it is there (the
/// reader waited for another task to compute it, or it was already done),
/// `1` when this reader won the race and must run the initializer and then
/// call [`lazy_done`]. A cycle or a poisoned cell ends the program with a
/// panic.
pub(crate) extern "C" fn lazy_enter(cell: *mut u8) -> u32 {
    match enter(cell) {
        Ok(claimed) => {
            if claimed == 1 {
                CLAIMED.with(|cells| cells.borrow_mut().push(cell as usize));
            }
            claimed
        }
        Err(message) => fatal(message),
    }
}

/// [`lazy_enter`], reporting what makes it end the program instead.
fn enter(cell: *mut u8) -> Result<u32, String> {
    let h = header(cell);
    let address = cell as usize;
    let me = me();
    loop {
        match h.state.load(Ordering::Acquire) {
            DONE => return Ok(0),
            UNINIT => {
                if h.state
                    .compare_exchange(UNINIT, RUNNING, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    h.owner.store(me, Ordering::Release);
                    return Ok(1);
                }
            }
            POISONED => {
                return Err(format!(
                    "the initializer of `{}` failed on an earlier read, so its value does not \
                     exist",
                    name_of(address)
                ))
            }
            _ => {
                let owner = h.owner.load(Ordering::Acquire);
                if owner == me {
                    return Err(format!(
                        "recursive initialisation: the initializer of `{0}` reads `{0}`",
                        name_of(address)
                    ));
                }
                // Follow who waits for whom: if the owner of this cell
                // waits, transitively, for a cell this thread is running,
                // waiting here would never end.
                {
                    let mut waiting = WAITING.lock();
                    let waiting = waiting.get_or_insert_with(HashMap::new);
                    let mut chain = vec![name_of(address)];
                    let mut at = owner;
                    for _ in 0..1024 {
                        let Some(&next) = waiting.get(&at) else { break };
                        let next_owner = header(next as *mut u8).owner.load(Ordering::Acquire);
                        chain.push(name_of(next));
                        if next_owner == me {
                            chain.push(chain[0].clone());
                            return Err(format!(
                                "initialisation cycle across tasks: `{}`",
                                chain.join("` -> `")
                            ));
                        }
                        at = next_owner;
                    }
                    waiting.insert(me, address);
                }
                safepoint::blocking(|| {
                    let mut guard = WAKE.lock();
                    while h.state.load(Ordering::Acquire) == RUNNING {
                        CHANGED.wait(&mut guard);
                    }
                });
                if let Some(waiting) = WAITING.lock().as_mut() {
                    waiting.remove(&me);
                }
            }
        }
    }
}

/// The initializer's value is in the cell: publish it and wake the readers
/// that wait.
pub(crate) extern "C" fn lazy_done(cell: *mut u8) {
    CLAIMED.with(|claimed| {
        let mut claimed = claimed.borrow_mut();
        if let Some(at) = claimed.iter().rposition(|&c| c == cell as usize) {
            claimed.remove(at);
        }
    });
    let h = header(cell);
    h.state.store(DONE, Ordering::Release);
    let _guard = WAKE.lock();
    CHANGED.notify_all();
}

/// Marks the cell's initialisation as failed: every later read reports it.
#[allow(dead_code)]
pub(crate) fn poison(cell: *mut u8) {
    let h = header(cell);
    h.state.store(POISONED, Ordering::Release);
    let _guard = WAKE.lock();
    CHANGED.notify_all();
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn cell(cells: &mut LazyCells, hash: u64, size: usize, key: &str) -> *mut u8 {
        cells.cell_for(&format!("{hash:x}|{size}|{key}")) as *mut u8
    }

    #[test]
    fn one_reader_initialises_and_the_others_wait_for_the_value() {
        let mut cells = LazyCells::default();
        let ptr = cell(&mut cells, 1, 8, "m::ONCE") as usize;
        let ran = Arc::new(AtomicU32::new(0));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let ran = ran.clone();
            threads.push(std::thread::spawn(move || {
                let cell = ptr as *mut u8;
                if lazy_enter(cell) == 1 {
                    ran.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    // Safety: the value area of the cell, 8 bytes.
                    unsafe { *cell.add(HEADER).cast::<u64>() = 42 };
                    lazy_done(cell);
                }
                // Every thread reads the value the one run produced.
                unsafe { *cell.add(HEADER).cast::<u64>() }
            }));
        }
        for t in threads {
            assert_eq!(t.join().unwrap(), 42);
        }
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        // Done: later reads do not run anything.
        assert_eq!(lazy_enter(ptr as *mut u8), 0);
    }

    #[test]
    fn a_cycle_is_an_error_not_a_hang() {
        let mut cells = LazyCells::default();
        // One task reading the `let` it is computing.
        let own = cell(&mut cells, 1, 8, "m::OWN");
        assert_eq!(enter(own), Ok(1));
        let message = enter(own).unwrap_err();
        assert!(
            message.contains("recursive initialisation") && message.contains("m::OWN"),
            "{message}"
        );
        lazy_done(own);

        // Two tasks, each computing a `let` and reading the other's.
        let a = cell(&mut cells, 1, 8, "m::A") as usize;
        let b = cell(&mut cells, 1, 8, "m::B") as usize;
        let ready = Arc::new(std::sync::Barrier::new(2));
        let first = {
            let ready = ready.clone();
            std::thread::spawn(move || {
                assert_eq!(enter(a as *mut u8), Ok(1));
                ready.wait();
                // Reads B, which the other task is computing: waits (until the
                // other's error is reported and it finishes B).
                enter(b as *mut u8)
            })
        };
        assert_eq!(enter(b as *mut u8), Ok(1));
        ready.wait();
        // Let the first task get to waiting for B.
        for _ in 0..200 {
            if WAITING.lock().as_ref().is_some_and(|w| !w.is_empty()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Reading A now closes the cycle: A's owner waits for B, whose owner is
        // us.
        let message = enter(a as *mut u8).unwrap_err();
        assert!(
            message.contains("initialisation cycle across tasks"),
            "{message}"
        );
        assert!(
            message.contains("m::A") && message.contains("m::B"),
            "{message}"
        );
        // Finishing B releases the first task, which then finds B done.
        lazy_done(b as *mut u8);
        assert_eq!(first.join().unwrap(), Ok(0));
    }

    #[test]
    fn an_abandoned_initialisation_is_run_again() {
        let mut cells = LazyCells::default();
        let outer = cell(&mut cells, 1, 8, "m::OUTER");
        let inner = cell(&mut cells, 1, 8, "m::INNER");
        let mark = claimed();
        assert_eq!(lazy_enter(outer), 1);
        assert_eq!(lazy_enter(inner), 1);
        abandon_since(mark);
        // Neither is stuck as running, which this thread would report as a
        // recursive initialisation.
        for cell in [outer, inner] {
            assert_eq!(enter(cell), Ok(1));
            lazy_done(cell);
        }
    }

    #[test]
    fn a_poisoned_cell_is_reported_on_every_read() {
        let mut cells = LazyCells::default();
        let ptr = cell(&mut cells, 1, 8, "m::BAD");
        assert_eq!(enter(ptr), Ok(1));
        poison(ptr);
        for _ in 0..2 {
            let message = enter(ptr).unwrap_err();
            assert!(
                message.contains("failed on an earlier read") && message.contains("m::BAD"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_relink_keeps_the_value_for_the_same_hash_and_resets_it_for_another() {
        let mut cells = LazyCells::default();
        let ptr = cell(&mut cells, 7, 8, "m::KEEP");
        assert_eq!(lazy_enter(ptr), 1);
        unsafe { *ptr.add(HEADER).cast::<u64>() = 5 };
        lazy_done(ptr);
        // The same hash links the same cell and its value.
        assert_eq!(cell(&mut cells, 7, 8, "m::KEEP"), ptr);
        assert_eq!(lazy_enter(ptr), 0);
        assert_eq!(unsafe { *ptr.add(HEADER).cast::<u64>() }, 5);
        // Another hash (the initializer or something it calls changed): the
        // cell is the same memory, forgotten, and the next read runs again.
        assert_eq!(cell(&mut cells, 8, 8, "m::KEEP"), ptr);
        assert_eq!(lazy_enter(ptr), 1);
        assert_eq!(unsafe { *ptr.add(HEADER).cast::<u64>() }, 0);
        lazy_done(ptr);
        // Another size: a new cell, the old one stays valid for old readers.
        let bigger = cell(&mut cells, 8, 24, "m::KEEP");
        assert_ne!(bigger, ptr);
        assert_eq!(lazy_enter(bigger), 1);
    }
}

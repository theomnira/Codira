//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - The runtime of a Codira program compiled to WebAssembly: memory with a
//!   precise garbage collector, strings, formatting, lazily initialised
//!   constants, and the calls to its JavaScript host.
//!
//! One module, one thread. The linker keeps only the functions a program
//! calls. Each function named `codira.…` is the counterpart of the one with
//! the same name in `codira_runtime` and must behave the same: the tests run
//! programs on both and compare what they print.
//!
//! Printing and parsing floating-point numbers is left to the host, which has
//! both built in: that is what keeps a small program small.
#![no_std]

mod format;
mod heap;
mod list;
mod text;

use core::ptr::addr_of_mut;

/// What the module imports from its host (`js/codira.js`).
mod host {
    #[link(wasm_import_module = "codira")]
    extern "C" {
        /// Prints text; the host splits it into lines.
        pub fn print(data: *const u8, length: usize);
        /// Reports a panic; does not return.
        pub fn panic(
            message: *const u8,
            message_length: usize,
            file: *const u8,
            file_length: usize,
            line: u32,
            column: u32,
        ) -> !;
        /// Formats a number in the way `kind` says and keeps the text;
        /// returns its length (all ASCII).
        pub fn number(value: f64, kind: u32, precision: u32) -> usize;
        /// Writes the text `number` kept.
        pub fn take(to: *mut u8);
        /// The number a decimal text stands for.
        pub fn parse(data: *const u8, length: usize) -> f64;
        /// 32 random bits from the page's `crypto`.
        pub fn entropy() -> u32;
        /// Milliseconds since the Unix epoch (`kind` 0), or since the page
        /// started by a clock that never goes back (`kind` 1).
        pub fn clock(kind: u32) -> f64;
        /// Forgets a JavaScript value a collected object stood for.
        pub fn drop(handle: u32);
    }
}

pub(crate) use host::{drop, number, parse, take};

/// The bytes the compiler describes by an address and a length.
///
/// # Safety
///
/// `data` must point to `length` readable bytes, if there are any.
pub(crate) unsafe fn bytes<'a>(data: *const u8, length: usize) -> &'a [u8] {
    if length == 0 {
        return &[];
    }
    core::slice::from_raw_parts(data, length)
}

/// As [`bytes`], for bytes that are UTF-8.
///
/// # Safety
///
/// As for [`bytes`], and the bytes must be UTF-8.
pub(crate) unsafe fn text<'a>(data: *const u8, length: usize) -> &'a str {
    core::str::from_utf8_unchecked(bytes(data, length))
}

/// Ends the call into the module with a panic that has no place in the
/// program's source.
#[cold]
pub(crate) fn fail(message: &str) -> ! {
    // Safety: the host reads the message.
    unsafe { host::panic(message.as_ptr(), message.len(), core::ptr::null(), 0, 0, 0) }
}

#[cold]
pub(crate) fn fail_at(message: &[u8], file: *const u8, file_length: usize, line: u32, column: u32) -> ! {
    // Safety: the host reads both texts.
    unsafe { host::panic(message.as_ptr(), message.len(), file, file_length, line, column) }
}

pub(crate) fn emit(bytes: &[u8]) {
    // Safety: the host reads the text.
    unsafe { host::print(bytes.as_ptr(), bytes.len()) }
}

#[export_name = "codira.panic"]
unsafe extern "C" fn panic(
    message: *const u8,
    message_length: usize,
    file: *const u8,
    file_length: usize,
    line: u32,
    column: u32,
) {
    fail_at(bytes(message, message_length), file, file_length, line, column)
}

#[export_name = "codira.panic_index_out_of_bounds"]
unsafe extern "C" fn panic_index_out_of_bounds(
    index: u64,
    index_is_signed: u8,
    length: u64,
    file: *const u8,
    file_length: usize,
    line: u32,
    column: u32,
) {
    let mut message = format::Small::new();
    message.put(b"index out of bounds: the length is ");
    message.integer(length, false);
    message.put(b" but the index is ");
    message.integer(index, index_is_signed != 0);
    fail_at(message.as_bytes(), file, file_length, line, column)
}

/// The stack pointer reached the end of the stack it is on.
#[no_mangle]
#[cold]
extern "C" fn codira_stack_overflow() -> ! {
    fail("stack overflow: the call depth used up the stack")
}

#[export_name = "codira.print_str"]
unsafe extern "C" fn print_str(data: *const u8, length: usize) {
    emit(bytes(data, length));
}

fn print_small(write: impl FnOnce(&mut format::Small)) {
    let mut small = format::Small::new();
    write(&mut small);
    emit(small.as_bytes());
}

#[export_name = "codira.print_i64"]
extern "C" fn print_i64(value: i64) {
    print_small(|s| s.integer(value as u64, true));
}

#[export_name = "codira.print_u64"]
extern "C" fn print_u64(value: u64) {
    print_small(|s| s.integer(value, false));
}

#[export_name = "codira.print_i128"]
extern "C" fn print_i128(low: u64, high: u64) {
    print_small(|s| s.wide_integer(low, high, true));
}

#[export_name = "codira.print_u128"]
extern "C" fn print_u128(low: u64, high: u64) {
    print_small(|s| s.wide_integer(low, high, false));
}

#[export_name = "codira.print_f32"]
extern "C" fn print_f32(value: f32) {
    print_small(|s| s.float(f64::from(value), true));
}

#[export_name = "codira.print_f64"]
extern "C" fn print_f64(value: f64) {
    print_small(|s| s.float(value, false));
}

#[export_name = "codira.print_bool"]
extern "C" fn print_bool(value: u8) {
    emit(if value != 0 { b"true" } else { b"false" });
}

/// Ends the call of a `main` that returned an `Err`.
#[export_name = "codira.exit_with_error"]
unsafe extern "C" fn exit_with_error(data: *const u8, length: usize) {
    fail_at(bytes(data, length), b"Error".as_ptr(), 5, 0, 0)
}

// What `std` calls directly.

#[no_mangle]
unsafe extern "C" fn codira_write_stderr(data: usize, length: usize) {
    emit(bytes(data as *const u8, length));
}

#[no_mangle]
extern "C" fn codira_abort() -> ! {
    fail("aborted")
}

#[no_mangle]
extern "C" fn codira_exit(_code: i32) -> ! {
    fail("the program asked to exit, and a page has no process to end")
}

#[no_mangle]
extern "C" fn codira_is_debug() -> u32 {
    0
}

#[no_mangle]
unsafe extern "C" fn codira_json_format_f64(value: f64, out: usize) -> usize {
    if out == 0 {
        return 0;
    }
    format::json_float(value, out as *mut u8)
}

/// Seconds since the Unix epoch by the wall clock.
#[no_mangle]
extern "C" fn codira_time_now() -> f64 {
    unsafe { host::clock(0) / 1000.0 }
}

/// Nanoseconds by a monotonic clock.
#[no_mangle]
extern "C" fn codira_time_monotonic_ns() -> u64 {
    (unsafe { host::clock(1) } * 1_000_000.0) as u64
}

// The locks of `std.sync.lock`: a page runs on one thread, so a lock is
// always free when it is asked for.

#[no_mangle]
extern "C" fn codira_lock_new(_leaf: u64) -> u64 {
    0
}

#[no_mangle]
extern "C" fn codira_lock_acquire(_id: u64) {}

#[no_mangle]
extern "C" fn codira_lock_release(_id: u64) {}

/// Nothing else runs while a page waits, so nothing could ever wake it.
#[no_mangle]
extern "C" fn codira_lock_wait(_id: u64) {
    fail("waiting for work that only the waiting code could finish")
}

#[no_mangle]
extern "C" fn codira_lock_notify(_id: u64) {}

/// A fresh hash key for a `Map`: two `u64` words written to `out`, which a
/// page cannot guess.
#[no_mangle]
unsafe extern "C" fn codira_random_hash_key(out: usize) -> bool {
    if out == 0 {
        return false;
    }
    let word = || (u64::from(host::entropy()) << 32) | u64::from(host::entropy());
    core::ptr::write_unaligned(out as *mut u64, word());
    core::ptr::write_unaligned((out + 8) as *mut u64, word());
    true
}

// Lazily initialised constants. A cell is a zeroed global the compiler
// emits: a 16-byte header, whose first word is the state, then the value.

const RUNNING: u32 = 1;
const DONE: u32 = 2;

/// 1 when this reader must run the initializer and then call `lazy_done`; 0
/// when the value is there.
#[export_name = "codira.lazy_enter"]
unsafe extern "C" fn lazy_enter(cell: *mut u32) -> u32 {
    match *cell {
        DONE => 0,
        RUNNING => fail("a constant's initializer reads the constant it initializes"),
        _ => {
            *cell = RUNNING;
            1
        }
    }
}

#[export_name = "codira.lazy_done"]
unsafe extern "C" fn lazy_done(cell: *mut u32) {
    *cell = DONE;
}

/// A growable list of words outside the collected heap.
pub(crate) struct Words {
    data: *mut u32,
    pub(crate) length: usize,
    capacity: usize,
}

impl Words {
    pub(crate) const fn new() -> Words {
        Words {
            data: core::ptr::null_mut(),
            length: 0,
            capacity: 0,
        }
    }

    pub(crate) unsafe fn push(&mut self, word: u32) {
        if self.length == self.capacity {
            let blocks = (self.capacity * 8).div_ceil(heap::BLOCK).max(1);
            let data = heap::take_blocks(blocks).cast::<u32>();
            if self.capacity != 0 {
                core::ptr::copy_nonoverlapping(self.data, data, self.length);
                heap::give_blocks(self.data.cast());
            }
            self.data = data;
            self.capacity = blocks * heap::BLOCK / 4;
        }
        self.data.add(self.length).write(word);
        self.length += 1;
    }

    pub(crate) unsafe fn pop(&mut self) -> Option<u32> {
        if self.length == 0 {
            return None;
        }
        self.length -= 1;
        Some(self.data.add(self.length).read())
    }

    pub(crate) unsafe fn at(&mut self, index: usize) -> *mut u32 {
        self.data.add(index)
    }
}

/// The class instances whose debug form is being written, innermost last.
static mut IN_PROGRESS: Words = Words::new();

#[export_name = "codira.debug_enter"]
unsafe extern "C" fn debug_enter(object: u32) -> u8 {
    let stack = &mut *addr_of_mut!(IN_PROGRESS);
    for index in 0..stack.length {
        if *stack.at(index) == object {
            return 0;
        }
    }
    stack.push(object);
    1
}

#[export_name = "codira.debug_leave"]
unsafe extern "C" fn debug_leave() {
    (*addr_of_mut!(IN_PROGRESS)).pop();
}

/// Nothing above should panic; the compiler still asks for this.
#[panic_handler]
fn unreachable_panic(_: &core::panic::PanicInfo<'_>) -> ! {
    core::arch::wasm32::unreachable()
}

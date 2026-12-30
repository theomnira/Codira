//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - The runtime of a standalone executable that needs no garbage collector:
//!   the process entry point, printing, and panic reports, over raw Linux
//!   system calls. No C library, no threads, no allocation.
//!
//! Each function here is the counterpart of the one with the same name in
//! `codira_runtime::builtins`, and must behave the same: the tests of
//! `codira build --exe` run every program on both and compare output, error
//! output and exit status. The linker keeps only the functions a program
//! calls.
//!
//! Not the same, on purpose: a stack overflow ends the process with SIGSEGV
//! and no message.
#![no_std]
#![no_main]

use core::{
    arch::{asm, global_asm},
    fmt::Write,
    ptr::{addr_of, addr_of_mut},
};

const SYS_WRITE: usize = 1;
const SYS_RT_SIGACTION: usize = 13;
const SYS_EXIT_GROUP: usize = 231;
const EINTR: isize = -4;
const SIGPIPE: usize = 13;
const SIG_IGN: usize = 1;

// The kernel enters with the stack pointer at `argc` and no return address.
global_asm!(
    ".globl _start",
    ".hidden _DYNAMIC",
    ".hidden __ehdr_start",
    ".section .text._start,\"ax\",@progbits",
    ".type _start,@function",
    "_start:",
    "xor ebp, ebp",
    "lea rdi, [rip + __ehdr_start]",
    "lea rsi, [rip + _DYNAMIC]",
    "and rsp, -16",
    "call {start}",
    "ud2",
    ".size _start, . - _start",
    ".text",
    start = sym start,
);

extern "C" {
    #[link_name = "codira.main"]
    fn user_main() -> i32;
}

/// Makes a system call.
///
/// # Safety
///
/// The arguments must be what the kernel expects for `number`.
unsafe fn syscall(number: usize, a: usize, b: usize, c: usize, d: usize) -> isize {
    let result;
    asm!(
        "syscall",
        inlateout("rax") number as isize => result,
        in("rdi") a,
        in("rsi") b,
        in("rdx") c,
        in("r10") d,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack),
    );
    result
}

// What the compiler calls for copies, fills and comparisons. The first three
// are the processor's own string instructions, so that the compiler cannot
// turn a loop here into a call to the function it is in.

#[no_mangle]
unsafe extern "C" fn memcpy(to: *mut u8, from: *const u8, count: usize) -> *mut u8 {
    asm!(
        "rep movsb",
        inout("rcx") count => _,
        inout("rdi") to => _,
        inout("rsi") from => _,
        options(nostack, preserves_flags),
    );
    to
}

#[no_mangle]
unsafe extern "C" fn memmove(to: *mut u8, from: *const u8, count: usize) -> *mut u8 {
    if (to as usize).wrapping_sub(from as usize) >= count {
        return memcpy(to, from, count);
    }
    // The destination starts inside the source: copy from the end.
    asm!(
        "std",
        "rep movsb",
        "cld",
        inout("rcx") count => _,
        inout("rdi") to.wrapping_add(count).wrapping_sub(1) => _,
        inout("rsi") from.wrapping_add(count).wrapping_sub(1) => _,
        options(nostack),
    );
    to
}

#[no_mangle]
unsafe extern "C" fn memset(to: *mut u8, value: i32, count: usize) -> *mut u8 {
    asm!(
        "rep stosb",
        inout("rcx") count => _,
        inout("rdi") to => _,
        in("al") value as u8,
        options(nostack, preserves_flags),
    );
    to
}

#[no_mangle]
unsafe extern "C" fn memcmp(a: *const u8, b: *const u8, count: usize) -> i32 {
    let mut at = 0;
    while at < count {
        let (x, y) = (*a.add(at), *b.add(at));
        if x != y {
            return i32::from(x) - i32::from(y);
        }
        at += 1;
    }
    0
}

#[no_mangle]
unsafe extern "C" fn bcmp(a: *const u8, b: *const u8, count: usize) -> i32 {
    memcmp(a, b, count)
}

const DT_NULL: usize = 0;
const DT_RELA: usize = 7;
const DT_RELASZ: usize = 8;
const R_X86_64_RELATIVE: usize = 8;

/// Runs the program: relocates it, calls its `main`, exits.
///
/// The executable is position-independent, so that the kernel can load it at
/// a random address, and has no dynamic loader; the only relocations the
/// linker leaves in it are relative ones, applied here. Until that is done,
/// nothing may read a pointer from initialized data.
unsafe extern "C" fn start(base: *mut u8, mut dynamic: *const [usize; 2]) -> ! {
    let mut table = 0;
    let mut size = 0;
    loop {
        let [tag, value] = *dynamic;
        match tag {
            DT_NULL => break,
            DT_RELA => table = value,
            DT_RELASZ => size = value,
            _ => {}
        }
        dynamic = dynamic.add(1);
    }
    let mut entry = base.add(table) as *const [usize; 3];
    let end = base.add(table + size) as *const [usize; 3];
    while entry < end {
        let [offset, info, addend] = *entry;
        if info != R_X86_64_RELATIVE {
            exit(127);
        }
        (base.add(offset) as *mut usize).write_unaligned(base as usize + addend);
        entry = entry.add(1);
    }

    // As every Rust program, and so the full runtime, starts: a closed pipe
    // is a failed write, not a signal that kills the process.
    let ignore: [usize; 4] = [SIG_IGN, 0, 0, 0];
    syscall(SYS_RT_SIGACTION, SIGPIPE, ignore.as_ptr() as usize, 0, 8);

    let status = user_main();
    flush(1);
    exit(status)
}

fn exit(status: i32) -> ! {
    loop {
        // Safety: ends the process; it does not return.
        unsafe { syscall(SYS_EXIT_GROUP, status as usize, 0, 0, 0) };
    }
}

/// Writes all of `bytes`. A failure is ignored, as the full runtime ignores
/// it: `app | head` must not turn a `println` into a crash.
fn write_all(fd: usize, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // Safety: the slice is readable for its length.
        let n = unsafe { syscall(SYS_WRITE, fd, bytes.as_ptr() as usize, bytes.len(), 0) };
        if n == EINTR {
            continue;
        }
        if n <= 0 {
            return;
        }
        bytes = bytes.get(n as usize..).unwrap_or(&[]);
    }
}

const CAPACITY: usize = 1024;

/// Output waiting to be written. The program has one thread.
static mut BUFFER: [u8; CAPACITY] = [0; CAPACITY];
static mut LENGTH: usize = 0;

fn flush(fd: usize) {
    // Safety: one thread, and `write_all` does not come back here.
    unsafe {
        let length = LENGTH;
        LENGTH = 0;
        write_all(
            fd,
            core::slice::from_raw_parts(addr_of!(BUFFER) as *const u8, length),
        );
    }
}

fn buffer(fd: usize, bytes: &[u8]) {
    // Safety: one thread; the copy stays inside the buffer, because what
    // does not fit was written out first or is written directly.
    unsafe {
        if bytes.len() > CAPACITY - LENGTH {
            flush(fd);
        }
        if bytes.len() >= CAPACITY {
            write_all(fd, bytes);
            return;
        }
        core::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            (addr_of_mut!(BUFFER) as *mut u8).add(LENGTH),
            bytes.len(),
        );
        LENGTH += bytes.len();
    }
}

/// Prints `bytes`: complete lines at once, the rest when its line ends or the
/// program does.
fn emit(bytes: &[u8]) {
    let mut lines = bytes.len();
    while lines > 0 && bytes[lines - 1] != b'\n' {
        lines -= 1;
    }
    let (complete, rest) = bytes.split_at(lines);
    if !complete.is_empty() {
        buffer(1, complete);
        flush(1);
    }
    buffer(1, rest);
}

/// The bytes the compiler describes by an address and a length. An empty
/// string may have a null address.
///
/// # Safety
///
/// `data` must point to `length` readable bytes.
unsafe fn bytes<'a>(data: *const u8, length: usize) -> &'a [u8] {
    if length == 0 || data.is_null() {
        return &[];
    }
    core::slice::from_raw_parts(data, length)
}

/// Passes `value` in decimal to `out`.
fn decimal(out: fn(&[u8]), negative: bool, mut value: u64) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 || at == 0 {
            break;
        }
    }
    if negative {
        out(b"-");
    }
    out(&digits[at..]);
}

fn decimal_wide(negative: bool, value: u128) {
    const PIECE: u128 = 10_000_000_000_000_000_000;
    let mut digits = [0u8; 39];
    let mut at = digits.len();
    let mut rest = value;
    loop {
        // Nineteen digits at a time, so that the wide division runs at most
        // three times.
        let mut piece = (rest % PIECE) as u64;
        rest /= PIECE;
        for _ in 0..19 {
            if at == 0 || (rest == 0 && piece == 0 && at < digits.len()) {
                break;
            }
            at -= 1;
            digits[at] = b'0' + (piece % 10) as u8;
            piece /= 10;
        }
        if rest == 0 {
            break;
        }
    }
    if negative {
        emit(b"-");
    }
    emit(&digits[at..]);
}

#[export_name = "codira.print_str"]
extern "C" fn print_str(data: *const u8, length: usize) {
    // Safety: the compiler passes the two halves of a `str`.
    emit(unsafe { bytes(data, length) });
}

#[export_name = "codira.print_i64"]
extern "C" fn print_i64(value: i64) {
    decimal(emit, value < 0, value.unsigned_abs());
}

#[export_name = "codira.print_u64"]
extern "C" fn print_u64(value: u64) {
    decimal(emit, false, value);
}

#[export_name = "codira.print_i128"]
extern "C" fn print_i128(low: u64, high: u64) {
    let value = ((u128::from(high) << 64) | u128::from(low)) as i128;
    decimal_wide(value < 0, value.unsigned_abs());
}

#[export_name = "codira.print_u128"]
extern "C" fn print_u128(low: u64, high: u64) {
    decimal_wide(false, (u128::from(high) << 64) | u128::from(low));
}

#[export_name = "codira.print_bool"]
extern "C" fn print_bool(value: u8) {
    emit(if value != 0 { b"true" } else { b"false" });
}

struct Stdout;

impl Write for Stdout {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        emit(text.as_bytes());
        Ok(())
    }
}

// Floats go through the same formatter as in the full runtime, so that they
// print the same digits.

#[export_name = "codira.print_f32"]
extern "C" fn print_f32(value: f32) {
    let _ignored = write!(Stdout, "{value:?}");
}

#[export_name = "codira.print_f64"]
extern "C" fn print_f64(value: f64) {
    let _ignored = write!(Stdout, "{value:?}");
}

#[export_name = "codira.str_eq"]
extern "C" fn str_eq(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> u8 {
    // Safety: both are the two halves of a `str`.
    u8::from(unsafe { bytes(a, a_length) == bytes(b, b_length) })
}

// The operations on text that allocate nothing. Every pointer and length is
// the two halves of a `str`, whose bytes are UTF-8.

/// # Safety
///
/// As for [`bytes`], and the bytes must be UTF-8.
unsafe fn text<'a>(data: *const u8, length: usize) -> &'a str {
    core::str::from_utf8_unchecked(bytes(data, length))
}

fn offset(found: Option<usize>) -> i64 {
    match found {
        Some(at) => at as i64,
        None => -1,
    }
}

#[export_name = "codira.string_eq"]
extern "C" fn string_eq(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> u8 {
    str_eq(a, a_length, b, b_length)
}

#[export_name = "codira.string_cmp"]
extern "C" fn string_cmp(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> i64 {
    unsafe { bytes(a, a_length).cmp(bytes(b, b_length)) as i64 }
}

#[export_name = "codira.string_hash"]
extern "C" fn string_hash(data: *const u8, length: usize) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in unsafe { bytes(data, length) } {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[export_name = "codira.string_char_count"]
extern "C" fn string_char_count(data: *const u8, length: usize) -> usize {
    let mut count = 0;
    for &byte in unsafe { bytes(data, length) } {
        // Every byte but a continuation byte starts a character.
        count += usize::from(byte & 0xc0 != 0x80);
    }
    count
}

#[export_name = "codira.string_find_byte"]
extern "C" fn string_find_byte(data: *const u8, length: usize, byte: u8) -> i64 {
    offset(unsafe { bytes(data, length) }.iter().position(|&b| b == byte))
}

#[export_name = "codira.string_find"]
extern "C" fn string_find(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> i64 {
    offset(unsafe { text(a, a_length).find(text(b, b_length)) })
}

#[export_name = "codira.string_rfind"]
extern "C" fn string_rfind(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> i64 {
    offset(unsafe { text(a, a_length).rfind(text(b, b_length)) })
}

#[export_name = "codira.string_contains"]
extern "C" fn string_contains(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> u8 {
    u8::from(string_find(a, a_length, b, b_length) >= 0)
}

#[export_name = "codira.string_starts_with"]
extern "C" fn string_starts_with(
    a: *const u8,
    a_length: usize,
    b: *const u8,
    b_length: usize,
) -> u8 {
    u8::from(unsafe { bytes(a, a_length).starts_with(bytes(b, b_length)) })
}

#[export_name = "codira.string_ends_with"]
extern "C" fn string_ends_with(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> u8 {
    u8::from(unsafe { bytes(a, a_length).ends_with(bytes(b, b_length)) })
}

#[export_name = "codira.string_trim"]
extern "C" fn string_trim(data: *const u8, length: usize, mode: u8, out: *mut u8) -> usize {
    let whole = unsafe { text(data, length) };
    let trimmed = match mode {
        1 => whole.trim_start(),
        2 => whole.trim_end(),
        _ => whole.trim(),
    };
    let start = if trimmed.is_empty() {
        0
    } else {
        trimmed.as_ptr() as usize - whole.as_ptr() as usize
    };
    // Safety: the compiler passes a slot for a `usize`.
    unsafe { out.cast::<usize>().write_unaligned(start) };
    trimmed.len()
}

fn error(bytes: &[u8]) {
    buffer(2, bytes);
}

/// `panic at file:line:column: `, after what was printed so far.
fn begin_report(file: &[u8], line: u32, column: u32) {
    flush(1);
    error(b"panic at ");
    error(file);
    error(b":");
    decimal(error, false, u64::from(line));
    error(b":");
    decimal(error, false, u64::from(column));
    error(b": ");
}

fn end_report() -> ! {
    error(b"\n");
    flush(2);
    exit(101)
}

#[export_name = "codira.panic"]
extern "C" fn panic(
    message: *const u8,
    message_length: usize,
    file: *const u8,
    file_length: usize,
    line: u32,
    column: u32,
) {
    // Safety: the compiler passes constant strings with their lengths.
    unsafe {
        begin_report(bytes(file, file_length), line, column);
        error(bytes(message, message_length));
    }
    end_report()
}

#[export_name = "codira.panic_index_out_of_bounds"]
extern "C" fn panic_index_out_of_bounds(
    index: u64,
    index_is_signed: u8,
    length: u64,
    file: *const u8,
    file_length: usize,
    line: u32,
    column: u32,
) {
    // Safety: the compiler passes a constant file name with its length.
    begin_report(unsafe { bytes(file, file_length) }, line, column);
    error(b"index out of bounds: the length is ");
    decimal(error, false, length);
    error(b" but the index is ");
    if index_is_signed != 0 {
        decimal(error, (index as i64) < 0, (index as i64).unsigned_abs());
    } else {
        decimal(error, false, index);
    }
    end_report()
}

/// Ends a program whose `main` returned an `Err`.
#[export_name = "codira.exit_with_error"]
extern "C" fn exit_with_error(data: *const u8, length: usize) {
    flush(1);
    error(b"Error: ");
    // Safety: the compiler passes the two halves of a `str`.
    error(unsafe { bytes(data, length) });
    error(b"\n");
    flush(2);
    exit(1)
}

/// Nothing above can panic; the compiler still asks for this.
#[panic_handler]
fn unreachable_panic(_: &core::panic::PanicInfo<'_>) -> ! {
    exit(134)
}

//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Numbers and padded text, by the rules of `codira_runtime::string::format`
//!   (which are Rust's), without Rust's formatter: a program that prints an
//!   integer should not carry it.
//!
//! The digits of a floating-point number come from the host. What it is asked
//! for is exact: the shortest digits that read back, or the exact value
//! rounded to a precision, ties to even.

use crate::text::{append, write, RawString};

/// Text being formatted: on the stack while it fits, as every number does.
pub(crate) struct Small {
    stack: [u8; 72],
    length: usize,
    /// All of the text, once it no longer fits.
    long: *mut u8,
    capacity: usize,
}

impl Small {
    pub(crate) fn new() -> Small {
        Small {
            stack: [0; 72],
            length: 0,
            long: core::ptr::null_mut(),
            capacity: 0,
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        let data = if self.long.is_null() {
            self.stack.as_ptr()
        } else {
            self.long
        };
        // Safety: the first `length` bytes were written.
        unsafe { core::slice::from_raw_parts(data, self.length) }
    }

    /// Room for `extra` more bytes, which the caller writes.
    fn room(&mut self, extra: usize) -> *mut u8 {
        let needed = self.length + extra;
        // Safety: the copy is of the bytes written so far, into a larger run.
        unsafe {
            if !self.long.is_null() || needed > self.stack.len() {
                if needed > self.capacity {
                    let blocks = (needed * 2).div_ceil(crate::heap::BLOCK);
                    let long = crate::heap::take_blocks(blocks);
                    core::ptr::copy_nonoverlapping(self.as_bytes().as_ptr(), long, self.length);
                    self.free();
                    self.long = long;
                    self.capacity = blocks * crate::heap::BLOCK;
                }
                let at = self.long.add(self.length);
                self.length = needed;
                return at;
            }
            let at = self.stack.as_mut_ptr().add(self.length);
            self.length = needed;
            at
        }
    }

    fn free(&mut self) {
        if !self.long.is_null() {
            // Safety: it came from `take_blocks` and is not used again.
            unsafe { crate::heap::give_blocks(self.long) };
        }
    }

    pub(crate) fn put(&mut self, text: &[u8]) {
        let to = self.room(text.len());
        // Safety: `room` made room.
        unsafe { core::ptr::copy_nonoverlapping(text.as_ptr(), to, text.len()) };
    }

    fn byte(&mut self, byte: u8) {
        // Safety: as above.
        unsafe { self.room(1).write(byte) };
    }

    fn repeat(&mut self, c: char, count: usize) {
        let mut buffer = [0; 4];
        let text = c.encode_utf8(&mut buffer).as_bytes();
        for _ in 0..count {
            self.put(text);
        }
    }

    fn digits(&mut self, mut value: u64) {
        let mut buffer = [0u8; 20];
        let mut at = 20;
        loop {
            at -= 1;
            buffer[at] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 || at == 0 {
                break;
            }
        }
        self.put(&buffer[at..]);
    }

    /// `value`, read as an `i64` when `signed`.
    pub(crate) fn integer(&mut self, value: u64, signed: bool) {
        if signed && (value as i64) < 0 {
            self.byte(b'-');
            self.digits((value as i64).unsigned_abs());
        } else {
            self.digits(value);
        }
    }

    /// The decimal digits of a 128-bit magnitude.
    fn wide_digits(&mut self, value: u128) {
        const PIECE: u128 = 10_000_000_000_000_000_000;
        if value >> 64 == 0 {
            return self.digits(value as u64);
        }
        self.wide_digits(value / PIECE);
        // Nineteen digits, zeros in front included.
        let mut piece = (value % PIECE) as u64;
        let to = self.room(19);
        for at in (0..19).rev() {
            // Safety: `room` made room for nineteen bytes.
            unsafe { to.add(at).write(b'0' + (piece % 10) as u8) };
            piece /= 10;
        }
    }

    pub(crate) fn wide_integer(&mut self, low: u64, high: u64, signed: bool) {
        let bits = u128::from(high) << 64 | u128::from(low);
        if signed && (bits as i128) < 0 {
            self.byte(b'-');
            self.wide_digits((bits as i128).unsigned_abs());
        } else {
            self.wide_digits(bits);
        }
    }

    /// What the host makes of `value`.
    fn host(&mut self, value: f64, kind: u32, precision: usize) {
        // Safety: `take` writes the length `number` returned.
        unsafe {
            let length = crate::number(value, kind, precision.min(1 << 20) as u32);
            let to = self.room(length);
            crate::take(to);
        }
    }

    /// The shortest digits that read back, as `to_string()` writes them.
    pub(crate) fn float(&mut self, value: f64, single: bool) {
        self.host(value, if single { SHORTEST | SINGLE } else { SHORTEST }, 0);
    }
}

impl Drop for Small {
    fn drop(&mut self) {
        self.free();
    }
}

// The kinds of `host::number`.
const SHORTEST: u32 = 0;
const FIXED: u32 = 1;
const EXPONENT: u32 = 2;
const EXPONENT_FIXED: u32 = 3;
const JSON: u32 = 4;
/// The number is an `f32`.
const SINGLE: u32 = 8;

/// The JSON text of `value` at `out` (at most 32 bytes); returns its length.
pub(crate) unsafe fn json_float(value: f64, out: *mut u8) -> usize {
    let length = crate::number(value, JSON, 0);
    crate::take(out);
    length
}

#[derive(Clone, Copy, PartialEq)]
enum Align {
    Default,
    Left,
    Center,
    Right,
}

/// A format spec, decoded (see `codira_hir::FormatSpec::abi_flags`).
struct Spec {
    fill: char,
    align: Align,
    plus: bool,
    alternate: bool,
    zero: bool,
    width: usize,
    precision: Option<usize>,
    kind: u32,
}

const LOWER_HEX: u32 = 2;
const UPPER_HEX: u32 = 3;
const OCTAL: u32 = 4;
const BINARY: u32 = 5;
const LOWER_EXP: u32 = 6;
const UPPER_EXP: u32 = 7;

impl Spec {
    fn decode(fill: u32, flags: u32, width: i64, precision: i64) -> Spec {
        let count = |value: i64| value.clamp(0, i64::from(u32::MAX >> 2)) as usize;
        Spec {
            fill: char::from_u32(fill).unwrap_or(' '),
            align: match flags & 3 {
                0 => Align::Default,
                1 => Align::Left,
                2 => Align::Center,
                _ => Align::Right,
            },
            plus: flags & 1 << 2 != 0,
            alternate: flags & 1 << 3 != 0,
            zero: flags & 1 << 4 != 0,
            width: if flags & 1 << 5 != 0 { count(width) } else { 0 },
            precision: (flags & 1 << 6 != 0).then(|| count(precision)),
            kind: flags >> 8 & 0xff,
        }
    }

    /// `parts` padded to the width; `length` is theirs in characters.
    fn pad(&self, out: &mut Small, parts: &[&[u8]], length: usize, default: Align) {
        let padding = self.width.saturating_sub(length);
        let align = if self.align == Align::Default {
            default
        } else {
            self.align
        };
        let before = match align {
            Align::Right => padding,
            Align::Center => padding / 2,
            _ => 0,
        };
        out.repeat(self.fill, before);
        for part in parts {
            out.put(part);
        }
        out.repeat(self.fill, padding - before);
    }

    /// A number: with `0`, zeros go between the sign and the digits.
    fn number(&self, out: &mut Small, sign: &[u8], prefix: &[u8], digits: &[u8]) {
        let length = sign.len() + prefix.len() + digits.len();
        if self.zero {
            out.put(sign);
            out.put(prefix);
            out.repeat('0', self.width.saturating_sub(length));
            out.put(digits);
        } else {
            self.pad(out, &[sign, prefix, digits], length, Align::Right);
        }
    }
}

fn radix(out: &mut Small, mut value: u128, bits: u32, upper: bool) {
    let mut buffer = [0u8; 128];
    let mut at = 128;
    loop {
        at -= 1;
        let digit = value as u8 & ((1 << bits) - 1);
        buffer[at] = match digit {
            0..=9 => b'0' + digit,
            _ if upper => b'A' - 10 + digit,
            _ => b'a' - 10 + digit,
        };
        value >>= bits;
        if value == 0 || at == 0 {
            break;
        }
    }
    out.put(&buffer[at..]);
}

/// The exponent form of an integer, whose digits are `all`.
fn integer_exponent(out: &mut Small, all: &[u8], precision: Option<usize>, letter: u8) {
    let mut exponent = all.len() - 1;
    let mut kept = [0u8; 40];
    kept[..all.len()].copy_from_slice(all);
    let length = match precision {
        Some(precision) => (precision + 1).min(all.len()),
        None => all.iter().rposition(|&d| d != b'0').map_or(1, |at| at + 1),
    };
    if length < all.len() && precision.is_some() {
        // Round half to even.
        let rest = &all[length..];
        let up = rest[0] > b'5'
            || rest[0] == b'5'
                && (rest[1..].iter().any(|&d| d != b'0') || (all[length - 1] - b'0') % 2 == 1);
        if up {
            let mut at = length;
            loop {
                if at == 0 {
                    // 9.99 became 10.0.
                    kept[0] = b'1';
                    exponent += 1;
                    break;
                }
                at -= 1;
                if kept[at] == b'9' {
                    kept[at] = b'0';
                } else {
                    kept[at] += 1;
                    break;
                }
            }
        }
    }
    let zeros = precision.map_or(0, |precision| precision + 1 - length);
    out.byte(kept[0]);
    if length > 1 || zeros > 0 {
        out.byte(b'.');
    }
    out.put(&kept[1..length]);
    out.repeat('0', zeros);
    out.byte(letter);
    out.digits(exponent as u64);
}

#[export_name = "codira.string_append_format_int"]
unsafe extern "C" fn string_append_format_int(
    buf: crate::heap::Array,
    start: usize,
    length: usize,
    low: u64,
    high: u64,
    signed: u8,
    bits: u32,
    fill: u32,
    flags: u32,
    width: i64,
    precision: i64,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let spec = Spec::decode(fill, flags, width, precision);
    let value = u128::from(high) << 64 | u128::from(low);
    let negative = signed != 0 && (value as i128) < 0;
    let magnitude = if negative {
        (value as i128).unsigned_abs()
    } else {
        value
    };
    let raw = if bits >= 128 {
        value
    } else {
        value & ((1 << bits) - 1)
    };
    let mut digits = Small::new();
    let mut prefix: &[u8] = b"";
    match spec.kind {
        LOWER_HEX | UPPER_HEX => {
            radix(&mut digits, raw, 4, spec.kind == UPPER_HEX);
            prefix = b"0x";
        }
        OCTAL => {
            octal(&mut digits, raw);
            prefix = b"0o";
        }
        BINARY => {
            radix(&mut digits, raw, 1, false);
            prefix = b"0b";
        }
        LOWER_EXP | UPPER_EXP => {
            let mut all = Small::new();
            all.wide_digits(magnitude);
            let letter = if spec.kind == LOWER_EXP { b'e' } else { b'E' };
            integer_exponent(&mut digits, all.as_bytes(), spec.precision, letter);
        }
        _ => digits.wide_digits(magnitude),
    }
    // The radix forms print the bits, which have no sign.
    let sign: &[u8] = if negative && prefix.is_empty() {
        b"-"
    } else if spec.plus {
        b"+"
    } else {
        b""
    };
    if !spec.alternate {
        prefix = b"";
    }
    let mut formatted = Small::new();
    spec.number(&mut formatted, sign, prefix, digits.as_bytes());
    write(out, append(buf, start, length, formatted.as_bytes(), ty));
}

fn octal(out: &mut Small, mut value: u128) {
    let mut buffer = [0u8; 43];
    let mut at = 43;
    loop {
        at -= 1;
        buffer[at] = b'0' + (value as u8 & 7);
        value >>= 3;
        if value == 0 || at == 0 {
            break;
        }
    }
    out.put(&buffer[at..]);
}

#[export_name = "codira.string_append_format_float"]
unsafe extern "C" fn string_append_format_float(
    buf: crate::heap::Array,
    start: usize,
    length: usize,
    value: f64,
    is_f32: u8,
    fill: u32,
    flags: u32,
    width: i64,
    precision: i64,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let spec = Spec::decode(fill, flags, width, precision);
    // NaN has no sign, as in Rust; negative zero has one.
    let negative = value.is_sign_negative() && !value.is_nan();
    let kind = match (spec.kind, spec.precision) {
        (LOWER_EXP | UPPER_EXP, None) => EXPONENT,
        (LOWER_EXP | UPPER_EXP, Some(_)) => EXPONENT_FIXED,
        (_, Some(_)) => FIXED,
        (_, None) => SHORTEST,
    };
    let mut digits = Small::new();
    digits.host(
        value.abs(),
        if is_f32 != 0 { kind | SINGLE } else { kind },
        spec.precision.unwrap_or(0),
    );
    let sign: &[u8] = if negative {
        b"-"
    } else if spec.plus && !value.is_nan() {
        b"+"
    } else {
        b""
    };
    let mut upper = [0u8; 40];
    let mut text = digits.as_bytes();
    if spec.kind == UPPER_EXP && text.len() <= upper.len() && value.is_finite() {
        upper[..text.len()].copy_from_slice(text);
        upper.make_ascii_uppercase();
        text = &upper[..text.len()];
    }
    let mut formatted = Small::new();
    spec.number(&mut formatted, sign, b"", text);
    write(out, append(buf, start, length, formatted.as_bytes(), ty));
}

#[export_name = "codira.string_append_format_text"]
unsafe extern "C" fn string_append_format_text(
    buf: crate::heap::Array,
    start: usize,
    length: usize,
    data: *const u8,
    data_length: usize,
    fill: u32,
    flags: u32,
    width: i64,
    precision: i64,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let spec = Spec::decode(fill, flags, width, precision);
    let mut source = crate::text(data, data_length);
    if let Some(precision) = spec.precision {
        if let Some((end, _)) = source.char_indices().nth(precision) {
            source = source.get_unchecked(..end);
        }
    }
    let characters = crate::text::count(source.as_bytes());
    if spec.width <= characters {
        write(out, append(buf, start, length, source.as_bytes(), ty));
        return;
    }
    let mut formatted = Small::new();
    spec.pad(
        &mut formatted,
        &[source.as_bytes()],
        characters,
        Align::Left,
    );
    write(out, append(buf, start, length, formatted.as_bytes(), ty));
}

/// Appends the text quoted as a Codira string literal.
#[export_name = "codira.debug_quote"]
unsafe extern "C" fn debug_quote(
    buf: crate::heap::Array,
    start: usize,
    length: usize,
    data: *const u8,
    data_length: usize,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let mut quoted = Small::new();
    quoted.byte(b'"');
    for &byte in crate::bytes(data, data_length) {
        let named = match byte {
            b'"' | b'\\' => byte,
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            0 => b'0',
            _ => 0,
        };
        if named != 0 {
            quoted.put(&[b'\\', named]);
        } else if byte < 32 || byte == 127 {
            quoted.put(b"\\x");
            if byte < 16 {
                quoted.byte(b'0');
            }
            radix(&mut quoted, u128::from(byte), 4, false);
        } else {
            quoted.byte(byte);
        }
    }
    quoted.byte(b'"');
    write(out, append(buf, start, length, quoted.as_bytes(), ty));
}

/// Appends a line break and `depth` levels of four spaces.
#[export_name = "codira.debug_newline"]
unsafe extern "C" fn debug_newline(
    buf: crate::heap::Array,
    start: usize,
    length: usize,
    depth: i64,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let mut line = Small::new();
    line.byte(b'\n');
    line.repeat(' ', depth.clamp(0, 1 << 20) as usize * 4);
    write(out, append(buf, start, length, line.as_bytes(), ty));
}

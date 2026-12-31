//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Strings: the `codira.string_*` functions, with the representation and
//!   the meaning `codira_runtime::string` documents.
//!
//! There is one thread, so every buffer is one any code may append to: its
//! owner word is always 0.
//!
//! A function that allocates and then reads its arguments again relies on
//! its caller to keep them alive, which compiled code does: the arguments of
//! a call are in the caller's frame record while the call runs.

use crate::{
    bytes, fail, fail_at,
    format::Small,
    heap::{array_grow, new_array, Array, ArrayHeader},
    text,
};

/// A `String` value.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RawString {
    pub(crate) buf: Array,
    pub(crate) start: usize,
    pub(crate) length: usize,
}

/// The bytes at the start of a buffer that hold its owner word.
const OWNER: usize = 8;

unsafe fn elements(array: Array) -> *mut u8 {
    (*array).add(1).cast()
}

unsafe fn data_of(s: RawString) -> *mut u8 {
    elements(s.buf).add(s.start)
}

pub(crate) unsafe fn write(out: *mut RawString, value: RawString) {
    out.write_unaligned(value);
}

/// An array with room for `capacity` elements that holds `length`.
unsafe fn array(ty: u32, capacity: usize, length: usize) -> Array {
    let array = new_array(ty as *const _, capacity, 0);
    (**array).length = length;
    array
}

/// A new string of `length` bytes the caller writes, in a buffer with room
/// for `capacity`.
unsafe fn buffer(ty: u32, capacity: usize, length: usize) -> RawString {
    let Some(total) = capacity.max(length).checked_add(OWNER) else {
        fail("a string would be larger than memory")
    };
    RawString {
        buf: array(ty, total, OWNER + length),
        start: OWNER,
        length,
    }
}

unsafe fn string(ty: u32, content: &[u8]) -> RawString {
    let value = buffer(ty, content.len(), content.len());
    core::ptr::copy_nonoverlapping(content.as_ptr(), data_of(value), content.len());
    value
}

/// `s` with `extra` after it: in its buffer when it ends where the buffer's
/// used part does and there is room, else in a new one.
pub(crate) unsafe fn append(
    buf: Array,
    start: usize,
    length: usize,
    extra: &[u8],
    ty: u32,
) -> RawString {
    if extra.is_empty() {
        return RawString { buf, start, length };
    }
    let Some(needed) = length.checked_add(extra.len()) else {
        fail("a string would be larger than memory")
    };
    let end = start + length;
    let header: &mut ArrayHeader = &mut **buf;
    let growing = header.length == end;
    if growing && header.capacity - end >= extra.len() {
        header.length = end + extra.len();
        core::ptr::copy_nonoverlapping(extra.as_ptr(), elements(buf).add(end), extra.len());
        return RawString {
            buf,
            start,
            length: needed,
        };
    }
    let capacity = if growing {
        needed.max(length.saturating_mul(2)).max(32)
    } else {
        needed
    };
    let value = buffer(ty, capacity, needed);
    let to = data_of(value);
    core::ptr::copy_nonoverlapping(elements(buf).add(start), to, length);
    core::ptr::copy_nonoverlapping(extra.as_ptr(), to.add(length), extra.len());
    value
}

#[export_name = "codira.string_from_bytes"]
unsafe extern "C" fn string_from_bytes(
    data: *const u8,
    length: usize,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    write(out, string(ty, bytes(data, length)));
}

#[export_name = "codira.string_append"]
unsafe extern "C" fn string_append(
    buf: Array,
    start: usize,
    length: usize,
    data: *const u8,
    data_length: usize,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    write(out, append(buf, start, length, bytes(data, data_length), ty));
}

#[export_name = "codira.string_concat"]
unsafe extern "C" fn string_concat(
    a: *const u8,
    a_length: usize,
    b: *const u8,
    b_length: usize,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let value = buffer(ty, 0, a_length.saturating_add(b_length));
    core::ptr::copy_nonoverlapping(a, data_of(value), a_length);
    core::ptr::copy_nonoverlapping(b, data_of(value).add(a_length), b_length);
    write(out, value);
}

#[export_name = "codira.string_with_capacity"]
unsafe extern "C" fn string_with_capacity(
    capacity: usize,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    write(out, buffer(ty, capacity, 0));
}

#[export_name = "codira.string_append_int"]
unsafe extern "C" fn string_append_int(
    buf: Array,
    start: usize,
    length: usize,
    low: u64,
    high: u64,
    signed: u8,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let mut digits = Small::new();
    digits.wide_integer(low, high, signed != 0);
    write(out, append(buf, start, length, digits.as_bytes(), ty));
}

#[export_name = "codira.string_append_float"]
unsafe extern "C" fn string_append_float(
    buf: Array,
    start: usize,
    length: usize,
    value: f64,
    is_f32: u8,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let mut digits = Small::new();
    digits.float(value, is_f32 != 0);
    write(out, append(buf, start, length, digits.as_bytes(), ty));
}

fn offset(found: Option<usize>) -> i64 {
    match found {
        Some(at) => at as i64,
        None => -1,
    }
}

#[export_name = "codira.string_find_byte"]
unsafe extern "C" fn string_find_byte(data: *const u8, length: usize, byte: u8) -> i64 {
    offset(bytes(data, length).iter().position(|&b| b == byte))
}

#[export_name = "codira.str_eq"]
unsafe extern "C" fn str_eq(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> u8 {
    u8::from(a_length == b_length && equal(a, b, a_length))
}

#[export_name = "codira.string_eq"]
unsafe extern "C" fn string_eq(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> u8 {
    str_eq(a, a_length, b, b_length)
}

/// Whether `length` bytes at `a` and at `b` are the same, eight at a time.
unsafe fn equal(a: *const u8, b: *const u8, length: usize) -> bool {
    let mut at = 0;
    while at + 8 <= length {
        if a.add(at).cast::<u64>().read_unaligned() != b.add(at).cast::<u64>().read_unaligned() {
            return false;
        }
        at += 8;
    }
    while at < length {
        if *a.add(at) != *b.add(at) {
            return false;
        }
        at += 1;
    }
    true
}

#[export_name = "codira.string_cmp"]
unsafe extern "C" fn string_cmp(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> i64 {
    bytes(a, a_length).cmp(bytes(b, b_length)) as i64
}

#[export_name = "codira.string_hash"]
unsafe extern "C" fn string_hash(data: *const u8, length: usize) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes(data, length) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// How many characters valid UTF-8 has: every byte but a continuation byte
/// starts one.
pub(crate) fn count(bytes: &[u8]) -> usize {
    let mut count = 0;
    for &byte in bytes {
        count += usize::from(byte & 0xc0 != 0x80);
    }
    count
}

#[export_name = "codira.string_char_count"]
unsafe extern "C" fn string_char_count(data: *const u8, length: usize) -> usize {
    count(bytes(data, length))
}

/// The first match of `needle` at or after `from`. Shift-and-compare on the
/// first byte: good for the short needles programs search for.
fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let Some(&first) = needle.first() else {
        return Some(from);
    };
    let mut at = from;
    while at + needle.len() <= hay.len() {
        // Safety: the needle fits after `at`.
        unsafe {
            if *hay.get_unchecked(at) == first
                && equal(hay.as_ptr().add(at), needle.as_ptr(), needle.len())
            {
                return Some(at);
            }
        }
        at += 1;
    }
    None
}

#[export_name = "codira.string_find"]
unsafe extern "C" fn string_find(a: *const u8, a_length: usize, b: *const u8, b_length: usize) -> i64 {
    offset(find(bytes(a, a_length), bytes(b, b_length), 0))
}

#[export_name = "codira.string_rfind"]
unsafe extern "C" fn string_rfind(
    a: *const u8,
    a_length: usize,
    b: *const u8,
    b_length: usize,
) -> i64 {
    if b_length > a_length {
        return -1;
    }
    let mut at = a_length - b_length;
    loop {
        if equal(a.add(at), b, b_length) {
            return at as i64;
        }
        if at == 0 {
            return -1;
        }
        at -= 1;
    }
}

#[export_name = "codira.string_contains"]
unsafe extern "C" fn string_contains(
    a: *const u8,
    a_length: usize,
    b: *const u8,
    b_length: usize,
) -> u8 {
    u8::from(string_find(a, a_length, b, b_length) >= 0)
}

#[export_name = "codira.string_starts_with"]
unsafe extern "C" fn string_starts_with(
    a: *const u8,
    a_length: usize,
    b: *const u8,
    b_length: usize,
) -> u8 {
    u8::from(b_length <= a_length && equal(a, b, b_length))
}

#[export_name = "codira.string_ends_with"]
unsafe extern "C" fn string_ends_with(
    a: *const u8,
    a_length: usize,
    b: *const u8,
    b_length: usize,
) -> u8 {
    u8::from(b_length <= a_length && equal(a.add(a_length - b_length), b, b_length))
}

/// Makes the `[String]` of the pieces `next` gives, which it is asked for
/// twice: to count them and to write them. All share `s`'s buffer.
unsafe fn pieces(
    s: RawString,
    ty: u32,
    next: impl Fn(&[u8], usize) -> Option<(usize, usize)>,
) -> Array {
    let whole = |s: RawString| bytes(data_of(s), s.length);
    let mut count = 0;
    let mut from = 0;
    while let Some((_, after)) = next(whole(s), from) {
        count += 1;
        from = after;
    }
    let array = array(ty, count, count);
    let mut slot = elements(array).cast::<RawString>();
    from = 0;
    while let Some((end, after)) = next(whole(s), from) {
        slot.write(RawString {
            buf: s.buf,
            start: s.start + from,
            length: end - from,
        });
        slot = slot.add(1);
        from = after;
    }
    array
}

#[export_name = "codira.string_split"]
unsafe extern "C" fn string_split(
    buf: Array,
    start: usize,
    length: usize,
    separator: *const u8,
    separator_length: usize,
    ty: u32,
    _heap: u32,
    file: *const u8,
    file_length: usize,
    line: u32,
    column: u32,
) -> Array {
    if separator_length == 0 {
        fail_at(
            b"`split` was given an empty separator",
            file,
            file_length,
            line,
            column,
        );
    }
    let separator = bytes(separator, separator_length);
    pieces(RawString { buf, start, length }, ty, |whole, from| {
        if from > whole.len() {
            return None;
        }
        let end = find(whole, separator, from);
        // Past the end once the last piece is given.
        Some(end.map_or((whole.len(), whole.len() + 1), |at| {
            (at, at + separator.len())
        }))
    })
}

#[export_name = "codira.string_lines"]
unsafe extern "C" fn string_lines(
    buf: Array,
    start: usize,
    length: usize,
    ty: u32,
    _heap: u32,
) -> Array {
    pieces(RawString { buf, start, length }, ty, |whole, from| {
        if from >= whole.len() {
            return None;
        }
        Some(match find(whole, b"\n", from) {
            Some(at) if at > from && whole[at - 1] == b'\r' => (at - 1, at + 1),
            Some(at) => (at, at + 1),
            None => (whole.len(), whole.len()),
        })
    })
}

#[export_name = "codira.string_trim"]
unsafe extern "C" fn string_trim(data: *const u8, length: usize, mode: u8, out: *mut usize) -> usize {
    let whole = text(data, length);
    let trimmed = match mode {
        1 => whole.trim_start(),
        2 => whole.trim_end(),
        _ => whole.trim(),
    };
    let start = if trimmed.is_empty() {
        0
    } else {
        trimmed.as_ptr() as usize - data as usize
    };
    out.write_unaligned(start);
    trimmed.len()
}

/// ASCII letters only, as in the native runtime.
#[export_name = "codira.string_change_case"]
unsafe extern "C" fn string_change_case(
    data: *const u8,
    length: usize,
    upper: u8,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let value = string(ty, bytes(data, length));
    let first = if upper != 0 { b'a' } else { b'A' };
    for byte in core::slice::from_raw_parts_mut(data_of(value), length) {
        if byte.wrapping_sub(first) < 26 {
            *byte ^= 0x20;
        }
    }
    write(out, value);
}

/// Where the next match of `from` starts and where to go on. An empty
/// pattern matches before every character and at the end.
fn next_match(whole: &[u8], pattern: &[u8], at: usize) -> Option<usize> {
    if !pattern.is_empty() {
        return find(whole, pattern, at);
    }
    let mut at = at;
    while at < whole.len() && whole[at] & 0xc0 == 0x80 {
        at += 1;
    }
    (at <= whole.len()).then_some(at)
}

#[export_name = "codira.string_replace"]
unsafe extern "C" fn string_replace(
    data: *const u8,
    length: usize,
    pattern: *const u8,
    pattern_length: usize,
    with: *const u8,
    with_length: usize,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let whole = bytes(data, length);
    let pattern = bytes(pattern, pattern_length);
    let after = |at: usize| at + pattern_length.max(1);
    let mut matches = 0;
    let mut at = 0;
    while let Some(found) = next_match(whole, pattern, at) {
        matches += 1;
        at = after(found);
    }
    let total = matches * with_length + length - matches * pattern_length;
    let value = buffer(ty, 0, total);
    let mut to = data_of(value);
    let mut copied = 0;
    let mut at = 0;
    while let Some(found) = next_match(whole, pattern, at) {
        core::ptr::copy_nonoverlapping(data.add(copied), to, found - copied);
        to = to.add(found - copied);
        core::ptr::copy_nonoverlapping(with, to, with_length);
        to = to.add(with_length);
        copied = found + pattern_length;
        at = after(found);
    }
    core::ptr::copy_nonoverlapping(data.add(copied), to, length - copied);
    write(out, value);
}

#[export_name = "codira.string_repeat"]
unsafe extern "C" fn string_repeat(
    data: *const u8,
    length: usize,
    count: u64,
    signed: u8,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    let count = if signed != 0 && (count as i64) < 0 {
        0
    } else {
        count
    };
    let total = match count.checked_mul(length as u64) {
        Some(total) if total < 1 << 31 => total as usize,
        _ => fail("a string would be larger than memory"),
    };
    let value = buffer(ty, 0, total);
    let mut to = data_of(value);
    let end = to.add(total);
    while to < end {
        core::ptr::copy_nonoverlapping(data, to, length);
        to = to.add(length);
    }
    write(out, value);
}

#[export_name = "codira.string_check_slice"]
unsafe extern "C" fn string_check_slice(
    data: *const u8,
    length: usize,
    start: u64,
    start_signed: u8,
    end: u64,
    end_signed: u8,
    file: *const u8,
    file_length: usize,
    line: u32,
    column: u32,
) {
    let whole = text(data, length);
    // A negative index is a large unsigned one.
    let outside = start > length as u64 || end > length as u64;
    if !outside
        && start <= end
        && whole.is_char_boundary(start as usize)
        && whole.is_char_boundary(end as usize)
    {
        return;
    }
    let mut message = Small::new();
    if outside || start > end {
        message.put(b"string slice ");
        message.integer(start, start_signed != 0);
        message.put(b"..");
        message.integer(end, end_signed != 0);
        if outside {
            message.put(b" is out of range for a string of length ");
            message.integer(length as u64, false);
        } else {
            message.put(b" starts after it ends");
        }
    } else {
        let index = if whole.is_char_boundary(start as usize) {
            end
        } else {
            start
        } as usize;
        let mut first = index;
        while !whole.is_char_boundary(first) {
            first -= 1;
        }
        let mut last = index;
        while !whole.is_char_boundary(last) {
            last += 1;
        }
        message.put(b"byte index ");
        message.integer(index as u64, false);
        message.put(b" is not a char boundary; it is inside '");
        message.put(&whole.as_bytes()[first..last]);
        message.put(b"' (bytes ");
        message.integer(first as u64, false);
        message.put(b"..");
        message.integer(last as u64, false);
        message.put(b")");
    }
    fail_at(message.as_bytes(), file, file_length, line, column)
}

#[export_name = "codira.string_parse_i64"]
unsafe extern "C" fn string_parse_i64(data: *const u8, length: usize, out: *mut i64) -> u8 {
    let whole = bytes(data, length);
    let (negative, digits) = match whole {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, whole),
    };
    let mut value: i64 = 0;
    for &byte in digits {
        let digit = byte.wrapping_sub(b'0');
        if digit > 9 {
            return 0;
        }
        // Built up below zero, where the range is one larger.
        value = match value
            .checked_mul(10)
            .and_then(|v| v.checked_sub(i64::from(digit)))
        {
            Some(value) => value,
            None => return 0,
        };
    }
    if digits.is_empty() || (!negative && value == i64::MIN) {
        return 0;
    }
    out.write_unaligned(if negative { value } else { -value });
    1
}

/// Whether Rust reads `text` as a decimal number: digits with at most one
/// point among or around them, and an exponent.
fn is_decimal(text: &[u8]) -> bool {
    let mut at = 0;
    let mut digits = 0;
    let run = |at: &mut usize| {
        let start = *at;
        while *at < text.len() && text[*at].is_ascii_digit() {
            *at += 1;
        }
        *at - start
    };
    digits += run(&mut at);
    if at < text.len() && text[at] == b'.' {
        at += 1;
        digits += run(&mut at);
    }
    if digits == 0 {
        return false;
    }
    if at < text.len() && text[at] | 0x20 == b'e' {
        at += 1;
        if at < text.len() && (text[at] == b'+' || text[at] == b'-') {
            at += 1;
        }
        if run(&mut at) == 0 {
            return false;
        }
    }
    at == text.len()
}

#[export_name = "codira.string_parse_f64"]
unsafe extern "C" fn string_parse_f64(data: *const u8, length: usize, out: *mut f64) -> u8 {
    let whole = bytes(data, length);
    let (negative, rest) = match whole {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, whole),
    };
    let value = if is_decimal(rest) {
        crate::parse(rest.as_ptr(), rest.len())
    } else if rest.eq_ignore_ascii_case(b"inf") || rest.eq_ignore_ascii_case(b"infinity") {
        f64::INFINITY
    } else if rest.eq_ignore_ascii_case(b"nan") {
        f64::NAN
    } else {
        return 0;
    };
    out.write_unaligned(if negative { -value } else { value });
    1
}

unsafe fn formatted(ty: u32, out: *mut RawString, put: impl FnOnce(&mut Small)) {
    let mut small = Small::new();
    put(&mut small);
    write(out, string(ty, small.as_bytes()));
}

#[export_name = "codira.string_from_i64"]
unsafe extern "C" fn string_from_i64(value: i64, ty: u32, _heap: u32, out: *mut RawString) {
    formatted(ty, out, |s| s.integer(value as u64, true));
}

#[export_name = "codira.string_from_u64"]
unsafe extern "C" fn string_from_u64(value: u64, ty: u32, _heap: u32, out: *mut RawString) {
    formatted(ty, out, |s| s.integer(value, false));
}

#[export_name = "codira.string_from_i128"]
unsafe extern "C" fn string_from_i128(
    low: u64,
    high: u64,
    signed: u8,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) {
    formatted(ty, out, |s| s.wide_integer(low, high, signed != 0));
}

#[export_name = "codira.string_from_f64"]
unsafe extern "C" fn string_from_f64(value: f64, ty: u32, _heap: u32, out: *mut RawString) {
    formatted(ty, out, |s| s.float(value, false));
}

#[export_name = "codira.string_from_f32"]
unsafe extern "C" fn string_from_f32(value: f32, ty: u32, _heap: u32, out: *mut RawString) {
    formatted(ty, out, |s| s.float(f64::from(value), true));
}

#[export_name = "codira.string_from_bool"]
unsafe extern "C" fn string_from_bool(value: u8, ty: u32, _heap: u32, out: *mut RawString) {
    write(out, string(ty, if value != 0 { b"true" } else { b"false" }));
}

#[export_name = "codira.string_chars"]
unsafe extern "C" fn string_chars(data: *const u8, length: usize, ty: u32, _heap: u32) -> Array {
    let count = count(bytes(data, length));
    let array = array(ty, count, count);
    let mut slot = elements(array).cast::<u32>();
    for c in text(data, length).chars() {
        slot.write(c as u32);
        slot = slot.add(1);
    }
    array
}

#[export_name = "codira.string_to_bytes"]
unsafe extern "C" fn string_to_bytes(data: *const u8, length: usize, ty: u32, _heap: u32) -> Array {
    let array = array(ty, length, length);
    core::ptr::copy_nonoverlapping(data, elements(array), length);
    array
}

#[export_name = "codira.string_from_utf8"]
unsafe extern "C" fn string_from_utf8(
    from: Array,
    ty: u32,
    _heap: u32,
    out: *mut RawString,
) -> u8 {
    let length = (**from).length;
    if core::str::from_utf8(bytes(elements(from), length)).is_err() {
        return 0;
    }
    // Not moved: only its handle's elements pointer changes, and only when
    // it grows.
    write(out, string(ty, bytes(elements(from), length)));
    1
}

/// Takes the bytes of the array over, leaving it empty: they move up by the
/// owner word in place, into a string buffer that is the array's own memory.
#[export_name = "codira.string_take_utf8"]
unsafe extern "C" fn string_take_utf8(from: Array, ty: u32, heap: u32, out: *mut RawString) -> u8 {
    let length = (**from).length;
    if core::str::from_utf8(bytes(elements(from), length)).is_err() {
        return 0;
    }
    let slot = from.cast::<u32>().sub(1);
    if *slot.add(1) == slot.add(2) as u32 {
        // It never grew: its elements are part of it.
        write(out, string(ty, bytes(elements(from), length)));
        (**from).length = 0;
        return 1;
    }
    if (**from).capacity < length + OWNER {
        array_grow(from, length + OWNER, heap);
    }
    // The new array and the old one change places: the small one with no
    // elements goes to the caller's array.
    let taken = array(ty, 0, 0);
    let own = *taken;
    taken.cast_mut().write(*from);
    from.cast_mut().write(own);
    let data = elements(taken);
    core::ptr::copy(data, data.add(OWNER), length);
    data.cast::<u64>().write_unaligned(0);
    (**taken).length = length + OWNER;
    write(
        out,
        RawString {
            buf: taken,
            start: OWNER,
            length,
        },
    );
    1
}

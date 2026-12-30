//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Sorting, searching and reversing arrays, as `codira_runtime::native_array`
//!   does: integers by value, floats by IEEE 754 `totalOrder`, text by bytes.
//!
//! The native runtime has a sort for each element type. Here there are two,
//! for 4- and 8-byte words, and everything that fits a word is turned into
//! one that sorts the same way, unsigned; what does not fit is sorted in
//! place by one slower sort.

use core::cmp::Ordering;

/// `codira_codegen::ir::body::arrays`'s numbers of the element types.
const I8: u32 = 0;
const I16: u32 = 1;
const I32: u32 = 2;
const I64: u32 = 3;
const I128: u32 = 4;
const U8: u32 = 5;
const U16: u32 = 6;
const U128: u32 = 9;
const F32: u32 = 10;
const F64: u32 = 11;

/// The unsigned number that orders a float's bits as `totalOrder` does, and
/// back.
fn float_key(bits: u64) -> u64 {
    bits ^ (((bits as i64 >> 63) as u64) >> 1) ^ 1 << 63
}

fn float_bits(key: u64) -> u64 {
    let bits = key ^ 1 << 63;
    bits ^ (((bits as i64 >> 63) as u64) >> 1)
}

fn single_key(bits: u32) -> u32 {
    bits ^ (((bits as i32 >> 31) as u32) >> 1) ^ 1 << 31
}

fn single_bits(key: u32) -> u32 {
    let bits = key ^ 1 << 31;
    bits ^ (((bits as i32 >> 31) as u32) >> 1)
}

#[export_name = "codira.array_sort"]
unsafe extern "C" fn array_sort(data: *mut u8, length: usize, kind: u32) {
    if length < 2 {
        return;
    }
    match kind {
        I8 | U8 => sort_bytes(core::slice::from_raw_parts_mut(data, length), kind == I8),
        I32 | F32 | 7 => {
            let words = core::slice::from_raw_parts_mut(data.cast::<u32>(), length);
            let flip = if kind == I32 { 1 << 31 } else { 0 };
            for word in &mut *words {
                *word = if kind == F32 {
                    single_key(*word)
                } else {
                    *word ^ flip
                };
            }
            words.sort_unstable();
            for word in words {
                *word = if kind == F32 {
                    single_bits(*word)
                } else {
                    *word ^ flip
                };
            }
        }
        I64 | F64 | 8 => {
            let words = core::slice::from_raw_parts_mut(data.cast::<u64>(), length);
            let flip = if kind == I64 { 1 << 63 } else { 0 };
            for word in &mut *words {
                *word = if kind == F64 {
                    float_key(*word)
                } else {
                    *word ^ flip
                };
            }
            words.sort_unstable();
            for word in words {
                *word = if kind == F64 {
                    float_bits(*word)
                } else {
                    *word ^ flip
                };
            }
        }
        _ => heap_sort(data, length, kind),
    }
}

fn sort_bytes(bytes: &mut [u8], signed: bool) {
    let flip = if signed { 0x80 } else { 0 };
    let mut counts = [0usize; 256];
    for &byte in &*bytes {
        counts[usize::from(byte ^ flip)] += 1;
    }
    let mut value = 0;
    for byte in bytes {
        while counts[value] == 0 {
            value += 1;
        }
        counts[value] -= 1;
        *byte = value as u8 ^ flip;
    }
}

fn stride(kind: u32) -> usize {
    match kind {
        I8 | U8 => 1,
        I16 | U16 => 2,
        I32 | F32 | 7 => 4,
        I128 | U128 => 16,
        // A 64-bit number, or a `str`: an address and a length.
        _ => 8,
    }
}

unsafe fn compare(kind: u32, a: *const u8, b: *const u8) -> Ordering {
    match kind {
        I8 => a.cast::<i8>().read().cmp(&b.cast::<i8>().read()),
        U8 => a.read().cmp(&b.read()),
        I16 => a.cast::<i16>().read().cmp(&b.cast::<i16>().read()),
        U16 => a.cast::<u16>().read().cmp(&b.cast::<u16>().read()),
        I32 => a.cast::<i32>().read().cmp(&b.cast::<i32>().read()),
        7 => a.cast::<u32>().read().cmp(&b.cast::<u32>().read()),
        I64 => a.cast::<i64>().read().cmp(&b.cast::<i64>().read()),
        8 => a.cast::<u64>().read().cmp(&b.cast::<u64>().read()),
        F32 => single_key(a.cast::<u32>().read()).cmp(&single_key(b.cast::<u32>().read())),
        F64 => float_key(a.cast::<u64>().read()).cmp(&float_key(b.cast::<u64>().read())),
        I128 | U128 => {
            // The high halves decide, by sign for an `i128`.
            let (a, b) = (a.cast::<u64>(), b.cast::<u64>());
            let flip = if kind == I128 { 1 << 63 } else { 0 };
            (a.add(1).read() ^ flip, a.read()).cmp(&(b.add(1).read() ^ flip, b.read()))
        }
        _ => {
            let text = |slot: *const u8| {
                let slot = slot.cast::<usize>();
                crate::bytes(slot.read() as *const u8, slot.add(1).read())
            };
            text(a).cmp(text(b))
        }
    }
}

unsafe fn heap_sort(data: *mut u8, length: usize, kind: u32) {
    let stride = stride(kind);
    let at = |index: usize| data.add(index * stride);
    let sift = |mut root: usize, end: usize| loop {
        let mut child = 2 * root + 1;
        if child >= end {
            return;
        }
        if child + 1 < end && compare(kind, at(child), at(child + 1)) == Ordering::Less {
            child += 1;
        }
        if compare(kind, at(root), at(child)) != Ordering::Less {
            return;
        }
        swap(at(root), at(child), stride);
        root = child;
    };
    for root in (0..length / 2).rev() {
        sift(root, length);
    }
    for end in (1..length).rev() {
        swap(at(0), at(end), stride);
        sift(0, end);
    }
}

unsafe fn swap(a: *mut u8, b: *mut u8, bytes: usize) {
    for index in 0..bytes {
        let byte = *a.add(index);
        *a.add(index) = *b.add(index);
        *b.add(index) = byte;
    }
}

#[export_name = "codira.array_binary_search"]
unsafe extern "C" fn array_binary_search(
    data: *const u8,
    length: usize,
    kind: u32,
    key: *const u8,
) -> i64 {
    let stride = stride(kind);
    let (mut low, mut high) = (0, length);
    while low < high {
        let middle = low + (high - low) / 2;
        match compare(kind, data.add(middle * stride), key) {
            Ordering::Less => low = middle + 1,
            Ordering::Greater => high = middle,
            Ordering::Equal => return middle as i64,
        }
    }
    -1
}

#[export_name = "codira.array_reverse"]
unsafe extern "C" fn array_reverse(data: *mut u8, length: usize, stride: usize) {
    if length < 2 || stride == 0 {
        return;
    }
    let (mut low, mut high) = (data, data.add((length - 1) * stride));
    while low < high {
        swap(low, high, stride);
        low = low.add(stride);
        high = high.sub(stride);
    }
}

#[export_name = "codira.bytes_format_json_f64"]
unsafe extern "C" fn bytes_format_json_f64(value: f64, out: *mut u8) -> usize {
    crate::format::json_float(value, out)
}

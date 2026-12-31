//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - Gzip, zlib and deflate for `std/compress/gzip.code`, on `flate2`. A codec
//!   is handed its input in pieces, run once, and read back in pieces.
//! - An expansion holds no more than the size the program allowed (plus one
//!   read), whatever the input claims.

use std::{
    io::{self, Read},
    sync::Arc,
};

use flate2::{
    bufread::{DeflateDecoder, DeflateEncoder, MultiGzDecoder, ZlibDecoder, ZlibEncoder},
    Compression, GzBuilder,
};
use parking_lot::Mutex;

use crate::{native_handles::HandleTable, FunctionDefinition, IntoFunctionDefinition};

/// The data is not what the format says, or stops early.
const CODEC_CORRUPT: i64 = -1;
/// It would expand past the size allowed.
const CODEC_TOO_LARGE: i64 = -2;
/// The handle is not a codec, or an argument was refused.
const CODEC_BAD: i64 = -3;

#[derive(Default)]
struct Codec {
    input: Vec<u8>,
    output: Vec<u8>,
}

static CODECS: Mutex<HandleTable<Arc<Mutex<Codec>>>> = Mutex::new(HandleTable::new(13));

fn codec(handle: i64) -> Option<Arc<Mutex<Codec>>> {
    CODECS.lock().get(handle).cloned()
}

/// Reads all of `source`, giving up as soon as it passes `max` bytes.
fn bounded(source: &mut impl Read, max: u64) -> Result<Vec<u8>, i64> {
    let mut out = Vec::new();
    let mut chunk = [0; 32768];
    loop {
        match source.read(&mut chunk) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len() as u64 + n as u64 > max {
                    return Err(CODEC_TOO_LARGE);
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(CODEC_CORRUPT),
        }
    }
}

/// `format`: 0 gzip, 1 zlib, 2 raw deflate.
fn run(input: &[u8], format: u32, expand: bool, level: u32, max: u64) -> Result<Vec<u8>, i64> {
    if expand {
        let mut rest = input;
        let out = match format {
            // Members to the end of the input: bytes that are not another
            // member fail on their header.
            0 => bounded(&mut MultiGzDecoder::new(&mut rest), max)?,
            1 => bounded(&mut ZlibDecoder::new(&mut rest), max)?,
            2 => bounded(&mut DeflateDecoder::new(&mut rest), max)?,
            _ => return Err(CODEC_BAD),
        };
        return if rest.is_empty() {
            Ok(out)
        } else {
            Err(CODEC_CORRUPT)
        };
    }
    let level = Compression::new(level.min(9));
    let out = match format {
        // No name and no time, so the same input gives the same bytes.
        0 => bounded(&mut GzBuilder::new().buf_read(input, level), u64::MAX)?,
        1 => bounded(&mut ZlibEncoder::new(input, level), u64::MAX)?,
        2 => bounded(&mut DeflateEncoder::new(input, level), u64::MAX)?,
        _ => return Err(CODEC_BAD),
    };
    Ok(out)
}

/// A new codec, or `CODEC_BAD` when there are too many.
pub extern "C" fn codira_codec_new() -> i64 {
    CODECS.lock().insert(Arc::default()).unwrap_or(CODEC_BAD)
}

/// Adds `len` bytes at `addr` to the codec's input.
pub extern "C" fn codira_codec_write(handle: i64, addr: usize, len: usize) -> i64 {
    let Some(codec) = codec(handle) else {
        return CODEC_BAD;
    };
    if len > 0 {
        if addr == 0 || len > isize::MAX as usize {
            return CODEC_BAD;
        }
        // Safety: the program passes `len` readable bytes it owns.
        let bytes = unsafe { std::slice::from_raw_parts(addr as *const u8, len) };
        codec.lock().input.extend_from_slice(bytes);
    }
    0
}

/// Compresses, or expands when `expand` is not 0, the input; returns the
/// output's length or a negative `CODEC_*` code.
pub extern "C" fn codira_codec_run(
    handle: i64,
    format: u32,
    expand: u32,
    level: u32,
    max_size: u64,
) -> i64 {
    let Some(codec) = codec(handle) else {
        return CODEC_BAD;
    };
    // Outside the collector's way: a large input takes a while.
    crate::tasks::blocking_io(|| {
        let mut codec = codec.lock();
        match run(&codec.input, format, expand != 0, level, max_size) {
            Ok(output) => {
                codec.output = output;
                codec.output.len() as i64
            }
            Err(code) => code,
        }
    })
}

/// Copies up to `cap` bytes of the output from `offset` to `addr`; returns how
/// many.
pub extern "C" fn codira_codec_read(handle: i64, offset: u64, addr: usize, cap: usize) -> i64 {
    let Some(codec) = codec(handle) else {
        return CODEC_BAD;
    };
    let codec = codec.lock();
    let rest = usize::try_from(offset)
        .ok()
        .and_then(|offset| codec.output.get(offset..))
        .unwrap_or_default();
    let n = rest.len().min(cap);
    if n > 0 {
        if addr == 0 {
            return CODEC_BAD;
        }
        // Safety: the caller made room for `cap` bytes, and `n <= cap`.
        unsafe { std::ptr::copy_nonoverlapping(rest.as_ptr(), addr as *mut u8, n) };
    }
    n as i64
}

/// Forgets the codec and what it holds.
pub extern "C" fn codira_codec_free(handle: i64) {
    CODECS.lock().remove(handle);
}

/// Returns the definitions of every function in this module, for the
/// runtime's dispatch table.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_codec_new as extern "C" fn() -> i64,
            "codira_codec_new",
        ),
        IntoFunctionDefinition::into(
            codira_codec_write as extern "C" fn(i64, usize, usize) -> i64,
            "codira_codec_write",
        ),
        IntoFunctionDefinition::into(
            codira_codec_run as extern "C" fn(i64, u32, u32, u32, u64) -> i64,
            "codira_codec_run",
        ),
        IntoFunctionDefinition::into(
            codira_codec_read as extern "C" fn(i64, u64, usize, usize) -> i64,
            "codira_codec_read",
        ),
        IntoFunctionDefinition::into(codira_codec_free as extern "C" fn(i64), "codira_codec_free"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_format_round_trips_and_refuses_damage() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        for format in 0..3 {
            let small = run(&data, format, false, 6, 0).unwrap();
            assert!(small.len() < data.len() / 10);
            assert_eq!(
                run(&small, format, true, 0, data.len() as u64),
                Ok(data.clone())
            );
            assert_eq!(
                run(&small, format, true, 0, data.len() as u64 - 1),
                Err(CODEC_TOO_LARGE)
            );
            for cut in [0, 1, small.len() / 2, small.len() - 1] {
                assert_eq!(
                    run(&small[..cut], format, true, 0, u64::MAX),
                    Err(CODEC_CORRUPT),
                    "format {format} cut at {cut}"
                );
            }
            let mut longer = small.clone();
            longer.push(0);
            assert_eq!(
                run(&longer, format, true, 0, u64::MAX),
                Err(CODEC_CORRUPT),
                "format {format} with a byte after it"
            );
        }
        // Two gzip members are their contents in order.
        let mut two = run(b"ab", 0, false, 6, 0).unwrap();
        two.extend(run(b"cd", 0, false, 6, 0).unwrap());
        assert_eq!(run(&two, 0, true, 0, 4), Ok(b"abcd".to_vec()));
    }
}

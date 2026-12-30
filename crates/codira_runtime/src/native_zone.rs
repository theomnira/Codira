//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The calendar and time-zone services of `std/time/date.code`: an instant to
//!   the calendar fields of a zone (year to second, weekday, day of the year,
//!   UTC offset, daylight saving, abbreviation), calendar fields to an instant
//!   with the rule for the hours a zone skips or repeats, the system's zone,
//!   and RFC 3339 text for an instant and back.
//!
//! No calendar or zone rule is written here: all of it is the `jiff` crate
//! (Andrew Gallant), which reads the IANA time-zone database the operating
//! system keeps (`/usr/share/zoneinfo` on Unix, the concatenated database
//! where there is one) and bundles its own on Windows. Where a Unix system
//! has no database, a zone name other than `UTC` is unknown
//! (`ZONE_ERR_UNKNOWN_ZONE`) rather than guessed.
//!
//! The wall clock itself is `codira_time_now` in `native_time`. These
//! services take an instant (seconds since the Unix epoch, an `i64`) and a
//! zone name as `(addr, len)` UTF-8 text; an empty name is the system zone,
//! `UTC` is UTC. Results go to a record of little-endian `i64`s at an address
//! the program owns. A failure is a negative `ZONE_ERR_*` code.
//!
//! Gaps and folds. When a zone's clocks go forward, some civil times never
//! happen (a gap); when they go back, some happen twice (a fold).
//! [`codira_time_zone_timestamp`] resolves them the way the standard calls
//! "compatible" (and Temporal, Java and JavaScript do): a time in a gap is
//! read with the offset from before the gap, so it lands after the gap, and
//! a time in a fold is the earlier of its two instants. The record says
//! which case it was, so a program can refuse them.
//!
//! The effect of each call: it may read the zone database from the file
//! system on first use of a zone (cached afterwards), so it is not
//! `@noblock`.

use jiff::{
    civil::DateTime,
    tz::{AmbiguousOffset, Offset, TimeZone},
    Timestamp,
};

use crate::{FunctionDefinition, IntoFunctionDefinition};

/// An address, length or calendar field was refused.
pub const ZONE_ERR_INVALID_ARGUMENT: i32 = -1;
/// The zone name is not in the database.
pub const ZONE_ERR_UNKNOWN_ZONE: i32 = -2;
/// The text is not a valid RFC 3339 timestamp.
pub const ZONE_ERR_PARSE: i32 = -3;
/// The result is outside the supported range of years (-9999 to 9999).
pub const ZONE_ERR_RANGE: i32 = -4;

/// `codira_time_zone_timestamp`: the civil time was unique.
pub const ZONE_UNIQUE: i64 = 0;
/// `codira_time_zone_timestamp`: the civil time happened twice (a fold); the
/// earlier instant was returned.
pub const ZONE_FOLD: i64 = 1;
/// `codira_time_zone_timestamp`: the civil time never happened (a gap).
pub const ZONE_GAP: i64 = 2;

/// # Safety
///
/// When the checks pass the range must be readable.
unsafe fn text<'a>(addr: usize, len: usize) -> Option<&'a str> {
    if len > 4096 || (addr == 0 && len != 0) {
        return None;
    }
    let bytes: &[u8] = if len == 0 {
        &[]
    } else {
        // Safety: the caller's contract.
        unsafe { std::slice::from_raw_parts(addr as *const u8, len) }
    };
    std::str::from_utf8(bytes).ok()
}

fn zone(name: &str) -> Result<TimeZone, i32> {
    if name.is_empty() {
        return Ok(TimeZone::system());
    }
    TimeZone::get(name).map_err(|_| ZONE_ERR_UNKNOWN_ZONE)
}

/// # Safety
///
/// `addr..addr + 8 * values.len()` must be writable.
unsafe fn put(addr: usize, values: &[i64]) {
    for (i, value) in values.iter().enumerate() {
        // Safety: the caller's contract; the address may be unaligned.
        unsafe { ((addr + 8 * i) as *mut i64).write_unaligned(value.to_le()) };
    }
}

/// The calendar fields of the instant `secs` in the zone, written as ten
/// `i64`s to `out_addr`: year, month (1-12), day (1-31), hour, minute,
/// second, weekday (1 Monday to 7 Sunday), day of the year (1-366), the UTC
/// offset in seconds (east positive), and 1 if daylight saving is in effect.
/// Returns 0 or a negative `ZONE_ERR_*`.
pub extern "C" fn codira_time_zone_fields(
    zone_addr: usize,
    zone_len: usize,
    secs: i64,
    out_addr: usize,
) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let Some(name) = (unsafe { text(zone_addr, zone_len) }) else {
        return ZONE_ERR_INVALID_ARGUMENT;
    };
    if out_addr == 0 {
        return ZONE_ERR_INVALID_ARGUMENT;
    }
    let Ok(timestamp) = Timestamp::from_second(secs) else {
        return ZONE_ERR_RANGE;
    };
    let tz = match zone(name) {
        Ok(tz) => tz,
        Err(code) => return code,
    };
    let info = tz.to_offset_info(timestamp);
    let civil = info.offset().to_datetime(timestamp);
    let record = [
        i64::from(civil.year()),
        i64::from(civil.month()),
        i64::from(civil.day()),
        i64::from(civil.hour()),
        i64::from(civil.minute()),
        i64::from(civil.second()),
        i64::from(civil.weekday().to_monday_one_offset()),
        i64::from(civil.day_of_year()),
        i64::from(info.offset().seconds()),
        i64::from(info.dst().is_dst()),
    ];
    // Safety: the program passes 80 writable bytes.
    unsafe { put(out_addr, &record) };
    0
}

/// The abbreviation (`CET`, `PDT`, `UTC`) the zone uses at the instant:
/// its length, copied (cut at `cap`) to `buf_addr`. Some zones have none and
/// use a numeric form such as `+03`.
pub extern "C" fn codira_time_zone_abbreviation(
    zone_addr: usize,
    zone_len: usize,
    secs: i64,
    buf_addr: usize,
    cap: usize,
) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let Some(name) = (unsafe { text(zone_addr, zone_len) }) else {
        return i64::from(ZONE_ERR_INVALID_ARGUMENT);
    };
    let Ok(timestamp) = Timestamp::from_second(secs) else {
        return i64::from(ZONE_ERR_RANGE);
    };
    let tz = match zone(name) {
        Ok(tz) => tz,
        Err(code) => return i64::from(code),
    };
    let info = tz.to_offset_info(timestamp);
    copy_out(info.abbreviation(), buf_addr, cap)
}

fn copy_out(value: &str, buf_addr: usize, cap: usize) -> i64 {
    if buf_addr != 0 && cap != 0 {
        let n = value.len().min(cap);
        // Safety: the program passes `cap` writable bytes.
        unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), buf_addr as *mut u8, n) };
    }
    value.len() as i64
}

/// The instant of the calendar time (year, month, day, hour, minute, second)
/// in the zone, written as three `i64`s to `out_addr`: the instant in seconds
/// since the epoch, `ZONE_UNIQUE`, `ZONE_FOLD` or `ZONE_GAP`, and the UTC
/// offset in seconds the result has. Folds and gaps are resolved as the module
/// docs say. Returns 0 or a negative `ZONE_ERR_*` (`ZONE_ERR_INVALID_ARGUMENT`
/// for a date that does not exist, like 30 February).
#[allow(clippy::too_many_arguments)]
pub extern "C" fn codira_time_zone_timestamp(
    zone_addr: usize,
    zone_len: usize,
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
    out_addr: usize,
) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let Some(name) = (unsafe { text(zone_addr, zone_len) }) else {
        return ZONE_ERR_INVALID_ARGUMENT;
    };
    if out_addr == 0 {
        return ZONE_ERR_INVALID_ARGUMENT;
    }
    let (Ok(y), Ok(mo), Ok(d), Ok(h), Ok(mi), Ok(s)) = (
        i16::try_from(year),
        i8::try_from(month),
        i8::try_from(day),
        i8::try_from(hour),
        i8::try_from(minute),
        i8::try_from(second),
    ) else {
        return ZONE_ERR_INVALID_ARGUMENT;
    };
    let Ok(civil) = DateTime::new(y, mo, d, h, mi, s, 0) else {
        return ZONE_ERR_INVALID_ARGUMENT;
    };
    let tz = match zone(name) {
        Ok(tz) => tz,
        Err(code) => return code,
    };
    let ambiguous = tz.to_ambiguous_timestamp(civil);
    let kind = match ambiguous.offset() {
        AmbiguousOffset::Unambiguous { .. } => ZONE_UNIQUE,
        AmbiguousOffset::Fold { .. } => ZONE_FOLD,
        AmbiguousOffset::Gap { .. } => ZONE_GAP,
    };
    let Ok(timestamp) = ambiguous.compatible() else {
        return ZONE_ERR_RANGE;
    };
    let offset = tz.to_offset(timestamp);
    // Safety: the program passes 24 writable bytes.
    unsafe {
        put(
            out_addr,
            &[timestamp.as_second(), kind, i64::from(offset.seconds())],
        )
    };
    0
}

/// The IANA name of the system's time zone (`Europe/Paris`), copied (cut at
/// `cap`) to `buf_addr`: its length; `ZONE_ERR_UNKNOWN_ZONE` when the system
/// has no named zone (a fixed offset or none configured).
pub extern "C" fn codira_time_zone_system(buf_addr: usize, cap: usize) -> i64 {
    match TimeZone::system().iana_name() {
        Some(name) => copy_out(name, buf_addr, cap),
        None => i64::from(ZONE_ERR_UNKNOWN_ZONE),
    }
}

/// `1` if the zone name is in the database, `0` if not.
pub extern "C" fn codira_time_zone_exists(zone_addr: usize, zone_len: usize) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let Some(name) = (unsafe { text(zone_addr, zone_len) }) else {
        return 0;
    };
    i32::from(!name.is_empty() && TimeZone::get(name).is_ok())
}

/// The instant `secs` and `nanos` (0 to 999,999,999) as RFC 3339 text in the
/// zone (`2026-12-14T09:30:00.5+01:00`; `Z` for UTC): its length, copied (cut
/// at `cap`) to `buf_addr`. The fraction is written only when `nanos` is not
/// zero, with no trailing zeros.
pub extern "C" fn codira_time_zone_format(
    zone_addr: usize,
    zone_len: usize,
    secs: i64,
    nanos: i64,
    buf_addr: usize,
    cap: usize,
) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let Some(name) = (unsafe { text(zone_addr, zone_len) }) else {
        return i64::from(ZONE_ERR_INVALID_ARGUMENT);
    };
    let Ok(nanos) = i32::try_from(nanos) else {
        return i64::from(ZONE_ERR_INVALID_ARGUMENT);
    };
    if !(0..1_000_000_000).contains(&nanos) {
        return i64::from(ZONE_ERR_INVALID_ARGUMENT);
    }
    let Ok(timestamp) = Timestamp::new(secs, nanos) else {
        return i64::from(ZONE_ERR_RANGE);
    };
    let tz = match zone(name) {
        Ok(tz) => tz,
        Err(code) => return i64::from(code),
    };
    let offset = tz.to_offset(timestamp);
    let shown = if offset == Offset::UTC {
        timestamp.to_string()
    } else {
        timestamp.display_with_offset(offset).to_string()
    };
    copy_out(&shown, buf_addr, cap)
}

/// Parses RFC 3339 text (an offset or `Z` is required) and writes the instant
/// as two `i64`s to `out_addr`: seconds since the epoch and nanoseconds
/// (0 to 999,999,999). Returns 0 or `ZONE_ERR_PARSE`.
pub extern "C" fn codira_time_zone_parse(
    text_addr: usize,
    text_len: usize,
    out_addr: usize,
) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let Some(source) = (unsafe { text(text_addr, text_len) }) else {
        return ZONE_ERR_INVALID_ARGUMENT;
    };
    if out_addr == 0 {
        return ZONE_ERR_INVALID_ARGUMENT;
    }
    let Ok(timestamp) = source.parse::<Timestamp>() else {
        return ZONE_ERR_PARSE;
    };
    let (secs, nanos) = (
        timestamp.as_second(),
        i64::from(timestamp.subsec_nanosecond()),
    );
    // `Timestamp` keeps the nanoseconds with the sign of the seconds; the
    // record has them non-negative.
    let (secs, nanos) = if nanos < 0 {
        (secs - 1, nanos + 1_000_000_000)
    } else {
        (secs, nanos)
    };
    // Safety: the program passes 16 writable bytes.
    unsafe { put(out_addr, &[secs, nanos]) };
    0
}

/// The definitions of every function in this module.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_time_zone_fields as extern "C" fn(usize, usize, i64, usize) -> i32,
            "codira_time_zone_fields",
        ),
        IntoFunctionDefinition::into(
            codira_time_zone_abbreviation as extern "C" fn(usize, usize, i64, usize, usize) -> i64,
            "codira_time_zone_abbreviation",
        ),
        IntoFunctionDefinition::into(
            codira_time_zone_timestamp
                as extern "C" fn(usize, usize, i64, i64, i64, i64, i64, i64, usize) -> i32,
            "codira_time_zone_timestamp",
        ),
        IntoFunctionDefinition::into(
            codira_time_zone_system as extern "C" fn(usize, usize) -> i64,
            "codira_time_zone_system",
        ),
        IntoFunctionDefinition::into(
            codira_time_zone_exists as extern "C" fn(usize, usize) -> i32,
            "codira_time_zone_exists",
        ),
        IntoFunctionDefinition::into(
            codira_time_zone_format as extern "C" fn(usize, usize, i64, i64, usize, usize) -> i64,
            "codira_time_zone_format",
        ),
        IntoFunctionDefinition::into(
            codira_time_zone_parse as extern "C" fn(usize, usize, usize) -> i32,
            "codira_time_zone_parse",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> (usize, usize) {
        (text.as_ptr() as usize, text.len())
    }

    fn fields(zone: &str, secs: i64) -> Result<[i64; 10], i32> {
        let mut out = [0i64; 10];
        let (a, l) = s(zone);
        match codira_time_zone_fields(a, l, secs, out.as_mut_ptr() as usize) {
            0 => Ok(out),
            code => Err(code),
        }
    }

    fn instant(zone: &str, c: [i64; 6]) -> Result<[i64; 3], i32> {
        let mut out = [0i64; 3];
        let (a, l) = s(zone);
        match codira_time_zone_timestamp(
            a,
            l,
            c[0],
            c[1],
            c[2],
            c[3],
            c[4],
            c[5],
            out.as_mut_ptr() as usize,
        ) {
            0 => Ok(out),
            code => Err(code),
        }
    }

    fn text_of(call: impl Fn(usize, usize) -> i64) -> String {
        let mut buf = vec![0u8; 256];
        let n = call(buf.as_mut_ptr() as usize, buf.len());
        assert!(n >= 0, "{n}");
        String::from_utf8(buf[..n as usize].to_vec()).unwrap()
    }

    /// 2021-03-14 and 2021-11-07 are the US daylight-saving changes. The
    /// expected instants and fields were checked against GNU `date` (glibc's
    /// own zone code), for example 1615705200 is 2021-03-14T07:00:00Z and
    /// `TZ=America/New_York date -d @1615705200` says 03:00:00 EDT.
    #[test]
    fn fields_follow_the_zone_rules() {
        // The epoch, in UTC: Thursday 1 January 1970.
        assert_eq!(fields("UTC", 0).unwrap(), [1970, 1, 1, 0, 0, 0, 4, 1, 0, 0]);
        // 2021-03-14T06:59:59Z is 01:59:59 EST in New York, 07:00:00Z is
        // 03:00:00 EDT: the hour 02:00 never happened.
        assert_eq!(
            fields("America/New_York", 1_615_705_199).unwrap(),
            [2021, 3, 14, 1, 59, 59, 7, 73, -18000, 0]
        );
        assert_eq!(
            fields("America/New_York", 1_615_705_200).unwrap(),
            [2021, 3, 14, 3, 0, 0, 7, 73, -14400, 1]
        );
        // India has no daylight saving and a half-hour offset.
        assert_eq!(fields("Asia/Kolkata", 0).unwrap()[3..6], [5, 30, 0]);
        assert_eq!(fields("Asia/Kolkata", 0).unwrap()[8], 19800);
        // A date before 1970 and a leap day.
        assert_eq!(fields("UTC", -86_400).unwrap()[..3], [1969, 12, 31]);
        assert_eq!(fields("UTC", 1_709_164_800).unwrap()[..3], [2024, 2, 29]);
        assert_eq!(fields("UTC", 1_709_164_800).unwrap()[7], 60);
        assert_eq!(fields("Nowhere/Land", 0), Err(ZONE_ERR_UNKNOWN_ZONE));
        let (a, l) = s("UTC");
        assert_eq!(
            codira_time_zone_fields(a, l, 0, 0),
            ZONE_ERR_INVALID_ARGUMENT
        );
        assert_eq!(fields("UTC", i64::MAX), Err(ZONE_ERR_RANGE));
        let (a, l) = s("America/New_York");
        let abbreviation =
            |secs| text_of(|buf, cap| codira_time_zone_abbreviation(a, l, secs, buf, cap));
        assert_eq!(abbreviation(1_615_705_199), "EST");
        assert_eq!(abbreviation(1_615_705_200), "EDT");
    }

    #[test]
    fn calendar_times_resolve_gaps_and_folds() {
        let ny = "America/New_York";
        // An ordinary time: noon on 14 March, after the change (EDT, -4).
        assert_eq!(
            instant(ny, [2021, 3, 14, 12, 0, 0]).unwrap(),
            [1_615_737_600, ZONE_UNIQUE, -14400]
        );
        // A time in the spring gap (02:30 does not exist) is read with the
        // offset from before it, EST: 02:30 EST is 07:30Z, shown as 03:30 EDT.
        assert_eq!(
            instant(ny, [2021, 3, 14, 2, 30, 0]).unwrap(),
            [1_615_707_000, ZONE_GAP, -14400]
        );
        // A time in the autumn fold (01:30 happens twice on 7 November) is the
        // earlier one: 01:30 EDT = 05:30Z.
        assert_eq!(
            instant(ny, [2021, 11, 7, 1, 30, 0]).unwrap(),
            [1_636_263_000, ZONE_FOLD, -14400]
        );
        // Dates that do not exist.
        assert_eq!(
            instant(ny, [2021, 2, 30, 0, 0, 0]),
            Err(ZONE_ERR_INVALID_ARGUMENT)
        );
        assert_eq!(
            instant(ny, [2021, 13, 1, 0, 0, 0]),
            Err(ZONE_ERR_INVALID_ARGUMENT)
        );
        assert_eq!(
            instant(ny, [2021, 1, 1, 24, 0, 0]),
            Err(ZONE_ERR_INVALID_ARGUMENT)
        );
        assert_eq!(
            instant("Nowhere/Land", [2021, 1, 1, 0, 0, 0]),
            Err(ZONE_ERR_UNKNOWN_ZONE)
        );
        // A round trip through the fields, over a spread of instants.
        for secs in [
            -2_000_000_000i64,
            -1,
            0,
            1_000_000_000,
            1_615_705_200,
            4_000_000_000,
        ] {
            for zone in ["UTC", "Europe/Paris", "Asia/Kolkata", "Pacific/Auckland"] {
                let f = fields(zone, secs).unwrap();
                let back = instant(zone, [f[0], f[1], f[2], f[3], f[4], f[5]]).unwrap();
                // Not the same instant only if the civil time was a fold.
                assert!(back[0] == secs || back[1] == ZONE_FOLD, "{zone} {secs}");
            }
        }
    }

    #[test]
    fn rfc_3339_text_formats_and_parses() {
        let fmt = |zone: &str, secs: i64, nanos: i64| {
            let (a, l) = s(zone);
            text_of(|buf, cap| codira_time_zone_format(a, l, secs, nanos, buf, cap))
        };
        assert_eq!(fmt("UTC", 0, 0), "1970-01-01T00:00:00Z");
        assert_eq!(
            fmt("UTC", 1_615_705_200, 500_000_000),
            "2021-03-14T07:00:00.5Z"
        );
        assert_eq!(
            fmt("America/New_York", 1_615_705_200, 0),
            "2021-03-14T03:00:00-04:00"
        );
        assert_eq!(
            fmt("Asia/Kolkata", 0, 123_456_789),
            "1970-01-01T05:30:00.123456789+05:30"
        );
        let (a, l) = s("UTC");
        let mut buf = [0u8; 8];
        assert_eq!(
            codira_time_zone_format(a, l, 0, 1_000_000_000, buf.as_mut_ptr() as usize, 8),
            i64::from(ZONE_ERR_INVALID_ARGUMENT)
        );
        let parse = |text: &str| {
            let mut out = [0i64; 2];
            let (a, l) = s(text);
            match codira_time_zone_parse(a, l, out.as_mut_ptr() as usize) {
                0 => Ok(out),
                code => Err(code),
            }
        };
        assert_eq!(parse("1970-01-01T00:00:00Z").unwrap(), [0, 0]);
        assert_eq!(
            parse("2021-03-14T03:00:00-04:00").unwrap(),
            [1_615_705_200, 0]
        );
        assert_eq!(
            parse("2021-03-14T07:00:00.5Z").unwrap(),
            [1_615_705_200, 500_000_000]
        );
        assert_eq!(parse("1969-12-31T23:59:59.5Z").unwrap(), [-1, 500_000_000]);
        for bad in [
            "",
            "yesterday",
            "2021-03-14",
            "2021-03-14T07:00:00",
            "2021-13-01T00:00:00Z",
        ] {
            assert_eq!(parse(bad), Err(ZONE_ERR_PARSE), "{bad:?}");
        }
        // The system zone: a name, or "none"; either way the call answers.
        let n = codira_time_zone_system(0, 0);
        assert!(n > 0 || n == i64::from(ZONE_ERR_UNKNOWN_ZONE));
        assert_eq!(codira_time_zone_exists(s("Europe/Paris").0, 12), 1);
        assert_eq!(codira_time_zone_exists(s("Europe/Nope").0, 11), 0);
        assert_eq!(codira_time_zone_exists(0, 0), 0);
    }
}

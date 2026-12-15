//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end test of `std.time.date`: a Codira program run by the real
//!   `codira` binary converts instants to the calendar fields of several
//!   zones across a daylight-saving change, converts calendar times back
//!   (including a time in a gap and one in a fold), formats and parses
//!   RFC 3339 text, and reads the wall clock. The expected values were
//!   checked against GNU `date`, whose zone code is independent of the
//!   `jiff` crate the runtime uses.
//! - The error paths: an unknown zone, a date that does not exist and text
//!   that is not a timestamp.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

fn std_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../std")
        .canonicalize()
        .unwrap()
}

#[test]
fn std_time_date_converts_between_instants_and_calendar_time() {
    let dir = tempfile::Builder::new()
        .prefix("codira_date_services")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let program = r#"
import std.time.date.*
import std.result.result.{Result}
import std.error.error.{Error}

func show_fields(label: str, r: Result[ZonedTime, TimeError]) {
    match r {
        Result.Ok(t) -> {
            let y = t.year
            let mo = t.month
            let d = t.day
            let h = t.hour
            let mi = t.minute
            let s = t.second
            let wd = t.weekday
            let yd = t.yearday
            let off = t.offset_secs
            let dst = t.is_dst
            println(f"{label}: {y}-{mo}-{d} {h}:{mi}:{s} wd {wd} yd {yd} off {off} dst {dst}")
        },
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: error {why}")
        },
    }
}

func show_instant(label: str, r: Result[Resolved, TimeError]) {
    match r {
        Result.Ok(x) -> {
            let secs = x.secs
            let off = x.offset_secs
            let kind = match x.resolution {
                Resolution.Unique -> "unique",
                Resolution.Fold -> "fold",
                Resolution.Gap -> "gap",
            }
            println(f"{label}: {secs} {kind} {off}")
        },
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: error {why}")
        },
    }
}

func show_text(label: str, r: Result[String, TimeError]) {
    match r {
        Result.Ok(text) -> println(f"{label}: {text}"),
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: error {why}")
        },
    }
}

public func main() {
    show_fields("epoch", utc_time(0))
    show_fields("leap day", utc_time(1709164800))
    show_fields("before spring", time_in_zone("America/New_York", 1615705199))
    show_fields("after spring", time_in_zone("America/New_York", 1615705200))
    show_fields("kolkata", time_in_zone("Asia/Kolkata", 0))
    show_fields("unknown", time_in_zone("Nowhere/Land", 0))
    show_text("abbrev", zone_abbreviation("America/New_York", 1615705199))
    show_text("abbrev dst", zone_abbreviation("America/New_York", 1615705200))

    show_instant("noon", instant_in_zone("America/New_York", 2021, 3, 14, 12, 0, 0))
    show_instant("gap", instant_in_zone("America/New_York", 2021, 3, 14, 2, 30, 0))
    show_instant("fold", instant_in_zone("America/New_York", 2021, 11, 7, 1, 30, 0))
    show_instant("feb 30", instant_in_zone("UTC", 2021, 2, 30, 0, 0, 0))

    show_text("fmt utc", format_rfc3339("UTC", 1615705200, 500000000))
    show_text("fmt ny", format_rfc3339("America/New_York", 1615705200, 0))
    match parse_rfc3339("2021-03-14T03:00:00-04:00") {
        Result.Ok(t) -> {
            let s = t.secs
            let n = t.nanos
            println(f"parsed {s} {n}")
        },
        Result.Err(_) -> println("parse failed"),
    }
    match parse_rfc3339("next tuesday") {
        Result.Ok(_) -> println("?"),
        Result.Err(e) -> {
            let why = e.message()
            println(f"bad text: {why}")
        },
    }
    println(zone_exists("Europe/Paris"))
    println(zone_exists("Europe/Nope"))
    println(weekday_name(4))
    let t = now_unix()
    println(t.secs > 1700000000)
}
"#;
    std::fs::write(dir.path().join("src/mod.code"), program).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--manifest-path"])
        .arg(dir.path().join("codira.toml"))
        .args(["--color", "disable"])
        .env("CODIRA_STD_PATH", std_dir())
        .output()
        .expect("failed to spawn codira");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        output.status.success(),
        "codira run failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = "\
epoch: 1970-1-1 0:0:0 wd 4 yd 1 off 0 dst false
leap day: 2024-2-29 0:0:0 wd 4 yd 60 off 0 dst false
before spring: 2021-3-14 1:59:59 wd 7 yd 73 off -18000 dst false
after spring: 2021-3-14 3:0:0 wd 7 yd 73 off -14400 dst true
kolkata: 1970-1-1 5:30:0 wd 4 yd 1 off 19800 dst false
unknown: error unknown time zone
abbrev: EST
abbrev dst: EDT
noon: 1615737600 unique -14400
gap: 1615707000 gap -14400
fold: 1636263000 fold -14400
feb 30: error invalid date or time
fmt utc: 2021-03-14T07:00:00.5Z
fmt ny: 2021-03-14T03:00:00-04:00
parsed 1615705200 0
bad text: not an RFC 3339 timestamp
true
false
Thursday
true
";
    assert_eq!(stdout, expected);
}

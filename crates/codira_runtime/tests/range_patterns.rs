//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: January 1, 2027
//!
//! Functionality:
//! - Inclusive range patterns (`a..=b`) at run time: both ends, signed and
//!   unsigned integers, floats with negative bounds, and ranges nested in a
//!   tuple.

#[macro_use]
mod util;

use codira_test::CompileAndRunTestDriver;

#[test]
fn a_range_includes_both_ends() {
    let driver = CompileAndRunTestDriver::new(
        r#"
    public func signed(x: i32) -> i32 {
        match x {
            -10..=-5 -> 1,
            -4..=4 -> 2,
            _ -> 0,
        }
    }
    public func unsigned(x: u8) -> i32 {
        match x {
            200u8..=255u8 -> 1,
            0u8..=9u8 -> 2,
            _ -> 0,
        }
    }
    public func float(x: f64) -> i32 {
        match x {
            -2.5..=-1.5 -> 1,
            1.5..=2.5 -> 2,
            _ -> 0,
        }
    }
    public func nested(a: i32, b: i32) -> i32 {
        match (a, b) {
            (1..=3, 4..=6) -> 1,
            _ -> 0,
        }
    }
    "#,
        |builder| builder,
    )
    .expect("failed to build driver");

    for (x, expected) in [(-11, 0), (-10, 1), (-5, 1), (-4, 2), (4, 2), (5, 0)] {
        assert_invoke_eq!(i32, expected, driver, "signed", x as i32);
    }
    for (x, expected) in [(199, 0), (200, 1), (255, 1), (0, 2), (9, 2), (10, 0)] {
        assert_invoke_eq!(i32, expected, driver, "unsigned", x as u8);
    }
    for (x, expected) in [(-2.5, 1), (-1.5, 1), (-1.0, 0), (1.5, 2), (2.6, 0)] {
        assert_invoke_eq!(i32, expected, driver, "float", x as f64);
    }
    for (a, b, expected) in [(1, 4, 1), (3, 6, 1), (4, 4, 0), (1, 7, 0)] {
        assert_invoke_eq!(i32, expected, driver, "nested", a as i32, b as i32);
    }
}

//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - The empty `String` without an allocation: `"".to_string()` is a view
//!   of one shared buffer the heap keeps (`codira_runtime`'s
//!   `Alloc::empty`), which nothing ever appends to in place. Every test
//!   runs with Cascade's ownership operations off and on.
//! - Appends to empty strings, alone and interleaved (two values on the one
//!   shared buffer must never see each other's bytes), in loops, with the
//!   inline append of compiled code and through the runtime; an empty
//!   string crossing to tasks over a channel and as a task's argument and
//!   result; collections in between; a hot reload in between; and the
//!   allocation count.

use codira_test::CompileAndRunTestDriver;

fn both(source: &str, check: impl Fn(&CompileAndRunTestDriver)) {
    for cascade in [false, true] {
        let driver = CompileAndRunTestDriver::with_cascade(source, cascade, |b| b)
            .expect("Failed to build test driver");
        check(&driver);
    }
}

const APPENDS: &str = r##"
    // Two values start on the shared buffer; each append must copy, so the
    // other never sees its bytes.
    public func interleaved() -> i64 {
        var a = "".to_string()
        var b = "".to_string()
        a += "abc"
        b += "xy"
        a += "d"
        b += "z"
        let c = "".to_string()
        if a == "abcd" && b == "xyz" && c.len() == 0 && c == "" { 1 } else { 0 }
    }

    // Built up in a loop from an empty string, with numbers appended in
    // place after the first copy.
    public func built(n: i64) -> i64 {
        var s = "".to_string()
        var i = 0
        while i < n {
            s += i.to_string()
            s += ","
            i += 1
        }
        var expected = 0
        var k = 0
        while k < n {
            expected += k.to_string().len() as i64 + 1
            k += 1
        }
        if s.len() as i64 == expected && s.starts_with("0,1,2,") { 1 } else { 0 }
    }

    // A fresh empty string per iteration, appended to and kept.
    public func many(n: i64) -> i64 {
        let kept: [String] = []
        var i = 0
        while i < n {
            var s = "".to_string()
            s += "#"
            s += i.to_string()
            kept.push(s)
            i += 1
        }
        var ok = 1
        var j = 0
        while j < n {
            if kept[j as usize] != "#" + j.to_string() { ok = 0 }
            j += 1
        }
        ok
    }

    // Empty strings as format results and concatenations still read as
    // empty, compare equal, and split, trim and slice.
    public func reads() -> i64 {
        let e = "".to_string()
        let parts = e.split(",")
        let t = e.trim()
        let joined = e + e
        if parts.len() == 1 && parts[0] == "" && t.len() == 0 && joined == "" && e.is_empty() { 1 } else { 0 }
    }
"##;

#[test]
fn appends_to_empty_strings_never_share_bytes() {
    both(APPENDS, |driver| {
        let r: i64 = driver.runtime.invoke("interleaved", ()).unwrap();
        assert_eq!(r, 1);
        let r: i64 = driver.runtime.invoke("built", (2000i64,)).unwrap();
        assert_eq!(r, 1);
        let r: i64 = driver.runtime.invoke("reads", ()).unwrap();
        assert_eq!(r, 1);
    });
}

#[test]
fn empty_strings_built_up_survive_collections() {
    both(APPENDS, |driver| {
        for _ in 0..5 {
            let r: i64 = driver.runtime.invoke("many", (20_000i64,)).unwrap();
            assert_eq!(r, 1);
            driver.runtime.collect_blocking().unwrap();
        }
    });
}

#[test]
fn an_empty_string_allocates_nothing() {
    both(
        r#"
        public func empties(n: i64) -> i64 {
            var total = 0
            var i = 0
            while i < n {
                let s = "".to_string()
                total += s.len() as i64
                i += 1
            }
            total
        }
        "#,
        |driver| {
            // The first call makes the heap's shared buffer.
            let _: i64 = driver.runtime.invoke("empties", (1i64,)).unwrap();
            let before = driver.runtime.stats().objects_allocated;
            let r: i64 = driver.runtime.invoke("empties", (100_000i64,)).unwrap();
            assert_eq!(r, 0);
            assert_eq!(driver.runtime.stats().objects_allocated, before);
        },
    );
}

#[test]
fn nothing_is_ever_appended_to_the_shared_empty_buffer() {
    // If an append wrote into the shared buffer in place, its bytes would
    // stay there for the heap's lifetime (and, on a target without a thread
    // pointer, every thread could claim them). Each append to an empty
    // string must therefore copy into a buffer of its own: one allocation
    // per value.
    both(
        r#"
        public func appended(n: i64) -> i64 {
            var total = 0
            var i = 0
            while i < n {
                var s = "".to_string()
                s += "abc"
                total += s.len() as i64
                i += 1
            }
            total
        }
        "#,
        |driver| {
            // From a fresh heap: the shared buffer, then one buffer per
            // append (also the very first, which could otherwise fit).
            let before = driver.runtime.stats().objects_allocated;
            let r: i64 = driver.runtime.invoke("appended", (1000i64,)).unwrap();
            assert_eq!(r, 3000);
            assert_eq!(driver.runtime.stats().objects_allocated - before, 1 + 1000);
        },
    );
}

const CROSSING: &str = r#"
    func grow(s: String, n: i64) -> String {
        var t = s
        var i = 0
        while i < n { t += "x"; i += 1 }
        t
    }

    func send_empties(ch: Channel[String], n: i64) {
        var i = 0
        while i < n { ch <- "".to_string(); i += 1 }
    }

    func receive_and_grow(ch: Channel[String], report: Channel[i64], n: i64) {
        var total = 0
        var i = 0
        while i < n {
            let s = <-ch
            let t = s + "abc"
            total += t.len() as i64 + s.len() as i64
            i += 1
        }
        report <- total
    }

    // An empty string sent over a channel, appended to on the receiving
    // thread, and one passed to and returned from group tasks.
    public func crossing(n: i64) -> i64 {
        var total = 0
        scope {
            let ch = channel(8)
            let report = channel(1)
            spawn send_empties(ch, n)
            spawn receive_and_grow(ch, report, n)
            total = <-report
        }
        let grown = group {
            var k = 0
            while k < 8 { spawn grow("".to_string(), k); k += 1 }
        }
        var sum = 0
        for g in grown { sum += g.len() as i64 }
        total * 1000 + sum
    }
"#;

#[test]
fn empty_strings_cross_to_tasks() {
    both(CROSSING, |driver| {
        let n = 5000i64;
        let r: i64 = driver.runtime.invoke("crossing", (n,)).unwrap();
        // Each received string grows to 3 bytes; the group's results are
        // 0 + 1 + .. + 7 bytes long.
        assert_eq!(r, 3 * n * 1000 + 28);
    });
}

#[test]
fn empty_strings_survive_a_hot_reload() {
    let v1 = r#"
        public func make(n: i64) -> String {
            var s = "".to_string()
            var i = 0
            while i < n { s += "a"; i += 1 }
            s
        }
        public func empty_len() -> i64 { "".to_string().len() as i64 }
    "#;
    let v2 = r#"
        public func make(n: i64) -> String {
            var s = "".to_string()
            var i = 0
            while i < n { s += "bb"; i += 1 }
            s
        }
        public func empty_len() -> i64 {
            let e = "".to_string()
            (e + "z").len() as i64 + e.len() as i64
        }
    "#;
    for cascade in [false, true] {
        let mut driver = CompileAndRunTestDriver::with_cascade(v1, cascade, |b| b)
            .expect("Failed to build test driver");
        let r: i64 = driver.runtime.invoke("empty_len", ()).unwrap();
        assert_eq!(r, 0);
        driver.update_file("mod.code", v2);
        let r: i64 = driver.runtime.invoke("empty_len", ()).unwrap();
        assert_eq!(r, 1);
        driver.runtime.collect_blocking().unwrap();
        let r: i64 = driver.runtime.invoke("empty_len", ()).unwrap();
        assert_eq!(r, 1);
    }
}

//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end test of `std.format.repr`, which takes `dyn Representable`
//!   values: a program built and run by the real `codira` binary prints the
//!   repr of every primitive type, of strings with each kind of escape and
//!   non-ASCII text, of an array whose elements have different types, of
//!   optionals, and of a struct of the program's own that implements the
//!   trait.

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
fn repr_describes_values_of_different_types() {
    let dir = tempfile::Builder::new()
        .prefix("codira_std_repr")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let program = r#"
import std.format.repr.*

struct Point { x: i64, y: i64 }

extend Point: Representable {
    func repr(self) -> String {
        let x = self.x
        let y = self.y
        f"Point({x}, {y})"
    }
}

public func main() {
    println(repr(42 as i64))
    println(repr(-7 as i8))
    println(repr(250 as u8))
    println(repr(4000000000 as u32))
    let big: i64 = -9000000000
    println(repr(big))
    println(repr(true))
    println(repr(1.5 as f64))
    println(repr(Point { x: 3, y: -4 }))
    println(repr("plain".to_string()))
    println(repr("quote\" back\\ nl\n cr\r tab\t nul\0 bell\x07 del\x7f é日本".to_string()))
    let mixed: [dyn Representable] = [1 as i64, "two".to_string(), false, Point { x: 0, y: 1 }, 2.5 as f64]
    println(repr_array(mixed))
    let empty: [dyn Representable] = []
    println(repr_array(empty))
    let some: dyn Representable? = 9 as i64
    println(repr_optional(some))
    let none: dyn Representable? = nil
    println(repr_optional(none))
    println(repr_string("direct".to_string()))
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
    let expected = "42
-7
250
4000000000
-9000000000
true
1.5
Point(3, -4)
\"plain\"
\"quote\\\" back\\\\ nl\\n cr\\r tab\\t nul\\0 bell\\x07 del\\x7f é日本\"
[1, \"two\", false, Point(0, 1), 2.5]
[]
Some(9)
None
\"direct\"
";
    assert_eq!(stdout, expected);
}

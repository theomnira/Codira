//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of a table's `migrate` block: programs built and run by
//!   the real `codira` binary declare a table, store rows, and a later program
//!   declares it renamed, retyped and with a column dropped, with a conversion
//!   function in Codira.
//! - The migration runs once (the second run converts nothing and the schema
//!   version stays), keeps a composite index working through a rename, and is
//!   all-or-nothing: a conversion that panics leaves the old table, rows and
//!   indexes exactly as they were.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn std_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../std")
        .canonicalize()
        .unwrap()
}

fn literal(path: &Path) -> String {
    path.to_str()
        .unwrap()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn run(source: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--manifest-path"])
        .arg(dir.path().join("codira.toml"))
        .args(["--color", "disable"])
        .env("CODIRA_STD_PATH", std_dir())
        .output()
        .expect("failed to spawn codira")
}

const PRELUDE: &str = r#"
import std.sys.terminate.{panic}

extern "C" {
    func codira_db_open(path_addr: usize, path_len: usize, fsync: u32, checkpoint_wal_bytes: i64) -> i64;
    func codira_db_begin(db: i64) -> i64;
    func codira_db_commit(txn: i64) -> i64;
    func codira_db_abort(txn: i64) -> i32;
    func codira_db_close(db: i64) -> i32;
}
extern "codira-intrinsic" {
    func str_data(s: str) -> usize;
    func str_len(s: str) -> usize;
}

func open_db() -> i64 {
    let dir = "{dir}/people";
    codira_db_open(str_data(dir), str_len(dir), 2, 0)
}
"#;

/// The first program: the table as it was first declared, with four rows.
const V1: &str = r#"
table People {
    key id: i64,
    fullname: String,
    city: String,
    age: i64,
    nick: String,
    index by_city_name(city, fullname),
}

func person(id: i64, fullname: String, city: String, age: i64) -> People {
    People { id: id, fullname: fullname, city: city, age: age, nick: "n" }
}

func names(rows: [People]) -> i64 {
    var total: i64 = 0;
    for r in rows { total = total * 10 + r.id; }
    total
}

func old_steps() -> i64 {
    let db = open_db();
    if db <= 0 { return 1; }
    let txn = codira_db_begin(db);
    if People.create_table(txn) != 0 { return 2; }
    if People.schema_version(txn) != 1 { return 3; }
    let a = person(1, "ann", "oslo", 30);
    let b = person(2, "bob", "oslo", 25);
    let c = person(3, "cy", "rome", 41);
    let d = person(4, "al", "oslo", 30);
    if a.insert(txn) != 0 { return 4; }
    if b.insert(txn) != 0 { return 5; }
    if c.insert(txn) != 0 { return 6; }
    if d.insert(txn) != 0 { return 7; }
    if codira_db_commit(txn) <= 0 { return 8; }
    if codira_db_close(db) != 0 { return 9; }
    0
}

// The old declaration reads the table back: used after a migration that did
// not happen.
func old_read() -> i64 {
    let db = open_db();
    if db <= 0 { return 1; }
    let txn = codira_db_begin(db);
    if People.create_table(txn) != 0 { return 2; }
    if People.schema_version(txn) != 1 { return 3; }
    if names(People.by_city_name_prefix1(txn, "oslo")) != 412 { return 4; }
    if People.get(txn, 3)!.age != 41 { return 5; }
    if People.all(txn).len() != 4 { return 6; }
    if codira_db_commit(txn) < 0 { return 7; }
    if codira_db_close(db) != 0 { return 8; }
    0
}
"#;

fn v1_main(entry: &str) -> String {
    format!("public func main() {{ let step = {entry}(); println(f\"step {{step}}\") }}")
}

/// The second program: `fullname` is `name`, `age` is text, `nick` is gone,
/// and `score` is new. The composite index is declared on the new name.
fn v2(converter: &str) -> String {
    format!(
        r#"
table People {{
    key id: i64,
    name: String,
    city: String,
    age: String,
    score: i64 default 7,
    index by_city_name(city, name),
    migrate {{
        rename fullname -> name,
        retype age: i64 via age_text,
        drop nick,
    }}
}}

func age_text(v: i64) -> String {{
    {converter}
}}

func names(rows: [People]) -> i64 {{
    var total: i64 = 0;
    for r in rows {{ total = total * 10 + r.id; }}
    total
}}

func new_steps() -> i64 {{
    let db = open_db();
    if db <= 0 {{ return 1; }}
    let txn = codira_db_begin(db);
    if People.create_table(txn) != 0 {{ return 2; }}
    if People.schema_version(txn) != 2 {{ return 3; }}
    let ann = People.get(txn, 1);
    if ann == nil {{ return 4; }}
    if ann!.name != "ann" || ann!.age != "30y" || ann!.score != 7 {{ return 5; }}
    // The composite index follows the rename: oslo's people by new name.
    if names(People.by_city_name_prefix1(txn, "oslo")) != 412 {{ return 6; }}
    if names(People.by_city_name(txn, "rome", "cy")) != 3 {{ return 7; }}
    if People.by_city_name(txn, "rome", "nobody").len() != 0 {{ return 8; }}
    // New rows use the new layout and keep the index in step.
    let e = People {{ id: 5, name: "bea", city: "oslo", age: "9y", score: 1 }};
    if e.insert(txn) != 0 {{ return 9; }}
    if names(People.by_city_name_prefix1(txn, "oslo")) != 4152 {{ return 10; }}
    if People.all(txn).len() != 5 {{ return 11; }}
    if codira_db_commit(txn) < 0 {{ return 12; }}
    if codira_db_close(db) != 0 {{ return 13; }}
    0
}}

// What a second run sees: the table as it was left, nothing converted.
func again_steps() -> i64 {{
    let db = open_db();
    if db <= 0 {{ return 1; }}
    let txn = codira_db_begin(db);
    if People.create_table(txn) != 0 {{ return 2; }}
    if People.schema_version(txn) != 2 {{ return 3; }}
    if People.all(txn).len() != 5 {{ return 4; }}
    if codira_db_commit(txn) < 0 {{ return 5; }}
    if codira_db_close(db) != 0 {{ return 6; }}
    0
}}
"#
    )
}

fn program(data: &Path, parts: &[&str], entry: &str) -> String {
    format!("{PRELUDE}{}\n{}", parts.join("\n"), v1_main(entry)).replace("{dir}", &literal(data))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn succeeded(output: &Output, step: &str) {
    let out = stdout(output);
    assert!(
        output.status.success() && out.contains(step),
        "{out}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_migration_renames_retypes_and_drops_then_does_nothing_the_second_time() {
    let data = tempfile::tempdir().unwrap();
    succeeded(&run(&program(data.path(), &[V1], "old_steps")), "step 0");
    // The converter prints once per row, so a second run shows it is not run.
    let converter = r#"println("convert"); f"{v}y""#;
    let migrated = v2(converter);
    let first = run(&program(data.path(), &[&migrated], "new_steps"));
    succeeded(&first, "step 0");
    assert_eq!(
        stdout(&first).matches("convert").count(),
        4,
        "{}",
        stdout(&first)
    );
    let second = run(&program(data.path(), &[&migrated], "again_steps"));
    succeeded(&second, "step 0");
    assert_eq!(
        stdout(&second).matches("convert").count(),
        0,
        "{}",
        stdout(&second)
    );
}

#[test]
fn a_conversion_that_panics_leaves_the_old_table_rows_and_indexes() {
    let data = tempfile::tempdir().unwrap();
    succeeded(&run(&program(data.path(), &[V1], "old_steps")), "step 0");
    // The converter panics on the third row it is given.
    let converter = r#"if v == 41 { panic("boom") } f"{v}y""#;
    let migrated = v2(converter);
    let crashed = run(&program(data.path(), &[&migrated], "new_steps"));
    assert!(!crashed.status.success());
    assert!(
        String::from_utf8_lossy(&crashed.stderr).contains("boom"),
        "{crashed:?}"
    );
    // The old declaration still reads the old table: version 1, every row,
    // and the composite index on the old column.
    succeeded(&run(&program(data.path(), &[V1], "old_read")), "step 0");
    // And the same migration without the panic goes through.
    let fine = v2(r#"f"{v}y""#);
    succeeded(&run(&program(data.path(), &[&fine], "new_steps")), "step 0");
}

#[test]
fn a_type_change_without_a_migrate_block_names_the_syntax() {
    let data = tempfile::tempdir().unwrap();
    succeeded(&run(&program(data.path(), &[V1], "old_steps")), "step 0");
    let retyped = r#"
table People {
    key id: i64,
    fullname: String,
    city: String,
    age: String,
    nick: String,
    index by_city_name(city, fullname),
}
func try_open() -> i64 {
    let db = open_db();
    let txn = codira_db_begin(db);
    let code = People.create_table(txn);
    codira_db_abort(txn);
    codira_db_close(db);
    code
}
"#;
    let output = run(&program(data.path(), &[retyped], "try_open"));
    let all = format!(
        "{}{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(all.contains("step -16"), "{all}");
    assert!(
        all.contains("column `age` is i64 in the database and String in the declaration")
            && all.contains("migrate { retype age: i64 via <function> }"),
        "{all}"
    );
}

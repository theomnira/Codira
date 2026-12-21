//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of `table` declarations: a Codira program declares a
//!   table, creates it, inserts, reads by key, scans by key range, queries by
//!   index, upserts and deletes in a transaction, commits, reopens the database
//!   and reads the rows back; two transactions see snapshot isolation and a
//!   write-write conflict; a program whose declaration differs from the stored
//!   table is refused.
//! - `codira check` rejects a malformed declaration and a query of the wrong
//!   type, each at the line it is on.

use std::{
    ffi::OsString,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use codira::run_with_args;
use codira_runtime::Runtime;

const DECLARATIONS: &str = r#"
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
"#;

const USERS: &str = r#"
table Users {
    key id: i64,
    name: String,
    score: f64,
    active: bool,
    index by_name(name),
    index by_score(score),
}

func user(id: i64, name: String, score: f64, active: bool) -> Users {
    Users { id: id, name: name, score: score, active: active }
}

// The ids of `rows` as one number: 1, 3 -> 13.
func ids(rows: [Users]) -> i64 {
    var total: i64 = 0;
    for r in rows { total = total * 10 + r.id; }
    total
}
"#;

const PROGRAM: &str = r#"
public func table_roundtrip() -> i64 {
    let dir = "{dir}/store";
    let db = codira_db_open(str_data(dir), str_len(dir), 0, 0);
    if db <= 0 { return 1; }
    let txn = codira_db_begin(db);
    if txn <= 0 { return 2; }
    if Users.create_table(txn) != 0 { return 3; }
    // Creating it again, in the same transaction, is the same table.
    if Users.create_table(txn) != 0 { return 4; }

    if user(1, "ann", 1.5, true).insert(txn) != 0 { return 5; }
    if user(2, "bob", -2.0, false).insert(txn) != 0 { return 6; }
    if user(3, "ann", 0.5, true).insert(txn) != 0 { return 7; }
    if user(4, "hélène", 9.0, false).insert(txn) != 0 { return 8; }
    // A second insert of a key is DB_ERR_DUPLICATE_KEY, and changes nothing.
    if user(2, "zed", 0.0, true).insert(txn) != -17 { return 9; }

    // By key.
    let bob = Users.get(txn, 2);
    if bob == nil { return 10; }
    let b = bob!;
    if b.name != "bob" || b.score != -2.0 || b.active { return 11; }
    if Users.get(txn, 99) != nil { return 12; }
    let helene = Users.get(txn, 4)!;
    if helene.name != "hélène" || helene.name.len() != 8 { return 13; }
    // In key order, whole and by range (inclusive).
    if ids(Users.all(txn)) != 1234 { return 14; }
    if ids(Users.between(txn, 2, 3)) != 23 { return 15; }
    if ids(Users.between(txn, 5, 9)) != 0 { return 16; }
    // By index: equal values in key order; ranges in value order.
    if ids(Users.by_name(txn, "ann")) != 13 { return 17; }
    if ids(Users.by_name(txn, "nobody")) != 0 { return 18; }
    if ids(Users.by_score_between(txn, -2.0, 1.5)) != 231 { return 19; }
    if ids(Users.by_name_between(txn, "ann", "bob")) != 132 { return 20; }

    // An upsert moves a row between index entries; a delete removes them.
    if user(1, "zed", 1.5, true).upsert(txn) != 0 { return 21; }
    if ids(Users.by_name(txn, "ann")) != 3 { return 22; }
    if ids(Users.by_name(txn, "zed")) != 1 { return 23; }
    if Users.delete(txn, 3) != 1 { return 24; }
    if Users.delete(txn, 3) != 0 { return 25; }
    if ids(Users.by_name(txn, "ann")) != 0 { return 26; }
    if ids(Users.all(txn)) != 124 { return 27; }

    if codira_db_commit(txn) <= 0 { return 28; }
    if codira_db_close(db) != 0 { return 29; }
    0
}

public func table_read_back() -> i64 {
    let dir = "{dir}/store";
    let db = codira_db_open(str_data(dir), str_len(dir), 1, 0);
    if db <= 0 { return 101; }
    let txn = codira_db_begin(db);
    // The stored table is the declared one.
    if Users.create_table(txn) != 0 { return 102; }
    if ids(Users.all(txn)) != 124 { return 103; }
    if ids(Users.by_name(txn, "zed")) != 1 { return 104; }
    if Users.get(txn, 4)!.name != "hélène" { return 105; }
    codira_db_abort(txn);
    if codira_db_close(db) != 0 { return 106; }
    0
}

public func table_isolation() -> i64 {
    let dir = "{dir}/isolation";
    let db = codira_db_open(str_data(dir), str_len(dir), 2, 0);
    if db <= 0 { return 201; }
    let setup = codira_db_begin(db);
    if Users.create_table(setup) != 0 { return 202; }
    if user(1, "ann", 1.0, true).insert(setup) != 0 { return 203; }
    if codira_db_commit(setup) != 1 { return 204; }

    let first = codira_db_begin(db);
    let second = codira_db_begin(db);
    // Each reads the snapshot it began with.
    if user(2, "bob", 2.0, true).insert(first) != 0 { return 205; }
    if ids(Users.all(first)) != 12 { return 206; }
    if ids(Users.all(second)) != 1 { return 207; }
    if codira_db_commit(first) != 2 { return 208; }
    // `second` still does not see it, and its write to the same row loses.
    if ids(Users.all(second)) != 1 { return 209; }
    if user(2, "bob", 3.0, true).upsert(second) != 0 { return 210; }
    if codira_db_commit(second) != -3 { return 211; }
    let after = codira_db_begin(db);
    if Users.get(after, 2)!.score != 2.0 { return 212; }
    codira_db_abort(after);
    if codira_db_close(db) != 0 { return 213; }
    0
}
"#;

/// A composite key (day, then who) and nullable columns.
const EVENTS: &str = r#"
table Events {
    key day: i64,
    key who: String,
    note: String?,
    weight: f64?,
    index by_note(note),
}

func event(day: i64, who: String, note: String?, weight: f64?) -> Events {
    Events { day: day, who: who, note: note, weight: weight }
}

// "day.who" of each row, joined: the key order of the result.
func days(rows: [Events]) -> i64 {
    var total: i64 = 0;
    for r in rows { total = total * 10 + r.day; }
    total
}

public func events_roundtrip() -> i64 {
    let dir = "{dir}/events";
    let db = codira_db_open(str_data(dir), str_len(dir), 2, 0);
    if db <= 0 { return 1; }
    let txn = codira_db_begin(db);
    if Events.create_table(txn) != 0 { return 2; }
    let x: String = "x";
    let y: String = "y";
    let w: f64? = 2.5;
    if event(2, "bob", x, w).insert(txn) != 0 { return 3; }
    if event(1, "zed", nil, nil).insert(txn) != 0 { return 4; }
    if event(1, "ann", y, nil).insert(txn) != 0 { return 5; }
    if event(1, "ann2", nil, 1.5).insert(txn) != 0 { return 6; }
    // The same day and name is a duplicate; the same name on another day is not.
    if event(1, "ann", nil, nil).insert(txn) != -17 { return 7; }
    if event(2, "ann", nil, nil).insert(txn) != 0 { return 8; }

    // Rows come back by day, then by name.
    if days(Events.all(txn)) != 11122 { return 9; }
    if days(Events.with_day(txn, 1)) != 111 { return 10; }
    if Events.with_day(txn, 3).len() != 0 { return 11; }
    // The whole key, in order.
    let bob = Events.get(txn, 2, "bob");
    if bob == nil { return 12; }
    if bob!.note == nil || bob!.note!.len() != 1 { return 13; }
    if Events.get(txn, 2, "zed") != nil { return 14; }
    if Events.get(txn, 1, "ann")!.weight != nil { return 15; }
    if Events.get(txn, 1, "ann2")!.weight! != 1.5 { return 16; }
    // NULL is a value you can look rows up by, and it sorts first.
    if Events.by_note(txn, nil).len() != 3 { return 17; }
    if Events.by_note(txn, x).len() != 1 { return 18; }
    if Events.by_note_between(txn, y, y).len() != 1 { return 19; }
    // Writing NULL over a value moves the row between index entries.
    if event(2, "bob", nil, nil).upsert(txn) != 0 { return 20; }
    if Events.by_note(txn, x).len() != 0 { return 21; }
    if Events.by_note(txn, nil).len() != 4 { return 22; }
    if Events.delete(txn, 1, "zed") != 1 { return 23; }
    if Events.delete(txn, 1, "zed") != 0 { return 24; }
    if Events.all(txn).len() != 4 { return 25; }
    if codira_db_commit(txn) <= 0 { return 26; }
    if codira_db_close(db) != 0 { return 27; }
    0
}
"#;

/// A composite index, and a join along a `references` column.
const SHOP: &str = r#"
table Customers {
    key id: i64,
    name: String,
    city: String,
}

table Orders {
    key id: i64,
    customer: i64 references Customers.id,
    gift_for: i64? references Customers.id,
    city: String,
    total: i64,
    index by_city_total(city, total),
}

func order(id: i64, customer: i64, gift: i64?, city: String, total: i64) -> Orders {
    Orders { id: id, customer: customer, gift_for: gift, city: city, total: total }
}

func ids(rows: [Orders]) -> i64 {
    var out: i64 = 0;
    for r in rows { out = out * 10 + r.id; }
    out
}

func open_shop() -> i64 {
    let dir = "{dir}/shop";
    codira_db_open(str_data(dir), str_len(dir), 2, 0)
}

public func shop_write() -> i64 {
    let db = open_shop();
    if db <= 0 { return 1; }
    let txn = codira_db_begin(db);
    if Customers.create_table(txn) != 0 { return 2; }
    if Orders.create_table(txn) != 0 { return 3; }
    let ann = Customers { id: 1, name: "ann", city: "oslo" };
    let bob = Customers { id: 2, name: "bob", city: "rome" };
    if ann.insert(txn) != 0 { return 4; }
    if bob.insert(txn) != 0 { return 5; }
    let two: i64? = 2;
    if order(1, 1, nil, "oslo", 30).insert(txn) != 0 { return 6; }
    if order(2, 2, nil, "oslo", 10).insert(txn) != 0 { return 7; }
    if order(3, 1, two, "oslo", 20).insert(txn) != 0 { return 8; }
    if order(4, 2, nil, "rome", 20).insert(txn) != 0 { return 9; }
    // An order for a customer that does not exist is not in the join.
    if order(5, 9, nil, "rome", 5).insert(txn) != 0 { return 10; }
    if codira_db_commit(txn) <= 0 { return 11; }
    if codira_db_close(db) != 0 { return 12; }
    0
}

public func shop_read() -> i64 {
    let db = open_shop();
    if db <= 0 { return 1; }
    let txn = codira_db_begin(db);
    if Orders.create_table(txn) != 0 { return 2; }
    // Every column of the index, in order.
    if ids(Orders.by_city_total(txn, "oslo", 20)) != 3 { return 3; }
    if Orders.by_city_total(txn, "oslo", 99).len() != 0 { return 4; }
    // The first column alone, in order of the second.
    if ids(Orders.by_city_total_prefix1(txn, "oslo")) != 231 { return 5; }
    if ids(Orders.by_city_total_prefix1(txn, "rome")) != 54 { return 6; }
    // A range on every column: the entries between the two tuples.
    if ids(Orders.by_city_total_between(txn, "oslo", 15, "rome", 20)) != 3154 { return 7; }
    if ids(Orders.by_city_total_between(txn, "oslo", 10, "oslo", 20)) != 23 { return 8; }
    // The join: pairs of an order and its customer, in order key order.
    let pairs = Orders.join_customer(txn);
    if pairs.len() != 4 { return 9; }
    if pairs[0].0.id != 1 || pairs[0].1.name != "ann" { return 10; }
    if pairs[1].1.name != "bob" { return 11; }
    if pairs[3].0.id != 4 || pairs[3].1.city != "rome" { return 12; }
    // A nullable reference joins only the rows that have a value.
    let gifts = Orders.join_gift_for(txn);
    if gifts.len() != 1 || gifts[0].0.id != 3 || gifts[0].1.name != "bob" { return 13; }
    // One row, followed to its target.
    let o = Orders.get(txn, 1);
    if o == nil { return 14; }
    let who = o!.customer_target(txn);
    if who == nil || who!.name != "ann" { return 15; }
    let lost = Orders.get(txn, 5)!.customer_target(txn);
    if lost != nil { return 16; }
    // The same queries, descending and limited: ORDER BY .. DESC LIMIT n.
    if ids(Orders.all_ordered(txn, true, 2)) != 54 { return 19; }
    if ids(Orders.all_ordered(txn, false, -1)) != 12345 { return 20; }
    if ids(Orders.between_ordered(txn, 2, 4, true, 2)) != 43 { return 21; }
    if ids(Orders.by_city_total_ordered(txn, "oslo", 20, false, -1)) != 3 { return 22; }
    if ids(Orders.by_city_total_prefix1_ordered(txn, "oslo", true, 2)) != 13 { return 23; }
    if ids(Orders.by_city_total_prefix1_ordered(txn, "oslo", false, 0)) != 0 { return 24; }
    if ids(Orders.by_city_total_between_ordered(txn, "oslo", 15, "rome", 20, true, 2)) != 45 { return 25; }
    if ids(Orders.by_city_total_between_ordered(txn, "oslo", 15, "rome", 20, false, 1)) != 3 { return 26; }
    // Aggregates fold the range in the engine: no rows are built.
    if Orders.all_count(txn) != 5 { return 27; }
    if Orders.all_sum_total(txn) != 85 { return 28; }
    if Orders.all_min_total(txn)! != 5 { return 29; }
    if Orders.all_max_total(txn)! != 30 { return 30; }
    if Orders.by_city_total_prefix1_count(txn, "oslo") != 3 { return 31; }
    if Orders.by_city_total_prefix1_sum_total(txn, "oslo") != 60 { return 32; }
    if Orders.by_city_total_prefix1_max_total(txn, "oslo")! != 30 { return 33; }
    if Orders.by_city_total_prefix1_min_total(txn, "oslo")! != 10 { return 34; }
    if Orders.by_city_total_between_count(txn, "oslo", 15, "rome", 20) != 4 { return 35; }
    if Orders.by_city_total_between_sum_total(txn, "oslo", 15, "rome", 20) != 75 { return 36; }
    if Orders.between_count(txn, 2, 4) != 3 { return 37; }
    if Orders.between_sum_total(txn, 2, 4) != 50 { return 38; }
    if Orders.by_city_total_count(txn, "oslo", 20) != 1 { return 39; }
    if Orders.by_city_total_prefix1_count(txn, "nowhere") != 0 { return 40; }
    if Orders.by_city_total_prefix1_min_total(txn, "nowhere") != nil { return 41; }
    if Orders.by_city_total_prefix1_sum_total(txn, "nowhere") != 0 { return 42; }
    if codira_db_commit(txn) <= 0 { return 17; }
    if codira_db_close(db) != 0 { return 18; }
    0
}
"#;

/// A table as one program declares it, and as a later one does: a column
/// with a default, a composite index and a dropped index added.
const ITEMS_V1: &str = r#"
table Items {
    key id: i64,
    kind: String,
    index by_kind(kind),
}

public func items_v1() -> i64 {
    let dir = "{dir}/items";
    let db = codira_db_open(str_data(dir), str_len(dir), 2, 0);
    if db <= 0 { return 1; }
    let txn = codira_db_begin(db);
    if Items.create_table(txn) != 0 { return 2; }
    let one = Items { id: 1, kind: "b" };
    let two = Items { id: 2, kind: "a" };
    let three = Items { id: 3, kind: "b" };
    if one.insert(txn) != 0 { return 3; }
    if two.insert(txn) != 0 { return 4; }
    if three.insert(txn) != 0 { return 5; }
    if codira_db_commit(txn) <= 0 { return 6; }
    if codira_db_close(db) != 0 { return 7; }
    0
}
"#;

const ITEMS_V2: &str = r#"
table Items {
    key id: i64,
    kind: String,
    qty: i64 default 5,
    note: String?,
    index by_kind_qty(kind, qty),
}

func ids(rows: [Items]) -> i64 {
    var total: i64 = 0;
    for r in rows { total = total * 10 + r.id; }
    total
}

public func items_v2() -> i64 {
    let dir = "{dir}/items";
    let db = codira_db_open(str_data(dir), str_len(dir), 2, 0);
    if db <= 0 { return 1; }
    let txn = codira_db_begin(db);
    // The stored table has two columns and the `by_kind` index; this
    // declaration has two more columns and another index: evolved in place.
    if Items.create_table(txn) != 0 { return 2; }
    let old = Items.get(txn, 1);
    if old == nil { return 3; }
    if old!.qty != 5 { return 4; }
    if old!.note != nil { return 5; }
    // The index built from the rows that were there.
    if ids(Items.by_kind_qty_prefix1(txn, "b")) != 13 { return 6; }
    let fresh = Items { id: 4, kind: "b", qty: 1, note: nil };
    if fresh.insert(txn) != 0 { return 7; }
    if ids(Items.by_kind_qty_prefix1(txn, "b")) != 413 { return 8; }
    if codira_db_commit(txn) <= 0 { return 9; }
    if codira_db_close(db) != 0 { return 10; }
    0
}

// Declared again, as it is now stored: nothing to do.
public func items_v2_again() -> i64 {
    let dir = "{dir}/items";
    let db = codira_db_open(str_data(dir), str_len(dir), 2, 0);
    if db <= 0 { return 1; }
    let txn = codira_db_begin(db);
    if Items.create_table(txn) != 0 { return 2; }
    if ids(Items.all(txn)) != 1234 { return 3; }
    if codira_db_commit(txn) < 0 { return 4; }
    if codira_db_close(db) != 0 { return 5; }
    0
}
"#;

/// The same, with the `qty` column's type changed: refused.
const ITEMS_RETYPED: &str = r#"
table Items {
    key id: i64,
    kind: String,
    qty: String,
    note: String?,
    index by_kind_qty(kind, qty),
}

public func items_retyped() -> i64 {
    let dir = "{dir}/items";
    let db = codira_db_open(str_data(dir), str_len(dir), 2, 0);
    if db <= 0 { return 1; }
    let txn = codira_db_begin(db);
    let code = Items.create_table(txn);
    codira_db_abort(txn);
    codira_db_close(db);
    code
}
"#;

/// The same table as `USERS` with the score column an `i64`: not the stored
/// one.
const DIFFERENT_USERS: &str = r#"
table Users {
    key id: i64,
    name: String,
    score: i64,
    active: bool,
    index by_name(name),
    index by_score(score),
}

public func table_mismatch() -> i64 {
    let dir = "{dir}/store";
    let db = codira_db_open(str_data(dir), str_len(dir), 1, 0);
    if db <= 0 { return 301; }
    let txn = codira_db_begin(db);
    // DB_ERR_SCHEMA: the table exists with other columns.
    if Users.create_table(txn) != -16 { return 302; }
    codira_db_abort(txn);
    if codira_db_close(db) != 0 { return 303; }
    0
}
"#;

fn write_package(dir: &Path, source: &str) {
    std::fs::write(
        dir.join("codira.toml"),
        "[package]\nname=\"tables\"\nauthors=[]\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/mod.code"), source).unwrap();
}

fn build(dir: &Path) -> codira::ExitStatus {
    let args: Vec<OsString> = vec![
        "codira".into(),
        "build".into(),
        "--manifest-path".into(),
        dir.join("codira.toml").into(),
    ];
    run_with_args(args).unwrap()
}

fn load(project: &Path, source: &str) -> Runtime {
    write_package(project, source);
    assert_eq!(build(project), codira::ExitStatus::Success);
    let library = project.join("target/mod.codiralib");
    // Safety: the library was compiled by this test.
    unsafe { Runtime::builder(&library).finish() }.unwrap()
}

fn literal(path: &Path) -> String {
    path.to_str()
        .unwrap()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn codira(dir: &Path, args: &[&str]) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(args)
        .arg("--manifest-path")
        .arg(dir.join("codira.toml"))
        .arg("--color")
        .arg("disable")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("`codira {}` hung", args.join(" "));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

#[test]
fn a_codira_program_uses_a_table_across_transactions_and_reopens() {
    let data = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let source = format!("{DECLARATIONS}{USERS}{PROGRAM}").replace("{dir}", &literal(data.path()));
    let runtime = load(project.path(), &source);
    for name in ["table_roundtrip", "table_read_back", "table_isolation"] {
        let step: i64 = runtime.invoke(name, ()).unwrap();
        assert_eq!(step, 0, "step {step} of `{name}` failed");
    }
}

#[test]
fn composite_keys_and_nullable_columns_work_through_a_program() {
    let data = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let source = format!("{DECLARATIONS}{EVENTS}").replace("{dir}", &literal(data.path()));
    let runtime = load(project.path(), &source);
    let step: i64 = runtime.invoke("events_roundtrip", ()).unwrap();
    assert_eq!(step, 0, "step {step} of `events_roundtrip` failed");
}

#[test]
fn composite_indexes_and_joins_work_through_a_program() {
    let data = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let source = format!("{DECLARATIONS}{SHOP}").replace("{dir}", &literal(data.path()));
    let runtime = load(project.path(), &source);
    // Written in one process image, read back after the database is reopened.
    for name in ["shop_write", "shop_read"] {
        let step: i64 = runtime.invoke(name, ()).unwrap();
        assert_eq!(step, 0, "step {step} of `{name}` failed");
    }
}

#[test]
fn a_table_is_evolved_when_a_later_declaration_adds_columns_and_indexes() {
    let data = tempfile::tempdir().unwrap();
    let step = |declarations: &str, program: &str, entry: &str| -> i64 {
        let project = tempfile::tempdir().unwrap();
        let source = format!("{declarations}{program}").replace("{dir}", &literal(data.path()));
        let runtime = load(project.path(), &source);
        runtime.invoke(entry, ()).unwrap()
    };
    assert_eq!(step(DECLARATIONS, ITEMS_V1, "items_v1"), 0);
    let both = format!("{ITEMS_V2}");
    assert_eq!(step(DECLARATIONS, &both, "items_v2"), 0);
    assert_eq!(step(DECLARATIONS, &both, "items_v2_again"), 0);
    // A type change is refused (DB_ERR_SCHEMA, -16), and the table is as it
    // was.
    assert_eq!(step(DECLARATIONS, ITEMS_RETYPED, "items_retyped"), -16);
    assert_eq!(step(DECLARATIONS, &both, "items_v2_again"), 0);
}

#[test]
fn a_declaration_that_differs_from_the_stored_table_is_refused() {
    let data = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let source = format!("{DECLARATIONS}{USERS}{PROGRAM}").replace("{dir}", &literal(data.path()));
    let runtime = load(first.path(), &source);
    let step: i64 = runtime.invoke("table_roundtrip", ()).unwrap();
    assert_eq!(step, 0);
    drop(runtime);

    let second = tempfile::tempdir().unwrap();
    let source = format!("{DECLARATIONS}{DIFFERENT_USERS}").replace("{dir}", &literal(data.path()));
    let runtime = load(second.path(), &source);
    let step: i64 = runtime.invoke("table_mismatch", ()).unwrap();
    assert_eq!(step, 0, "step {step} of `table_mismatch` failed");
}

#[test]
fn check_reports_misused_declarations_and_queries_where_they_are() {
    let project = tempfile::tempdir().unwrap();
    let source = format!(
        "{DECLARATIONS}
table NoKey {{
    id: i64,
}}

table Odd {{
    key id: i64,
    when: u8,
    index by_missing(nope),
}}

table Users {{
    key id: i64,
    name: String,
    index by_name(name),
}}

public func wrong(txn: i64) -> i64 {{
    let a = Users.get(txn, \"one\");
    let b = Users.by_name(txn, 3);
    let c = Users.by_age(txn, 3);
    0
}}
"
    );
    write_package(project.path(), &source);
    let (ok, out) = codira(project.path(), &["check"]);
    assert!(!ok, "{out}");
    for needle in [
        "table `NoKey` has no primary key",
        "column `when` of table `Odd` has type `u8`",
        "index `by_missing` is on `nope`, which is not a column of table `Odd`",
        "expected `i64`, found `str`",
        "expected `String`, found `{integer}`",
        "method `by_age` does not exist",
    ] {
        assert!(out.contains(needle), "wanted `{needle}` in:\n{out}");
    }
    // A table-wide problem is shown at the table's name.
    let at_name = out
        .lines()
        .skip_while(|l| !l.contains("table `NoKey` has no primary key"))
        .nth(1)
        .unwrap();
    assert!(
        at_name.contains("mod.code:") && !at_name.contains("mod.code:1:"),
        "{out}"
    );
    assert_eq!(build(project.path()), codira::ExitStatus::Error);
}

/// Derived query methods (`_ordered`, the aggregates) are generated for the
/// names a program mentions, in whichever of its files: here the table is
/// declared in one file and the methods are named in another.
#[test]
fn derived_methods_named_in_another_file_are_generated() {
    let dir = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname=\"tables\"\nauthors=[]\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("src/model.code"),
        "public table Orders { key id: i64, total: i64, index by_total(total) }\n",
    )
    .unwrap();
    let main = format!(
        r#"
import model.{{Orders}}

extern "C" {{
    func codira_db_open(path_addr: usize, path_len: usize, fsync: u32, checkpoint_wal_bytes: i64) -> i64;
    func codira_db_begin(db: i64) -> i64;
    func codira_db_commit(txn: i64) -> i64;
    func codira_db_close(db: i64) -> i32;
}}
extern "codira-intrinsic" {{
    func str_data(s: str) -> usize;
    func str_len(s: str) -> usize;
}}

public func from_other_file() -> i64 {{
    let dir = "{}/x";
    let db = codira_db_open(str_data(dir), str_len(dir), 2, 0);
    if db <= 0 {{ return 1; }}
    let txn = codira_db_begin(db);
    if Orders.create_table(txn) != 0 {{ return 2; }}
    let a = Orders {{ id: 1, total: 5 }};
    let b = Orders {{ id: 2, total: 7 }};
    if a.insert(txn) != 0 {{ return 3; }}
    if b.insert(txn) != 0 {{ return 4; }}
    if Orders.all_count(txn) != 2 {{ return 5; }}
    if Orders.all_sum_total(txn) != 12 {{ return 6; }}
    if Orders.by_total_count(txn, 7) != 1 {{ return 7; }}
    if Orders.all_ordered(txn, true, 1).len() != 1 {{ return 8; }}
    if codira_db_commit(txn) <= 0 {{ return 9; }}
    if codira_db_close(db) != 0 {{ return 10; }}
    0
}}
"#,
        literal(data.path())
    );
    std::fs::write(dir.path().join("src/mod.code"), main).unwrap();
    assert_eq!(build(dir.path()), codira::ExitStatus::Success);
    let library = dir.path().join("target/mod.codiralib");
    // Safety: the library was compiled by this test.
    let runtime = unsafe { Runtime::builder(&library).finish() }.unwrap();
    let step: i64 = runtime.invoke("from_other_file", ()).unwrap();
    assert_eq!(step, 0, "step {step}");
}

//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.db.transaction.transact`: a Codira program built
//!   and run by the real `codira` binary commits a transaction of table writes
//!   on `Ok` and aborts it on `Err`, on `?` and on a conflict, and the rows and
//!   every index (the composite one included) are checked afterwards.
//! - A panic inside a transaction ends the program (abnormally) and the
//!   reopened database holds nothing of it.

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

const TRANSACT: &str = r#"
import std.db.db.{db_open, db_begin, db_commit, db_close, db_abort}
import std.db.transaction.{transact, transact_retry, TxError, db_check}
import std.result.result.{Result}

class Tries { n: i64 }

table Items {
    key id: i64,
    kind: String,
    qty: i64,
    index by_kind(kind),
    index by_kind_qty(kind, qty),
}

func item(id: i64, kind: String, qty: i64) -> Items {
    Items { id: id, kind: kind, qty: qty }
}

func put(txn: i64, id: i64, kind: String, qty: i64) -> Result[i64, i64] {
    db_check(item(id, kind, qty).insert(txn))
}

// Inserts two rows, then fails when `fail` says so.
func two(txn: i64, fail: i64) -> Result[i64, i64] {
    put(txn, 1, "a", 10)?;
    put(txn, 2, "a", 20)?;
    if fail == 1 { return Result.Err(7); }
    if fail == 2 { put(txn, 1, "dup", 0)?; }   // duplicate key: `?` leaves
    Result.Ok(2)
}

func count(db: i64) -> i64 {
    let txn = db_begin(db);
    let n = Items.all(txn).len() as i64;
    let a = Items.by_kind(txn, "a").len() as i64;
    let q = Items.by_kind_qty_prefix1(txn, "a").len() as i64;
    let w = Items.by_kind_qty_between(txn, "a", 0, "a", 99).len() as i64;
    db_abort(txn);
    // Rows and both indexes must agree.
    if a != n || q != n || w != n { return -1; }
    n
}

public func transactions() -> i64 {
    let dir = "{dir}/tx";
    let db = db_open(dir, 2, 0);
    if db <= 0 { return 1; }
    let setup = db_begin(db);
    if Items.create_table(setup) != 0 { return 2; }
    if db_commit(setup) < 0 { return 3; }
    // Err from the body: nothing applied.
    match transact(db, func(txn: i64) -> Result[i64, i64] { two(txn, 1) }) {
        Result.Err(TxError.Aborted(7)) -> {},
        _ -> { return 4; },
    }
    if count(db) != 0 { return 5; }
    // `?` on a failed insert inside the body: the earlier inserts are undone.
    match transact(db, func(txn: i64) -> Result[i64, i64] { two(txn, 2) }) {
        Result.Err(TxError.Aborted(_)) -> {},
        _ -> { return 6; },
    }
    if count(db) != 0 { return 7; }
    // Ok commits both rows and their index entries.
    match transact(db, func(txn: i64) -> Result[i64, i64] { two(txn, 0) }) {
        Result.Ok(2) -> {},
        _ -> { return 8; },
    }
    if count(db) != 2 { return 9; }
    // An abort after an update and a delete restores both, index entries too.
    let r = transact(db, func(txn: i64) -> Result[i64, i64] {
        db_check(item(1, "b", 5).upsert(txn))?;
        db_check(Items.delete(txn, 2))?;
        Result.Err(1)
    });
    match r { Result.Err(TxError.Aborted(1)) -> {}, _ -> { return 10; } }
    if count(db) != 2 { return 11; }
    let check = db_begin(db);
    if Items.by_kind(check, "b").len() != 0 { return 12; }
    if Items.get(check, 1)!.qty != 10 { return 13; }
    db_abort(check);
    // A conflict: another transaction commits a write to row 1 first.
    let other = db_begin(db);
    let r = transact(db, func(txn: i64) -> Result[i64, i64] {
        db_check(item(1, "a", 11).upsert(txn))?;
        if item(1, "a", 12).upsert(other) != 0 { return Result.Err(9); }
        if db_commit(other) < 0 { return Result.Err(8); }
        Result.Ok(0)
    });
    match r { Result.Err(TxError.Conflict) -> {}, _ -> { return 14; } }
    if count(db) != 2 { return 15; }
    let check = db_begin(db);
    if Items.get(check, 1)!.qty != 12 { return 16; }
    db_abort(check);
    // A `transact` inside a `transact` of the same database runs nothing.
    let nested = transact(db, func(txn: i64) -> Result[i64, i64] {
        let inner = transact(db, func(t2: i64) -> Result[i64, i64] {
            let _ = item(7, "n", 1).insert(t2);
            Result.Ok(1)
        });
        match inner {
            Result.Err(TxError.Nested) -> Result.Ok(5),
            _ -> Result.Err(1),
        }
    });
    match nested { Result.Ok(5) -> {}, _ -> { return 18; } }
    if count(db) != 2 { return 19; }
    // The mark is gone afterwards: a later `transact` works.
    match transact(db, func(txn: i64) -> Result[i64, i64] { Result.Ok(3) }) {
        Result.Ok(3) -> {},
        _ -> { return 20; },
    }
    // A conflict is retried: the first attempt loses to another transaction,
    // the second reads the new row and wins.
    let tries = Tries { n: 0 };
    let r = transact_retry(db, 3, func(txn: i64) -> Result[i64, i64] {
        tries.n += 1;
        let seen = Items.get(txn, 1)!.qty;
        if tries.n == 1 {
            let other = db_begin(db);
            if item(1, "a", 100).upsert(other) != 0 { return Result.Err(9); }
            if db_commit(other) < 0 { return Result.Err(8); }
        }
        db_check(item(1, "a", seen + 1).upsert(txn))?;
        Result.Ok(seen)
    });
    match r { Result.Ok(100) -> {}, _ -> { return 21; } }
    if tries.n != 2 { return 22; }
    let check = db_begin(db);
    if Items.get(check, 1)!.qty != 101 { return 23; }
    db_abort(check);
    // Out of attempts: the conflict is returned; an `Err` is not retried.
    let again = Tries { n: 0 };
    let r = transact_retry(db, 2, func(txn: i64) -> Result[i64, i64] {
        again.n += 1;
        let _ = Items.get(txn, 1);
        let other = db_begin(db);
        if item(1, "a", 200 + again.n).upsert(other) != 0 { return Result.Err(9); }
        if db_commit(other) < 0 { return Result.Err(8); }
        db_check(item(1, "a", 0).upsert(txn))?;
        Result.Ok(0)
    });
    match r { Result.Err(TxError.Conflict) -> {}, _ -> { return 24; } }
    if again.n != 2 { return 25; }
    let stop = Tries { n: 0 };
    let r = transact_retry(db, 5, func(txn: i64) -> Result[i64, i64] {
        stop.n += 1;
        Result.Err(3)
    });
    match r { Result.Err(TxError.Aborted(3)) -> {}, _ -> { return 26; } }
    if stop.n != 1 { return 27; }
    if db_close(db) != 0 { return 17; }
    0
}
"#;

#[test]
fn transact_commits_on_ok_and_aborts_rows_and_indexes_otherwise() {
    let data = tempfile::tempdir().unwrap();
    let source = format!(
        "{}\npublic func main() {{ let step = transactions(); println(f\"step {{step}}\") }}",
        TRANSACT.replace("{dir}", &literal(data.path()))
    );
    let output = run(&source);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("step 0"), "{stdout}");
}

/// Rows written in a transaction that panics are not in the database the
/// next process opens: the process ends, nothing commits.
#[test]
fn a_panic_inside_a_transaction_leaves_nothing_behind() {
    let data = tempfile::tempdir().unwrap();
    let program = |main: String| {
        let text = TRANSACT.replace("{dir}", &literal(data.path()));
        // The tests's declarations, minus its own driver, plus this `main`.
        let text = text.replace("public func transactions()", "func transactions_unused()");
        format!("import std.sys.terminate.{{panic}}\n{text}\n{main}")
    };
    let first = run(&program(
        r#"
public func main() {
    let dir = "DIR/tx";
    let db = db_open(dir, 2, 0);
    let setup = db_begin(db);
    Items.create_table(setup);
    db_commit(setup);
    let r = transact(db, func(txn: i64) -> Result[i64, i64] {
        put(txn, 1, "a", 10)?;
        put(txn, 2, "a", 20)?;
        panic("boom")
    });
    println("not reached");
}
"#
        .replace("DIR", &literal(data.path())),
    ));
    assert!(!first.status.success(), "{first:?}");
    assert!(
        String::from_utf8_lossy(&first.stderr).contains("boom"),
        "{first:?}"
    );
    assert!(!String::from_utf8_lossy(&first.stdout).contains("not reached"));
    let second = run(&program(
        r#"
public func main() {
    let dir = "DIR/tx";
    let db = db_open(dir, 2, 0);
    let n = count(db);
    println(f"rows {n}");
}
"#
        .replace("DIR", &literal(data.path())),
    ));
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(
        second.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(stdout.contains("rows 0"), "{stdout}");
}

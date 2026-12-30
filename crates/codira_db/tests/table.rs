//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: November 4, 2026
//!
//! Functionality:
//! - Tests for the typed-table layer: schema validation, insert/get/
//!   upsert/delete, primary-key order of scans (including negative integers),
//!   durability across reopen, the add-column migration hook (defaults for old
//!   rows, idempotence, refusal to downgrade, concurrent writers on the old
//!   schema, conflicting migrations), and stale handles.

use std::{ops::Bound, sync::Arc};

use codira_db::{
    table::{Agg, Column, ColumnType, Migration, ScanOrder, Schema, Step, Table, Value},
    Db, Error, FaultStorage, FsyncPolicy, Options,
};

fn opts() -> Options {
    Options {
        fsync: FsyncPolicy::OnCommit,
        checkpoint_wal_bytes: None,
    }
}

fn users_schema() -> Schema {
    Schema::new(
        "users",
        vec![
            Column::new("id", ColumnType::I64),
            Column::new("name", ColumnType::Text),
            Column::new("score", ColumnType::F64),
        ],
        "id",
    )
    .unwrap()
}

fn user(id: i64, name: &str, score: f64) -> Vec<Value> {
    vec![Value::I64(id), Value::Text(name.into()), Value::F64(score)]
}

fn with_users(db: &Db) {
    let mut t = db.begin();
    let users = Table::create(&mut t, users_schema()).unwrap();
    for (id, name) in [(3, "carol"), (-5, "eve"), (1, "alice"), (2, "bob")] {
        users
            .insert(&mut t, &user(id, name, id as f64 / 2.0))
            .unwrap();
    }
    t.commit().unwrap();
}

fn migrations() -> Vec<Migration> {
    vec![
        Migration::AddColumn(Column::with_default(
            "active",
            ColumnType::Bool,
            Value::Bool(true),
        )),
        Migration::AddColumn(Column::with_default(
            "email",
            ColumnType::Text,
            Value::Text(String::new()),
        )),
    ]
}

#[test]
fn schema_validation() {
    let bad = |cols: Vec<Column>, pk: &str| Schema::new("t", cols, pk).is_err();
    assert!(bad(vec![], "id"));
    assert!(bad(vec![Column::new("id", ColumnType::I64)], "nope"));
    assert!(bad(vec![Column::new("x", ColumnType::F64)], "x"), "F64 key");
    assert!(bad(
        vec![
            Column::new("a", ColumnType::I64),
            Column::new("a", ColumnType::Text)
        ],
        "a"
    ));
    assert!(bad(
        vec![Column::with_default(
            "a",
            ColumnType::I64,
            Value::Bool(false)
        )],
        "a"
    ));
    assert!(Schema::new("", vec![Column::new("a", ColumnType::I64)], "a").is_err());
}

#[test]
fn insert_get_upsert_delete() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    with_users(&db);
    let mut t = db.begin();
    let users = Table::open(&t, "users").unwrap();
    assert_eq!(users.schema().version(), 1);
    assert_eq!(
        users.get(&t, &Value::I64(1)).unwrap(),
        Some(user(1, "alice", 0.5))
    );
    assert!(matches!(
        users.insert(&mut t, &user(1, "dup", 0.0)),
        Err(Error::DuplicateKey)
    ));
    users.upsert(&mut t, &user(1, "alice2", 9.0)).unwrap();
    assert!(users.delete(&mut t, &Value::I64(2)).unwrap());
    assert!(!users.delete(&mut t, &Value::I64(99)).unwrap());
    // Type errors.
    assert!(users.get(&t, &Value::Text("1".into())).is_err());
    assert!(users
        .insert(&mut t, &[Value::I64(7), Value::I64(7), Value::F64(0.0)])
        .is_err());
    assert!(users.insert(&mut t, &[Value::I64(7)]).is_err());
    t.commit().unwrap();
    let t = db.begin();
    assert_eq!(
        users.get(&t, &Value::I64(1)).unwrap(),
        Some(user(1, "alice2", 9.0))
    );
    assert_eq!(users.get(&t, &Value::I64(2)).unwrap(), None);
}

#[test]
fn scans_follow_primary_key_order() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    with_users(&db);
    let t = db.begin();
    let users = Table::open(&t, "users").unwrap();
    let ids = |rows: Vec<Vec<Value>>| {
        rows.into_iter()
            .map(|r| match r[0] {
                Value::I64(i) => i,
                _ => unreachable!(),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(users.scan(&t, Bound::Unbounded, Bound::Unbounded).unwrap()),
        vec![-5, 1, 2, 3]
    );
    assert_eq!(
        ids(users
            .scan(
                &t,
                Bound::Included(&Value::I64(0)),
                Bound::Excluded(&Value::I64(3))
            )
            .unwrap()),
        vec![1, 2]
    );
    // Rows of another table with a name sharing the prefix do not leak in.
    drop(t);
    let mut t = db.begin();
    let other = Table::create(
        &mut t,
        Schema::new("users2", vec![Column::new("id", ColumnType::I64)], "id").unwrap(),
    )
    .unwrap();
    other.insert(&mut t, &[Value::I64(100)]).unwrap();
    t.commit().unwrap();
    let t = db.begin();
    assert_eq!(
        ids(users.scan(&t, Bound::Unbounded, Bound::Unbounded).unwrap()),
        vec![-5, 1, 2, 3]
    );
}

#[test]
fn text_primary_keys_scan_in_byte_order() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let mut t = db.begin();
    let tags = Table::create(
        &mut t,
        Schema::new(
            "tags",
            vec![
                Column::new("tag", ColumnType::Text),
                Column::new("n", ColumnType::I64),
            ],
            "tag",
        )
        .unwrap(),
    )
    .unwrap();
    for (i, tag) in ["b", "a", "ab", "", "z"].iter().enumerate() {
        tags.insert(&mut t, &[Value::Text((*tag).into()), Value::I64(i as i64)])
            .unwrap();
    }
    let got: Vec<Value> = tags
        .scan(&t, Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
    let want: Vec<Value> = ["", "a", "ab", "b", "z"]
        .iter()
        .map(|s| Value::Text((*s).into()))
        .collect();
    assert_eq!(got, want);
}

#[test]
fn tables_survive_reopen_and_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Db::open_dir(dir.path(), opts()).unwrap();
        with_users(&db);
        db.checkpoint().unwrap();
        let mut t = db.begin();
        let users = Table::open(&t, "users").unwrap();
        users.insert(&mut t, &user(10, "zed", 1.0)).unwrap();
        t.commit().unwrap();
    }
    let db = Db::open_dir(dir.path(), opts()).unwrap();
    let t = db.begin();
    let users = Table::open(&t, "users").unwrap();
    assert_eq!(users.schema(), &users_schema());
    assert_eq!(
        users
            .scan(&t, Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .len(),
        5
    );
}

#[test]
fn add_column_migration_with_defaults() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Db::open_dir(dir.path(), opts()).unwrap();
        with_users(&db);
    }
    // A later program version opens the table with two migrations.
    {
        let db = Db::open_dir(dir.path(), opts()).unwrap();
        let mut t = db.begin();
        let users = Table::open_migrated(&mut t, "users", &migrations()).unwrap();
        assert_eq!(users.schema().version(), 3);
        let cols: Vec<&str> = users
            .schema()
            .columns()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(cols, vec!["id", "name", "score", "active", "email"]);
        assert_eq!(users.schema().columns()[3].added_in(), 2);
        assert_eq!(users.schema().columns()[4].added_in(), 3);
        // Old rows read with the defaults.
        let mut alice = user(1, "alice", 0.5);
        alice.extend([Value::Bool(true), Value::Text(String::new())]);
        assert_eq!(users.get(&t, &Value::I64(1)).unwrap(), Some(alice));
        // New rows store every column.
        let mut dan = user(4, "dan", 2.0);
        dan.extend([Value::Bool(false), Value::Text("dan@example.org".into())]);
        users.insert(&mut t, &dan).unwrap();
        t.commit().unwrap();
    }
    let db = Db::open_dir(dir.path(), opts()).unwrap();
    let mut t = db.begin();
    // Running the same migrations again is a no-op.
    let users = Table::open_migrated(&mut t, "users", &migrations()).unwrap();
    assert_eq!(users.schema().version(), 3);
    assert_eq!(
        users.get(&t, &Value::I64(4)).unwrap().unwrap()[4],
        Value::Text("dan@example.org".into())
    );
    // An older program (one migration) refuses the newer database.
    assert!(matches!(
        Table::open_migrated(&mut t, "users", &migrations()[..1]),
        Err(Error::Schema(_))
    ));
    // Opening at version 1 without migrations reads the stored version.
    assert_eq!(Table::open(&t, "users").unwrap().schema().version(), 3);
}

#[test]
fn bad_migrations_are_rejected() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    with_users(&db);
    let mut t = db.begin();
    let no_default = [Migration::AddColumn(Column::new("x", ColumnType::I64))];
    assert!(Table::open_migrated(&mut t, "users", &no_default).is_err());
    let dup = [Migration::AddColumn(Column::with_default(
        "name",
        ColumnType::Text,
        Value::Text(String::new()),
    ))];
    assert!(Table::open_migrated(&mut t, "users", &dup).is_err());
    let wrong_type = [Migration::AddColumn(Column::with_default(
        "x",
        ColumnType::I64,
        Value::Text(String::new()),
    ))];
    assert!(Table::open_migrated(&mut t, "users", &wrong_type).is_err());
    assert!(Table::open_migrated(&mut t, "nope", &migrations()).is_err());
}

#[test]
fn writer_on_the_old_schema_during_a_migration_stays_readable() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    with_users(&db);
    // An old-schema writer starts before the migration commits...
    let mut old_writer = db.begin();
    let old_users = Table::open(&old_writer, "users").unwrap();
    old_users
        .insert(&mut old_writer, &user(50, "old", 5.0))
        .unwrap();
    // ...the migration commits...
    let mut m = db.begin();
    Table::open_migrated(&mut m, "users", &migrations()).unwrap();
    m.commit().unwrap();
    // ...and the old writer commits too: disjoint keys, no conflict.
    old_writer.commit().unwrap();
    let t = db.begin();
    let users = Table::open(&t, "users").unwrap();
    let mut want = user(50, "old", 5.0);
    want.extend([Value::Bool(true), Value::Text(String::new())]);
    assert_eq!(users.get(&t, &Value::I64(50)).unwrap(), Some(want));
    // The old handle is now stale for new transactions.
    assert!(matches!(
        old_users.get(&t, &Value::I64(50)),
        Err(Error::SchemaChanged { .. })
    ));
}

#[test]
fn concurrent_migrations_and_creates_conflict() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    with_users(&db);
    let mut a = db.begin();
    let mut b = db.begin();
    Table::open_migrated(&mut a, "users", &migrations()).unwrap();
    Table::open_migrated(&mut b, "users", &migrations()[..1]).unwrap();
    a.commit().unwrap();
    assert!(matches!(b.commit(), Err(Error::Conflict { .. })));

    let mut a = db.begin();
    let mut b = db.begin();
    let s = || Schema::new("t", vec![Column::new("k", ColumnType::Bytes)], "k").unwrap();
    Table::create(&mut a, s()).unwrap();
    Table::create(&mut b, s()).unwrap();
    a.commit().unwrap();
    assert!(matches!(b.commit(), Err(Error::Conflict { .. })));
    let mut c = db.begin();
    assert!(Table::create(&mut c, s()).is_err(), "already exists");
}

#[test]
fn all_column_types_round_trip() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let mut t = db.begin();
    let table = Table::create(
        &mut t,
        Schema::new(
            "all",
            vec![
                Column::new("k", ColumnType::Bytes),
                Column::new("i", ColumnType::I64),
                Column::new("f", ColumnType::F64),
                Column::new("b", ColumnType::Bool),
                Column::new("s", ColumnType::Text),
            ],
            "k",
        )
        .unwrap(),
    )
    .unwrap();
    let row = vec![
        Value::Bytes(vec![0, 255, 1]),
        Value::I64(i64::MIN),
        Value::F64(-0.0),
        Value::Bool(true),
        Value::Text("héllo".into()),
    ];
    table.insert(&mut t, &row).unwrap();
    t.commit().unwrap();
    let t = db.begin();
    let got = table
        .get(&t, &Value::Bytes(vec![0, 255, 1]))
        .unwrap()
        .unwrap();
    assert_eq!(got, row);
    let Value::F64(f) = got[2] else {
        unreachable!()
    };
    assert!(f.is_sign_negative());
}

// ---- secondary indexes ----------------------------------------------------

fn indexed_schema() -> Schema {
    Schema::new(
        "people",
        vec![
            Column::new("id", ColumnType::I64),
            Column::new("name", ColumnType::Text),
            Column::new("age", ColumnType::I64),
            Column::new("score", ColumnType::F64),
        ],
        "id",
    )
    .unwrap()
    .with_indexes(&[
        ("by_age", "age"),
        ("by_name", "name"),
        ("by_score", "score"),
    ])
    .unwrap()
}

fn person(id: i64, name: &str, age: i64, score: f64) -> Vec<Value> {
    vec![
        Value::I64(id),
        Value::Text(name.into()),
        Value::I64(age),
        Value::F64(score),
    ]
}

fn ids(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r[0] {
            Value::I64(id) => id,
            _ => panic!("not an id"),
        })
        .collect()
}

fn with_people(db: &Db) -> Table {
    let mut t = db.begin();
    let people = Table::create(&mut t, indexed_schema()).unwrap();
    for (id, name, age, score) in [
        (1, "ann", 30, 1.5),
        (2, "bob", -4, -2.5),
        (3, "cy", 30, 0.0),
        (4, "a\0b", 41, -0.0),
        (5, "ann", 25, 9.0),
    ] {
        people
            .insert(&mut t, &person(id, name, age, score))
            .unwrap();
    }
    t.commit().unwrap();
    people
}

#[test]
fn index_schema_validation() {
    let base = || {
        Schema::new(
            "t",
            vec![
                Column::new("id", ColumnType::I64),
                Column::new("v", ColumnType::I64),
            ],
            "id",
        )
        .unwrap()
    };
    assert!(base().with_indexes(&[("by_v", "v")]).is_ok());
    for (indexes, needle) in [
        (vec![("by_x", "x")], "unknown column"),
        (vec![("by_id", "id")], "primary key"),
        (vec![("a", "v"), ("a", "v")], "duplicate index"),
        (vec![("", "v")], "index name"),
    ] {
        match base().with_indexes(&indexes) {
            Err(Error::Schema(msg)) => assert!(msg.contains(needle), "{msg}"),
            other => panic!("{indexes:?}: {other:?}"),
        }
    }
}

#[test]
fn index_lookup_and_range_scans_in_value_order() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let people = with_people(&db);
    let t = db.begin();
    let by = |index: &str, lo: Bound<&Value>, hi: Bound<&Value>| {
        ids(&people.index_scan(&t, index, lo, hi).unwrap())
    };
    let age = |n: i64| Value::I64(n);
    // Equal values come back in primary-key order.
    assert_eq!(
        ids(&people.index_lookup(&t, "by_age", &age(30)).unwrap()),
        vec![1, 3]
    );
    assert_eq!(
        ids(&people.index_lookup(&t, "by_age", &age(99)).unwrap()),
        Vec::<i64>::new()
    );
    // The whole index, ordered by age (negative first), then key.
    assert_eq!(
        by("by_age", Bound::Unbounded, Bound::Unbounded),
        vec![2, 5, 1, 3, 4]
    );
    // Every combination of bounds.
    assert_eq!(
        by(
            "by_age",
            Bound::Included(&age(25)),
            Bound::Included(&age(30))
        ),
        vec![5, 1, 3]
    );
    assert_eq!(
        by(
            "by_age",
            Bound::Excluded(&age(25)),
            Bound::Included(&age(30))
        ),
        vec![1, 3]
    );
    assert_eq!(
        by(
            "by_age",
            Bound::Included(&age(25)),
            Bound::Excluded(&age(30))
        ),
        vec![5]
    );
    assert_eq!(
        by(
            "by_age",
            Bound::Excluded(&age(25)),
            Bound::Excluded(&age(41))
        ),
        vec![1, 3]
    );
    assert_eq!(
        by("by_age", Bound::Included(&age(31)), Bound::Unbounded),
        vec![4]
    );
    // Text values, including one with a NUL byte, in byte order.
    let name = |s: &str| Value::Text(s.into());
    assert_eq!(
        by("by_name", Bound::Unbounded, Bound::Unbounded),
        vec![4, 1, 5, 2, 3]
    );
    assert_eq!(
        ids(&people.index_lookup(&t, "by_name", &name("ann")).unwrap()),
        vec![1, 5]
    );
    assert_eq!(
        ids(&people.index_lookup(&t, "by_name", &name("a")).unwrap()),
        Vec::<i64>::new()
    );
    // Floats in total order: -2.5 < -0.0 < 0.0 < 1.5 < 9.0.
    assert_eq!(
        by("by_score", Bound::Unbounded, Bound::Unbounded),
        vec![2, 4, 3, 1, 5]
    );
}

#[test]
fn index_entries_follow_upserts_and_deletes() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let people = with_people(&db);
    let mut t = db.begin();
    // Moving a row changes what each index finds; nothing is left behind.
    people.upsert(&mut t, &person(1, "zed", 77, 1.5)).unwrap();
    assert_eq!(
        ids(&people.index_lookup(&t, "by_age", &Value::I64(30)).unwrap()),
        vec![3]
    );
    assert_eq!(
        ids(&people.index_lookup(&t, "by_age", &Value::I64(77)).unwrap()),
        vec![1]
    );
    assert_eq!(
        ids(&people
            .index_lookup(&t, "by_name", &Value::Text("ann".into()))
            .unwrap()),
        vec![5]
    );
    assert!(people.delete(&mut t, &Value::I64(3)).unwrap());
    assert!(!people.delete(&mut t, &Value::I64(3)).unwrap());
    assert_eq!(
        ids(&people.index_lookup(&t, "by_age", &Value::I64(30)).unwrap()),
        Vec::<i64>::new()
    );
    // A duplicate insert changes nothing.
    assert!(people.insert(&mut t, &person(2, "dup", 1, 1.0)).is_err());
    assert_eq!(
        ids(&people.index_lookup(&t, "by_age", &Value::I64(1)).unwrap()),
        Vec::<i64>::new()
    );
    t.commit().unwrap();
    // Every index entry that remains points at a row, and the row says so.
    let t = db.begin();
    for index in ["by_age", "by_name", "by_score"] {
        let rows = people
            .index_scan(&t, index, Bound::Unbounded, Bound::Unbounded)
            .unwrap();
        assert_eq!(rows.len(), 4, "{index}");
    }
}

#[test]
fn index_misuse_is_an_error() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let people = with_people(&db);
    let t = db.begin();
    assert!(matches!(
        people.index_lookup(&t, "by_nothing", &Value::I64(1)),
        Err(Error::Schema(m)) if m.contains("no index")
    ));
    assert!(matches!(
        people.index_lookup(&t, "by_age", &Value::Text("x".into())),
        Err(Error::Schema(m)) if m.contains("column, got")
    ));
}

#[test]
fn indexes_survive_reopen_and_a_catalog_without_them_still_opens() {
    let storage = Arc::new(FaultStorage::new());
    {
        let db = Db::open(storage.clone(), opts()).unwrap();
        with_people(&db);
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    let db = Db::open(storage, opts()).unwrap();
    let t = db.begin();
    let people = Table::open(&t, "people").unwrap();
    assert_eq!(people.schema().indexes().len(), 3);
    assert_eq!(
        ids(&people.index_lookup(&t, "by_age", &Value::I64(30)).unwrap()),
        vec![1, 3]
    );
    // A table made without indexes has the catalog entry it always had.
    let mut t = db.begin();
    let plain = Table::create(&mut t, users_schema()).unwrap();
    assert!(plain.schema().indexes().is_empty());
}

#[test]
fn indexes_stay_after_a_migration_and_cover_old_rows() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    with_people(&db);
    let mut t = db.begin();
    let migrated = Table::open_migrated(
        &mut t,
        "people",
        &[Migration::AddColumn(Column::with_default(
            "nick",
            ColumnType::Text,
            Value::Text("-".into()),
        ))],
    )
    .unwrap();
    assert_eq!(migrated.schema().indexes().len(), 3);
    migrated
        .upsert(
            &mut t,
            &[
                Value::I64(1),
                Value::Text("ann".into()),
                Value::I64(31),
                Value::F64(1.5),
                Value::Text("a".into()),
            ],
        )
        .unwrap();
    // The row written before the migration is found, and read with the default.
    let rows = migrated
        .index_lookup(&t, "by_age", &Value::I64(30))
        .unwrap();
    assert_eq!(ids(&rows), vec![3]);
    assert_eq!(rows[0][4], Value::Text("-".into()));
    assert_eq!(
        ids(&migrated
            .index_lookup(&t, "by_age", &Value::I64(31))
            .unwrap()),
        vec![1]
    );
}

// ---- composite keys and NULL ---------------------------------------------

fn events_schema() -> Schema {
    Schema::new(
        "events",
        vec![
            Column::new("day", ColumnType::I64),
            Column::new("who", ColumnType::Text),
            Column::new("seq", ColumnType::I64),
            Column::nullable("note", ColumnType::Text),
            Column::nullable("weight", ColumnType::F64),
        ],
        "day",
    )
    .unwrap()
    .with_key(&["day", "who", "seq"])
    .unwrap()
    .with_indexes(&[("by_note", "note"), ("by_weight", "weight")])
    .unwrap()
}

fn event(day: i64, who: &str, seq: i64, note: Option<&str>, weight: Option<f64>) -> Vec<Value> {
    vec![
        Value::I64(day),
        Value::Text(who.into()),
        Value::I64(seq),
        note.map_or(Value::Null, |n| Value::Text(n.into())),
        weight.map_or(Value::Null, Value::F64),
    ]
}

fn keys(rows: &[Vec<Value>]) -> Vec<(i64, String, i64)> {
    rows.iter()
        .map(|r| match (&r[0], &r[1], &r[2]) {
            (Value::I64(d), Value::Text(w), Value::I64(s)) => (*d, w.clone(), *s),
            _ => panic!("not a key"),
        })
        .collect()
}

fn with_events(db: &Db) -> Table {
    let mut t = db.begin();
    let events = Table::create(&mut t, events_schema()).unwrap();
    for row in [
        event(2, "bob", 1, Some("x"), Some(1.5)),
        event(1, "zed", 9, None, None),
        event(1, "ann", 2, Some("y"), None),
        event(1, "ann", 1, None, Some(-1.0)),
        event(1, "an", 5, Some("x"), None),
        event(-3, "a\0b", 0, None, None),
    ] {
        events.insert(&mut t, &row).unwrap();
    }
    t.commit().unwrap();
    events
}

#[test]
fn composite_keys_order_by_each_column_in_turn() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let events = with_events(&db);
    let t = db.begin();
    // Negative day first; within a day by name ("an" < "ann" < "zed", a
    // prefix sorts first and the NUL byte is just a byte), then by seq.
    let all = events.scan_prefix(&t, &[]).unwrap();
    assert_eq!(
        keys(&all),
        vec![
            (-3, "a\0b".to_string(), 0),
            (1, "an".to_string(), 5),
            (1, "ann".to_string(), 1),
            (1, "ann".to_string(), 2),
            (1, "zed".to_string(), 9),
            (2, "bob".to_string(), 1),
        ]
    );
    // A prefix of the key: the first column, then two.
    assert_eq!(events.scan_prefix(&t, &[Value::I64(1)]).unwrap().len(), 4);
    let ann = events
        .scan_prefix(&t, &[Value::I64(1), Value::Text("ann".into())])
        .unwrap();
    assert_eq!(keys(&ann).len(), 2);
    // `an` is not a prefix match of `ann`: the encoding is self-delimiting.
    let an = events
        .scan_prefix(&t, &[Value::I64(1), Value::Text("an".into())])
        .unwrap();
    assert_eq!(keys(&an), vec![(1, "an".to_string(), 5)]);
    assert!(events.scan_prefix(&t, &[Value::I64(7)]).unwrap().is_empty());
    // A whole key finds one row.
    let key = [Value::I64(2), Value::Text("bob".into()), Value::I64(1)];
    assert!(events.get_key(&t, &key).unwrap().is_some());
    assert!(events
        .get_key(
            &t,
            &[Value::I64(2), Value::Text("bob".into()), Value::I64(2)]
        )
        .unwrap()
        .is_none());
}

#[test]
fn composite_key_misuse_and_validation() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let events = with_events(&db);
    let mut t = db.begin();
    for (result, needle) in [
        (
            events.get(&t, &Value::I64(1)).map(|_| ()),
            "3 column(s), got 1",
        ),
        (
            events
                .get_key(&t, &[Value::I64(1), Value::I64(2), Value::I64(3)])
                .map(|_| ()),
            "is Text, got I64",
        ),
        (
            events
                .get_key(&t, &[Value::Null, Value::Text("a".into()), Value::I64(1)])
                .map(|_| ()),
            "got NULL",
        ),
        (
            events
                .scan_prefix(
                    &t,
                    &[
                        Value::I64(1),
                        Value::Text("a".into()),
                        Value::I64(1),
                        Value::I64(1),
                    ],
                )
                .map(|_| ()),
            "got 4 value(s)",
        ),
        (
            events
                .scan(&t, Bound::Unbounded, Bound::Unbounded)
                .map(|_| ()),
            "",
        ),
    ] {
        match result {
            Err(Error::Schema(m)) => assert!(m.contains(needle), "{m}"),
            Ok(()) if needle.is_empty() => {}
            other => panic!("{needle}: {other:?}"),
        }
    }
    // A duplicate full key is a duplicate.
    assert!(matches!(
        events.insert(&mut t, &event(1, "ann", 1, None, None)),
        Err(Error::DuplicateKey)
    ));
    // Deleting by full key removes the row and its index entries.
    assert!(events
        .delete_key(
            &mut t,
            &[Value::I64(1), Value::Text("ann".into()), Value::I64(2)]
        )
        .unwrap());
    let y = events
        .index_lookup(&t, "by_note", &Value::Text("y".into()))
        .unwrap();
    assert!(y.is_empty());

    let base = || {
        Schema::new(
            "t",
            vec![
                Column::new("a", ColumnType::I64),
                Column::new("b", ColumnType::F64),
                Column::nullable("c", ColumnType::I64),
            ],
            "a",
        )
        .unwrap()
    };
    for (key, needle) in [
        (vec![], "1 to 16"),
        (vec!["a", "a"], "given twice"),
        (vec!["a", "b"], "F64 cannot be a primary key"),
        (vec!["a", "c"], "cannot be nullable"),
        (vec!["a", "zz"], "no primary-key column"),
    ] {
        match base().with_key(&key) {
            Err(Error::Schema(m)) => assert!(m.contains(needle), "{key:?}: {m}"),
            other => panic!("{key:?}: {other:?}"),
        }
    }
    // A nullable single key column, and an index on a key column.
    assert!(matches!(
        Schema::new("t", vec![Column::nullable("a", ColumnType::I64)], "a"),
        Err(Error::Schema(m)) if m.contains("nullable")
    ));
    assert!(base()
        .with_indexes(&[("i", "c")])
        .unwrap()
        .with_key(&["a", "c"])
        .is_err());
}

#[test]
fn null_values_are_stored_indexed_and_typed() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let events = with_events(&db);
    let t = db.begin();
    let nulls = events.index_lookup(&t, "by_note", &Value::Null).unwrap();
    assert_eq!(nulls.len(), 3);
    let xs = events
        .index_lookup(&t, "by_note", &Value::Text("x".into()))
        .unwrap();
    assert_eq!(
        keys(&xs),
        vec![(1, "an".to_string(), 5), (2, "bob".to_string(), 1)]
    );
    // NULL sorts before every value.
    let ordered = events
        .index_scan(&t, "by_weight", Bound::Unbounded, Bound::Unbounded)
        .unwrap();
    let weights: Vec<&Value> = ordered.iter().map(|r| &r[4]).collect();
    assert_eq!(
        weights,
        vec![
            &Value::Null,
            &Value::Null,
            &Value::Null,
            &Value::Null,
            &Value::F64(-1.0),
            &Value::F64(1.5)
        ]
    );
    // A range of values does not include NULLs.
    let some = events
        .index_scan(
            &t,
            "by_weight",
            Bound::Included(&Value::F64(-5.0)),
            Bound::Unbounded,
        )
        .unwrap();
    assert_eq!(some.len(), 2);
    // A NULL in a column that is not nullable, a value of the wrong type in
    // a nullable one.
    let mut t = db.begin();
    let mut bad = event(5, "q", 1, None, None);
    bad[1] = Value::Null;
    assert!(matches!(events.insert(&mut t, &bad), Err(Error::Schema(_))));
    let mut wrong = event(5, "q", 1, None, None);
    wrong[3] = Value::I64(1);
    assert!(
        matches!(events.insert(&mut t, &wrong), Err(Error::Schema(m)) if m.contains("(nullable)"))
    );
    // Upserting NULL over a value moves the index entry.
    events
        .upsert(&mut t, &event(2, "bob", 1, None, None))
        .unwrap();
    assert_eq!(
        keys(
            &events
                .index_lookup(&t, "by_note", &Value::Text("x".into()))
                .unwrap()
        ),
        vec![(1, "an".to_string(), 5)]
    );
    assert_eq!(
        events
            .index_lookup(&t, "by_note", &Value::Null)
            .unwrap()
            .len(),
        4
    );
}

#[test]
fn composite_keys_and_nulls_survive_reopen_and_migration() {
    let storage = Arc::new(FaultStorage::new());
    {
        let db = Db::open(storage.clone(), opts()).unwrap();
        with_events(&db);
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    let db = Db::open(storage, opts()).unwrap();
    let mut t = db.begin();
    let events = Table::open(&t, "events").unwrap();
    assert_eq!(events.schema().primary_keys(), &[0, 1, 2]);
    assert!(events.schema().columns()[3].nullable);
    assert_eq!(events.scan_prefix(&t, &[]).unwrap().len(), 6);
    // A column added later may be nullable with a NULL default: old rows read
    // NULL.
    let migrated = Table::open_migrated(
        &mut t,
        "events",
        &[Migration::AddColumn(
            Column::nullable("extra", ColumnType::Bool).defaulting_to(Value::Null),
        )],
    )
    .unwrap();
    let rows = migrated.scan_prefix(&t, &[Value::I64(2)]).unwrap();
    assert_eq!(rows[0][5], Value::Null);
    assert_eq!(migrated.schema().primary_keys(), &[0, 1, 2]);
    // A non-nullable column cannot default to NULL.
    assert!(matches!(
        Table::open_migrated(
            &mut db.begin(),
            "events",
            &[
                Migration::AddColumn(Column::nullable("extra", ColumnType::Bool)),
                Migration::AddColumn(Column::with_default("bad", ColumnType::Bool, Value::Null)),
            ],
        ),
        Err(Error::Schema(m)) if m.contains("default")
    ));
}

// ---- composite indexes ----------------------------------------------------

fn pairs_schema() -> Schema {
    Schema::new(
        "pairs",
        vec![
            Column::new("id", ColumnType::I64),
            Column::new("city", ColumnType::Text),
            Column::new("age", ColumnType::I64),
            Column::nullable("tag", ColumnType::Text),
        ],
        "id",
    )
    .unwrap()
    .with_composite_indexes(&[
        ("by_city_age", vec!["city", "age"]),
        ("by_tag_city", vec!["tag", "city"]),
    ])
    .unwrap()
}

fn pair(id: i64, city: &str, age: i64, tag: Option<&str>) -> Vec<Value> {
    vec![
        Value::I64(id),
        Value::Text(city.into()),
        Value::I64(age),
        tag.map_or(Value::Null, |t| Value::Text(t.into())),
    ]
}

fn with_pairs(db: &Db) -> Table {
    let mut t = db.begin();
    let pairs = Table::create(&mut t, pairs_schema()).unwrap();
    for row in [
        pair(1, "oslo", 30, None),
        pair(2, "oslo", 25, Some("a")),
        pair(3, "os", 99, Some("a")),
        pair(4, "rome", -4, None),
        pair(5, "oslo", 30, Some("b")),
    ] {
        pairs.insert(&mut t, &row).unwrap();
    }
    t.commit().unwrap();
    pairs
}

#[test]
fn composite_indexes_order_by_each_column_in_turn() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let pairs = with_pairs(&db);
    let t = db.begin();
    let city = |s: &str| Value::Text(s.into());
    let age = |n: i64| Value::I64(n);
    let range = |lo: &[Value], hi: &[Value]| {
        ids(&pairs
            .index_scan_prefix(&t, "by_city_age", Bound::Included(lo), Bound::Included(hi))
            .unwrap())
    };
    // The exact pair, in primary-key order for equal pairs.
    assert_eq!(
        ids(&pairs
            .index_lookup_prefix(&t, "by_city_age", &[city("oslo"), age(30)])
            .unwrap()),
        vec![1, 5]
    );
    // A prefix: everything in `oslo`, by age ("os" is not a prefix match).
    assert_eq!(
        ids(&pairs
            .index_lookup_prefix(&t, "by_city_age", &[city("oslo")])
            .unwrap()),
        vec![2, 1, 5]
    );
    assert_eq!(
        ids(&pairs
            .index_lookup_prefix(&t, "by_city_age", &[city("os")])
            .unwrap()),
        vec![3]
    );
    // The whole index in order.
    assert_eq!(
        ids(&pairs
            .index_scan_prefix(&t, "by_city_age", Bound::Unbounded, Bound::Unbounded)
            .unwrap()),
        vec![3, 2, 1, 5, 4]
    );
    // A tuple range, and a prefix bound that covers the whole city.
    assert_eq!(
        range(&[city("oslo"), age(26)], &[city("oslo"), age(30)]),
        vec![1, 5]
    );
    assert_eq!(range(&[city("oslo")], &[city("rome")]), vec![2, 1, 5, 4]);
    // The one-value `index_scan` is a prefix of the first column.
    assert_eq!(
        ids(&pairs
            .index_scan(
                &t,
                "by_city_age",
                Bound::Included(&city("oslo")),
                Bound::Included(&city("oslo"))
            )
            .unwrap()),
        vec![2, 1, 5]
    );
    // NULLs sort first in a nullable column of a composite index.
    assert_eq!(
        ids(&pairs
            .index_lookup_prefix(&t, "by_tag_city", &[Value::Null])
            .unwrap()),
        vec![1, 4]
    );
    assert_eq!(
        ids(&pairs
            .index_lookup_prefix(&t, "by_tag_city", &[Value::Text("a".into()), city("os")])
            .unwrap()),
        vec![3]
    );
}

#[test]
fn composite_index_entries_follow_writes_and_misuse_is_an_error() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let pairs = with_pairs(&db);
    let mut t = db.begin();
    pairs
        .upsert(&mut t, &pair(1, "rome", 1, Some("z")))
        .unwrap();
    assert!(pairs.delete(&mut t, &Value::I64(5)).unwrap());
    let oslo = pairs
        .index_lookup_prefix(
            &t,
            "by_city_age",
            &[Value::Text("oslo".into()), Value::I64(30)],
        )
        .unwrap();
    assert!(oslo.is_empty());
    let rome = pairs
        .index_lookup_prefix(&t, "by_city_age", &[Value::Text("rome".into())])
        .unwrap();
    assert_eq!(ids(&rome), vec![4, 1]);
    for (values, needle) in [
        (vec![], "got 0 value(s)"),
        (
            vec![Value::Text("a".into()), Value::I64(1), Value::I64(2)],
            "got 3 value(s)",
        ),
        (vec![Value::I64(1)], "is on a Text"),
    ] {
        match pairs.index_lookup_prefix(&t, "by_city_age", &values) {
            Err(Error::Schema(m)) => assert!(m.contains(needle), "{m}"),
            other => panic!("{values:?}: {other:?}"),
        }
    }
    let base = || {
        Schema::new(
            "t",
            vec![
                Column::new("id", ColumnType::I64),
                Column::new("a", ColumnType::I64),
            ],
            "id",
        )
        .unwrap()
    };
    for (indexes, needle) in [
        (vec![("i", vec![])], "1 to 16"),
        (vec![("i", vec!["a", "a"])], "twice"),
        (vec![("i", vec!["a", "id"])], "primary key"),
        (vec![("i", vec!["a", "zz"])], "unknown column"),
    ] {
        match base().with_composite_indexes(&indexes) {
            Err(Error::Schema(m)) => assert!(m.contains(needle), "{m}"),
            other => panic!("{indexes:?}: {other:?}"),
        }
    }
}

#[test]
fn composite_indexes_survive_reopen() {
    let storage = Arc::new(FaultStorage::new());
    {
        let db = Db::open(storage.clone(), opts()).unwrap();
        with_pairs(&db);
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    let db = Db::open(storage, opts()).unwrap();
    let t = db.begin();
    let pairs = Table::open(&t, "pairs").unwrap();
    assert_eq!(pairs.schema().indexes()[0].columns, vec![1, 2]);
    assert_eq!(
        ids(&pairs
            .index_lookup_prefix(&t, "by_city_age", &[Value::Text("oslo".into())])
            .unwrap()),
        vec![2, 1, 5]
    );
}

#[test]
fn scans_can_run_in_reverse_and_stop_at_a_limit() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let pairs = with_pairs(&db);
    let mut t = db.begin();
    let city = |s: &str| Value::Text(s.into());
    let order = |reverse: bool, limit: usize| ScanOrder { reverse, limit };
    let index = |t: &codira_db::Txn<'_>, o: ScanOrder, lo: Bound<&[Value]>, hi: Bound<&[Value]>| {
        ids(&pairs
            .index_scan_ordered(t, "by_city_age", lo, hi, o)
            .unwrap())
    };
    let all = (Bound::Unbounded, Bound::Unbounded);
    // Ascending is the default; descending is its exact reverse.
    assert_eq!(
        index(&t, order(false, usize::MAX), all.0, all.1),
        vec![3, 2, 1, 5, 4]
    );
    assert_eq!(
        index(&t, order(true, usize::MAX), all.0, all.1),
        vec![4, 5, 1, 2, 3]
    );
    // A limit takes the first (or last) rows; zero takes none.
    assert_eq!(index(&t, order(false, 2), all.0, all.1), vec![3, 2]);
    assert_eq!(index(&t, order(true, 2), all.0, all.1), vec![4, 5]);
    assert_eq!(index(&t, order(true, 0), all.0, all.1), Vec::<i64>::new());
    assert_eq!(index(&t, order(false, 99), all.0, all.1).len(), 5);
    // Bounded ranges obey the order and the limit.
    let oslo = [city("oslo")];
    let range = (Bound::Included(&oslo[..]), Bound::Included(&oslo[..]));
    assert_eq!(
        index(&t, order(true, usize::MAX), range.0, range.1),
        vec![5, 1, 2]
    );
    assert_eq!(index(&t, order(true, 1), range.0, range.1), vec![5]);
    // The primary key, whole and by range.
    let key = |t: &codira_db::Txn<'_>, o: ScanOrder, lo: Bound<&Value>, hi: Bound<&Value>| {
        ids(&pairs.scan_ordered(t, lo, hi, o).unwrap())
    };
    assert_eq!(
        key(&t, order(true, 3), Bound::Unbounded, Bound::Unbounded),
        vec![5, 4, 3]
    );
    let (two, four) = (Value::I64(2), Value::I64(4));
    assert_eq!(
        key(
            &t,
            order(true, usize::MAX),
            Bound::Included(&two),
            Bound::Excluded(&four)
        ),
        vec![3, 2]
    );
    // The transaction's own writes merge in at their place, a delete hides a
    // committed row, and an update moves a row to its new index position.
    pairs.upsert(&mut t, &pair(6, "oslo", 27, None)).unwrap();
    assert!(pairs.delete(&mut t, &Value::I64(1)).unwrap());
    pairs.upsert(&mut t, &pair(2, "zzz", 1, None)).unwrap();
    let forward = ids(&pairs
        .index_scan_ordered(
            &t,
            "by_city_age",
            Bound::Unbounded,
            Bound::Unbounded,
            order(false, usize::MAX),
        )
        .unwrap());
    let mut backward = ids(&pairs
        .index_scan_ordered(
            &t,
            "by_city_age",
            Bound::Unbounded,
            Bound::Unbounded,
            order(true, usize::MAX),
        )
        .unwrap());
    backward.reverse();
    assert_eq!(forward, backward);
    assert!(!forward.contains(&1));
    assert_eq!(*forward.last().unwrap(), 2);
    assert_eq!(index(&t, order(true, 2), all.0, all.1), vec![2, 4]);
    assert_eq!(
        index(&t, order(false, 3), all.0, all.1),
        forward[..3].to_vec()
    );
    assert_eq!(
        key(&t, order(true, 2), Bound::Unbounded, Bound::Unbounded),
        vec![6, 5]
    );
}

/// `pairs_schema` as a later program declares it: a new column with a
/// default after the old ones, a new single-column index and a new composite
/// one, and `by_tag_city` dropped.
fn evolved_pairs_schema() -> Schema {
    let mut columns = pairs_schema().columns().to_vec();
    columns.push(Column::with_default(
        "score",
        ColumnType::I64,
        Value::I64(7),
    ));
    Schema::new("pairs", columns, "id")
        .unwrap()
        .with_composite_indexes(&[
            ("by_city_age", vec!["city", "age"]),
            ("by_age", vec!["age"]),
            ("by_score_city", vec!["score", "city"]),
        ])
        .unwrap()
}

#[test]
fn evolving_a_table_adds_columns_and_builds_and_drops_indexes() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    with_pairs(&db);
    let mut t = db.begin();
    let (pairs, change) = Table::evolve(&mut t, &evolved_pairs_schema()).unwrap();
    assert_eq!((change.from_version, change.to_version), (1, 2));
    assert_eq!(change.added_columns, vec!["score".to_string()]);
    assert_eq!(
        change.added_indexes,
        vec!["by_age".to_string(), "by_score_city".to_string()]
    );
    assert_eq!(change.dropped_indexes, vec!["by_tag_city".to_string()]);
    // Rows written before the column read its default.
    let row = pairs.get(&t, &Value::I64(2)).unwrap().unwrap();
    assert_eq!(row[4], Value::I64(7));
    // The new indexes were built from the existing rows.
    let all = |t: &codira_db::Txn<'_>, index: &str| {
        ids(&pairs
            .index_scan_prefix(t, index, Bound::Unbounded, Bound::Unbounded)
            .unwrap())
    };
    assert_eq!(all(&t, "by_age"), vec![4, 2, 1, 5, 3]);
    assert_eq!(all(&t, "by_score_city"), vec![3, 1, 2, 5, 4]);
    assert_eq!(all(&t, "by_city_age"), vec![3, 2, 1, 5, 4]);
    // The dropped index has no entries left and is no longer an index.
    assert!(pairs
        .index_scan_prefix(&t, "by_tag_city", Bound::Unbounded, Bound::Unbounded)
        .is_err());
    assert!(t
        .scan_prefix(b"\xFFcodira_db/idx/\x00\x05pairs\x00\x0bby_tag_city")
        .is_empty());
    // New writes use the new schema, and reopening shows it.
    pairs
        .insert(
            &mut t,
            &[
                Value::I64(9),
                Value::Text("oslo".into()),
                Value::I64(1),
                Value::Null,
                Value::I64(3),
            ],
        )
        .unwrap();
    assert_eq!(all(&t, "by_age"), vec![4, 9, 2, 1, 5, 3]);
    t.commit().unwrap();
    let t = db.begin();
    let reopened = Table::open(&t, "pairs").unwrap();
    assert_eq!(reopened.schema().version(), 2);
    assert_eq!(reopened.schema().columns().len(), 5);
    assert_eq!(
        reopened.get(&t, &Value::I64(1)).unwrap().unwrap()[4],
        Value::I64(7)
    );
    // Evolving to the same declaration again changes nothing.
    let mut t = db.begin();
    let (_, change) = Table::evolve(&mut t, &evolved_pairs_schema()).unwrap();
    assert!(change.is_empty());
    assert_eq!(change.to_version, 2);
}

#[test]
fn evolving_refuses_what_needs_a_migration_and_names_the_column() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    with_pairs(&db);
    let refused = |schema: Schema| -> String {
        let mut t = db.begin();
        match Table::evolve(&mut t, &schema) {
            Err(Error::Schema(message)) => message,
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("accepted"),
        }
    };
    let base = pairs_schema().columns().to_vec();
    let with = |columns: Vec<Column>| Schema::new("pairs", columns, "id").unwrap();
    // A type change.
    let mut changed = base.clone();
    changed[2] = Column::new("age", ColumnType::Text);
    let message = refused(with(changed));
    assert!(
        message.contains("column `age`")
            && message.contains("changing a column's type needs a migration"),
        "{message}"
    );
    // Nullability counts as a type.
    let mut changed = base.clone();
    changed[3] = Column::new("tag", ColumnType::Text);
    assert!(refused(with(changed)).contains("column `tag`"));
    // A removed column.
    let mut changed = base.clone();
    changed.remove(2);
    let message = refused(with(changed));
    assert!(
        message.contains("column `age`") && message.contains("removing a column needs a migration"),
        "{message}"
    );
    // A column inserted before an old one (so the old ones moved).
    let mut changed = base.clone();
    changed.insert(
        1,
        Column::with_default("extra", ColumnType::I64, Value::I64(0)),
    );
    let message = refused(with(changed));
    assert!(
        message.contains("column `city`") && message.contains("original order"),
        "{message}"
    );
    // A new column that is neither nullable nor defaulted.
    let mut changed = base.clone();
    changed.push(Column::new("score", ColumnType::I64));
    let message = refused(with(changed));
    assert!(
        message.contains("new column `score` has no default"),
        "{message}"
    );
    // A different primary key.
    let message = refused(Schema::new("pairs", base.clone(), "city").unwrap());
    assert!(message.contains("primary key"), "{message}");
    // A table that does not exist is a schema error too.
    let mut t = db.begin();
    assert!(Table::evolve(&mut t, &Schema::new("nope", base, "id").unwrap()).is_err());
    // Nothing was changed by the refusals.
    let t = db.begin();
    let pairs = Table::open(&t, "pairs").unwrap();
    assert_eq!(pairs.schema().version(), 1);
    assert_eq!(pairs.schema().columns().len(), 4);
}

/// A crash at any point of an evolution, then recovery: the table is the old
/// one or the new one, with its indexes agreeing with its rows, never a mix.
#[test]
fn a_crash_during_an_evolution_leaves_the_old_schema_or_the_new_one() {
    let setup = || {
        let storage = Arc::new(FaultStorage::new());
        let db = Db::open(storage.clone(), opts()).unwrap();
        with_pairs(&db);
        (storage, db)
    };
    // How many storage operations the evolution takes.
    let (storage, db) = setup();
    let before = storage.ops();
    let mut t = db.begin();
    Table::evolve(&mut t, &evolved_pairs_schema()).unwrap();
    t.commit().unwrap();
    let steps = storage.ops() - before;
    assert!(steps > 0);
    let (mut old, mut new) = (0, 0);
    for k in 0..=steps {
        for seed in [1u64, 2, 3] {
            let (storage, db) = setup();
            storage.set_crash_at(Some(storage.ops() + k), seed);
            let mut t = db.begin();
            let evolved = Table::evolve(&mut t, &evolved_pairs_schema());
            if evolved.is_ok() {
                let _ = t.commit();
            } else {
                drop(t);
            }
            drop(db);
            let image = Arc::new(storage.crash_image(seed));
            let db = Db::open(image, opts()).unwrap();
            let t = db.begin();
            let pairs = Table::open(&t, "pairs").unwrap();
            let scan = |index: &str| {
                ids(&pairs
                    .index_scan_prefix(&t, index, Bound::Unbounded, Bound::Unbounded)
                    .unwrap())
            };
            match pairs.schema().version() {
                1 => {
                    old += 1;
                    assert_eq!(pairs.schema().columns().len(), 4);
                    assert_eq!(scan("by_city_age"), vec![3, 2, 1, 5, 4]);
                    assert_eq!(scan("by_tag_city").len(), 5);
                    assert!(pairs
                        .index_scan_prefix(&t, "by_age", Bound::Unbounded, Bound::Unbounded)
                        .is_err());
                }
                2 => {
                    new += 1;
                    assert_eq!(pairs.schema().columns().len(), 5);
                    assert_eq!(scan("by_age"), vec![4, 2, 1, 5, 3]);
                    assert_eq!(scan("by_score_city"), vec![3, 1, 2, 5, 4]);
                    assert_eq!(scan("by_city_age"), vec![3, 2, 1, 5, 4]);
                    assert_eq!(
                        pairs.get(&t, &Value::I64(3)).unwrap().unwrap()[4],
                        Value::I64(7)
                    );
                    assert!(pairs
                        .index_scan_prefix(&t, "by_tag_city", Bound::Unbounded, Bound::Unbounded)
                        .is_err());
                }
                v => panic!("schema version {v}"),
            }
        }
    }
    // Both outcomes happen across the crash points.
    assert!(old > 0 && new > 0, "old {old}, new {new}");
}

/// `pairs_schema` after a migration: `city` renamed `town` (and the composite
/// index on it kept under its name), `age` retyped to text, `tag` dropped,
/// `score` added.
fn migrated_pairs_schema() -> Schema {
    Schema::new(
        "pairs",
        vec![
            Column::new("id", ColumnType::I64),
            Column::new("town", ColumnType::Text),
            Column::new("age", ColumnType::Text),
            Column::with_default("score", ColumnType::I64, Value::I64(7)),
        ],
        "id",
    )
    .unwrap()
    .with_composite_indexes(&[
        ("by_city_age", vec!["town", "age"]),
        ("by_age", vec!["age"]),
    ])
    .unwrap()
}

fn pair_steps() -> Vec<Step> {
    vec![
        Step::Rename {
            from: "city".into(),
            to: "town".into(),
        },
        Step::Retype {
            column: "age".into(),
        },
        Step::Drop {
            column: "tag".into(),
        },
    ]
}

/// Plans `migrated_pairs_schema`, converts `age` to text, applies it.
fn migrate_pairs(t: &mut codira_db::Txn<'_>) -> Result<(), Error> {
    let mut plan =
        Table::plan_rewrite(t, &migrated_pairs_schema(), &pair_steps())?.expect("a rewrite");
    assert!(plan.is_active(0) && !plan.is_active(1));
    for row in 0..plan.rows() {
        let Some(Value::I64(age)) = plan.old_cell(row, 0).cloned() else {
            panic!("not an age")
        };
        plan.set_cell(row, 0, Value::Text(format!("{age:03}")))?;
    }
    plan.commit(t).map(|_| ())
}

#[test]
fn a_migration_renames_retypes_and_drops_and_rebuilds_every_index() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    with_pairs(&db);
    let mut t = db.begin();
    migrate_pairs(&mut t).unwrap();
    t.commit().unwrap();
    let t = db.begin();
    let pairs = Table::open(&t, "pairs").unwrap();
    assert_eq!(pairs.schema().version(), 2);
    assert_eq!(
        pairs
            .schema()
            .columns()
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["id", "town", "age", "score"]
    );
    // Values: renamed column as it was, retyped converted, added defaulted.
    let row = pairs.get(&t, &Value::I64(3)).unwrap().unwrap();
    assert_eq!(
        row,
        vec![
            Value::I64(3),
            Value::Text("os".into()),
            Value::Text("099".into()),
            Value::I64(7)
        ]
    );
    // The composite index on the renamed column was rebuilt (same name, the
    // new column) and the index on the retyped column orders as text.
    let scan = |index: &str| {
        ids(&pairs
            .index_scan_prefix(&t, index, Bound::Unbounded, Bound::Unbounded)
            .unwrap())
    };
    assert_eq!(scan("by_city_age"), vec![3, 2, 1, 5, 4]);
    assert_eq!(scan("by_age"), vec![4, 2, 1, 5, 3]);
    let oslo = [Value::Text("oslo".into())];
    assert_eq!(
        ids(&pairs
            .index_scan_prefix(
                &t,
                "by_city_age",
                Bound::Included(&oslo),
                Bound::Included(&oslo)
            )
            .unwrap()),
        vec![2, 1, 5]
    );
    // No entry of the dropped index survives.
    assert!(t
        .scan_prefix(b"\xFFcodira_db/idx/\x00\x05pairs\x00\x0bby_tag_city")
        .is_empty());
    // Writing uses the new layout.
    drop(t);
    let mut t = db.begin();
    pairs
        .insert(
            &mut t,
            &[
                Value::I64(8),
                Value::Text("oslo".into()),
                Value::Text("010".into()),
                Value::I64(1),
            ],
        )
        .unwrap();
    assert_eq!(
        ids(&pairs
            .index_scan_prefix(
                &t,
                "by_city_age",
                Bound::Included(&oslo),
                Bound::Included(&oslo)
            )
            .unwrap()),
        vec![8, 2, 1, 5]
    );
    t.abort();

    // Running it again changes nothing: the plan finds nothing to rewrite,
    // evolve finds nothing to do, and the version stays.
    let mut t = db.begin();
    assert!(
        Table::plan_rewrite(&t, &migrated_pairs_schema(), &pair_steps())
            .unwrap()
            .is_none()
    );
    let (_, change) = Table::evolve(&mut t, &migrated_pairs_schema()).unwrap();
    assert!(change.is_empty());
    assert_eq!(change.to_version, 2);
}

#[test]
fn a_migration_refuses_what_it_does_not_say_and_writes_nothing_when_incomplete() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    with_pairs(&db);
    let plan_err = |schema: Schema, steps: &[Step]| -> String {
        let t = db.begin();
        match Table::plan_rewrite(&t, &schema, steps) {
            Err(Error::Schema(message)) => message,
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("accepted"),
        }
    };
    // A type change without a `retype`, a removal without a `drop`: the
    // message shows the syntax to write.
    let message = plan_err(
        migrated_pairs_schema(),
        &[
            Step::Rename {
                from: "city".into(),
                to: "town".into(),
            },
            Step::Drop {
                column: "tag".into(),
            },
        ],
    );
    assert!(
        message.contains("column `age` is i64 in the database and String")
            && message.contains("migrate { retype age: i64 via"),
        "{message}"
    );
    let message = plan_err(
        migrated_pairs_schema(),
        &[
            Step::Rename {
                from: "city".into(),
                to: "town".into(),
            },
            Step::Retype {
                column: "age".into(),
            },
        ],
    );
    assert!(
        message.contains("column `tag`") && message.contains("migrate { drop tag }"),
        "{message}"
    );
    let message = plan_err(
        migrated_pairs_schema(),
        &[
            Step::Retype {
                column: "age".into(),
            },
            Step::Drop {
                column: "tag".into(),
            },
        ],
    );
    assert!(
        message.contains("column `city`")
            && message.contains("migrate { rename city -> <new name> }"),
        "{message}"
    );
    // A retype of a column that is not declared, of a key column.
    assert!(plan_err(
        migrated_pairs_schema(),
        &[Step::Retype {
            column: "nope".into()
        }]
    )
    .contains("`retype nope`"));
    let mut keyed = pairs_schema().columns().to_vec();
    keyed[0] = Column::new("id", ColumnType::Text);
    let message = plan_err(
        Schema::new("pairs", keyed, "id").unwrap(),
        &[Step::Retype {
            column: "id".into(),
        }],
    );
    assert!(
        message.contains("key column `id` cannot be retyped"),
        "{message}"
    );
    // The plain evolution's refusal names the syntax too.
    let mut t = db.begin();
    let mut retyped = pairs_schema().columns().to_vec();
    retyped[2] = Column::new("age", ColumnType::Text);
    let Err(Error::Schema(message)) =
        Table::evolve(&mut t, &Schema::new("pairs", retyped, "id").unwrap())
    else {
        panic!()
    };
    assert!(
        message.contains("migrate { retype age: i64 via <function> }"),
        "{message}"
    );
    // A conversion that was not given for every row writes nothing.
    let mut t = db.begin();
    let mut plan = Table::plan_rewrite(&t, &migrated_pairs_schema(), &pair_steps())
        .unwrap()
        .unwrap();
    plan.set_cell(0, 0, Value::Text("x".into())).unwrap();
    // The wrong type of value is refused at the cell.
    assert!(plan.set_cell(1, 0, Value::I64(1)).is_err());
    assert!(plan.commit(&mut t).is_err());
    t.commit().unwrap();
    let t = db.begin();
    assert_eq!(Table::open(&t, "pairs").unwrap().schema().version(), 1);
}

/// A crash at any point of a migration that rewrites every row: the table is
/// the old one or the new one, never a mix of layouts.
#[test]
fn a_crash_during_a_migration_leaves_the_old_table_or_the_new_one() {
    let setup = || {
        let storage = Arc::new(FaultStorage::new());
        let db = Db::open(storage.clone(), opts()).unwrap();
        with_pairs(&db);
        (storage, db)
    };
    let (storage, db) = setup();
    let before = storage.ops();
    let mut t = db.begin();
    migrate_pairs(&mut t).unwrap();
    t.commit().unwrap();
    let steps = storage.ops() - before;
    assert!(steps > 0);
    let (mut old, mut new) = (0, 0);
    for k in 0..=steps {
        for seed in [1u64, 2, 3] {
            let (storage, db) = setup();
            storage.set_crash_at(Some(storage.ops() + k), seed);
            let mut t = db.begin();
            if migrate_pairs(&mut t).is_ok() {
                let _ = t.commit();
            } else {
                drop(t);
            }
            drop(db);
            let db = Db::open(Arc::new(storage.crash_image(seed)), opts()).unwrap();
            let t = db.begin();
            let pairs = Table::open(&t, "pairs").unwrap();
            let scan = |index: &str| {
                ids(&pairs
                    .index_scan_prefix(&t, index, Bound::Unbounded, Bound::Unbounded)
                    .unwrap())
            };
            let all: Vec<Vec<Value>> = pairs.scan(&t, Bound::Unbounded, Bound::Unbounded).unwrap();
            assert_eq!(all.len(), 5);
            match pairs.schema().version() {
                1 => {
                    old += 1;
                    assert!(all
                        .iter()
                        .all(|r| r.len() == 4 && matches!(r[2], Value::I64(_))));
                    assert_eq!(scan("by_city_age"), vec![3, 2, 1, 5, 4]);
                    assert_eq!(scan("by_tag_city").len(), 5);
                }
                2 => {
                    new += 1;
                    assert!(all.iter().all(|r| r.len() == 4
                        && matches!(r[2], Value::Text(_))
                        && r[3] == Value::I64(7)));
                    assert_eq!(scan("by_city_age"), vec![3, 2, 1, 5, 4]);
                    assert_eq!(scan("by_age"), vec![4, 2, 1, 5, 3]);
                    assert!(t
                        .scan_prefix(b"\xFFcodira_db/idx/\x00\x05pairs\x00\x0bby_tag_city")
                        .is_empty());
                }
                v => panic!("schema version {v}"),
            }
        }
    }
    assert!(old > 0 && new > 0, "old {old}, new {new}");
}

fn scores_schema() -> Schema {
    Schema::new(
        "scores",
        vec![
            Column::new("id", ColumnType::I64),
            Column::new("grp", ColumnType::Text),
            Column::nullable("x", ColumnType::F64),
            Column::new("n", ColumnType::I64),
        ],
        "id",
    )
    .unwrap()
    .with_composite_indexes(&[("by_grp", vec!["grp"]), ("by_grp_n", vec!["grp", "n"])])
    .unwrap()
}

fn score(id: i64, grp: &str, x: Option<f64>, n: i64) -> Vec<Value> {
    vec![
        Value::I64(id),
        Value::Text(grp.into()),
        x.map_or(Value::Null, Value::F64),
        Value::I64(n),
    ]
}

#[test]
fn aggregates_fold_a_range_without_collecting_rows() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let mut t = db.begin();
    let scores = Table::create(&mut t, scores_schema()).unwrap();
    for row in [
        score(1, "a", Some(1.5), 10),
        score(2, "a", None, 20),
        score(3, "b", Some(-2.0), 30),
        score(4, "a", Some(4.0), -5),
        score(5, "c", None, 7),
    ] {
        scores.insert(&mut t, &row).unwrap();
    }
    t.commit().unwrap();
    let mut t = db.begin();
    let (x, n) = (Some(2), Some(3));
    let key_all = |t: &codira_db::Txn<'_>, agg, column| {
        scores
            .aggregate_scan(t, Bound::Unbounded, Bound::Unbounded, agg, column)
            .unwrap()
    };
    // Over the whole table: counts rows, skips NULLs for sum, min and max.
    assert_eq!(key_all(&t, Agg::Count, None).value, Value::I64(5));
    assert_eq!(key_all(&t, Agg::Sum, x).value, Value::F64(3.5));
    assert_eq!(key_all(&t, Agg::Min, x).value, Value::F64(-2.0));
    assert_eq!(key_all(&t, Agg::Max, x).value, Value::F64(4.0));
    assert_eq!(key_all(&t, Agg::Sum, n).value, Value::I64(62));
    assert_eq!(key_all(&t, Agg::Min, n).value, Value::I64(-5));
    assert_eq!(key_all(&t, Agg::Max, n).value, Value::I64(30));
    assert_eq!(key_all(&t, Agg::Sum, x).rows, 5);
    // A key range.
    let (two, four) = (Value::I64(2), Value::I64(4));
    let range = scores
        .aggregate_scan(
            &t,
            Bound::Included(&two),
            Bound::Excluded(&four),
            Agg::Sum,
            n,
        )
        .unwrap();
    assert_eq!((range.rows, range.value), (2, Value::I64(50)));
    // An index prefix, and a range of an index: no row is read for a count.
    let a = [Value::Text("a".into())];
    let by = |t: &codira_db::Txn<'_>, index: &str, lo: &[Value], hi: &[Value], agg, column| {
        scores
            .aggregate_index(
                t,
                index,
                Bound::Included(lo),
                Bound::Included(hi),
                agg,
                column,
            )
            .unwrap()
    };
    assert_eq!(
        by(&t, "by_grp", &a, &a, Agg::Count, None).value,
        Value::I64(3)
    );
    assert_eq!(by(&t, "by_grp", &a, &a, Agg::Sum, n).value, Value::I64(25));
    assert_eq!(
        by(&t, "by_grp_n", &a, &a, Agg::Min, n).value,
        Value::I64(-5)
    );
    assert_eq!(by(&t, "by_grp", &a, &a, Agg::Max, x).value, Value::F64(4.0));
    let (lo, hi) = (
        [Value::Text("a".into()), Value::I64(10)],
        [Value::Text("b".into()), Value::I64(30)],
    );
    assert_eq!(
        by(&t, "by_grp_n", &lo, &hi, Agg::Count, None).value,
        Value::I64(3)
    );
    // Nothing in the range: count 0, sum 0, min and max NULL.
    let none = [Value::Text("zzz".into())];
    assert_eq!(
        by(&t, "by_grp", &none, &none, Agg::Count, None).value,
        Value::I64(0)
    );
    assert_eq!(
        by(&t, "by_grp", &none, &none, Agg::Sum, n).value,
        Value::I64(0)
    );
    assert_eq!(
        by(&t, "by_grp", &none, &none, Agg::Sum, x).value,
        Value::F64(0.0)
    );
    assert_eq!(
        by(&t, "by_grp", &none, &none, Agg::Min, n).value,
        Value::Null
    );
    // Only NULLs: sum 0, min NULL.
    let c = [Value::Text("c".into())];
    assert_eq!(by(&t, "by_grp", &c, &c, Agg::Sum, x).value, Value::F64(0.0));
    assert_eq!(by(&t, "by_grp", &c, &c, Agg::Max, x).value, Value::Null);
    // A composite key's prefix, and the whole table through it.
    // The transaction's own writes are in the aggregate.
    scores
        .insert(&mut t, &score(6, "a", Some(10.0), 100))
        .unwrap();
    assert!(scores.delete(&mut t, &Value::I64(1)).unwrap());
    scores.upsert(&mut t, &score(4, "b", Some(0.5), 1)).unwrap();
    assert_eq!(
        by(&t, "by_grp", &a, &a, Agg::Count, None).value,
        Value::I64(2)
    );
    assert_eq!(by(&t, "by_grp", &a, &a, Agg::Sum, n).value, Value::I64(120));
    assert_eq!(
        by(&t, "by_grp", &a, &a, Agg::Sum, x).value,
        Value::F64(10.0)
    );
    assert_eq!(key_all(&t, Agg::Count, None).value, Value::I64(5));
    // Every aggregate equals what the materialised rows give.
    let rows = scores.scan(&t, Bound::Unbounded, Bound::Unbounded).unwrap();
    let total: i64 = rows
        .iter()
        .map(|r| if let Value::I64(v) = r[3] { v } else { 0 })
        .sum();
    assert_eq!(key_all(&t, Agg::Sum, n).value, Value::I64(total));
    // Misuse is an error: a text column, a column for count, none for sum.
    let g = Some(1);
    assert!(scores
        .aggregate_scan(&t, Bound::Unbounded, Bound::Unbounded, Agg::Sum, g)
        .is_err());
    assert!(scores
        .aggregate_scan(&t, Bound::Unbounded, Bound::Unbounded, Agg::Count, n)
        .is_err());
    assert!(scores
        .aggregate_scan(&t, Bound::Unbounded, Bound::Unbounded, Agg::Sum, None)
        .is_err());
    assert!(scores
        .aggregate_index(
            &t,
            "nope",
            Bound::Unbounded,
            Bound::Unbounded,
            Agg::Count,
            None
        )
        .is_err());
}

#[test]
fn an_integer_sum_that_overflows_is_an_error_not_a_wrapped_number() {
    let db = Db::open(Arc::new(FaultStorage::new()), opts()).unwrap();
    let mut t = db.begin();
    let scores = Table::create(&mut t, scores_schema()).unwrap();
    scores
        .insert(&mut t, &score(1, "a", None, i64::MAX))
        .unwrap();
    scores.insert(&mut t, &score(2, "a", None, 1)).unwrap();
    let sum = scores.aggregate_scan(&t, Bound::Unbounded, Bound::Unbounded, Agg::Sum, Some(3));
    assert!(matches!(sum, Err(Error::TooLarge(_))), "{sum:?}");
    // Min and max do not overflow.
    let max = scores
        .aggregate_scan(&t, Bound::Unbounded, Bound::Unbounded, Agg::Max, Some(3))
        .unwrap();
    assert_eq!(max.value, Value::I64(i64::MAX));
}

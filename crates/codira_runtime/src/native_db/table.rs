//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The runtime's typed-table services: what the code a `table` declaration
//!   expands to calls (see `codira_hir`'s `table_derive`), over the engine's
//!   typed tables (`codira_db::table`) and the transactions of `native_db`.
//! - A table is described to every call by a *schema descriptor*, text of the
//!   form `Users;id:i,name:T,age:i;id;by_age:age` -- name; columns (`i` an
//!   `i64`, `f` an `f64`, `b` a `bool`, `t` text; a capital letter is a
//!   nullable column); the primary-key columns, comma separated, in key order;
//!   indexes as `index:column` or `index:column+column` for several columns
//!   (the last part may be empty or missing). A column may end in `=default`
//!   (see `parse_default`): what rows stored before the column existed read as.
//!   `codira_dbt_ensure` creates the table, or brings a stored one to the
//!   descriptor (new columns, new and dropped indexes) or refuses with a
//!   message naming the column. The descriptor is parsed on every call, so
//!   nothing outlives a transaction and a stale descriptor cannot be trusted by
//!   accident.
//! - Rows cross the boundary as *row handles*: a generation-checked handle on a
//!   vector of column values, filled and read one column at a time. Text moves
//!   a byte at a time, which keeps the boundary free of addresses and layouts
//!   at the cost of speed. A query returns a *row-set handle*, from which rows
//!   are copied into row handles.
//!
//! Errors are `DB_ERR_*` codes; the table layer adds [`DB_ERR_DUPLICATE_KEY`]
//! (an `insert` of a key the table has) and uses [`DB_ERR_SCHEMA`] for a
//! descriptor that does not parse, a table whose stored schema differs from
//! the declared one, a column of the wrong type, and an unknown index.

use std::ops::Bound;

use codira_db::{
    table::{Agg, Aggregate, Column, ColumnType, Rewrite, ScanOrder, Schema, Step, Table, Value},
    Error,
};
use parking_lot::Mutex;

use super::{
    bytes_from, error_code, guarded, refuse, with_txn, DB_ERR_BAD_HANDLE, DB_ERR_INVALID_ARGUMENT,
    DB_ERR_NOT_FOUND, DB_ERR_SCHEMA, DB_ERR_TOO_MANY_OPEN,
};
use crate::{native_handles::HandleTable, FunctionDefinition, IntoFunctionDefinition};

/// `insert` of a primary key the table already has in the transaction's
/// view. Nothing was written.
pub const DB_ERR_DUPLICATE_KEY: i32 = -17;

/// `query` flag: the range has a lower bound.
pub const DBT_HAS_LO: i32 = 1;
/// `query` flag: the lower bound is excluded.
pub const DBT_LO_EXCLUSIVE: i32 = 2;
/// `query` flag: the range has an upper bound.
pub const DBT_HAS_HI: i32 = 4;
/// `query` flag: the upper bound is excluded.
pub const DBT_HI_EXCLUSIVE: i32 = 8;
/// Flag of `codira_dbt_query` and `codira_dbt_prefix`: rows in descending
/// order.
pub const DBT_DESC: i32 = 16;

/// The most columns in a table, and the most bytes in one text value, a row
/// handle holds: bounds on what one program can ask the runtime to keep.
const MAX_COLUMNS: usize = 1024;

/// One column of a row being built or read. Text is kept as bytes while it
/// is built and checked to be UTF-8 when the row is written.
#[derive(Clone, Debug, PartialEq)]
enum Cell {
    Unset,
    Null,
    I64(i64),
    F64(f64),
    Bool(bool),
    Text(Vec<u8>),
}

type Row = Vec<Cell>;

static ROWS: Mutex<HandleTable<Row>> = Mutex::new(HandleTable::new(3));
static ROW_SETS: Mutex<HandleTable<Vec<Row>>> = Mutex::new(HandleTable::new(4));
/// Planned migrations: the rows of a table being rewritten, waiting for the
/// program's conversions.
static PLANS: Mutex<HandleTable<Rewrite>> = Mutex::new(HandleTable::new(8));

fn from_values(values: Vec<Value>) -> Row {
    values
        .into_iter()
        .map(|v| match v {
            Value::Null => Cell::Null,
            Value::I64(v) => Cell::I64(v),
            Value::F64(v) => Cell::F64(v),
            Value::Bool(v) => Cell::Bool(v),
            Value::Text(v) => Cell::Text(v.into_bytes()),
            Value::Bytes(v) => Cell::Text(v),
        })
        .collect()
}

fn to_values(row: &Row) -> Result<Vec<Value>, i32> {
    row.iter()
        .map(|cell| match cell {
            Cell::Unset => Err(refuse(DB_ERR_INVALID_ARGUMENT)),
            Cell::Null => Ok(Value::Null),
            Cell::I64(v) => Ok(Value::I64(*v)),
            Cell::F64(v) => Ok(Value::F64(*v)),
            Cell::Bool(v) => Ok(Value::Bool(*v)),
            Cell::Text(bytes) => String::from_utf8(bytes.clone())
                .map(Value::Text)
                .map_err(|_| refuse(DB_ERR_INVALID_ARGUMENT)),
        })
        .collect()
}

/// The value of a descriptor's `=default` part for a column of type `ty`.
fn parse_default(ty: ColumnType, text: &str) -> Option<Value> {
    Some(match ty {
        ColumnType::I64 => Value::I64(text.parse().ok()?),
        ColumnType::F64 => Value::F64(text.parse().ok()?),
        ColumnType::Bool => Value::Bool(match text {
            "0" => false,
            "1" => true,
            _ => return None,
        }),
        ColumnType::Text => {
            if !text.len().is_multiple_of(2) {
                return None;
            }
            let bytes: Option<Vec<u8>> = (0..text.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
                .collect();
            Value::Text(String::from_utf8(bytes?).ok()?)
        }
        // The language has no byte-string column.
        ColumnType::Bytes => return None,
    })
}

thread_local! {
    /// Why this thread's last `codira_dbt_ensure` refused a stored table.
    static LAST_SCHEMA_ERROR: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

// Accessed only through accessors that are never inlined: a task on a
// fiber may suspend between two accesses and resume on another thread, and
// an inlined access could reuse the previous thread's address (see
// `tasks::fiber`).
#[inline(never)]
fn with_last_schema_error<R>(f: impl FnOnce(&std::cell::RefCell<String>) -> R) -> R {
    LAST_SCHEMA_ERROR.with(f)
}

/// Exchanges the thread's last schema error with `state`: a switch to or
/// from a fiber (`tasks::fiber`), whose error is its own.
pub(crate) fn swap_fiber_schema_error(state: &mut String) {
    with_last_schema_error(|last| std::mem::swap(&mut *last.borrow_mut(), state));
}

/// Reports why a stored table was refused: to standard error, where the
/// program's author sees it, and as this thread's last schema error.
fn report_schema_error(message: &str) {
    eprintln!("error: {message}");
    with_last_schema_error(|last| *last.borrow_mut() = message.to_string());
}

/// Parses a schema descriptor (see the module docs).
fn parse_schema(addr: usize, len: usize) -> Result<Schema, i32> {
    // Safety: the program passes the descriptor text it owns.
    let bytes = unsafe { bytes_from(addr, len) }?;
    let text = std::str::from_utf8(bytes).map_err(|_| refuse(DB_ERR_SCHEMA))?;
    let bad = || refuse(DB_ERR_SCHEMA);
    let mut parts = text.split(';');
    let name = parts.next().filter(|n| !n.is_empty()).ok_or_else(bad)?;
    let mut columns = Vec::new();
    for column in parts.next().ok_or_else(bad)?.split(',') {
        let (cname, ty) = column.split_once(':').ok_or_else(bad)?;
        // `name:t=hex`: a default (the value rows written before the column
        // existed read as): decimal for `i`, `f` as written by Rust's `{:?}`,
        // `0`/`1` for `b`, the UTF-8 bytes in hex for `t`.
        let (ty, default) = match ty.split_once('=') {
            Some((ty, default)) => (ty, Some(default)),
            None => (ty, None),
        };
        let (ty, nullable) = match ty {
            "i" => (ColumnType::I64, false),
            "f" => (ColumnType::F64, false),
            "b" => (ColumnType::Bool, false),
            "t" => (ColumnType::Text, false),
            "I" => (ColumnType::I64, true),
            "F" => (ColumnType::F64, true),
            "B" => (ColumnType::Bool, true),
            "T" => (ColumnType::Text, true),
            _ => return Err(bad()),
        };
        let mut column = if nullable {
            Column::nullable(cname, ty)
        } else {
            Column::new(cname, ty)
        };
        if let Some(text) = default {
            column = column.defaulting_to(parse_default(ty, text).ok_or_else(bad)?);
        }
        columns.push(column);
        if columns.len() > MAX_COLUMNS {
            return Err(bad());
        }
    }
    let key = parts.next().ok_or_else(bad)?;
    let mut indexes = Vec::new();
    if let Some(list) = parts.next().filter(|l| !l.is_empty()) {
        for index in list.split(',') {
            let (name, columns) = index.split_once(':').ok_or_else(bad)?;
            indexes.push((name, columns.split('+').collect::<Vec<&str>>()));
        }
    }
    if parts.next().is_some() {
        return Err(bad());
    }
    let keys: Vec<&str> = key.split(',').collect();
    Schema::new(name, columns, keys[0])
        .and_then(|schema| {
            if keys.len() > 1 {
                schema.with_key(&keys)
            } else {
                Ok(schema)
            }
        })
        .and_then(|schema| schema.with_composite_indexes(&indexes))
        .map_err(|_| bad())
}

/// The table `schema` describes, as the transaction sees it. It must exist
/// and have exactly the declared columns, key and indexes.
fn open_table(txn: &codira_db::Txn<'_>, schema: &Schema) -> Result<Table, i32> {
    let table = Table::open(txn, schema.name()).map_err(|e| error_code(&e))?;
    let stored = table.schema();
    let same = stored.columns().len() == schema.columns().len()
        && stored
            .columns()
            .iter()
            .zip(schema.columns())
            .all(|(a, b)| a.name == b.name && a.ty == b.ty && a.nullable == b.nullable)
        && stored.primary_keys() == schema.primary_keys()
        && stored.indexes() == schema.indexes();
    if same {
        Ok(table)
    } else {
        Err(refuse(DB_ERR_SCHEMA))
    }
}

fn table_error(error: &Error) -> i32 {
    match error {
        Error::DuplicateKey => refuse(DB_ERR_DUPLICATE_KEY),
        other => error_code(other),
    }
}

/// A new row of `columns` unset columns. Returns a row handle or a negative
/// `DB_ERR_*` code.
pub extern "C" fn codira_dbt_row_new(columns: i64) -> i64 {
    guarded(|| {
        let Ok(columns) = usize::try_from(columns) else {
            return i64::from(refuse(DB_ERR_INVALID_ARGUMENT));
        };
        if columns == 0 || columns > MAX_COLUMNS {
            return i64::from(refuse(DB_ERR_INVALID_ARGUMENT));
        }
        ROWS.lock()
            .insert(vec![Cell::Unset; columns])
            .unwrap_or_else(|_| i64::from(refuse(DB_ERR_TOO_MANY_OPEN)))
    })
}

/// Frees a row handle. Returns `0` or `DB_ERR_BAD_HANDLE`.
pub extern "C" fn codira_dbt_row_free(row: i64) -> i32 {
    guarded(|| match ROWS.lock().remove(row) {
        Some(_) => 0,
        None => refuse(DB_ERR_BAD_HANDLE),
    })
}

/// Edits one column of a row in place.
fn set_cell(row: i64, column: i64, edit: impl FnOnce(&mut Cell)) -> i32 {
    let mut rows = ROWS.lock();
    let Some(cells) = rows.get_mut(row) else {
        return refuse(DB_ERR_BAD_HANDLE);
    };
    let Some(cell) = usize::try_from(column).ok().and_then(|c| cells.get_mut(c)) else {
        return refuse(DB_ERR_INVALID_ARGUMENT);
    };
    edit(cell);
    0
}

/// Reads one column of a row.
fn cell_of<R>(row: i64, column: i64, read: impl FnOnce(&Cell) -> Option<R>) -> Option<R> {
    let rows = ROWS.lock();
    let cell = rows.get(row)?.get(usize::try_from(column).ok()?)?;
    read(cell)
}

/// Stores an `i64` in a column of a row. Returns `0` or a negative `DB_ERR_*`
/// code.
pub extern "C" fn codira_dbt_row_set_i64(row: i64, column: i64, value: i64) -> i32 {
    guarded(|| set_cell(row, column, |c| *c = Cell::I64(value)))
}

/// Stores an `f64` in a column of a row. Returns `0` or a negative `DB_ERR_*`
/// code.
pub extern "C" fn codira_dbt_row_set_f64(row: i64, column: i64, value: f64) -> i32 {
    guarded(|| set_cell(row, column, |c| *c = Cell::F64(value)))
}

/// Stores a `bool` (non-zero is true) in a column of a row. Returns `0` or a
/// negative `DB_ERR_*` code.
pub extern "C" fn codira_dbt_row_set_bool(row: i64, column: i64, value: i32) -> i32 {
    guarded(|| set_cell(row, column, |c| *c = Cell::Bool(value != 0)))
}

/// Starts the text of a column afresh: empty. Follow with
/// [`codira_dbt_row_text_push`] for each byte.
pub extern "C" fn codira_dbt_row_set_text(row: i64, column: i64) -> i32 {
    guarded(|| set_cell(row, column, |c| *c = Cell::Text(Vec::new())))
}

/// Appends a byte to the text of a column ([`codira_dbt_row_set_text`] first).
pub extern "C" fn codira_dbt_row_text_push(row: i64, column: i64, byte: i32) -> i32 {
    guarded(|| {
        let mut rows = ROWS.lock();
        let Some(cells) = rows.get_mut(row) else {
            return refuse(DB_ERR_BAD_HANDLE);
        };
        match usize::try_from(column).ok().and_then(|c| cells.get_mut(c)) {
            Some(Cell::Text(bytes)) if (0..=255).contains(&byte) => {
                bytes.push(byte as u8);
                0
            }
            _ => refuse(DB_ERR_INVALID_ARGUMENT),
        }
    })
}

/// Makes a column NULL. Returns `0` or a negative `DB_ERR_*` code.
pub extern "C" fn codira_dbt_row_set_null(row: i64, column: i64) -> i32 {
    guarded(|| set_cell(row, column, |c| *c = Cell::Null))
}

/// Whether a column is NULL (`1`) or not (`0`).
pub extern "C" fn codira_dbt_row_is_null(row: i64, column: i64) -> i32 {
    guarded(|| cell_of(row, column, |c| Some(i32::from(matches!(c, Cell::Null)))).unwrap_or(0))
}

/// The `i64` in a column, or `0` if it holds something else (check types with
/// the schema; the generated code always asks for the declared type).
pub extern "C" fn codira_dbt_row_i64(row: i64, column: i64) -> i64 {
    guarded(|| {
        cell_of(row, column, |c| match c {
            Cell::I64(v) => Some(*v),
            _ => None,
        })
        .unwrap_or(0)
    })
}

/// The `f64` in a column, or `0.0` if it holds something else.
pub extern "C" fn codira_dbt_row_f64(row: i64, column: i64) -> f64 {
    catch_f64(|| {
        cell_of(row, column, |c| match c {
            Cell::F64(v) => Some(*v),
            _ => None,
        })
        .unwrap_or(0.0)
    })
}

fn catch_f64(body: impl FnOnce() -> f64) -> f64 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).unwrap_or(0.0)
}

/// The `bool` in a column (`1` or `0`), or `0` if it holds something else.
pub extern "C" fn codira_dbt_row_bool(row: i64, column: i64) -> i32 {
    guarded(|| {
        cell_of(row, column, |c| match c {
            Cell::Bool(v) => Some(i32::from(*v)),
            _ => None,
        })
        .unwrap_or(0)
    })
}

/// The byte length of the text in a column, or `0`.
pub extern "C" fn codira_dbt_row_text_len(row: i64, column: i64) -> i64 {
    guarded(|| {
        cell_of(row, column, |c| match c {
            Cell::Text(bytes) => Some(bytes.len() as i64),
            _ => None,
        })
        .unwrap_or(0)
    })
}

/// Byte `index` of the text in a column, or `0` when there is none.
pub extern "C" fn codira_dbt_row_text_byte(row: i64, column: i64, index: i64) -> i32 {
    guarded(|| {
        cell_of(row, column, |c| match c {
            Cell::Text(bytes) => usize::try_from(index)
                .ok()
                .and_then(|i| bytes.get(i))
                .map(|b| i32::from(*b)),
            _ => None,
        })
        .unwrap_or(0)
    })
}

/// Creates the table `schema` describes if the transaction sees none, and
/// checks that it is the declared one if it does. Returns `0`,
/// `DB_ERR_SCHEMA` (a different table of that name exists, or the descriptor
/// is malformed) or another `DB_ERR_*` code.
pub extern "C" fn codira_dbt_ensure(txn: i64, schema_addr: usize, schema_len: usize) -> i32 {
    guarded(|| {
        let schema = match parse_schema(schema_addr, schema_len) {
            Ok(schema) => schema,
            Err(code) => return code,
        };
        with_txn(txn, |txn| {
            if Table::open(txn, schema.name()).is_ok() {
                // The table exists: bring it to the declared schema (new
                // columns, new and dropped indexes), or refuse, writing
                // nothing, what needs a migration.
                return match Table::evolve(txn, &schema) {
                    Ok(_) => 0,
                    Err(Error::Schema(message)) => {
                        report_schema_error(&message);
                        refuse(DB_ERR_SCHEMA)
                    }
                    Err(error) => table_error(&error),
                };
            }
            match Table::create(txn, schema) {
                Ok(_) => 0,
                Err(error) => table_error(&error),
            }
        })
    })
}

fn write_row(txn: i64, schema_addr: usize, schema_len: usize, row: i64, replace: bool) -> i32 {
    let schema = match parse_schema(schema_addr, schema_len) {
        Ok(schema) => schema,
        Err(code) => return code,
    };
    let values = {
        let rows = ROWS.lock();
        let Some(cells) = rows.get(row) else {
            return refuse(DB_ERR_BAD_HANDLE);
        };
        match to_values(cells) {
            Ok(values) => values,
            Err(code) => return code,
        }
    };
    with_txn(txn, |txn| {
        let table = match open_table(txn, &schema) {
            Ok(table) => table,
            Err(code) => return code,
        };
        let result = if replace {
            table.upsert(txn, &values)
        } else {
            table.insert(txn, &values)
        };
        match result {
            Ok(()) => 0,
            Err(error) => table_error(&error),
        }
    })
}

/// Inserts the row; `DB_ERR_DUPLICATE_KEY` if its key is taken.
pub extern "C" fn codira_dbt_insert(
    txn: i64,
    schema_addr: usize,
    schema_len: usize,
    row: i64,
) -> i32 {
    guarded(|| write_row(txn, schema_addr, schema_len, row, false))
}

/// Inserts the row, or replaces the one with its key.
pub extern "C" fn codira_dbt_upsert(
    txn: i64,
    schema_addr: usize,
    schema_len: usize,
    row: i64,
) -> i32 {
    guarded(|| write_row(txn, schema_addr, schema_len, row, true))
}

/// The values of a key (or of a bound, or a key prefix): every column of the
/// row, in order.
fn key_values(row: i64) -> Result<Vec<Value>, i32> {
    let rows = ROWS.lock();
    let cells = rows.get(row).ok_or_else(|| refuse(DB_ERR_BAD_HANDLE))?;
    to_values(cells)
}

/// The row whose primary key is the one in the row `key` (one value per key
/// column, in key order): a new row handle, or `DB_ERR_NOT_FOUND`.
pub extern "C" fn codira_dbt_get(txn: i64, schema_addr: usize, schema_len: usize, key: i64) -> i64 {
    guarded(|| {
        let schema = match parse_schema(schema_addr, schema_len) {
            Ok(schema) => schema,
            Err(code) => return i64::from(code),
        };
        let key = match key_values(key) {
            Ok(key) => key,
            Err(code) => return i64::from(code),
        };
        with_txn(txn, |txn| {
            let table = match open_table(txn, &schema) {
                Ok(table) => table,
                Err(code) => return i64::from(code),
            };
            match table.get_key(txn, &key) {
                Ok(Some(values)) => ROWS
                    .lock()
                    .insert(from_values(values))
                    .unwrap_or_else(|_| i64::from(refuse(DB_ERR_TOO_MANY_OPEN))),
                Ok(None) => i64::from(refuse(DB_ERR_NOT_FOUND)),
                Err(error) => i64::from(table_error(&error)),
            }
        })
    })
}

/// Deletes the row whose primary key is in the row `key`.
/// Returns `1` if it existed, `0` if not, or a negative `DB_ERR_*` code.
pub extern "C" fn codira_dbt_delete(
    txn: i64,
    schema_addr: usize,
    schema_len: usize,
    key: i64,
) -> i32 {
    guarded(|| {
        let schema = match parse_schema(schema_addr, schema_len) {
            Ok(schema) => schema,
            Err(code) => return code,
        };
        let key = match key_values(key) {
            Ok(key) => key,
            Err(code) => return code,
        };
        with_txn(txn, |txn| {
            let table = match open_table(txn, &schema) {
                Ok(table) => table,
                Err(code) => return code,
            };
            match table.delete_key(txn, &key) {
                Ok(existed) => i32::from(existed),
                Err(error) => table_error(&error),
            }
        })
    })
}

/// A bound of a query: the values of the leading columns of the index (one
/// value for the primary key or a single-column index) and whether the bound
/// itself is excluded.
type Edge = Option<(Vec<Value>, bool)>;

/// The two bounds a query's flags and bound rows describe.
fn query_bounds(flags: i32, lo: i64, hi: i64) -> Result<(Edge, Edge), i32> {
    let bound = |has: i32, exclusive: i32, row: i64| -> Result<Edge, i32> {
        if flags & has == 0 {
            return Ok(None);
        }
        Ok(Some((key_values(row)?, flags & exclusive != 0)))
    };
    Ok((
        bound(DBT_HAS_LO, DBT_LO_EXCLUSIVE, lo)?,
        bound(DBT_HAS_HI, DBT_HI_EXCLUSIVE, hi)?,
    ))
}

fn edge(b: &Edge) -> Bound<&[Value]> {
    match b {
        None => Bound::Unbounded,
        Some((values, true)) => Bound::Excluded(values.as_slice()),
        Some((values, false)) => Bound::Included(values.as_slice()),
    }
}

/// The one value of a bound of the primary key (a single-column key).
fn first(b: Bound<&[Value]>) -> Result<Bound<&Value>, ()> {
    match b {
        Bound::Unbounded => Ok(Bound::Unbounded),
        Bound::Included([v]) => Ok(Bound::Included(v)),
        Bound::Excluded([v]) => Ok(Bound::Excluded(v)),
        _ => Err(()),
    }
}

/// The order a query asks for: descending when `DBT_DESC` is set, and at most
/// `limit` rows (a negative limit is no limit).
fn scan_order(flags: i32, limit: i64) -> ScanOrder {
    ScanOrder {
        reverse: flags & DBT_DESC != 0,
        limit: usize::try_from(limit).unwrap_or(usize::MAX),
    }
}

/// The rows whose value in the column of `index` (the primary key, when the
/// index name is empty) is within the range the flags and the one-column
/// rows `lo` and `hi` describe, in order. Returns a row-set handle, or a
/// negative `DB_ERR_*` code. A bound that is not flagged is ignored (pass
/// `0` for its row).
pub extern "C" fn codira_dbt_query(
    txn: i64,
    schema_addr: usize,
    schema_len: usize,
    index_addr: usize,
    index_len: usize,
    lo: i64,
    hi: i64,
    flags: i32,
    limit: i64,
) -> i64 {
    guarded(|| {
        let order = scan_order(flags, limit);
        let schema = match parse_schema(schema_addr, schema_len) {
            Ok(schema) => schema,
            Err(code) => return i64::from(code),
        };
        // Safety: the program passes an index name it owns.
        let index = match unsafe { bytes_from(index_addr, index_len) }
            .map_err(i64::from)
            .and_then(|b| std::str::from_utf8(b).map_err(|_| i64::from(refuse(DB_ERR_SCHEMA))))
        {
            Ok(index) => index.to_string(),
            Err(code) => return code,
        };
        let (lo, hi) = match query_bounds(flags, lo, hi) {
            Ok(bounds) => bounds,
            Err(code) => return i64::from(code),
        };
        with_txn(txn, |txn| {
            let table = match open_table(txn, &schema) {
                Ok(table) => table,
                Err(code) => return i64::from(code),
            };
            let rows = if index.is_empty() {
                // The primary key of a single-column key: one value a side.
                match (first(edge(&lo)), first(edge(&hi))) {
                    (Ok(lo), Ok(hi)) => table.scan_ordered(txn, lo, hi, order),
                    _ => return i64::from(refuse(DB_ERR_INVALID_ARGUMENT)),
                }
            } else {
                table.index_scan_ordered(txn, &index, edge(&lo), edge(&hi), order)
            };
            match rows {
                Ok(rows) => ROW_SETS
                    .lock()
                    .insert(rows.into_iter().map(from_values).collect())
                    .unwrap_or_else(|_| i64::from(refuse(DB_ERR_TOO_MANY_OPEN))),
                Err(error) => i64::from(table_error(&error)),
            }
        })
    })
}

// The `kind` of `codira_dbt_aggregate`, in bits 8 and up of its flags (the
// plain number in `codira_dbt_aggregate_prefix`).
const DBT_COUNT: i32 = 0;
const DBT_SUM: i32 = 1;
const DBT_MIN: i32 = 2;
const DBT_MAX: i32 = 3;

fn aggregate_kind(flags: i32) -> Option<Agg> {
    Some(match (flags >> 8) & 0xff {
        DBT_COUNT => Agg::Count,
        DBT_SUM => Agg::Sum,
        DBT_MIN => Agg::Min,
        DBT_MAX => Agg::Max,
        _ => return None,
    })
}

/// The row handle of an aggregate: column 0 is the number of rows in the
/// range, column 1 the value (NULL for the min or max of nothing).
fn aggregate_result(result: codira_db::Result<Aggregate>) -> i64 {
    match result {
        Ok(aggregate) => ROWS
            .lock()
            .insert(from_values(vec![
                Value::I64(i64::try_from(aggregate.rows).unwrap_or(i64::MAX)),
                aggregate.value,
            ]))
            .unwrap_or_else(|_| i64::from(refuse(DB_ERR_TOO_MANY_OPEN))),
        Err(error) => i64::from(table_error(&error)),
    }
}

/// An aggregate over the rows a query would return (the same `index`, `lo`,
/// `hi` and flags as [`codira_dbt_query`]; the primary key when `index` is
/// empty), computed from the entries in place, without building the rows:
/// `kind` in bits 8.. of `flags` is count, sum, min or max, over the column
/// at position `column` (ignored for count). Sum, min and max skip NULLs. A
/// sum of integers that overflows is `DB_ERR_TOO_LARGE`. Returns a row
/// handle (see [`aggregate_result`]) or a negative code.
pub extern "C" fn codira_dbt_aggregate(
    txn: i64,
    schema_addr: usize,
    schema_len: usize,
    index_addr: usize,
    index_len: usize,
    lo: i64,
    hi: i64,
    flags: i32,
    column: i64,
) -> i64 {
    guarded(|| {
        let schema = match parse_schema(schema_addr, schema_len) {
            Ok(schema) => schema,
            Err(code) => return i64::from(code),
        };
        // Safety: the program passes an index name it owns.
        let index = match unsafe { bytes_from(index_addr, index_len) }
            .map_err(i64::from)
            .and_then(|b| std::str::from_utf8(b).map_err(|_| i64::from(refuse(DB_ERR_SCHEMA))))
        {
            Ok(index) => index.to_string(),
            Err(code) => return code,
        };
        let Some(kind) = aggregate_kind(flags) else {
            return i64::from(refuse(DB_ERR_INVALID_ARGUMENT));
        };
        let column = if kind == Agg::Count {
            None
        } else {
            match usize::try_from(column) {
                Ok(column) => Some(column),
                Err(_) => return i64::from(refuse(DB_ERR_INVALID_ARGUMENT)),
            }
        };
        let (lo, hi) = match query_bounds(flags, lo, hi) {
            Ok(bounds) => bounds,
            Err(code) => return i64::from(code),
        };
        with_txn(txn, |txn| {
            let table = match open_table(txn, &schema) {
                Ok(table) => table,
                Err(code) => return i64::from(code),
            };
            aggregate_result(if index.is_empty() {
                match (first(edge(&lo)), first(edge(&hi))) {
                    (Ok(lo), Ok(hi)) => table.aggregate_scan(txn, lo, hi, kind, column),
                    _ => return i64::from(refuse(DB_ERR_INVALID_ARGUMENT)),
                }
            } else {
                table.aggregate_index(txn, &index, edge(&lo), edge(&hi), kind, column)
            })
        })
    })
}

/// [`codira_dbt_aggregate`] over the rows of a composite key whose leading key
/// columns are the values of the row `prefix` (every row when it is `0`).
pub extern "C" fn codira_dbt_aggregate_prefix(
    txn: i64,
    schema_addr: usize,
    schema_len: usize,
    prefix: i64,
    kind: i32,
    column: i64,
) -> i64 {
    guarded(|| {
        let schema = match parse_schema(schema_addr, schema_len) {
            Ok(schema) => schema,
            Err(code) => return i64::from(code),
        };
        let Some(kind) = aggregate_kind(kind << 8) else {
            return i64::from(refuse(DB_ERR_INVALID_ARGUMENT));
        };
        let column = if kind == Agg::Count {
            None
        } else {
            match usize::try_from(column) {
                Ok(column) => Some(column),
                Err(_) => return i64::from(refuse(DB_ERR_INVALID_ARGUMENT)),
            }
        };
        let prefix = if prefix == 0 {
            Vec::new()
        } else {
            match key_values(prefix) {
                Ok(prefix) => prefix,
                Err(code) => return i64::from(code),
            }
        };
        with_txn(txn, |txn| {
            let table = match open_table(txn, &schema) {
                Ok(table) => table,
                Err(code) => return i64::from(code),
            };
            aggregate_result(table.aggregate_prefix(txn, &prefix, kind, column))
        })
    })
}

/// The rows of a composite key whose leading key columns are the values of
/// the row `prefix` (which may have none: every row), in key order. Returns
/// a row-set handle or a negative `DB_ERR_*` code.
pub extern "C" fn codira_dbt_prefix(
    txn: i64,
    schema_addr: usize,
    schema_len: usize,
    prefix: i64,
    flags: i32,
    limit: i64,
) -> i64 {
    guarded(|| {
        let order = scan_order(flags, limit);
        let schema = match parse_schema(schema_addr, schema_len) {
            Ok(schema) => schema,
            Err(code) => return i64::from(code),
        };
        let prefix = if prefix == 0 {
            Vec::new()
        } else {
            match key_values(prefix) {
                Ok(prefix) => prefix,
                Err(code) => return i64::from(code),
            }
        };
        with_txn(txn, |txn| {
            let table = match open_table(txn, &schema) {
                Ok(table) => table,
                Err(code) => return i64::from(code),
            };
            match table.scan_prefix_ordered(txn, &prefix, order) {
                Ok(rows) => ROW_SETS
                    .lock()
                    .insert(rows.into_iter().map(from_values).collect())
                    .unwrap_or_else(|_| i64::from(refuse(DB_ERR_TOO_MANY_OPEN))),
                Err(error) => i64::from(table_error(&error)),
            }
        })
    })
}

/// Parses the steps of a `migrate` block: `rename:old>new;retype:column;
/// drop:column`, in order (the empty text is no steps).
fn parse_steps(addr: usize, len: usize) -> Result<Vec<Step>, i32> {
    // Safety: the program passes the text it owns.
    let bytes = unsafe { bytes_from(addr, len) }?;
    let text = std::str::from_utf8(bytes).map_err(|_| refuse(DB_ERR_SCHEMA))?;
    let bad = || refuse(DB_ERR_SCHEMA);
    let mut steps = Vec::new();
    for step in text.split(';').filter(|s| !s.is_empty()) {
        let (kind, rest) = step.split_once(':').ok_or_else(bad)?;
        steps.push(match kind {
            "rename" => {
                let (from, to) = rest.split_once('>').ok_or_else(bad)?;
                Step::Rename {
                    from: from.into(),
                    to: to.into(),
                }
            }
            "retype" => Step::Retype {
                column: rest.into(),
            },
            "drop" => Step::Drop {
                column: rest.into(),
            },
            _ => return Err(bad()),
        });
    }
    Ok(steps)
}

/// The version of the stored table of the descriptor, or a negative code.
pub extern "C" fn codira_dbt_version(txn: i64, schema_addr: usize, schema_len: usize) -> i64 {
    guarded(|| {
        let schema = match parse_schema(schema_addr, schema_len) {
            Ok(schema) => schema,
            Err(code) => return i64::from(code),
        };
        with_txn(txn, |txn| match Table::open(txn, schema.name()) {
            Ok(table) => i64::from(table.schema().version()),
            Err(error) => i64::from(table_error(&error)),
        })
    })
}

/// Plans the rewrite a `migrate` block asks for. Returns `0` when the stored
/// table needs none (the program then calls `codira_dbt_ensure`), a plan
/// handle (positive) when every row must be rewritten, or a negative code: a
/// refusal is reported on standard error, naming the column.
pub extern "C" fn codira_dbt_migrate_plan(
    txn: i64,
    schema_addr: usize,
    schema_len: usize,
    steps_addr: usize,
    steps_len: usize,
) -> i64 {
    guarded(|| {
        let schema = match parse_schema(schema_addr, schema_len) {
            Ok(schema) => schema,
            Err(code) => return i64::from(code),
        };
        let steps = match parse_steps(steps_addr, steps_len) {
            Ok(steps) => steps,
            Err(code) => return i64::from(code),
        };
        with_txn(txn, |txn| {
            // A table that is not stored yet is created, not migrated.
            if Table::open(txn, schema.name()).is_err() {
                return 0;
            }
            match Table::plan_rewrite(txn, &schema, &steps) {
                Ok(None) => 0,
                Ok(Some(plan)) => PLANS
                    .lock()
                    .insert(plan)
                    .unwrap_or_else(|_| i64::from(refuse(DB_ERR_TOO_MANY_OPEN))),
                Err(Error::Schema(message)) => {
                    report_schema_error(&message);
                    i64::from(refuse(DB_ERR_SCHEMA))
                }
                Err(error) => i64::from(table_error(&error)),
            }
        })
    })
}

/// How many rows a plan rewrites, or a negative code.
pub extern "C" fn codira_dbt_migrate_rows(plan: i64) -> i64 {
    guarded(|| match PLANS.lock().get(plan) {
        Some(plan) => plan.rows() as i64,
        None => i64::from(refuse(DB_ERR_BAD_HANDLE)),
    })
}

/// `1` when the `k`-th `retype` step of the plan converts anything, `0` when
/// the stored column already has the declared type, or a negative code.
pub extern "C" fn codira_dbt_migrate_active(plan: i64, k: i64) -> i32 {
    guarded(|| match PLANS.lock().get(plan) {
        Some(plan) => i32::from(usize::try_from(k).is_ok_and(|k| plan.is_active(k))),
        None => refuse(DB_ERR_BAD_HANDLE),
    })
}

/// The stored value the `k`-th `retype` converts in row `row`, as a new
/// one-column row handle, or a negative code.
pub extern "C" fn codira_dbt_migrate_old_cell(plan: i64, row: i64, k: i64) -> i64 {
    guarded(|| {
        let value = {
            let plans = PLANS.lock();
            let Some(plan) = plans.get(plan) else {
                return i64::from(refuse(DB_ERR_BAD_HANDLE));
            };
            match (usize::try_from(row), usize::try_from(k)) {
                (Ok(row), Ok(k)) => plan.old_cell(row, k).cloned(),
                _ => None,
            }
        };
        match value {
            Some(value) => ROWS
                .lock()
                .insert(from_values(vec![value]))
                .unwrap_or_else(|_| i64::from(refuse(DB_ERR_TOO_MANY_OPEN))),
            None => i64::from(refuse(DB_ERR_INVALID_ARGUMENT)),
        }
    })
}

/// Sets the converted value (column 0 of the one-column row `cell`) of the
/// `k`-th `retype` in row `row`. Returns `0` or a negative code.
pub extern "C" fn codira_dbt_migrate_set_cell(plan: i64, row: i64, k: i64, cell: i64) -> i32 {
    guarded(|| {
        let value = match key_values(cell) {
            Ok(mut values) if values.len() == 1 => values.remove(0),
            Ok(_) => return refuse(DB_ERR_INVALID_ARGUMENT),
            Err(code) => return code,
        };
        let mut plans = PLANS.lock();
        let Some(plan) = plans.get_mut(plan) else {
            return refuse(DB_ERR_BAD_HANDLE);
        };
        match (usize::try_from(row), usize::try_from(k)) {
            (Ok(row), Ok(k)) => match plan.set_cell(row, k, value) {
                Ok(()) => 0,
                Err(Error::Schema(message)) => {
                    report_schema_error(&message);
                    refuse(DB_ERR_SCHEMA)
                }
                Err(error) => table_error(&error),
            },
            _ => refuse(DB_ERR_INVALID_ARGUMENT),
        }
    })
}

/// Applies the plan in the transaction (every row rewritten, every index
/// rebuilt, the schema version raised) and frees it. Returns `0` or a
/// negative code; nothing is written on an error. A program that ends before
/// this call, a panic in a conversion included, leaves the table as it was.
pub extern "C" fn codira_dbt_migrate_commit(txn: i64, plan: i64) -> i32 {
    guarded(|| {
        let Some(plan) = PLANS.lock().remove(plan) else {
            return refuse(DB_ERR_BAD_HANDLE);
        };
        with_txn(txn, |txn| match plan.commit(txn) {
            Ok(_) => 0,
            Err(Error::Schema(message)) => {
                report_schema_error(&message);
                refuse(DB_ERR_SCHEMA)
            }
            Err(error) => table_error(&error),
        })
    })
}

/// How many rows a row set holds, or a negative code.
pub extern "C" fn codira_dbt_rows_len(rows: i64) -> i64 {
    guarded(|| match ROW_SETS.lock().get(rows) {
        Some(rows) => rows.len() as i64,
        None => i64::from(refuse(DB_ERR_BAD_HANDLE)),
    })
}

/// A copy of row `index` of a row set, as a new row handle, or a negative
/// code.
pub extern "C" fn codira_dbt_rows_row(rows: i64, index: i64) -> i64 {
    guarded(|| {
        let sets = ROW_SETS.lock();
        let Some(set) = sets.get(rows) else {
            return i64::from(refuse(DB_ERR_BAD_HANDLE));
        };
        let Some(row) = usize::try_from(index).ok().and_then(|i| set.get(i)) else {
            return i64::from(refuse(DB_ERR_INVALID_ARGUMENT));
        };
        ROWS.lock()
            .insert(row.clone())
            .unwrap_or_else(|_| i64::from(refuse(DB_ERR_TOO_MANY_OPEN)))
    })
}

/// Frees a row set. Returns `0` or `DB_ERR_BAD_HANDLE`.
pub extern "C" fn codira_dbt_rows_free(rows: i64) -> i32 {
    guarded(|| match ROW_SETS.lock().remove(rows) {
        Some(_) => 0,
        None => refuse(DB_ERR_BAD_HANDLE),
    })
}

/// The definitions of every function in this module, for the runtime's
/// dispatch table.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_dbt_row_new as extern "C" fn(i64) -> i64,
            "codira_dbt_row_new",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_free as extern "C" fn(i64) -> i32,
            "codira_dbt_row_free",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_set_i64 as extern "C" fn(i64, i64, i64) -> i32,
            "codira_dbt_row_set_i64",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_set_f64 as extern "C" fn(i64, i64, f64) -> i32,
            "codira_dbt_row_set_f64",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_set_bool as extern "C" fn(i64, i64, i32) -> i32,
            "codira_dbt_row_set_bool",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_set_text as extern "C" fn(i64, i64) -> i32,
            "codira_dbt_row_set_text",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_text_push as extern "C" fn(i64, i64, i32) -> i32,
            "codira_dbt_row_text_push",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_set_null as extern "C" fn(i64, i64) -> i32,
            "codira_dbt_row_set_null",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_is_null as extern "C" fn(i64, i64) -> i32,
            "codira_dbt_row_is_null",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_prefix as extern "C" fn(i64, usize, usize, i64, i32, i64) -> i64,
            "codira_dbt_prefix",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_i64 as extern "C" fn(i64, i64) -> i64,
            "codira_dbt_row_i64",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_f64 as extern "C" fn(i64, i64) -> f64,
            "codira_dbt_row_f64",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_bool as extern "C" fn(i64, i64) -> i32,
            "codira_dbt_row_bool",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_text_len as extern "C" fn(i64, i64) -> i64,
            "codira_dbt_row_text_len",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_row_text_byte as extern "C" fn(i64, i64, i64) -> i32,
            "codira_dbt_row_text_byte",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_ensure as extern "C" fn(i64, usize, usize) -> i32,
            "codira_dbt_ensure",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_aggregate
                as extern "C" fn(i64, usize, usize, usize, usize, i64, i64, i32, i64) -> i64,
            "codira_dbt_aggregate",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_aggregate_prefix as extern "C" fn(i64, usize, usize, i64, i32, i64) -> i64,
            "codira_dbt_aggregate_prefix",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_version as extern "C" fn(i64, usize, usize) -> i64,
            "codira_dbt_version",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_migrate_plan as extern "C" fn(i64, usize, usize, usize, usize) -> i64,
            "codira_dbt_migrate_plan",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_migrate_rows as extern "C" fn(i64) -> i64,
            "codira_dbt_migrate_rows",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_migrate_active as extern "C" fn(i64, i64) -> i32,
            "codira_dbt_migrate_active",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_migrate_old_cell as extern "C" fn(i64, i64, i64) -> i64,
            "codira_dbt_migrate_old_cell",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_migrate_set_cell as extern "C" fn(i64, i64, i64, i64) -> i32,
            "codira_dbt_migrate_set_cell",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_migrate_commit as extern "C" fn(i64, i64) -> i32,
            "codira_dbt_migrate_commit",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_insert as extern "C" fn(i64, usize, usize, i64) -> i32,
            "codira_dbt_insert",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_upsert as extern "C" fn(i64, usize, usize, i64) -> i32,
            "codira_dbt_upsert",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_get as extern "C" fn(i64, usize, usize, i64) -> i64,
            "codira_dbt_get",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_delete as extern "C" fn(i64, usize, usize, i64) -> i32,
            "codira_dbt_delete",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_query
                as extern "C" fn(i64, usize, usize, usize, usize, i64, i64, i32, i64) -> i64,
            "codira_dbt_query",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_rows_len as extern "C" fn(i64) -> i64,
            "codira_dbt_rows_len",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_rows_row as extern "C" fn(i64, i64) -> i64,
            "codira_dbt_rows_row",
        ),
        IntoFunctionDefinition::into(
            codira_dbt_rows_free as extern "C" fn(i64) -> i32,
            "codira_dbt_rows_free",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_db::{
        codira_db_abort, codira_db_begin, codira_db_close, codira_db_commit, codira_db_open,
        DB_ERR_BAD_HANDLE, DB_ERR_CONFLICT,
    };

    const SCHEMA: &str = "People;id:i,name:t,score:f,ok:b;id;by_name:name,by_score:score";

    fn text(s: &str) -> (usize, usize) {
        (s.as_ptr() as usize, s.len())
    }

    fn open(dir: &std::path::Path) -> i64 {
        let path = dir.to_str().unwrap();
        let (addr, len) = text(path);
        codira_db_open(addr, len, 2, 0)
    }

    /// A row of `People`.
    fn person(id: i64, name: &str, score: f64, ok: bool) -> i64 {
        let row = codira_dbt_row_new(4);
        assert!(row > 0);
        assert_eq!(codira_dbt_row_set_i64(row, 0, id), 0);
        assert_eq!(codira_dbt_row_set_text(row, 1), 0);
        for byte in name.bytes() {
            assert_eq!(codira_dbt_row_text_push(row, 1, i32::from(byte)), 0);
        }
        assert_eq!(codira_dbt_row_set_f64(row, 2, score), 0);
        assert_eq!(codira_dbt_row_set_bool(row, 3, i32::from(ok)), 0);
        row
    }

    fn key(id: i64) -> i64 {
        let row = codira_dbt_row_new(1);
        assert_eq!(codira_dbt_row_set_i64(row, 0, id), 0);
        row
    }

    fn name_key(name: &str) -> i64 {
        let row = codira_dbt_row_new(1);
        codira_dbt_row_set_text(row, 0);
        for byte in name.bytes() {
            codira_dbt_row_text_push(row, 0, i32::from(byte));
        }
        row
    }

    fn insert(txn: i64, row: i64) -> i32 {
        let (addr, len) = text(SCHEMA);
        let code = codira_dbt_insert(txn, addr, len, row);
        codira_dbt_row_free(row);
        code
    }

    /// The ids of the rows of a query, in order.
    fn ids(txn: i64, index: &str, lo: Option<i64>, hi: Option<i64>, flags: i32) -> Vec<i64> {
        ids_limited(txn, index, lo, hi, flags, -1)
    }

    fn ids_limited(
        txn: i64,
        index: &str,
        lo: Option<i64>,
        hi: Option<i64>,
        flags: i32,
        limit: i64,
    ) -> Vec<i64> {
        let (schema_addr, schema_len) = text(SCHEMA);
        let (index_addr, index_len) = text(index);
        let rows = codira_dbt_query(
            txn,
            schema_addr,
            schema_len,
            index_addr,
            index_len,
            lo.unwrap_or(0),
            hi.unwrap_or(0),
            flags,
            limit,
        );
        assert!(rows > 0, "query: {rows}");
        let ids = (0..codira_dbt_rows_len(rows))
            .map(|i| {
                let row = codira_dbt_rows_row(rows, i);
                let id = codira_dbt_row_i64(row, 0);
                codira_dbt_row_free(row);
                id
            })
            .collect();
        assert_eq!(codira_dbt_rows_free(rows), 0);
        ids
    }

    #[test]
    fn queries_can_be_descending_and_limited() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let txn = codira_db_begin(db);
        let (schema, schema_len) = text(SCHEMA);
        assert_eq!(codira_dbt_ensure(txn, schema, schema_len), 0);
        for (id, name) in [(1, "c"), (2, "a"), (3, "b"), (4, "a")] {
            assert_eq!(insert(txn, person(id, name, 0.0, true)), 0);
        }
        // The primary key and an index, ascending and descending.
        assert_eq!(ids_limited(txn, "", None, None, 0, -1), vec![1, 2, 3, 4]);
        assert_eq!(
            ids_limited(txn, "", None, None, DBT_DESC, -1),
            vec![4, 3, 2, 1]
        );
        assert_eq!(ids_limited(txn, "", None, None, DBT_DESC, 2), vec![4, 3]);
        assert_eq!(ids_limited(txn, "by_name", None, None, 0, 3), vec![2, 4, 3]);
        assert_eq!(
            ids_limited(txn, "by_name", None, None, DBT_DESC, 3),
            vec![1, 3, 4]
        );
        // Zero takes none; a negative limit is no limit.
        assert_eq!(
            ids_limited(txn, "by_name", None, None, 0, 0),
            Vec::<i64>::new()
        );
        assert_eq!(ids_limited(txn, "by_name", None, None, 0, -5).len(), 4);
        // A composite-key prefix scan takes the same flags.
        let (addr, len) = text(SCHEMA);
        let rows = codira_dbt_prefix(txn, addr, len, 0, DBT_DESC, 1);
        assert!(rows > 0);
        assert_eq!(codira_dbt_rows_len(rows), 1);
        assert_eq!(codira_dbt_rows_free(rows), 0);
        assert_eq!(codira_db_abort(txn), 0);
        assert_eq!(codira_db_close(db), 0);
    }

    #[test]
    fn aggregates_count_sum_min_and_max_without_building_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let txn = codira_db_begin(db);
        let (schema, schema_len) = text(SCHEMA);
        assert_eq!(codira_dbt_ensure(txn, schema, schema_len), 0);
        for (id, name, score) in [(1, "a", 1.5), (2, "b", -2.0), (3, "a", 4.0), (4, "c", 0.5)] {
            assert_eq!(insert(txn, person(id, name, score, true)), 0);
        }
        let (index_addr, index_len) = text("by_name");
        let (key_addr, key_len) = text("");
        let value = |rows: i64, column: i64| -> (i64, Value) {
            assert!(rows > 0, "aggregate: {rows}");
            let count = codira_dbt_row_i64(rows, 0);
            let value = if codira_dbt_row_is_null(rows, 1) == 1 {
                Value::Null
            } else if column == 2 {
                Value::F64(codira_dbt_row_f64(rows, 1))
            } else {
                Value::I64(codira_dbt_row_i64(rows, 1))
            };
            codira_dbt_row_free(rows);
            (count, value)
        };
        let all = |kind: i32, column: i64| {
            value(
                codira_dbt_aggregate(
                    txn,
                    schema,
                    schema_len,
                    key_addr,
                    key_len,
                    0,
                    0,
                    kind << 8,
                    column,
                ),
                column,
            )
        };
        assert_eq!(all(DBT_COUNT, 0), (4, Value::I64(4)));
        assert_eq!(all(DBT_SUM, 2), (4, Value::F64(4.0)));
        assert_eq!(all(DBT_MIN, 2), (4, Value::F64(-2.0)));
        assert_eq!(all(DBT_MAX, 0), (4, Value::I64(4)));
        // An index range: the rows named `a` (one bound row, both ends).
        let a = {
            let row = codira_dbt_row_new(1);
            codira_dbt_row_set_text(row, 0);
            codira_dbt_row_text_push(row, 0, i32::from(b'a'));
            row
        };
        let flags = DBT_HAS_LO | DBT_HAS_HI | (DBT_SUM << 8);
        let sum = codira_dbt_aggregate(
            txn, schema, schema_len, index_addr, index_len, a, a, flags, 2,
        );
        assert_eq!(value(sum, 2), (2, Value::F64(5.5)));
        let flags = DBT_HAS_LO | DBT_HAS_HI | (DBT_COUNT << 8);
        let count = codira_dbt_aggregate(
            txn, schema, schema_len, index_addr, index_len, a, a, flags, 0,
        );
        assert_eq!(value(count, 0), (2, Value::I64(2)));
        codira_dbt_row_free(a);
        // The key prefix form (here the whole key).
        let rows = codira_dbt_aggregate_prefix(txn, schema, schema_len, 0, DBT_MAX, 2);
        assert_eq!(value(rows, 2), (4, Value::F64(4.0)));
        // Misuse: an unknown kind, a text column, a bad column, a bad handle.
        let bad_kind =
            codira_dbt_aggregate(txn, schema, schema_len, key_addr, key_len, 0, 0, 9 << 8, 0);
        assert_eq!(bad_kind, i64::from(DB_ERR_INVALID_ARGUMENT));
        let text_sum = codira_dbt_aggregate(
            txn,
            schema,
            schema_len,
            key_addr,
            key_len,
            0,
            0,
            DBT_SUM << 8,
            1,
        );
        assert_eq!(text_sum, i64::from(DB_ERR_SCHEMA));
        let bad_column = codira_dbt_aggregate(
            txn,
            schema,
            schema_len,
            key_addr,
            key_len,
            0,
            0,
            DBT_SUM << 8,
            -1,
        );
        assert_eq!(bad_column, i64::from(DB_ERR_INVALID_ARGUMENT));
        let bad_txn = codira_dbt_aggregate(0, schema, schema_len, key_addr, key_len, 0, 0, 0, 0);
        assert!(bad_txn < 0);
        codira_db_abort(txn);
        codira_db_close(db);
    }

    #[test]
    fn a_migration_is_planned_converted_cell_by_cell_and_committed() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let txn = codira_db_begin(db);
        let (schema, schema_len) = text(SCHEMA);
        assert_eq!(codira_dbt_ensure(txn, schema, schema_len), 0);
        assert_eq!(insert(txn, person(1, "ann", 1.5, true)), 0);
        assert_eq!(insert(txn, person(2, "bob", 2.5, false)), 0);
        // `score` renamed `points` and retyped to text; `ok` dropped.
        let next = "People;id:i,name:t,points:t;id;by_name:name";
        let steps = "rename:score>points;retype:points;drop:ok";
        let (addr, len) = text(next);
        let (steps_addr, steps_len) = text(steps);
        let plan = codira_dbt_migrate_plan(txn, addr, len, steps_addr, steps_len);
        assert!(plan > 0, "{plan}");
        assert_eq!(codira_dbt_migrate_rows(plan), 2);
        assert_eq!(codira_dbt_migrate_active(plan, 0), 1);
        assert_eq!(codira_dbt_migrate_active(plan, 1), 0);
        for row in 0..2 {
            let old = codira_dbt_migrate_old_cell(plan, row, 0);
            assert!(old > 0);
            let score = codira_dbt_row_f64(old, 0);
            codira_dbt_row_free(old);
            let new = codira_dbt_row_new(1);
            assert_eq!(codira_dbt_row_set_text(new, 0), 0);
            for byte in format!("p{score}").bytes() {
                assert_eq!(codira_dbt_row_text_push(new, 0, i32::from(byte)), 0);
            }
            assert_eq!(codira_dbt_migrate_set_cell(plan, row, 0, new), 0);
            // A value of the wrong type is refused.
            let wrong = key(7);
            assert_eq!(
                codira_dbt_migrate_set_cell(plan, row, 0, wrong),
                DB_ERR_SCHEMA
            );
            codira_dbt_row_free(new);
            codira_dbt_row_free(wrong);
        }
        assert_eq!(
            codira_dbt_migrate_old_cell(plan, 9, 0),
            i64::from(DB_ERR_INVALID_ARGUMENT)
        );
        assert_eq!(codira_dbt_migrate_commit(txn, plan), 0);
        // The plan is gone; the table is the migrated one at version 2.
        assert_eq!(codira_dbt_migrate_rows(plan), i64::from(DB_ERR_BAD_HANDLE));
        assert_eq!(codira_dbt_version(txn, addr, len), 2);
        let k = key(2);
        let row = codira_dbt_get(txn, addr, len, k);
        codira_dbt_row_free(k);
        assert!(row > 0);
        assert_eq!(codira_dbt_row_text_len(row, 2), 4);
        assert_eq!(codira_dbt_row_text_byte(row, 2, 1), i32::from(b'2'));
        codira_dbt_row_free(row);
        // Again: nothing to rewrite, the version stays.
        assert_eq!(
            codira_dbt_migrate_plan(txn, addr, len, steps_addr, steps_len),
            0
        );
        assert_eq!(codira_dbt_ensure(txn, addr, len), 0);
        assert_eq!(codira_dbt_version(txn, addr, len), 2);
        // A refusal says what to write.
        let other = "People;id:i,name:i,points:t;id;by_name:name";
        let (other_addr, other_len) = text(other);
        assert_eq!(
            codira_dbt_migrate_plan(txn, other_addr, other_len, steps_addr, steps_len),
            i64::from(DB_ERR_SCHEMA)
        );
        let last = with_last_schema_error(|last| last.borrow().clone());
        assert!(last.contains("migrate { retype name: String via"), "{last}");
        // Malformed steps.
        for bad in ["rename:a", "frob:a", "rename"] {
            let (bad_addr, bad_len) = text(bad);
            assert_eq!(
                codira_dbt_migrate_plan(txn, addr, len, bad_addr, bad_len),
                i64::from(DB_ERR_SCHEMA),
                "{bad}"
            );
        }
        codira_db_abort(txn);
        codira_db_close(db);
    }

    #[test]
    fn composite_index_descriptors_are_parsed_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let txn = codira_db_begin(db);
        let ensure = |schema: &str| {
            let (addr, len) = text(schema);
            codira_dbt_ensure(txn, addr, len)
        };
        let composite = "People;id:i,name:t,score:f,ok:b;id;by_ns:name+score";
        assert_eq!(ensure(composite), 0);
        assert_eq!(ensure(composite), 0);
        // The same columns in another order, or a different set, redefine the
        // index: its entries are rebuilt (here there are no rows).
        assert_eq!(
            ensure("People;id:i,name:t,score:f,ok:b;id;by_ns:score+name"),
            0
        );
        assert_eq!(ensure("People;id:i,name:t,score:f,ok:b;id;by_ns:name"), 0);
        // Unknown, repeated, key and empty column lists are refused.
        for bad in ["name+nope", "name+name", "name+id", "name+", "+name"] {
            let schema = format!("Other;id:i,name:t,score:f,ok:b;id;by_x:{bad}");
            assert_ne!(ensure(&schema), 0, "{bad}");
        }
        assert!(codira_db_commit(txn) > 0);
        assert_eq!(codira_db_close(db), 0);
    }

    #[test]
    fn rows_round_trip_through_every_operation() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let txn = codira_db_begin(db);
        let (schema, schema_len) = text(SCHEMA);
        assert_eq!(codira_dbt_ensure(txn, schema, schema_len), 0);
        assert_eq!(codira_dbt_ensure(txn, schema, schema_len), 0);
        assert_eq!(insert(txn, person(2, "bob", -2.0, false)), 0);
        assert_eq!(insert(txn, person(1, "ann", 1.5, true)), 0);
        assert_eq!(insert(txn, person(3, "ann", 0.5, true)), 0);
        assert_eq!(
            insert(txn, person(2, "dup", 0.0, true)),
            DB_ERR_DUPLICATE_KEY
        );

        let k = key(1);
        let found = codira_dbt_get(txn, schema, schema_len, k);
        assert!(found > 0);
        assert_eq!(codira_dbt_row_i64(found, 0), 1);
        assert_eq!(codira_dbt_row_text_len(found, 1), 3);
        let name: Vec<u8> = (0..3)
            .map(|i| codira_dbt_row_text_byte(found, 1, i) as u8)
            .collect();
        assert_eq!(name, b"ann");
        assert_eq!(codira_dbt_row_f64(found, 2), 1.5);
        assert_eq!(codira_dbt_row_bool(found, 3), 1);
        codira_dbt_row_free(found);
        codira_dbt_row_free(k);
        let missing = key(9);
        assert_eq!(
            codira_dbt_get(txn, schema, schema_len, missing),
            i64::from(DB_ERR_NOT_FOUND)
        );
        codira_dbt_row_free(missing);

        // Whole table, a key range, an index lookup and an index range.
        assert_eq!(ids(txn, "", None, None, 0), vec![1, 2, 3]);
        assert_eq!(
            ids(txn, "", Some(key(2)), Some(key(3)), DBT_HAS_LO | DBT_HAS_HI),
            vec![2, 3]
        );
        assert_eq!(
            ids(txn, "", Some(key(2)), None, DBT_HAS_LO | DBT_LO_EXCLUSIVE),
            vec![3]
        );
        let ann = name_key("ann");
        assert_eq!(
            ids(
                txn,
                "by_name",
                Some(ann),
                Some(ann),
                DBT_HAS_LO | DBT_HAS_HI
            ),
            vec![1, 3]
        );
        let lo = {
            let row = codira_dbt_row_new(1);
            codira_dbt_row_set_f64(row, 0, -2.0);
            row
        };
        let hi = {
            let row = codira_dbt_row_new(1);
            codira_dbt_row_set_f64(row, 0, 1.0);
            row
        };
        assert_eq!(
            ids(txn, "by_score", Some(lo), Some(hi), DBT_HAS_LO | DBT_HAS_HI),
            vec![2, 3]
        );

        let k = key(3);
        assert_eq!(codira_dbt_delete(txn, schema, schema_len, k), 1);
        assert_eq!(codira_dbt_delete(txn, schema, schema_len, k), 0);
        codira_dbt_row_free(k);
        assert_eq!(codira_db_commit(txn), 1);
        assert_eq!(codira_db_close(db), 0);
    }

    #[test]
    fn a_stored_table_that_differs_is_a_schema_error_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let txn = codira_db_begin(db);
        let (schema, schema_len) = text(SCHEMA);
        assert_eq!(codira_dbt_ensure(txn, schema, schema_len), 0);
        for other in [
            "People;id:i,name:t,score:i,ok:b;id;by_name:name,by_score:score",
            "People;id:i,name:t,score:f;id;by_name:name,by_score:score",
            "People;id:i,name:t,score:f,ok:b;name;by_score:score",
        ] {
            let (addr, len) = text(other);
            assert_eq!(codira_dbt_ensure(txn, addr, len), DB_ERR_SCHEMA, "{other}");
            let row = person(1, "x", 0.0, true);
            assert_eq!(
                codira_dbt_insert(txn, addr, len, row),
                DB_ERR_SCHEMA,
                "{other}"
            );
            codira_dbt_row_free(row);
        }
        assert_eq!(ids(txn, "", None, None, 0), Vec::<i64>::new());
        codira_db_abort(txn);
        codira_db_close(db);
    }

    #[test]
    fn a_stored_table_is_evolved_to_the_declaration_when_that_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let txn = codira_db_begin(db);
        let (schema, schema_len) = text(SCHEMA);
        assert_eq!(codira_dbt_ensure(txn, schema, schema_len), 0);
        assert_eq!(insert(txn, person(1, "ann", 1.5, true)), 0);
        assert_eq!(insert(txn, person(2, "bob", 0.5, false)), 0);
        // A new column with a default, a new composite index and a dropped
        // one; the text default is "hi" in hex.
        let next = "People;id:i,name:t,score:f,ok:b,rank:i=7,note:t=6869,tag:T;id;\
                    by_name:name,by_ok_name:ok+name";
        let (addr, len) = text(next);
        assert_eq!(codira_dbt_ensure(txn, addr, len), 0);
        // Again: nothing to do.
        assert_eq!(codira_dbt_ensure(txn, addr, len), 0);
        // The old declaration is now the one that differs.
        assert_eq!(codira_dbt_ensure(txn, schema, schema_len), DB_ERR_SCHEMA);
        let last = with_last_schema_error(|last| last.borrow().clone());
        assert!(
            last.contains("column `rank` is in the database but not in the declaration"),
            "{last}"
        );
        // Old rows read the defaults.
        let key = key(1);
        let row = codira_dbt_get(txn, addr, len, key);
        codira_dbt_row_free(key);
        assert!(row > 0, "{row}");
        assert_eq!(codira_dbt_row_i64(row, 4), 7);
        assert_eq!(codira_dbt_row_text_len(row, 5), 2);
        assert_eq!(codira_dbt_row_text_byte(row, 5, 0), i32::from(b'h'));
        assert_eq!(codira_dbt_row_is_null(row, 6), 1);
        codira_dbt_row_free(row);
        // The index built from the old rows.
        let rows = {
            let (index_addr, index_len) = text("by_ok_name");
            codira_dbt_query(txn, addr, len, index_addr, index_len, 0, 0, 0, -1)
        };
        assert_eq!(codira_dbt_rows_len(rows), 2);
        codira_dbt_rows_free(rows);
        // Refusals say which column.
        for (bad, needle) in [
            (
                "People;id:i,name:i,score:f,ok:b,rank:i=7,note:t=6869,tag:T;id;",
                "column `name`",
            ),
            (
                "People;id:i,name:t,score:f,ok:b,rank:i=7,note:t=6869;id;",
                "column `tag`",
            ),
            (
                "People;id:i,name:t,score:f,ok:b,rank:i=7,note:t=6869,tag:T,more:i;id;",
                "new column `more` has no default",
            ),
        ] {
            let (addr, len) = text(bad);
            assert_eq!(codira_dbt_ensure(txn, addr, len), DB_ERR_SCHEMA, "{bad}");
            let last = with_last_schema_error(|last| last.borrow().clone());
            assert!(last.contains(needle), "{bad}: {last}");
        }
        codira_db_abort(txn);
        codira_db_close(db);
    }

    #[test]
    fn malformed_descriptors_arguments_and_handles_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let txn = codira_db_begin(db);
        for bad in [
            "",
            "People",
            "People;id:i",
            "People;id:x;id;",
            "People;id:i;nope;",
            "People;id:i,name:t;id;by_name",
            "People;id:i,name:t;id;by_id:id",
            "People;id:i,name:t;id;a:name,a:name",
            "People;id:i;id;;extra",
            "People;id:i,n:i=x;id;",
            "People;id:i,n:t=6;id;",
            "People;id:i,n:b=2;id;",
            "People;score:f;score;",
        ] {
            let (addr, len) = text(bad);
            assert_eq!(codira_dbt_ensure(txn, addr, len), DB_ERR_SCHEMA, "{bad:?}");
        }
        let (schema, schema_len) = text(SCHEMA);
        assert_eq!(codira_dbt_ensure(txn, schema, schema_len), 0);

        // A column the row never set, text that is not UTF-8, a value of the
        // wrong column type.
        let row = codira_dbt_row_new(4);
        assert_eq!(
            codira_dbt_insert(txn, schema, schema_len, row),
            DB_ERR_INVALID_ARGUMENT
        );
        let row = person(1, "x", 0.0, true);
        assert_eq!(codira_dbt_row_set_text(row, 1), 0);
        assert_eq!(codira_dbt_row_text_push(row, 1, 0xFF), 0);
        assert_eq!(
            codira_dbt_insert(txn, schema, schema_len, row),
            DB_ERR_INVALID_ARGUMENT
        );
        assert_eq!(codira_dbt_row_set_i64(row, 1, 5), 0);
        assert_eq!(
            codira_dbt_insert(txn, schema, schema_len, row),
            DB_ERR_SCHEMA
        );
        // Out-of-range columns and bytes, and the wrong accessor.
        assert_eq!(codira_dbt_row_set_i64(row, 4, 1), DB_ERR_INVALID_ARGUMENT);
        assert_eq!(codira_dbt_row_set_i64(row, -1, 1), DB_ERR_INVALID_ARGUMENT);
        assert_eq!(codira_dbt_row_text_push(row, 0, 1), DB_ERR_INVALID_ARGUMENT);
        assert_eq!(codira_dbt_row_new(0), i64::from(DB_ERR_INVALID_ARGUMENT));
        assert_eq!(codira_dbt_row_i64(row, 2), 0);

        // Freed, forged and wrong-kind handles.
        assert_eq!(codira_dbt_row_free(row), 0);
        assert_eq!(codira_dbt_row_free(row), DB_ERR_BAD_HANDLE);
        assert_eq!(codira_dbt_row_set_i64(row, 0, 1), DB_ERR_BAD_HANDLE);
        assert_eq!(
            codira_dbt_insert(txn, schema, schema_len, row),
            DB_ERR_BAD_HANDLE
        );
        assert_eq!(codira_dbt_rows_len(row), i64::from(DB_ERR_BAD_HANDLE));
        assert_eq!(codira_dbt_rows_free(txn), DB_ERR_BAD_HANDLE);
        let one = key(1);
        assert_eq!(
            codira_dbt_get(db, schema, schema_len, one),
            i64::from(DB_ERR_BAD_HANDLE)
        );
        assert_eq!(
            codira_dbt_get(txn, schema, schema_len, txn),
            i64::from(DB_ERR_BAD_HANDLE)
        );
        // An unknown index.
        let (index, index_len) = text("by_nothing");
        assert_eq!(
            codira_dbt_query(txn, schema, schema_len, index, index_len, 0, 0, 0, -1),
            i64::from(DB_ERR_SCHEMA)
        );
        // After the transaction ends its handle is refused.
        codira_dbt_row_free(one);
        assert_eq!(codira_db_commit(txn), 1);
        assert_eq!(
            codira_dbt_ensure(txn, schema, schema_len),
            DB_ERR_BAD_HANDLE
        );
        codira_db_close(db);
    }

    #[test]
    fn two_transactions_see_snapshots_and_the_later_writer_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let (schema, schema_len) = text(SCHEMA);
        let setup = codira_db_begin(db);
        assert_eq!(codira_dbt_ensure(setup, schema, schema_len), 0);
        assert_eq!(insert(setup, person(1, "ann", 1.0, true)), 0);
        assert_eq!(codira_db_commit(setup), 1);

        let first = codira_db_begin(db);
        let second = codira_db_begin(db);
        assert_eq!(insert(first, person(2, "bob", 2.0, true)), 0);
        assert_eq!(codira_db_commit(first), 2);
        assert_eq!(ids(second, "", None, None, 0), vec![1]);
        assert_eq!(insert(second, person(2, "bob", 3.0, true)), 0);
        assert_eq!(codira_db_commit(second), i64::from(DB_ERR_CONFLICT));
        let third = codira_db_begin(db);
        assert_eq!(ids(third, "", None, None, 0), vec![1, 2]);
        codira_db_abort(third);
        codira_db_close(db);
    }

    #[test]
    fn composite_keys_and_nulls_cross_the_boundary() {
        const EVENTS: &str = "Events;day:i,who:t,note:T;day,who;by_note:note";
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let txn = codira_db_begin(db);
        let (schema, schema_len) = text(EVENTS);
        assert_eq!(codira_dbt_ensure(txn, schema, schema_len), 0);
        let event = |day: i64, who: &str, note: Option<&str>| {
            let row = codira_dbt_row_new(3);
            codira_dbt_row_set_i64(row, 0, day);
            codira_dbt_row_set_text(row, 1);
            for b in who.bytes() {
                codira_dbt_row_text_push(row, 1, i32::from(b));
            }
            match note {
                Some(n) => {
                    codira_dbt_row_set_text(row, 2);
                    for b in n.bytes() {
                        codira_dbt_row_text_push(row, 2, i32::from(b));
                    }
                }
                None => {
                    assert_eq!(codira_dbt_row_set_null(row, 2), 0);
                }
            }
            row
        };
        let put = |row: i64| {
            let code = codira_dbt_insert(txn, schema, schema_len, row);
            codira_dbt_row_free(row);
            code
        };
        assert_eq!(put(event(2, "b", Some("x"))), 0);
        assert_eq!(put(event(1, "z", None)), 0);
        assert_eq!(put(event(1, "a", None)), 0);
        assert_eq!(put(event(1, "a", Some("q"))), DB_ERR_DUPLICATE_KEY);
        // Every row, in key order.
        let rows = codira_dbt_prefix(txn, schema, schema_len, 0, 0, -1);
        assert!(rows > 0);
        assert_eq!(codira_dbt_rows_len(rows), 3);
        let first = codira_dbt_rows_row(rows, 0);
        assert_eq!(codira_dbt_row_i64(first, 0), 1);
        assert_eq!(codira_dbt_row_is_null(first, 2), 1);
        assert_eq!(codira_dbt_row_is_null(first, 0), 0);
        codira_dbt_row_free(first);
        codira_dbt_rows_free(rows);
        // A one-column prefix, and a whole key.
        let day = codira_dbt_row_new(1);
        codira_dbt_row_set_i64(day, 0, 1);
        let rows = codira_dbt_prefix(txn, schema, schema_len, day, 0, -1);
        assert_eq!(codira_dbt_rows_len(rows), 2);
        codira_dbt_rows_free(rows);
        codira_dbt_row_free(day);
        let key = codira_dbt_row_new(2);
        codira_dbt_row_set_i64(key, 0, 2);
        codira_dbt_row_set_text(key, 1);
        codira_dbt_row_text_push(key, 1, i32::from(b'b'));
        let found = codira_dbt_get(txn, schema, schema_len, key);
        assert!(found > 0);
        assert_eq!(codira_dbt_row_is_null(found, 2), 0);
        codira_dbt_row_free(found);
        // A key of the wrong length is a schema error, not a guess.
        let short = codira_dbt_row_new(1);
        codira_dbt_row_set_i64(short, 0, 2);
        assert_eq!(
            codira_dbt_get(txn, schema, schema_len, short),
            i64::from(DB_ERR_SCHEMA)
        );
        assert_eq!(codira_dbt_delete(txn, schema, schema_len, key), 1);
        // A descriptor with a nullable key column is malformed.
        let (bad, bad_len) = text("E;a:I,b:t;a;");
        assert_eq!(codira_dbt_ensure(txn, bad, bad_len), DB_ERR_SCHEMA);
        codira_db_abort(txn);
        codira_db_close(db);
    }
}

//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: November 4, 2026
//!
//! Functionality:
//! - Typed tables over the key-value engine: a [`Schema`] (name, columns of
//!   scalar types, a single-column primary key, a version number) stored in a
//!   catalog key, and rows encoded into keys ordered by primary key.
//! - An explicit migration hook, [`Table::open_migrated`], that upgrades a
//!   stored schema version by version. The only migration step is
//!   [`Migration::AddColumn`] with a default.
//!
//! Key layout (keys starting with byte `0xFF` are reserved for this layer):
//! - catalog: `0xFF "codira_db/catalog/" name` -> `version u32 | schema`
//! - rows: `0xFF "codira_db/rows/" len(name) u16 BE | name | pk` -> `row
//!   version u32 | column count u16 | values`
//!
//! - secondary index entries: `0xFF "codira_db/idx/" len(table) u16 | table |
//!   len(index) u16 | index | value | row key` -> the row's key. `value` is the
//!   indexed column's value in an order-preserving, self-delimiting encoding,
//!   so a scan of the entries of one value, or of a range of values, is a scan
//!   of consecutive keys.
//!
//! The primary key is encoded so that byte order equals value order:
//! `I64` as big-endian with the sign bit flipped, `Bool` as one byte,
//! `Text` and `Bytes` as their raw bytes (the key ends there, so no
//! terminator is needed). `F64` cannot be a primary key.
//!
//! Migrations are lazy: adding a column rewrites only the catalog. Each row
//! records the schema version it was written with; reading a row written
//! before a column existed yields that column's default. This is also what
//! keeps a concurrent writer that still uses the old schema correct: its
//! rows carry the old version and are upgraded on read.

use std::ops::Bound;

use crate::{
    codec::{Reader, Writer},
    db::prefix_end,
    Error, Result, Txn,
};

/// A range of encoded keys: its start and end bounds.
type KeyBounds = (Bound<Vec<u8>>, Bound<Vec<u8>>);

/// A column being converted by a `Step::Retype`: the stored column, the
/// declared column, and the converted value of every row once set.
type Retype = (usize, usize, Vec<Option<Value>>);

/// The scalar column types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnType {
    /// 64-bit signed integer.
    I64,
    /// 64-bit IEEE float (not allowed as a primary key).
    F64,
    /// Boolean.
    Bool,
    /// UTF-8 text.
    Text,
    /// Raw bytes.
    Bytes,
}

impl ColumnType {
    fn tag(self) -> u8 {
        match self {
            ColumnType::I64 => 1,
            ColumnType::F64 => 2,
            ColumnType::Bool => 3,
            ColumnType::Text => 4,
            ColumnType::Bytes => 5,
        }
    }
    fn from_tag(tag: u8) -> Option<ColumnType> {
        Some(match tag {
            1 => ColumnType::I64,
            2 => ColumnType::F64,
            3 => ColumnType::Bool,
            4 => ColumnType::Text,
            5 => ColumnType::Bytes,
            _ => return None,
        })
    }
}

/// A column value. `Null` is a value only in a nullable column
/// ([`Column::nullable`]); every other column of every row has a value of its
/// type.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// No value, in a nullable column.
    Null,
    /// An `I64` value.
    I64(i64),
    /// An `F64` value.
    F64(f64),
    /// A `Bool` value.
    Bool(bool),
    /// A `Text` value.
    Text(String),
    /// A `Bytes` value.
    Bytes(Vec<u8>),
}

impl Value {
    /// The type of this value, or `None` for `Null`.
    pub fn ty(&self) -> Option<ColumnType> {
        Some(match self {
            Value::Null => return None,
            Value::I64(_) => ColumnType::I64,
            Value::F64(_) => ColumnType::F64,
            Value::Bool(_) => ColumnType::Bool,
            Value::Text(_) => ColumnType::Text,
            Value::Bytes(_) => ColumnType::Bytes,
        })
    }

    /// Whether this is `Null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// A short name of the value's type, for messages.
    fn describe(&self) -> String {
        self.ty()
            .map_or_else(|| "NULL".to_string(), |t| format!("{t:?}"))
    }

    fn encode(&self, w: &mut Writer) {
        w.u8(self.ty().map_or(0, ColumnType::tag));
        match self {
            Value::Null => {}
            Value::I64(v) => w.u64(*v as u64),
            Value::F64(v) => w.u64(v.to_bits()),
            Value::Bool(v) => w.u8(u8::from(*v)),
            Value::Text(v) => w.bytes(v.as_bytes()),
            Value::Bytes(v) => w.bytes(v),
        }
    }

    fn decode(r: &mut Reader<'_>) -> Option<Value> {
        let tag = r.u8()?;
        if tag == 0 {
            return Some(Value::Null);
        }
        Some(match ColumnType::from_tag(tag)? {
            ColumnType::I64 => Value::I64(r.u64()? as i64),
            ColumnType::F64 => Value::F64(f64::from_bits(r.u64()?)),
            ColumnType::Bool => match r.u8()? {
                0 => Value::Bool(false),
                1 => Value::Bool(true),
                _ => return None,
            },
            ColumnType::Text => Value::Text(String::from_utf8(r.bytes()?.to_vec()).ok()?),
            ColumnType::Bytes => Value::Bytes(r.bytes()?.to_vec()),
        })
    }

    /// The encoding of an indexed value: byte order equals value order, and
    /// the encoding ends where the value does (a `Text` or `Bytes` value
    /// escapes `0x00` as `0x00 0xFF` and ends with `0x00 0x00`), so the row
    /// key can follow it. A float is ordered as `f64::total_cmp` orders it.
    fn index_bytes(&self) -> Vec<u8> {
        match self {
            // Only a nullable column holds one, and its entries carry a
            // presence byte first (see `Table::indexed`).
            Value::Null => Vec::new(),
            Value::I64(v) => ((*v as u64) ^ (1 << 63)).to_be_bytes().to_vec(),
            Value::F64(v) => {
                let bits = v.to_bits();
                let ordered = if bits >> 63 == 1 {
                    !bits
                } else {
                    bits ^ (1 << 63)
                };
                ordered.to_be_bytes().to_vec()
            }
            Value::Bool(v) => vec![u8::from(*v)],
            Value::Text(v) => escape_terminated(v.as_bytes()),
            Value::Bytes(v) => escape_terminated(v),
        }
    }

    /// The order-preserving primary-key encoding.
    fn key_bytes(&self) -> Result<Vec<u8>> {
        Ok(match self {
            Value::I64(v) => ((*v as u64) ^ (1 << 63)).to_be_bytes().to_vec(),
            Value::Bool(v) => vec![u8::from(*v)],
            Value::Text(v) => v.as_bytes().to_vec(),
            Value::Bytes(v) => v.clone(),
            Value::F64(_) => return Err(Error::Schema("F64 cannot be a primary key".into())),
            Value::Null => return Err(Error::Schema("a primary key cannot be NULL".into())),
        })
    }
}

fn escape_terminated(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    for &b in bytes {
        out.push(b);
        if b == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// A column definition.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    /// The column name, unique within its table.
    pub name: String,
    /// The column type.
    pub ty: ColumnType,
    /// Whether the column may hold `Value::Null`. A primary-key column may
    /// not.
    pub nullable: bool,
    /// The value rows written before this column existed read as. Required
    /// for a column added by a migration.
    pub default: Option<Value>,
    added_in: u32,
}

impl Column {
    /// A column with no default.
    pub fn new(name: impl Into<String>, ty: ColumnType) -> Column {
        Column {
            name: name.into(),
            ty,
            nullable: false,
            default: None,
            added_in: 1,
        }
    }

    /// A column that may hold `Value::Null`.
    pub fn nullable(name: impl Into<String>, ty: ColumnType) -> Column {
        Column {
            nullable: true,
            ..Column::new(name, ty)
        }
    }

    /// The same column with the value rows written before it existed read
    /// as (`Value::Null` for a nullable column).
    pub fn defaulting_to(mut self, default: Value) -> Column {
        self.default = Some(default);
        self
    }

    /// Whether `v` may be stored in this column.
    pub fn fits(&self, v: &Value) -> bool {
        match v.ty() {
            None => self.nullable,
            Some(ty) => ty == self.ty,
        }
    }

    /// A column with a default, as a migration's added column needs.
    pub fn with_default(name: impl Into<String>, ty: ColumnType, default: Value) -> Column {
        Column {
            default: Some(default),
            ..Column::new(name, ty)
        }
    }

    /// The schema version that added this column (1 for original columns).
    pub fn added_in(&self) -> u32 {
        self.added_in
    }
}

/// A table schema.
#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    name: String,
    version: u32,
    columns: Vec<Column>,
    /// The key columns, in key order: one, or several for a composite key.
    primary_key: Vec<usize>,
    indexes: Vec<Index>,
}

/// A secondary index: a name and the columns it orders rows by: by the first,
/// then the second, and so on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    /// The index name, unique within its table.
    pub name: String,
    /// The indexes of the indexed columns, in index order (at least one).
    pub columns: Vec<usize>,
}

fn check_name(what: &str, name: &str) -> Result<()> {
    if name.is_empty() || name.len() > u16::MAX as usize {
        return Err(Error::Schema(format!(
            "{what} name must be 1 to 65535 bytes"
        )));
    }
    Ok(())
}

fn check_key_column(c: &Column) -> Result<()> {
    if c.ty == ColumnType::F64 {
        return Err(Error::Schema("F64 cannot be a primary key".into()));
    }
    if c.nullable {
        return Err(Error::Schema(format!(
            "key column `{}` cannot be nullable",
            c.name
        )));
    }
    Ok(())
}

fn check_default(c: &Column) -> Result<()> {
    if let Some(d) = &c.default {
        if !c.fits(d) {
            return Err(Error::Schema(format!(
                "default of column `{}` is {}, column is {:?}{}",
                c.name,
                d.describe(),
                c.ty,
                if c.nullable { " (nullable)" } else { "" }
            )));
        }
    }
    Ok(())
}

impl Schema {
    /// A version-1 schema. `primary_key` names one of the columns.
    pub fn new(name: impl Into<String>, columns: Vec<Column>, primary_key: &str) -> Result<Schema> {
        let name = name.into();
        check_name("table", &name)?;
        if columns.is_empty() || columns.len() > u16::MAX as usize {
            return Err(Error::Schema("a table needs 1 to 65535 columns".into()));
        }
        let mut columns = columns;
        for c in columns.iter_mut() {
            check_name("column", &c.name)?;
            check_default(c)?;
            c.added_in = 1;
        }
        for (i, c) in columns.iter().enumerate() {
            if columns[..i].iter().any(|o| o.name == c.name) {
                return Err(Error::Schema(format!("duplicate column `{}`", c.name)));
            }
        }
        let pk = columns
            .iter()
            .position(|c| c.name == primary_key)
            .ok_or_else(|| Error::Schema(format!("no primary-key column `{primary_key}`")))?;
        check_key_column(&columns[pk])?;
        Ok(Schema {
            name,
            version: 1,
            columns,
            primary_key: vec![pk],
            indexes: Vec::new(),
        })
    }

    /// The same schema with a composite primary key: these columns, in this
    /// order, replace the key `new` was given. Rows are ordered by the first
    /// column, then the second, and so on. A key column cannot be an `F64`
    /// or nullable, and a column appears once.
    pub fn with_key(mut self, key: &[&str]) -> Result<Schema> {
        if key.is_empty() || key.len() > 16 {
            return Err(Error::Schema("a key has 1 to 16 columns".into()));
        }
        let mut columns = Vec::new();
        for name in key {
            let column = self
                .column_index(name)
                .ok_or_else(|| Error::Schema(format!("no primary-key column `{name}`")))?;
            if columns.contains(&column) {
                return Err(Error::Schema(format!("key column `{name}` is given twice")));
            }
            check_key_column(&self.columns[column])?;
            columns.push(column);
        }
        if let Some(index) = self
            .indexes
            .iter()
            .find(|i| i.columns.iter().any(|c| columns.contains(c)))
        {
            return Err(Error::Schema(format!(
                "index `{}` is on a key column",
                index.name
            )));
        }
        self.primary_key = columns;
        Ok(self)
    }

    /// The same schema with secondary indexes: each `(index name, column
    /// name)` pair orders the rows by that column. Indexes are part of the
    /// schema a table is created with; they cannot be added later. A
    /// primary-key column is already ordered and cannot be indexed, and two
    /// indexes cannot share a name.
    pub fn with_indexes(self, indexes: &[(&str, &str)]) -> Result<Schema> {
        let composite: Vec<(&str, Vec<&str>)> =
            indexes.iter().map(|(n, c)| (*n, vec![*c])).collect();
        self.with_composite_indexes(&composite)
    }

    /// [`Schema::with_indexes`] for indexes on several columns: `(name,
    /// columns)` orders rows by the first column, then the second, and so on.
    /// A column appears once in an index.
    pub fn with_composite_indexes(mut self, indexes: &[(&str, Vec<&str>)]) -> Result<Schema> {
        for (name, columns) in indexes {
            check_name("index", name)?;
            if self.indexes.iter().any(|i| i.name == *name) {
                return Err(Error::Schema(format!("duplicate index `{name}`")));
            }
            if columns.is_empty() || columns.len() > 16 {
                return Err(Error::Schema(format!("index `{name}` has 1 to 16 columns")));
            }
            let mut resolved = Vec::new();
            for column in columns {
                let c = self.column_index(column).ok_or_else(|| {
                    Error::Schema(format!(
                        "index `{name}` is on the unknown column `{column}`"
                    ))
                })?;
                if self.primary_key.contains(&c) {
                    return Err(Error::Schema(format!(
                        "index `{name}` is on the primary key, which is already ordered"
                    )));
                }
                if resolved.contains(&c) {
                    return Err(Error::Schema(format!(
                        "index `{name}` names the column `{column}` twice"
                    )));
                }
                resolved.push(c);
            }
            self.indexes.push(Index {
                name: (*name).to_string(),
                columns: resolved,
            });
        }
        Ok(self)
    }

    /// The secondary indexes.
    pub fn indexes(&self) -> &[Index] {
        &self.indexes
    }

    /// The index called `name`.
    pub fn index(&self, name: &str) -> Option<&Index> {
        self.indexes.iter().find(|i| i.name == name)
    }

    /// The table name.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// The schema version: 1 at creation, plus one per migration.
    pub fn version(&self) -> u32 {
        self.version
    }
    /// The columns, in row order.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }
    /// The index of the (first) primary-key column.
    pub fn primary_key(&self) -> usize {
        self.primary_key[0]
    }
    /// The indexes of every primary-key column, in key order.
    pub fn primary_keys(&self) -> &[usize] {
        &self.primary_key
    }
    /// The index of the column called `name`.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u32(self.version);
        w.bytes(self.name.as_bytes());
        w.u16(self.primary_key[0] as u16);
        w.u16(self.columns.len() as u16);
        for c in &self.columns {
            w.bytes(c.name.as_bytes());
            // The high bit says the column is nullable; older catalogs never
            // set it.
            w.u8(c.ty.tag() | if c.nullable { 0x80 } else { 0 });
            w.u32(c.added_in);
            match &c.default {
                Some(d) => {
                    w.u8(1);
                    d.encode(&mut w);
                }
                None => w.u8(0),
            }
        }
        // A schema without indexes encodes exactly as it did before they
        // existed, so catalogs written by older versions still decode.
        let composite = self.primary_key.len() > 1;
        if !self.indexes.is_empty() || composite {
            w.u16(self.indexes.len() as u16);
            for i in &self.indexes {
                w.bytes(i.name.as_bytes());
                // One column is a plain `u16`, as before composite indexes;
                // several set the high bit and list the rest.
                if i.columns.len() == 1 {
                    w.u16(i.columns[0] as u16);
                } else {
                    w.u16(i.columns[0] as u16 | 0x8000);
                    w.u8((i.columns.len() - 1) as u8);
                    for &c in &i.columns[1..] {
                        w.u16(c as u16);
                    }
                }
            }
        }
        // The key columns after the first, for a composite key.
        if composite {
            w.u8((self.primary_key.len() - 1) as u8);
            for &column in &self.primary_key[1..] {
                w.u16(column as u16);
            }
        }
        w.buf
    }

    fn decode(data: &[u8]) -> Result<Schema> {
        let bad = || Error::Schema("malformed catalog entry".into());
        let text = |b: &[u8]| String::from_utf8(b.to_vec()).ok();
        let mut r = Reader::new(data);
        let version = r.u32().ok_or_else(bad)?;
        let name = text(r.bytes().ok_or_else(bad)?).ok_or_else(bad)?;
        let primary_key = r.u16().ok_or_else(bad)? as usize;
        let n = r.u16().ok_or_else(bad)?;
        let mut columns = Vec::new();
        for _ in 0..n {
            let cname = text(r.bytes().ok_or_else(bad)?).ok_or_else(bad)?;
            let tag = r.u8().ok_or_else(bad)?;
            let nullable = tag & 0x80 != 0;
            let ty = ColumnType::from_tag(tag & 0x7F).ok_or_else(bad)?;
            let added_in = r.u32().ok_or_else(bad)?;
            let default = match r.u8().ok_or_else(bad)? {
                0 => None,
                1 => Some(Value::decode(&mut r).ok_or_else(bad)?),
                _ => return Err(bad()),
            };
            columns.push(Column {
                name: cname,
                ty,
                nullable,
                default,
                added_in,
            });
        }
        let mut indexes = Vec::new();
        if !r.is_empty() {
            for _ in 0..r.u16().ok_or_else(bad)? {
                let name = text(r.bytes().ok_or_else(bad)?).ok_or_else(bad)?;
                let first = r.u16().ok_or_else(bad)?;
                let mut index_columns = vec![(first & 0x7FFF) as usize];
                if first & 0x8000 != 0 {
                    for _ in 0..r.u8().ok_or_else(bad)? {
                        index_columns.push(r.u16().ok_or_else(bad)? as usize);
                    }
                }
                if index_columns.iter().any(|&c| c >= columns.len()) {
                    return Err(bad());
                }
                indexes.push(Index {
                    name,
                    columns: index_columns,
                });
            }
        }
        let mut keys = vec![primary_key];
        if !r.is_empty() {
            for _ in 0..r.u8().ok_or_else(bad)? {
                keys.push(r.u16().ok_or_else(bad)? as usize);
            }
        }
        if !r.is_empty() || keys.iter().any(|&k| k >= columns.len()) {
            return Err(bad());
        }
        Ok(Schema {
            name,
            version,
            columns,
            primary_key: keys,
            indexes,
        })
    }
}

/// One schema upgrade step.
#[derive(Clone, Debug, PartialEq)]
pub enum Migration {
    /// Appends a column. It must have a default, which existing rows read
    /// as. Rows are not rewritten.
    AddColumn(Column),
}

/// What [`Table::evolve`] changed about a stored table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evolution {
    /// The stored schema version before, and after (equal when nothing
    /// changed).
    pub from_version: u32,
    pub to_version: u32,
    /// Columns appended (rows written before them read their default).
    pub added_columns: Vec<String>,
    /// Indexes built from the existing rows.
    pub added_indexes: Vec<String>,
    /// Indexes whose entries were deleted.
    pub dropped_indexes: Vec<String>,
}

impl Evolution {
    /// Whether the stored table already was the declared one.
    pub fn is_empty(&self) -> bool {
        self.from_version == self.to_version
    }
}

/// A column's type as the language writes it: `i64`, `f64`, `bool`,
/// `String`, with `?` when it may be NULL.
fn ty_name(c: &Column) -> String {
    let base = match c.ty {
        ColumnType::I64 => "i64",
        ColumnType::F64 => "f64",
        ColumnType::Bool => "bool",
        ColumnType::Text => "String",
        ColumnType::Bytes => "bytes",
    };
    format!("{base}{}", if c.nullable { "?" } else { "" })
}

/// One step of a table's `migrate` block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// The stored column `from` is the declared column `to`.
    Rename { from: String, to: String },
    /// The stored column is no longer declared; its values are discarded.
    Drop { column: String },
    /// The declared column `column` has another type than the stored one:
    /// the caller converts every row's value (see [`Rewrite`]).
    Retype { column: String },
}

/// Where a column of the migrated table gets its value.
#[derive(Clone, Debug)]
enum Source {
    /// The stored column at this index, unchanged.
    Stored(usize),
    /// Converted by the caller: the `k`-th retype step.
    Converted(usize),
    /// A column the stored table lacks: its default.
    Added(Value),
}

/// A planned migration that rewrites every row: built by
/// [`Table::plan_rewrite`], given the converted values of its retyped
/// columns, and applied by [`Rewrite::commit`].
///
/// The plan holds a copy of the rows (the database is in memory anyway), so
/// nothing is written until `commit`, and a plan that is dropped, or a
/// process that ends before `commit`, leaves the table as it was.
#[derive(Debug)]
pub struct Rewrite {
    stored: Schema,
    next: Schema,
    sources: Vec<Source>,
    /// Row key and stored values of every row.
    rows: Vec<(Vec<u8>, Vec<Value>)>,
    /// Per `Step::Retype` in step order: `None` when nothing needs converting
    /// (the types already agree), else the stored column, the declared
    /// column, and the converted value of every row once set.
    active: Vec<Option<Retype>>,
    added: Vec<String>,
}

impl Rewrite {
    /// How many rows are rewritten.
    pub fn rows(&self) -> usize {
        self.rows.len()
    }

    /// Whether the `k`-th `Retype` step (in step order) converts anything.
    pub fn is_active(&self, k: usize) -> bool {
        matches!(self.active.get(k), Some(Some(_)))
    }

    /// The stored value the `k`-th `Retype` step converts in row `row`.
    pub fn old_cell(&self, row: usize, k: usize) -> Option<&Value> {
        let (old, _, _) = self.active.get(k)?.as_ref()?;
        self.rows.get(row).map(|(_, values)| &values[*old])
    }

    /// Sets the converted value of the `k`-th `Retype` step in row `row`.
    pub fn set_cell(&mut self, row: usize, k: usize, value: Value) -> Result<()> {
        let Some(Some((_, new, cells))) = self.active.get_mut(k) else {
            return Err(Error::Schema(format!("no conversion {k} to set")));
        };
        let column = &self.next.columns[*new];
        if !column.fits(&value) {
            return Err(Error::Schema(format!(
                "the conversion of column `{}` of table `{}` returned {}, but the column is {}",
                column.name,
                self.next.name,
                value.describe(),
                ty_name(column)
            )));
        }
        match cells.get_mut(row) {
            Some(cell) => {
                *cell = Some(value);
                Ok(())
            }
            None => Err(Error::Schema(format!("no row {row} to set"))),
        }
    }

    /// Applies the migration in `txn`: every row is rewritten in the new
    /// layout, every old index entry is deleted and every declared index is
    /// built, and the catalog moves to the next schema version. Fails, writing
    /// nothing, when a conversion was not given for every row.
    pub fn commit(self, txn: &mut Txn<'_>) -> Result<(Table, Evolution)> {
        let name = self.next.name.clone();
        for slot in self.active.iter().flatten() {
            if slot.2.iter().any(Option::is_none) {
                return Err(Error::Schema(format!(
                    "table `{name}`: a retype conversion did not give a value for every row"
                )));
            }
        }
        let table = Table::from_schema(self.next.clone());
        // Encode everything first: an error leaves the transaction untouched.
        let mut written = Vec::with_capacity(self.rows.len());
        for (at, (row_key, old)) in self.rows.iter().enumerate() {
            let values: Vec<Value> = self
                .sources
                .iter()
                .map(|source| match source {
                    Source::Stored(i) => old[*i].clone(),
                    Source::Converted(k) => self.active[*k]
                        .as_ref()
                        .and_then(|(_, _, cells)| cells[at].clone())
                        .expect("checked above"),
                    Source::Added(default) => default.clone(),
                })
                .collect();
            let (key, data) = table.encode_row(&values)?;
            if key != *row_key {
                return Err(Error::Schema(format!(
                    "table `{name}`: a migration changed the key of a row"
                )));
            }
            written.push((values, key, data));
        }
        for index in &self.stored.indexes {
            let prefix = index_prefix(&name, &index.name);
            let entries: Vec<Vec<u8>> = txn
                .scan_prefix(&prefix)
                .into_iter()
                .map(|(k, _)| k)
                .collect();
            for entry in entries {
                txn.delete(&entry)?;
            }
        }
        for (values, key, data) in &written {
            txn.put(key, data)?;
            for entry in table.index_keys(values, key) {
                txn.put(&entry, key)?;
            }
        }
        txn.put(&catalog_key(&name), &self.next.encode())?;
        let evolution = Evolution {
            from_version: self.stored.version,
            to_version: self.next.version,
            added_columns: self.added,
            added_indexes: self.next.indexes.iter().map(|i| i.name.clone()).collect(),
            dropped_indexes: self.stored.indexes.iter().map(|i| i.name.clone()).collect(),
        };
        Ok((table, evolution))
    }
}

const CATALOG_PREFIX: &[u8] = b"\xFFcodira_db/catalog/";
const ROW_PREFIX: &[u8] = b"\xFFcodira_db/rows/";
const INDEX_PREFIX: &[u8] = b"\xFFcodira_db/idx/";

fn catalog_key(table: &str) -> Vec<u8> {
    let mut k = CATALOG_PREFIX.to_vec();
    k.extend_from_slice(table.as_bytes());
    k
}

fn row_prefix(table: &str) -> Vec<u8> {
    let mut k = ROW_PREFIX.to_vec();
    k.extend_from_slice(&(table.len() as u16).to_be_bytes());
    k.extend_from_slice(table.as_bytes());
    k
}

fn index_prefix(table: &str, index: &str) -> Vec<u8> {
    let mut k = INDEX_PREFIX.to_vec();
    k.extend_from_slice(&(table.len() as u16).to_be_bytes());
    k.extend_from_slice(table.as_bytes());
    k.extend_from_slice(&(index.len() as u16).to_be_bytes());
    k.extend_from_slice(index.as_bytes());
    k
}

/// The order a scan returns rows in, and how many: ascending key (or
/// index) order and no limit by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOrder {
    /// Descending instead of ascending.
    pub reverse: bool,
    /// At most this many rows; the scan stops reading there.
    pub limit: usize,
}

impl Default for ScanOrder {
    fn default() -> Self {
        Self {
            reverse: false,
            limit: usize::MAX,
        }
    }
}

/// What an [`Aggregate`] computes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agg {
    /// The number of rows (`value` is that count).
    Count,
    /// The sum of the column over the rows whose value is not NULL (`0` when
    /// there are none).
    Sum,
    /// The least value of the column among the rows that are not NULL
    /// (`Null` when there are none).
    Min,
    /// The greatest such value.
    Max,
}

/// The result of an aggregate over a range of a table.
#[derive(Debug, Clone, PartialEq)]
pub struct Aggregate {
    /// The rows in the range, whatever was aggregated.
    pub rows: u64,
    /// The aggregate: an `I64` or `F64` for sum, min and max of such a column
    /// (`Null` for min and max of nothing), the row count for count.
    pub value: Value,
}

/// A handle on a table, valid for transactions that see the same schema
/// version it was opened with (otherwise operations return
/// [`Error::SchemaChanged`]).
#[derive(Clone, Debug)]
pub struct Table {
    schema: Schema,
    prefix: Vec<u8>,
}

impl Table {
    fn from_schema(schema: Schema) -> Table {
        Table {
            prefix: row_prefix(&schema.name),
            schema,
        }
    }

    /// Creates a table in `txn`. Fails if a table with this name exists in
    /// the transaction's view. Two transactions creating the same table
    /// conflict.
    pub fn create(txn: &mut Txn<'_>, schema: Schema) -> Result<Table> {
        let key = catalog_key(&schema.name);
        if txn.get(&key).is_some() {
            return Err(Error::Schema(format!(
                "table `{}` already exists",
                schema.name
            )));
        }
        txn.put(&key, &schema.encode())?;
        Ok(Table::from_schema(schema))
    }

    /// Opens an existing table at its stored schema version.
    pub fn open(txn: &Txn<'_>, name: &str) -> Result<Table> {
        let data = txn
            .get(&catalog_key(name))
            .ok_or_else(|| Error::Schema(format!("no table `{name}`")))?;
        Ok(Table::from_schema(Schema::decode(&data)?))
    }

    /// The migration hook. Opens table `name` and brings its schema to
    /// version `migrations.len() + 1`: `migrations[i]` upgrades version
    /// `i + 1` to `i + 2`, and only the steps the stored version has not
    /// had yet are applied. Applying is idempotent across runs. Fails if the
    /// stored version is newer than the program knows. Two transactions
    /// migrating the same table conflict on its catalog key.
    pub fn open_migrated(txn: &mut Txn<'_>, name: &str, migrations: &[Migration]) -> Result<Table> {
        let mut schema = Table::open(txn, name)?.schema;
        let target = migrations.len() as u32 + 1;
        if schema.version > target {
            return Err(Error::Schema(format!(
                "table `{name}` is at schema version {}, newer than this program's {target}",
                schema.version
            )));
        }
        if schema.version == target {
            return Ok(Table::from_schema(schema));
        }
        for m in &migrations[schema.version as usize - 1..] {
            let next = schema.version + 1;
            match m {
                Migration::AddColumn(c) => {
                    check_name("column", &c.name)?;
                    if c.default.is_none() {
                        return Err(Error::Schema(format!(
                            "added column `{}` needs a default",
                            c.name
                        )));
                    }
                    check_default(c)?;
                    if schema.column_index(&c.name).is_some() {
                        return Err(Error::Schema(format!("duplicate column `{}`", c.name)));
                    }
                    if schema.columns.len() >= u16::MAX as usize {
                        return Err(Error::Schema("too many columns".into()));
                    }
                    let mut c = c.clone();
                    c.added_in = next;
                    schema.columns.push(c);
                }
            }
            schema.version = next;
        }
        txn.put(&catalog_key(name), &schema.encode())?;
        Ok(Table::from_schema(schema))
    }

    /// Plans the migration of the stored table `declared.name()` to the
    /// declared schema under the `steps` of a `migrate` block, when that
    /// needs rows rewritten: a column renamed, dropped or retyped (or the
    /// columns reordered). `Ok(None)` when it does not (the stored table
    /// already is the migrated one, which is how a migration is idempotent,
    /// or only columns and indexes were added: [`Table::evolve`] does that).
    ///
    /// Steps that have nothing to do are skipped: a rename whose old name is
    /// gone, a drop of a column that is gone, a retype of a column whose type
    /// already is the declared one. Anything else the declaration changes is
    /// refused as [`Table::evolve`] refuses it, with the same pointer at
    /// the `migrate` syntax.
    pub fn plan_rewrite(
        txn: &Txn<'_>,
        declared: &Schema,
        steps: &[Step],
    ) -> Result<Option<Rewrite>> {
        let name = declared.name.as_str();
        let table = Table::open(txn, name)?;
        let stored = table.schema.clone();
        let refuse = |why: String| Error::Schema(format!("table `{name}`: {why}"));

        // The name each stored column has after the renames.
        let mapped: Vec<String> = stored
            .columns
            .iter()
            .map(|c| {
                let mut now = c.name.clone();
                for step in steps {
                    if let Step::Rename { from, to } = step {
                        if *from == now {
                            now = to.clone();
                        }
                    }
                }
                now
            })
            .collect();
        for (i, a) in mapped.iter().enumerate() {
            if mapped[..i].contains(a) {
                return Err(refuse(format!(
                    "after the renames of the `migrate` block two columns are called `{a}`"
                )));
            }
        }
        let dropped = |column: &str| {
            steps
                .iter()
                .any(|s| matches!(s, Step::Drop { column: c } if c == column))
        };
        let mut sources: Vec<Option<Source>> = vec![None; declared.columns.len()];
        let mut active: Vec<Option<Retype>> = Vec::new();
        let mut retype_of: Vec<Option<usize>> = vec![None; declared.columns.len()];
        let mut rewrite = false;
        for step in steps {
            if let Step::Retype { column } = step {
                let k = active.len();
                active.push(None);
                if let Some(j) = declared.column_index(column) {
                    retype_of[j] = Some(k);
                } else {
                    return Err(refuse(format!(
                        "`retype {column}`: the declaration has no such column"
                    )));
                }
            }
        }
        for (i, old) in stored.columns.iter().enumerate() {
            if mapped[i] != old.name {
                rewrite = true;
            }
            let Some(j) = declared.column_index(&mapped[i]) else {
                if dropped(&old.name) || dropped(&mapped[i]) {
                    if stored.primary_key.contains(&i) {
                        return Err(refuse(format!(
                            "the key column `{}` cannot be dropped",
                            old.name
                        )));
                    }
                    rewrite = true;
                    continue;
                }
                return Err(refuse(format!(
                    "column `{}` is in the database but not in the declaration; removing a \
                     column needs a migration: add `migrate {{ drop {} }}` to the table (or, \
                     if it was renamed, `migrate {{ rename {} -> <new name> }}`)",
                    old.name, old.name, old.name
                )));
            };
            let new = &declared.columns[j];
            if new.ty == old.ty && new.nullable == old.nullable {
                sources[j] = Some(Source::Stored(i));
                if j != i {
                    rewrite = true;
                }
                continue;
            }
            let Some(k) = retype_of[j] else {
                return Err(refuse(format!(
                    "column `{}` is {} in the database and {} in the declaration; changing a \
                     column's type needs a migration: add `migrate {{ retype {}: {} via \
                     <function> }}` to the table, where the function takes the old value and \
                     returns the new one",
                    old.name,
                    ty_name(old),
                    ty_name(new),
                    new.name,
                    ty_name(old)
                )));
            };
            if stored.primary_key.contains(&i) {
                return Err(refuse(format!(
                    "the key column `{}` cannot be retyped: keys are stored in their type's order",
                    old.name
                )));
            }
            active[k] = Some((i, j, vec![None; 0]));
            sources[j] = Some(Source::Converted(k));
            rewrite = true;
        }
        let keys = |s: &Schema, names: &dyn Fn(usize) -> String| -> Vec<String> {
            s.primary_key.iter().map(|&k| names(k)).collect()
        };
        let stored_keys = keys(&stored, &|k| mapped[k].clone());
        let declared_keys = keys(declared, &|k| declared.columns[k].name.clone());
        if stored_keys != declared_keys {
            return Err(refuse(format!(
                "the primary key is ({}) in the database and ({}) in the declaration; a key \
                 cannot be changed without rewriting every row",
                stored_keys.join(", "),
                declared_keys.join(", ")
            )));
        }
        if !rewrite {
            return Ok(None);
        }
        let next_version = stored.version + 1;
        let mut added = Vec::new();
        let mut columns = Vec::with_capacity(declared.columns.len());
        let mut final_sources = Vec::with_capacity(declared.columns.len());
        for (j, new) in declared.columns.iter().enumerate() {
            let mut column = new.clone();
            // Every row is rewritten, so every column is in every row.
            column.added_in = 1;
            match sources[j].take() {
                Some(source) => {
                    if let Source::Stored(i) = &source {
                        if column.default.is_none() {
                            column.default = stored.columns[*i].default.clone();
                        }
                    }
                    final_sources.push(source);
                }
                None => {
                    let default = match (&new.default, new.nullable) {
                        (Some(d), _) => d.clone(),
                        (None, true) => Value::Null,
                        (None, false) => {
                            return Err(refuse(format!(
                                "new column `{}` has no default: rows already stored need a value \
                                 for it (write `default <value>`, or make the column nullable)",
                                new.name
                            )))
                        }
                    };
                    column.default = Some(default.clone());
                    check_default(&column)?;
                    added.push(column.name.clone());
                    final_sources.push(Source::Added(default));
                }
            }
            columns.push(column);
        }
        let next = Schema {
            name: stored.name.clone(),
            version: next_version,
            columns,
            primary_key: declared.primary_key.clone(),
            indexes: declared.indexes.clone(),
        };
        let mut rows = Vec::new();
        for (row_key, data) in txn.scan_prefix(&table.prefix) {
            rows.push((row_key, table.decode_row(&data)?));
        }
        for slot in active.iter_mut().flatten() {
            slot.2 = vec![None; rows.len()];
        }
        Ok(Some(Rewrite {
            stored,
            next,
            sources: final_sources,
            rows,
            active,
            added,
        }))
    }

    /// Brings the stored table `declared.name()` to the declared schema, in
    /// `txn`, and returns it with what changed.
    ///
    /// Done automatically: new columns (declared after every stored column,
    /// each nullable or with a default, which rows written earlier read as),
    /// indexes added (built from the existing rows) and indexes dropped or
    /// redefined (their entries deleted, then rebuilt). Each change bumps the
    /// table's schema version once, so handles opened before it go stale.
    ///
    /// Refused, with an error naming the column: a column removed from the
    /// declaration, moved, or whose type or nullability changed, a new column
    /// with no default, and a different primary key. None of those can be
    /// done without rewriting rows, which needs a migration the caller
    /// supplies.
    ///
    /// Everything happens in `txn`, so it is applied by its commit or not at
    /// all, a crash included: a reopened database has the old schema and old
    /// indexes, or the new ones, never a mixture.
    pub fn evolve(txn: &mut Txn<'_>, declared: &Schema) -> Result<(Table, Evolution)> {
        let name = declared.name.as_str();
        let stored = Table::open(txn, name)?.schema;
        let refuse = |why: String| Error::Schema(format!("table `{name}`: {why}"));

        let keys = |s: &Schema| -> Vec<String> {
            s.primary_key
                .iter()
                .map(|&k| s.columns[k].name.clone())
                .collect()
        };
        if keys(&stored) != keys(declared) {
            return Err(refuse(format!(
                "the primary key is ({}) in the database and ({}) in the declaration; a key \
                 cannot be changed without rewriting every row",
                keys(&stored).join(", "),
                keys(declared).join(", ")
            )));
        }
        for (at, old) in stored.columns.iter().enumerate() {
            let Some(new_at) = declared.column_index(&old.name) else {
                return Err(refuse(format!(
                    "column `{}` is in the database but not in the declaration; removing a \
                     column needs a migration: add `migrate {{ drop {} }}` to the table (or, \
                     if it was renamed, `migrate {{ rename {} -> <new name> }}`)",
                    old.name, old.name, old.name
                )));
            };
            if new_at != at {
                return Err(refuse(format!(
                    "column `{}` is declared at position {} but stored at {}; keep the existing \
                     columns in their original order and declare new ones after them",
                    old.name,
                    new_at + 1,
                    at + 1
                )));
            }
            let new = &declared.columns[new_at];
            if new.ty != old.ty || new.nullable != old.nullable {
                return Err(refuse(format!(
                    "column `{}` is {} in the database and {} in the declaration; changing a \
                     column's type needs a migration: add `migrate {{ retype {}: {} via \
                     <function> }}` to the table, where the function takes the old value and \
                     returns the new one",
                    old.name,
                    ty_name(old),
                    ty_name(new),
                    old.name,
                    ty_name(old)
                )));
            }
        }
        let next = stored.version + 1;
        let mut schema = stored.clone();
        let mut evolution = Evolution {
            from_version: stored.version,
            to_version: stored.version,
            ..Evolution::default()
        };
        for new in &declared.columns[stored.columns.len()..] {
            let default = match (&new.default, new.nullable) {
                (Some(d), _) => d.clone(),
                (None, true) => Value::Null,
                (None, false) => {
                    return Err(refuse(format!(
                        "new column `{}` has no default: rows already stored need a value for \
                         it (write `default <value>`, or make the column nullable)",
                        new.name
                    )))
                }
            };
            let mut added = new.clone();
            added.default = Some(default);
            added.added_in = next;
            check_default(&added)?;
            if schema.columns.len() >= u16::MAX as usize {
                return Err(refuse("too many columns".into()));
            }
            evolution.added_columns.push(added.name.clone());
            schema.columns.push(added);
        }
        let same = |a: &Index, b: &Index| a.name == b.name && a.columns == b.columns;
        let dropped: Vec<&Index> = stored
            .indexes
            .iter()
            .filter(|i| !declared.indexes.iter().any(|d| same(i, d)))
            .collect();
        let added: Vec<&Index> = declared
            .indexes
            .iter()
            .filter(|d| !stored.indexes.iter().any(|i| same(i, d)))
            .collect();
        if evolution.added_columns.is_empty() && dropped.is_empty() && added.is_empty() {
            return Ok((Table::from_schema(stored), evolution));
        }
        schema.indexes = declared.indexes.clone();
        schema.version = next;
        evolution.to_version = next;
        evolution.dropped_indexes = dropped.iter().map(|i| i.name.clone()).collect();
        evolution.added_indexes = added.iter().map(|i| i.name.clone()).collect();

        for index in &dropped {
            let prefix = index_prefix(name, &index.name);
            let entries: Vec<Vec<u8>> = txn
                .scan_prefix(&prefix)
                .into_iter()
                .map(|(k, _)| k)
                .collect();
            for entry in entries {
                txn.delete(&entry)?;
            }
        }
        let table = Table::from_schema(schema);
        if !added.is_empty() {
            let rows = txn.scan_prefix(&table.prefix);
            for (row_key, data) in rows {
                let row = table.decode_row(&data)?;
                for index in &added {
                    txn.put(&table.index_key(index, &row, &row_key), &row_key)?;
                }
            }
        }
        txn.put(&catalog_key(name), &table.schema.encode())?;
        Ok((table, evolution))
    }

    /// The schema this handle was opened with.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    fn check_current(&self, txn: &Txn<'_>) -> Result<()> {
        let stale = || Error::SchemaChanged {
            table: self.schema.name.clone(),
        };
        let data = txn.get(&catalog_key(&self.schema.name)).ok_or_else(stale)?;
        if data.get(..4) != Some(&self.schema.version.to_le_bytes()[..]) {
            return Err(stale());
        }
        Ok(())
    }

    /// The row key of a full key: one value per key column, in key order.
    /// A single-column key is the column's key encoding; a composite key is
    /// the self-delimiting encodings one after another, so rows order by the
    /// first column, then the second, and a prefix of the columns is a prefix
    /// of the key.
    fn key_for(&self, key: &[Value]) -> Result<Vec<u8>> {
        let columns = &self.schema.primary_key;
        if key.len() != columns.len() {
            return Err(Error::Schema(format!(
                "the key of `{}` has {} column(s), got {} value(s)",
                self.schema.name,
                columns.len(),
                key.len()
            )));
        }
        let mut k = self.prefix.clone();
        for (&column, value) in columns.iter().zip(key) {
            self.check_key_value(column, value)?;
            if columns.len() == 1 {
                k.extend(value.key_bytes()?);
            } else {
                k.extend(value.index_bytes());
            }
        }
        Ok(k)
    }

    fn check_key_value(&self, column: usize, value: &Value) -> Result<()> {
        let c = &self.schema.columns[column];
        if value.ty() != Some(c.ty) {
            return Err(Error::Schema(format!(
                "key column `{}` of `{}` is {:?}, got {}",
                c.name,
                self.schema.name,
                c.ty,
                value.describe()
            )));
        }
        Ok(())
    }

    fn row_key(&self, pk: &Value) -> Result<Vec<u8>> {
        self.key_for(std::slice::from_ref(pk))
    }

    fn encode_row(&self, row: &[Value]) -> Result<(Vec<u8>, Vec<u8>)> {
        if row.len() != self.schema.columns.len() {
            return Err(Error::Schema(format!(
                "table `{}` has {} columns, row has {}",
                self.schema.name,
                self.schema.columns.len(),
                row.len()
            )));
        }
        let mut w = Writer::default();
        w.u32(self.schema.version);
        w.u16(row.len() as u16);
        for (c, v) in self.schema.columns.iter().zip(row) {
            if !c.fits(v) {
                return Err(Error::Schema(format!(
                    "column `{}` is {:?}{}, got {}",
                    c.name,
                    c.ty,
                    if c.nullable { " (nullable)" } else { "" },
                    v.describe()
                )));
            }
            v.encode(&mut w);
        }
        crate::codec::check_len("row", w.buf.len())?;
        let key: Vec<Value> = self
            .schema
            .primary_key
            .iter()
            .map(|&column| row[column].clone())
            .collect();
        Ok((self.key_for(&key)?, w.buf))
    }

    fn decode_row(&self, data: &[u8]) -> Result<Vec<Value>> {
        let bad = || Error::Schema(format!("malformed row in table `{}`", self.schema.name));
        let mut r = Reader::new(data);
        let version = r.u32().ok_or_else(bad)?;
        if version > self.schema.version {
            return Err(Error::SchemaChanged {
                table: self.schema.name.clone(),
            });
        }
        let n = r.u16().ok_or_else(bad)? as usize;
        let stored = self
            .schema
            .columns
            .iter()
            .take_while(|c| c.added_in <= version)
            .count();
        if n != stored {
            return Err(bad());
        }
        let mut row = Vec::with_capacity(self.schema.columns.len());
        for c in &self.schema.columns[..stored] {
            let v = Value::decode(&mut r).ok_or_else(bad)?;
            if !c.fits(&v) {
                return Err(bad());
            }
            row.push(v);
        }
        if !r.is_empty() {
            return Err(bad());
        }
        for c in &self.schema.columns[stored..] {
            row.push(c.default.clone().ok_or_else(bad)?);
        }
        Ok(row)
    }

    /// The index entries of `row`, whose key is `row_key`: one key per index.
    fn index_keys(&self, row: &[Value], row_key: &[u8]) -> Vec<Vec<u8>> {
        self.schema
            .indexes
            .iter()
            .map(|index| self.index_key(index, row, row_key))
            .collect()
    }

    /// The entry of `row`, whose key is `row_key`, in `index`.
    fn index_key(&self, index: &Index, row: &[Value], row_key: &[u8]) -> Vec<u8> {
        let mut k = index_prefix(&self.schema.name, &index.name);
        for &column in &index.columns {
            k.extend(self.indexed(column, &row[column]));
        }
        k.extend_from_slice(row_key);
        k
    }

    /// The index encoding of `value` in column `column`. A nullable column's
    /// entries start with a presence byte (`0` for NULL, so NULLs sort
    /// first, `1` before a value); other columns' do not.
    fn indexed(&self, column: usize, value: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        if self.schema.columns[column].nullable {
            out.push(u8::from(!value.is_null()));
        }
        out.extend(value.index_bytes());
        out
    }

    /// Writes the row stored at `key`, replacing the old one (if any) and
    /// keeping every index entry in step with it.
    fn write_row(&self, txn: &mut Txn<'_>, key: &[u8], value: &[u8], row: &[Value]) -> Result<()> {
        if !self.schema.indexes.is_empty() {
            if let Some(old) = txn.get(key) {
                let old = self.decode_row(&old)?;
                for entry in self.index_keys(&old, key) {
                    txn.delete(&entry)?;
                }
            }
            for entry in self.index_keys(row, key) {
                txn.put(&entry, key)?;
            }
        }
        txn.put(key, value)
    }

    /// Inserts a row; fails with [`Error::DuplicateKey`] if its primary key
    /// is taken in the transaction's view.
    pub fn insert(&self, txn: &mut Txn<'_>, row: &[Value]) -> Result<()> {
        self.check_current(txn)?;
        let (key, value) = self.encode_row(row)?;
        if txn.get(&key).is_some() {
            return Err(Error::DuplicateKey);
        }
        self.write_row(txn, &key, &value, row)
    }

    /// Inserts or replaces a row.
    pub fn upsert(&self, txn: &mut Txn<'_>, row: &[Value]) -> Result<()> {
        self.check_current(txn)?;
        let (key, value) = self.encode_row(row)?;
        self.write_row(txn, &key, &value, row)
    }

    /// The row with primary key `pk` (a table with a single-column key).
    pub fn get(&self, txn: &Txn<'_>, pk: &Value) -> Result<Option<Vec<Value>>> {
        self.get_key(txn, std::slice::from_ref(pk))
    }

    /// The row whose key is `key`: one value per key column, in key order.
    pub fn get_key(&self, txn: &Txn<'_>, key: &[Value]) -> Result<Option<Vec<Value>>> {
        self.check_current(txn)?;
        match txn.get(&self.key_for(key)?) {
            Some(data) => Ok(Some(self.decode_row(&data)?)),
            None => Ok(None),
        }
    }

    /// Deletes the row with primary key `pk`; returns whether it existed.
    pub fn delete(&self, txn: &mut Txn<'_>, pk: &Value) -> Result<bool> {
        self.delete_key(txn, std::slice::from_ref(pk))
    }

    /// Deletes the row whose key is `key`; returns whether it existed.
    pub fn delete_key(&self, txn: &mut Txn<'_>, key: &[Value]) -> Result<bool> {
        self.check_current(txn)?;
        let key = self.key_for(key)?;
        let Some(old) = txn.get(&key) else {
            return Ok(false);
        };
        if !self.schema.indexes.is_empty() {
            let old = self.decode_row(&old)?;
            for entry in self.index_keys(&old, &key) {
                txn.delete(&entry)?;
            }
        }
        txn.delete(&key)?;
        Ok(true)
    }

    /// The rows whose value in the column of index `index` is within the
    /// bounds, ordered by that value and then by primary key. Reads the
    /// index, not the whole table. On an index of several columns a bound is
    /// a value of the first column (see [`Table::index_scan_prefix`]).
    pub fn index_scan(
        &self,
        txn: &Txn<'_>,
        index: &str,
        start: Bound<&Value>,
        end: Bound<&Value>,
    ) -> Result<Vec<Vec<Value>>> {
        fn one(b: Bound<&Value>) -> Bound<&[Value]> {
            match b {
                Bound::Included(v) => Bound::Included(std::slice::from_ref(v)),
                Bound::Excluded(v) => Bound::Excluded(std::slice::from_ref(v)),
                Bound::Unbounded => Bound::Unbounded,
            }
        }
        self.index_scan_prefix(txn, index, one(start), one(end))
    }

    /// The rows whose indexed columns, in order, lie between two bounds, each
    /// a value for the first `k` columns of the index (`1 <= k <= n`): the
    /// rows are ordered by the first column, then the second, and a bound that
    /// stops early covers every row that starts with its values. So
    /// `Included(&[a])..=Included(&[a])` is every row whose first column is
    /// `a`, and a full tuple on both sides is an exact range.
    pub fn index_scan_prefix(
        &self,
        txn: &Txn<'_>,
        index: &str,
        start: Bound<&[Value]>,
        end: Bound<&[Value]>,
    ) -> Result<Vec<Vec<Value>>> {
        self.index_scan_ordered(txn, index, start, end, ScanOrder::default())
    }

    /// [`Table::index_scan_prefix`] in the given order, stopping after
    /// `order.limit` rows (the scan reads that many entries, not the range).
    pub fn index_scan_ordered(
        &self,
        txn: &Txn<'_>,
        index: &str,
        start: Bound<&[Value]>,
        end: Bound<&[Value]>,
        order: ScanOrder,
    ) -> Result<Vec<Vec<Value>>> {
        self.check_current(txn)?;
        let Some((lo, hi)) = self.index_bounds(index, start, end)? else {
            return Ok(Vec::new());
        };
        let mut rows = Vec::new();
        for (_, row_key) in txn.scan_ordered(
            lo.as_ref().map(Vec::as_slice),
            hi.as_ref().map(Vec::as_slice),
            order.reverse,
            order.limit,
        ) {
            let data = txn.get(&row_key).ok_or_else(|| {
                Error::Schema(format!(
                    "index `{index}` of `{}` has an entry without a row",
                    self.schema.name
                ))
            })?;
            rows.push(self.decode_row(&data)?);
        }
        Ok(rows)
    }

    /// The key range an index scan between `start` and `end` covers, as for
    /// [`Table::index_scan_prefix`]; `None` when it is empty.
    fn index_bounds(
        &self,
        index: &str,
        start: Bound<&[Value]>,
        end: Bound<&[Value]>,
    ) -> Result<Option<KeyBounds>> {
        let def = self.schema.index(index).ok_or_else(|| {
            Error::Schema(format!("no index `{index}` on `{}`", self.schema.name))
        })?;
        let base = index_prefix(&self.schema.name, index);
        let at = |values: &[Value]| -> Result<Vec<u8>> {
            if values.is_empty() || values.len() > def.columns.len() {
                return Err(Error::Schema(format!(
                    "index `{index}` has {} column(s), got {} value(s)",
                    def.columns.len(),
                    values.len()
                )));
            }
            let mut k = base.clone();
            for (&c, v) in def.columns.iter().zip(values) {
                let column = &self.schema.columns[c];
                if !column.fits(v) {
                    return Err(Error::Schema(format!(
                        "index `{index}` is on a {:?}{} column, got {}",
                        column.ty,
                        if column.nullable { " (nullable)" } else { "" },
                        v.describe()
                    )));
                }
                k.extend(self.indexed(c, v));
            }
            Ok(k)
        };
        let table_end = prefix_end(&base);
        let lo: Bound<Vec<u8>> = match start {
            Bound::Included(v) => Bound::Included(at(v)?),
            Bound::Excluded(v) => match prefix_end(&at(v)?) {
                Some(next) => Bound::Included(next),
                None => return Ok(None),
            },
            Bound::Unbounded => Bound::Included(base.clone()),
        };
        let hi: Bound<Vec<u8>> = match end {
            Bound::Included(v) => match prefix_end(&at(v)?).or(table_end) {
                Some(next) => Bound::Excluded(next),
                None => Bound::Unbounded,
            },
            Bound::Excluded(v) => Bound::Excluded(at(v)?),
            Bound::Unbounded => match table_end {
                Some(next) => Bound::Excluded(next),
                None => Bound::Unbounded,
            },
        };
        Ok(Some((lo, hi)))
    }

    /// The rows whose value in the column of index `index` is `value`, in
    /// primary-key order.
    pub fn index_lookup(
        &self,
        txn: &Txn<'_>,
        index: &str,
        value: &Value,
    ) -> Result<Vec<Vec<Value>>> {
        self.index_scan(txn, index, Bound::Included(value), Bound::Included(value))
    }

    /// The rows whose first indexed columns are `prefix` (all of the index's
    /// columns for an exact match), in index order.
    pub fn index_lookup_prefix(
        &self,
        txn: &Txn<'_>,
        index: &str,
        prefix: &[Value],
    ) -> Result<Vec<Vec<Value>>> {
        self.index_scan_prefix(txn, index, Bound::Included(prefix), Bound::Included(prefix))
    }

    /// The rows of a composite key whose first `prefix.len()` key columns are
    /// `prefix`, in key order (all of them when `prefix` is empty).
    pub fn scan_prefix(&self, txn: &Txn<'_>, prefix: &[Value]) -> Result<Vec<Vec<Value>>> {
        self.scan_prefix_ordered(txn, prefix, ScanOrder::default())
    }

    /// [`Table::scan_prefix`] in the given order, at most `order.limit` rows.
    pub fn scan_prefix_ordered(
        &self,
        txn: &Txn<'_>,
        prefix: &[Value],
        order: ScanOrder,
    ) -> Result<Vec<Vec<Value>>> {
        self.check_current(txn)?;
        let (lo, hi) = self.prefix_bounds(prefix)?;
        txn.scan_ordered(
            lo.as_ref().map(Vec::as_slice),
            hi.as_ref().map(Vec::as_slice),
            order.reverse,
            order.limit,
        )
        .into_iter()
        .map(|(_, v)| self.decode_row(&v))
        .collect()
    }

    /// The key range of the rows whose first key columns are `prefix`.
    fn prefix_bounds(&self, prefix: &[Value]) -> Result<KeyBounds> {
        let columns = &self.schema.primary_key;
        if prefix.len() > columns.len() {
            return Err(Error::Schema(format!(
                "the key of `{}` has {} column(s), got {} value(s)",
                self.schema.name,
                columns.len(),
                prefix.len()
            )));
        }
        let mut start = self.prefix.clone();
        for (&column, value) in columns.iter().zip(prefix) {
            self.check_key_value(column, value)?;
            start.extend(if columns.len() == 1 {
                value.key_bytes()?
            } else {
                value.index_bytes()
            });
        }
        let end = prefix_end(&start);
        Ok((
            Bound::Included(start),
            end.map_or(Bound::Unbounded, Bound::Excluded),
        ))
    }

    /// Aggregates over the rows whose first key columns are `prefix` (all of
    /// them when it is empty), in the order of the key. See
    /// [`Table::aggregate`].
    pub fn aggregate_prefix(
        &self,
        txn: &Txn<'_>,
        prefix: &[Value],
        agg: Agg,
        column: Option<usize>,
    ) -> Result<Aggregate> {
        self.check_current(txn)?;
        let (lo, hi) = self.prefix_bounds(prefix)?;
        self.aggregate(txn, lo, hi, false, agg, column)
    }

    /// Aggregates over the rows whose primary key is within the bounds.
    pub fn aggregate_scan(
        &self,
        txn: &Txn<'_>,
        start: Bound<&Value>,
        end: Bound<&Value>,
        agg: Agg,
        column: Option<usize>,
    ) -> Result<Aggregate> {
        self.check_current(txn)?;
        let (lo, hi) = self.key_bounds(start, end)?;
        self.aggregate(txn, lo, hi, false, agg, column)
    }

    /// Aggregates over the rows an index scan between `start` and `end`
    /// covers (see [`Table::index_scan_prefix`]).
    pub fn aggregate_index(
        &self,
        txn: &Txn<'_>,
        index: &str,
        start: Bound<&[Value]>,
        end: Bound<&[Value]>,
        agg: Agg,
        column: Option<usize>,
    ) -> Result<Aggregate> {
        self.check_current(txn)?;
        let Some((lo, hi)) = self.index_bounds(index, start, end)? else {
            return self.aggregate_nothing(agg, column);
        };
        self.aggregate(txn, lo, hi, true, agg, column)
    }

    /// The aggregate of an empty range.
    fn aggregate_nothing(&self, agg: Agg, column: Option<usize>) -> Result<Aggregate> {
        self.check_aggregate(agg, column)?;
        Ok(Aggregate {
            rows: 0,
            value: match (agg, column.map(|c| self.schema.columns[c].ty)) {
                (Agg::Count, _) => Value::I64(0),
                (Agg::Sum, Some(ColumnType::F64)) => Value::F64(0.0),
                (Agg::Sum, _) => Value::I64(0),
                _ => Value::Null,
            },
        })
    }

    /// Whether `agg` can be computed over `column`: count over none, sum, min
    /// and max over an `I64` or `F64` column.
    fn check_aggregate(&self, agg: Agg, column: Option<usize>) -> Result<()> {
        match (agg, column) {
            (Agg::Count, None) => Ok(()),
            (Agg::Count, Some(_)) => Err(Error::Schema("count takes no column".into())),
            (_, None) => Err(Error::Schema(format!("{agg:?} needs a column"))),
            (_, Some(c)) => match self.schema.columns.get(c) {
                Some(Column {
                    ty: ColumnType::I64 | ColumnType::F64,
                    ..
                }) => Ok(()),
                Some(column) => Err(Error::Schema(format!(
                    "{agg:?} is over `i64` and `f64` columns; `{}` is {}",
                    column.name,
                    ty_name(column)
                ))),
                None => Err(Error::Schema(format!(
                    "table `{}` has no column {c}",
                    self.schema.name
                ))),
            },
        }
    }

    /// Folds the rows of a key range into an aggregate, one at a time and
    /// without collecting them: the entries are visited in place, a count
    /// reads no row at all, and a sum, min or max decodes one row after
    /// another. `via_index` says the entries are index entries (their value is
    /// a row key) and not rows. NULLs are skipped by sum, min and max; an
    /// `I64` sum that would overflow is an error ([`Error::TooLarge`]), never
    /// a wrapped number. `F64` values compare in `f64::total_cmp` order, like
    /// an index of them, and sum in key order.
    fn aggregate(
        &self,
        txn: &Txn<'_>,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        via_index: bool,
        agg: Agg,
        column: Option<usize>,
    ) -> Result<Aggregate> {
        self.check_aggregate(agg, column)?;
        let ty = column.map(|c| self.schema.columns[c].ty);
        let mut rows: u64 = 0;
        let mut failure: Option<Error> = None;
        let mut int_acc: Option<i64> = None;
        let mut float_acc: Option<f64> = None;
        let mut sum_i: i64 = 0;
        let mut sum_f: f64 = 0.0;
        txn.visit(
            lo.as_ref().map(Vec::as_slice),
            hi.as_ref().map(Vec::as_slice),
            false,
            |_, entry, get| {
                rows += 1;
                let Some(column) = column else { return true };
                let data = if via_index {
                    match get(entry) {
                        Some(data) => data,
                        None => {
                            failure = Some(Error::Schema(format!(
                                "an index of `{}` has an entry without a row",
                                self.schema.name
                            )));
                            return false;
                        }
                    }
                } else {
                    entry.to_vec()
                };
                let row = match self.decode_row(&data) {
                    Ok(row) => row,
                    Err(error) => {
                        failure = Some(error);
                        return false;
                    }
                };
                match (&row[column], ty) {
                    (Value::Null, _) => {}
                    (Value::I64(v), _) => match agg {
                        Agg::Sum => match sum_i.checked_add(*v) {
                            Some(total) => sum_i = total,
                            None => {
                                failure = Some(Error::TooLarge(format!(
                                    "the sum of `{}` overflows `i64`",
                                    self.schema.columns[column].name
                                )));
                                return false;
                            }
                        },
                        Agg::Min => int_acc = Some(int_acc.map_or(*v, |a| a.min(*v))),
                        Agg::Max => int_acc = Some(int_acc.map_or(*v, |a| a.max(*v))),
                        Agg::Count => {}
                    },
                    (Value::F64(v), _) => match agg {
                        Agg::Sum => sum_f += *v,
                        Agg::Min => {
                            float_acc = Some(float_acc.map_or(*v, |a| {
                                if v.total_cmp(&a).is_lt() {
                                    *v
                                } else {
                                    a
                                }
                            }))
                        }
                        Agg::Max => {
                            float_acc = Some(float_acc.map_or(*v, |a| {
                                if v.total_cmp(&a).is_gt() {
                                    *v
                                } else {
                                    a
                                }
                            }))
                        }
                        Agg::Count => {}
                    },
                    _ => {}
                }
                true
            },
        );
        if let Some(error) = failure {
            return Err(error);
        }
        let value = match (agg, ty) {
            (Agg::Count, _) => Value::I64(i64::try_from(rows).unwrap_or(i64::MAX)),
            (Agg::Sum, Some(ColumnType::F64)) => Value::F64(sum_f),
            (Agg::Sum, _) => Value::I64(sum_i),
            (_, Some(ColumnType::F64)) => float_acc.map_or(Value::Null, Value::F64),
            _ => int_acc.map_or(Value::Null, Value::I64),
        };
        Ok(Aggregate { rows, value })
    }

    /// The rows whose primary key is within the bounds, in key order.
    pub fn scan(
        &self,
        txn: &Txn<'_>,
        start: Bound<&Value>,
        end: Bound<&Value>,
    ) -> Result<Vec<Vec<Value>>> {
        self.scan_ordered(txn, start, end, ScanOrder::default())
    }

    /// [`Table::scan`] in the given order, at most `order.limit` rows.
    pub fn scan_ordered(
        &self,
        txn: &Txn<'_>,
        start: Bound<&Value>,
        end: Bound<&Value>,
        order: ScanOrder,
    ) -> Result<Vec<Vec<Value>>> {
        self.check_current(txn)?;
        let (start, end) = self.key_bounds(start, end)?;
        txn.scan_ordered(
            start.as_ref().map(Vec::as_slice),
            end.as_ref().map(Vec::as_slice),
            order.reverse,
            order.limit,
        )
        .into_iter()
        .map(|(_, v)| self.decode_row(&v))
        .collect()
    }

    /// The key range of the rows whose primary key is within the bounds.
    fn key_bounds(&self, start: Bound<&Value>, end: Bound<&Value>) -> Result<KeyBounds> {
        let map = |b: Bound<&Value>| -> Result<Bound<Vec<u8>>> {
            Ok(match b {
                Bound::Included(v) => Bound::Included(self.row_key(v)?),
                Bound::Excluded(v) => Bound::Excluded(self.row_key(v)?),
                Bound::Unbounded => Bound::Unbounded,
            })
        };
        let start = match map(start)? {
            Bound::Unbounded => Bound::Included(self.prefix.clone()),
            b => b,
        };
        let end = match map(end)? {
            Bound::Unbounded => match prefix_end(&self.prefix) {
                Some(e) => Bound::Excluded(e),
                None => Bound::Unbounded,
            },
            b => b,
        };
        Ok((start, end))
    }
}

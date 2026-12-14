//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Typed tables: `table Users { key id: i64, name: String, index by_name(name) }`
//!   declares a relational table. This module checks the declaration
//!   ([`table_diagnostics`]) and gives it its meaning by *expansion*
//!   ([`synthesize`]): real Codira source text for a struct with the table's
//!   columns and an `extend` block of typed operations, spliced onto the end
//!   of the file text before it is parsed -- the mechanism `data_derive` uses
//!   for `data` structs. The expansion goes through the same parse, name
//!   resolution, type inference and code generation as hand-written code, so
//!   every query is type-checked by the ordinary rules: a key of the wrong
//!   type, a misspelled column or index, an index value of the wrong type are
//!   errors at the call, not at run time.
//!
//! # What a declaration means
//!
//! ```text
//! table Users {
//!     key id: i64,
//!     name: String,
//!     score: f64,
//!     index by_name(name),
//! }
//! ```
//!
//! * A struct `Users { id: i64, name: String, score: f64 }`: one row.
//! * `Users.create_table(txn)`: creates the table if the transaction's
//!   database has none and checks that an existing one is exactly this one
//!   (same columns, key and indexes). Returns `0` or a `DB_ERR_*` code.
//! * `row.insert(txn)` and `row.upsert(txn)`: write the row; `0` or a
//!   `DB_ERR_*` code (`-17`, duplicate key, from `insert` of a key that
//!   exists).
//! * `Users.get(txn, id)`: the row with that key, or `nil`.
//! * `Users.delete(txn, id)`: `1` if the row existed, `0` if not, or a
//!   `DB_ERR_*` code.
//! * `Users.all(txn)` and `Users.between(txn, lo, hi)`: rows in key order
//!   (`between` is inclusive at both ends).
//! * For each `index by_name(name)`: `Users.by_name(txn, value)`, the rows
//!   with that value, and `Users.by_name_between(txn, lo, hi)`, the rows with
//!   a value in `lo..=hi`, ordered by value and then by key.
//!
//! `txn` is a transaction handle of `std.db.db` (`db_begin`): the table
//! operations read and write through the same snapshot-isolated transaction
//! as every other key, commit and abort with it, and conflict like it.
//! Reads (`get`, `all`, `between` and the index queries) print a message and
//! panic when the transaction handle is bad or the stored table is not the
//! declared one: those are bugs in the program, not data. Writes return the
//! code.
//!
//! # Column types
//!
//! `i64`, `f64`, `bool` and `String` (stored as text). A column of any other
//! type is an error naming the types that work. The key is a single column,
//! `i64`, `bool` or `String`; a float cannot be one (it has no equality to
//! look a row up by). An index is on one column other than the key.
//! Floats in an index order by `f64::total_cmp`.
//!
//! # What is not here
//!
//! No composite indexes, no joins, no migrations (the
//! engine has an add-column migration; a declaration does not expose it, so
//! a changed declaration is a schema mismatch), no indexes added to an
//! existing table, no query language beyond the methods above, and text
//! crosses to the runtime a byte at a time (correct, not fast).
//!
//! # Names
//!
//! The expansion declares the struct named like the table, and, privately,
//! helper functions and `extern` declarations whose names start with
//! `__dbt_` or `codira_dbt_`; it declares `str_data` and `str_len` as
//! intrinsics unless the file already declares them. Column and index names
//! may not be one of the generated method names (`create_table`, `insert`,
//! `upsert`, `get`, `delete`, `all`, `between`) or `self`.

use codira_hir_input::FileId;
use codira_syntax::{
    ast::{self, AstNode, ModuleItemOwner, NameOwner, TypeAscriptionOwner, VisibilityOwner},
    SourceFile, SyntaxNodePtr,
};

use crate::{diagnostics::InvalidTable, DiagnosticSink, HirDatabase};

/// The Codira types a column can have, and how each reaches the runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColumnTy {
    I64,
    F64,
    Bool,
    Text,
}

impl ColumnTy {
    fn from_text(text: &str) -> Option<ColumnTy> {
        Some(match text {
            "i64" => ColumnTy::I64,
            "f64" => ColumnTy::F64,
            "bool" => ColumnTy::Bool,
            "String" => ColumnTy::Text,
            _ => return None,
        })
    }

    /// The type as written in Codira.
    fn codira(self) -> &'static str {
        match self {
            ColumnTy::I64 => "i64",
            ColumnTy::F64 => "f64",
            ColumnTy::Bool => "bool",
            ColumnTy::Text => "String",
        }
    }

    /// The type's letter in a schema descriptor.
    fn tag(self) -> char {
        match self {
            ColumnTy::I64 => 'i',
            ColumnTy::F64 => 'f',
            ColumnTy::Bool => 'b',
            ColumnTy::Text => 't',
        }
    }

    /// `value` of this type, stored in column `col` of the row `row`.
    fn set(self, row: &str, col: usize, value: &str) -> String {
        match self {
            ColumnTy::I64 => format!("codira_dbt_row_set_i64({row}, {col}, {value});"),
            ColumnTy::F64 => format!("codira_dbt_row_set_f64({row}, {col}, {value});"),
            ColumnTy::Bool => format!(
                "codira_dbt_row_set_bool({row}, {col}, if {value} {{ 1 }} else {{ 0 }});"
            ),
            ColumnTy::Text => format!("__dbt_text_set({row}, {col}, {value});"),
        }
    }

    /// An expression reading column `col` of the row `row`.
    fn get(self, row: &str, col: usize) -> String {
        match self {
            ColumnTy::I64 => format!("codira_dbt_row_i64({row}, {col})"),
            ColumnTy::F64 => format!("codira_dbt_row_f64({row}, {col})"),
            ColumnTy::Bool => format!("(codira_dbt_row_bool({row}, {col}) != 0)"),
            ColumnTy::Text => format!("__dbt_text_get({row}, {col})"),
        }
    }
}

/// Method names the expansion generates on the row type.
const RESERVED: &[&str] = &[
    "create_table",
    "insert",
    "upsert",
    "get",
    "delete",
    "all",
    "between",
    "self",
];

#[derive(Debug)]
struct Column {
    name: String,
    ty: ColumnTy,
    /// Written `T?`: the column may be NULL (`nil`).
    nullable: bool,
}

#[derive(Debug)]
struct Index {
    name: String,
    column: usize,
}

/// A table declaration that passed every check.
#[derive(Debug)]
struct Table {
    name: String,
    visibility: &'static str,
    columns: Vec<Column>,
    /// The key columns, in the order they are declared.
    keys: Vec<usize>,
    indexes: Vec<Index>,
}

/// What reading one `table` declaration found: the table when it is valid,
/// and a message with a site for everything wrong with it.
struct Parsed {
    table: Option<Table>,
    problems: Vec<(SyntaxNodePtr, String)>,
}

fn parse_table(def: &ast::TableDef) -> Parsed {
    let mut problems: Vec<(SyntaxNodePtr, String)> = Vec::new();
    let mut problem = |node: &dyn Fn() -> SyntaxNodePtr, message: String| {
        problems.push((node(), message));
    };
    // A problem with the table as a whole is shown at its name.
    let name_node = def.name();
    let table_site = || match &name_node {
        Some(n) => SyntaxNodePtr::new(n.syntax()),
        None => SyntaxNodePtr::new(def.syntax()),
    };
    let Some(name) = def.name().map(|n| n.text().to_string()) else {
        return Parsed {
            table: None,
            problems,
        };
    };
    let visibility = def
        .visibility()
        .is_some_and(|v| v.syntax().text().to_string().trim() == "public");

    let mut columns: Vec<Column> = Vec::new();
    let mut keys: Vec<usize> = Vec::new();
    let mut raw_indexes: Vec<(String, String, SyntaxNodePtr)> = Vec::new();
    if let Some(list) = def.table_item_list() {
        for item in list.items() {
            match item.kind() {
                ast::TableItemKind::TableColumn(column) => {
                    let site = || SyntaxNodePtr::new(column.syntax());
                    let Some(cname) = column.name().map(|n| n.text().to_string()) else {
                        continue;
                    };
                    if RESERVED.contains(&cname.as_str()) {
                        problem(
                            &site,
                            format!(
                                "`{cname}` cannot be a column of `{name}`: it is the name of a \
                                 method the table declares (`{}`)",
                                RESERVED[..RESERVED.len() - 1].join("`, `")
                            ),
                        );
                    }
                    if columns.iter().any(|c| c.name == cname) {
                        problem(
                            &site,
                            format!("table `{name}` has two columns called `{cname}`"),
                        );
                        continue;
                    }
                    let ty_text = column
                        .ascribed_type()
                        .map(|t| t.syntax().text().to_string().trim().to_string())
                        .unwrap_or_default();
                    let (base_text, nullable) = match ty_text.strip_suffix('?') {
                        Some(base) => (base.trim().to_string(), true),
                        None => (ty_text.clone(), false),
                    };
                    let Some(ty) = ColumnTy::from_text(&base_text) else {
                        problem(
                            &site,
                            format!(
                                "column `{cname}` of table `{name}` has type `{ty_text}`, which a \
                                 column cannot have: the column types are `i64`, `f64`, `bool` \
                                 and `String`, each also as an optional (`String?`) for a column \
                                 that may be NULL"
                            ),
                        );
                        continue;
                    };
                    if column.is_key() {
                        keys.push(columns.len());
                    }
                    columns.push(Column {
                        name: cname,
                        ty,
                        nullable,
                    });
                }
                ast::TableItemKind::TableIndex(index) => {
                    let (Some(iname), Some(column)) = (
                        index.name().map(|n| n.text().to_string()),
                        index.column().map(|c| c.syntax().text().to_string()),
                    ) else {
                        continue;
                    };
                    raw_indexes.push((iname, column, SyntaxNodePtr::new(index.syntax())));
                }
            }
        }
    }

    if columns.is_empty() {
        problem(
            &table_site,
            format!("table `{name}` has no columns"),
        );
    }
    if keys.is_empty() && !columns.is_empty() {
        problem(
            &table_site,
            format!(
                "table `{name}` has no primary key: write `key` before the column that identifies \
                 a row, e.g. `key id: i64` (several `key` columns make a composite key)"
            ),
        );
    }
    if keys.len() > 16 {
        problem(
            &table_site,
            format!("table `{name}` has {} `key` columns; a key has at most 16", keys.len()),
        );
    }
    for &key in &keys {
        let column = &columns[key];
        if column.ty == ColumnTy::F64 {
            problem(
                &table_site,
                format!(
                    "the key `{}` of table `{name}` is an `f64`, which cannot be a key: use \
                     `i64`, `bool` or `String`",
                    column.name
                ),
            );
        }
        if column.nullable {
            problem(
                &table_site,
                format!(
                    "the key `{}` of table `{name}` is optional, but a key is never NULL",
                    column.name
                ),
            );
        }
    }

    let mut indexes: Vec<Index> = Vec::new();
    for (iname, column, site) in raw_indexes {
        let here = || site.clone();
        if RESERVED.contains(&iname.as_str()) {
            problem(
                &here,
                format!("`{iname}` cannot be an index of `{name}`: it is a method the table declares"),
            );
        }
        if indexes.iter().any(|i| i.name == iname) {
            problem(&here, format!("table `{name}` has two indexes called `{iname}`"));
            continue;
        }
        if columns.iter().any(|c| c.name == iname) {
            // A column is a field and an index is a method, which Codira
            // allows, but a reader would not.
            problem(
                &here,
                format!("the index `{iname}` of table `{name}` has the name of a column"),
            );
        }
        let Some(position) = columns.iter().position(|c| c.name == column) else {
            problem(
                &here,
                format!("index `{iname}` is on `{column}`, which is not a column of table `{name}`"),
            );
            continue;
        };
        if keys.contains(&position) {
            problem(
                &here,
                format!(
                    "index `{iname}` is on the key column `{column}`, which is already ordered: \
                     `between` (or `with_..` for a composite key) finds rows by key"
                ),
            );
            continue;
        }
        indexes.push(Index {
            name: iname,
            column: position,
        });
    }

    let table = problems.is_empty().then(|| Table {
        name,
        visibility: if visibility { "public " } else { "" },
        columns,
        keys,
        indexes,
    });
    Parsed { table, problems }
}

fn tables_of(file: &SourceFile) -> Vec<Parsed> {
    file.items()
        .filter_map(|item| match item.kind() {
            ast::ModuleItemKind::TableDef(def) => Some(parse_table(&def)),
            _ => None,
        })
        .collect()
}

/// Pushes a diagnostic for everything wrong with a `table` declaration of
/// `file_id`.
pub(crate) fn table_diagnostics(db: &dyn HirDatabase, file_id: FileId, sink: &mut DiagnosticSink<'_>) {
    for parsed in tables_of(&db.parse(file_id).tree()) {
        for (site, message) in parsed.problems {
            sink.push(InvalidTable {
                file: file_id,
                site,
                message,
            });
        }
    }
}

/// The source text a file's valid `table` declarations expand to, to be
/// appended to the file's own text; `None` when it has none.
pub(crate) fn synthesize(text: &str) -> Option<String> {
    if !text.contains("table") {
        return None;
    }
    let file = SourceFile::parse(text).tree();
    let tables: Vec<Table> = tables_of(&file)
        .into_iter()
        .filter_map(|parsed| parsed.table)
        .collect();
    if tables.is_empty() {
        return None;
    }
    let mut out = String::new();
    out.push_str(&prelude(text));
    for table in &tables {
        expand(table, &mut out);
    }
    Some(out)
}

/// The private declarations every expansion in a file shares. The file's own
/// `str_data` and `str_len` are used when it has them.
fn prelude(text: &str) -> String {
    let mut out = String::from(
        "\nextern \"C\" {\n\
         \x20   func codira_dbt_row_new(columns: i64) -> i64;\n\
         \x20   func codira_dbt_row_free(row: i64) -> i32;\n\
         \x20   func codira_dbt_row_set_i64(row: i64, column: i64, value: i64) -> i32;\n\
         \x20   func codira_dbt_row_set_f64(row: i64, column: i64, value: f64) -> i32;\n\
         \x20   func codira_dbt_row_set_bool(row: i64, column: i64, value: i32) -> i32;\n\
         \x20   func codira_dbt_row_set_text(row: i64, column: i64) -> i32;\n\
         \x20   func codira_dbt_row_text_push(row: i64, column: i64, byte: i32) -> i32;\n\
         \x20   func codira_dbt_row_set_null(row: i64, column: i64) -> i32;\n\
         \x20   func codira_dbt_row_is_null(row: i64, column: i64) -> i32;\n\
         \x20   func codira_dbt_prefix(txn: i64, schema_addr: usize, schema_len: usize, prefix: i64) -> i64;\n\
         \x20   func codira_dbt_row_i64(row: i64, column: i64) -> i64;\n\
         \x20   func codira_dbt_row_f64(row: i64, column: i64) -> f64;\n\
         \x20   func codira_dbt_row_bool(row: i64, column: i64) -> i32;\n\
         \x20   func codira_dbt_row_text_len(row: i64, column: i64) -> i64;\n\
         \x20   func codira_dbt_row_text_byte(row: i64, column: i64, index: i64) -> i32;\n\
         \x20   func codira_dbt_ensure(txn: i64, schema_addr: usize, schema_len: usize) -> i32;\n\
         \x20   func codira_dbt_insert(txn: i64, schema_addr: usize, schema_len: usize, row: i64) -> i32;\n\
         \x20   func codira_dbt_upsert(txn: i64, schema_addr: usize, schema_len: usize, row: i64) -> i32;\n\
         \x20   func codira_dbt_get(txn: i64, schema_addr: usize, schema_len: usize, key: i64) -> i64;\n\
         \x20   func codira_dbt_delete(txn: i64, schema_addr: usize, schema_len: usize, key: i64) -> i32;\n\
         \x20   func codira_dbt_query(txn: i64, schema_addr: usize, schema_len: usize, index_addr: usize, index_len: usize, lo: i64, hi: i64, flags: i32) -> i64;\n\
         \x20   func codira_dbt_rows_len(rows: i64) -> i64;\n\
         \x20   func codira_dbt_rows_row(rows: i64, index: i64) -> i64;\n\
         \x20   func codira_dbt_rows_free(rows: i64) -> i32;\n\
         }\n",
    );
    if !(text.contains("func str_data") && text.contains("func str_len")) {
        out.push_str(
            "extern \"codira-intrinsic\" {\n\
             \x20   func str_data(s: str) -> usize;\n\
             \x20   func str_len(s: str) -> usize;\n\
             }\n",
        );
    }
    out.push_str(
        "func __dbt_text_set(row: i64, column: i64, text: String) {\n\
         \x20   codira_dbt_row_set_text(row, column);\n\
         \x20   let bytes = text.bytes();\n\
         \x20   var i: usize = 0;\n\
         \x20   while i < bytes.len() {\n\
         \x20       codira_dbt_row_text_push(row, column, bytes[i] as i32);\n\
         \x20       i += 1;\n\
         \x20   }\n\
         }\n\
         func __dbt_text_get(row: i64, column: i64) -> String {\n\
         \x20   let n = codira_dbt_row_text_len(row, column) as usize;\n\
         \x20   var bytes = array_filled(0 as u8, n);\n\
         \x20   var i: usize = 0;\n\
         \x20   while i < n {\n\
         \x20       bytes[i] = codira_dbt_row_text_byte(row, column, i as i64) as u8;\n\
         \x20       i += 1;\n\
         \x20   }\n\
         \x20   string_take_utf8(bytes)!\n\
         }\n\
         func __dbt_check(code: i64, what: str) {\n\
         \x20   if code < 0 {\n\
         \x20       println(what);\n\
         \x20       let nothing: i64? = nil;\n\
         \x20       nothing!;\n\
         \x20   }\n\
         }\n",
    );
    out
}

/// A string literal in Codira source holding `text`.
fn literal(text: &str) -> String {
    format!("\"{text}\"")
}

fn expand(t: &Table, out: &mut String) {
    use std::fmt::Write;
    let name = &t.name;
    let vis = t.visibility;
    let key_columns: Vec<&Column> = t.keys.iter().map(|&k| &t.columns[k]).collect();
    let descriptor = {
        let columns: Vec<String> = t
            .columns
            .iter()
            .map(|c| {
                let tag = c.ty.tag();
                format!(
                    "{}:{}",
                    c.name,
                    if c.nullable { tag.to_ascii_uppercase() } else { tag }
                )
            })
            .collect();
        let keys: Vec<&str> = key_columns.iter().map(|c| c.name.as_str()).collect();
        let indexes: Vec<String> = t
            .indexes
            .iter()
            .map(|i| format!("{}:{}", i.name, t.columns[i.column].name))
            .collect();
        format!("{name};{};{};{}", columns.join(","), keys.join(","), indexes.join(","))
    };
    // A column's type as written in Codira, and a parameter of that type.
    let written = |c: &Column| -> String {
        format!("{}{}", c.ty.codira(), if c.nullable { "?" } else { "" })
    };

    // The row type.
    let fields: Vec<String> = t
        .columns
        .iter()
        .map(|c| format!("{}: {}", c.name, written(c)))
        .collect();
    let _ = writeln!(out, "\n{vis}struct {name} {{ {} }}", fields.join(", "));

    // Helpers: the descriptor, packing and unpacking, a row set's rows.
    let _ = writeln!(
        out,
        "func __dbt_{name}_schema() -> str {{ {} }}",
        literal(&descriptor)
    );
    let _ = writeln!(out, "func __dbt_{name}_pack(row: {name}) -> i64 {{");
    let _ = writeln!(out, "    let hnd = codira_dbt_row_new({});", t.columns.len());
    for (i, c) in t.columns.iter().enumerate() {
        if c.nullable {
            let _ = writeln!(
                out,
                "    if row.{0} == nil {{ codira_dbt_row_set_null(hnd, {i}); }} else {{ {1} }}",
                c.name,
                c.ty.set("hnd", i, &format!("row.{}!", c.name))
            );
        } else {
            let _ = writeln!(out, "    {}", c.ty.set("hnd", i, &format!("row.{}", c.name)));
        }
    }
    let _ = writeln!(out, "    hnd\n}}");
    let _ = writeln!(out, "func __dbt_{name}_unpack(hnd: i64) -> {name} {{");
    for (i, c) in t.columns.iter().enumerate().filter(|(_, c)| c.nullable) {
        let _ = writeln!(out, "    var __v{i}: {} = nil;", written(c));
        let _ = writeln!(
            out,
            "    if codira_dbt_row_is_null(hnd, {i}) == 0 {{ __v{i} = {}; }}",
            c.ty.get("hnd", i)
        );
    }
    let values: Vec<String> = t
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if c.nullable {
                format!("{}: __v{i}", c.name)
            } else {
                format!("{}: {}", c.name, c.ty.get("hnd", i))
            }
        })
        .collect();
    let _ = writeln!(out, "    {name} {{ {} }}\n}}", values.join(", "));
    let _ = writeln!(out, "func __dbt_{name}_collect(rows: i64) -> [{name}] {{");
    let _ = writeln!(out, "    __dbt_check(rows, {});", literal(&format!("table `{name}`: the query failed (a bad transaction, or the stored table is not the declared one)")));
    let _ = writeln!(out, "    var items: [{name}] = [];");
    let _ = writeln!(out, "    let n = codira_dbt_rows_len(rows);");
    let _ = writeln!(out, "    var i: i64 = 0;");
    let _ = writeln!(out, "    while i < n {{");
    let _ = writeln!(out, "        let hnd = codira_dbt_rows_row(rows, i);");
    let _ = writeln!(out, "        items.push(__dbt_{name}_unpack(hnd));");
    let _ = writeln!(out, "        codira_dbt_row_free(hnd);");
    let _ = writeln!(out, "        i += 1;");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "    codira_dbt_rows_free(rows);");
    let _ = writeln!(out, "    items\n}}");
    let _ = writeln!(
        out,
        "func __dbt_{name}_query(txn: i64, index: str, lo: i64, hi: i64, flags: i32) -> [{name}] {{"
    );
    let _ = writeln!(out, "    let schema = __dbt_{name}_schema();");
    let _ = writeln!(
        out,
        "    let rows = codira_dbt_query(txn, str_data(schema), str_len(schema), str_data(index), str_len(index), lo, hi, flags);"
    );
    let _ = writeln!(out, "    let result = __dbt_{name}_collect(rows);");
    let _ = writeln!(out, "    if lo != 0 {{ codira_dbt_row_free(lo); }}");
    let _ = writeln!(out, "    if hi != 0 {{ codira_dbt_row_free(hi); }}");
    let _ = writeln!(out, "    result\n}}");
    let _ = writeln!(out, "func __dbt_{name}_prefix(txn: i64, prefix: i64) -> [{name}] {{");
    let _ = writeln!(out, "    let schema = __dbt_{name}_schema();");
    let _ = writeln!(
        out,
        "    let rows = codira_dbt_prefix(txn, str_data(schema), str_len(schema), prefix);"
    );
    let _ = writeln!(out, "    let result = __dbt_{name}_collect(rows);");
    let _ = writeln!(out, "    if prefix != 0 {{ codira_dbt_row_free(prefix); }}");
    let _ = writeln!(out, "    result\n}}");

    // A row of the first `n` key columns, for a key or a key prefix.
    for n in 1..=key_columns.len() {
        let params: Vec<String> = key_columns[..n]
            .iter()
            .map(|c| format!("{}: {}", c.name, c.ty.codira()))
            .collect();
        let _ = writeln!(out, "func __dbt_{name}_key{n}({}) -> i64 {{", params.join(", "));
        let _ = writeln!(out, "    let hnd = codira_dbt_row_new({n});");
        for (i, c) in key_columns[..n].iter().enumerate() {
            let _ = writeln!(out, "    {}", c.ty.set("hnd", i, &c.name));
        }
        let _ = writeln!(out, "    hnd\n}}");
    }
    // A one-column row holding an index bound (`nil` is NULL).
    for index in &t.indexes {
        let c = &t.columns[index.column];
        let _ = writeln!(
            out,
            "func __dbt_{name}_bound_{}(v: {}) -> i64 {{",
            c.name,
            written(c)
        );
        let _ = writeln!(out, "    let hnd = codira_dbt_row_new(1);");
        if c.nullable {
            let _ = writeln!(
                out,
                "    if v == nil {{ codira_dbt_row_set_null(hnd, 0); }} else {{ {} }}",
                c.ty.set("hnd", 0, "v!")
            );
        } else {
            let _ = writeln!(out, "    {}", c.ty.set("hnd", 0, "v"));
        }
        let _ = writeln!(out, "    hnd\n}}");
    }

    // The operations.
    let _ = writeln!(out, "extend {name} {{");
    let schema = format!("let schema = __dbt_{name}_schema();");
    let sd = "str_data(schema), str_len(schema)";
    let n_keys = key_columns.len();
    let key_params: Vec<String> = key_columns
        .iter()
        .map(|c| format!("{}: {}", c.name, c.ty.codira()))
        .collect();
    let key_args: Vec<&str> = key_columns.iter().map(|c| c.name.as_str()).collect();
    let _ = writeln!(out, "    {vis}func create_table(txn: i64) -> i64 {{");
    let _ = writeln!(out, "        {schema}");
    let _ = writeln!(out, "        codira_dbt_ensure(txn, {sd}) as i64\n    }}");
    for (method, call) in [("insert", "codira_dbt_insert"), ("upsert", "codira_dbt_upsert")] {
        let _ = writeln!(out, "    {vis}func {method}(self, txn: i64) -> i64 {{");
        let _ = writeln!(out, "        {schema}");
        let _ = writeln!(out, "        let hnd = __dbt_{name}_pack(self);");
        let _ = writeln!(out, "        let code = {call}(txn, {sd}, hnd) as i64;");
        let _ = writeln!(out, "        codira_dbt_row_free(hnd);");
        let _ = writeln!(out, "        code\n    }}");
    }
    let _ = writeln!(out, "    {vis}func get(txn: i64, {}) -> {name}? {{", key_params.join(", "));
    let _ = writeln!(out, "        {schema}");
    let _ = writeln!(out, "        let key = __dbt_{name}_key{n_keys}({});", key_args.join(", "));
    let _ = writeln!(out, "        let hnd = codira_dbt_get(txn, {sd}, key);");
    let _ = writeln!(out, "        codira_dbt_row_free(key);");
    let _ = writeln!(out, "        if hnd == -2 {{ return nil; }}");
    let _ = writeln!(out, "        __dbt_check(hnd, {});", literal(&format!("table `{name}`: get failed (a bad transaction, or the stored table is not the declared one)")));
    let _ = writeln!(out, "        let row = __dbt_{name}_unpack(hnd);");
    let _ = writeln!(out, "        codira_dbt_row_free(hnd);");
    let _ = writeln!(out, "        row\n    }}");
    let _ = writeln!(out, "    {vis}func delete(txn: i64, {}) -> i64 {{", key_params.join(", "));
    let _ = writeln!(out, "        {schema}");
    let _ = writeln!(out, "        let key = __dbt_{name}_key{n_keys}({});", key_args.join(", "));
    let _ = writeln!(out, "        let code = codira_dbt_delete(txn, {sd}, key) as i64;");
    let _ = writeln!(out, "        codira_dbt_row_free(key);");
    let _ = writeln!(out, "        code\n    }}");
    let _ = writeln!(out, "    {vis}func all(txn: i64) -> [{name}] {{");
    let _ = writeln!(out, "        __dbt_{name}_prefix(txn, 0)\n    }}");
    if n_keys == 1 {
        let c = key_columns[0];
        let ty = c.ty.codira();
        let _ = writeln!(
            out,
            "    {vis}func between(txn: i64, lo: {ty}, hi: {ty}) -> [{name}] {{"
        );
        let _ = writeln!(
            out,
            "        __dbt_{name}_query(txn, \"\", __dbt_{name}_key1(lo), __dbt_{name}_key1(hi), 5)\n    }}"
        );
    } else {
        // `with_a(txn, a)`, `with_a_b(txn, a, b)`, ..: the rows whose first
        // key columns are these.
        for n in 1..n_keys {
            let params: Vec<String> = key_columns[..n]
                .iter()
                .map(|c| format!("{}: {}", c.name, c.ty.codira()))
                .collect();
            let args: Vec<&str> = key_columns[..n].iter().map(|c| c.name.as_str()).collect();
            let names: Vec<&str> = args.clone();
            let _ = writeln!(
                out,
                "    {vis}func with_{}(txn: i64, {}) -> [{name}] {{",
                names.join("_"),
                params.join(", ")
            );
            let _ = writeln!(
                out,
                "        __dbt_{name}_prefix(txn, __dbt_{name}_key{n}({}))\n    }}",
                args.join(", ")
            );
        }
    }
    for index in &t.indexes {
        let column = &t.columns[index.column];
        let ty = written(column);
        let iname = &index.name;
        let bound = format!("__dbt_{name}_bound_{}", column.name);
        let _ = writeln!(out, "    {vis}func {iname}(txn: i64, value: {ty}) -> [{name}] {{");
        let _ = writeln!(
            out,
            "        __dbt_{name}_query(txn, {}, {bound}(value), {bound}(value), 5)\n    }}",
            literal(iname)
        );
        let _ = writeln!(
            out,
            "    {vis}func {iname}_between(txn: i64, lo: {ty}, hi: {ty}) -> [{name}] {{"
        );
        let _ = writeln!(
            out,
            "        __dbt_{name}_query(txn, {}, {bound}(lo), {bound}(hi), 5)\n    }}",
            literal(iname)
        );
    }
    let _ = writeln!(out, "}}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_without_tables_expands_to_nothing() {
        assert_eq!(synthesize("struct Table { x: i64 }"), None);
        assert_eq!(synthesize("func table(table: i64) -> i64 { table }"), None);
    }

    #[test]
    fn a_valid_table_expands_and_the_expansion_parses() {
        let text = "public table Users { key id: i64, name: String, ok: bool, index by_name(name) }";
        let expansion = synthesize(text).unwrap();
        let combined = format!("{text}{expansion}");
        let parse = SourceFile::parse(&combined);
        let shown: Vec<String> = parse
            .errors()
            .iter()
            .take(4)
            .map(|e| {
                let at = match e.location() {
                    codira_syntax::Location::Offset(o) => usize::from(o),
                    _ => 0,
                };
                format!("{e}: ..{}<HERE>{}..", &combined[at.saturating_sub(60)..at], &combined[at..(at + 40).min(combined.len())])
            })
            .collect();
        assert!(parse.errors().is_empty(), "{shown:#?}");
        assert!(expansion.contains("public struct Users { id: i64, name: String, ok: bool }"));
        assert!(expansion.contains("\"Users;id:i,name:t,ok:b;id;by_name:name\""));
        assert!(expansion.contains("func by_name_between(txn: i64, lo: String, hi: String)"));
    }

    fn problems(text: &str) -> Vec<String> {
        tables_of(&SourceFile::parse(text).tree())
            .into_iter()
            .flat_map(|p| p.problems.into_iter().map(|(_, m)| m))
            .collect()
    }

    #[test]
    fn every_misuse_of_a_declaration_is_named() {
        for (text, needle) in [
            ("table T { id: i64 }", "no primary key"),
            ("table T { key a: i64?, b: i64 }", "is optional, but a key is never NULL"),
            ("table T { key a: i64, key b: f64 }", "is an `f64`, which cannot be a key"),
            ("table T { key a: i64, b: u8? }", "has type `u8?`"),
            ("table T { key a: i64, b: i64?, index i(a) }", "is on the key column `a`"),
            ("table T { key a: f64 }", "is an `f64`, which cannot be a key"),
            ("table T { key a: i64, b: u8 }", "has type `u8`"),
            ("table T { key a: i64, b: [i64] }", "has type `[i64]`"),
            ("table T { key a: i64, a: bool }", "two columns called `a`"),
            ("table T { }", "has no columns"),
            ("table T { key a: i64, b: i64, index i(c) }", "`c`, which is not a column"),
            ("table T { key a: i64, b: i64, index i(a) }", "on the key column `a`"),
            ("table T { key a: i64, b: i64, index i(b), index i(b) }", "two indexes called `i`"),
            ("table T { key get: i64 }", "name of a method the table declares"),
            ("table T { key a: i64, b: i64, index insert(b) }", "is a method the table declares"),
        ] {
            let found = problems(text);
            assert!(
                found.iter().any(|m| m.contains(needle)),
                "{text}: wanted `{needle}`, got {found:?}"
            );
        }
        assert_eq!(problems("table T { key a: i64, b: String, index i(b) }"), Vec::<String>::new());
        assert_eq!(
            problems("table T { key a: i64, key b: String, c: f64?, index i(c) }"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_invalid_table_expands_to_nothing() {
        assert_eq!(synthesize("table T { id: i64 }"), None);
    }

    use crate::utils::tests::diagnostics;

    const USERS: &str = "
    public table Users {
        key id: i64,
        name: String,
        score: f64,
        active: bool,
        index by_name(name),
        index by_score(score),
    }
    ";

    #[test]
    fn the_expansion_type_checks() {
        assert_eq!(diagnostics(USERS), "");
        // Every operation, used as a program would.
        let uses = format!(
            "{USERS}
    func demo(txn: i64) -> i64 {{
        let made = Users.create_table(txn);
        let row = Users {{ id: 1, name: \"ann\", score: 1.5, active: true }};
        let wrote = row.insert(txn) + row.upsert(txn);
        let found: Users? = Users.get(txn, 1);
        let gone = Users.delete(txn, 1);
        let all: [Users] = Users.all(txn);
        let some: [Users] = Users.between(txn, 0, 10);
        let named: [Users] = Users.by_name(txn, \"ann\");
        let scored: [Users] = Users.by_score_between(txn, 0.0, 2.0);
        made + wrote + gone + all.len() as i64 + some.len() as i64 + named.len() as i64 + scored.len() as i64
    }}"
        );
        assert_eq!(diagnostics(&uses), "");
    }

    const EVENTS: &str = "
    table Events {
        key day: i64,
        key who: String,
        note: String?,
        weight: f64?,
        index by_note(note),
    }
    ";

    #[test]
    fn composite_keys_and_nullable_columns_type_check() {
        assert_eq!(diagnostics(EVENTS), "");
        let uses = format!(
            "{EVENTS}
    func demo(txn: i64) -> i64 {{
        let row = Events {{ day: 1, who: \"ann\", note: nil, weight: 1.5 }};
        let wrote = row.insert(txn);
        let found: Events? = Events.get(txn, 1, \"ann\");
        let gone = Events.delete(txn, 1, \"ann\");
        let all: [Events] = Events.all(txn);
        let one_day: [Events] = Events.with_day(txn, 1);
        // A `str` literal does not convert to an optional `String`: bind it.
        let x: String = \"x\";
        let nulls: [Events] = Events.by_note(txn, nil);
        let some: [Events] = Events.by_note(txn, x);
        let ranged: [Events] = Events.by_note_between(txn, nil, x);
        let n: String? = row.note;
        wrote + gone + all.len() as i64 + one_day.len() as i64 + nulls.len() as i64 + some.len() as i64 + ranged.len() as i64
    }}"
        );
        assert_eq!(diagnostics(&uses), "");
        let wrong = |body: &str| diagnostics(&format!("{EVENTS}\nfunc demo(txn: i64) {{ {body} }}"));
        // The whole key, in order and of the right types.
        assert_ne!(wrong("let r = Events.get(txn, 1);"), "");
        assert_ne!(wrong("let r = Events.get(txn, \"ann\", 1);"), "");
        // `between` is for a single key; a composite key has `with_..`.
        assert_ne!(wrong("let r = Events.between(txn, 1, 2);"), "");
        assert_ne!(wrong("let r = Events.with_day_who(txn, 1, \"a\");"), "");
        // A nullable field is an optional: it cannot be used as a plain value.
        assert_ne!(wrong("let r = Events { day: 1, who: \"a\", note: 3, weight: nil }; let s: String = r.note;"), "");
        // A missing nullable field is still a missing field.
        assert_ne!(wrong("let r = Events { day: 1, who: \"a\", note: nil };"), "");
    }

    #[test]
    fn queries_are_type_checked_at_the_call() {
        let wrong = |body: &str| diagnostics(&format!("{USERS}\nfunc demo(txn: i64) {{ {body} }}"));
        // A key of the wrong type.
        assert!(wrong("let r = Users.get(txn, \"one\");").contains("mismatched"), "{}", wrong("let r = Users.get(txn, \"one\");"));
        // An index value of the wrong type.
        assert_ne!(wrong("let r = Users.by_name(txn, 3);"), "");
        assert_ne!(wrong("let r = Users.by_score(txn, \"x\");"), "");
        // An index or a method that does not exist.
        assert_ne!(wrong("let r = Users.by_age(txn, 3);"), "");
        // A row with a column of the wrong type, a missing column.
        assert_ne!(wrong("let r = Users { id: 1, name: 2, score: 1.0, active: true };"), "");
        assert_ne!(wrong("let r = Users { id: 1, name: \"a\" };"), "");
        // The result is a row, not a count.
        assert_ne!(wrong("let n: i64 = Users.get(txn, 1);"), "");
    }

    #[test]
    fn a_misused_declaration_is_a_diagnostic_at_the_declaration() {
        let d = diagnostics("table T { id: i64 }");
        assert!(d.contains("table `T` has no primary key"), "{d}");
        let d = diagnostics("table T { key id: i64, name: Vec3, index n(nam) }");
        assert!(d.contains("has type `Vec3`") && d.contains("`nam`, which is not a column"), "{d}");
    }
}

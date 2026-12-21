//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Typed tables: `table Users { key id: i64, name: String, index
//!   by_name(name) }` declares a relational table. This module checks the
//!   declaration ([`table_diagnostics`]) and gives it its meaning by
//!   *expansion* ([`synthesize`]): real Codira source text for a struct with
//!   the table's columns and an `extend` block of typed operations, spliced
//!   onto the end of the file text before it is parsed -- the mechanism
//!   `data_derive` uses for `data` structs. The expansion goes through the same
//!   parse, name resolution, type inference and code generation as hand-written
//!   code, so every query is type-checked by the ordinary rules: a key of the
//!   wrong type, a misspelled column or index, an index value of the wrong type
//!   are errors at the call, not at run time.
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
//! * `Users.create_table(txn)`: creates the table if the transaction's database
//!   has none and checks that an existing one is exactly this one (same
//!   columns, key and indexes). Returns `0` or a `DB_ERR_*` code.
//! * `row.insert(txn)` and `row.upsert(txn)`: write the row; `0` or a
//!   `DB_ERR_*` code (`-17`, duplicate key, from `insert` of a key that
//!   exists).
//! * `Users.get(txn, id)`: the row with that key, or `nil`.
//! * `Users.delete(txn, id)`: `1` if the row existed, `0` if not, or a
//!   `DB_ERR_*` code.
//! * `Users.all(txn)` and `Users.between(txn, lo, hi)`: rows in key order
//!   (`between` is inclusive at both ends).
//! * For each `index by_name(name)`: `Users.by_name(txn, value)`, the rows with
//!   that value, and `Users.by_name_between(txn, lo, hi)`, the rows with a
//!   value in `lo..=hi`, ordered by value and then by key.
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
    SourceFile, SyntaxKind, SyntaxNodePtr,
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
            ColumnTy::Bool => {
                format!("codira_dbt_row_set_bool({row}, {col}, if {value} {{ 1 }} else {{ 0 }});")
            }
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
    "all_ordered",
    "between_ordered",
    "schema_version",
    "self",
];

#[derive(Debug)]
struct Column {
    name: String,
    ty: ColumnTy,
    /// Written `T?`: the column may be NULL (`nil`).
    nullable: bool,
    /// Written `default <literal>`: what rows stored before the column
    /// existed read as, in the schema descriptor's encoding.
    default: Option<String>,
}

/// The descriptor encoding of the `default` clause `def` of a column of type
/// `ty`, or what is wrong with it.
fn default_text(def: &ast::TableDefault, ty: ColumnTy) -> Result<String, String> {
    let negative = def
        .syntax()
        .children_with_tokens()
        .any(|t| t.kind() == SyntaxKind::MINUS);
    let literal = def.literal().ok_or("`default` takes a literal")?;
    let token = literal
        .syntax()
        .first_token()
        .ok_or("`default` takes a literal")?;
    let text = token.text().to_string();
    let wrong = |found: &str| {
        Err(format!(
            "a default of type {found} for a column of type `{}`: write a literal of that type",
            ty.codira()
        ))
    };
    match (ty, token.kind()) {
        (ColumnTy::I64, SyntaxKind::INT_NUMBER) => {
            let digits = text.replace('_', "");
            let value: i64 = format!("{}{digits}", if negative { "-" } else { "" })
                .parse()
                .map_err(|_| format!("`{text}` is not an `i64` (decimal digits, within range)"))?;
            Ok(value.to_string())
        }
        (ColumnTy::F64, SyntaxKind::INT_NUMBER | SyntaxKind::FLOAT_NUMBER) => {
            let digits = text.replace('_', "");
            let value: f64 = format!("{}{digits}", if negative { "-" } else { "" })
                .parse()
                .map_err(|_| format!("`{text}` is not an `f64`"))?;
            if !value.is_finite() {
                return Err(format!("`{text}` is not a finite `f64`"));
            }
            Ok(format!("{value:?}"))
        }
        (ColumnTy::Bool, SyntaxKind::TRUE_KW | SyntaxKind::FALSE_KW) if !negative => {
            Ok(if token.kind() == SyntaxKind::TRUE_KW {
                "1"
            } else {
                "0"
            }
            .to_string())
        }
        (ColumnTy::Text, SyntaxKind::STRING) if !negative => {
            let inner = text
                .strip_prefix('"')
                .and_then(|t| t.strip_suffix('"'))
                .ok_or("a string default is written in double quotes")?;
            if inner.contains('\\') || inner.contains('{') {
                return Err("a string default has no escapes or interpolation".to_string());
            }
            Ok(inner.bytes().map(|b| format!("{b:02x}")).collect())
        }
        (_, SyntaxKind::INT_NUMBER) => wrong("`i64`"),
        (_, SyntaxKind::FLOAT_NUMBER) => wrong("`f64`"),
        (_, SyntaxKind::STRING) => wrong("`String`"),
        (_, SyntaxKind::TRUE_KW | SyntaxKind::FALSE_KW) => wrong("`bool`"),
        _ => Err("a default is an integer, float, string or `true`/`false`".to_string()),
    }
}

#[derive(Debug)]
struct Index {
    name: String,
    /// The indexed columns, in index order.
    columns: Vec<usize>,
}

/// `column: T references Table.key`: a foreign key, which gives the table a
/// join with `Table`.
#[derive(Debug)]
struct Reference {
    column: usize,
    table: String,
    key: String,
    site: SyntaxNodePtr,
}

/// A table declaration that passed every check.
/// A step of a `migrate` block.
#[derive(Debug)]
enum Step {
    Rename {
        from: String,
        to: String,
    },
    Drop {
        column: String,
    },
    /// The declared column `column` was `old` (optional when `nullable`) and
    /// `func` converts a stored value to the declared type.
    Retype {
        column: String,
        old: ColumnTy,
        nullable: bool,
        func: String,
    },
}

#[derive(Debug)]
struct Table {
    name: String,
    visibility: &'static str,
    columns: Vec<Column>,
    /// The key columns, in the order they are declared.
    keys: Vec<usize>,
    indexes: Vec<Index>,
    references: Vec<Reference>,
    /// The steps of the `migrate` block, in order.
    steps: Vec<Step>,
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
    let mut raw_indexes: Vec<(String, Vec<String>, SyntaxNodePtr)> = Vec::new();
    let mut raw_steps: Vec<(Step, SyntaxNodePtr)> = Vec::new();
    let mut saw_migrate = false;
    let mut references: Vec<Reference> = Vec::new();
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
                    if let Some(reference) = column.table_reference() {
                        let parts: Vec<String> = reference
                            .parts()
                            .map(|p| p.syntax().text().to_string())
                            .collect();
                        if let [table, key] = parts.as_slice() {
                            references.push(Reference {
                                column: columns.len(),
                                table: table.clone(),
                                key: key.clone(),
                                site: SyntaxNodePtr::new(reference.syntax()),
                            });
                        } else {
                            problem(
                                &site,
                                format!("column `{cname}` of `{name}`: `references` takes `Table.column`"),
                            );
                        }
                    }
                    let mut default = None;
                    if let Some(def) = column.table_default() {
                        if column.is_key() {
                            problem(
                                &site,
                                format!("key column `{cname}` of `{name}` cannot have a default"),
                            );
                        } else {
                            match default_text(&def, ty) {
                                Ok(text) => default = Some(text),
                                Err(why) => problem(
                                    &|| SyntaxNodePtr::new(def.syntax()),
                                    format!("column `{cname}` of `{name}`: {why}"),
                                ),
                            }
                        }
                    }
                    columns.push(Column {
                        name: cname,
                        ty,
                        nullable,
                        default,
                    });
                }
                ast::TableItemKind::TableMigrate(block) => {
                    if saw_migrate {
                        problem(
                            &|| SyntaxNodePtr::new(block.syntax()),
                            format!(
                                "table `{name}` has two `migrate` blocks: write the steps in one"
                            ),
                        );
                    }
                    saw_migrate = true;
                    for step in block.steps() {
                        let site = || SyntaxNodePtr::new(step.syntax());
                        let word = step
                            .syntax()
                            .first_token()
                            .map(|t| t.text().to_string())
                            .unwrap_or_default();
                        let names: Vec<String> = step
                            .names()
                            .map(|n| n.syntax().text().to_string())
                            .collect();
                        match (word.as_str(), names.as_slice()) {
                            ("rename", [from, to]) => {
                                raw_steps.push((
                                    Step::Rename {
                                        from: from.clone(),
                                        to: to.clone(),
                                    },
                                    SyntaxNodePtr::new(step.syntax()),
                                ));
                            }
                            ("drop", [column]) => {
                                raw_steps.push((
                                    Step::Drop {
                                        column: column.clone(),
                                    },
                                    SyntaxNodePtr::new(step.syntax()),
                                ));
                            }
                            ("retype", [column, func]) => {
                                let ty_text = step
                                    .ascribed_type()
                                    .map(|t| t.syntax().text().to_string().trim().to_string())
                                    .unwrap_or_default();
                                let (base, nullable) = match ty_text.strip_suffix('?') {
                                    Some(base) => (base.trim().to_string(), true),
                                    None => (ty_text.clone(), false),
                                };
                                match ColumnTy::from_text(&base) {
                                    Some(old) => raw_steps.push((
                                        Step::Retype {
                                            column: column.clone(),
                                            old,
                                            nullable,
                                            func: func.clone(),
                                        },
                                        SyntaxNodePtr::new(step.syntax()),
                                    )),
                                    None => problem(
                                        &site,
                                        format!(
                                            "`retype {column}: {ty_text}`: the old type must be one of \
                                             `i64`, `f64`, `bool` and `String`, optionally with `?`"
                                        ),
                                    ),
                                }
                            }
                            _ => problem(
                                &site,
                                format!(
                                    "a `migrate` step is `rename old -> new`, `drop column` or \
                                     `retype column: OldType via function`"
                                ),
                            ),
                        }
                    }
                }
                ast::TableItemKind::TableIndex(index) => {
                    let Some(iname) = index.name().map(|n| n.text().to_string()) else {
                        continue;
                    };
                    let indexed: Vec<String> = index
                        .columns()
                        .map(|c| c.syntax().text().to_string())
                        .collect();
                    raw_indexes.push((iname, indexed, SyntaxNodePtr::new(index.syntax())));
                }
            }
        }
    }

    if columns.is_empty() {
        problem(&table_site, format!("table `{name}` has no columns"));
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
            format!(
                "table `{name}` has {} `key` columns; a key has at most 16",
                keys.len()
            ),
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
    for (iname, indexed, site) in raw_indexes {
        let here = || site.clone();
        if RESERVED.contains(&iname.as_str()) {
            problem(
                &here,
                format!(
                    "`{iname}` cannot be an index of `{name}`: it is a method the table declares"
                ),
            );
        }
        if indexes.iter().any(|i| i.name == iname) {
            problem(
                &here,
                format!("table `{name}` has two indexes called `{iname}`"),
            );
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
        let mut positions: Vec<usize> = Vec::new();
        let mut broken = false;
        for column in &indexed {
            let Some(position) = columns.iter().position(|c| &c.name == column) else {
                problem(
                    &here,
                    format!(
                        "index `{iname}` is on `{column}`, which is not a column of table `{name}`"
                    ),
                );
                broken = true;
                continue;
            };
            if keys.contains(&position) {
                problem(
                    &here,
                    format!(
                        "index `{iname}` is on the key column `{column}`, which is already \
                         ordered: `between` (or `with_..` for a composite key) finds rows by key"
                    ),
                );
                broken = true;
                continue;
            }
            if positions.contains(&position) {
                problem(
                    &here,
                    format!("index `{iname}` names the column `{column}` twice"),
                );
                broken = true;
                continue;
            }
            positions.push(position);
        }
        if broken {
            continue;
        }
        if positions.len() > 16 {
            problem(&here, format!("index `{iname}` has more than 16 columns"));
            continue;
        }
        indexes.push(Index {
            name: iname,
            columns: positions,
        });
    }

    // The steps of a `migrate` block name columns the declaration has (the
    // new names), or no longer has (the old names).
    let mut steps: Vec<Step> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for (step, site) in raw_steps {
        let here = || site.clone();
        let declared = |c: &str| columns.iter().position(|d| d.name == c);
        let (touched, ok): (String, Option<String>) = match &step {
            Step::Rename { from, to } => (
                from.clone(),
                if from == to {
                    Some(format!(
                        "`rename {from} -> {to}` renames a column to itself"
                    ))
                } else if declared(to).is_none() {
                    Some(format!(
                        "`rename {from} -> {to}`: table `{name}` declares no column `{to}`"
                    ))
                } else if declared(from).is_some() {
                    Some(format!(
                        "`rename {from} -> {to}`: `{from}` is still a column of `{name}`; \
                         a renamed column is declared under its new name only"
                    ))
                } else {
                    None
                },
            ),
            Step::Drop { column } => (
                column.clone(),
                declared(column)
                    .map(|_| format!("`drop {column}`: `{column}` is still a column of `{name}`")),
            ),
            Step::Retype { column, .. } => (
                column.clone(),
                match declared(column) {
                    None => Some(format!(
                        "`retype {column}`: table `{name}` declares no column `{column}`"
                    )),
                    Some(at) if keys.contains(&at) => Some(format!(
                        "`retype {column}`: a key column cannot be retyped (keys are stored in the \
                         order of their type)"
                    )),
                    Some(_) => None,
                },
            ),
        };
        if let Some(message) = ok {
            problem(&here, message);
            continue;
        }
        // One step per column (the new name of a rename, the column of the
        // others).
        let key = match &step {
            Step::Rename { to, .. } => format!("rename:{to}"),
            Step::Drop { column } => format!("drop:{column}"),
            Step::Retype { column, .. } => format!("retype:{column}"),
        };
        if seen.contains(&key) {
            problem(
                &here,
                format!(
                    "`{touched}` has two `{}` steps",
                    key.split(':').next().unwrap_or("")
                ),
            );
            continue;
        }
        seen.push(key);
        steps.push(step);
    }

    let table = problems.is_empty().then(|| Table {
        name,
        visibility: if visibility { "public " } else { "" },
        columns,
        keys,
        indexes,
        references,
        steps,
    });
    Parsed { table, problems }
}

fn tables_of(file: &SourceFile) -> Vec<Parsed> {
    let mut parsed: Vec<Parsed> = file
        .items()
        .filter_map(|item| match item.kind() {
            ast::ModuleItemKind::TableDef(def) => Some(parse_table(&def)),
            _ => None,
        })
        .collect();
    resolve_references(&mut parsed);
    parsed
}

/// Checks every `references Table.key` against the tables of the file: the
/// table is declared in the same file, the named column is its single-column
/// key, and the types agree. A table with a bad reference expands to nothing.
fn resolve_references(parsed: &mut [Parsed]) {
    // (name, key column name and type) of each valid table, to look up.
    let targets: Vec<(String, Option<(String, ColumnTy)>)> = parsed
        .iter()
        .filter_map(|p| p.table.as_ref())
        .map(|t| {
            let key = (t.keys.len() == 1).then(|| {
                let c = &t.columns[t.keys[0]];
                (c.name.clone(), c.ty)
            });
            (t.name.clone(), key)
        })
        .collect();
    for p in parsed.iter_mut() {
        let Some(table) = p.table.as_ref() else {
            continue;
        };
        let mut problems: Vec<(SyntaxNodePtr, String)> = Vec::new();
        for r in &table.references {
            let column = &table.columns[r.column];
            let Some((_, key)) = targets.iter().find(|(n, _)| *n == r.table) else {
                problems.push((
                    r.site.clone(),
                    format!(
                        "column `{}` of `{}` references the table `{}`, which is not declared \
                         (validly) in this file",
                        column.name, table.name, r.table
                    ),
                ));
                continue;
            };
            match key {
                Some((key_name, key_ty)) if *key_name == r.key && *key_ty == column.ty => {}
                Some((key_name, key_ty)) if *key_name == r.key => problems.push((
                    r.site.clone(),
                    format!(
                        "column `{}` of `{}` is `{}` but `{}.{}` is `{}`: a reference needs the \
                         same type",
                        column.name,
                        table.name,
                        column.ty.codira(),
                        r.table,
                        r.key,
                        key_ty.codira()
                    ),
                )),
                _ => problems.push((
                    r.site.clone(),
                    format!(
                        "`{}.{}` is not the key of `{}`: a reference points at a table's \
                         single-column key",
                        r.table, r.key, r.table
                    ),
                )),
            }
        }
        if !problems.is_empty() {
            p.table = None;
            p.problems.extend(problems);
        }
    }
}

/// The aggregate methods of one query form `form` (`all`, `between`,
/// `by_x_prefix1`, ..): `{form}_count`, and for every `i64` and `f64`
/// column that is not a key `{form}_sum_{c}`, `{form}_min_{c}` and
/// `{form}_max_{c}`. `params` is the form's arguments after `txn`, and `call`
/// the expression (in terms of them) of the aggregate's result row for a kind
/// (0 count, 1 sum, 2 min, 3 max) and a column position.
fn emit_aggregates(
    out: &mut String,
    t: &Table,
    wanted: &Wanted,
    form: &str,
    params: &str,
    call: &dyn Fn(i32, i64) -> String,
) {
    use std::fmt::Write as _;
    let vis = t.visibility;
    let sig = if params.is_empty() {
        "txn: i64".to_string()
    } else {
        format!("txn: i64, {params}")
    };
    if wanted.has(&format!("{form}_count")) {
        let _ = writeln!(out, "    {vis}func {form}_count({sig}) -> i64 {{");
        let _ = writeln!(out, "        let r = {};", call(0, 0));
        let _ = writeln!(out, "        let n = codira_dbt_row_i64(r, 0);");
        let _ = writeln!(out, "        codira_dbt_row_free(r);");
        let _ = writeln!(out, "        n\n    }}");
    }
    for (at, c) in t.columns.iter().enumerate() {
        if t.keys.contains(&at) || !matches!(c.ty, ColumnTy::I64 | ColumnTy::F64) {
            continue;
        }
        let ty = c.ty.codira();
        let read = c.ty.get("r", 1);
        let cname = &c.name;
        if wanted.has(&format!("{form}_sum_{cname}")) {
            let _ = writeln!(out, "    {vis}func {form}_sum_{cname}({sig}) -> {ty} {{");
            let _ = writeln!(out, "        let r = {};", call(1, at as i64));
            let _ = writeln!(out, "        let v = {read};");
            let _ = writeln!(out, "        codira_dbt_row_free(r);");
            let _ = writeln!(out, "        v\n    }}");
        }
        for (kind, word) in [(2, "min"), (3, "max")] {
            if !wanted.has(&format!("{form}_{word}_{cname}")) {
                continue;
            }
            let _ = writeln!(
                out,
                "    {vis}func {form}_{word}_{cname}({sig}) -> {ty}? {{"
            );
            let _ = writeln!(out, "        let r = {};", call(kind, at as i64));
            let _ = writeln!(out, "        var v: {ty}? = nil;");
            let _ = writeln!(
                out,
                "        if codira_dbt_row_is_null(r, 1) == 0 {{ v = {read}; }}"
            );
            let _ = writeln!(out, "        codira_dbt_row_free(r);");
            let _ = writeln!(out, "        v\n    }}");
        }
    }
}

/// Pushes a diagnostic for everything wrong with a `table` declaration of
/// `file_id`.
pub(crate) fn table_diagnostics(
    db: &dyn HirDatabase,
    file_id: FileId,
    sink: &mut DiagnosticSink<'_>,
) {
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

/// What to tell a program that calls `method` on the table type `table_struct`
/// (`Users.age(..)`, `Users.age_ordered(..)`) where `method` names a column
/// and not an index: the reason, and what to write. `None` when `table_struct`
/// is not a table or `method` is not a column's name (with or without
/// `_ordered`), so the ordinary "method does not exist" stands.
pub(crate) fn unindexed_column_message(
    db: &dyn HirDatabase,
    table_struct: crate::Struct,
    method: &str,
) -> Option<String> {
    let table_name = table_struct.name(db).to_string();
    let file = db.parse(table_struct.file_id(db)).tree();
    let table = tables_of(&file)
        .into_iter()
        .filter_map(|parsed| parsed.table)
        .find(|t| t.name == table_name)?;
    let column_name = method.strip_suffix("_ordered").unwrap_or(method);
    let at = table.columns.iter().position(|c| c.name == column_name)?;
    let in_indexes: Vec<&str> = table
        .indexes
        .iter()
        .filter(|i| i.columns.contains(&at))
        .map(|i| i.name.as_str())
        .collect();
    if table.keys.contains(&at) {
        return Some(format!(
            "field `{column_name}` is a key column of `{table_name}`, not an index: look rows \
             up with `{table_name}.get(..)`, and scan them in key order with \
             `{table_name}.all()`, `{table_name}.between(..)` or their `_ordered` forms"
        ));
    }
    Some(if in_indexes.is_empty() {
        format!(
            "field `{column_name}` is not indexed; add `index by_{column_name}({column_name})` \
             to `table {table_name}` to look rows up or order them by it"
        )
    } else {
        format!(
            "`{column_name}` is a field of `{table_name}`, not an index; query it through the \
             index that covers it: {}",
            in_indexes.join(", ")
        )
    })
}

/// The source text a file's valid `table` declarations expand to, to be
/// appended to the file's own text; `None` when it has none.
pub(crate) fn synthesize(text: &str) -> Option<String> {
    synthesize_with(text, &|| None)
}

/// Which of the derived query methods (the `_ordered` and the aggregate
/// forms) to generate: all of them, or only those whose name some source file
/// of the program mentions. Their number grows with the columns and indexes of
/// a table, and each is a function to parse and check, so a program that
/// never names one does not pay for it.
pub(crate) struct Wanted(Option<std::sync::Arc<std::collections::BTreeSet<String>>>);

impl Wanted {
    fn has(&self, method: &str) -> bool {
        self.0.as_ref().map_or(true, |names| names.contains(method))
    }
}

/// Whether `word` could be the name of a derived query method; the words of
/// a program that could are what [`mentioned_names`] collects.
fn could_be_derived(word: &str) -> bool {
    word.ends_with("_ordered")
        || word.ends_with("_count")
        || word.contains("_sum_")
        || word.contains("_min_")
        || word.contains("_max_")
}

/// The words of `text` that could name a derived query method.
pub(crate) fn mentioned_names(text: &str) -> std::collections::BTreeSet<String> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty() && could_be_derived(w))
        .map(str::to_string)
        .collect()
}

/// [`synthesize`] generating the derived query methods only for the names
/// `mentioned` returns (called when `text` declares a table; `None` means all
/// of them).
pub(crate) fn synthesize_with(
    text: &str,
    mentioned: &dyn Fn() -> Option<std::sync::Arc<std::collections::BTreeSet<String>>>,
) -> Option<String> {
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
    let wanted = Wanted(mentioned());
    let mut out = String::new();
    out.push_str(&prelude(text));
    for table in &tables {
        expand(table, &mut out, &wanted);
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
         \x20   func codira_dbt_prefix(txn: i64, schema_addr: usize, schema_len: usize, prefix: i64, flags: i32, limit: i64) -> i64;\n\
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
         \x20   func codira_dbt_query(txn: i64, schema_addr: usize, schema_len: usize, index_addr: usize, index_len: usize, lo: i64, hi: i64, flags: i32, limit: i64) -> i64;\n\
         \x20   func codira_dbt_aggregate(txn: i64, schema_addr: usize, schema_len: usize, index_addr: usize, index_len: usize, lo: i64, hi: i64, flags: i32, column: i64) -> i64;\n\
         \x20   func codira_dbt_aggregate_prefix(txn: i64, schema_addr: usize, schema_len: usize, prefix: i64, kind: i32, column: i64) -> i64;\n\
         \x20   func codira_dbt_version(txn: i64, schema_addr: usize, schema_len: usize) -> i64;\n\
         \x20   func codira_dbt_migrate_plan(txn: i64, schema_addr: usize, schema_len: usize, steps_addr: usize, steps_len: usize) -> i64;\n\
         \x20   func codira_dbt_migrate_rows(plan: i64) -> i64;\n\
         \x20   func codira_dbt_migrate_active(plan: i64, k: i64) -> i32;\n\
         \x20   func codira_dbt_migrate_old_cell(plan: i64, row: i64, k: i64) -> i64;\n\
         \x20   func codira_dbt_migrate_set_cell(plan: i64, row: i64, k: i64, cell: i64) -> i32;\n\
         \x20   func codira_dbt_migrate_commit(txn: i64, plan: i64) -> i32;\n\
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

fn expand(t: &Table, out: &mut String, wanted: &Wanted) {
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
                    "{}:{}{}",
                    c.name,
                    if c.nullable {
                        tag.to_ascii_uppercase()
                    } else {
                        tag
                    },
                    c.default
                        .as_ref()
                        .map_or(String::new(), |d| format!("={d}"))
                )
            })
            .collect();
        let keys: Vec<&str> = key_columns.iter().map(|c| c.name.as_str()).collect();
        let indexes: Vec<String> = t
            .indexes
            .iter()
            .map(|i| {
                let columns: Vec<&str> = i
                    .columns
                    .iter()
                    .map(|&c| t.columns[c].name.as_str())
                    .collect();
                format!("{}:{}", i.name, columns.join("+"))
            })
            .collect();
        format!(
            "{name};{};{};{}",
            columns.join(","),
            keys.join(","),
            indexes.join(",")
        )
    };
    // A column's type as written in Codira, and a parameter of that type.
    let written = |c: &Column| -> String {
        format!("{}{}", c.ty.codira(), if c.nullable { "?" } else { "" })
    };

    // The row type. Its columns are as visible as the table: rows of a
    // `public table` are built and read by other modules (a literal of a
    // struct needs every field visible).
    let fields: Vec<String> = t
        .columns
        .iter()
        .map(|c| format!("{vis}{}: {}", c.name, written(c)))
        .collect();
    let _ = writeln!(out, "\n{vis}struct {name} {{ {} }}", fields.join(", "));

    // Helpers: the descriptor, packing and unpacking, a row set's rows.
    let _ = writeln!(
        out,
        "func __dbt_{name}_schema() -> str {{ {} }}",
        literal(&descriptor)
    );
    let _ = writeln!(out, "func __dbt_{name}_pack(row: {name}) -> i64 {{");
    let _ = writeln!(
        out,
        "    let hnd = codira_dbt_row_new({});",
        t.columns.len()
    );
    for (i, c) in t.columns.iter().enumerate() {
        if c.nullable {
            let _ = writeln!(
                out,
                "    if row.{0} == nil {{ codira_dbt_row_set_null(hnd, {i}); }} else {{ {1} }}",
                c.name,
                c.ty.set("hnd", i, &format!("row.{}!", c.name))
            );
        } else {
            let _ = writeln!(
                out,
                "    {}",
                c.ty.set("hnd", i, &format!("row.{}", c.name))
            );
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
    let _ = writeln!(
        out,
        "func __dbt_{name}_dir(desc: bool) -> i32 {{ if desc {{ 16 }} else {{ 0 }} }}"
    );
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
        "func __dbt_{name}_query(txn: i64, index: str, lo: i64, hi: i64, flags: i32, limit: i64) -> [{name}] {{"
    );
    let _ = writeln!(out, "    let schema = __dbt_{name}_schema();");
    let _ = writeln!(
        out,
        "    let rows = codira_dbt_query(txn, str_data(schema), str_len(schema), str_data(index), str_len(index), lo, hi, flags, limit);"
    );
    let _ = writeln!(out, "    let result = __dbt_{name}_collect(rows);");
    let _ = writeln!(out, "    if lo != 0 {{ codira_dbt_row_free(lo); }}");
    let _ = writeln!(out, "    if hi != 0 {{ codira_dbt_row_free(hi); }}");
    let _ = writeln!(out, "    result\n}}");
    let _ = writeln!(
        out,
        "func __dbt_{name}_prefix(txn: i64, prefix: i64, flags: i32, limit: i64) -> [{name}] {{"
    );
    let _ = writeln!(out, "    let schema = __dbt_{name}_schema();");
    let _ = writeln!(
        out,
        "    let rows = codira_dbt_prefix(txn, str_data(schema), str_len(schema), prefix, flags, limit);"
    );
    let _ = writeln!(out, "    let result = __dbt_{name}_collect(rows);");
    let _ = writeln!(out, "    if prefix != 0 {{ codira_dbt_row_free(prefix); }}");
    let _ = writeln!(out, "    result\n}}");
    // Aggregates: the result row of `count`, `sum`, `min` or `max` (kind 0..3)
    // over a range or a key prefix, built by the engine without the rows.
    let _ = writeln!(
        out,
        "func __dbt_{name}_agg(txn: i64, index: str, lo: i64, hi: i64, flags: i32, column: i64) -> i64 {{"
    );
    let _ = writeln!(out, "    let schema = __dbt_{name}_schema();");
    let _ = writeln!(
        out,
        "    let result = codira_dbt_aggregate(txn, str_data(schema), str_len(schema), str_data(index), str_len(index), lo, hi, flags, column);"
    );
    let _ = writeln!(out, "    if lo != 0 {{ codira_dbt_row_free(lo); }}");
    let _ = writeln!(out, "    if hi != 0 {{ codira_dbt_row_free(hi); }}");
    let _ = writeln!(out, "    __dbt_check(result, {});", literal(&format!("table `{name}`: the aggregate failed (a bad transaction, the stored table is not the declared one, or an integer sum overflowed)")));
    let _ = writeln!(out, "    result\n}}");
    let _ = writeln!(
        out,
        "func __dbt_{name}_aggp(txn: i64, prefix: i64, kind: i32, column: i64) -> i64 {{"
    );
    let _ = writeln!(out, "    let schema = __dbt_{name}_schema();");
    let _ = writeln!(
        out,
        "    let result = codira_dbt_aggregate_prefix(txn, str_data(schema), str_len(schema), prefix, kind, column);"
    );
    let _ = writeln!(out, "    if prefix != 0 {{ codira_dbt_row_free(prefix); }}");
    let _ = writeln!(out, "    __dbt_check(result, {});", literal(&format!("table `{name}`: the aggregate failed (a bad transaction, the stored table is not the declared one, or an integer sum overflowed)")));
    let _ = writeln!(out, "    result\n}}");

    // A row of the first `n` key columns, for a key or a key prefix.
    for n in 1..=key_columns.len() {
        let params: Vec<String> = key_columns[..n]
            .iter()
            .map(|c| format!("{}: {}", c.name, c.ty.codira()))
            .collect();
        let _ = writeln!(
            out,
            "func __dbt_{name}_key{n}({}) -> i64 {{",
            params.join(", ")
        );
        let _ = writeln!(out, "    let hnd = codira_dbt_row_new({n});");
        for (i, c) in key_columns[..n].iter().enumerate() {
            let _ = writeln!(out, "    {}", c.ty.set("hnd", i, &c.name));
        }
        let _ = writeln!(out, "    hnd\n}}");
    }
    // A row of the first `k` columns of an index, a bound (`nil` is NULL).
    for index in &t.indexes {
        let cols: Vec<&Column> = index.columns.iter().map(|&c| &t.columns[c]).collect();
        for k in 1..=cols.len() {
            let params: Vec<String> = cols[..k]
                .iter()
                .map(|c| format!("{}: {}", c.name, written(c)))
                .collect();
            let _ = writeln!(
                out,
                "func __dbt_{name}_{}_bound{k}({}) -> i64 {{",
                index.name,
                params.join(", ")
            );
            let _ = writeln!(out, "    let hnd = codira_dbt_row_new({k});");
            for (i, c) in cols[..k].iter().enumerate() {
                if c.nullable {
                    let _ = writeln!(
                        out,
                        "    if {0} == nil {{ codira_dbt_row_set_null(hnd, {i}); }} else {{ {1} }}",
                        c.name,
                        c.ty.set("hnd", i, &format!("{}!", c.name))
                    );
                } else {
                    let _ = writeln!(out, "    {}", c.ty.set("hnd", i, &c.name));
                }
            }
            let _ = writeln!(out, "    hnd\n}}");
        }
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
    if !t.steps.is_empty() {
        // A `migrate` block: plan the rewrite it asks for; when the stored
        // table needs one, convert every row's retyped values with the
        // program's functions and apply it, then bring the rest (new columns,
        // indexes) to the declaration as usual.
        let text: Vec<String> = t
            .steps
            .iter()
            .map(|step| match step {
                Step::Rename { from, to } => format!("rename:{from}>{to}"),
                Step::Drop { column } => format!("drop:{column}"),
                Step::Retype { column, .. } => format!("retype:{column}"),
            })
            .collect();
        let _ = writeln!(out, "        let steps = {};", literal(&text.join(";")));
        let _ = writeln!(
            out,
            "        let plan = codira_dbt_migrate_plan(txn, {sd}, str_data(steps), str_len(steps));"
        );
        let _ = writeln!(out, "        if plan < 0 {{ return plan; }}");
        let _ = writeln!(out, "        if plan > 0 {{");
        let _ = writeln!(out, "            let rows = codira_dbt_migrate_rows(plan);");
        let retypes = t.steps.iter().filter_map(|step| match step {
            Step::Retype {
                column,
                old,
                nullable,
                func,
            } => Some((column, old, nullable, func)),
            _ => None,
        });
        for (k, (column, old, old_nullable, func)) in retypes.enumerate() {
            let new = t
                .columns
                .iter()
                .find(|c| &c.name == column)
                .expect("validated");
            let old_ty = format!("{}{}", old.codira(), if *old_nullable { "?" } else { "" });
            let _ = writeln!(
                out,
                "            if codira_dbt_migrate_active(plan, {k}) != 0 {{"
            );
            let _ = writeln!(out, "                var i: i64 = 0;");
            let _ = writeln!(out, "                while i < rows {{");
            let _ = writeln!(
                out,
                "                    let was = codira_dbt_migrate_old_cell(plan, i, {k});"
            );
            let _ = writeln!(out, "                    if was < 0 {{ return was; }}");
            if *old_nullable {
                let _ = writeln!(out, "                    var old: {old_ty} = nil;");
                let _ = writeln!(
                    out,
                    "                    if codira_dbt_row_is_null(was, 0) == 0 {{ old = {}; }}",
                    old.get("was", 0)
                );
            } else {
                let _ = writeln!(
                    out,
                    "                    let old: {old_ty} = {};",
                    old.get("was", 0)
                );
            }
            let _ = writeln!(out, "                    codira_dbt_row_free(was);");
            let _ = writeln!(out, "                    let new = {func}(old);");
            let _ = writeln!(out, "                    let cell = codira_dbt_row_new(1);");
            if new.nullable {
                let _ = writeln!(
                    out,
                    "                    if new == nil {{ codira_dbt_row_set_null(cell, 0); }} else {{ {} }}",
                    new.ty.set("cell", 0, "new!")
                );
            } else {
                let _ = writeln!(out, "                    {}", new.ty.set("cell", 0, "new"));
            }
            let _ = writeln!(
                out,
                "                    let code = codira_dbt_migrate_set_cell(plan, i, {k}, cell);"
            );
            let _ = writeln!(out, "                    codira_dbt_row_free(cell);");
            let _ = writeln!(
                out,
                "                    if code != 0 {{ return code as i64; }}"
            );
            let _ = writeln!(out, "                    i += 1;");
            let _ = writeln!(out, "                }}");
            let _ = writeln!(out, "            }}");
        }
        let _ = writeln!(
            out,
            "            let done = codira_dbt_migrate_commit(txn, plan);"
        );
        let _ = writeln!(out, "            if done != 0 {{ return done as i64; }}");
        let _ = writeln!(out, "        }}");
    }
    let _ = writeln!(out, "        codira_dbt_ensure(txn, {sd}) as i64\n    }}");
    let _ = writeln!(out, "    {vis}func schema_version(txn: i64) -> i64 {{");
    let _ = writeln!(out, "        {schema}");
    let _ = writeln!(out, "        codira_dbt_version(txn, {sd})\n    }}");
    for (method, call) in [
        ("insert", "codira_dbt_insert"),
        ("upsert", "codira_dbt_upsert"),
    ] {
        let _ = writeln!(out, "    {vis}func {method}(self, txn: i64) -> i64 {{");
        let _ = writeln!(out, "        {schema}");
        let _ = writeln!(out, "        let hnd = __dbt_{name}_pack(self);");
        let _ = writeln!(out, "        let code = {call}(txn, {sd}, hnd) as i64;");
        let _ = writeln!(out, "        codira_dbt_row_free(hnd);");
        let _ = writeln!(out, "        code\n    }}");
    }
    let _ = writeln!(
        out,
        "    {vis}func get(txn: i64, {}) -> {name}? {{",
        key_params.join(", ")
    );
    let _ = writeln!(out, "        {schema}");
    let _ = writeln!(
        out,
        "        let key = __dbt_{name}_key{n_keys}({});",
        key_args.join(", ")
    );
    let _ = writeln!(out, "        let hnd = codira_dbt_get(txn, {sd}, key);");
    let _ = writeln!(out, "        codira_dbt_row_free(key);");
    let _ = writeln!(out, "        if hnd == -2 {{ return nil; }}");
    let _ = writeln!(out, "        __dbt_check(hnd, {});", literal(&format!("table `{name}`: get failed (a bad transaction, or the stored table is not the declared one)")));
    let _ = writeln!(out, "        let row = __dbt_{name}_unpack(hnd);");
    let _ = writeln!(out, "        codira_dbt_row_free(hnd);");
    let _ = writeln!(out, "        row\n    }}");
    let _ = writeln!(
        out,
        "    {vis}func delete(txn: i64, {}) -> i64 {{",
        key_params.join(", ")
    );
    let _ = writeln!(out, "        {schema}");
    let _ = writeln!(
        out,
        "        let key = __dbt_{name}_key{n_keys}({});",
        key_args.join(", ")
    );
    let _ = writeln!(
        out,
        "        let code = codira_dbt_delete(txn, {sd}, key) as i64;"
    );
    let _ = writeln!(out, "        codira_dbt_row_free(key);");
    let _ = writeln!(out, "        code\n    }}");
    // Each query method also has an `_ordered` form taking `desc: bool` and
    // `limit: i64` (negative: no limit) after its other arguments.
    let _ = writeln!(out, "    {vis}func all(txn: i64) -> [{name}] {{");
    let _ = writeln!(out, "        __dbt_{name}_prefix(txn, 0, 0, -1)\n    }}");
    if wanted.has("all_ordered") {
        let _ = writeln!(
            out,
            "    {vis}func all_ordered(txn: i64, desc: bool, limit: i64) -> [{name}] {{"
        );
        let _ = writeln!(
            out,
            "        __dbt_{name}_prefix(txn, 0, __dbt_{name}_dir(desc), limit)\n    }}"
        );
    }
    emit_aggregates(out, t, wanted, "all", "", &|kind, col| {
        format!("__dbt_{name}_aggp(txn, 0, {kind}, {col})")
    });
    if n_keys == 1 {
        let c = key_columns[0];
        let ty = c.ty.codira();
        let _ = writeln!(
            out,
            "    {vis}func between(txn: i64, lo: {ty}, hi: {ty}) -> [{name}] {{"
        );
        let _ = writeln!(
            out,
            "        __dbt_{name}_query(txn, \"\", __dbt_{name}_key1(lo), __dbt_{name}_key1(hi), 5, -1)\n    }}"
        );
        if wanted.has("between_ordered") {
            let _ = writeln!(
                out,
                "    {vis}func between_ordered(txn: i64, lo: {ty}, hi: {ty}, desc: bool, limit: i64) -> [{name}] {{"
            );
            let _ = writeln!(
                out,
                "        __dbt_{name}_query(txn, \"\", __dbt_{name}_key1(lo), __dbt_{name}_key1(hi), 5 + __dbt_{name}_dir(desc), limit)\n    }}"
            );
        }
        emit_aggregates(
            out,
            t,
            wanted,
            "between",
            &format!("lo: {ty}, hi: {ty}"),
            &|kind, col| {
                format!("__dbt_{name}_agg(txn, \"\", __dbt_{name}_key1(lo), __dbt_{name}_key1(hi), {}, {col})", 5 + (kind << 8))
            },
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
                "        __dbt_{name}_prefix(txn, __dbt_{name}_key{n}({}), 0, -1)\n    }}",
                args.join(", ")
            );
            if wanted.has(&format!("with_{}_ordered", names.join("_"))) {
                let _ = writeln!(
                    out,
                    "    {vis}func with_{}_ordered(txn: i64, {}, desc: bool, limit: i64) -> [{name}] {{",
                    names.join("_"),
                    params.join(", ")
                );
                let _ = writeln!(
                    out,
                    "        __dbt_{name}_prefix(txn, __dbt_{name}_key{n}({}), __dbt_{name}_dir(desc), limit)\n    }}",
                    args.join(", ")
                );
            }
            let key_call = format!("__dbt_{name}_key{n}({})", args.join(", "));
            emit_aggregates(
                out,
                t,
                wanted,
                &format!("with_{}", names.join("_")),
                &params.join(", "),
                &|kind, col| format!("__dbt_{name}_aggp(txn, {key_call}, {kind}, {col})"),
            );
        }
    }
    for index in &t.indexes {
        let cols: Vec<&Column> = index.columns.iter().map(|&c| &t.columns[c]).collect();
        let iname = &index.name;
        let n = cols.len();
        let params = |k: usize, prefix: &str| -> String {
            cols[..k]
                .iter()
                .map(|c| format!("{prefix}{}: {}", c.name, written(c)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let args = |k: usize, prefix: &str| -> String {
            cols[..k]
                .iter()
                .map(|c| format!("{prefix}{}", c.name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let bound =
            |k: usize, prefix: &str| format!("__dbt_{name}_{iname}_bound{k}({})", args(k, prefix));
        let extra = |sig: String| -> String {
            if sig.is_empty() {
                "desc: bool, limit: i64".to_string()
            } else {
                format!("{sig}, desc: bool, limit: i64")
            }
        };
        let dir = format!("5 + __dbt_{name}_dir(desc)");
        // Every row whose indexed columns are these.
        let _ = writeln!(
            out,
            "    {vis}func {iname}(txn: i64, {}) -> [{name}] {{",
            params(n, "")
        );
        let _ = writeln!(
            out,
            "        __dbt_{name}_query(txn, {}, {}, {}, 5, -1)\n    }}",
            literal(iname),
            bound(n, ""),
            bound(n, "")
        );
        if wanted.has(&format!("{iname}_ordered")) {
            let _ = writeln!(
                out,
                "    {vis}func {iname}_ordered(txn: i64, {}) -> [{name}] {{",
                extra(params(n, ""))
            );
            let _ = writeln!(
                out,
                "        __dbt_{name}_query(txn, {}, {}, {}, {dir}, limit)\n    }}",
                literal(iname),
                bound(n, ""),
                bound(n, "")
            );
        }
        emit_aggregates(out, t, wanted, iname, &params(n, ""), &|kind, col| {
            format!(
                "__dbt_{name}_agg(txn, {}, {}, {}, {}, {col})",
                literal(iname),
                bound(n, ""),
                bound(n, ""),
                5 + (kind << 8)
            )
        });
        // Every row whose first `k` indexed columns are these.
        for k in 1..n {
            let _ = writeln!(
                out,
                "    {vis}func {iname}_prefix{k}(txn: i64, {}) -> [{name}] {{",
                params(k, "")
            );
            let _ = writeln!(
                out,
                "        __dbt_{name}_query(txn, {}, {}, {}, 5, -1)\n    }}",
                literal(iname),
                bound(k, ""),
                bound(k, "")
            );
            if wanted.has(&format!("{iname}_prefix{k}_ordered")) {
                let _ = writeln!(
                    out,
                    "    {vis}func {iname}_prefix{k}_ordered(txn: i64, {}) -> [{name}] {{",
                    extra(params(k, ""))
                );
                let _ = writeln!(
                    out,
                    "        __dbt_{name}_query(txn, {}, {}, {}, {dir}, limit)\n    }}",
                    literal(iname),
                    bound(k, ""),
                    bound(k, "")
                );
            }
            emit_aggregates(
                out,
                t,
                wanted,
                &format!("{iname}_prefix{k}"),
                &params(k, ""),
                &|kind, col| {
                    format!(
                        "__dbt_{name}_agg(txn, {}, {}, {}, {}, {col})",
                        literal(iname),
                        bound(k, ""),
                        bound(k, ""),
                        5 + (kind << 8)
                    )
                },
            );
        }
        // Every row from one tuple to another, both included, in index order.
        let both = format!("{}, {}", params(n, "lo_"), params(n, "hi_"));
        let _ = writeln!(
            out,
            "    {vis}func {iname}_between(txn: i64, {both}) -> [{name}] {{"
        );
        let _ = writeln!(
            out,
            "        __dbt_{name}_query(txn, {}, {}, {}, 5, -1)\n    }}",
            literal(iname),
            bound(n, "lo_"),
            bound(n, "hi_")
        );
        if wanted.has(&format!("{iname}_between_ordered")) {
            let _ = writeln!(
                out,
                "    {vis}func {iname}_between_ordered(txn: i64, {}) -> [{name}] {{",
                extra(both.clone())
            );
            let _ = writeln!(
                out,
                "        __dbt_{name}_query(txn, {}, {}, {}, {dir}, limit)\n    }}",
                literal(iname),
                bound(n, "lo_"),
                bound(n, "hi_")
            );
        }
        emit_aggregates(
            out,
            t,
            wanted,
            &format!("{iname}_between"),
            &both,
            &|kind, col| {
                format!(
                    "__dbt_{name}_agg(txn, {}, {}, {}, {}, {col})",
                    literal(iname),
                    bound(n, "lo_"),
                    bound(n, "hi_"),
                    5 + (kind << 8)
                )
            },
        );
    }
    // Joins: for `c: T references U.k`, the row `c` points at, and every row
    // of this table paired with it.
    for r in &t.references {
        let c = &t.columns[r.column];
        let target = &r.table;
        let key = if c.nullable {
            format!("self.{}!", c.name)
        } else {
            format!("self.{}", c.name)
        };
        let null_check = if c.nullable {
            format!("if self.{} == nil {{ return nil; }}", c.name)
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "    {vis}func {}_target(self, txn: i64) -> {target}? {{",
            c.name
        );
        let _ = writeln!(out, "        {null_check}");
        let _ = writeln!(out, "        {target}.get(txn, {key})\n    }}");
        let _ = writeln!(
            out,
            "    {vis}func join_{}(txn: i64) -> [({name}, {target})] {{",
            c.name
        );
        let _ = writeln!(out, "        var pairs: [({name}, {target})] = [];");
        let _ = writeln!(out, "        let rows = {name}.all(txn);");
        let _ = writeln!(out, "        for row in rows {{");
        let _ = writeln!(out, "            let other = row.{}_target(txn);", c.name);
        let _ = writeln!(
            out,
            "            if other != nil {{ pairs.push((row, other!)); }}"
        );
        let _ = writeln!(out, "        }}");
        let _ = writeln!(out, "        pairs\n    }}");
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
        let text =
            "public table Users { key id: i64, name: String, ok: bool, index by_name(name) }";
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
                format!(
                    "{e}: ..{}<HERE>{}..",
                    &combined[at.saturating_sub(60)..at],
                    &combined[at..(at + 40).min(combined.len())]
                )
            })
            .collect();
        assert!(parse.errors().is_empty(), "{shown:#?}");
        assert!(expansion.contains(
            "public struct Users { public id: i64, public name: String, public ok: bool }"
        ));
        assert!(expansion.contains("\"Users;id:i,name:t,ok:b;id;by_name:name\""));
        assert!(
            expansion.contains("func by_name_between(txn: i64, lo_name: String, hi_name: String)")
        );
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
            (
                "table T { key a: i64?, b: i64 }",
                "is optional, but a key is never NULL",
            ),
            (
                "table T { key a: i64, key b: f64 }",
                "is an `f64`, which cannot be a key",
            ),
            ("table T { key a: i64, b: u8? }", "has type `u8?`"),
            (
                "table T { key a: i64, b: i64?, index i(a) }",
                "is on the key column `a`",
            ),
            (
                "table T { key a: f64 }",
                "is an `f64`, which cannot be a key",
            ),
            ("table T { key a: i64, b: u8 }", "has type `u8`"),
            ("table T { key a: i64, b: [i64] }", "has type `[i64]`"),
            ("table T { key a: i64, a: bool }", "two columns called `a`"),
            ("table T { }", "has no columns"),
            (
                "table T { key a: i64, b: i64, index i(c) }",
                "`c`, which is not a column",
            ),
            (
                "table T { key a: i64, b: i64, index i(a) }",
                "on the key column `a`",
            ),
            (
                "table T { key a: i64, b: i64, index i(b), index i(b) }",
                "two indexes called `i`",
            ),
            (
                "table T { key get: i64 }",
                "name of a method the table declares",
            ),
            (
                "table T { key a: i64, b: i64, index insert(b) }",
                "is a method the table declares",
            ),
        ] {
            let found = problems(text);
            assert!(
                found.iter().any(|m| m.contains(needle)),
                "{text}: wanted `{needle}`, got {found:?}"
            );
        }
        assert_eq!(
            problems("table T { key a: i64, b: String, index i(b) }"),
            Vec::<String>::new()
        );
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
        let ordered = format!(
            "{SHOP}
    func demo2(txn: i64) -> i64 {{
        let a: [Orders] = Orders.all_ordered(txn, true, 3);
        let b: [Orders] = Orders.by_city_total_ordered(txn, \"oslo\", 30, false, -1);
        let c: [Orders] = Orders.by_city_total_prefix1_ordered(txn, \"oslo\", true, 2);
        let d: [Orders] = Orders.by_city_total_between_ordered(txn, \"a\", 1, \"b\", 2, true, 5);
        a.len() as i64 + b.len() as i64 + c.len() as i64 + d.len() as i64
    }}"
        );
        assert_eq!(diagnostics(&ordered), "");
        let aggregates = format!(
            "{SHOP}
    func demo3(txn: i64) -> i64 {{
        let a: i64 = Orders.all_count(txn);
        let b: i64 = Orders.all_sum_total(txn);
        let c: i64? = Orders.all_min_total(txn);
        let d: i64? = Orders.between_max_total(txn, 1, 9);
        let e: i64 = Orders.between_count(txn, 1, 9);
        let f: i64 = Orders.by_city_total_count(txn, \"oslo\", 3);
        let g: i64? = Orders.by_city_total_prefix1_max_total(txn, \"oslo\");
        let h: i64 = Orders.by_city_total_between_sum_total(txn, \"a\", 1, \"b\", 2);
        a + b + e + f + h + c! + d! + g!
    }}"
        );
        assert_eq!(diagnostics(&aggregates), "");
        let bad = |body: &str| diagnostics(&format!("{SHOP}\nfunc demo(txn: i64) {{ {body} }}"));
        // A text column has no sum, a sum is a number and not an optional, and
        // the arguments are the query's.
        assert_ne!(bad("let r = Orders.all_sum_city(txn);"), "");
        assert_ne!(
            bad("let r: i64? = Orders.all_sum_total(txn); let s: i64 = Orders.all_min_total(txn);"),
            ""
        );
        assert_ne!(bad("let r = Orders.by_city_total_prefix1_count(txn);"), "");
        assert_ne!(bad("let r = Orders.all_sum_id(txn);"), "");
        let wrong =
            |body: &str| diagnostics(&format!("{EVENTS}\nfunc demo(txn: i64) {{ {body} }}"));
        // The whole key, in order and of the right types.
        assert_ne!(wrong("let r = Events.get(txn, 1);"), "");
        assert_ne!(wrong("let r = Events.get(txn, \"ann\", 1);"), "");
        // `between` is for a single key; a composite key has `with_..`.
        assert_ne!(wrong("let r = Events.between(txn, 1, 2);"), "");
        assert_ne!(wrong("let r = Events.with_day_who(txn, 1, \"a\");"), "");
        // A nullable field is an optional: it cannot be used as a plain value.
        assert_ne!(wrong("let r = Events { day: 1, who: \"a\", note: 3, weight: nil }; let s: String = r.note;"), "");
        // A missing nullable field is still a missing field.
        assert_ne!(
            wrong("let r = Events { day: 1, who: \"a\", note: nil };"),
            ""
        );
    }

    const SHOP: &str = "
    table Users { key id: i64, name: String, city: String }
    table Orders {
        key id: i64,
        user_id: i64 references Users.id,
        coupon_user: i64? references Users.id,
        city: String,
        total: i64,
        index by_city_total(city, total),
    }
    ";

    #[test]
    fn composite_indexes_and_joins_type_check() {
        assert_eq!(diagnostics(SHOP), "");
        let uses = format!(
            "{SHOP}
    func demo(txn: i64) -> i64 {{
        let exact: [Orders] = Orders.by_city_total(txn, \"oslo\", 30);
        let city: [Orders] = Orders.by_city_total_prefix1(txn, \"oslo\");
        let range: [Orders] = Orders.by_city_total_between(txn, \"oslo\", 10, \"oslo\", 99);
        let pairs: [(Orders, Users)] = Orders.join_user_id(txn);
        let coupons: [(Orders, Users)] = Orders.join_coupon_user(txn);
        let first = Orders.get(txn, 1);
        let owner: Users? = first!.user_id_target(txn);
        let none: Users? = first!.coupon_user_target(txn);
        exact.len() as i64 + city.len() as i64 + range.len() as i64 + pairs.len() as i64 + coupons.len() as i64
    }}"
        );
        assert_eq!(diagnostics(&uses), "");
        let wrong = |body: &str| diagnostics(&format!("{SHOP}\nfunc demo(txn: i64) {{ {body} }}"));
        // A composite index takes every column, in order, with its types.
        assert_ne!(wrong("let r = Orders.by_city_total(txn, \"oslo\");"), "");
        assert_ne!(
            wrong("let r = Orders.by_city_total(txn, 30, \"oslo\");"),
            ""
        );
        assert_ne!(
            wrong("let r = Orders.by_city_total_prefix2(txn, \"oslo\", 1);"),
            ""
        );
        // A join is typed: the pair is (Orders, Users), not (Users, Orders).
        assert_ne!(
            wrong("let r: [(Users, Orders)] = Orders.join_user_id(txn);"),
            ""
        );
        assert_ne!(wrong("let r = Orders.join_city(txn);"), "");
        assert_ne!(wrong("let r = Orders.all_ordered(txn, 1, 2);"), "");
        assert_ne!(
            wrong("let r = Orders.by_city_total_ordered(txn, \"oslo\", 30, true);"),
            ""
        );
    }

    #[test]
    fn indexes_and_references_are_checked() {
        for (text, needle) in [
            (
                "table T { key a: i64, b: i64, index i(b, b) }",
                "names the column `b` twice",
            ),
            (
                "table T { key a: i64, b: i64, index i(b, a) }",
                "is on the key column `a`",
            ),
            (
                "table T { key a: i64, b: i64, index i(b, z) }",
                "`z`, which is not a column",
            ),
            (
                "table T { key a: i64, b: i64 references U.k }",
                "references the table `U`",
            ),
            (
                "table U { key k: i64, x: i64 } table T { key a: i64, b: String references U.k }",
                "a reference needs the same type",
            ),
            (
                "table U { key k: i64, x: i64 } table T { key a: i64, b: i64 references U.x }",
                "is not the key of `U`",
            ),
            (
                "table U { key k: i64, key j: i64 } table T { key a: i64, b: i64 references U.k }",
                "is not the key of `U`",
            ),
        ] {
            let found = problems(text);
            assert!(
                found.iter().any(|m| m.contains(needle)),
                "{text}: wanted `{needle}`, got {found:?}"
            );
        }
        assert_eq!(
            problems("table U { key k: i64 } table T { key a: i64, b: i64? references U.k, index i(a2) }")
                .len(),
            1
        );
    }

    #[test]
    fn queries_are_type_checked_at_the_call() {
        let wrong = |body: &str| diagnostics(&format!("{USERS}\nfunc demo(txn: i64) {{ {body} }}"));
        // A key of the wrong type.
        assert!(
            wrong("let r = Users.get(txn, \"one\");").contains("mismatched"),
            "{}",
            wrong("let r = Users.get(txn, \"one\");")
        );
        // An index value of the wrong type.
        assert_ne!(wrong("let r = Users.by_name(txn, 3);"), "");
        assert_ne!(wrong("let r = Users.by_score(txn, \"x\");"), "");
        // An index or a method that does not exist.
        assert_ne!(wrong("let r = Users.by_age(txn, 3);"), "");
        // A column that is not an index says so, and what to write.
        let d = wrong("let r = Users.active(txn, true);");
        assert!(
            d.contains("field `active` is not indexed; add `index by_active(active)`"),
            "{d}"
        );
        let d = wrong("let r = Users.active_ordered(txn, true, false, 3);");
        assert!(d.contains("field `active` is not indexed"), "{d}");
        let d = wrong("let r = Users.score(txn, 1.0);");
        assert!(
            d.contains("`score` is a field of `Users`, not an index") && d.contains("by_score"),
            "{d}"
        );
        let d = wrong("let r = Users.id(txn, 1);");
        assert!(
            d.contains("`id` is a key column of `Users`") && d.contains("get"),
            "{d}"
        );
        // A name that is no column keeps the ordinary error.
        assert!(wrong("let r = Users.by_age_ordered(txn, 3, true, 1);").contains("does not exist"));
        // A row with a column of the wrong type, a missing column.
        assert_ne!(
            wrong("let r = Users { id: 1, name: 2, score: 1.0, active: true };"),
            ""
        );
        assert_ne!(wrong("let r = Users { id: 1, name: \"a\" };"), "");
        // The result is a row, not a count.
        assert_ne!(wrong("let n: i64 = Users.get(txn, 1);"), "");
    }

    #[test]
    fn defaults_are_checked_and_enter_the_descriptor() {
        let source =
            "table T { key id: i64, n: i64 default -3, f: f64 default 2, ok: bool default true, \
                      s: String default \"hi\", z: String? default \"x\", w: i64? }";
        assert_eq!(diagnostics(source), "");
        let expansion = synthesize(source).unwrap();
        assert!(
            expansion.contains("id:i,n:i=-3,f:f=2.0,ok:b=1,s:t=6869,z:T=78,w:I"),
            "{expansion}"
        );
        for (text, needle) in [
            (
                "table T { key id: i64, n: i64 default \"a\" }",
                "a default of type `String` for a column of type `i64`",
            ),
            (
                "table T { key id: i64, n: String default 1 }",
                "a default of type `i64` for a column of type `String`",
            ),
            (
                "table T { key id: i64, n: bool default 1.5 }",
                "a default of type `f64`",
            ),
            (
                "table T { key id: i64, n: i64 default true }",
                "a default of type `bool`",
            ),
            (
                "table T { key id: i64 default 1, n: i64 }",
                "key column `id` of `T` cannot have a default",
            ),
            (
                "table T { key id: i64, n: String default \"a{b}\" }",
                "no escapes or interpolation",
            ),
            (
                "table T { key id: i64, n: i64 default 99999999999999999999 }",
                "is not an `i64`",
            ),
        ] {
            let found = problems(text);
            assert!(
                found.iter().any(|m| m.contains(needle)),
                "{text}: wanted `{needle}`, got {found:?}"
            );
        }
    }

    const MIGRATING: &str = "
    table T {
        key id: i64,
        name: String,
        age: String,
        note: String?,
        migrate { rename full -> name, retype age: i64 via age_text, retype note: f64? via note_text, drop nick }
    }
    func age_text(v: i64) -> String { f\"{v}\" }
    func note_text(v: f64?) -> String? { nil }
    ";

    #[test]
    fn a_migrate_block_expands_to_the_conversions_and_type_checks() {
        assert_eq!(diagnostics(MIGRATING), "");
        let expansion = synthesize(MIGRATING).unwrap();
        assert!(
            expansion.contains("rename:full>name;retype:age;retype:note;drop:nick"),
            "{expansion}"
        );
        assert!(
            expansion.contains("age_text(old)") && expansion.contains("note_text(old)"),
            "{expansion}"
        );
        assert!(
            expansion.contains("func schema_version(txn: i64) -> i64"),
            "{expansion}"
        );
        // The conversions are ordinary calls, so their types are checked: a
        // function of another type is an error.
        let wrong = MIGRATING.replace("func age_text(v: i64)", "func age_text(v: String)");
        assert_ne!(diagnostics(&wrong), "");
        let wrong = MIGRATING.replace(
            "-> String { f",
            "-> i64 { 0 } func other(v: i64) -> String { f",
        );
        assert_ne!(diagnostics(&wrong), "");
        // A table without a block has none of it.
        let plain = synthesize("table T { key id: i64, n: i64 }").unwrap();
        assert!(
            !plain.contains("migrate_plan(txn, str_data(schema), str_len(schema), str_data(steps)"),
            "{plain}"
        );
    }

    #[test]
    fn migrate_steps_are_checked() {
        let table = |steps: &str| {
            format!("table T {{ key id: i64, name: String, age: String, migrate {{ {steps} }} }}")
        };
        for (steps, needle) in [
            ("rename a -> a", "renames a column to itself"),
            ("rename a -> nope", "declares no column `nope`"),
            ("rename name -> age", "`name` is still a column"),
            ("drop age", "`drop age`: `age` is still a column"),
            ("retype nope: i64 via f", "declares no column `nope`"),
            ("retype id: String via f", "a key column cannot be retyped"),
            ("retype age: Vec3 via f", "the old type must be one of"),
            ("drop a, drop a", "has two `drop` steps"),
            (
                "retype age: i64 via f, retype age: f64 via g",
                "has two `retype` steps",
            ),
        ] {
            let found = problems(&table(steps));
            assert!(
                found.iter().any(|m| m.contains(needle)),
                "{steps}: wanted `{needle}`, got {found:?}"
            );
        }
        let two = "table T { key id: i64, a: i64, migrate { drop x }, migrate { drop y } }";
        assert!(problems(two)
            .iter()
            .any(|m| m.contains("two `migrate` blocks")));
        // `migrate` is a name everywhere but before `{` in a table.
        assert_eq!(diagnostics("table T { key id: i64, migrate: bool }"), "");
    }

    #[test]
    fn derived_methods_are_generated_only_for_the_names_a_program_mentions() {
        use std::{collections::BTreeSet, sync::Arc};
        let all = synthesize(SHOP).unwrap();
        let names = |words: &[&str]| -> Option<Arc<BTreeSet<String>>> {
            Some(Arc::new(words.iter().map(|w| w.to_string()).collect()))
        };
        let some = synthesize_with(SHOP, &|| {
            names(&[
                "all_count",
                "by_city_total_prefix1_ordered",
                "all_sum_total",
            ])
        })
        .unwrap();
        // The plain methods are always there; only the derived ones are chosen.
        for plain in [
            "func all(",
            "func by_city_total(",
            "func by_city_total_prefix1(",
            "func by_city_total_between(",
        ] {
            assert!(some.contains(plain), "{plain}");
        }
        for wanted in [
            "func all_count(",
            "func by_city_total_prefix1_ordered(",
            "func all_sum_total(",
        ] {
            assert!(some.contains(wanted), "{wanted}");
        }
        for unwanted in [
            "func all_ordered(",
            "func all_min_total(",
            "func by_city_total_ordered(",
            "func by_city_total_between_ordered(",
            "func between_count(",
        ] {
            assert!(!some.contains(unwanted), "{unwanted}");
        }
        assert!(
            some.len() * 3 < all.len() * 2,
            "{} vs {}",
            some.len(),
            all.len()
        );
        // Nothing mentioned: none of them.
        let none = synthesize_with(SHOP, &|| names(&[])).unwrap();
        assert!(
            !none.contains("_ordered(") && !none.contains("_count(") && !none.contains("_sum_")
        );
        // The words a file mentions are those that could name one.
        let words = mentioned_names(
            "let a = Orders.all_count(txn) + Orders.by_x_sum_total(txn); let b = other(1);",
        );
        assert_eq!(
            words.into_iter().collect::<Vec<_>>(),
            ["all_count", "by_x_sum_total"]
        );
    }

    #[test]
    fn a_misused_declaration_is_a_diagnostic_at_the_declaration() {
        let d = diagnostics("table T { id: i64 }");
        assert!(d.contains("table `T` has no primary key"), "{d}");
        let d = diagnostics("table T { key id: i64, name: Vec3, index n(nam) }");
        assert!(
            d.contains("has type `Vec3`") && d.contains("`nam`, which is not a column"),
            "{d}"
        );
    }
}

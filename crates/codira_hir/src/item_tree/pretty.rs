//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use std::{fmt, fmt::Write};

use crate::{
    item_tree::{
        Const, Fields, Function, GenericParamData, Impl, Import, ItemTree, LocalItemTreeId,
        ModItem, Param, RawVisibilityId, Struct, TypeAlias,
    },
    path::ImportAlias,
    pretty::{print_path, print_type_ref},
    type_ref::{LocalTypeRefId, TypeRefMap},
    visibility::RawVisibility,
    DefDatabase,
};

/// A helper method to print an `ItemTree` to a string.
pub(super) fn print_item_tree(db: &dyn DefDatabase, tree: &ItemTree) -> Result<String, fmt::Error> {
    let mut p = Printer {
        db,
        tree,
        buf: String::new(),
        indent_level: 0,
        needs_indent: true,
    };

    for item in tree.top_level_items() {
        p.print_mod_item(*item)?;
    }

    let mut s = p.buf.trim_end_matches('\n').to_string();
    s.push('\n');
    Ok(s)
}

/// A helper struct for [`print_item_tree`] that keeps track of the current
/// indentation level.
struct Printer<'a> {
    db: &'a dyn DefDatabase,
    tree: &'a ItemTree,
    buf: String,
    indent_level: usize,
    needs_indent: bool,
}

impl Printer<'_> {
    /// Run the specified closure with an increased indentation level.
    fn indented(&mut self, f: impl FnOnce(&mut Self) -> fmt::Result) -> fmt::Result {
        self.indent_level += 1;
        writeln!(self)?;
        f(self)?;
        self.indent_level -= 1;
        self.buf = self.buf.trim_end_matches('\n').to_string();
        Ok(())
    }

    // Add a whitespace to the end of the buffer if the last character is not a
    // newline or space.
    fn whitespace(&mut self) -> fmt::Result {
        match self.buf.chars().next_back() {
            None | Some('\n' | ' ') => {}
            _ => self.buf.push(' '),
        }
        Ok(())
    }

    /// Print a module item to the buffer.
    fn print_mod_item(&mut self, item: ModItem) -> fmt::Result {
        match item {
            ModItem::Function(it) => self.print_function(it),
            ModItem::Struct(it) => self.print_struct(it),
            ModItem::TypeAlias(it) => self.print_type_alias(it),
            ModItem::Const(it) => self.print_const(it),
            ModItem::Import(it) => self.print_use(it),
            ModItem::Impl(it) => self.print_impl(it),
            ModItem::Effect(it) => self.print_effect(it),
            ModItem::Session(it) => {
                let super::Session {
                    name, visibility, ..
                } = &self.tree[it];
                self.print_visibility(*visibility)?;
                writeln!(self, "session {name} {{ .. }}")
            }
            ModItem::Enum(it) => self.print_enum(it),
            ModItem::Trait(it) => {
                let super::Trait {
                    name,
                    visibility,
                    generic_params,
                    assoc_types: _,
                    items,
                    ast_id: _,
                    marker: _,
                } = &self.tree[it];
                self.print_visibility(*visibility)?;
                write!(self, "trait {name}")?;
                if !generic_params.is_empty() {
                    let names: Vec<String> = generic_params.iter().map(|n| n.to_string()).collect();
                    write!(self, "[{}]", names.join(", "))?;
                }
                write!(self, " {{")?;
                self.indented(|this| {
                    for item in items.iter().copied() {
                        this.print_mod_item(item.into())?;
                    }
                    Ok(())
                })?;
                writeln!(self, "}}")
            }
        }
    }

    /// Prints an enum declaration: its name and the names of its variants
    /// (payload types are resolved later, see `item_tree::Enum`).
    fn print_enum(&mut self, it: LocalItemTreeId<super::Enum>) -> fmt::Result {
        let super::Enum {
            name,
            visibility,
            generic_params,
            variants,
            ast_id: _,
        } = &self.tree[it];
        self.print_visibility(*visibility)?;
        write!(self, "enum {name}")?;
        if !generic_params.is_empty() {
            let names: Vec<String> = generic_params.iter().map(ToString::to_string).collect();
            write!(self, "[{}]", names.join(", "))?;
        }
        write!(self, " {{")?;
        for (idx, variant) in variants.iter().enumerate() {
            if idx > 0 {
                write!(self, ",")?;
            }
            write!(self, " {variant}")?;
        }
        writeln!(self, " }}")
    }

    /// Prints an effect declaration: its name and the names of its
    /// operations (signatures are resolved later, see `item_tree::Effect`).
    fn print_effect(&mut self, it: LocalItemTreeId<super::Effect>) -> fmt::Result {
        let super::Effect {
            name,
            visibility,
            ops,
            ast_id: _,
        } = &self.tree[it];
        self.print_visibility(*visibility)?;
        write!(self, "effect {name} {{")?;
        for (idx, op) in ops.iter().enumerate() {
            if idx > 0 {
                write!(self, ",")?;
            }
            write!(self, " {op}")?;
        }
        writeln!(self, " }}")
    }

    /// Prints a use statement to the buffer.
    fn print_use(&mut self, it: LocalItemTreeId<Import>) -> fmt::Result {
        let Import {
            path,
            alias,
            visibility,
            is_glob,
            ast_id: _,
            index: _,
        } = &self.tree[it];
        self.print_visibility(*visibility)?;
        write!(self, "use ")?;
        print_path(self.db, path, self)?;
        if *is_glob {
            write!(self, "::*")?;
        }
        match alias {
            Some(ImportAlias::Alias(name)) => write!(self, " as {name}")?,
            Some(ImportAlias::Underscore) => write!(self, " as _")?,
            None => {}
        }
        writeln!(self, ";")
    }

    /// Prints a type alias to the buffer.
    /// Prints a module-level binding. The initializer is not part of the
    /// item tree (bodies lower separately), so it shows as `= <expr>`;
    /// what *is* printed is the reference set, since that is the edge list
    /// cycle detection consumes and is worth seeing in a snapshot.
    fn print_const(&mut self, it: LocalItemTreeId<Const>) -> fmt::Result {
        let Const {
            name,
            visibility,
            types,
            type_ref,
            references,
            ast_id: _,
        } = &self.tree[it];
        self.print_visibility(*visibility)?;
        write!(self, "let {name}: ")?;
        self.print_type_ref(*type_ref, types)?;
        write!(self, " = <expr>")?;
        if !references.is_empty() {
            let names = references
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            write!(self, "  // refs: {names}")?;
        }
        writeln!(self, ";")
    }

    fn print_type_alias(&mut self, it: LocalItemTreeId<TypeAlias>) -> fmt::Result {
        let TypeAlias {
            name,
            visibility,
            types,
            type_ref,
            ast_id: _,
        } = &self.tree[it];
        self.print_visibility(*visibility)?;
        write!(self, "type {name}")?;
        if let Some(ty) = type_ref {
            write!(self, " = ")?;
            self.print_type_ref(*ty, types)?;
        }
        writeln!(self, ";")
    }

    /// Prints a struct to the buffer.
    fn print_struct(&mut self, it: LocalItemTreeId<Struct>) -> fmt::Result {
        let Struct {
            visibility,
            name,
            types,
            generic_params,
            fields,
            is_data,
            ast_id: _,
        } = &self.tree[it];
        self.print_visibility(*visibility)?;
        if *is_data {
            write!(self, "data ")?;
        }
        write!(self, "struct {name}")?;
        self.print_generic_params(generic_params, types)?;
        match fields {
            Fields::Record(fields) => {
                self.whitespace()?;
                write!(self, "{{")?;
                self.indented(|this| {
                    for field in fields.clone() {
                        let field = &this.tree[field];
                        write!(this, "{}: ", field.name)?;
                        this.print_type_ref(field.type_ref, types)?;
                        writeln!(this, ",")?;
                    }
                    Ok(())
                })?;
                write!(self, "}}")?;
            }
            Fields::Tuple(fields) => {
                write!(self, "(")?;
                self.indented(|this| {
                    for field in fields.clone() {
                        let field = &this.tree[field];
                        this.print_type_ref(field.type_ref, types)?;
                        writeln!(this, ",")?;
                    }
                    Ok(())
                })?;
                write!(self, ")")?;
            }
            Fields::Unit => {}
        };
        if matches!(fields, Fields::Record(_)) {
            writeln!(self)
        } else {
            writeln!(self, ";")
        }
    }

    /// Prints a function to the buffer.
    fn print_function(&mut self, it: LocalItemTreeId<Function>) -> fmt::Result {
        let Function {
            name,
            visibility,
            types,
            generic_params,
            params,
            ret_type,
            effects,
            ast_id: _,
            flags,
        } = &self.tree[it];
        self.print_visibility(*visibility)?;
        if flags.is_extern() {
            write!(self, "extern ")?;
        }
        write!(self, "fn {name}")?;
        self.print_generic_params(generic_params, types)?;
        write!(self, "(")?;
        if !params.is_empty() {
            self.indented(|this| {
                let mut params = params.clone();
                if flags.has_self_param() {
                    // Skip self parameter
                    params.next();

                    write!(this, "self")?;
                    // A trailing comma after `self`, matching this printer's
                    // convention everywhere else (record fields, other
                    // params below) -- without this, `self` ran directly
                    // into the next param's printed type with no separator
                    // at all (e.g. `self, other: Point` printed as
                    // `selfPoint`).
                    writeln!(this, ",")?;
                }

                for param in params {
                    let Param {
                        type_ref,
                        ast_id: _,
                    } = &this.tree[param];
                    this.print_type_ref(*type_ref, types)?;
                    writeln!(this, ",")?;
                }
                Ok(())
            })?;
        }
        write!(self, ") ")?;
        if !effects.is_empty() {
            write!(self, "uses ")?;
            for (i, effect) in effects.iter().enumerate() {
                if i > 0 {
                    write!(self, ", ")?;
                }
                write!(self, "{effect}")?;
            }
            write!(self, " ")?;
        }
        write!(self, "-> ")?;
        self.print_type_ref(*ret_type, types)?;
        writeln!(self, ";")
    }

    /// Prints a `[T, N: usize]`-style generic parameter list, if non-empty.
    fn print_generic_params(
        &mut self,
        generic_params: &[GenericParamData],
        types: &TypeRefMap,
    ) -> fmt::Result {
        if generic_params.is_empty() {
            return Ok(());
        }
        write!(self, "[")?;
        for (i, param) in generic_params.iter().enumerate() {
            if i > 0 {
                write!(self, ", ")?;
            }
            write!(self, "{}", param.name)?;
            if let Some(bound) = param.bound {
                write!(self, ": ")?;
                self.print_type_ref(bound, types)?;
            }
        }
        write!(self, "]")
    }

    /// Prints a [`RawVisibilityId`] to the buffer.
    fn print_visibility(&mut self, vis: RawVisibilityId) -> fmt::Result {
        match &self.tree[vis] {
            RawVisibility::This => Ok(()),
            RawVisibility::Super => write!(self, "pub(super) "),
            RawVisibility::Package => write!(self, "pub(package) "),
            RawVisibility::Public => write!(self, "pub "),
        }
    }

    /// Prints a type reference to the buffer.
    fn print_type_ref(&mut self, type_ref: LocalTypeRefId, map: &TypeRefMap) -> fmt::Result {
        print_type_ref(self.db, map, type_ref, self)
    }

    /// Prints an `impl` block to the buffer.
    fn print_impl(&mut self, it: LocalItemTreeId<Impl>) -> fmt::Result {
        let Impl {
            types,
            self_ty,
            items,
            assoc_types: _,
            ast_id: _,
        } = &self.tree[it];
        write!(self, "impl ")?;
        self.print_type_ref(*self_ty, types)?;
        self.whitespace()?;
        write!(self, "{{")?;
        self.indented(|this| {
            for item in items.iter().copied() {
                this.print_mod_item(item.into())?;
            }
            Ok(())
        })?;
        write!(self, "}}")
    }
}

impl Write for Printer<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for line in s.split_inclusive('\n') {
            if self.needs_indent {
                match self.buf.chars().last() {
                    Some('\n') | None => {}
                    _ => self.buf.push('\n'),
                }
                self.buf.push_str(&"  ".repeat(self.indent_level));
                self.needs_indent = false;
            }

            self.buf.push_str(line);
            self.needs_indent = line.ends_with('\n');
        }

        Ok(())
    }
}

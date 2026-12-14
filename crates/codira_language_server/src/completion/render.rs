//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
mod function;

use codira_hir::{semantics::ScopeDef, HirDisplay, ModuleDef, Ty};
use function::FunctionRender;

use super::{CompletionContext, CompletionItem, CompletionItemKind};
use crate::{completion::item::CompletionRelevance, db::AnalysisDatabase, SymbolKind};

pub(super) fn render_field(ctx: RenderContext<'_>, field: codira_hir::Field) -> CompletionItem {
    Render::new(ctx).render_field(field)
}

pub(super) fn render_fn(
    ctx: RenderContext<'_>,
    local_name: Option<String>,
    func: codira_hir::Function,
) -> Option<CompletionItem> {
    Some(FunctionRender::new(ctx, local_name, func)?.render())
}

pub(super) fn render_resolution(
    ctx: RenderContext<'_>,
    local_name: String,
    resolution: &ScopeDef,
) -> Option<CompletionItem> {
    Render::new(ctx).render_resolution(local_name, resolution)
}

/// Interface for data and methods required for items rendering.
pub(super) struct RenderContext<'a> {
    completion: &'a CompletionContext<'a>,
}

impl<'a> RenderContext<'a> {
    pub(super) fn new(completion: &'a CompletionContext<'a>) -> RenderContext<'a> {
        RenderContext { completion }
    }

    pub(super) fn db(&self) -> &'a AnalysisDatabase {
        self.completion.db
    }
}

/// Generic renderer for completion items.
struct Render<'a> {
    ctx: RenderContext<'a>,
}

impl<'a> Render<'a> {
    fn new(ctx: RenderContext<'a>) -> Render<'a> {
        Render { ctx }
    }

    /// Constructs a `CompletionItem` for a resolved name.
    fn render_resolution(
        self,
        local_name: String,
        resolution: &ScopeDef,
    ) -> Option<CompletionItem> {
        use codira_hir::ModuleDef::{
            Const, Effect, Enum, Function, Module, PrimitiveType, Session, Struct, Trait, TypeAlias,
        };

        let kind = match resolution {
            ScopeDef::ModuleDef(Module(_)) => CompletionItemKind::SymbolKind(SymbolKind::Module),
            ScopeDef::ModuleDef(Function(func)) => {
                return render_fn(self.ctx, Some(local_name), *func)
            }
            ScopeDef::ModuleDef(PrimitiveType(_)) => CompletionItemKind::BuiltinType,
            ScopeDef::ModuleDef(Struct(_)) => CompletionItemKind::SymbolKind(SymbolKind::Struct),
            // A session is a named type with no fields of its own; the
            // closest symbol kind editors know is a type alias.
            // A trait names a set of methods rather than a type; editors
            // have no closer kind for it here either.
            ScopeDef::ModuleDef(TypeAlias(_) | Session(_) | Trait(_)) => {
                CompletionItemKind::SymbolKind(SymbolKind::TypeAlias)
            }
            ScopeDef::ModuleDef(Effect(_)) => CompletionItemKind::SymbolKind(SymbolKind::Effect),
            ScopeDef::ModuleDef(Enum(_)) => CompletionItemKind::SymbolKind(SymbolKind::Enum),
            ScopeDef::ModuleDef(Const(_)) => CompletionItemKind::SymbolKind(SymbolKind::Local),
            ScopeDef::ImplSelfType(_) => CompletionItemKind::SymbolKind(SymbolKind::SelfParam),
            ScopeDef::Local(_) => CompletionItemKind::SymbolKind(SymbolKind::Local),
            ScopeDef::Unknown => {
                let item =
                    CompletionItem::builder(CompletionItemKind::UnresolvedReference, local_name)
                        .finish();
                return Some(item);
            }
        };

        let mut item = CompletionItem::builder(kind, local_name);

        let mut set_item_relevance = |ty: Ty| {
            if !ty.is_unknown() {
                item.set_detail(ty.display(self.ctx.db()).to_string());
            }

            item.set_relevance(CompletionRelevance {
                is_local: matches!(resolution, ScopeDef::Local(_)),
            });
        };

        match resolution {
            ScopeDef::Local(local) => set_item_relevance(local.ty(self.ctx.db())),
            ScopeDef::ModuleDef(ModuleDef::Struct(st)) => set_item_relevance(st.ty(self.ctx.db())),
            ScopeDef::ModuleDef(ModuleDef::Enum(e)) => set_item_relevance(e.ty(self.ctx.db())),
            ScopeDef::ModuleDef(ModuleDef::Const(c)) => set_item_relevance(c.ty(self.ctx.db())),
            ScopeDef::ModuleDef(ModuleDef::PrimitiveType(pt)) => {
                set_item_relevance(pt.ty(self.ctx.db()));
            }
            ScopeDef::ImplSelfType(imp) => set_item_relevance(imp.self_ty(self.ctx.db())),
            ScopeDef::Unknown
            | ScopeDef::ModuleDef(
                ModuleDef::Module(_)
                | ModuleDef::Function(_)
                | ModuleDef::TypeAlias(_)
                | ModuleDef::Effect(_)
                | ModuleDef::Session(_)
                | ModuleDef::Trait(_),
            ) => (),
        }

        Some(item.finish())
    }

    /// Constructs a `CompletionItem` for a field.
    fn render_field(&mut self, field: codira_hir::Field) -> CompletionItem {
        let name = field.name(self.ctx.db());
        CompletionItem::builder(SymbolKind::Field, name.to_string())
            .with_detail(field.ty(self.ctx.db()).display(self.ctx.db()).to_string())
            .finish()
    }
}

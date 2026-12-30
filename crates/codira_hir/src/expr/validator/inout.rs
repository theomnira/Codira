//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The declaration-level rules of in-place parameters (`inout`/`mut`): a
//!   function with one is not used as a function value (a function type cannot
//!   say which parameters are in place), and is not called by `spawn` (the
//!   spawning code keeps running and could use the variable while the task
//!   changes it). The call-site rules -- and the aliasing rule that makes
//!   in-place parameters sound -- are in `ty::infer::inout`.

use super::ExprValidator;
use crate::{
    code_model::StructMemoryKind,
    diagnostics::ExprError,
    expr::{Expr, ExprId},
    ids::Lookup,
    CallableDef, DiagnosticSink, Function, HasSource, TyKind,
};

impl ExprValidator<'_> {
    pub(super) fn validate_inout(&self, sink: &mut DiagnosticSink<'_>) {
        let file = self.func.source(self.db).file_id;
        let push = |sink: &mut DiagnosticSink<'_>, node, message: String| {
            sink.push(ExprError {
                file,
                node,
                message,
            });
        };

        if self.func.data(self.db).has_inout_params()
            && (self.func.is_extern(self.db) || self.func.is_inline_asm(self.db))
        {
            let source = self.func.source(self.db).value;
            let node = codira_syntax::ast::NameOwner::name(&source).map_or_else(
                || codira_syntax::SyntaxNodePtr::new(codira_syntax::ast::AstNode::syntax(&source)),
                |n| codira_syntax::SyntaxNodePtr::new(codira_syntax::ast::AstNode::syntax(&n)),
            );
            push(
                sink,
                node,
                format!(
                    "`{}` takes a parameter in place, so it cannot be `extern` or `@asm`: \
                     foreign code and inline assembly take values, not places",
                    self.func.name(self.db)
                ),
            );
        }

        let in_trait = match self.func.id.lookup(self.db).container {
            crate::ids::ItemContainerId::TraitId(_) => true,
            crate::ids::ItemContainerId::ImplId(impl_id) => {
                crate::traits::is_trait_impl(self.db, impl_id)
            }
            crate::ids::ItemContainerId::ModuleId(_) => false,
        };
        if self.func.data(self.db).has_inout_params() && in_trait {
            let source = self.func.source(self.db).value;
            let node = codira_syntax::ast::NameOwner::name(&source).map_or_else(
                || codira_syntax::SyntaxNodePtr::new(codira_syntax::ast::AstNode::syntax(&source)),
                |n| codira_syntax::SyntaxNodePtr::new(codira_syntax::ast::AstNode::syntax(&n)),
            );
            push(
                sink,
                node,
                format!(
                    "`{}` takes a parameter in place, so it cannot be a trait method yet: a \
                     call through a trait or a trait object cannot pass a place",
                    self.func.name(self.db)
                ),
            );
        }

        // `inout self`: a value struct's own methods only. A class's
        // instance is already the caller's (its fields are shared), and a
        // trait method was refused above.
        if self.func.data(self.db).inout_self() && !in_trait {
            let value_struct = self.body.self_param().is_some_and(|&(pat, _)| {
                matches!(
                    self.infer[pat].interned(),
                    TyKind::Struct(s, _) if s.data(self.db).memory_kind != StructMemoryKind::Gc
                )
            });
            if !value_struct {
                let source = self.func.source(self.db).value;
                let node = codira_syntax::ast::NameOwner::name(&source).map_or_else(
                    || {
                        codira_syntax::SyntaxNodePtr::new(codira_syntax::ast::AstNode::syntax(
                            &source,
                        ))
                    },
                    |n| codira_syntax::SyntaxNodePtr::new(codira_syntax::ast::AstNode::syntax(&n)),
                );
                push(
                    sink,
                    node,
                    format!(
                        "`{}` takes its receiver in place (`inout self`), which only a method of \
                         a value struct can: a class's instance is already shared with the \
                         caller, so plain `self` changes it",
                        self.func.name(self.db)
                    ),
                );
            }
        }

        for (id, expr) in self.body.exprs() {
            if let Some(f) = self.infer.function_value(id) {
                if f.data(self.db).has_inout_params() {
                    self.report(
                        sink,
                        file,
                        id,
                        format!(
                            "`{}` takes a parameter in place, so it cannot be used as a function \
                         value: a function type cannot say which parameters are in place",
                            f.name(self.db)
                        ),
                    );
                }
            }
            if let Expr::Spawn { call } = expr {
                if let Some(f) = self.callee_of(*call) {
                    if f.data(self.db).has_inout_params() {
                        self.report(
                            sink,
                            file,
                            id,
                            format!(
                                "`{}` takes a parameter in place, so it cannot be `spawn`ed: the \
                             spawning code keeps running and could use the variable while the \
                             task changes it",
                                f.name(self.db)
                            ),
                        );
                    }
                }
            }
        }
    }

    fn callee_of(&self, call: ExprId) -> Option<Function> {
        match &self.body[call] {
            Expr::Call { callee, .. } => match self.infer[*callee].as_callable_def() {
                Some(CallableDef::Function(f)) => Some(f),
                _ => None,
            },
            Expr::MethodCall { .. } => self.infer.method_resolution(call).map(Function::from),
            _ => None,
        }
    }

    fn report(
        &self,
        sink: &mut DiagnosticSink<'_>,
        file: codira_hir_input::FileId,
        expr: ExprId,
        message: String,
    ) {
        if let Some(node) = self.body_source_map.expr_syntax(expr).map(|ptr| {
            ptr.value
                .either(|it| it.syntax_node_ptr(), |it| it.syntax_node_ptr())
        }) {
            sink.push(ExprError {
                file,
                node,
                message,
            });
        }
    }
}

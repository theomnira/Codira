//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: October 14, 2026
//!
//! Functionality:
//! - The rules that make `scope`, `spawn` and channels memory- and race-safe
//!   (see `crate::expr::tasks` for the model).
//!
//! # Rules
//!
//! * `spawn` appears inside a `scope { .. }` of the same function (a handler
//!   arm is a function of its own), so there is always a scope to join it.
//! * `spawn` takes a direct call `f(args)` to a function of the same module (a
//!   generic one when the type parameters its arguments use are bounded by
//!   `Send`) that declares no effects (a task has no handler to perform
//!   through), and every parameter of `f` is a value that may cross between
//!   tasks (`crate::send`: scalars, `String`s, arrays -- copied at the crossing
//!   -- records, tuples, optionals, enums and frozen classes, and objects with
//!   `var` fields that are moved to the task, `crate::moves`) or a `Channel[T]`
//!   or session endpoint. Nothing mutable is shared, so tasks cannot race on
//!   memory.
//! * `channel(capacity)` appears only as the initializer of `let name = ..`
//!   inside a `scope`, and carries values that may cross between tasks. The
//!   channel belongs to that scope and is freed when it ends, after every task
//!   of the scope has finished.
//! * `channels(count, capacity)` follows the rules of `channel`: only as the
//!   initializer of a `let` inside a `scope`. The `Channels[T]` is only
//!   indexed, asked its `len()`, or passed to a function or to `spawn`, and
//!   `channels[i]` is a channel like any other.
//! * A channel value is only ever *used*: as the operand of `<-`, or as an
//!   argument passed to a function or to `spawn`. It is never stored, returned,
//!   copied into another binding, or made the value of a block. Bindings are
//!   lexical, so a channel cannot be named after its scope ends, and a function
//!   it is passed to cannot keep it (no return, no field, no array can hold
//!   one); a task it is passed to is joined no later than the scope that owns
//!   the channel. A `select` arm's channel is a use like `<-`.
//! * Session endpoints (`expr::session`) follow the same "only used" rule, with
//!   `.choose(..)` and `offer` as further uses; `S.open()` appears only inside
//!   a `scope`, which owns the pair; a spawned function may take endpoints. The
//!   protocol checker's findings are reported here too.
//! * A `select` has at least one arm -- with none it would wait forever -- and
//!   at most one `default`. Every other arm is a channel operation (`name =
//!   <-ch`, `<-ch` or `ch <- value`), and only a receive binds a name.
//! * `group { .. }` is a `scope` whose tasks return values. A `spawn` belongs
//!   to the innermost `scope` or `group` around it. A group's tasks take values
//!   that may cross (as above) but no channels or endpoints: the group does not
//!   start the tasks after a failed one, and a task that never runs must not
//!   leave a sibling waiting on a channel. A group spawns at least one task
//!   (its value's type comes from them), and its tasks return a value -- not
//!   `()` (that is a `scope`), not a `secret` (the value crosses to the joining
//!   task outside the secrecy checker's sight), not a channel or endpoint. Any
//!   other result type is allowed: a task's arguments are copies, frozen
//!   objects or objects moved to it, and module-level state is read-only (a
//!   lazily initialised `let` of a shareable type), so anything mutable its
//!   result refers to was made by the task or moved to it, and the task has
//!   finished when the result is read -- the result is moved, never shared.
//!   Channels and sessions are still created only inside a `scope` (the one
//!   that owns them), which may enclose the group.
//! * A closure is a function of its own: a `scope` around the literal does not
//!   cover a `spawn` in its body. `spawn` never runs a function *value* (a
//!   closure, or a named function passed around as a value): a closure carries
//!   captured references, and nothing proves those safe to share with another
//!   task.
use std::sync::Arc;

use rustc_hash::FxHashSet;

use super::ExprValidator;
use crate::{
    diagnostics::{DiagnosticSink, EffectError},
    resolve::{resolver_for_expr, ValueNs},
    BuiltinFn, Expr, ExprId, HasSource, HirDisplay, Pat, SelectArm, SelectOp, Statement, Ty,
    TyKind,
};

/// The innermost `scope` or `group` around an expression, in the same
/// function.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskOwner {
    None,
    Scope,
    Group,
}

/// Whether `ty` mentions a type that may not be a group task's result.
fn bad_group_result(ty: &Ty) -> Option<&'static str> {
    let mut found = None;
    crate::TypeWalk::walk(ty, &mut |ty: &Ty| {
        if matches!(
            ty.interned(),
            TyKind::Channel(_) | TyKind::Channels(_) | TyKind::Session(..)
        ) {
            found = Some("a channel or session endpoint");
        }
    });
    found
}

/// Why values of `ty` may not be passed to a task, if they may not.
fn task_argument_problem(
    db: &dyn crate::HirDatabase,
    ty: &Ty,
    in_group: bool,
    env: &crate::traits::GenericBounds,
) -> Option<String> {
    match ty.interned() {
        TyKind::Channel(_) | TyKind::Channels(_) | TyKind::Session(..) if in_group => Some(
            "a channel or session endpoint: the group does not start the tasks after a failed \
             one, and one that never runs must not leave another waiting on a channel (spawn \
             it in a `scope` instead)"
                .to_string(),
        ),
        // A channel's element type is checked where the channel is made.
        TyKind::Channel(_) | TyKind::Channels(_) | TyKind::Session(..) => None,
        _ => crate::send::crossing_in(db, ty, env).err(),
    }
}

impl ExprValidator<'_> {
    /// Checks the rules described in the module documentation.
    pub(super) fn validate_tasks(&self, sink: &mut DiagnosticSink<'_>) {
        let uses_tasks = self.body.exprs().any(|(id, e)| {
            matches!(
                e,
                Expr::Scope { .. }
                    | Expr::Group { .. }
                    | Expr::Spawn { .. }
                    | Expr::ChannelSend { .. }
                    | Expr::ChannelReceive { .. }
                    | Expr::Select { .. }
                    | Expr::Offer { .. }
            ) || matches!(
                self.infer.builtin_call(id),
                Some(BuiltinFn::Channel | BuiltinFn::Channels)
            ) || matches!(
                self.infer[id].interned(),
                TyKind::Channel(_) | TyKind::Channels(_) | TyKind::Session(..)
            ) || crate::expr::opened_session(self.db, &self.body, id).is_some()
        });
        // A function value would let an endpoint out of the checker's sight.
        for (expr, _) in self.body.exprs() {
            let holds_endpoint = matches!(
                self.infer[expr].interned(),
                TyKind::Function(substs, _)
                    if substs.iter().any(|ty| matches!(ty.interned(), TyKind::Session(..)))
            );
            if holds_endpoint {
                self.push_task_error(
                    expr,
                    "a function value cannot take or return a session endpoint: pass the \
                     endpoint to a named function of its session type instead"
                        .to_string(),
                    sink,
                );
            }
        }
        // An endpoint parameter that is never used still has a protocol to
        // finish, so the checker's findings are reported either way.
        for (expr, message) in &self.db.session_flow(self.body.owner()).errors {
            self.push_task_error(*expr, message.clone(), sink);
        }
        // Deadlock freedom for sessions (see `expr::deadlock`).
        for (expr, message) in crate::expr::deadlock::session_graph_errors(self.db, &self.body) {
            self.push_task_error(expr, message, sink);
        }
        if !uses_tasks {
            return;
        }
        let mut allowed = FxHashSet::default();
        self.validate_task_exprs(
            self.body.body_expr(),
            false,
            TaskOwner::None,
            &mut allowed,
            sink,
        );

        // Every channel-typed expression must be one of the uses collected
        // above.
        for (expr, _) in self.body.exprs() {
            if self.body.contracts().ghost_exprs.contains(&expr) {
                continue;
            }
            if matches!(self.infer[expr].interned(), TyKind::Session(..))
                && !allowed.contains(&expr)
            {
                self.push_task_error(
                    expr,
                    "a session endpoint can only be used with `<-`, `.choose(..)` or `offer`, or \
                     passed to a function or to `spawn`: it is linear, so it cannot be copied, \
                     stored or returned"
                        .to_string(),
                    sink,
                );
            }
            if matches!(self.infer[expr].interned(), TyKind::Channel(_)) && !allowed.contains(&expr)
            {
                self.push_task_error(
                    expr,
                    "a channel can only be used with `<-`, passed to a function or to `spawn`, \
                     or created by `let name = channel(capacity)`: it lives only as long as its \
                     `scope`, so it cannot be stored, returned or copied"
                        .to_string(),
                    sink,
                );
            }
            if matches!(self.infer[expr].interned(), TyKind::Channels(_))
                && !allowed.contains(&expr)
            {
                self.push_task_error(
                    expr,
                    "an array of channels can only be indexed, asked its `len()`, passed to a \
                     function or to `spawn`, or created by `let name = channels(count, \
                     capacity)`: it lives only as long as its `scope`, so it cannot be stored, \
                     returned or copied"
                        .to_string(),
                    sink,
                );
            }
        }
    }

    /// `channel <- value` (or a `select` send arm) on a channel whose
    /// elements cross only by a move (`crate::moves`): `value` must be moved.
    fn validate_moved_send(&self, channel: ExprId, value: ExprId, sink: &mut DiagnosticSink<'_>) {
        let TyKind::Channel(element) = self.infer[channel].interned() else {
            return;
        };
        if element.is_unknown()
            || crate::send::crossing_in(self.db, element, &self.bounds()).is_ok()
        {
            return;
        }
        if crate::send::crossing_moved(self.db, element).is_err() {
            return; // reported where the channel is made
        }
        if !self.db.crossing_moves(self.func).is_moved(value) {
            self.push_task_error(
                value,
                format!(
                    "a `Channel[{}]` carries objects with `var` fields, so every value sent on it \
                     must be moved: a binding made right here (`let x = {} {{ .. }}`), never \
                     copied, sent as its last use",
                    element.display(self.db),
                    element.display(self.db)
                ),
                sink,
            );
        }
    }

    /// Notes `expr` as a use of the channel it names: a binding of one, or
    /// `channels[i]` of a binding of an array of them.
    fn allow_channel(&self, expr: ExprId, allowed: &mut FxHashSet<ExprId>) {
        let names_one = match &self.body[expr] {
            Expr::Path(_) => true,
            Expr::Index { base, .. } => {
                matches!(self.infer[*base].interned(), TyKind::Channels(_))
                    && matches!(self.body[*base], Expr::Path(_))
            }
            _ => false,
        };
        if names_one {
            allowed.insert(expr);
        }
    }

    /// The bounds that hold in the body being validated.
    fn bounds(&self) -> Arc<crate::traits::GenericBounds> {
        self.db.function_bounds(self.func.id)
    }

    fn push_task_error(&self, expr: ExprId, message: String, sink: &mut DiagnosticSink<'_>) {
        if let Some(node) = self.expr_node(expr) {
            sink.push(EffectError {
                file: self.func.source(self.db).file_id,
                node,
                message,
            });
        }
    }

    /// Walks the executable tree. `in_scope` tells whether a `scope` of this
    /// function encloses `expr`, and `owner` what the innermost `scope` or
    /// `group` around it is; `allowed` collects the channel-typed
    /// expressions that are legitimate uses.
    fn validate_task_exprs(
        &self,
        expr: ExprId,
        in_scope: bool,
        owner: TaskOwner,
        allowed: &mut FxHashSet<ExprId>,
        sink: &mut DiagnosticSink<'_>,
    ) {
        let mut in_scope = in_scope;
        let mut owner = owner;
        match &self.body[expr] {
            Expr::Scope { .. } => {
                in_scope = true;
                owner = TaskOwner::Scope;
            }
            Expr::Group { .. } => {
                owner = TaskOwner::Group;
                self.validate_group(expr, sink);
            }
            Expr::Handle { body, arms } => {
                // An arm is a function of its own: a scope around the
                // `handle` cannot join a task the arm spawns.
                self.validate_task_exprs(*body, in_scope, owner, allowed, sink);
                for arm in arms {
                    self.validate_task_exprs(arm.body, false, TaskOwner::None, allowed, sink);
                }
                return;
            }
            Expr::Closure { body, .. } => {
                self.validate_task_exprs(*body, false, TaskOwner::None, allowed, sink);
                return;
            }
            Expr::Spawn { call } => {
                if owner == TaskOwner::None {
                    self.push_task_error(
                        expr,
                        "`spawn` must be inside a `scope { .. }` or `group { .. }` block: the \
                         block is what waits for the task to finish"
                            .to_string(),
                        sink,
                    );
                }
                self.validate_spawned_call(*call, owner == TaskOwner::Group, sink);
            }
            Expr::ChannelSend { channel, value } => {
                self.allow_channel(*channel, allowed);
                self.validate_moved_send(*channel, *value, sink);
            }
            Expr::ChannelReceive { channel } => self.allow_channel(*channel, allowed),
            // Indexing an array of channels uses it; the channel that comes
            // out is judged by where it goes.
            Expr::Index { base, .. }
                if matches!(self.infer[*base].interned(), TyKind::Channels(_))
                    && matches!(self.body[*base], Expr::Path(_)) =>
            {
                allowed.insert(*base);
            }
            Expr::Select { arms } => self.validate_select(expr, arms, allowed, sink),
            Expr::Offer { endpoint, .. } => {
                if matches!(self.body[*endpoint], Expr::Path(_)) {
                    allowed.insert(*endpoint);
                }
            }
            Expr::Call { args, .. } | Expr::MethodCall { args, .. } => {
                for &arg in args {
                    self.allow_channel(arg, allowed);
                }
                // `ep.choose(k)`, and `channels.len()`.
                if let Expr::MethodCall { receiver, .. } = &self.body[expr] {
                    if matches!(self.body[*receiver], Expr::Path(_))
                        && (matches!(self.infer[*receiver].interned(), TyKind::Session(..))
                            || self.infer.builtin_call(expr) == Some(BuiltinFn::ChannelsLen))
                    {
                        allowed.insert(*receiver);
                    }
                }
                if crate::expr::opened_session(self.db, &self.body, expr).is_some() && !in_scope {
                    self.push_task_error(
                        expr,
                        "a session must be opened inside a `scope { .. }` block, which owns its \
                         endpoints and frees them when it ends"
                            .to_string(),
                        sink,
                    );
                }
            }
            Expr::Block { statements, .. } => {
                for statement in statements {
                    let Statement::Let {
                        pat,
                        initializer: Some(init),
                        ..
                    } = statement
                    else {
                        continue;
                    };
                    if !matches!(
                        self.infer.builtin_call(*init),
                        Some(BuiltinFn::Channel | BuiltinFn::Channels)
                    ) {
                        continue;
                    }
                    if !matches!(self.body[*pat], Pat::Bind { .. }) {
                        continue;
                    }
                    allowed.insert(*init);
                    if !in_scope {
                        self.push_task_error(
                            *init,
                            "a channel must be created inside a `scope { .. }` block, which owns \
                             it and frees it when it ends"
                                .to_string(),
                            sink,
                        );
                    }
                    if let TyKind::Channel(element) | TyKind::Channels(element) =
                        self.infer[*init].interned()
                    {
                        // A channel of objects that only a move may hand
                        // over: every send on it is checked to be one.
                        let movable = crate::send::crossing_moved(self.db, element).is_ok();
                        if let (Err(why), false) = (
                            crate::send::crossing_in(self.db, element, &self.bounds()),
                            movable,
                        ) {
                            self.push_task_error(
                                *init,
                                format!(
                                    "a channel cannot carry `{}`, because values on it cross \
                                     between tasks: {why}",
                                    element.display(self.db)
                                ),
                                sink,
                            );
                        }
                    }
                }
            }
            _ => {}
        }
        self.body[expr].walk_child_exprs(|child| {
            self.validate_task_exprs(child, in_scope, owner, allowed, sink);
        });
    }

    /// The function `spawn` runs, when `call` names one directly.
    fn spawned_function(&self, call: ExprId) -> Option<crate::Function> {
        match &self.body[call] {
            Expr::Call { callee, .. } => match &self.body[*callee] {
                Expr::Path(path) => resolver_for_expr(self.db, self.body.owner(), *callee)
                    .resolve_path_as_value_fully(self.db, path)
                    .and_then(|(ns, _)| match ns {
                        ValueNs::FunctionId(id) => Some(crate::Function::from(id)),
                        _ => None,
                    }),
                _ => None,
            },
            _ => None,
        }
    }

    /// A `group` spawns at least one task, and what its tasks return can be
    /// handed to the joining task (see the module documentation).
    fn validate_group(&self, group: ExprId, sink: &mut DiagnosticSink<'_>) {
        let spawns = crate::expr::direct_spawns(&self.body, group);
        if spawns.is_empty() {
            self.push_task_error(
                group,
                "a `group` spawns at least one task directly in its block: its value is their \
                 results"
                    .to_string(),
                sink,
            );
            return;
        }
        for spawn in spawns {
            let Expr::Spawn { call } = self.body[spawn] else {
                continue;
            };
            let result = &self.infer[call];
            if result.is_unknown() {
                continue;
            }
            let secret = self
                .spawned_function(call)
                .is_some_and(|f| crate::verify::flow::secret_signature(self.db, f).result);
            let problem = if secret {
                Some("a `secret`, which would reach the joining task as a public value".to_string())
            } else if matches!(result.interned(), TyKind::Tuple(0, _)) {
                Some("nothing (`()`): spawn it in a `scope` instead".to_string())
            } else {
                bad_group_result(result).map(|what| {
                    format!(
                        "{what} (`{}`), which cannot be handed to the task that joins the group",
                        result.display(self.db)
                    )
                })
            };
            if let Some(problem) = problem {
                self.push_task_error(
                    call,
                    format!(
                        "a task in a `group` returns its result, and this one returns {problem}"
                    ),
                    sink,
                );
            }
        }
    }

    /// The `select`-specific rules; collects each arm's channel as a use.
    fn validate_select(
        &self,
        select: ExprId,
        arms: &[SelectArm],
        allowed: &mut FxHashSet<ExprId>,
        sink: &mut DiagnosticSink<'_>,
    ) {
        if arms.is_empty() {
            self.push_task_error(
                select,
                "a `select` with no arms waits forever: give it a channel operation or a \
                 `default` arm"
                    .to_string(),
                sink,
            );
        }
        let mut seen_default = false;
        let mut seen_after = false;
        for arm in arms {
            match arm.op {
                SelectOp::Receive { channel } => self.allow_channel(channel, allowed),
                SelectOp::Send { channel, value } => {
                    self.allow_channel(channel, allowed);
                    self.validate_moved_send(channel, value, sink);
                }
                SelectOp::Default => {
                    if seen_default {
                        self.push_task_error(
                            arm.body,
                            "a `select` has at most one `default` arm".to_string(),
                            sink,
                        );
                    }
                    seen_default = true;
                }
                SelectOp::After { .. } => {
                    if seen_after {
                        self.push_task_error(
                            arm.body,
                            "a `select` has at most one `after` arm: only the shortest wait \
                             could ever run"
                                .to_string(),
                            sink,
                        );
                    }
                    seen_after = true;
                }
                SelectOp::Invalid { expr } => self.push_task_error(
                    expr,
                    "a `select` arm waits on a channel operation or a timer: `name = <-ch -> ..`, \
                     `<-ch -> ..`, `ch <- value -> ..`, `after(millis) -> ..`, or \
                     `default -> ..`"
                        .to_string(),
                    sink,
                ),
            }
            if arm.binding.is_some() && !matches!(arm.op, SelectOp::Receive { .. }) {
                self.push_task_error(
                    arm.body,
                    "only a receive arm binds a name: `name = <-ch -> ..`".to_string(),
                    sink,
                );
            }
        }
        if seen_default && seen_after {
            self.push_task_error(
                select,
                "a `select` with a `default` arm never waits, so its `after` arm could never run"
                    .to_string(),
                sink,
            );
        }
    }

    /// `spawn f(args)`: a direct call to a module-local, effect-free function
    /// whose parameters can cross between tasks (no channel or session
    /// endpoint for a group's task).
    fn validate_spawned_call(&self, call: ExprId, in_group: bool, sink: &mut DiagnosticSink<'_>) {
        let Some(function) = self.spawned_function(call) else {
            if let Expr::Call { callee, .. } = &self.body[call] {
                if matches!(self.infer[*callee].interned(), TyKind::Function(..)) {
                    self.push_task_error(
                        call,
                        "`spawn` cannot run a function value: a closure may carry references \
                         to shared objects, and nothing proves them safe to use from another \
                         task; spawn a named function of this module instead"
                            .to_string(),
                        sink,
                    );
                    return;
                }
            }
            self.push_task_error(
                call,
                "`spawn` takes a call to a function, `spawn f(args)`".to_string(),
                sink,
            );
            return;
        };
        let name = function.name(self.db);
        if function.module(self.db) != self.func.module(self.db)
            || function.is_extern(self.db)
            || function.data(self.db).self_param().is_some()
        {
            self.push_task_error(
                call,
                format!(
                    "`spawn` runs a function of this module, and `{name}` is not one (or is \
                     `extern` or a method)"
                ),
                sink,
            );
            return;
        }
        // A generic function is spawned at the instance its call infers
        // (one trampoline per instance); its parameters are judged by its own
        // bounds -- `T: Send` -- which every call already had to meet.
        let callee_bounds = self.db.function_bounds(function.id);
        if !function.effects(self.db).is_empty() {
            self.push_task_error(
                call,
                format!("`{name}` uses effects, and a task has no handler to perform them through"),
                sink,
            );
        }
        let Some(sig) = function.ty(self.db).callable_sig(self.db) else {
            return;
        };
        let args: &[ExprId] = match &self.body[call] {
            Expr::Call { args, .. } => args,
            _ => &[],
        };
        let moves = self.db.crossing_moves(self.func);
        for (index, param) in sig.params().iter().enumerate() {
            if param.is_unknown() {
                continue;
            }
            // An object moved here (its binding's last use, never copied)
            // may be of a class with `var` fields: the task owns it.
            let moved = args.get(index).is_some_and(|&arg| moves.is_moved(arg));
            if moved && crate::send::crossing_moved(self.db, param).is_ok() {
                continue;
            }
            if let Some(mut problem) =
                task_argument_problem(self.db, param, in_group, &callee_bounds)
            {
                match crate::send::crossing_moved(self.db, param) {
                    Ok(_) => problem.push_str(
                        "; an object of it can still be moved to the task: pass a binding made \
                         right here (`let x = T { .. }`), never copied, as its last use",
                    ),
                    // A class that a move would not admit either: say why.
                    Err(why) if why != problem => {
                        problem.push_str(&format!("; nor can one be moved: {why}"));
                    }
                    Err(_) => {}
                }
                let kind = if in_group {
                    "a task in a `group`"
                } else {
                    "a task"
                };
                self.push_task_error(
                    call,
                    format!(
                        "{kind} cannot be given a `{}` (a parameter of `{name}`): {problem}",
                        param.display(self.db)
                    ),
                    sink,
                );
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::utils::tests::diagnostics;

    fn assert_clean(source: &str) {
        let diags = diagnostics(source);
        assert!(diags.is_empty(), "expected no diagnostics, got:\n{diags}");
    }

    fn assert_reports(source: &str, needle: &str) {
        let diags = diagnostics(source);
        assert!(
            diags.contains(needle),
            "expected a diagnostic containing `{needle}`, got:\n{diags}"
        );
    }

    #[test]
    fn well_formed_tasks_are_clean() {
        assert_clean(
            r"
    func produce(dest: Channel[i64], n: i64) {
        var i = 0;
        while i < n {
            dest <- i;
            i += 1;
        }
    }
    func main() -> i64 {
        scope {
            let ch = channel(4);
            spawn produce(ch, 3);
            let a = <-ch;
            let b = <-ch;
            let c = <-ch;
            a + b + c
        }
    }
    ",
        );
    }

    #[test]
    fn spawn_outside_a_scope() {
        assert_reports(
            "func work(x: i32) {}\nfunc main() { spawn work(1) }",
            "`spawn` must be inside a `scope { .. }` or `group { .. }` block",
        );
    }

    #[test]
    fn well_formed_groups_are_clean() {
        assert_clean(
            r"
    enum Result[T, E] { Ok(T) Err(E) }
    func square(x: i64) -> i64 { x * x }
    func check(x: i64) -> Result[i64, i64] {
        if x < 0 { Result.Err(x) } else { Result.Ok(x) }
    }
    func label(x: i64) -> String { x.to_string() }
    func squares(n: i64) -> [i64] {
        group {
            var i = 0;
            while i < n { spawn square(i); i += 1; }
        }
    }
    func checked(n: i64) -> Result[[i64], i64] {
        group {
            var i = 0;
            while i < n { spawn check(i); i += 1; }
        }
    }
    func labels() -> [String] {
        group { spawn label(1); spawn label(2); }
    }
    func both() -> i64 {
        // A group inside a scope: the channel belongs to the scope.
        scope {
            let ch = channel(1);
            let xs = group { spawn square(2); };
            ch <- xs[0];
            <-ch
        }
    }
    ",
        );
    }

    #[test]
    fn group_tasks_take_only_scalars() {
        assert_reports(
            r"
    func relay(ch: Channel[i64]) -> i64 { <-ch }
    func main() -> i64 {
        scope {
            let ch = channel(1);
            let xs = group { spawn relay(ch); };
            xs[0]
        }
    }
    ",
            "a task in a `group` cannot be given a `Channel[i64]`",
        );
    }

    #[test]
    fn group_tasks_return_a_value() {
        assert_reports(
            "func work(x: i64) {}\nfunc main() { let xs = group { spawn work(1); }; }",
            "a task in a `group` returns its result, and this one returns nothing",
        );
    }

    #[test]
    fn group_task_results_are_not_secret() {
        assert_reports(
            "func work(x: i64) -> secret i64 { x }\nfunc main() { let xs = group { spawn work(1); }; }",
            "this one returns a `secret`",
        );
    }

    #[test]
    fn a_group_spawns_something() {
        assert_reports(
            "func main() { let xs = group { 1 }; }",
            "a `group` spawns at least one task",
        );
    }

    #[test]
    fn group_tasks_return_one_type() {
        assert_reports(
            r"
    func a(x: i64) -> i64 { x }
    func b(x: i64) -> bool { x > 0 }
    func main() { let xs = group { spawn a(1); spawn b(2); }; }
    ",
            "mismatched type",
        );
    }

    #[test]
    fn a_spawn_in_a_closure_in_a_group_is_outside_it() {
        assert_reports(
            r"
    func a(x: i64) -> i64 { x }
    func main() {
        let xs = group {
            spawn a(1);
            let f = func() { spawn a(2); };
        };
    }
    ",
            "`spawn` must be inside a `scope { .. }` or `group { .. }` block",
        );
    }

    #[test]
    fn spawn_needs_a_function_call() {
        assert_reports(
            "func main() { scope { spawn 1 } }",
            "`spawn` takes a call to a function",
        );
    }

    #[test]
    fn spawned_function_takes_values_that_cross() {
        assert_clean(
            r#"
    enum Shape { Circle(f64), Many([Shape]) }
    struct Pair { a: String, b: [i64] }
    class Frozen { let name: String, let size: i64 }
    func work(xs: [i32], s: String, p: Pair, shape: Shape, f: Frozen, o: Frozen?) {}
    func main() {
        scope {
            let p = Pair { a: "a".to_string(), b: [1] };
            let f = Frozen { name: "f".to_string(), size: 1 };
            spawn work([1], "s".to_string(), p, Shape.Circle(1.0), f, nil)
        }
    }
    "#,
        );
    }

    #[test]
    fn a_class_with_a_var_field_cannot_cross() {
        assert_reports(
            "class Counter { var n: i64 }\nfunc work(c: Counter) {}\nfunc main(c: Counter) { scope { spawn work(c) } }",
            "is a class with the field `n`, which is not declared `let`",
        );
        // An unmarked field is not `let` either.
        assert_reports(
            "class Counter { n: i64 }\nfunc work(c: Counter) {}\nfunc main(c: Counter) { scope { spawn work(c) } }",
            "which is not declared `let`",
        );
    }

    #[test]
    fn a_frozen_class_cannot_hold_an_array() {
        assert_reports(
            "class Bag { let items: [i64] }\nfunc work(b: Bag) {}\nfunc main(b: Bag) { scope { spawn work(b) } }",
            "which holds an array: a shared object cannot hold a mutable array",
        );
    }

    #[test]
    fn a_frozen_class_may_refer_to_itself() {
        assert_clean(
            r"
    class Node { let value: i64, let next: Node? }
    func work(n: Node) {}
    func main(n: Node) { scope { spawn work(n) } }
    ",
        );
    }

    #[test]
    fn a_function_value_cannot_cross() {
        assert_reports(
            "func work(f: func(i64) -> i64) {}\nfunc main() { scope { spawn work(func(x: i64) -> i64 { x }) } }",
            "is a function value",
        );
    }

    /// The standard library's marker traits, declared as `std.task.send`
    /// declares them.
    const MARKERS: &str =
        "@marker(send) public trait Send {}\n@marker(share) public trait Share: Send {}\n";

    #[test]
    fn a_generic_task_function_bounded_by_send_is_spawned() {
        assert_clean(&format!(
            "{MARKERS}{}",
            r#"
    func total[T: Send](xs: [T]) -> i64 { xs.len() as i64 }
    func relay[T: Send](a: Channel[T], b: Channel[T]) { let v = <-a; b <- v }
    func both[T: Send](x: T) -> i64 {
        scope { let a = channel(1); let b = channel(1); spawn relay(a, b); a <- x; let y = <-b; 1 }
    }
    func main() -> i64 {
        let r = group { spawn total([1, 2]); spawn total([[3]]); };
        r[0] + both("s".to_string())
    }
    "#
        ));
    }

    #[test]
    fn an_unbounded_type_parameter_does_not_cross() {
        assert_reports(
            "func size[T](xs: [T]) -> i64 { 1 }\nfunc main() { let r = group { spawn size([1]); }; }",
            "`T` is a type parameter that may stand for anything: bound it, `T: Send`",
        );
        assert_reports(
            "func make[T](x: T) { scope { let ch = channel(1); ch <- x; } }",
            "a channel cannot carry `T`",
        );
    }

    #[test]
    fn markers_follow_the_type() {
        assert_reports(
            &format!(
                "{MARKERS}class Counter {{ var n: i64 }}\nfunc total[T: Send](x: T) -> i64 {{ 1 }}\nfunc main(c: Counter) {{ let n = total(c); }}"
            ),
            "the type `Counter` does not implement the trait `Send`",
        );
        // An array crosses, but by a copy: it is `Send`, not `Share`.
        assert_reports(
            &format!("{MARKERS}func keep[T: Share](x: T) -> T {{ x }}\nfunc main() {{ let n = keep([1]); }}"),
            "the type `[i32]` does not implement the trait `Share`",
        );
        assert_clean(&format!(
            "{MARKERS}class Tag {{ let name: String }}\nfunc keep[T: Share](x: T) -> T {{ x }}\nfunc main(t: Tag) {{ let u = keep(t); let s = keep(\"a\".to_string()); }}"
        ));
    }

    #[test]
    fn a_marker_is_not_implemented_by_hand() {
        assert_reports(
            &format!("{MARKERS}struct Mine {{ x: i64 }}\nextend Mine: Send {{}}"),
            "`Send` cannot be implemented by hand",
        );
    }

    #[test]
    fn an_object_moved_to_a_task_may_have_var_fields() {
        assert_clean(
            r#"
    class Counter { var n: i64, var label: String }
    func bump(c: Counter) -> i64 { c.n += 1; c.n }
    func main() -> i64 {
        let c = Counter { n: 1, label: "c".to_string() };
        c.n = 5;
        let r = group { spawn bump(c); };
        r[0]
    }
    "#,
        );
    }

    #[test]
    fn a_move_must_be_the_last_use_of_a_fresh_object() {
        // Used after the crossing.
        assert_reports(
            "class C { var n: i64 }\nfunc f(c: C) -> i64 { c.n }\nfunc main() -> i64 { let c = C { n: 1 }; let r = group { spawn f(c); }; c.n }",
            "an object of it can still be moved to the task",
        );
        // Crossing in a loop: it would cross more than once.
        assert_reports(
            "class C { var n: i64 }\nfunc f(c: C) -> i64 { c.n }\nfunc main() { let c = C { n: 1 }; var k = 0; while k < 2 { let r = group { spawn f(c); }; k += 1; } }",
            "an object of it can still be moved to the task",
        );
        // Copied into another binding first.
        assert_reports(
            "class C { var n: i64 }\nfunc f(c: C) -> i64 { c.n }\nfunc main() { let c = C { n: 1 }; let d = c; let r = group { spawn f(c); }; }",
            "an object of it can still be moved to the task",
        );
        // Not fresh: a parameter.
        assert_reports(
            "class C { var n: i64 }\nfunc f(c: C) -> i64 { c.n }\nfunc main(c: C) { let r = group { spawn f(c); }; }",
            "an object of it can still be moved to the task",
        );
    }

    #[test]
    fn a_moved_object_holds_only_shareable_values() {
        assert_reports(
            "class Bag { var items: [i64] }\nfunc f(b: Bag) -> i64 { 1 }\nfunc main() { let b = Bag { items: [1] }; let r = group { spawn f(b); }; }",
            "nor can one be moved: moving an object of `Bag` needs every field to hold a value that can be shared, and the field `items` holds a `[i64]`",
        );
    }

    #[test]
    fn a_channel_of_objects_with_var_fields_takes_only_moves() {
        assert_clean(
            r#"
    class Job { var done: i64, var name: String }
    func work(inbox: Channel[Job], n: i64) -> i64 {
        var t = 0;
        var i = 0;
        while i < n { let j = <-inbox; j.done += 1; t += j.done; i += 1; }
        t
    }
    func main() -> i64 {
        scope {
            let ch = channel(4);
            spawn work(ch, 2);
            let a = Job { done: 1, name: "a".to_string() };
            ch <- a;
            let b = Job { done: 2, name: "b".to_string() };
            b.done += 1;
            select { ch <- b -> {} };
            0
        }
    }
    "#,
        );
        assert_reports(
            "class Job { var done: i64 }\nfunc main(j: Job) { scope { let ch = channel(1); ch <- j; } }",
            "carries objects with `var` fields, so every value sent on it must be moved",
        );
        assert_reports(
            "class Job { var done: i64 }\nfunc main() -> i64 { scope { let ch = channel(1); let j = Job { done: 1 }; ch <- j; j.done } }",
            "must be moved",
        );
        // In another function the channel was passed to.
        assert_reports(
            "class Job { var done: i64 }\nfunc relay(ch: Channel[Job], j: Job) { ch <- j }",
            "must be moved",
        );
        // Fields that hold arrays: not even a move.
        assert_reports(
            "class Bag { var items: [i64] }\nfunc main() { scope { let ch = channel(1); let b = Bag { items: [1] }; ch <- b; } }",
            "a channel cannot carry `Bag`",
        );
    }

    #[test]
    fn a_let_field_is_set_only_when_built() {
        assert_reports(
            "class C { let n: i64 }\nfunc f(c: C) { c.n = 2 }",
            "cannot assign to the field `n` of `C`: it is declared `let`",
        );
        assert_reports(
            "struct P { x: i64 }\nclass C { let p: P }\nfunc f(c: C) { c.p.x = 2 }",
            "cannot assign to the field `p` of `C`",
        );
        assert_reports(
            "struct P { let x: i64 }\nfunc f() { var p = P { x: 1 }; p.x += 2 }",
            "cannot assign to the field `x` of `P`",
        );
        // An array a `let` field holds is the array's storage.
        assert_clean("class C { let xs: [i64] }\nfunc f(c: C) { c.xs[0] = 2 }");
        assert_clean("class C { var n: i64 }\nfunc f(c: C) { c.n = 2 }");
    }

    #[test]
    fn spawned_function_cannot_use_effects() {
        assert_reports(
            r"
    effect Ask { func ask() -> i32 }
    func work() uses Ask { perform Ask.ask(); }
    func main() { scope { spawn work() } }
    ",
            "uses effects, and a task has no handler",
        );
    }

    #[test]
    fn channel_outside_a_scope() {
        assert_reports(
            "func main() { let ch = channel(1); ch <- 1 }",
            "a channel must be created inside a `scope { .. }` block",
        );
    }

    #[test]
    fn channel_of_values_that_cannot_cross() {
        assert_reports(
            "class C { var n: i64 }\nfunc main(c: C) { scope { let ch = channel(1); ch <- c } }",
            "carries objects with `var` fields, so every value sent on it must be moved",
        );
        assert_clean(
            "func main() -> i64 { scope { let ch = channel(1); ch <- [1, 2]; let xs = <-ch; xs[1] } }",
        );
    }

    #[test]
    fn channel_cannot_escape() {
        assert_reports(
            "func main() { scope { let ch = channel(1); let copy = ch; copy <- 1 } }",
            "a channel can only be used with `<-`",
        );
        assert_reports(
            "func leak(ch: Channel[i32]) -> Channel[i32] { ch }",
            "a channel can only be used with `<-`",
        );
    }

    #[test]
    fn send_to_a_non_channel() {
        assert_reports("func main() { let x = 1; x <- 2 }", "`<-` needs a channel");
    }

    #[test]
    fn well_formed_selects_are_clean() {
        assert_clean(
            r"
    func pump(a: Channel[i64], b: Channel[i64], flags: Channel[bool]) -> i64 {
        var total = 0;
        let x = 3;
        select {
            v = <-a -> total += v,
            <-b -> {},
            flags <- x > 2 -> total += 1,
            default -> total -= 1,
        };
        let picked = select {
            v = <-a -> v,
            w = <-b -> w * 2,
        };
        total + picked
    }
    ",
        );
    }

    #[test]
    fn select_without_arms_waits_forever() {
        assert_reports(
            "func main() { select {} }",
            "a `select` with no arms waits forever",
        );
    }

    #[test]
    fn select_with_two_defaults() {
        assert_reports(
            "func f(a: Channel[i32]) { select { <-a -> {}, default -> {}, default -> {} } }",
            "at most one `default` arm",
        );
    }

    #[test]
    fn select_arm_must_be_a_channel_operation() {
        assert_reports(
            "func g() -> i32 { 1 }\nfunc f() { select { g() -> {} } }",
            "a `select` arm waits on a channel operation",
        );
    }

    #[test]
    fn only_a_receive_arm_binds() {
        assert_reports(
            "func f(a: Channel[i32]) { select { v = a <- 1 -> {} } }",
            "only a receive arm binds a name",
        );
    }

    #[test]
    fn select_arm_types_must_agree() {
        assert_reports(
            "func f(a: Channel[i32]) -> i32 { select { v = <-a -> v, default -> true } }",
            "every `select` arm must have the same type",
        );
    }

    #[test]
    fn select_binding_is_scoped_to_its_arm() {
        let diags = diagnostics(
            "func f(a: Channel[i32]) -> i32 { select { v = <-a -> {}, default -> {} }; v }",
        );
        assert!(!diags.is_empty(), "`v` is not visible after the select");
    }

    #[test]
    fn select_channel_operands_follow_the_channel_rules() {
        assert_reports(
            "func f(a: Channel[i32]) { select { <-a -> {}, default -> {} }; let b = a; }",
            "a channel can only be used with `<-`",
        );
        let diags = diagnostics("func f(a: Channel[i32]) { select { a <- true -> {} } }");
        assert!(!diags.is_empty(), "a `bool` sent on a `Channel[i32]`");
    }

    #[test]
    fn a_select_may_wait_with_a_timer() {
        assert_clean(
            r"
    func main(ms: u64) -> i64 {
        scope {
            let ch = channel(1);
            let a = select { v = <-ch -> v, after(ms) -> 0 };
            let b = select { after(5) -> 1 };
            ch <- a;
            a + b
        }
    }
    ",
        );
    }

    #[test]
    fn a_timer_arm_has_rules() {
        assert_reports(
            "func main() { select { after(1) -> {}, default -> {} } }",
            "its `after` arm could never run",
        );
        assert_reports(
            "func main() { select { after(1) -> {}, after(2) -> {} } }",
            "at most one `after` arm",
        );
        assert_reports(
            "func main() { select { v = after(1) -> {} } }",
            "only a receive arm binds a name",
        );
        assert_reports(
            "func main(ms: i64) { select { after(ms) -> {} } }",
            "mismatched type",
        );
    }

    #[test]
    fn a_secret_cannot_be_a_timeout() {
        assert_reports(
            "func main(ms: secret u64) { select { after(ms) -> {} } }",
            "cannot be the timeout of a `select`",
        );
    }

    #[test]
    fn a_function_may_still_be_called_after() {
        assert_clean("func after(x: i64) -> i64 { x }\nfunc main() -> i64 { after(1) }");
    }

    #[test]
    fn an_array_of_channels_is_used_like_channels() {
        assert_clean(
            r"
    func work(jobs: Channel[i64], done: Channel[i64]) { done <- <-jobs }
    func count[T](all: Channels[T]) -> usize { all.len() }
    func feed(all: Channels[i64], i: usize) { all[i] <- 1 }
    func main(n: usize) -> usize {
        scope {
            let jobs = channels(n, 1)
            let done = channel(8)
            var i: usize = 0
            while i < jobs.len() {
                spawn work(jobs[i], done)
                feed(jobs, i)
                i += 1
            }
            spawn feed(jobs, 0)
            select {
                v = <-jobs[0] -> {},
                jobs[n - 1] <- 2 -> {},
                after(1) -> {},
            }
            count(jobs)
        }
    }
    ",
        );
    }

    #[test]
    fn a_channel_from_an_array_cannot_be_kept() {
        let one = "a channel can only be used with `<-`";
        let all = "an array of channels can only be indexed";
        for (body, needle) in [
            ("let kept = c[0]", one),
            ("let pair = (c[0], 1)", one),
            ("let list = [c[0]]", one),
            ("let copy = c", all),
            ("let either = if true { c } else { c }", all),
        ] {
            assert_reports(
                &format!(
                    "func main() {{ scope {{ let c = channels(2, 1)\n c[0] <- 1\n {body} }} }}"
                ),
                needle,
            );
        }
        assert_reports("func f(c: Channels[i64]) -> Channels[i64] { c }", all);
        assert_reports("func f(c: Channels[i64]) -> Channel[i64] { c[0] }", one);
        assert_reports(
            "struct S { c: Channels[i64] }\nfunc f(c: Channels[i64]) { let s = S { c: c } }",
            all,
        );
    }

    #[test]
    fn an_array_of_channels_has_a_scope() {
        assert_reports(
            "func main() { let c = channels(1, 1)\n c[0] <- 1 }",
            "must be created inside a `scope { .. }` block",
        );
        assert_reports(
            "func f(c: Channels[i64]) {}\nfunc main() { scope { let c = channels(1, 1)\n let g = func() { f(c) } } }",
            "closure cannot capture `c`",
        );
        assert_reports(
            "func w(c: Channels[i64]) -> i64 { 1 }\nfunc main() { scope { let c = channels(1, 1)\n let r = group { spawn w(c) } } }",
            "a task in a `group` cannot be given a `Channels[i64]`",
        );
    }
}

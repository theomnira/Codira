//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Deadlock freedom for sessions, checked at compile time: the graph whose
//!   nodes are tasks and whose edges are sessions (an edge joins the two tasks
//!   holding a pair's endpoints) must stay a forest, no task may wait on an
//!   endpoint whose other end it holds itself, and no task may wait for its
//!   children while it holds an unfinished endpoint into their part of the
//!   graph. This is the connectivity-graph argument of LinearActris (Jacobs,
//!   Balzer, Krebbers, POPL 2024), turned into local checks on each function
//!   body.
//!
//! # The rules, per function
//!
//! The function's task is a node `T`; every endpoint parameter connects `T`
//! to a node of its own outside the function (the other end is held
//! elsewhere); every `spawn` makes a new node, holding the endpoints passed
//! to it; `let (a, b) = S.open()` makes a session both of whose ends `T`
//! holds.
//!
//! 1. **No waiting on oneself.** An operation on an endpoint (`<-`, `.choose`,
//!    `offer`) or passing it to a function `T` runs itself is an error while
//!    `T` still holds the other end of its pair: `T` could wait for itself.
//!    Pass one end to a task first.
//! 2. **No task holds both ends.** A `spawn` may not take both endpoints of one
//!    pair.
//! 3. **No cycles.** A `spawn` is an error when, after it, the graph of the
//!    tasks this function knows about has a cycle: two tasks would be joined by
//!    two paths of sessions, so each side could wait on a different one.
//! 4. **No join into a waiting subtree.** At the end of a `scope` (where `T`
//!    waits for the tasks spawned in it) `T` may not hold an endpoint that was
//!    opened outside the scope (and so may be unfinished) whose other end lies
//!    in the part of the graph reachable from a task of the scope without
//!    passing through `T`.
//!
//! # Why that is enough (for sessions)
//!
//! By induction over the program's steps, the global graph is a forest:
//! `open` adds a session both of whose ends one task holds (a self-loop,
//! which rule 1 keeps from being waited on); a `spawn` adds a node and, by
//! rule 3, no cycle. The endpoint parameters of a function have their other
//! ends in distinct trees of the forest minus the function's task (that is
//! what the spawner's rule 3 checked), so treating each as a separate outside
//! node is exact. In a forest, a set of tasks each blocked on a session
//! operation contains a task whose peer is not blocked on it -- the protocol
//! checker (`expr::session`) guarantees that the two ends of a session do
//! dual things, so a blocked receive is matched by the peer's send unless the
//! peer is itself blocked elsewhere, and following "blocked on" edges in a
//! forest cannot come back. Rule 4 extends this to scope joins, the one
//! other blocking operation between tasks that hold sessions.
//!
//! # What is not covered
//!
//! The guarantee holds for tasks that communicate through sessions only.
//! Channels (and `select`, which waits on channels) are shared by any number
//! of tasks and carry no protocol, so a channel-based program can still
//! deadlock (a receive nobody sends to, a cycle through two channels) and
//! this check says nothing about it; a task that mixes channels and sessions
//! can deadlock through the channels. It also assumes the code between
//! operations terminates (an endless loop is not a deadlock, but blocks its
//! peer just the same), and it is conservative: a `spawn` inside a branch is
//! treated as possibly holding the endpoints of every branch, and a pair
//! opened outside a scope may not cross a join with its other end inside.
use rustc_hash::{FxHashMap, FxHashSet};

use super::{Expr, ExprId, Pat, PatId, Statement};
use crate::{
    expr::session::opened_session,
    resolve::{resolver_for_expr, ValueNs},
    Body, HirDatabase, Name, TyKind,
};

/// A node of the graph: the function's own task, an outside holder of a
/// parameter's other end, or a task spawned here.
type Node = usize;

/// The function's own task.
const SELF: Node = 0;

/// The other end of an endpoint.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Peer {
    /// The other endpoint of a pair opened in this function.
    Local(PatId),
    /// Held outside the function (by this node).
    Outside(Node),
}

#[derive(Clone)]
struct EndpointInfo {
    name: Name,
    peer: Peer,
    /// The `scope` the pair was opened in (`None` for a parameter).
    opened_in: Option<ExprId>,
}

/// Who may hold each endpoint at a point: a set, because a `spawn` in one
/// branch and another in the other leave either possible.
type Holders = FxHashMap<PatId, Vec<Node>>;

struct Checker<'a> {
    db: &'a dyn HirDatabase,
    body: &'a Body,
    endpoints: FxHashMap<PatId, EndpointInfo>,
    next_node: Node,
    /// What each spawned node is, for messages: the spawned function's name.
    node_names: FxHashMap<Node, String>,
    /// The `scope` each spawned node belongs to.
    node_scope: FxHashMap<Node, Option<ExprId>>,
    /// The innermost enclosing `scope`, while walking.
    scopes: Vec<ExprId>,
    errors: Vec<(ExprId, String)>,
    reported: FxHashSet<ExprId>,
}

/// The errors the rules in the module documentation find in `body`.
pub(crate) fn session_graph_errors(db: &dyn HirDatabase, body: &Body) -> Vec<(ExprId, String)> {
    // A constant's initializer opens no session.
    let crate::ids::DefWithBodyId::FunctionId(id) = body.owner() else {
        return Vec::new();
    };
    let function = crate::Function::from(id);
    let mut checker = Checker {
        db,
        body,
        endpoints: FxHashMap::default(),
        next_node: 1,
        node_names: FxHashMap::default(),
        node_scope: FxHashMap::default(),
        scopes: Vec::new(),
        errors: Vec::new(),
        reported: FxHashSet::default(),
    };
    let mut holders = Holders::default();
    if let Some(sig) = function.ty(db).callable_sig(db) {
        for ((pat, _), ty) in body.params().iter().zip(sig.params()) {
            if matches!(ty.interned(), TyKind::Session(..)) {
                let outside = checker.new_node();
                checker.endpoints.insert(
                    *pat,
                    EndpointInfo {
                        name: checker.name_of(*pat),
                        peer: Peer::Outside(outside),
                        opened_in: None,
                    },
                );
                holders.insert(*pat, vec![SELF]);
            }
        }
    }
    let has_open = body
        .exprs()
        .any(|(id, _)| opened_session(db, body, id).is_some());
    if holders.is_empty() && !has_open {
        return Vec::new();
    }
    checker.walk(body.body_expr(), &mut holders);
    checker.errors
}

impl Checker<'_> {
    fn new_node(&mut self) -> Node {
        let node = self.next_node;
        self.next_node += 1;
        node
    }

    fn name_of(&self, pat: PatId) -> Name {
        match &self.body[pat] {
            Pat::Bind { name } => name.clone(),
            _ => Name::missing(),
        }
    }

    fn error(&mut self, at: ExprId, message: String) {
        if self.reported.insert(at) {
            self.errors.push((at, message));
        }
    }

    /// The tracked endpoint `expr` names, if it is a path to one.
    fn endpoint_of(&self, expr: ExprId) -> Option<PatId> {
        let Expr::Path(path) = &self.body[expr] else {
            return None;
        };
        match resolver_for_expr(self.db, self.body.owner(), expr)
            .resolve_path_as_value_fully(self.db, path)?
        {
            (ValueNs::LocalBinding(pat), _) if self.endpoints.contains_key(&pat) => Some(pat),
            _ => None,
        }
    }

    /// The nodes that may hold the other end of `pat`.
    fn peer_holders(&self, pat: PatId, holders: &Holders) -> Vec<Node> {
        match self.endpoints[&pat].peer {
            Peer::Local(other) => holders.get(&other).cloned().unwrap_or_default(),
            Peer::Outside(node) => vec![node],
        }
    }

    /// Rule 1: `T` uses `pat` (an operation, or a call it runs itself).
    fn use_endpoint(&mut self, at: ExprId, pat: PatId, holders: &Holders) {
        if !holders.get(&pat).is_some_and(|h| h.contains(&SELF)) {
            return; // passed on: the session checker reports the use
        }
        if self.peer_holders(pat, holders).contains(&SELF) {
            let info = &self.endpoints[&pat];
            let Peer::Local(other) = info.peer else {
                return;
            };
            let message = format!(
                "`{}` is used while this task also holds `{}`, the other end of its session: \
                 the task could wait for itself; pass `{}` to a task (`spawn`) first",
                info.name, self.endpoints[&other].name, self.endpoints[&other].name
            );
            self.error(at, message);
        }
    }

    /// The edges of the graph: one per session, between every pair of nodes
    /// that may hold its two ends (a session's ends counted once).
    fn edges(&self, holders: &Holders) -> Vec<(Node, Node)> {
        let mut edges = Vec::new();
        let mut pats: Vec<&PatId> = self.endpoints.keys().collect();
        pats.sort_by_key(|pat| u32::from(pat.into_raw()));
        for &pat in pats {
            let info = &self.endpoints[&pat];
            if let Peer::Local(other) = info.peer {
                // Each pair once, from its first endpoint.
                if u32::from(other.into_raw()) < u32::from(pat.into_raw()) {
                    continue;
                }
            }
            let Some(mine) = holders.get(&pat) else {
                continue;
            };
            for &a in mine {
                for b in self.peer_holders(pat, holders) {
                    edges.push((a, b));
                }
            }
        }
        edges
    }

    /// Whether `edges` (self-loops ignored) contain a cycle.
    fn has_cycle(&self, edges: &[(Node, Node)]) -> bool {
        let mut parent: Vec<Node> = (0..self.next_node).collect();
        fn find(parent: &mut [Node], mut x: Node) -> Node {
            while parent[x] != x {
                parent[x] = parent[parent[x]];
                x = parent[x];
            }
            x
        }
        for &(a, b) in edges {
            if a == b {
                continue;
            }
            let (ra, rb) = (find(&mut parent, a), find(&mut parent, b));
            if ra == rb {
                return true;
            }
            parent[ra] = rb;
        }
        false
    }

    /// The nodes connected to `start` without passing through `T`.
    fn component_without_self(&self, start: Node, edges: &[(Node, Node)]) -> FxHashSet<Node> {
        let mut seen = FxHashSet::default();
        if start == SELF {
            return seen;
        }
        let mut stack = vec![start];
        seen.insert(start);
        while let Some(node) = stack.pop() {
            for &(a, b) in edges {
                for (from, to) in [(a, b), (b, a)] {
                    if from == node && to != SELF && seen.insert(to) {
                        stack.push(to);
                    }
                }
            }
        }
        seen
    }

    /// `spawn f(args)`: rules 2 and 3.
    fn spawn(&mut self, spawn: ExprId, call: ExprId, holders: &mut Holders) {
        let Expr::Call { callee, args } = &self.body[call] else {
            return;
        };
        let given: Vec<PatId> = args.iter().filter_map(|&a| self.endpoint_of(a)).collect();
        if given.is_empty() {
            return;
        }
        let name = match &self.body[*callee] {
            Expr::Path(path) => path.to_string(),
            _ => "the task".to_string(),
        };
        let node = self.new_node();
        self.node_names.insert(node, format!("`{name}`"));
        self.node_scope.insert(node, self.scopes.last().copied());
        for &pat in &given {
            if let Peer::Local(other) = self.endpoints[&pat].peer {
                if given.contains(&other) {
                    let message = format!(
                        "this task would hold both `{}` and `{}`, the two ends of one session: \
                         it could wait for itself",
                        self.endpoints[&pat].name, self.endpoints[&other].name
                    );
                    self.error(spawn, message);
                    return;
                }
            }
        }
        for &pat in &given {
            holders.insert(pat, vec![node]);
        }
        if self.has_cycle(&self.edges(holders)) {
            let names: Vec<String> = given
                .iter()
                .map(|pat| format!("`{}`", self.endpoints[pat].name))
                .collect();
            self.error(
                spawn,
                format!(
                    "giving {} to this task would connect it to the others by two paths of \
                     sessions, so each side could wait on a different one (a deadlock): the \
                     tasks and sessions must form a tree -- give a task endpoints of sessions \
                     whose other ends are held by unconnected tasks",
                    names.join(" and ")
                ),
            );
        }
    }

    /// The end of `scope`: rule 4.
    fn join(&mut self, scope: ExprId, holders: &Holders) {
        let children: Vec<Node> = self
            .node_scope
            .iter()
            .filter(|(_, s)| **s == Some(scope))
            .map(|(node, _)| *node)
            .collect();
        if children.is_empty() {
            return;
        }
        let edges = self.edges(holders);
        let mut reachable = FxHashSet::default();
        for child in children {
            reachable.extend(self.component_without_self(child, &edges));
        }
        let mut pats: Vec<PatId> = self.endpoints.keys().copied().collect();
        pats.sort_by_key(|pat| u32::from(pat.into_raw()));
        for pat in pats {
            if !holders.get(&pat).is_some_and(|h| h.contains(&SELF)) {
                continue;
            }
            let info = self.endpoints[&pat].clone();
            if info.opened_in == Some(scope) {
                // Finished before the block that opened it ended.
                continue;
            }
            if self
                .peer_holders(pat, holders)
                .iter()
                .any(|node| reachable.contains(node))
            {
                self.error(
                    scope,
                    format!(
                        "this `scope` waits for its tasks while this task holds `{}`, whose \
                         other end one of them can reach: they could wait for each other; \
                         finish `{}` before the scope ends, or open its session inside the scope",
                        info.name, info.name
                    ),
                );
            }
        }
    }

    /// Walks `expr` in evaluation order.
    fn walk(&mut self, expr: ExprId, holders: &mut Holders) {
        let body = self.body;
        match &body[expr] {
            Expr::Closure { .. } => {}
            Expr::Spawn { call } => {
                if let Expr::Call { args, .. } = &body[*call] {
                    for &arg in args {
                        if self.endpoint_of(arg).is_none() {
                            self.walk(arg, holders);
                        }
                    }
                }
                self.spawn(expr, *call, holders);
            }
            Expr::Scope { body: inner } => {
                self.scopes.push(expr);
                self.walk(*inner, holders);
                self.scopes.pop();
                self.join(expr, holders);
            }
            Expr::ChannelSend { channel, value } => {
                self.walk(*value, holders);
                if let Some(pat) = self.endpoint_of(*channel) {
                    self.use_endpoint(expr, pat, holders);
                }
            }
            Expr::ChannelReceive { channel } => {
                if let Some(pat) = self.endpoint_of(*channel) {
                    self.use_endpoint(expr, pat, holders);
                }
            }
            Expr::Offer { endpoint, branches } => {
                if let Some(pat) = self.endpoint_of(*endpoint) {
                    self.use_endpoint(expr, pat, holders);
                }
                let branches: Vec<Option<ExprId>> = branches.iter().copied().map(Some).collect();
                self.alternatives(&branches, holders);
            }
            Expr::MethodCall { receiver, args, .. } => {
                if let Some(pat) = self.endpoint_of(*receiver) {
                    self.use_endpoint(expr, pat, holders);
                } else {
                    self.walk(*receiver, holders);
                }
                for &arg in args {
                    match self.endpoint_of(arg) {
                        Some(pat) => self.use_endpoint(arg, pat, holders),
                        None => self.walk(arg, holders),
                    }
                }
            }
            Expr::Call { callee, args } => {
                self.walk(*callee, holders);
                for &arg in args {
                    match self.endpoint_of(arg) {
                        // `T` runs the callee, which takes the endpoint over.
                        Some(pat) => self.use_endpoint(arg, pat, holders),
                        None => self.walk(arg, holders),
                    }
                }
            }
            Expr::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.walk(*condition, holders);
                self.alternatives(&[Some(*then_branch), *else_branch], holders);
            }
            Expr::Match {
                expr: scrutinee,
                arms,
                ..
            } => {
                self.walk(*scrutinee, holders);
                let branches: Vec<Option<ExprId>> = arms.iter().map(|arm| Some(arm.expr)).collect();
                self.alternatives(&branches, holders);
            }
            Expr::Select { arms } => {
                for arm in arms {
                    for operand in arm.operands() {
                        self.walk(operand, holders);
                    }
                }
                let branches: Vec<Option<ExprId>> = arms.iter().map(|arm| Some(arm.body)).collect();
                self.alternatives(&branches, holders);
            }
            Expr::Block { statements, tail } => {
                for statement in statements {
                    match statement {
                        Statement::Let {
                            pat,
                            initializer: Some(init),
                            ..
                        } if opened_session(self.db, body, *init).is_some() => {
                            self.open(*pat, holders);
                        }
                        Statement::Let {
                            initializer: Some(init),
                            ..
                        }
                        | Statement::Expr(init) => self.walk(*init, holders),
                        Statement::Let { .. } => {}
                    }
                }
                if let Some(tail) = tail {
                    self.walk(*tail, holders);
                }
            }
            other => {
                let mut children = Vec::new();
                other.walk_child_exprs(|child| children.push(child));
                for child in children {
                    self.walk(child, holders);
                }
            }
        }
    }

    /// `let (a, b) = S.open()`.
    fn open(&mut self, pat: PatId, holders: &mut Holders) {
        let Pat::Tuple(pats) = &self.body[pat] else {
            return;
        };
        let [a, b] = pats[..] else {
            return;
        };
        let scope = self.scopes.last().copied();
        for (me, other) in [(a, b), (b, a)] {
            self.endpoints.insert(
                me,
                EndpointInfo {
                    name: self.name_of(me),
                    peer: Peer::Local(other),
                    opened_in: scope,
                },
            );
            holders.insert(me, vec![SELF]);
        }
    }

    /// Alternative paths, each from the same start (`None`: a path that
    /// does nothing, as an `if` without `else` has); afterwards an endpoint
    /// may be held by any node a path left it with.
    fn alternatives(&mut self, branches: &[Option<ExprId>], holders: &mut Holders) {
        let start = holders.clone();
        let mut merged = Holders::default();
        for branch in branches {
            let mut path = start.clone();
            if let Some(branch) = branch {
                self.walk(*branch, &mut path);
            }
            for (pat, nodes) in path {
                let entry = merged.entry(pat).or_default();
                for node in nodes {
                    if !entry.contains(&node) {
                        entry.push(node);
                    }
                }
            }
        }
        if !branches.is_empty() {
            *holders = merged;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::utils::tests::diagnostics;

    const PROTOCOLS: &str = r"
    session Ping { send i64; recv i64 }
    func pong(ep: dual Ping) { let x = <-ep; ep <- x + 1 }
    ";

    fn check(source: &str) -> String {
        diagnostics(&format!("{PROTOCOLS}\n{source}"))
    }

    fn assert_clean(source: &str) {
        let diags = check(source);
        assert!(diags.is_empty(), "expected no diagnostics, got:\n{diags}");
    }

    fn assert_reports(source: &str, needle: &str) {
        let diags = check(source);
        assert!(
            diags.contains(needle),
            "expected a diagnostic containing `{needle}`, got:\n{diags}"
        );
    }

    #[test]
    fn the_fork_pattern_is_clean() {
        assert_clean(
            r"
    func f() -> i64 {
        scope {
            let (a, b) = Ping.open();
            spawn pong(b);
            a <- 1;
            <-a
        }
    }
    ",
        );
    }

    #[test]
    fn a_task_using_an_end_while_holding_the_other_waits_for_itself() {
        assert_reports(
            r"
    func f() -> i64 {
        scope {
            let (a, b) = Ping.open();
            a <- 1;
            spawn pong(b);
            <-a
        }
    }
    ",
            "`a` is used while this task also holds `b`",
        );
        assert_reports(
            r"
    func both(a: Ping, b: dual Ping) { a <- 1; let x = <-b; b <- x; let y = <-a; }
    func f() { scope { let (a, b) = Ping.open(); both(a, b); } }
    ",
            "the task could wait for itself",
        );
    }

    #[test]
    fn a_task_given_both_ends_is_rejected() {
        assert_reports(
            r"
    func both(a: Ping, b: dual Ping) { a <- 1; let x = <-b; b <- x; let y = <-a; }
    func f() { scope { let (a, b) = Ping.open(); spawn both(a, b); } }
    ",
            "this task would hold both `a` and `b`",
        );
    }

    #[test]
    fn two_sessions_between_the_same_tasks_form_a_cycle() {
        // `relay` could wait on `y` while this task waits on `p`.
        assert_reports(
            r"
    func relay(x: dual Ping, y: Ping) { let v = <-x; y <- v; let w = <-y; x <- w }
    func f() -> i64 {
        scope {
            let (p, q) = Ping.open();
            let (r, s) = Ping.open();
            spawn relay(q, r);
            spawn pong(s);
            p <- 1;
            <-p
        }
    }
    ",
            "would connect it to the others by two paths of sessions",
        );
    }

    #[test]
    fn a_chain_of_tasks_is_a_tree() {
        // this task -- relay -- pong: the sink is spawned first, so when
        // `relay` gets `r` its other end is already with `pong`.
        assert_clean(
            r"
    func relay(x: dual Ping, y: Ping) { let v = <-x; y <- v; let w = <-y; x <- w }
    func f() -> i64 {
        scope {
            let (p, q) = Ping.open();
            let (r, s) = Ping.open();
            spawn pong(s);
            spawn relay(q, r);
            p <- 1;
            <-p
        }
    }
    ",
        );
    }

    #[test]
    fn a_join_into_a_task_still_waiting_on_this_one() {
        assert_reports(
            r"
    func f() -> i64 {
        scope {
            let (a, b) = Ping.open();
            scope { spawn pong(b); };
            a <- 1;
            <-a
        }
    }
    ",
            "this `scope` waits for its tasks while this task holds `a`",
        );
    }

    #[test]
    fn endpoint_parameters_lead_to_separate_trees() {
        // `q` and `r` came from different places: giving both to one task
        // is fine from here (the spawner of `f` checked them).
        assert_clean(
            r"
    func relay(x: dual Ping, y: Ping) { let v = <-x; y <- v; let w = <-y; x <- w }
    func f(q: dual Ping, r: Ping) { scope { spawn relay(q, r); } }
    ",
        );
    }

    #[test]
    fn a_spawn_in_either_branch_is_still_one_task() {
        assert_clean(
            r"
    func pong2(ep: dual Ping) { let x = <-ep; ep <- x + 2 }
    func f(c: bool) -> i64 {
        scope {
            let (a, b) = Ping.open();
            if c { spawn pong(b); } else { spawn pong2(b); };
            a <- 1;
            <-a
        }
    }
    ",
        );
    }
}

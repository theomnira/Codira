# Proof-Gated Live Updates: Admitting a Code Change into a Running Native Program Only With a Certificate It Re-Checks Itself
### Tunjay Akbarli (Omnira) 

# Abstract

Production services are patched under time pressure, and increasingly with changes proposed by automated tools. Dynamic software updating (DSU) lets a running process take a new version without restarting. The systems that exist either trust the patch or prove only that it is type safe. Offline tools can prove two versions equivalent, but they take no part in the running process's decision to accept a change. We present *proof-gated live updates*, implemented in Codira, an ahead-of-time compiled, garbage-collected language whose compiler already proves contracts and effect annotations with an SMT solver. An update is a new version, a declaration of intent, and a certificate. The certificate is a list of SMT-LIB2 queries, each of which the solver must find unsatisfiable. Together they show four things. Every function the intent does not name still returns the same results. Every function it names keeps the relation the intent declares. The effect annotations still hold. The live heap migrates to the new layouts while preserving declared invariants and an abstraction relation. The running process re-checks the certificate with the solver alone. It swaps the code only when no Codira activation record is live on any thread, and only after the migration's premises hold of every live object. We describe the definition of a safe update, the certificate, a relational verifier for integer and boolean code and for reads and writes of class fields and array elements, with allocation (straight-line code, calls and loops), whole-type migration obligations, the runtime gate, rollback until the host commits, and automatic rollback when replaced code panics during a probation window. On seven updates to two small programs, every admissible update was certified and every inadmissible one was refused with a concrete counterexample. The updates include a bug fix to a rate limiter that keeps its contract, a layout change with a migration, a refactoring of a function that writes a field, a patch wrongly claimed to be cosmetic, a changed field write, and a migration that could not establish its declared relation. Each took between 10 and 330 ms to prove (median), and the admitted ones between 24 and 490 ms to re-check. Over 64-bit arithmetic, two of the same updates exhausted the solver's budget. Heap invariants for loops in relational proofs and effect traces are not built.

# Introduction

A service that has to stay up is patched while it runs. The patch is written in a hurry, by someone who did not write the code it touches, and, more and more often, by a tool. A fuzzer-driven repair system or a language model proposes a change to a vulnerability, and an operator has to decide whether to deploy it. Restarting is expensive for stateful services, so dynamic software updating (DSU) systems let the running process take the new version in place [@hicks2001dsu; @neamtiu2006ginseng; @hayden2012kitsune; @arnold2009ksplice; @pina2014rubah]. What those systems check before they apply a change is little. Ginseng and Proteus analyse that an update is type safe and representation consistent [@neamtiu2006ginseng; @stoyle2005proteus]. The first system to make patches verifiable native code did so to establish type safety [@hicks2001dsu]. Linux livepatch checks that no task is inside a function being replaced [@livepatch]. None of them checks that the patched program still *means* what the old one did where the change was not meant to reach, or that it still meets the properties a service promises its callers.

The consequences are concrete. A patch can change the behaviour of a function nobody mentioned, because a shared helper moved. It can weaken a postcondition that callers rely on. It can migrate a long-lived data structure through a conversion that silently truncates or that does not establish what the new code assumes of it. An unchecked hot update applies all of these to a live heap that cannot be rebuilt from scratch.

Verification of such differences exists, but it is run *beside* the update rather than *inside* the decision to apply it. Regression verification proves two versions equivalent [@godlin2013regression]. SymDiff and the merged-program approach of Hayden et al. check differential properties of an update, offline and with user-written specifications [@lahiri2012symdiff; @hayden2012correctness]. Mediator proves two versions of a database-driven application equivalent across a schema change [@wang2018mediator]. VeriBin checks functional equivalence of binary patches before a vendor deploys them [@wu2025veribin]. The running process takes no part: it receives a new library and trusts that someone ran the tool.

**Insight.** Suppose the language has three properties. First, every call between functions already goes through a patchable table, because hot reload needs it, so an update is a small, well-defined edit of one data structure. Second, every heap object carries runtime type information, so a layout change can be migrated mechanically. Third, the compiler already proves, with an SMT solver, the contracts that describe what each function promises. Then the property "this update preserves what it should" can be stated in the language's own terms. It can be proved with the machinery the compiler already has, and handed to the running process as a *certificate*, in the style of proof-carrying code [@necula1996pcc]. The process re-checks the certificate with the solver and nothing else, and decides.

**What we claim.** We do not claim to be the first to verify a software update; the Related work section lists the closest work and what it does not do. To our knowledge, the combination below has not been built before. It sits inside the admission path of a running native runtime.

- A definition of a *safe update* that joins three things: equivalence outside a declared intent, relations declared for changed functions, and heap migration. It comes with an *affected set* of functions that must not be active when the swap happens (Safe updates).
- A certificate that a process re-checks with an SMT solver alone, and an explicit account of what that does and does not trust (Threat model; Certificates and the checker).
- A relational verifier for a fragment of a real compiler's language: integer and boolean code with straight-line code, calls (as shared uninterpreted functions or contracts) and paired `while` loops, and reads and writes of class fields and array elements over a heap both versions share at entry (Relational verification).
- Whole-type migration obligations, in the spirit of Mediator, rebuilt by the checker from the recorded layouts. Their premises (old invariants and narrowing guards) are checked on the live heap at the swap (Migration proofs).
- A runtime gate that a host turns on with one option. It re-checks the certificate, evaluates the heap checks with the world stopped, and swaps only when no Codira frame is live (The runtime gate).
- Case studies (five updates to two programs) with measured proof and re-check times, including refused updates with their counterexamples, and measured limits (Evaluation).

**What the certificate does not establish.** It does not show that the *intent* is the right one. If the author declares a function changed and replaces its contract with a weaker one, the certificate faithfully proves the weaker thing. It does not remove the compiler from the trusted base. A certificate is about source semantics and about the bytes of a library by hash, and the compiler that turned source into those bytes is trusted (Threat model). What it removes from the trusted base is the *producer of the update*.

# Background: the parts of Codira an update touches

Codira is an ahead-of-time compiled, statically typed, garbage-collected language. We describe only what the rest of the paper uses.

**Dispatch table and hot reload.** A compiled module is a shared library (a `.codiralib`). Every call from one Codira function to another goes through a table of function pointers, so a call depends on the callee's *slot* and signature, not on its address or body. Hot reload links a rebuilt library and repoints the table. It does so with the world stopped, and only while no thread, running or parked, holds Codira frames; otherwise it is deferred to the next attempt.

**Typed heap.** Every heap object has a type descriptor with the names, offsets and types of its fields. When a struct's layout changes between versions, the runtime migrates each live object to the new layout. Fields are matched by name, or by the old name a field marked `@renamed(from: "old")` carries. A field whose integer type changed is converted with saturation. A new field starts zeroed, and an old field with no match is dropped.

**Contracts and effects.** Functions may carry `requires` and `ensures` clauses, and loops may carry `invariant` and `decreases`. The compiler proves them statically with Z3 [@demoura2008z3], using exact bit-vector semantics for each integer width, so a wrapping overflow is visible to the proof. It reports a counterexample when a proof fails. Functions may be annotated `@noalloc`, `@nopanic`, `@noblock` or `@realtime`. The compiler computes, by a fixed point over the call graph, which effects each function can have. `codira build --certify` writes a certificate per library whose queries a checker re-decides without the compiler.

**Closures and generics.** Function values are runtime-owned code cells repointed on every reload. A closure body is code of its own, with frames of its own. This matters for the affected set.

# Threat model and trusted base

**Who is untrusted.** The producer of the update: a human who made a mistake, a tool that proposes patches, or an attacker who can submit a candidate update to the process. The producer controls the new source, the new library bytes, the intent file and the certificate.

**What the process trusts.**

- The SMT solver (Z3) decides each query correctly. A solver bug can admit a bad update.
- The *verification-condition generator* and the *fact extractor* of the compiler that wrote the certificate. These are the contract verifier, the relational verifier, the semantic fingerprint, the call-graph and type-use facts, and the recorded layouts. If they model the language incorrectly, a certificate can prove a statement that is not true of the program. The relational verifier is new code, written for this work. It reuses the contract verifier's integer semantics (the same functions build the bit-vector terms) but not its walk over the body.
- The *compiler's translation of source to machine code*. A certificate is about source semantics. It binds each function's machine code in both libraries to the certificate by SHA-256, but does not prove that those bytes implement the source. This differs from proof-carrying code [@necula1996pcc], whose goal is to remove the code producer, compiler included, from the trusted base for a safety policy checked on machine code. Our goal is narrower: remove the producer of the *update*.
- The integrity of the certificate file. Its body hash detects accidents, but nothing is signed: whoever can rewrite every field can forge one. The gate is a check against mistakes and unverified proposals, not an authentication mechanism.
- The runtime itself, including the evaluation of heap checks.

**What is out of scope.** Whether the declared intent is the right one; termination (equivalence is partial); stack overflow; calls into foreign C code (an `extern` declaration present in both versions is trusted to be the same function); and authenticity.

# Safe updates

We state what the checker establishes. Let a *version* $V = (F, T, C)$ consist of a set of functions $F$ with bodies, a set of types $T$ with layouts, and the contracts and effect annotations $C$ of its functions.

> **Definition 1 (intent).** An intent $I$ for an update from $V$ to $V'$ names a set $\Delta$ of *changed* functions. For each $f \in \Delta$ it gives one relation: *equal under $\varphi$* (the two bodies agree on every input satisfying $\varphi$, or on every input when there is none), *refines* (the new contract accepts every call the old one did and promises at least as much, and the new body proves it), *replaces* (the new body proves its own contract, and the new program's calls to $f$ meet it), *added* or *removed*. For each type $\tau$ whose layout changes it may give an old invariant $\iota_\tau$, a new invariant $\iota'_\tau$ and an abstraction relation $\rho_\tau$ between an old value and its migration.

> **Definition 2 (affected set).** The affected set $A(V, V', I)$ is the smallest set of functions and closure bodies of $V$ with four properties. It contains $\Delta$. It contains every function whose body reads, writes or constructs an object of a type whose layout changes, or holds such a value in a local or intermediate; the layout-affected types are closed under "has a field of". It contains a closure body together with the function that creates it. $E(A)$ is the set of transitive callers of $A$ that may hold inlined copies of a member.

> **Definition 3 (safe update).** The update is *safe* when all of the following hold.
> (E) For every $f \notin \Delta$ present in both versions, either $f'$ returns what $f$ returns on every input both versions' `requires` admit (partial equivalence, with each unchanged callee assumed to keep its behaviour and each changed callee assumed only to meet its proven contract), or $f$'s own code is unchanged and it calls only functions that keep their behaviour or are declared changed and meet their proven contracts.
> (C) For every $f \in \Delta$, the stated relation holds.
> (F) For every function annotated `@noalloc`, `@nopanic`, `@noblock` or `@realtime` in $V'$, its effect summary excludes the forbidden effects.
> (M) For every type $\tau$ whose layout changes, the runtime's migration $\mu_\tau$ maps every old value satisfying $\iota_\tau$ and the exact-conversion guard of each narrowed field to a value satisfying $\iota'_\tau$ and $\rho_\tau(\text{old}, \mu_\tau(\text{old}))$. When no $\rho_\tau$ is given, the relation is that every carried-over integer or boolean field keeps its value, except a field the intent lets saturate.

The second disjunct of (E) is what lets an unchanged caller of a changed function stay unnamed. Its own code is the same, and its behaviour differs from the old one only through callees the intent declares changed. It is weaker than equivalence, and the certificate says which kind each function has.

**Quiescence.** The swap changes code and the layout of heap data at one instant. A task whose stack holds a frame of a function in $A$ would resume on old code against migrated data. DSU systems face the same hazard and answer it with explicit update points [@hayden2012kitsune] or a static analysis showing that no active frame is affected [@stoyle2005proteus]. We require:

> **Condition 1 (quiescence).** At the instant of the swap, no activation record live on any thread or suspended task belongs to a node in $A$, nor, if the old library may contain inlined code, to one in $E(A)$.

The runtime cannot tell which functions its live frames belong to: frame records name stack slots, not functions. What it can establish exactly is that *no* Codira frame is live. A hot reload runs only when no thread, running or parked, holds Codira frames. That implies Condition 1 for every affected set. It is stronger than needed: a long-running task blocks every update, not only those that affect it.

> **Theorem 1 (soundness, conditional).** Assume the solver is sound, and the verification-condition generator and fact extractor agree with the language's semantics. Assume the hashes bind the libraries the process loads, and the runtime evaluates heap checks correctly. If the checker accepts a certificate and the gate swaps, then (E), (C), (F) and (M) hold of the update. Condition 1 holds at the swap, and every migrated object satisfies $\iota'_\tau$ and $\rho_\tau$.

*Proof sketch.* The checker accepts only when every recorded query is unsatisfiable under its own resource limit, and each query is the negation of one conjunct of Definition 3 for one function or type. It also requires that the coverage rules hold: every unnamed function has an equivalence obligation and every named one the obligations of its relation. The assumptions each obligation relies on must be obligations of the same certificate that hold. For (E) by queries, the argument is the proof rule of regression verification [@godlin2013regression]. Each unchanged callee is the same uninterpreted function on both sides, and a recursive call, including the summary of a paired loop, is the induction hypothesis. This gives partial equivalence: wherever both versions terminate, they agree. Division by zero and signed overflow of division are goals, so neither version traps where the other does not. For (E) by identity, the checker verifies four things itself: the recorded fingerprints are equal; the function makes no indirect call; it uses no layout-affected type; and for each callee it assumes that callee's unconditional equivalence or, for a callee declared changed, its contract. (M) holds because the checker builds the migration query itself, from the recorded layouts and the intent, by the runtime's mapping rule. The premise of that query is exactly what the gate evaluates on every live object before the swap. Condition 1 holds because the swap runs only when the set of live Codira frames is empty. $\square$

The theorem is a statement about the *checker's acceptance* under the stated assumptions; it is not a verified implementation.

**A worked example.** A token-bucket limiter refills its balance by `elapsed * rate`, capped at `cap`. The first version, over 32-bit integers, proves its contract and still has a bug:

```codira
public func refill(tokens: i32, elapsed: i32, rate: i32, cap: i32) -> i32
    requires 0 <= tokens && tokens <= cap && 0 <= elapsed && 0 <= rate && 0 < cap
    ensures 0 <= result && result <= cap
{
    let sum = tokens + elapsed * rate;
    if sum > cap || sum < 0 { cap } else { sum }
}
```

When `elapsed * rate` wraps, the sum can land anywhere in `0..cap`, so a client idle for a long time is refilled by an arbitrary amount. The contract still holds. The fix compares against the headroom instead of computing a product that can wrap:

```codira
    if rate == 0 { return tokens; }
    if elapsed > (cap - tokens) / rate { return cap; }
    let sum = tokens + elapsed * rate;
    if sum > cap || sum < 0 { cap } else { sum }
```

The intent declares `refill` *refines*. The prover discharges three obligations: the new `requires` accepts every old call, the new `ensures` promises the old one, and the new body proves it. A later patch replaces `>` by `>=` in the headroom test, and its author calls it cosmetic: `refill` is declared *equal*. The prover refutes that claim and prints the input. With `tokens = 0, elapsed = 350057, rate = 3419, cap = 1196847104`, the old version returns 1196844883 and the patch returns 1196847104 (`cap`). An unchecked hot update would apply that patch to a live limiter. A patch that only reorders the final clamp (`sum < 0 || sum >= cap`) is proven equal and admitted.

# Certificates and the checker

An update certificate is a self-contained JSON document:

```
certificate := header, intent text, functions, facts, changed types,
               affected set, migration records, layouts, obligations,
               rejections, notes, body hash
header      := old and new library (file, size, SHA-256), intent SHA-256,
               solver id, rlimit, compiler id
function    := path, relation, effect attributes, and per version: symbol,
               source SHA-256, fingerprint SHA-256, machine-code range and SHA-256
obligation  := id, kind (equivalence | contract | effect | migration),
               subject, level, assumed obligation ids,
               queries (SMT-LIB2, expected unsat) with their SHA-256,
               attested | identical | proven-by-query
```

It builds on the certificate `codira build --certify` writes for a single build, which records SMT-LIB2 queries with the hashes of the code ranges they describe. An update certificate adds the old-to-new relation, the intent, the call-graph facts, the layouts and the affected set. A *rejection* is an obligation the prover could not discharge, with the reason: a counterexample, an unsupported construct, or an undecided query. A certificate with a rejection is still written, so that the reason travels with the update, but no checker admits it.

**Checking.** `codira update check` and the runtime run the same function, which uses no part of the compiler's front end. In order, it checks:

- the certificate's body hash, the two libraries' sizes and SHA-256, and the intent's hash;
- the machine code of every function entry in each library: its bytes hash to the recorded value and start where the library's symbol table puts the symbol;
- coverage: every function the intent does not name has an equivalence obligation, and every named function has the obligations of its relation;
- every query: its hash matches, it consists of declarations and exactly two assertions, and Z3, under the *checker's* resource limit, answers `unsat`; the obligations it assumes are in the certificate and hold;
- every equivalence that rests on identical fingerprints meets the conditions of Theorem 1;
- every migration: the checker rebuilds the whole-type query from the layouts and requires the recorded one to be the same text;
- the affected set, recomputed from the recorded facts;
- that no rejection is recorded.

A query that runs out of budget, returns `sat` or `unknown`, or does not parse rejects the update. Nothing is assumed on a timeout. A solver version different from the one that proved the certificate is reported as a note.

**Contract obligations.** A *refines* function gets the implications $\textit{pre}_\text{old} \Rightarrow \textit{pre}_\text{new}$ and $\textit{pre}_\text{old} \wedge \textit{post}_\text{new} \Rightarrow \textit{post}_\text{old}$ over its interface, as in the `codira api-diff` tool. It also gets the queries of its new body's own verification. A *replaces* function gets the body queries and the call-site obligations, in the new program, of every call to it. A changed function with no contract at all is recorded as such: the certificate then makes no claim about its new behaviour, and the checker says so. Effect obligations are *attested*: the effect summary is the result of a fixed-point analysis, not a formula, and the checker lists it as vouched for, not re-proved.

# Relational verification

The checker re-checks obligations; the *prover* produces them. For a function the intent does not name, the prover first compares *fingerprints*: the function's source text, the type the compiler inferred for every expression and pattern in it, and the path of every function it calls. Equal fingerprints, no indirect call and no layout-affected type let the obligation rest on identity (Theorem 1). Otherwise the relational verifier compares the two bodies.

The relational verifier builds a *product program* in one Z3 context. Both bodies are executed symbolically from the same fresh inputs: parameter $i$ of one version is parameter $i$ of the other. Every other name is private to its side. Machine integers are bit-vectors of their width with the operations the code generator emits (wrapping `+ - *`, signed or unsigned division and comparison, shifts modulo the width), so overflow is visible. The query's premise is both versions' `requires` and, for an `equal` relation, its `when`. The goal is that the two versions trap on the same inputs (a division by zero, an index out of bounds), and that where neither traps their results are equal. A trap ends the run and the process with it, so two versions that trap alike are equivalent there; a trap is compared as an event, not by its message. The verifier works in three levels, and the certificate records the highest one each proof needed.

- **L1: straight-line and branching integer code.** Branches fork the state and merge it with `ite` terms, so the formula grows with the code, not with the number of paths.
- **L2: calls.** A callee the update leaves unchanged, or declares `equal` everywhere, is one uninterpreted function shared by both sides, and the query *assumes* that callee's equivalence obligation. A recursive call is the induction hypothesis. This is the proof rule of regression verification [@godlin2013regression]. A callee declared `refines` or `replaces` gives each side a fresh result constrained only by that side's `ensures`, and the query assumes the callee's body proof. A callee `equal` only under `when` is shared, and every call to it must satisfy `when`, as an extra goal. An uninterpreted function says nothing about effects: two versions that call it a different number of times would be wrongly equal if it printed. So a modelled callee must be *pure*. Its body and everything it calls must be in the fragment, and it must not trap: each division in it is by a non-zero constant, or its own contract verification proves the divisor non-zero.
- **L3: loops.** A `while` loop is a tail-recursive function of the locals it reads. The values it leaves in the locals it assigns are uninterpreted functions of the values of those locals at entry, shared by the $k$-th loop of either version. A separate query per loop pair justifies the sharing. It starts from the same arbitrary values of those locals, runs one iteration of each loop (when the condition holds) followed by the shared summary, and requires the same values. Two loops that read or assign different sets of locals are not paired.

- **L4: memory.** References to class instances and to arrays of integers or `bool`s may be parameters, locals and results, and the code may read and write their fields and elements. The heap is the compiler's own model for contract verification: one array per class field, from object to value, and per element type one array of element arrays and one of lengths [@burstall1972; @bornat2000]. Each side has its own heap state. The entry arrays, however, are named after the component, for example `Account.balance:i32@entry`, so both versions start from the same heap. The goal adds that every component either version touched holds the same array in both final states. Two reference parameters may be the same object. Every index must be in bounds on both sides, as every divisor must be non-zero.

A component's name includes the field's class, name and type. A field that the update renames, retypes, adds or drops is therefore a different constant on each side, and neither version learns anything about the other's. This is sound whatever the migration does to the field. It is also why the proof does not depend on the migration rule: a field that survives the swap under the same name and type keeps its value, and nothing is assumed about any other field. The price is completeness. A function that reads `balance` in one version and the renamed `cents` in the other cannot be proven equal this way, even when the migration copies the value.

*Declared relations.* A class with a declared relation $\rho_\tau$ regains that completeness. The migration obligation (Migration proofs) proves that every migrated object satisfies $\rho_\tau$ and $\iota'_\tau$ given $\iota_\tau$, and the gate checks $\iota_\tau$ on the live heap. The product relies on this at every object of the class that either side touches. The premise assumes $\rho_\tau$, $\iota_\tau$ and $\iota'_\tau$ of the entry values there, except at objects the function itself allocates. The goal requires $\rho_\tau$ of what each version leaves at every such object, new ones included. As in the migration obligation, the relation is evaluated over 256-bit integers. Fields with the same name and type in both versions are still compared for equality; the others are compared only through $\rho_\tau$. A function can write a field only of an object it touched, except through a call or a loop summary, so a call or a loop that may write a renamed, retyped, added or dropped field of such a class is unsupported. The query lists the migration obligation among the obligations it assumes, and the checker requires that obligation to hold.

*Calls and loops over the heap.* A call to a function that touches the heap is modelled only when the callee is shared: unchanged, or declared `equal` without `when`. The callee must be in the fragment and must not trap: a division needs a non-zero constant divisor and an index needs a verified contract, as in L2. Its *footprint* is collected syntactically, which is complete because the fragment has no indirect call. The footprint is the set of components the callee and everything it calls may touch, and the subset it may write. The callee's result and each component it may write are uninterpreted functions of its arguments and of the arrays of its whole footprint, shared by both sides. This is the rule of L2 with the heap as part of the input and the output. The footprint is part of the functions' names, so two versions of a callee that touch different components are not shared.

A loop's summary is extended the same way. The loop's footprint joins the locals it reads as arguments, and each component it may write gets an exit value. The coupling query starts both sides from the same arbitrary heap and requires one iteration followed by the summary to leave the same locals and the same written components. Loops are paired only if their footprints agree. A loop that allocates is unsupported.

*Loop invariants.* The coupling query starts from an arbitrary state, so a fact that holds only on reachable states, such as $i \geq 0$ before an index $a[i]$, needs an invariant. Each top-level loop pair gets one from the compiler's own invariant inference. The inference's candidates over the loop's integer and boolean locals are filtered by Houdini, against the states where both bodies reach the loop and against one iteration of each side. Nothing of it is trusted. The main query proves the invariant at every entry. The coupling query assumes it of the shared state and proves that each side's iteration re-establishes it, so every state a summary is applied to satisfies it.

A caller's proof relies on its callee's frame as much as on its `ensures`. So a function that may write the heap is admitted by its contract (`refines`) only if its new frame is within the old one: both are inferred from the bodies, as objects named from the parameters and whole components elsewhere, and compared by name; an extra write is refused and named. Its clauses are then compared over a heap before and a heap after the call that both versions share, field by field, with the new frame as an axiom between the two, which needs every class to keep its layout. A version that declares its frame with `modifies` is not compared.

A counterexample is reported as one only when the query used no abstraction (no call, no loop) and read no array length. A length in the model is any 64-bit value, which no real array has. Then the model is an input, heap included, on which the versions really differ, and the prover names the components they leave different. Otherwise a model may be spurious, and the result is "not proven", never "refuted".

The fragment is parameters, results and locals of integer, `bool` or modelled reference type, of value structs made of such scalars and strings (compared field by field), and of strings (an address and a length read as the string's content: equality, order and concatenation are functions of the two strings both versions share, and the length is exact). The code may use literals (class and array literals included), `let`, assignment to locals, fields and elements, operators, casts, `if`, blocks, `return`, `while` without `break`, `continue` or `return` inside, `a.len()`, and calls to named functions. Anything else is *unsupported*, with the construct named, and the update is refused. That includes a value struct holding a reference, a `match`, a method, a closure, another builtin, a `for` loop, a heap call to a changed callee that may write anything, and a function value. A function the verifier cannot encode is never silently accepted.

**Allocation.** Two versions that allocate create different objects, so their heaps can be equal only up to a bijection between the new ones. The verifier fixes one bijection, by allocation order. The $k$-th object of a type that one side allocates on a path is named by the same constant as the $k$-th that the other allocates. Final heaps equal under this bijection are isomorphic, and that is all a program in the fragment can observe, since reference equality is outside it. New objects are assumed distinct from each other and from every reference parameter, as they are in any run. An object that no stored reference and no result mentions is garbage at return: nothing can point to it, because only a store or the result could make anything point to it. Its components are reset to their entry values on both sides before the comparison, so a temporary that only one version makes is not a difference. After two branches that allocate different numbers of a type, the next index is an `ite` of the two counts: the object is the element at that index of an array both sides share, and two allocations of a type are one object exactly when their indices are equal. No object of such a type is garbage, since on another path a live object may hold its index. A loop body may allocate; each iteration's objects are paired by their order within the iteration. Order is a weak bijection: two versions that allocate the same objects in a different order are not proven. A query that allocates is not exact, because a model may differ only in an object that is garbage after all.

**What is not built.** The earlier plan's fifth level, effect traces, does not exist: comparing sequences of allocations, channel operations and panics. Loop invariants range over the loop's integer and boolean locals only, not over the heap, and inner loops get none. A heap call to a changed callee is modelled through its inferred frame and its `ensures` on each side: a clause with an index or a division is assumed where it is defined, and its side conditions are proven at the call. A callee whose frame cannot be bounded is unsupported.

**Related techniques.** The structure follows regression verification [@godlin2013regression] and relational Hoare logic and product programs [@benton2004relational; @barthe2011product], and shares its goal with SymDiff [@lahiri2012symdiff]. The difference is where it runs and what it is for. It is the first half of an admission decision, and its output is re-checkable by a process that has no part of the prover.

# Migration proofs

For each type whose layout changes, the certificate records both field lists. The checker re-derives from them what the runtime will do to each live object, by the runtime's own rule. It matches fields by name, after giving a field marked `@renamed(from: "x")` the name `x` when the old layout has an `x` and the new one does not. A same-typed match is copied and a retyped integer is converted with saturation. A field with no old counterpart is zeroed, and an old field with no match is dropped. Over symbolic old field values it then builds:

$$ \iota_\tau(\text{old}) \wedge \textit{guard}(\text{old}) \;\Rightarrow\; \iota'_\tau(\mu_\tau(\text{old})) \wedge \rho_\tau(\text{old}, \mu_\tau(\text{old})) $$

$\textit{guard}$ is the exact range of every narrowed field whose policy is to reject: values inside it convert exactly. The intent can instead let a narrowed field saturate, and then there is no guard. Invariants and relations are expressions over `old.<field>` and `new.<field>`, evaluated over 256-bit integers, so arithmetic on fields of up to 64 bits is exact. A removed field needs `drop = true` in the intent, and a removed type is refused.

This is the shape of Mediator's verification of data migrations [@wang2018mediator], specialised to a typed heap and a fixed migration rule. Mediator proves two database-driven programs over different schemas equivalent, with a bisimulation invariant over relational algebra that relates the states of the two programs and that it synthesises. Here the migration is the runtime's automatic one, and the relation is stated by the author per type and checked, not synthesised. The declared relation also serves program-level equivalence across the change. The relational verifier assumes it at the objects a function touches and requires the function to keep it (Relational verification). It is a simulation relation in Mediator's sense, but stated, not synthesised.

The old invariant and the guards are *premises*. Nothing proves that the old program kept them, so the gate evaluates them on every live object of the type before the swap, and refuses the update if one fails. A *value* struct can live inline in other objects, where a scan of objects would miss it, so an update whose heap checks concern a value struct is refused.

# The runtime gate

A host turns the gate on with one option, `RuntimeBuilder::update_policy(UpdatePolicy::RequireCertificate)`. From then on, a rebuilt library is linked only when an update certificate sits beside it (`<library>.update.json`, as `codira update prove` writes it). The runtime keeps the bytes of every library it has loaded. When the file watcher reports a rebuilt library, the swap proceeds in three steps:

1. **Check.** The runtime runs the checker on the certificate, the bytes it is running and the new file, outside any stop-the-world pause. Failure refuses the update: the process stays on the old version, and the reasons are available to the host.
2. **Quiesce.** The runtime stops the world. If any thread, running or parked, holds Codira frames, the attempt is deferred and retried on the next update call. Otherwise no Codira frame is live, which establishes Condition 1.
3. **Heap checks and swap.** With the world still stopped, every heap check of the certificate is evaluated on every live object of its type. A failure refuses the update with the heap untouched. Otherwise the new library is linked, the heap migrated and the table repointed, as for an ordinary hot reload. The certified library's bytes then become the bytes the next update is checked against, so updates are checked one after another.

A gated update may not bring a dependency library the process does not already have; such an update is refused. The checker needs Z3, so it is linked into the runtime only with a build option. A runtime built without it refuses every update under this policy.

**Rollback.** A host can keep a swap reversible until it commits it. Until then, the runtime keeps three things: the replaced libraries, with their code still mapped; the old dispatch and type tables; and an undo log holding the old payload and type of every object the migration changed. Those objects stay rooted, along with everything their old payloads refer to. A rollback stops the world and, with no Codira frame live, restores the old code and every logged object to its state at the swap. Objects of unchanged types keep what the new code did to them. Objects created since the swap get the old version's type descriptors. The rollback is refused, and nothing changes, while an object of a changed type's new layout is reachable outside the log, because the old code could not read it.

**Probation.** A host can put every swap on probation, for a number of calls or a span of time. During the window, every call the host makes into Codira code runs behind a `sigsetjmp`. A Codira panic does not unwind; it reports and ends the process. During the window, though, the runtime's panic entry looks up its return address among the function starts the dispatch table knows. If the panicking function is one the update replaced (for a certified update, one the certificate does not prove by identity), the panic is reported and the call is abandoned with a `siglongjmp`. Only Codira frames and a thunk that holds nothing with a destructor lie between the jump and its target. The faulting call fails and is not retried. What it did before the panic stays done, and the memory its frames held is leaked. From then on the runtime refuses new calls, so no call starts on the faulty code. At the host's next update poll it rolls the update back, once calls already running on other threads have finished on the new code. A window that ends without a fault commits the swap. A panic in code the update did not replace, or after the window, ends the process as before. The guard exists only on Unix targets, and hardware traps are not caught.

**What is not built.** Earlier drafts also specified a quiescence rule that blocks only on *affected* frames. It needs frame records that name their function.

# Implementation

The system is built inside the Codira compiler and runtime, a Rust workspace. The parts:

- `codira_hir::update`: the relational verifier, fingerprints, facts, layouts and contract-refinement queries.
- `codira_update`: the certificate, intent, checker, migration obligations, affected set and quiescence predicate. It depends on no part of the compiler.
- `codira update prove|check`: the command line.
- `codira_runtime`: the gate.

Table: Status of each part of the design.

| Part | Status |
|:--|:--|
| Dispatch-table relink; heap migration by name, `@renamed`, saturating retype | present before this work |
| Contracts, bit-exact; effect summaries; build certificates; `codira api-diff` | present before this work |
| Update certificate and checker; affected set | present |
| Relational verifier L1-L3 (integer and boolean code) | present |
| Relational verifier L4 (fields, elements, allocation by order, heap calls and loops) | present, with inferred loop invariants and declared relations; and heap calls to changed callees through inferred frames and `ensures`; heap invariants are not |
| Relational verifier L5 (effect traces) | not built |
| Whole-type migration obligations, heap checks | present |
| `codira update prove`, `codira update check` | present |
| Runtime gate (`UpdatePolicy::RequireCertificate`) | present |
| Quiescence by "no live Codira frame" | present; the finer rule by affected frame is not built |
| Rollback by undo log until the host commits; automatic rollback on a panic in replaced code during a probation window | present (Unix); hardware traps are not caught |
| User-written migration functions | not built |

# Evaluation

We ask three questions. Does the prover certify realistic admissible updates, and refuse inadmissible ones with a reason a developer can act on? What do proving and re-checking cost? Where does the approach stop?

**Setup.** One machine: a cloud virtual machine with 4 vCPUs (Intel Xeon at 2.10 GHz) and 15 GB of memory, running Linux 6.18, otherwise idle. Z3 4.8.12 is linked dynamically, and the `codira` command is a release build. Each update was proved 10 times and each certificate re-checked 25 times. We report the minimum and the median. "Prove" is the prover's own time, after both versions are built; building both versions, which an ordinary build pays anyway, is reported separately. Every query ran under the default resource limit of 10,000,000.

**Case studies.** Two small programs, written for this study and in the repository under `examples/updates`, give seven updates.

- *Rate limiter, bug fix (v1 to v2).* The wrapping refill of the worked example is fixed and declared `refines`. `admits`, which compares the refilled amount with a cost, depends on more than `refill`'s contract and is declared `refines` too. `whole_requests`, a loop, was rewritten in the same change (different statement order, compound assignment, `return`) and is not named. `spend` is untouched.
- *Rate limiter, wrong cleanup (v2 to v3).* The `>=` patch of the worked example, declared `equal`.
- *Rate limiter, cosmetic (v2 to v4).* The reordered clamp, declared `equal`.
- *Ledger, layout change (v1 to v2).* `Account { balance: i32, id: i64 }` becomes `Account { @renamed(from: "balance") cents: i64, id: i64, frozen: bool }`. The intent declares `old.balance >= 0` as the old invariant, `new.cents >= 0 && !new.frozen` as the new one, and the relation `new.cents == old.balance && new.id == old.id`. `deposit` touches `Account` and is declared `replaces`; it has no contract. `open` is not named: it is proven equal under the relation. `fee` is unchanged.
- *Ledger, units change (v1 to v3).* The same layout, but the intent expects the migration to scale balances to cents (`new.cents == old.balance * 100`).
- *Ledger, heap refactor (v1 to v4).* `deposit(a: Account, amount: i32)`, which adds a positive amount to `a.balance`, is rewritten with an early `return` and a compound assignment and declared `equal`. The layout does not change.
- *Ledger, changed write (v1 to v5).* `deposit` also adds a bonus of one to deposits of 100 or more, and is wrongly declared `equal`.

Table: Outcome, proof and re-check times (minimum / median), and certificate size.

| Update | Outcome | Obligations (identity / queries) | Level | Prove (ms) | Re-check (ms) | Certificate |
|:--|:--|--:|--:|--:|--:|--:|
| Rate limiter: bug fix (v1 to v2) | certified | 9 (1 / 12) | 3 | 240 / 259 | 426 / 485 | 21.3 KiB |
| Rate limiter: wrong cleanup (v2 to v3) | refused: refuted | 3 (3 / 0) | 0 | 202 / 214 | n/a | 6.8 KiB |
| Rate limiter: cosmetic (v2 to v4) | certified | 4 (3 / 1) | 1 | 300 / 321 | 235 / 252 | 8.5 KiB |
| Ledger: layout change (v1 to v2) | certified | 4 (1 / 3) | 1 | 29 / 31 | 82 / 86 | 11.3 KiB |
| Ledger: units change (v1 to v3) | refused: refuted | 2 (1 / 1) | 0 | 57 / 59 | n/a | 8.5 KiB |
| Ledger: heap refactor (v1 to v4) | certified | 3 (2 / 1) | 1 | 9 / 10 | 22 / 24 | 6.4 KiB |
| Ledger: changed write (v1 to v5) | refused: refuted | 2 (2 / 0) | 0 | 13 / 15 | n/a | 5.5 KiB |

Building both versions, which a deployment pays anyway, took a further 0.3 to 0.8 s (median) per update and is not included.

**Outcomes.** Both admissible updates to the rate limiter, the ledger layout change and the heap refactor were certified, and their certificates re-checked. The loop in `whole_requests`, rewritten without being declared, was proven equivalent at level 3. Its main query and its loop-coupling query are each re-decided by the checker. The heap refactor's single query compares the balance each version leaves in an arbitrary account, as well as the result. The three inadmissible updates were refused. Each refusal printed a concrete witness that is a real counterexample: the 32-bit input of the worked example; an account with `old.balance = 1423966208`, which the migration copies rather than scales; and a deposit of 134217732, after which the two versions of `deposit` leave different values in `Account.balance:i32`. The ledger certificate makes the runtime check `old.balance >= 0` on every live `Account` before the swap, and its `open`, not named in the intent, is proven equal under the declared relation; that proof assumes the migration obligation.

We also checked four further kinds of failure, with tests in the repository. First, the bug fix without its intent file: `refill` changed but is not named, and it is refuted. Second, a certificate whose query was weakened, or whose identity claim covers a function with a different fingerprint, or whose facts gain a callee: each is rejected by the checker. Third, a migration query that is not the checker's own, or a certificate missing the layouts of a changed type: also rejected. Fourth, a library other than the certified one is refused.

**Limits we measured.** We ran the rate-limiter updates again over 64-bit integers, once each.
- The bug fix was certified, but its contract obligations took 1.3 s instead of 0.2 s. Its new `ensures` decides only because the final clamp keeps that proof linear. Without the clamp, the compiler's own verifier exhausted its budget and the fix did not compile.
- The wrong-cleanup version did not compile: its `ensures` ran out of budget.
- The cosmetic patch's equivalence query exhausted the budget after 3.2 s, and the patch was refused as undecided. Multiplication and division of 64-bit bit-vectors are the cost. In the layout change, `deposit` still had to be named. Its amount widens from 32 to 64 bits, it skips frozen accounts, and the old 32-bit sum wraps where the new one does not: it is a real change, which the relation rightly does not cover. And the rate limiter is small: this evaluation shows the mechanism end to end, not coverage of realistic update histories.

**Not measured.** We have not built a corpus of update histories, a mutation-based fault-injection campaign, a comparison with unverified hot reload, or the pause at the swap as a function of heap size. The heap checks scan every live object of a type with the world stopped, so their cost grows with the heap. We report no number for it.

**Threats to validity.** The programs and updates are ours, small, and chosen to exercise each mechanism. The machine is a single virtual machine. Results are reproducible on one build of Z3 and can differ across versions. Machine code is bound to the certificate by hash but not proven to implement the source.

# Discussion and limitations

**The intent is trusted.** A wrong intent proves the wrong thing. The checker can only refuse changes the intent does not cover; it cannot know what the operator wanted. For automatically proposed patches the intent can be *derived* from the diff, which puts the proposer's own diff in the trusted base, or *written by a person*; the right default for untrusted proposers is the second.

**Partial equivalence.** Equivalence holds only where both versions terminate. A patch that turns a terminating loop into a non-terminating one is not caught by the equivalence proof.

**Quiescence is coarse.** The gate swaps only when no Codira frame is live anywhere. A task that never leaves Codira code prevents every update, not only those that affect it. Kitsune's answer is to let the programmer name update points in the main loop [@hayden2012kitsune]; ours, today, is to defer.

**Nonlinear arithmetic.** 64-bit multiplication and division are expensive for the solver. Updates to such code may be refused as undecided. They are never admitted unproven.

**A partial heap model.** Fields, elements, allocation, heap calls to unchanged functions and loops over the heap are compared, but new objects are paired only by allocation order, loop invariants cover only scalar locals of top-level loops, and a heap call to a changed function is related only through each version's `ensures`. A renamed or retyped field is related across the versions only through a declared relation, and a call or a loop that writes one is unsupported.

**Generality.** The design depends on a dispatch table, runtime type information for every heap object, and a contract language a solver understands. It is a result about a language designed for it, not a technique for patching arbitrary C programs.

# Related work

**Dynamic software updating.** Hicks, Moore and Nettles introduced patches that carry both new code and state-transition code, expressed as verifiable native code, to establish type safety [@hicks2001dsu]. Proteus gives a formal calculus with provable type safety and representation consistency, and an updateability analysis that can prove an update independent of the program's state [@stoyle2005proteus]. Ginseng applies this to C with automatically generated patches [@neamtiu2006ginseng]. Kitsune updates a whole program at developer-named update points with generated state transformers [@hayden2012kitsune], and Rubah does so for Java on a stock JVM [@pina2014rubah]. Ksplice and Linux livepatch update kernels, with a consistency model that decides when each task may switch [@arnold2009ksplice; @livepatch]. Erlang provides hot code loading as a language feature [@armstrong2003erlang], and a survey covers the field [@survey2022patching]. Wyns, Bauwens and Gonzalez Boix replicate application code as a conflict-free replicated data type, so that the instances of a distributed application converge on the newest version without coordination [@wyns2026crdt]. Their state migration is written by the developer, messages between versions are transformed by developer-supplied functions, and their correctness is the developer's responsibility. They check no property of the new code. Our work is about a single process, and its admission decision is a proof. These systems establish type safety, state consistency, convergence or safe switching times. To our knowledge, none proves that the new version preserves the old version's behaviour where the change was not meant to reach, and none re-checks a proof at load time.

**Verifying updates.** Hayden et al. give the first methodology we know of for automatically verifying the correctness of dynamic updates: a merged program combining old and new versions, user-written client-oriented specifications, and off-the-shelf verifiers, evaluated on updates to Redis and synthetic programs [@hayden2012correctness]. Regression verification proves equivalence of similar programs with callees as uninterpreted functions [@godlin2013regression], and SymDiff checks differential properties [@lahiri2012symdiff]. Mediator proves database-driven programs over different schemas equivalent with synthesised bisimulation invariants [@wang2018mediator]. VeriBin decides at the binary level whether a patch is safe to apply by checking functional equivalence [@wu2025veribin]. All of these run beside the update. Ours is the same family of reasoning moved into the admission path of a running runtime. The process re-checks the certificate itself. Contracts, effect summaries and a whole-type migration obligation are obligations of the same certificate.

**Certificates and load-time checking.** Proof-carrying code ships a proof with native code and lets the consumer validate it [@necula1996pcc], and the eBPF verifier checks untrusted kernel extensions before loading them [@gershuni2019ebpf]. Both verify a unit of code once. We verify a *transition* between two versions of a running program.

**Translation validation.** Pnueli et al. and Necula validate individual compilations rather than the compiler [@pnueli1998tv; @necula2000tv], and Alive2 does so for LLVM IR [@lopes2021alive2]. Our relational verifier solves a different problem, comparing source versions of a function, but uses the same solver-based discipline.

**Automatically proposed patches.** Repair systems and language models propose patches, and recent work asks how to judge them, for example by checking patch equivalence. {{TODO: this paragraph rests on no systematic survey. Survey 2023 to 2026 work on checking automatically proposed patches and on verified hot patching before submission, and revise every "to our knowledge" in this paper against it.}}

# Conclusion

A running program should not have to take a patch on faith. By making the compiler's proofs the vocabulary of an update, and the process the party that re-checks them, a live update can be refused for exactly the reasons a build would be refused. On our case studies the gate admitted a contract-preserving bug fix, a cosmetic change and a data-layout change with a proven migration. It refused, each with a concrete counterexample, a patch wrongly claimed to change nothing and a migration that could not establish its declared relation. It also certified a refactoring of a function that writes a field, and refused a changed field write with the account and amount that show it. Proving took at most a third of a second, and re-checking under half a second (medians). The limits are as concrete. Relational proofs infer loop invariants over scalar locals only, relate renamed fields only through a declared relation, and pair new objects only by allocation order. There are no effect traces. Quiescence is coarse. Automatic rollback catches panics, not hardware traps, and only on Unix. And 64-bit nonlinear arithmetic is beyond the solver's budget.

# Artifact and reproducibility 

The compiler, runtime, prover, checker and case studies are in one repository, built with a pinned Rust toolchain. The solver is Z3, at the version recorded in every certificate. `codira update prove <old> <new> -o <dir>` writes the certificate, the two libraries and a bundle, and `codira update check <dir>/update.cert.json` re-checks it. The case studies are `examples/updates/rate_limiter` and `examples/updates/ledger`. The end-to-end tests are in `crates/codira/tests/update.rs`, and `examples/updates/measure.py` produces the table above.

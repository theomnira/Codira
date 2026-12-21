<!--
Copyright (c) 2026 Omnira CJSC
Author: Tunjay Akbarli
Date: November 6, 2026

Functionality: Design of Cascade, the experimental reclamation engine of the
Codira memory system (deferred ownership accounting, concurrent cycle
reclamation and safe-reclamation epochs).
-->

# Cascade: deferred ownership accounting and cycle reclamation

Status: **experimental, off by default.** Programs run on the tracing
collector (`src/gc/mark_sweep.rs`). Cascade runs when a host enables it on
a heap through `MarkSweep::enable_cascade`, or when code built with
`codira build --cascade` (or `CODIRA_CASCADE=1`) first allocates. Such code
releases the objects the compiler's uniqueness analysis proves unique at
their last use (Section 12); it emits no retains, releases of shared
objects or write barriers yet. Section 9 lists what the rest of that
integration needs.

The code is in `src/gc/cascade/`. Tests are in `tests/cascade.rs`,
the model-checking tests are in `src/gc/cascade/loom_tests.rs`, and the
benchmark is in `benches/cascade.rs`.

## 1. Goal and the invariant

Cascade reclaims memory *before* a tracing collection would:

- A **unique** object is reclaimed at its last ownership point.
- A **shared** object is reclaimed when its count of owning references
  drops to zero. The count is maintained by optimised reference counting,
  never by an atomic increment and decrement on every assignment.
- **Thread-local** references cost a plain load and store, or nothing at
  all.
- **Cycles** are found by a candidate-based cycle detector that does a
  bounded amount of work per step.

One invariant overrides everything else:

> **An object is never reclaimed while any thread can still legally access
> it.**

Codira has no destructors, and the decision to add them is open, so
reclamation is unobservable to a program. A reclaimed cell is only memory
that the allocator can reuse. Cascade never runs user code. The only effect
of reclaiming earlier is that the heap stays smaller.

Wherever the runtime cannot establish that an object is dead, it keeps the
object and leaves it to the tracing collector. A count that saturates, an
object rooted by the host, a cycle pass that exceeds its budget, a mutator
that stops taking part in epochs: each of these makes Cascade do *less*,
never something unsafe.

## 2. Where the metadata lives

Every object already carries a 32-byte header (`gc::heap::ObjectHeader`).
Generated code relies on its first word, and the size-class table is built
around its size. The header does not grow. The 8-byte `inline_capacity`
field became two 4-byte fields:

| field             | meaning                                                                 |
|-------------------|-------------------------------------------------------------------------|
| `inline_extent`   | small cell: payload bytes available inline; large object: offset of the payload from the header (the capacity is recomputed from the allocation layout) |
| `ownership`       | the 32-bit Cascade ownership word, 0 (`UNTRACKED`) unless Cascade manages the object |

Every object is still exactly one cell, and a cell is 32 bytes of header
plus its payload, as before. When Cascade is off, the only cost is that
allocation stores a zero into `ownership`. That store lands in the cache
line the allocator is already writing, and Section 11 measures its cost.

A side table was the alternative. `benches/cascade.rs` measures one keyed by
header address (an `FxHashMap` behind a mutex, the cheapest correct shared
map available without new dependencies), so that its cost can be compared
with the in-header word.

### Ownership word layout

```
bit  0..3   state     UNTRACKED | UNIQUE | BORROWED | SHARED | RETIRING | RECLAIMED
bit  3      PUBLISHED reachable by more than one thread; never cleared
bit  4      ZCT       queued in a zero-count table or retire list
bit  5      BUFFERED  queued as a cycle candidate
bit  6      CYCLE     member of a cycle set awaiting validation
bit  7      TOUCHED   counted by an increment since its cycle set was computed
bit  8..11  borrows   active scoped borrows (0..=7)
bit 11..32  count     owning heap references (0..=2^21-1); at the maximum it is
                      sticky and only the tracing collector reclaims the object
```

**Who may write the word.** The writer depends on publication, and this
rule is what lets the counting avoid atomic read-modify-write operations:

- **Unpublished** object: only the thread that allocated it, its *owner*,
  reads or writes the word, with plain (relaxed) loads and stores. No other
  thread can hold a reference to it (Section 4).
- **Published** object: only the Cascade collector writes the word, while it
  holds the heap lock. Mutators only read `PUBLISHED`, which never changes
  once set. They never touch the count; they log their changes instead
  (Section 3).
- **Tracing resynchronisation** writes every word while the world is stopped
  (Section 8).

## 3. The ownership state machine

```
            alloc
              │
              ▼
          ┌────────┐ borrow     ┌──────────┐
          │ UNIQUE │──────────▶│ BORROWED │
          │        │◀──────────│          │
          └────────┘ end_borrow └──────────┘
   second     │  │                   │ second reference, publish
   reference, │  │ release_unique    ▼
   publish    │  │ (validated) ┌──────────┐
              └──┼────────────▶│  SHARED  │◀──────┐ resurrect (count > 0 when
                 │             └──────────┘       │ re-examined: only for a
                 │                   │ count = 0  │ conservative false positive)
                 │                   ▼            │
                 │             ┌──────────┐───────┘
                 │             │ RETIRING │  zero-count table / retire list
                 │             └──────────┘
                 │                   │ validated: no heap refs, no local refs,
                 ▼                   ▼            no host roots, not in a cycle set
          ┌──────────────────────────────┐
          │ RECLAIMED (cell freed; reset │
          │ to UNTRACKED on reuse)       │
          └──────────────────────────────┘
```

**Invariants.** These are checked by `tests/cascade.rs` and by debug
assertions.

1. *Count soundness.* For every tracked object, the applied count is at
   least the number of heap fields that hold the object at the last
   completed epoch boundary (Section 5), counting the delayed root
   increments. The count never under-approximates.
2. *Publication closure.* A published object references only published
   objects. An unpublished object is referenced only from its owner's
   locals and from unpublished objects of the same owner.
3. *Single writer.* An unpublished object's word is written only by its
   owner, and a published object's word only by the collector (or by the
   resynchronisation while the world is stopped).
4. *Reclaim condition.* An object is reclaimed only if all of the following
   hold:
   - its count is zero and its host root count is zero;
   - no thread holds it locally;
   - it is not borrowed and not a member of a pending cycle set;
   - either it is unpublished and its owner is the thread reclaiming it, or
     it is published and the epoch boundary that observed the zero has
     completed.

   A cycle is reclaimed only after the validation of Section 6.
5. *Sticky saturation.* A count that reached its maximum is never changed
   again by counting, so it cannot wrap around.

**Unique.** `alloc` returns a `UNIQUE` object that its single local
reference owns. When the compiler can prove that a program point is the
object's last use (this needs the uniqueness analysis, Section 9), it emits
`release_unique`. The runtime does **not** trust that proof blindly. It
reclaims immediately only if all of these hold:

- the state is `UNIQUE`;
- the object is not published;
- the count is 0;
- there are no borrows;
- the thread holds exactly one local reference.

If any check fails, the release drops one local reference, and the object
follows the shared path below. A wrong proof therefore costs a deferred
reclamation, never a premature one. This is the "a failed optimisation never
weakens safety" rule made concrete.

**Borrowed.** A scoped, non-owning reference to a unique object (`borrow` /
`end_borrow`). An object with an active borrow is never reclaimed. A
`release_unique` during a borrow is refused and falls back as above. In
this branch, borrows stay on the owner's thread. Lending an object to
another thread is a publication.

**Shared.** The object has, or had, more than one reference. An unpublished
shared object is counted directly by its owner, with a plain load and a
plain store. A published one is counted by the deferred scheme of Section 5.

**Retiring.** The count reached zero and the object sits in a zero-count
table. An unpublished object sits in its owner's table. A published one sits
in the collector's retire list. Re-examining it either reclaims it or, if
the count is positive again, returns it to `SHARED`.

## 4. Local references and the publication transition

**Local references** are references held in a thread's locals: stack slots
and registers in compiled code. They are *never counted*. This is deferred
reference counting in the sense of Deutsch and Bobrow (CACM 1976): only heap
references are counted, and the locals are examined when a zero count is
about to be acted on.

Cascade has two sources of local references:

- **Compiled code (future):** the conservative scan of the thread's stack
  that the safepoint protocol already provides (`gc::safepoint`,
  `gc::stack_scan`). A word that happens to look like a reference only keeps
  an object alive. Objects never move, so conservativeness is safe.
- **The Rust API (today):** `Mutator::hold` and `Mutator::drop_local`
  maintain a thread-local, non-atomic multiset of locally held objects. It
  stands in for stack slots until compiler integration, and it is how the
  tests drive the mechanisms. It is also what the tracing collector uses as
  extra roots for API threads, because their references live in Rust data
  structures that the conservative scan does not see.

**Publication** is the transition from "only my thread can reach this" to
"any thread may". `Mutator::publish(o)` walks the unpublished subgraph
reachable from `o`. Every object in it is unpublished and owned by the
current thread (invariant 2). The walk sets `PUBLISHED` on each object with a
release store. From then on, the object's count belongs to the collector.
The count transfers as it is, because the owner applied its changes
immediately.

The root of the walk also gets a **birth reference**: its count is raised by
one and a decrement is logged in the thread's current segment, so the
collector releases it like any other reference. The thread's last root
snapshot was taken before the object was published, so until the next one
nothing but the count protects what the thread goes on to do with it. Without
the birth reference another thread could store the new object into a parent
that is already dying, the collector could count that one field, and
reclaiming the parent (which decrements at once, Section 5) would free the
object while the publisher's own stores of it were still waiting to be
counted. The decrement also gets every publication root examined, even if no
store ever mentions it.

Publication must happen-before the operation that makes the object
reachable by another thread. `Mutator::store` into a published parent
publishes the child first and then stores the field with release ordering.
A future channel send, task spawn or global store must do the same.
Publication is one-way. An object is never unpublished, which would require
knowing that every other thread has dropped it.

### Relation to the String buffer owner word

String buffers (`codira_runtime`'s `string` module) carry an 8-byte *owner
word*: the thread pointer of the thread that allocated the buffer. That
thread alone may raise the buffer's fill in place, with plain loads and
stores. Any other thread appending copies. The two mechanisms answer
different questions:

- The owner word decides **who may write** the bytes above a buffer's fill.
- Cascade's ownership word decides **who counts** references to an object
  and **when** the object may be reclaimed.

They agree where they overlap. A `Mutator` is bound to one OS thread (it is
not `Send`), so an object a mutator allocates is unpublished and owned by
the same OS thread whose pointer a String buffer allocated there would
carry. Publication changes neither the owner word nor who may append in
place. It only moves the counting to the collector. The owner word was
written before the buffer became reachable and never changes, so it stays
valid for the buffer's whole life. Neither mechanism weakens the other:
`UNIQUE` grants no right to append, and the owner word grants no right to
reclaim.

Reclamation interacts with the owner word in one place: cell reuse. A cell
that Cascade reclaims is reused only through the allocator, and the
allocator writes a fresh owner word before the new buffer is reachable.
This is the same order that the owner word's argument relies on after a
tracing sweep.

String buffers are not allocated through Cascade on this branch. Making
them Cascade-managed is part of compiler integration (Section 9):
appending in place writes bytes, never references, so it needs no write
barrier.

## 5. Deferred counting and the epoch scheme

For published objects, Cascade uses the epoch-based concurrent reference
counting of Bacon, Attanasio, Lee, Rajan and Smith, "Java without the
Coffee Breaks: A Nonintrusive Multiprocessor Garbage Collector" (PLDI 2001),
the *Recycler*: mutators log, the collector applies at epoch boundaries.
The logs are not coalesced. Coalescing them in the manner of Levanoni and
Petrank, "An On-the-fly Reference Counting Garbage Collector for Java"
(OOPSLA 2001), is listed under future work in Section 10.

**Mutator side.**

- A store into a field logs `inc(new)` and `dec(old)` into the thread's
  local buffers, two plain `Vec` pushes. It performs no atomic operation and
  takes no lock.
- When both objects are unpublished, the owner applies the changes directly
  instead.
- At a *handshake* (`Mutator::safepoint`, or automatically when a buffer
  fills), the thread:
  1. reclaims its own unpublished zero-count objects;
  2. takes a *root snapshot*: the published objects it holds locally;
  3. moves its buffers and the snapshot into a
     packet, and pushes the packet onto the collector's inbox (one mutex
     acquisition per handshake);
  4. announces the current global epoch.

**Epochs.** The global epoch `E` advances from `b` to `b+1` only after every
registered mutator has announced `b`, or is quiescent. Before advancing, the
collector processes *boundary b*:

1. apply the increments of segment `b-1` (the operations logged before each
   thread's handshake into `b`), and the root snapshot of `b` as increments;
2. then apply the decrements of segment `b-2`, and the root snapshot of
   `b-1` as decrements.

All increments come before all decrements. Decrements are delayed by one
epoch because thread `U` may already be in segment `b` when it creates a
reference that thread `T`, still in segment `b-1`, then destroys. `T`'s
decrement must not be applied before `U`'s increment. This is the Recycler's
argument. Its consequence is invariant 1, and with it the reclaim rule:

> A published object whose count is zero after boundary `b` is referenced by
> no heap field created up to segment `b-1` and not yet destroyed, and by no
> thread's locals at that thread's handshake into `b`. Any later reference
> would have to be copied from one of those. So the object is garbage, and
> garbage stays garbage.

**Increments and decrements are kept separately; they are never netted.**
A thread's segment may contain an `inc(o)` that pairs with its own `dec(o)`.
Netting them would apply that decrement one epoch early, which breaks the
cross-thread argument above (a decrement in `T`'s segment can pair with an
increment that `U` logs in a later segment). The buffers are therefore two
logs. The collector, as the single writer of published counts, applies them
with plain stores. That, rather than coalescing, is where the saving over
per-assignment atomics comes from.

**Retire list.** Objects found at zero after boundary `b` enter the retire
list (`RETIRING`). They are reclaimed in later steps, a bounded number per
step, once the boundary that observed the zero has completed. Reclaiming an
object logs nothing. It decrements its published children directly (the
collector is their counts' single writer), and a child that drops to zero is
reclaimed in the same pass. The child is garbage by the same argument: its
only counted references came from a garbage parent, and the root snapshot
of the same boundary has been applied. A newly published object is the one
whose references may all still be uncounted, and its birth reference
(Section 4) keeps it away from zero until they are counted.

**Quiescence.** A thread that will not touch published objects for a while
(for example, while it blocks) calls `Mutator::quiescent(f)`. The thread
hands over its root snapshot, which the collector re-applies at every
boundary while the thread stays quiescent, so the epoch can advance without
it.

Leaving quiescence takes the opposite order from a handshake. The thread
first marks itself as taking part again, keeping its old epoch, and only
then hands over its new snapshot and announces the current epoch. In the
other order the collector, still counting the thread as absent, could apply
the snapshot at one boundary and take it back at the next without it, leaving
what the thread holds unprotected.

A thread that neither handshakes nor declares itself quiescent stops
the epoch. Nothing unsafe follows: Cascade simply reclaims nothing new, and
the tracing collector (Section 8) takes over under memory pressure.

**Relation to classic epoch-based reclamation.** Fraser's EBR (Practical
lock-freedom, 2004) frees a retired node after every thread has passed two
epoch announcements. Here the handshake into `b` is the announcement, and
the root snapshot replaces the critical-section discipline: a thread may
hold a published object across epochs, as long as the object appears in
its snapshots. `src/gc/cascade/epoch.rs` holds the announcement and advance
protocol, isolated so that it can be model-checked
(`src/gc/cascade/loom_tests.rs`).

## 6. Cycle reclamation

Counting never reclaims a cycle. Cascade uses trial deletion, as introduced
by Martínez, Wachenchauzer and Lins (1990) and made linear by Bacon and
Rajan, "Concurrent Cycle Collection in Reference Counted Systems"
(ECOOP 2001). It uses their candidate-buffer formulation, and the Σ- and
Δ-tests of the concurrent variant validate results computed while mutators
run.

**Candidates.** When a decrement leaves a count *non-zero*, the object may
be the last external entry into a garbage cycle. It is marked `BUFFERED`
and queued, at most once. Three other events count as such a decrement,
because each removes a reference that the pass would treat as external:
- dropping the last local reference to a counted, unpublished object;
- a queued zero count found positive again when it is re-examined (it was
  stored again while queued, possibly into a cycle through itself);
- the release of a publication root's birth reference, which is an ordinary
  decrement. Published candidates go to the collector's
candidate queue, and unpublished ones to the owner's local queue. A
candidate is the root of a possible garbage cycle, not a member of one.
Objects that are never decremented to a non-zero value never become
candidates. That filter, from Bacon and Rajan's paper, removes most of the
work.

**Synchronous pass (unpublished candidates, owner thread).** At a
handshake, the owner runs the three phases over its unpublished objects
only:

- *MarkGray*: compute trial counts with internal edges subtracted, where a
  local hold or a host root counts as an external reference.
- *Scan*: mark gray objects with a positive trial count, and everything
  they reach, black again.
- *CollectWhite*: what remains white is garbage.

Published children are outside the scope of the pass: by publication
closure they cannot be part of a cycle with unpublished objects. Nothing
else mutates the objects while the owner runs the pass, so the result is
exact. It reclaims at once: the owner decrements unpublished children
directly and logs the decrements of published children.

**Concurrent pass (published candidates, collector).** Mutators keep
running and mutating fields while the collector computes, so the result is
validated before it is acted on:

1. *Compute* (in one step, bounded by the step's budget). The collector runs
   MarkGray, Scan and CollectWhite on *trial counts kept in a side map*. The
   real counts are not modified, and only published, allocated objects are
   traversed. The white set `G` becomes a pending cycle set. Its members get
   `CYCLE` (the retire list defers them) and lose `TOUCHED`.
2. *Wait* for two epoch boundaries to complete. While applying increments
   (operations and root snapshots), the collector sets `TOUCHED` on every
   object it increments. One boundary is not enough: a thread that entered the
   next epoch before the set was computed may have stored a reference the
   computation saw, and that increment is applied by the second boundary.
3. *Validate* (the Δ-test and the Σ-test). Reject `G` if:
   - any member is `TOUCHED`, whether by an increment or by a root snapshot
     (some thread held it at its handshake); or
   - any member's count reached zero (the retire list will handle it); or
   - for some member, its count minus the edges from other members (read
     now) is non-zero.

   Otherwise `G` had no external heap references and was in no thread's
   locals at the cut of the last boundary. By invariant 1 and the Recycler
   argument, `G` is garbage.
4. *Reclaim* every member, and decrement the published children that are
   outside `G`. When a set is rejected, its members lose `CYCLE`. One
   live member rejects the whole set, but the set can also contain
   independent garbage cycles that no later decrement would ever queue
   again. So members that passed both tests on their own become candidates
   again, and the next pass separates them: a live one turns black. A member
   whose count reached zero while its set was pending is flagged `ZCT`, but
   is not queued for retirement until its set is released. Validation never
   accepts it, so it is queued exactly once.

**Why validation is sound when fields change during the pass.** MarkGray
reads fields that mutators are writing, so it may see a reference whose
increment has not been applied yet. Such a reference can cancel, in the trial
count, a real reference from outside `G`, and make a live set look white.

- Every store MarkGray could see happened before the computation ended, so
  its thread had announced at most the epoch after the last completed
  boundary. Its increment is applied within the next two boundaries, and
  sets `TOUCHED` on its target, which rejects the set.
- If no member is touched, MarkGray saw only counted references, so no
  applied reference from outside `G` existed. A reference from a thread's
  locals would be in one of its root snapshots, or was loaded from a field
  that was counted or that MarkGray saw, which the two cases above cover.

So a set that stays untouched was garbage when it was computed, and garbage
stays garbage: the Σ-test reads fields that no mutator can change.

**Bounds and the pressure valve.**

- Every step does at most `budget` units of work. A unit is an applied
  count change, a reclaimed object or a traversed edge.
- Each pass is seeded with a batch of candidates. The batch halves whenever
  a pass overflows its budget and doubles again when one fits (up to 4096).
  The overflowing pass's roots go back on the queue. Only a single candidate
  whose graph exceeds `CascadeConfig::max_cycle_pass` work units is
  abandoned. It loses `BUFFERED`, is counted in
  `CascadeStats::abandoned_passes`, and is left to tracing.
- The candidate queue is a hash set, and growing it rehashes every entry.
  `CascadeConfig::max_candidates` (65,536 by default) caps it, so that
  rehashing never costs a step more than a bounded amount. A candidate that
  does not fit is counted in `CascadeStats::candidate_overflows`. It puts
  the following steps under pressure, which ends in a tracing collection.
- The bytes of retiring and candidate objects are reported as
  `deferred_bytes` (`Cascade::stats`, and `MarkSweep::cascade_deferred_bytes`
  for heap accounting).
- When `deferred_bytes` exceeds `CascadeConfig::pressure_bytes`, the heap
  is within 1/8 of its limit, or a candidate overflowed since the last
  tracing collection, the step budget is multiplied by
  `pressure_multiplier`. If the pressure persists for
  `pressure_steps_before_trace` steps, Cascade runs the tracing collector
  (`MarkSweep::collect_blocking`, after the step has released its locks), so
  deferred garbage is never deferred forever.

## 7. Step latency and work accounting

`Cascade::step(budget)` (or `MarkSweep::cascade_step`) is the only place
collector work happens. It holds the heap's write lock for its whole
duration, which also serialises it against the tracing collector (Section
8). Within one step, it works through these phases in order, and stops when
the budget runs out:

1. continue the current boundary: apply up to `budget` increments, then
   decrements;
2. when the boundary completes, examine the checks left by a resync
   (Section 8) and the zero-count objects, advance the epoch, and validate a pending cycle set;
3. reclaim up to the remaining budget from the retire list;
4. run one trial-deletion batch on the remaining budget.

Starting a boundary moves whole logs and shares each root snapshot
between its increments and its later decrements. It never copies entries,
so its cost is proportional to the number of packets, not to the number of
logged operations. A boundary in progress keeps the epoch from advancing, so the increments
and decrements of one boundary are never interleaved with another's, even
across steps. A step completes at most two boundaries, because an idle
boundary costs no work units. Children that a cycle reclamation releases
are retired in the same step. Section 11 reports the measured step latency
at several budgets.

## 8. The tracing collector as the backstop

The tracing collector is unchanged when Cascade is off. When Cascade is on,
the collector calls the Cascade hook twice per collection, while the world
is stopped and the heap's write lock is held:

1. **Before marking:** every object held locally by an API mutator is an
   extra root.
2. **After sweeping:** *resynchronisation*. The tracing collector has just
   proved exactly which objects are live, and the heap fields are the truth.
   The hook therefore:
   - recomputes every tracked count from scratch: zero, then one increment
     per reference field of every live tracked object;
   - drops every logged operation and every pending delayed decrement, all
     of which describe changes already present in the heap;
   - drops the pending root decrements (their increments are gone).

   The recount applies every decrement at once, including the ones that
   Section 5 deliberately delays. That delay covered a thread which loaded
   an object after its last snapshot, and the cover is now gone. The
   resynchronisation restores it with its own root snapshot of every
   thread's exact local references, available because the world is
   stopped. The snapshot is applied immediately, and its decrements wait
   one boundary longer than a normal snapshot's: until after the first
   boundary whose snapshots were all taken after this point.

   It then rebuilds the queues from survivors only. The sweep may have
   freed what they name, so only addresses are compared, and nothing is
   dereferenced:
   - root snapshots that were handed over but not yet applied are kept,
     filtered to survivors;
   - standing snapshots are filtered too;
   - the owners' zero-count and candidate queues keep their surviving
     entries;
   - every surviving published object that some dropped piece of work
     named (a decrement, a check, a retire or candidate entry, a pending
     cycle set), and every published survivor with a zero count, becomes a
     check for the next boundary.

   Without the last step, garbage that the conservative stack scan
   retained, or a cycle whose candidate-making decrement was dropped, would
   fall out of every queue.

   One case is not covered: garbage that the conservative scan retained
   after the sweep freed what referred to it, when no queue names it. A
   single **unpublished** object is recounted to zero but was never in its
   owner's zero-count queue (its count was above zero when the owner
   dropped its last hold); a **published cycle** is recounted to the
   references inside it, nonzero, and no decrement made it a candidate (the
   sweep issues none, and only survivors that dropped work named, or whose
   count is zero, become checks). Cascade does not free either; the next
   tracing collection that no longer sees the stale word does. That is
   retention, never a free. Resynchronisation cannot simply queue every
   unheld zero-count unpublished survivor, because an object compiled code
   adopted and still holds in a frame looks the same (tracked, held by no
   API mutator, counted zero); telling them apart needs an owner recorded
   in the word. Measured with `randomized_threads_with_tracing_against_the_oracle`
   (six processes on four cores): in 10,000 seeds four runs left one
   unpublished object (state Shared, count zero, in no queue, no
   referrers), and in the next 1,800 one run left a published object
   (count 2, touched). The test now accepts a leftover only if it is closed
   (each object's count equals the references to it from the other
   leftovers, nothing borrowed, no work queued) and checks that a tracing
   collection then reclaims it.

So the tracing collector reclaims every garbage cycle, including cycles
that an abandoned pass or an obstinate mutator left behind. It also
repairs every count that drifted upwards: references inside garbage that
was freed, saturated counts, and hot-reload migrations that dropped
fields. `MarkSweep::map_memory` runs the same resynchronisation after a
migration.

The lock order is fixed: stop-the-world, then the heap lock, then
Cascade's collector state; mutator handshakes take only the inbox lock.
Cascade steps never poll a safepoint while holding a lock, so a
stop-the-world can always make progress.

## 9. What compiler integration needs

Item 4's `release_unique` is built (Section 12): compiled code built with
`--cascade` releases unique objects at their last use. Everything else in
this list is not built yet, and compiled code emits no retains, releases
of shared objects, write barriers, publications or handshakes. The full
integration needs the following, most of it from the escape and
uniqueness analysis:

1. **Allocation:** allocate through the Cascade entry point when the
   program opts in, so the word starts as `UNIQUE`.
2. **Field stores:** a write barrier at every store of a reference into a
   heap object, array elements included. The barrier loads the old value,
   stores the new one, and logs inc and dec. It is cheap when both objects
   are unpublished (plain load and store) and two buffer pushes otherwise.
   The Rust API swaps the field of a *published* object atomically. Two
   threads may race on it there, and each overwritten reference must be
   released exactly once. This swap is most of the measured cost of a
   published store (Section 11). Compiled code could use a plain load and
   store instead, if the language rules out unsynchronised races on
   reference fields (Section 10).
   The barrier must cover runtime-internal stores too: array `push` and
   `grow`, `Map` and `String` internals, hot-reload migration.
3. **No local counting.** Locals are found by stack scanning, so the
   compiler emits nothing for copying a reference between locals or
   passing it as an argument. This is where deferred RC wins.
4. **`release_unique`** at the last use of an object that the analysis
   proves unique and non-escaping, and **`borrow` / `end_borrow`** around
   scoped borrows. A wrong proof only defers (Section 3).
5. **Publication** before every operation that lets another thread reach an
   object: channel send, task spawn, captures moved into a spawned task,
   stores into globals or into published objects. The analysis can elide it
   where it proves the object is already published, or never escapes.
6. **Handshakes** at safepoints. The thread scans its *own* stack for the
   root snapshot. `stack_scan` already captures the callee-saved registers,
   and it would be extended from a test-only function. An inline poll keeps
   the cost at one relaxed load when no epoch is pending.
7. **Precise stack maps** (`aurora/stackmaps`) would make the snapshots
   exact, but they are not required. Conservative snapshots are safe.

The tests use a Rust-level `Mutator` API that has exactly these entry
points.

## 10. Assumptions and what is unverified

- **Data-race freedom of compiled code.** The single-writer argument
  assumes that two threads never race on a reference field without
  synchronisation. The Rust API uses atomic field accesses, so it is sound
  in Rust terms. In compiled code, publication happens-before sharing only
  if the language rules out data races on references, or if every racy
  store goes through the barrier with release ordering. *Unverified*: this
  is a language-level decision.
- **The concurrent pass reads fields while mutators write them.** The Rust
  API uses atomic loads. Generated code would use plain stores, and reading
  those is formally a race (word-sized and aligned in practice). Precise
  stack maps do not change this.
- **The soundness arguments are informal.** They follow the published
  Recycler and Bacon–Rajan proofs, adapted to separate inc and dec logs,
  root snapshots, publication and resynchronisation. The adaptations were
  checked by randomized testing against a reachability oracle, and the
  epoch announcement and publication protocols were model-checked with
  `loom` at small bounds (preemption bound 3). Two mutations of the
  protocol were checked to make the models fail: announcing before pushing
  the packet, and storing the field before publishing the word. `loom`'s
  model of relaxed atomics is incomplete, and it did *not* catch
  weakening the announcement store from release to relaxed. The models
  therefore establish the interleaving properties, not the weakest
  orderings that would suffice. There is no mechanised proof of the whole
  scheme.
- **Testing found five bugs, which are fixed.** The randomized oracle and
  the concurrent stress test found, in order:
  1. a resynchronisation dropped the delayed-decrement cover (use after
     reclaim);
  2. a resynchronisation re-queued snapshots that named freed objects
     (double free);
  3. a rejected cycle set leaked the garbage cycles it shared with live
     objects;
  4. a cycle-set member that reached zero was queued twice (double free);
  5. a queued zero count that rose again lost its candidacy (leak).

  Each test now passes repeatedly, but the coverage is that of randomized
  testing.
- **Tests share the safepoint registry.** The conservative scan sees every
  parked thread in the process, including threads of unrelated tests. The
  Cascade tests therefore live in their own test binary
  (`tests/cascade.rs`), so their many threads do not add false retentions
  to the heap tests' exact accounting.
- **Liveness.** Reclamation of published objects depends on every mutator
  handshaking or being quiescent. One stuck thread stops RC reclamation, and
  only the pressure valve then reclaims, through tracing.
- **Not measured on other platforms.** Everything was run on x86-64 Linux
  only (Section 11). `loom` does not model weak memory beyond C11, and
  nothing was run on AArch64.
- **Relocation with Cascade attached.** The experimental relocation
  (`CODIRA_GC_COMPACT=1`, `MarkSweep::set_compaction`) evacuates sparse
  blocks and rewrites heap slots. Cascade's thread-local logs, root
  snapshots, standing roots, retire list, candidate queue, pending cycle
  set and local holds store raw header addresses. The two work together
  this way (`collect_impl`):
  - **Local holds are pinned.** They stand in for stack slots, and the Rust
    code holding them keeps their addresses, exactly as a stack does; like
    stack-referenced objects they never move (`Cascade::pinned`).
  - **Everything else is rewritten.** After evacuation has rewritten the
    heap's slots, `Cascade::forward` rewrites every address the engine
    keeps through the forwarding table: the packets in the inbox (logs,
    checks, root snapshots), the collector's phase, held packets, delayed
    and root decrements, standing snapshots, pending checks, retire list,
    candidates and pending cycle set, and every thread's logs, zero-count
    table and candidates. All of these are reachable while the world is
    stopped. The resynchronisation runs before evacuation (on the old
    addresses), so most of them are already short.
  - Compiled code's unique objects need neither: their only references are
    in stack slots and spill words, which pin them.

  The alternative, pinning every block that holds an object Cascade names,
  was not taken: after a resynchronisation every surviving published
  object with a zero count is a pending check, and pinning them all would
  keep most sparse blocks from being evacuated. Tested by
  `relocation_moves_objects_while_cascade_is_attached`,
  `relocated_cycle_candidates_are_still_reclaimed_by_cascade`,
  `sustained_allocation_with_relocation_on` and
  `concurrent_stress_with_relocation_never_reclaims_a_held_object` in
  `tests/cascade.rs`. The second is the negative control: with the
  rewrite left out it fails (moved cycle candidates fall out of their
  queue, and only 8 of their 80 objects are reclaimed by Cascade).
- **Not built:** user-visible destructors (deliberately), cross-thread
  borrows, unpublication, compiled-code self stack scans for snapshots,
  coalescing of the logs (Levanoni–Petrank style: one entry per object per
  segment), generational candidate filtering, parallel collector threads.

## 11. Measurements

**Machine and method.** One cloud VM: Intel Xeon @ 2.10 GHz, 4 vCPUs,
15 GB of RAM, Linux 6.18, stable Rust 1.97.1, release profile. The VM is
shared, so the noise is real. Every number below is the median of 11
samples (31 for the header comparison), with the minimum in parentheses.
They come from `cargo bench -p codira_memory --bench cascade` and
`--bench gc`, run on the branch after its rebase onto main. Heaps in the
Cascade benchmark have pacing turned off; otherwise paced collections
would reclaim the garbage before Cascade does.

### Header change (Cascade off)

The ownership word replaces the upper half of `inline_capacity`.
`--bench gc` was run alternately on origin/main and on this branch, two
rounds each. Medians are in ns per object, collection in ms:

| workload | main, round 1 | main, round 2 | branch, round 1 | branch, round 2 |
|---|---|---|---|---|
| alloc 200,000 x 8 B, fresh heap | 23.64 | 24.65 | 23.75 | 23.81 |
| alloc 200,000 x 8 B, after a collection | 23.64 | 22.63 | 22.81 | 22.95 |
| collect 100,000 live + 100,000 dead | 2.09 | 2.10 | 2.14 | 2.13 |

There is no difference beyond run-to-run noise. The collection is 1 to 2
percent slower on the branch in both rounds, which is within that noise
but stated here anyway. These rounds were run before the rebase, on the
previous main.

### Cost per assignment (one increment plus one decrement), ns

| what | median (min) |
|---|---|
| plain field store, no barrier | 0.65 (0.63) |
| atomic swap of a field (the published barrier's store) | 8.65 (7.91) |
| naive atomic RC, 1 thread | 15.61 (15.15) |
| naive atomic RC, 4 threads on one object | 62.48 (57.59) |
| side-table RC (`Mutex<FxHashMap>`), 1 thread | 25.70 (24.82) |
| **Cascade, unpublished** (owner counts with plain stores) | **10.61 (10.39)** |
| **Cascade, published, mutator side** (swap + two log pushes) | **28.05 (26.54)** |
| Cascade collector, per applied inc or dec | 4.17 (3.69) |
| Cascade, published, 4 threads + collector thread (wall) | 11.46 (9.53) |
| `hold` + `drop_local` (API stand-in for stack slots; compiled code pays nothing) | 5.92 (5.57) |
| `alloc` + `release_unique` | 72.77 (60.61) |
| `MarkSweep` alloc, tracing every 64K objects | 30.55 (28.08) |

**After the lock-free release and runtime-built arrays** (`split`,
`lines`, `chars`, `bytes` adopted and released; same method, 11 rounds):

| kernel | on/off time [95% CI] | peak RSS off/on (MiB) | peak GC heap off/on (MiB) | collections off/on | released |
|---|---|---|---|---|---|
| server.requests | 0.934 [0.889, 0.958] | 47.8 / 42.1 | 30.3 / 30.6 | 16 / 11 | 400,003 objects, 44.4 MiB |
| server.long_run_heap_128 | 0.891 [0.855, 0.919] | 170.8 / 148.6 | 113.2 / 113.5 | 22 / 15 | 2,000,003 objects, 221.6 MiB |
| graph.cyclic_graph | 0.942 [0.927, 0.989] | 31.6 / 41.4 | 18.4 / 22.2 | 20 / 18 | 81 objects, 12.5 MiB |
| regions.scratch_arrays_heap | 0.489 [0.472, 0.512] | 8.3 / 4.3 | 4.0 / 0.0 | 196 / 0 | 100,000 objects, 783 MiB |

The server now gains: each request's two `split` results are released, a
third of the collections go, and the peak resident set falls 12-13%.
`graph.cyclic_graph` still peaks higher (+9.8 MiB RSS). Releases lower
the payload bytes pacing counts, so a first guess was that collections run
later while garbage cycles pile up. Counting the released bytes toward
pacing as if still allocated was measured (7 rounds) and is not the
explanation: the peak stayed higher (31.7 -> 38.6 MiB RSS) with *more*
collections than without Cascade (23 against 20), and server.requests
lost half its speedup (0.968 against 0.919). The cause is not found.

Remeasured later (11 rounds, after the collector changes (leaf objects not traced, parallel marking, the root registry)
and main's merges), the gap is gone: off/on RSS 41.1 / 41.7 MiB, peak GC
heap 22.2 / 22.2 MiB, time 0.951 [0.943, 0.963]. It closed because the
Cascade-off figure is higher, not because Cascade's fell: rebuilt at the
commit of the table above, Cascade off peaks at 41.8 MiB RSS and 23.3 MiB
GC heap with 22 collections, as today. The 31.6 MiB of the earlier runs
does not reproduce at the same commit, and why it differed is not known.

**Reading these honestly:**

- **Unpublished counting wins** against single-thread atomic RC: 10.6 ns
  against 15.6 ns. Most of the 10.6 ns is the barrier's checks, not the
  count.
- **The published mutator path loses** against single-thread atomic RC:
  28 ns against 15.6 ns. Most of the difference is the field *swap*, which
  is needed only because the Rust API allows racing stores (Section 9).
  The collector then spends about 4 ns more per applied change.
- **Under contention Cascade wins clearly.** With 4 threads, Cascade's wall
  time is 11.5 ns per assignment, against 62 ns for naive atomic RC on one
  shared object. These are different workloads, though: here each thread
  stores into its own published object, and the counts are applied by a
  separate collector thread.
- **The side table loses** to the in-header word: 26 ns against a few ns of
  plain loads and stores.
- **`release_unique` is not yet cheap.** An allocation plus a release costs
  73 ns, against 31 ns for an allocation that is left to tracing. The
  release takes the heap's write lock once per object. Freeing into the
  thread's own allocation run, without the lock, is future work.

### Cycle reclamation throughput (M objects per second)

200,000 garbage objects, in rings of the given size, from the drop to
complete reclamation:

| rings of | published, concurrent pass | steps (budget 65,536) | unpublished, owner's pass | one tracing collection |
|---|---|---|---|---|
| 2 | 2.09 (1.82) | 52 | 2.93 (2.64) | 120 (111) |
| 16 | 1.84 (1.54) | 37 | 4.12 (3.49) | 121 (94) |
| 128 | 3.05 (2.56) | 26 | 4.57 (3.08) | 149 (58) |

**Tracing is 30 to 60 times faster at reclaiming pure garbage.** It marks
nothing here (no live objects) and sweeps by blocks. Trial deletion pays
for hash-map trial counts, and for validating each set two boundaries later.
Cascade's case for cycles is therefore not throughput. It is that the work
is incremental and bounded per step (the next table), and that it needs no
stop-the-world over the whole heap. Comparing against a tracing collection
over a large *live* heap was not measured.

### Step latency (3 mutator threads, collector on the remaining core)

The mutators produce published garbage rings and published stores without
pause. Times are those the step held the heap lock; the wait for the lock
is reported separately:

| budget | steps | median | p99 | p99.9 | max | lock wait, max |
|---|---|---|---|---|---|---|
| 256 | 46,001 | 16.1 us | 63.7 us | 129 us | 3.73 ms | 3.22 ms |
| 1,024 | 11,839 | 58.7 us | 165 us | 308 us | 4.05 ms | 1.90 ms |
| 4,096 | 3,377 | 260 us | 579 us | 885 us | 1.27 ms | 1.57 ms |
| 16,384 | 2,448 | 241 us | 725 us | 1.26 ms | 2.84 ms | 1.30 ms |

At 16,384 the median work per step is 7,302 units: the queues ran dry
before the budget did.

**These are measured bounds on one machine, not guarantees:**

- The p99.9 scales with the budget, at about 0.3 to 0.5 us per unit at
  small budgets.
- The maxima, a few ms, are outliers of a few steps in tens of thousands.
  The two causes measured are rehashing the candidate queue, which the cap
  bounds (Section 6), and preemption of the collector thread on the shared
  VM.
- Before the cap, a single step reached 43 ms of CPU time while it rehashed
  1.8 million queued candidates. That is why the cap exists.
- Thread CPU time can exceed the lock-held time. It includes the wait for
  the lock and the pressure-triggered tracing collections, neither of which
  is counted as the step's own work.

## 12. Compiled code: unique objects released at their last use

`codira build --cascade` (or `CODIRA_CASCADE=1`; `codira run --cascade`)
turns on the part of Section 9 that needs no knowledge of stack slots:
item 4, `release_unique` at the last use of an object the compiler proves
unique. It is off by default.

**The analysis** (`codira_hir::uniqueness`, query `unique_releases`). A
`let` binding of a plain name whose initializer is a heap allocation site
of the function's own code (a class instance, an array literal, an array
built by `array_filled`, `copy`, `map`, `filter` or a slice) holds the
only reference to its object if every mention of the binding is a
*non-copying use*: the base of a field access or an index, the receiver of
a builtin array method, the iterable of a `for` loop over an array, or an
argument of a direct call to a function of the same module whose escape
summary says the parameter neither escapes nor is returned. Any other
mention -- an assignment, a copy into a binding, field, element, tuple or
closure, a return, a comparison, a mention inside a closure, `handle` arm
or `spawn` -- disqualifies it. That rule alone rules out every other
reference, in a local, the heap, a task, the host or the runtime, so the
escape analysis's verdict is not required: arrays the runtime grows with
`push` (which the escape analysis keeps out of frames) qualify. The release
point is after the last statement of the declaring block that mentions
the binding, or after the block's tail. A path that leaves the block early
skips the release and leaves the object to tracing.

**Code generation** (`codira_codegen`'s `ir/body/cascade.rs`). The sites
the analysis lists allocate through `codira.cascade.new` or
`codira.cascade.new_array`, which set the ownership word to `UNIQUE`; the
release calls `codira.cascade.release_unique`. Nothing is emitted for a
site placed in the frame (`--frame-alloc`) or a region, in a function that
declares `@noalloc` or `@realtime` (a release takes the heap's lock), or in
an instance of a generic function. Every other object is allocated and
collected exactly as without `--cascade`.

**The runtime** (`src/gc/cascade/compiled.rs`). The engine is attached the
first time such code allocates. `release_compiled` reclaims the object at
once only if its word is exactly that of a fresh unique object (`UNIQUE`,
unpublished, no count, no borrow, no queue flag), the cell is allocated,
and the host does not root it; otherwise it counts a refusal
(`CascadeStats::unique_fallbacks`) and leaves the object to tracing. The
release is *shallow*: compiled code maintains no counts, so the objects
the released one refers to are left to tracing. Stale copies of the
reference in dead stack slots or spill words are harmless: the collector
resolves every stack word through the heap's object lookup, precise words
included, so such a word names a free cell (ignored) or a reused one
(whose live object it keeps one collection longer).

**Thread locality and publication.** A unique object is never sent to
another thread: a `spawn`, a channel, a group result or the host would be
a copying use. Today `spawn` takes scalars only, channels carry scalars,
and a group's result is the only compiled-code value that crosses threads,
so publication has nothing to do for unique objects; it becomes necessary
with counted shared objects, which are not built.

**Tests.** `codira_hir`'s `uniqueness::tests` (one per disqualifying use
and release point); `crates/codira_runtime/tests/cascade_compiled.rs`
(results with and without `--cascade`, exact release counts, no refusals,
early exits, collections forced by a heap limit, fewer collections);
`frame_alloc_differential::cascade_does_not_change_results` (seeded random
programs with Cascade off and on, frame allocation off and on, `-O 0`; a
refusal fails the test, since it would mean the analysis was wrong);
`tests/cascade.rs`'s `compiled_*` tests (refusals for untracked, rooted
and counted objects; releases across a collection). Every test program of
the runtime and compiler suites runs with `--cascade` when the environment
sets `CODIRA_CASCADE=1` (`codira_test`'s drivers read it), which turns
those suites into a differential test of Cascade against tracing alone.

**What is not built, and why it is not done piecemeal.** Counting shared
objects of compiled code (retain and release where an object can be
shared, plain-store bookkeeping where it is thread-local, publication when
it reaches another thread) is sound only if *every* creation of a heap
reference to a counted object is counted. A count that misses one
reference under-approximates, and the object is reclaimed while reachable.
That rules out turning barriers on one construct at a time. The pieces it
needs, all together:

1. A write barrier at every store of a reference into heap memory in
   generated code: class fields, array elements, value structs, tuples,
   optionals and enums holding references, record literals, closure
   environments, `spawn` argument blocks.
2. The same in the runtime wherever it copies references into objects:
   `copy`, `map`, `filter`, slices, `append`, `insert`, growth (which moves
   references and so needs none), group results, snapshots, hot-reload
   migration, and the host API. Each must count, or make what it touches
   untracked (sticky) before the copy exists.
3. A self-scan of the thread's own stack (frame records precisely, the
   rest conservatively, region root spans) at each handshake, to validate
   zero-count objects before reclaiming them: compiled code's locals are
   not counted (deferred counting, Section 4).
4. Publication of everything a value reaches before it crosses to another
   thread: today only a group's result does; values crossing tasks will
   add more.

Until all four exist, compiled code releases only what the uniqueness
analysis proves has no other reference, which needs none of them.

## 13. Measurements of compiled code with `--cascade`

One cloud VM (4 vCPUs, Linux 6.18, stable Rust 1.97.1), shared, so the
noise is real. Release builds.

**AURORA kernels** (`scripts/cascade_ab.py`: each workload built with and
without `--cascade` by the same compiler, run under the AURORA host and the
suite's heap caps, interleaved in shuffled order, 11 rounds after a
warm-up; medians, the on/off time ratio with a bootstrap 95% interval; the
check values agree):

| kernel | on/off time [95% CI] | peak RSS off/on (MiB) | peak GC heap off/on (MiB) | collections off/on | released |
|---|---|---|---|---|---|
| graph.binary_trees | 0.993 [0.983, 1.002] | 36.6 / 36.7 | 32.0 / 32.0 | 100 / 100 | 0 |
| graph.cyclic_graph | 0.994 [0.971, 1.012] | 33.5 / 40.8 | 18.5 / 22.0 | 18 / 15 | 81 objects, 12.5 MiB |
| graph.linked_list | 0.999 [0.985, 1.007] | 261.3 / 261.3 | 256.0 / 256.0 | 10 / 10 | 0 |
| server.requests | 0.999 [0.967, 1.045] | 47.8 / 47.8 | 30.3 / 30.3 | 16 / 16 | 3 objects, 1.7 MiB |
| server.long_run_heap_128 | 0.989 [0.969, 1.017] | 170.6 / 170.7 | 113.2 / 113.2 | 22 / 22 | 3 objects, 8.0 MiB |
| regions.scratch_arrays_heap | 0.465 [0.451, 0.473] | 8.2 / 4.2 | 4.0 / 0.0 | 196 / 0 | 100,000 objects, 783 MiB |

From an earlier 7-round run (before the resynchronisation fix below, which
does not affect these kernels' release paths): `collections.push_10m` 1.030
[0.986, 1.066], `map_filter_sum_eager` 0.998, `map_collect` 0.969 [0.922,
1.018], `filter_collect` 0.987, `regions.list_heap` 1.012 [0.987, 1.032];
their peak memory and collection counts did not change.

**Reading these honestly:**

- **It wins where garbage is unique and short-lived:** scratch arrays are
  reclaimed as they die, so the kernel never collects, its peak heap stays
  under a block and it runs 2.1 times faster.
- **It does nothing for object graphs and string churn.** The graph
  kernels' garbage is trees and cycles stored in fields, and the server's is
  strings and arrays the runtime builds (`split`): a shallow release frees
  neither. That needs counting (Section 12, not built).
- **`graph.cyclic_graph` peaks higher: +7.3 MiB RSS, +3.5 MiB GC heap**,
  with 3 fewer collections. Releasing its two per-round arrays lowers the
  payload bytes pacing counts, so tracing collections run later and at
  other points of each round, while the garbage cycles keep accumulating.
  This is a loss, not noise (the same in both runs).
- **A first measurement found `server.requests` 5.9% slower** [1.056,
  1.071] while releasing three objects: attaching the engine made every
  tracing collection run the resynchronisation's walk over the whole heap.
  The engine now skips it when no mutator ever registered (Section 8); the
  table above is after that fix.

**Cost per release** (`cargo bench -p codira_runtime --bench cascade`, ns
per loop iteration, median of 15; the 16 MiB-limit runs are within 2% of
these):

| workload | off | on, heap lock | on, lock-free | collections off/on | peak heap off/on (KiB) |
|---|---|---|---|---|---|
| two small objects per iteration | 62.7 | 154.2 | 58.8 | 15 / 0 | 12,416 / 64 |
| one 4-element array literal | 38.0 | 59.5 | 31.2 | 22 / 0 | 12,416 / 128 |
| two 256-element arrays | 638 | 323 | 358 | 197 / 0 | 12,416 / 132 |

The first release path took the heap's write lock per object and was 2.6
times slower than tracing on tiny objects. The release now gives a cell
back to the thread's own allocation run when it is the last cell the
thread bump-allocated there (`Heap::release_last_cell`): the run's cursor
moves back over it, with no lock and no atomic read-modify-write (the
counts go to the thread's single-writer counters). Code generation emits
the releases due at one point latest binding first, so a loop's
temporaries come back in the reverse of their allocation order. Any other
cell (not last in the run, large, or with an out-of-line payload) is freed
under the lock as before. With it, Cascade is faster than tracing on all
three workloads; the two 256-element runs differ only within the noise of
this shared VM (their arrays are large objects, released under the lock in
both builds).

Accounting stays exact: live bytes are what the last sweep kept plus each
thread's allocated bytes minus the bytes it released into its run, and
`CascadeStats::unique_reclaimed` adds the threads' counts (read before the
collector's lock, keeping the lock order).

The AURORA table above was measured with the locked release. The kernels
it helps (`regions.scratch_arrays_heap`) release large arrays, which still
take the lock.

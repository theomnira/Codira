# Open limits, and ways round them

Each entry says what stops short today, and a design that would get past it.
Only the entries marked built exist. A design here has not been tried unless
it says so.

## A failure ended the whole process (built)

Fault domains: [the specification](specs/fault-domains.md). Still open there:
Windows, panics in spawned tasks, and the C API and bindings.

## The post-quantum code is unaudited (built, partly)

`std.crypto.xwing` joins ML-KEM-768 with X25519, so a flaw in the ML-KEM
mathematics or code that weakens its secret still leaves X25519. It does not
help against a memory-safety or crash bug in that code, and it is not an
audit. Signatures have no hybrid yet: the same idea is to require both an
Ed25519 and an ML-DSA signature over the same message.

## Containing a Bun panic needs a C compiler on the user's machine

`codira bindgen --runtime bun --addon` compiles a guard when the bindings are
made, so without a compiler, and on Windows, a panic ends the process.

Design: self-guarding libraries. The compiler gives each exported function a
second entry of one fixed shape, `(arguments, result) -> fault`, which sets the
guard inside the library and calls the function. `bun:ffi` calls that entry, so
no addon and no C compiler are needed, on any target the compiler builds for.

To settle first: the jump on Windows x86-64, where `longjmp` unwinds through
structured exception handling unless the buffer says not to; and how the guard
composes with a host runtime's own.

## Hosted CI runners stop a job after six hours

A 72-hour load run does not fit one job on a hosted runner.

Design: a relay. A workflow runs 5.5-hour segments one after another, each
starting the services fresh, driving load with injected faults, and saving
memory, latency and crash counts; a last job joins them.

What it cannot show: no process in it lives longer than 5.5 hours, so a leak or
a counter overflow that needs longer would be missed. It is evidence about
crash rate and memory slope, not a 72-hour run, and must not be reported as
one. A real one needs a machine that stays up. Neither can start until the two
services exist.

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

## Containing a Bun panic needed a C compiler (built, partly)

A library now guards its own exported functions of scalars that can only
panic: each has a second entry that marks the point to return to and reports
the failure, and the `bun:ffi` bindings call it. No addon and no C compiler.

Still open:

- Functions that allocate or call other libraries still need the addon, and so
  a compiler: the guard gives them no memory and no host.
- Windows. The second entry is not built there, because `longjmp` on x86-64
  unwinds through structured exception handling unless the buffer says not to.
- A stack overflow ends the process.

## A server's memory grew far past its heap (built, partly)

Under eight minutes of load the example cache reached 1.3 GiB of resident
memory for some 35 MiB of entries, still rising: glibc keeps an arena for each
thread, and what the collector frees stays in the arena it came from. A built
executable now caps glibc at two arenas, and the same run ended at 379 MiB
(the ledger: 102 MiB instead of 280), at the same request rate, on x86-64
Linux. `MALLOC_ARENA_MAX` overrides it.

Still open: 379 MiB is still ten times the data, `codira run` and hosts that
load a Codira library keep their own allocator settings, and whether the level
holds for hours has not been measured.

## Hosted CI runners stop a job after six hours (built, partly)

A 72-hour load run does not fit one job on a hosted runner.

A relay runs it in pieces: the `Load relay` workflow runs segments of up to 5.5
hours one after another, each starting the two services of
[examples/services](../examples/services/README.md) fresh, driving load with
injected faults (`scripts/loadrun.py`), and saving memory, latency and crash
counts; a last job joins them.

What it cannot show: no process in it lives longer than a segment, so a leak or
a counter overflow that needs longer would be missed. It is evidence about
crash rate and memory slope, not a 72-hour run, and must not be reported as
one. A real one needs a machine that stays up.

# Why Codira?

Imagine updating a rate limiter while a service is handling requests. You
want the new code to fix a calculation, keep every client's balance within
bounds, and preserve the balances already in memory. Each of those promises
needs a different check.

## Say exactly what must hold

The [rate limiter example](https://github.com/theomnira/Codira/tree/2612/examples/updates/rate_limiter)
gives each client a bucket of tokens. Requests spend tokens and time refills
the bucket. The refill function declares this condition on its result.

```codira
ensures 0 <= result && result <= cap
```

The caller must meet the function's `requires` conditions. Given those
assumptions, the compiler uses Z3 to prove the `ensures` clause at build
time. A successful proof adds no runtime check for that clause.

**A full bucket and an empty bucket can both satisfy this contract.**
Suppose the bucket starts empty, holds 100 tokens, and earns 65,536 tokens
per time unit. After 65,536 units it should be full. In
[version 1](https://github.com/theomnira/Codira/blob/2612/examples/updates/rate_limiter/v1/src/mod.code),
the product is 2³², which wraps to zero in the 32-bit calculation. The
function returns zero. The range guarantee still holds.

[Version 2](https://github.com/theomnira/Codira/blob/2612/examples/updates/rate_limiter/v2/src/mod.code)
checks the remaining space before multiplying. To catch this bug in a future
rewrite, keep the example as a regression case or specify when the bucket
must be full. The choice of what to prove belongs to the programmer.

## Change code while the program runs

Hot reload lets a running program replace code while retaining live objects.
If an update also changes a record layout, the runtime needs a way to map
old fields to new ones. A field rename, for example, can preserve a client's
balance through an explicit `@renamed(from:)` mapping.

For supported updates, `codira update prove` can produce a certificate.
A runtime configured with `UpdatePolicy::RequireCertificate` checks the
proof obligations again before accepting the update. A changed function
can keep its declared contract while returning a different answer. That is
exactly what the refill fix needs.

The [certificate gate](https://github.com/theomnira/Codira/blob/2612/docs/specs/update-certificates.md)
is an early, opt-in feature in 26.12. The range contract alone still cannot
tell the runtime which refill algorithm you intended.

## Choose where computation runs

The rate limiter can run as native CPU code. Other workloads can use
specialized kernels in the same language. For example, `@target(gpu)`
selects NVIDIA PTX generation, while `@target(qpu)` describes quantum
kernels for QIR or OpenQASM. Each target has its own supported operations.
Generating code for two targets does not establish that they behave identically.

## Where the design is heading

The [research agenda](https://github.com/theomnira/Codira/blob/2612/research/AGENDA.md)
asks whether programs could also carry independently checkable evidence
about performance, energy use and equivalence across hardware. These are
research questions. The [26.12 release notes](https://github.com/theomnira/Codira/blob/2612/RELEASE_NOTES_26.12.md#status-for-production-use)
describe current limits and explain why the release is still unsuitable
for production or mission-critical use.

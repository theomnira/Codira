# Welcome to Codira

Codira is a statically typed systems language that compiles ahead of time.
Its design starts with a question. **Which promises about a program can
the compiler and runtime check for you?**

A function can promise to keep a value within bounds. A running service can
require evidence that an update preserves its contracts before accepting new
code. Codira also lets you describe work for different processors in one
language, with different capabilities on each target.

[Why Codira?](why-codira.md) follows a rate limiter through a bug and a live
update. To start coding, [build Codira](install.md) and
[run your first program](hello-world.md).

## Choose a path

- **Learn the language.** Start with [values and variables](bindings.md),
  then use [functions](functions.md) and [loops](flow.md) to model a token bucket.
- **Build a package.** Split code into [modules](modules.md), use the
  [standard library](stdlib.md) and handle [file errors](errors.md).
- **Explore guarantees.** Try a [contract](contracts.md), follow a
  [live update](updates.md) or inspect [memory use](memory.md).
- **Debug a problem.** Start with [tests](testing.md) or
  [troubleshooting](troubleshooting.md).

The language examples use the [Hello World package](hello-world.md).
Unless a chapter names another file, replace the contents of `src/mod.code`
with the example and run `codira run` from the package directory.

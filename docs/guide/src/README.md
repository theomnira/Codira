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

# Command line basics

From the root of the Codira checkout, run the bundled example.

```sh
codira run --manifest-path examples/hello/codira.toml
```

The example prints a greeting, three squares, and a line about pi. The
`--manifest-path` flag selects a package without changing directories.

For a native executable, switch to the [minimal package](hello-world.md) you
created and run the following commands.

```sh
codira build --exe
./target/hello
```

If the compiler reports that it cannot find `codira-launcher`, check that
both binaries from the same build are in the same directory. If the launcher
is installed separately, set `CODIRA_LAUNCHER` to its absolute path.

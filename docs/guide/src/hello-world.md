# Your first program

Create a package directory, then change into it:

```sh
mkdir hello
cd hello
mkdir src
```

Create `codira.toml` with this package metadata, matching the repository's
`examples/hello` manifest:

```toml
[package]
name = "hello"
authors = []
version = "0.1.0"
```

Save this as `src/mod.code`:

```codira
public func main() {
    println("Hello, World!")
}
```

Build a standalone executable and run it:

```sh
codira build --exe
./target/hello
```

Expected output:

```text
Hello, World!
```

From the Codira checkout root, run the longer bundled example:

```sh
codira run --manifest-path examples/hello/codira.toml
```

See [Repository references](references.md) for the source example and related
documentation.

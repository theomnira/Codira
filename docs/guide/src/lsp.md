# Editor support with the language server

Codira provides a language-server subcommand. Configure your editor's Language
Server Protocol client to launch the `codira` executable with the
`language-server` argument from the project root:

```sh
codira language-server
```

The server communicates over standard input and output as expected by an LSP
client. Open a Codira package directory containing `codira.toml`.

Editor configuration differs by client. Point its command to the built
`codira` executable and pass `language-server` as the argument. If the editor
cannot find the compiler, use an absolute executable path or configure the
editor's `PATH`.

For current tooling support, see [Repository references](references.md).

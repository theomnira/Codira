# Troubleshooting

### The compiler runs but the executable build fails

Check that `codira-launcher` is beside the same `codira` binary your shell selects. Run `command -v codira` to locate it. See [installation](install.md) for the build command.

### An import resolves in the compiler but the editor reports an error

Run `codira check` from the directory containing `codira.toml`. If it succeeds, check the editor's project root and executable path. The 26.12 language server has [known gaps in standard library support](https://github.com/theomnira/Codira/issues/150).

### A command behaves differently from this guide

Record `codira --version`, the release tag or commit, the exact command and the smallest source file that reproduces the problem. The 26.12 CLI reports the Cargo version `0.6.0-dev`. Include both identifiers when reporting an issue.

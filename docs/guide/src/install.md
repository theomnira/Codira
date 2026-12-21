# Install and build Codira

These commands target Linux x86-64 and the 26.12 release. Install Rust and
Cargo, LLVM 22.1 with LLD, and Z3 development libraries as described in the
[build instructions](https://github.com/theomnira/Codira/blob/2612/README.md)
before you start.

```sh
git clone --branch 2612 https://github.com/theomnira/Codira.git
cd Codira
cargo build --locked --release -p codira -p codira_runtime_capi
export PATH="$PWD/target/release:$PATH"
codira --version
```

The 26.12 release prints `codira 0.6.0-dev` because the CLI reports the Cargo
workspace version. Keep `codira-launcher` next to `codira` so the compiler can
build standalone programs. The PATH change lasts for this shell session.

[Create your first program](hello-world.md) in a new directory outside the checkout.

# Cross-target check of the desktop modules

`src/platform.rs` and `src/autostart.rs` are compiled for three systems, and only
one of them can be built on a Linux host: `cargo clippy --bin purelink --target
x86_64-pc-windows-msvc` stops inside `ring`'s build script, which needs the MSVC
toolchain, before it reaches any of our code. A function only Windows uses is
invisible to every check that runs here, and an unused one is what the Windows CI
job reports as an error.

This binary compiles the real sources, unmodified, with the engine replaced by the
three items they take from it, and calls the same entry points `cli.rs` and
`daemon.rs` call. `#![deny(dead_code)]` and no `allow` anywhere: a function the
target never uses is reported here the way CI reports it.

```sh
cd tools/cross-target
rustup target add x86_64-pc-windows-msvc aarch64-apple-darwin   # once
cargo clippy --target x86_64-pc-windows-msvc -- -D warnings
cargo clippy --target aarch64-apple-darwin -- -D warnings
cargo clippy -- -D warnings                                      # the host, for Linux
```

It is a check, not a build: it links nothing for those targets and runs nothing.

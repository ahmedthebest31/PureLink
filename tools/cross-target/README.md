# Cross-target check of the desktop modules

`src/platform.rs` and `src/autostart.rs` are compiled for three systems, and only
one of them can be built on a Linux host: `cargo clippy --bin purelink --target
x86_64-pc-windows-msvc` stops inside `ring`'s build script, which needs the MSVC
toolchain, before it reaches any of our code. A function only Windows uses is
invisible to every check that runs here, and an unused one is what the Windows CI
job reports as an error.

This binary compiles the real sources, unmodified, with the engine replaced by the
three items they take from it, and a `main` that calls every entry point `cli.rs`
and `daemon.rs` call.

What it proves: `src/platform.rs` and `src/autostart.rs` compile for the Windows and
macOS targets, and nothing in them is unused as far as this binary can tell
(`#![deny(dead_code)]`, no `allow` anywhere).

What it does not prove: that `daemon.rs` or `cli.rs` still use those functions.
`main` here calls every entry point on purpose, so a function the daemon stops
calling is still "used" in this tool - remove the daemon's only call to
`platform::read_clipboard_state` and the real crate fails `cargo clippy
--all-targets` on Windows while this stays clean. The dead-code check for the
crate's own call sites belongs to the Windows CI job; the value of this tool is that
these two files are compiled for the other two targets at all.

```sh
cd tools/cross-target
rustup target add x86_64-pc-windows-msvc aarch64-apple-darwin   # once
cargo clippy --target x86_64-pc-windows-msvc -- -D warnings
cargo clippy --target aarch64-apple-darwin -- -D warnings
cargo clippy -- -D warnings                                      # the host, for Linux
```

It is a check, not a build: it links nothing for those targets and runs nothing.

## Out of scope: `tray.rs`

`src/tray.rs` has Windows and macOS code too - `pump_windows`, `pump_macos` with its
CoreFoundation and AppKit externs, and the `window_handle` the update balloon hangs
off - and this tool does not cover it. `tray.rs` takes `Config` and `Engine` from
the engine crate, and the whole point of the stub here is that the real crate cannot
be built for those targets on a Linux host: `ring` needs the MSVC and Apple
toolchains. Stubbing the engine API that `tray.rs` uses would be a second
implementation of it, and the check would then be testing the stub.

So the macOS tray build is compiled by `release.yml` and by nothing else: a branch
that breaks it stays green until a tag is pushed. If that matters, the fix is a
macOS runner on the pull request, not more of this tool.

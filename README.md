# PureLink 🚀

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
![GitHub release (latest SemVer)](https://img.shields.io/github/v/release/ahmedthebest31/PureLink?label=Version&color=blue)
![Platforms](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-blue)
![Rust](https://img.shields.io/badge/rust-2021%20edition-orange)

The native privacy guard and clipboard cleaner for developers. Runs as a background daemon with a system tray interface on Windows, Linux, and macOS.

---

## Features

PureLink intercepts clipboard copies and processes them locally.

### Privacy Guard

- Strips tracking parameters (`utm_*`, `fbclid`, `gclid`, `si`, `ref`, and 15+ more) from copied links
- All processing is local and instant: no data leaves the machine
- Ignore List (whitelist): domains such as `localhost` or `127.0.0.1` skip cleaning entirely, configurable in `purelink_config.json`

### Developer Tools

- **WSL Path Mode**: convert `C:\Projects` to `/mnt/c/Projects` on every copy, or use the one-shot "Convert Clipboard to WSL Path" action
- **Base64 Encode / Decode**
- **Generate UUID**: a v4 UUID, copied instantly
- **URL Encode / Decode**
- **Format JSON**: pretty-print JSON from the clipboard
- **Unix Timestamp**
- **Decode JWT Payload**

### Link Utilities

- **Unshorten Links**: resolve `bit.ly`, `t.co`, `tinyurl.com` and friends to their destination
- **Cloud Boost**: Dropbox share links become direct `?dl=1` downloads, Google Drive `view` links become `uc?export=download`
- **YouTube Shorts Fix**: `/shorts/<id>` becomes `/watch?v=<id>`

### Social Tools

- **Convert to WhatsApp**: a phone number on the clipboard becomes a `wa.me` link
- **Convert to Telegram**: a username becomes a `t.me` link
- **Clipboard Commands**: copy `!wa`, `!tg`, `!b64e`, `!b64d` or `!uuid` followed by text and PureLink rewrites it in place (can be switched off)

### Background Daemon

- **Clipboard Watcher** with the same 1 second debounce as before
- **Auto-Update Filters**: fetches the tracking-rule blocklist from GitHub every 7 days
- **Self-Update**: checks GitHub releases on startup, then downloads, swaps the binary and restarts
- **Single-Instance Lock**: a lock file in the OS config directory
- **Startup Registration**: Windows `Run` key, XDG `.desktop` entry on Linux and macOS

---

## Architecture

The port keeps the original split between engine and platform glue, expressed as one library plus one binary:

| Path | Responsibility |
| --- | --- |
| `src/lib.rs` | The whole engine: `Config`, the `Engine` struct, URL cleaning rules, smart commands, link transformers, developer tools, the rules updater and the release checker. Unit tests live in the same file. |
| `src/cli.rs` | Argument parsing, one-shot and interactive modes, the daemon loop, clipboard monitoring, dialogs, beeps and autostart |
| `src/tray.rs` | Tray icon, menu model and the platform event pump |
| `src/main.rs` | Entry point: hands the arguments to the CLI layer |

`Cargo.toml` builds both targets: the library (`rlib`, `cdylib`, `staticlib`) so the engine can be embedded anywhere, and the `purelink` binary.

Running `purelink` with no arguments starts the tray daemon, exactly like the original Go binary; the CLI subcommands are opt-in additions. Desktop-only crates (tray, clipboard, HTTP client, file locking) sit behind `[target.'cfg(not(target_arch = "wasm32"))'.dependencies]`, so the library also builds for `wasm32-unknown-unknown`:

```sh
cargo check --lib --target wasm32-unknown-unknown
```

State lives in one `Engine` behind an `RwLock`, so the tray, the clipboard watcher and the command line share exactly one configuration. Configuration is JSON in the OS config directory (`%APPDATA%\PureLink`, `~/Library/Application Support/PureLink`, `~/.config/PureLink`):

- `purelink_config.json` for settings
- `rules.json` for the tracking-parameter blocklist
- `purelink.lock` for the single-instance lock

---

## System Tray Menu

1. **Recent History**: the last 5 cleaned links, clickable to re-copy
2. **Social Tools**: Convert to WhatsApp, Convert to Telegram
3. **Updates & Rules**: Update Filters Now, Check for App Updates, View Release Notes
4. **Advanced Settings**: YouTube Shorts Fix, Cloud Boost, Clipboard Commands, Clear Data & History
5. **Developer Tools**: WSL Path Mode, Convert Clipboard to WSL Path, Base64 Encode, Base64 Decode, Generate UUID, URL Encode, URL Decode, Format JSON, Unix Timestamp, Decode JWT Payload
6. **Main Controls**: Pause/Resume Protection, Play Sound, Unshorten Links, Run on Startup
7. **Open Config File** and **Quit**

---

## Installation

### Option 1: Build from source

```sh
cargo install --path .
```

### Option 2: Download binaries (recommended)

Pre-compiled binaries for Windows, Linux and macOS are on the Releases page, each with a `.sha256` checksum:

1. Open the [PureLink Releases page](https://github.com/ahmedthebest31/PureLink/releases)
2. Download the asset for your platform
3. Make it executable (`chmod +x` on Linux/macOS) and run it

Release assets are named after the Rust target triple, for example `PureLink-v3.0.0-x86_64-unknown-linux-gnu`.

---

## Usage

Run `purelink` with no arguments and it appears as an icon in your system tray. Right-click for the menu.

Copy any URL and PureLink will strip tracking parameters, unshorten (if enabled), convert Dropbox/Drive links to direct downloads (if enabled), rewrite YouTube Shorts (if enabled), and map Windows paths to WSL format (if WSL Mode is on).

### Command line

The Go build only ran as a tray app; the Rust port adds a small command line on top of the same engine:

```sh
purelink                                  # tray daemon (default)
purelink clean "https://example.com/?utm_source=news"
cat link.txt | purelink clean             # read stdin
purelink clean --clipboard --copy         # clean the clipboard in place
purelink command "!wa +20 109 824 5058"   # smart commands
purelink b64e "hello world"               # developer tools
purelink config set unshorten true        # settings
purelink rules update                     # refresh the blocklist
purelink update check                     # release check
```

Run `purelink help` for the full list.

### Ignore List

Open the config file from the tray menu (or run `purelink config path`) and add domains to `ignore_list`:

```json
"ignore_list": ["localhost", "127.0.0.1", "internal.company.dev"]
```

Links whose host contains any ignored domain are returned completely untouched.

---

## Development

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

CI runs the formatting, lint, test and wasm32 library checks first, then builds release binaries for `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, `x86_64-apple-darwin` and `aarch64-apple-darwin`, writes a `.sha256` next to each binary, uploads them as workflow artifacts on manual runs and attaches them to the GitHub Release on tags.

---

## Ecosystem

### Mobile Companion

For on-the-go privacy protection, see the Android version:

[PureLink-Android](https://github.com/ahmedthebest31/PureLink-Android)

---

## License

MIT License

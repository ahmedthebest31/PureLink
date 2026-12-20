# PureLink 🚀

[![Downloads](https://img.shields.io/github/downloads/ahmedthebest31/PureLink/total?style=flat-square&label=Downloads)](https://github.com/ahmedthebest31/PureLink/releases)
[![GitHub stars](https://img.shields.io/github/stars/ahmedthebest31/PureLink?style=flat-square)](https://github.com/ahmedthebest31/PureLink/stargazers)
[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-blue.svg)](LICENSE)
![GitHub release (latest SemVer)](https://img.shields.io/github/v/release/ahmedthebest31/PureLink?label=Version&color=blue)
![Platforms](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-blue)
![Rust](https://img.shields.io/badge/rust-2021%20edition-orange)

The native privacy guard and clipboard cleaner for developers. A background daemon with a system tray interface on Windows, Linux and macOS, plus a library you can embed in your own tools.

PureLink watches the clipboard, strips tracking parameters from links, rewrites cloud share links, fixes YouTube Shorts URLs, converts Windows paths for WSL, and answers small developer commands such as `!b64e` and `!uuid` in place.

---

## Why Rust

PureLink started as a Go program with the logic wired into the desktop app. Every feature then had to be written twice: once here and once in the Kotlin Android app. The core lives in `src/lib.rs` as a Rust library now, and the desktop binary is one consumer of it.

- one implementation of the cleaning rules, the smart commands and the link transformers, so the desktop app, the Android app and a future browser extension can run the same code instead of three copies of it
- the library builds as `rlib`, `cdylib` and `staticlib`, so it can be linked into Rust code, loaded as a shared library or called from C
- it also compiles for `wasm32-unknown-unknown`, which is the path to a browser extension
- the Linux binary talks to the tray over D-Bus, so it needs no GTK or appindicator packages

The Go implementation is not lost: it is preserved on the `legacy-go` branch and in the `v3.0.0` tag.

---

## Features

### Privacy Guard

- Strips the tracking parameters listed in `rules.json` - 66 names plus every `hsa_` and `utm_` prefix, among them `utm_source`, `fbclid`, `gclid`, `dclid`, `msclkid`, `mc_eid`, `_ga`, `si`, `igshid`, `srsltid`, `ttclid` and `mkt_tok` - from copied links
- Everything is processed locally and instantly. Five requests leave the machine, and only these: the shortener's own host when Unshorten is on (the link has to be sent to it to be resolved), `rules.json` from `raw.githubusercontent.com` every 7 days (and at startup when that is already overdue), `api.github.com` at startup for the latest release, and, only when you accept the update it offers, the release's `.sha256` file and the binary itself, both fetched from the address the release API gave for them. The link being cleaned, the ignore list and the history never go anywhere
- Matching ignores case, so `UTM_Source` and `Fbclid` are stripped like their lowercase forms
- Ignore List: hosts such as `localhost` or `127.0.0.1` are returned completely untouched, configurable in `purelink_config.json`

### Developer Tools

- **WSL Path Mode**: convert `C:\Projects` to `/mnt/c/Projects` on every copy, or use the one-shot "Convert Clipboard to WSL Path" action
- **Base64 Encode / Decode**
- **Generate UUID**: a v4 UUID, copied instantly
- **URL Encode / Decode**: percent-encoding that matches `url.QueryEscape` byte for byte
- **Format JSON**: pretty-print clipboard JSON with sorted keys
- **Unix Timestamp**
- **Decode JWT Payload**

### Link Utilities

- **Unshorten Links**: one redirect hop for known shortener hosts only (`bit.ly`, `t.co`, `tinyurl.com` and 25 more), without downloading the target body. An ordinary short URL is never fetched
- **Redirect Wrappers**: `google.com/url?q=`, `l.facebook.com/l.php?u=`, `out.reddit.com`, `youtube.com/redirect` and `l.instagram.com` links become the address they wrap, cleaned
- **Fragments And Paths**: tracking pairs after the `#`, and Amazon-style `/ref=` path segments, are removed too
- **Your Own Rules**: `purelink config set extra_blocklist "my_token"` and `extra_prefixes "aff_"` add parameters on top of the downloaded rules, and survive every rules update
- **Cloud Boost**: Dropbox share links become direct `?dl=1` downloads, Google Drive `view` links become `uc?export=download`
- **YouTube Shorts Fix**: `/shorts/<id>` becomes `/watch?v=<id>`

### Social Tools

- **Convert to WhatsApp**: a phone number on the clipboard becomes a `wa.me` link
- **Convert to Telegram**: a username becomes a `t.me` link
- **Clipboard Commands**: copy `!wa`, `!tg`, `!b64e`, `!b64d`, `!uuid` or one of the text transforms and PureLink rewrites it in place (see [Smart commands](#smart-commands))

### Background Daemon

- **Clipboard Watcher**: polls every 500 ms and cleans the text when it differs from the last text it saw, so a link is cleaned once and not re-processed
- **Recent History**: the last 5 cleaned links, one click away from the clipboard again
- **Auto-Update Filters**: refreshes the tracking-rule blocklist from GitHub every 7 days in the background, and at startup when the last refresh is already that old
- **Self-Update**: checks GitHub releases on startup without interrupting, shows a waiting release in the tooltip, then downloads it, checks its published checksum, swaps the binary and restarts
- **Single-Instance Lock**: a lock file in the config directory keeps one copy running
- **Startup Registration**: Windows `Run` key, a launchd agent on macOS, an XDG autostart entry on Linux

---

## Architecture

One library, one binary, eighteen files: ten in the library, seven in the binary, and the Windows resource script.

| Path | Responsibility |
| --- | --- |
| `src/lib.rs` | Constants, the error type, and the re-exports that make up the crate's public surface |
| `src/engine.rs` | `Engine`: the object that owns the state, the rules and the pipeline, and the cleaning rules it applies |
| `src/clean.rs` | The pipeline itself: one link in, one result out, and the steps that get there |
| `src/rules.rs` | The tracking-rule set, the bundled copy, and when the next refresh is due |
| `src/config.rs` | `Config` and the files it lives in: reading, parsing and writing them, and the OS config directory |
| `src/state.rs` | The state behind the lock, and the snapshot a cleaning run reads from it |
| `src/http.rs` | The request helper and the short-link hop on top of it |
| `src/text.rs` | Encoders, decoders and the small transforms the commands and the pipeline share |
| `src/updater.rs` | The self-updater: the release check, the download, its checksum, and the asset names that match a build to a release file |
| `src/tests.rs` | The engine's unit tests, kept out of the code they test |
| `src/cli.rs` | Argument parsing and the one-shot and piped modes |
| `src/daemon.rs` | The tray daemon: single-instance lock, clipboard watcher, menu dispatch, updater workers |
| `src/session.rs` | What a run needs before it does anything: the parsed options and the engine |
| `src/platform.rs` | Console, clipboard, dialogs, notifications and the helper processes they spawn |
| `src/autostart.rs` | The login entry: launchd agent, XDG desktop entry, Run key |
| `src/tray.rs` | Tray icon, menu model, platform event pump |
| `src/main.rs` | Entry point: hands the arguments to the CLI layer |
| `build.rs` | Windows only: embeds `icon.ico` and the version resource into the `.exe` |

The library modules depend one way: `engine` uses the pipeline, the rules, the state, the config, the text tools and the HTTP client, and `updater` adds the update methods to `Engine` from outside and uses the same client. Nothing in the library uses the binary, and `lib.rs` holds no logic, so the shape of the crate is visible in one screen.

`Cargo.toml` declares three kinds of build target:

- `[lib]` with `crate-type = ["rlib", "cdylib", "staticlib"]`, so the engine can be linked into Rust code, loaded as a shared library, or linked from C
- `[[bin]]` named `purelink`, the desktop application
- `wasm32-unknown-unknown` for the library: the HTTP client sits behind `[target.'cfg(not(target_arch = "wasm32"))'.dependencies]`, and the desktop crates (tray, clipboard, file locking) behind `[target.'cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))'.dependencies]`, so a mobile or embedded build of the library never pulls them in and the engine also compiles for the browser

```sh
cargo check --lib --target wasm32-unknown-unknown
```

On wasm the network paths (`update_rules`, `check_for_updates`, `download_and_install` and the shortener hop) are present but return `Error::Unsupported`; every cleaning rule, command and tool works unchanged.

State lives in one `Engine` behind an `RwLock`: the tray, the clipboard watcher and the command line all share a single configuration. Settings are JSON in the OS config directory:

- Windows: `%APPDATA%\PureLink`
- macOS: `~/Library/Application Support/PureLink`
- Linux: `$XDG_CONFIG_HOME/PureLink` or `~/.config/PureLink`

| File | Contents |
| --- | --- |
| `purelink_config.json` | Settings, counter, recent history, ignore list |
| `rules.json` | Tracking-parameter blocklist |
| `purelink.lock` | Single-instance lock |

The release profile is tuned for size: `opt-level = "z"`, `lto = true`, `codegen-units = 1`, `strip = true`, `panic = "abort"`. The Linux binary is about 4.1 MB (4,133,696 bytes with the Wayland clipboard client linked in).

---

## System Tray Menu

1. **Status: Active**: flips to "Status: Paused" while protection is paused
2. **Recent History**: the last 5 cleaned links, click to re-copy
3. **Social Tools**: Convert to WhatsApp, Convert to Telegram
4. **Updates & Rules**: Update Filters Now, Check for App Updates, View Release Notes
5. **Advanced Settings**: YouTube Shorts Fix, Cloud Boost, Clipboard Commands, Clear Data & History
6. **Developer Tools**: WSL Path Mode, Convert Clipboard to WSL Path, Base64 Encode, Base64 Decode, Generate UUID, URL Encode, URL Decode, Format JSON, Unix Timestamp, Decode JWT Payload
7. **Pause/Resume Protection**, **Play Sound**, **Unshorten Links** and **Run on Startup**: top-level entries after the submenus
8. **Open Project Page**, **Open Config File** and **Quit**, below a final separator

---

## Installation

### From source

```sh
cargo build --release      # target/release/purelink
cargo install --path .     # or install it on your PATH
```

### Pre-built binaries

Every release ships one binary per platform plus a `.sha256` checksum:

| Platform | Asset |
| --- | --- |
| Windows x86_64 | `PureLink-<version>-x86_64-pc-windows-msvc.exe` |
| Linux x86_64 | `PureLink-<version>-x86_64-unknown-linux-gnu` |
| macOS Intel | `PureLink-<version>-x86_64-apple-darwin` |
| macOS Apple Silicon | `PureLink-<version>-aarch64-apple-darwin` |

Download from the [releases page](https://github.com/ahmedthebest31/PureLink/releases), verify the checksum, make it executable on Linux/macOS (`chmod +x`) and run it.

macOS refuses an unsigned binary on the first launch, and the old workaround no longer works: macOS 15 (Sequoia) removed the right-click **Open** shortcut. Double-click the file, let macOS block it, then open **System Settings → Privacy & Security**, scroll to the Security section and press **Open Anyway**, and confirm. From a terminal, `xattr -d com.apple.quarantine ./purelink` still clears the flag.

These builds are not signed and not notarised, which needs a paid Apple Developer account; until then every macOS user goes through that dialog once per download.

Linux needs no GTK or appindicator packages: the tray talks to the StatusNotifierItem D-Bus interface directly.

### Windows Package Manager

```sh
winget install AhmedSamy.PureLink
```

---

## Usage

### Tray daemon

```sh
purelink            # no arguments: start the tray daemon
purelink tray       # the same, spelled out
```

Copy any URL and PureLink strips tracking parameters, unshortens (if enabled), converts Dropbox/Drive links to direct downloads (if enabled), rewrites YouTube Shorts (if enabled), and maps Windows paths to WSL format (if WSL Mode is on). Each rewrite plays the notification beep and lands at the top of Recent History.

### Command line

```sh
purelink "https://example.com/?utm_source=news&id=7"    # same as clean
purelink clean "https://example.com/?utm_source=news&id=7"
cat links.txt | purelink clean             # one cleaned link per line
purelink clean --clipboard --copy          # clean the clipboard in place
purelink clean --explain "https://x.com/?utm_source=a"   # say what was removed
purelink command "!wa +20 109 824 5058"
purelink wa "+1 (555) 010-9999"
purelink tg @ahmed
purelink b64e "hello world"
purelink b64d "aGVsbG8gd29ybGQ="
purelink urlencode "a b~c"
purelink urldecode "a+b%2Ac"
echo '{"b":1,"a":2}' | purelink json
purelink timestamp
purelink jwt "header.payload.signature"
purelink wsl 'C:\Projects\app'
purelink config show
purelink config get unshorten
purelink config set unshorten true
purelink config reset
purelink config path
purelink rules show
purelink rules update
purelink rules path
purelink update check
purelink update install
purelink version
purelink help
```

Options, accepted before or after the subcommand:

| Option | Meaning |
| --- | --- |
| `--config-dir <DIR>` | Use a different config directory |
| `--clipboard` | Read the input from the clipboard instead of arguments or stdin |
| `--copy` | Copy the result back to the clipboard, holding it for half a second on Linux so the desktop can take it over before the command exits. Refused when a piped file gives more than one result |
| `--json` | Machine-readable output (`{"kind": ..., "output": ...}` - keys are sorted). With a piped file, one object per line |
| `--explain` | With `clean`: print the cleaned link, then every change and the rule behind it |

Exit codes: `0` success, `1` failure, `2` usage error.

One caveat on `--copy` while the tray is running. The copy belongs to the command that made it, and on X11 without a clipboard manager it is gone once the command exits - including `purelink clean --clipboard --copy`, which is the example above. The tray's own tools do not have this problem: they copy from a process that stays alive. If you need a copy that outlives the command, use the tray.

### Smart commands

Type one of these on the clipboard, pass it to `purelink clean`, or run it with `purelink command`. They fire only at the start of the text. The tray's **Clipboard Commands** toggle (config key `enable_clipboard_commands`) turns them off for the clipboard and for `clean`; `purelink command` always runs, because asking for it is explicit.

| Command | What it does |
| --- | --- |
| `!wa <number>` | build a WhatsApp link |
| `!tg <username>` | build a Telegram link |
| `!b64e <text>` | Base64 encode |
| `!b64d <text>` | Base64 decode |
| `!uuid` | generate a v4 UUID |
| `!upper <text>` | UPPERCASE the text |
| `!lower <text>` | lowercase the text |
| `!capitalize <text>` | Capitalise Each Word |
| `!reverse <text>` | reverse the text |
| `!trim <text>` | collapse the spacing |

`!whatsapp`, `!telegram`, `!base64encode` and `!base64decode` work as aliases for the first four.

### Configuration keys

`purelink config get` reads `unshorten`, `wsl_mode`, `cloud_boost`, `youtube_shorts`, `sound`, `enable_clipboard_commands`, `skipped_version`, `ignore_list`, `extra_blocklist`, `extra_prefixes` (the last three comma separated), `total_cleaned`, `history` and `rules_updated_at`.

`purelink config set` writes the same keys except `total_cleaned`, `history` and `rules_updated_at`, which are read-only: PureLink keeps them up to date and setting them is an error. An unknown key is an error too, and setting a key to the value it already has reports `unchanged` instead of rewriting the file.

`extra_blocklist` and `extra_prefixes` add your own parameters on top of the downloaded rules, and they survive every rules update:

```sh
purelink config set extra_blocklist "my_token, session_id"
purelink config set extra_prefixes "aff_, partner_"
```

Three more keys are written by the app itself and are safe to leave alone: `acknowledged_version` (the version whose release notes you have opened, which decides whether the tray entry reads "View Release Notes (new)"), `notified_version` (the version already announced with a system notification) and `rules_updated_at` (when the tracking-rule list was last refreshed, in Unix seconds; `0` means never, and the daemon refreshes it when it is a week old).

Booleans accept `true`/`1`/`yes`/`on`; anything else means off.

### Ignore List

Open the config file from the tray menu (or run `purelink config path`) and add hosts to `ignore_list`:

```json
"ignore_list": ["localhost", "127.0.0.1", "internal.company.dev"]
```

A link whose host is an ignored entry, or a subdomain of one, is returned completely untouched. Entries are compared as hosts, not as text: the port is ignored and IPv6 brackets are stripped, so `localhost:3000` matches `http://localhost:3000/...`, `[::1]` matches `http://[::1]/...`, and `example.com` never matches `notexample.com`.

---

## Updates

**Rules.** The blocklist is refreshed from `rules.json` on `main` every 7 days, or immediately from "Update Filters Now" / `purelink rules update`. An empty or malformed payload is rejected and the current rules stay in place.

**Application.** On startup PureLink asks GitHub for the latest release in the background. Nothing pops up: a waiting release shows in the tray tooltip and in "Check for App Updates", which is where the update is offered, and a release you decline is remembered in `skipped_version`. The updater picks the asset whose name matches this build exactly, downloads it to `<exe>.new.<pid>.<n>.tmp`, checks it against the `.sha256` published beside it, marks it executable, moves the running binary to `<exe>.old`, puts the new one in place and restarts. Leftover `.old` files are deleted on the next start. `purelink update check` and `purelink update install` do the same from the command line, without restarting your shell.

---

## Development

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo check --lib --target wasm32-unknown-unknown
cargo build --release
```

The desktop modules cannot be checked for Windows and macOS on a Linux host - `ring` stops the build before it reaches them - so `tools/cross-target` compiles the real `platform.rs` and `autostart.rs` with the engine stubbed out and every entry point called. It proves those two files compile for both targets; it does not say whether the daemon still uses a function, and `tray.rs` is out of its reach. Its README says both, and has the two commands.

`ci.yml` runs the formatting, lint, test and wasm32 checks on every push and pull request; it builds no binaries. `release.yml` builds the release binaries for `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, `x86_64-apple-darwin` and `aarch64-apple-darwin`, writes a `.sha256` next to each one, uploads them as workflow artifacts on every run, and attaches them to the GitHub Release when a `v*` tag is pushed (a manual run only leaves artifacts).

---

## Android app

PureLink for Android does the same cleaning on the phone, with a share target, a Quick Settings tile, an in-place text action and full TalkBack support.

- [Google Play](https://play.google.com/store/apps/details?id=com.ahmedsamy.purelink)
- [IzzyOnDroid](https://apt.izzysoft.de/fdroid/index/apk/com.ahmedsamy.purelink)
- Source: [PureLink-Android](https://github.com/ahmedthebest31/PureLink-Android)

The app still runs its original Kotlin code. The Rust core in this repository is what it gets wired into next.

---

If PureLink saves you a click, a star helps other people find it. You can also support the project with the **Sponsor** button on this page.

## License

Released under the GNU General Public License v3.0. The full text is in [LICENSE](LICENSE).

Copyright (c) 2025 Ahmed Samy El-khouly

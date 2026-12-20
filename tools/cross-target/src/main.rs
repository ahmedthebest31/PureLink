//! Cross-target check of the desktop modules.
//!
//! `src/platform.rs` and `src/autostart.rs` are compiled for Windows and macOS as
//! well as Linux, and this host can only build the Linux one: `ring` needs the
//! MSVC and Apple toolchains, so `cargo clippy --bin purelink --target ...` stops
//! in a C build script before it reaches any of our code. A function only one of
//! those targets uses is therefore invisible to every check that runs here - and
//! an unused one is exactly what the Windows CI job reports as an error.
//!
//! So: the real sources, unmodified, with the engine replaced by the few items
//! they take from it, and a `main` that calls every entry point `cli.rs` and
//! `daemon.rs` call, which is what compiles those files for the other two targets.
//! `#![deny(dead_code)]` and no `allow` anywhere reports what this binary itself
//! does not use - not what the daemon has stopped using, since `main` calls every
//! entry point and a function the daemon drops stays used here. The README says
//! exactly what that is and is not worth.
#![deny(dead_code)]

// The engine crate, reduced to what these two files use from it. `extern crate
// self` gives `purelink::APP_NAME` and friends the path they already have.
extern crate self as purelink;

pub const APP_NAME: &str = "PureLink";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn user_config_dir() -> Option<std::path::PathBuf> {
    Some(std::path::PathBuf::from("/tmp/purelink-config"))
}

#[path = "../../../src/autostart.rs"]
mod autostart;
#[path = "../../../src/platform.rs"]
mod platform;

use std::time::Duration;

use autostart::Autostart;
use platform::deliver_to_clipboard;
#[cfg(target_os = "windows")]
use platform::set_dialog_parent;
use platform::{
    attach_console, beep, clipboard_text_within, clipboard_writes, confirm, message,
    message_and_wait, message_error, notify_update, open_target, quiet_command, read_clipboard,
    read_clipboard_state, spawn_detached, started_from_a_terminal, warn, write_clipboard,
    write_clipboard_for, ClipboardRead, CLICK_WAIT,
};

fn main() {
    attach_console();
    let _ = started_from_a_terminal();
    message("title", "body");
    message_error("title", "body");
    message_and_wait("title", "body");
    let _ = confirm("title", "body");
    beep();
    open_target("https://example.com");
    notify_update(None);
    spawn_detached(quiet_command("true").arg("--version"));
    let _ = read_clipboard();
    match read_clipboard_state() {
        ClipboardRead::Text(text) => {
            let _ = text;
        }
        ClipboardRead::Empty | ClipboardRead::Lost | ClipboardRead::Busy => {}
    }
    let _ = clipboard_text_within(Duration::from_secs(1));
    let _ = write_clipboard("x");
    let _ = write_clipboard_for("x", Duration::from_secs(1));
    let _ = clipboard_writes();
    warn("x");
    deliver_to_clipboard(Ok("x".to_string()), false);
    let _ = CLICK_WAIT;
    #[cfg(target_os = "windows")]
    set_dialog_parent(0);

    let autostart = Autostart::new(Some(std::path::Path::new("/tmp/config")));
    let _ = autostart.enable();
    let _ = autostart.disable();
    let _ = autostart.is_enabled();
}

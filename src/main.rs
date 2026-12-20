//! PureLink entry point.
//!
//! The binary is deliberately thin: it hands the command line to [`cli::run`],
//! which either performs a one-shot action or starts the tray daemon in
//! [`daemon`]. All behaviour lives in the `purelink` library, with the desktop
//! side split by concern: [`cli`] parses and runs one-shot commands, [`daemon`]
//! owns the tray loop, [`platform`] talks to the desktop and [`autostart`]
//! registers the login item.

// The Go release build used -H=windowsgui: the tray app must not open a console
// window, so the Windows binary uses the GUI subsystem like the original did.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod autostart;
mod cli;
mod daemon;
mod platform;
mod session;
mod tray;

use std::process::ExitCode;

fn main() -> ExitCode {
    cli::run(std::env::args_os().skip(1).collect())
}

//! PureLink entry point.
//!
//! The binary is deliberately thin: it hands the command line to
//! [`cli::run`], which either performs a one-shot action or starts the tray
//! daemon. All behaviour lives in the `purelink` library and in `cli`/`tray`.

// The Go release build used -H=windowsgui: the tray app must not open a console
// window, so the Windows binary uses the GUI subsystem like the original did.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod cli;
mod tray;

use std::process::ExitCode;

fn main() -> ExitCode {
    cli::run(std::env::args_os().skip(1).collect())
}

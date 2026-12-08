//! PureLink entry point.
//!
//! The binary is deliberately thin: it hands the command line to
//! [`cli::run`], which either performs a one-shot action or starts the tray
//! daemon. All behaviour lives in the `purelink` library and in `cli`/`tray`.

mod cli;
mod tray;

use std::process::ExitCode;

fn main() -> ExitCode {
    cli::run(std::env::args_os().skip(1).collect())
}

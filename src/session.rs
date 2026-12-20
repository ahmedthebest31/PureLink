//! What a run needs before it does anything: the parsed options and the engine.
//!
//! This is session setup, not argument parsing, and it sits between `cli` and
//! `daemon` so neither has to import the other: both open the engine the same
//! way, and the "load once, warn once" rule is written down in one place.

use std::path::PathBuf;

use purelink::Engine;

/// Global options accepted before or after the command name.
#[derive(Debug, Default, Clone)]
pub(crate) struct Options {
    pub(crate) config_dir: Option<PathBuf>,
    pub(crate) clipboard: bool,
    pub(crate) copy: bool,
    pub(crate) json: bool,
    pub(crate) explain: bool,
    /// This process was started by the login entry, not by a person.
    ///
    /// The login entry passes it, so a start at login that finds PureLink
    /// already running can exit without a dialog: nobody asked for it and
    /// nobody is there to read one.
    pub(crate) startup: bool,
}

/// Open the engine, and report a config file that had to be set aside.
///
/// A malformed config is a warning, never a hard failure: the engine falls back
/// to defaults. The message is returned so the caller can show it once, in a
/// dialog for the tray and on stderr for a one-shot command.
/// Returns the engine, a config problem worth reporting, and whether a config
/// file was already there before loading.
///
/// That last flag is what tells an upgrade from a first install, so it has to be
/// read before `load`: a config that had to be set aside is moved during the
/// load, and a first install would then look like an upgrade and announce
/// "updated to vX" on a machine that just installed it.
pub(crate) fn open_engine(options: &Options) -> Result<(Engine, Option<String>, bool), String> {
    let engine = match &options.config_dir {
        Some(dir) => Engine::with_dir(dir.clone()),
        None => Engine::new(),
    }
    .map_err(|err| err.to_string())?;
    let existed = engine.config_path().exists();
    let warning = engine.load().err().map(|err| err.to_string());
    Ok((engine, warning, existed))
}

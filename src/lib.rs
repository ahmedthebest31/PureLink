//! # PureLink core
//!
//! PureLink is a privacy guard and clipboard cleaner for developers. This crate
//! is the engine behind the `purelink` binary: the cleaning rules, the smart
//! commands, the link transformers, the developer tools and the rules updater
//! all live here, behind one stateful engine.
//!
//! The engine, its public API and its tests are filled in by the commits that
//! follow this scaffolding one.

/// Version reported to the update checker and the CLI.
pub const APP_VERSION: &str = "v3.0.0";

//! # PureLink core engine
//!
//! PureLink is a privacy guard and clipboard cleaner: it strips tracking
//! parameters from links, unshortens redirects, rewrites cloud share links and
//! YouTube Shorts URLs, converts Windows paths to WSL paths, and answers smart
//! clipboard commands such as `!wa`, `!tg`, `!b64e`, `!b64d` and `!uuid`.
//!
//! This crate holds all of that logic behind a single stateful [`Engine`]:
//!
//! ```no_run
//! use purelink::Engine;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let engine = Engine::new()?;
//! engine.load()?;
//! let cleaned = engine.clean("https://example.com/?utm_source=news").text;
//! assert_eq!(cleaned, "https://example.com");
//! # Ok(())
//! # }
//! ```
//!
//! The engine owns no user interface. The tray, the clipboard watcher and the
//! command line all live in the `purelink` binary, which drives this crate.
//!
//! ## Behaviour contract
//!
//! The engine shares its config layout, its tracking-parameter list, its
//! smart-command grammar and its rules endpoint with PureLink's Go
//! implementation (v3.0.0), so a config or a rules file moves between them
//! untouched. It is not a
//! line-for-line copy: the cleaning rules are fixed (query fragments, host
//! matching, the spelling of kept parameters), the updater verifies checksums,
//! and the network paths answer [`Error::Unsupported`] on wasm32. Where behaviour
//! deliberately departs from that release, the function says so.

use std::fmt;
mod clean;
mod config;
mod engine;
mod http;
mod rules;
mod state;
mod text;
#[cfg(not(target_arch = "wasm32"))]
mod updater;

#[cfg(not(target_arch = "wasm32"))]
pub use updater::*;

// The crate's public surface, re-exported from the modules that now own it, so
// `purelink::Engine` and friends read the same from outside as they did when
// everything lived here.
pub use clean::{CleanKind, CleanResult};
pub use config::{user_config_dir, Config, LOCK_FILE_NAME};
pub use engine::Engine;
pub use rules::{default_blocklist, rules_refresh_due, RuleConfig};
pub use text::{
    convert_to_wsl, decode_base64, decode_jwt_payload, encode_base64, format_json, generate_uuid,
    telegram_link, unix_now, unix_timestamp, url_decode, url_encode, whatsapp_link,
};

// What the modules and the updater reach for by way of the crate root.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use config::{append_suffix, set_executable};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use http::{http_request, Method};

use serde::Deserialize;

/// Application name, used for the tray title, autostart entries and dialogs.
pub const APP_NAME: &str = "PureLink";
/// Version reported to the update checker and the CLI.
///
/// It comes from `Cargo.toml`, so a release bump is the only thing that has to
/// change. A hardcoded string here would make every new build offer itself an
/// update forever.
pub const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));
/// Remote blocklist refreshed by the background updater.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const UPDATE_URL: &str =
    "https://raw.githubusercontent.com/ahmedthebest31/PureLink/main/rules.json";
/// Human-facing release page.
pub const RELEASE_NOTES_URL: &str = "https://github.com/ahmedthebest31/PureLink/releases/latest";
/// Project page opened from the tray.
pub const PROJECT_URL: &str = "https://github.com/ahmedthebest31/PureLink";
/// How many cleaned links are kept in the recent-history ring.
pub const HISTORY_LIMIT: usize = 5;

/// Every failure the engine can report.
///
/// Three of them carry something a caller can act on: the real cause of an I/O
/// or JSON failure, and the one capability a target may not have. Everything
/// else is a message - a network failure, an update that could not be applied, a
/// tool that rejected its input - and there is no point pretending otherwise
/// with a variant per kind: no caller ever branched on those, they were all
/// printed. The seven variants this replaces were four kinds of string wearing
/// different hats.
#[derive(Debug)]
pub enum Error {
    /// Filesystem failure while reading or writing config, rules or a binary.
    Io(std::io::Error),
    /// Malformed JSON in the config, rules file or an update payload.
    Json(serde_json::Error),
    /// The capability is not available on this target (HTTP on wasm32, for example).
    Unsupported,
    /// A failure whose whole content is what to tell the user.
    Message(String),
}

impl Error {
    /// Put what was being attempted in front of the message.
    ///
    /// The cause becomes text here. That is what the two callers that add
    /// context want - `load` reports "config load: ..." and "rules load: ..." -
    /// and keeping it as a cause would need an error-context crate this
    /// dependency-free build does not carry.
    fn context(self, what: &str) -> Self {
        Self::Message(format!("{what}: {self}"))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "i/o error: {e}"),
            Self::Json(e) => write!(f, "invalid json: {e}"),
            Self::Unsupported => f.write_str("this operation is not available on this target"),
            Self::Message(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

/// Result alias used across the crate.
pub type Result<T> = std::result::Result<T, Error>;

/// One downloadable file attached to a GitHub release.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ReleaseAsset {
    /// File name, e.g. `PureLink-v3.0.0-x86_64-unknown-linux-gnu`.
    #[serde(default)]
    pub name: String,
    /// Direct download URL.
    #[serde(default)]
    pub browser_download_url: String,
}

/// Outcome of an update check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheck {
    /// The running version is current.
    UpToDate {
        /// Version reported by the binary.
        current: String,
    },
    /// The user dismissed this release earlier and it was not forced.
    Skipped {
        /// Release tag that was skipped.
        latest: String,
    },
    /// A newer release exists.
    Available {
        /// Version reported by the binary.
        current: String,
        /// Newer tag found on GitHub.
        latest: String,
        /// Binary matching this platform, when the release ships one.
        asset: Option<ReleaseAsset>,
        /// URL of the `.sha256` file published next to that binary, when the
        /// release ships one. The v4.0.0 Go-era aliases do not.
        checksum: Option<String>,
    },
}

#[cfg(test)]
mod tests;

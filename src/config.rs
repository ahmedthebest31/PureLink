//! The user configuration and the files it lives in: reading, parsing and
//! writing `purelink_config.json`, and the paths under the OS config directory.

use crate::rules::default_ignore_list;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Directory created inside the OS config directory.
pub(crate) const CONFIG_DIR_NAME: &str = "PureLink";

/// File name of the user configuration.
pub(crate) const CONFIG_FILE_NAME: &str = "purelink_config.json";

/// File name of the downloaded tracking-rule blocklist.
pub(crate) const RULES_FILE_NAME: &str = "rules.json";

/// File name of the single-instance lock.
pub const LOCK_FILE_NAME: &str = "purelink.lock";

/// Persistent user settings, stored as `purelink_config.json`.
///
/// The field order matches the Go struct, so a config file this build reads and
/// writes keeps its keys in the order the Go build wrote them; keys added since -
/// `rules_updated_at` is one - are appended, and a file written by this build
/// carries them, so it is no longer byte for byte the one v4.0.0 wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// A key that is missing from the file keeps the default below, which is what the
// Go loader did: it decoded into an already-populated struct, so a partial file
// never reset the keys it did not mention.
#[serde(default)]
pub struct Config {
    /// Expand short links before cleaning them.
    pub unshorten: bool,
    /// Convert `C:\...` paths to `/mnt/c/...` on every clipboard event.
    pub wsl_mode: bool,
    /// Rewrite Dropbox and Google Drive links to direct downloads.
    pub cloud_boost: bool,
    /// Rewrite `youtube.com/shorts/<id>` to `youtube.com/watch?v=<id>`.
    pub youtube_shorts: bool,
    /// Play the notification beep after a change.
    pub sound: bool,
    /// Lifetime counter of cleaned links.
    pub total_cleaned: u64,
    /// Last [`HISTORY_LIMIT`](crate::HISTORY_LIMIT) cleaned links, newest first.
    pub history: Vec<String>,
    /// Host fragments that must never be touched.
    pub ignore_list: Vec<String>,
    /// Release the user dismissed, so it is not offered again.
    pub skipped_version: String,
    /// Version whose release notes the user has already opened. Until it
    /// matches [`APP_VERSION`](crate::APP_VERSION), the tray marks the release-notes entry as new.
    pub acknowledged_version: String,
    /// Version announced with a system notification. Kept apart from
    /// `acknowledged_version` so the two never clear each other.
    pub notified_version: String,
    /// Extra parameter names to strip, on top of the downloaded rules.
    pub extra_blocklist: Vec<String>,
    /// Extra parameter-name prefixes to strip, on top of the downloaded rules.
    pub extra_prefixes: Vec<String>,
    /// Allow `!wa`, `!tg`, `!b64e`, `!b64d` and `!uuid` clipboard commands.
    pub enable_clipboard_commands: bool,
    /// When the tracking-rule list was last refreshed, in Unix seconds. Zero
    /// means it never was, and the list in force is the one compiled in.
    ///
    /// Kept in the file rather than in memory: the refresh is due seven days
    /// after the last one, and the clock that counts it has to survive a restart,
    /// or a machine that reboots daily never reaches the deadline.
    pub rules_updated_at: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            unshorten: false,
            wsl_mode: false,
            cloud_boost: true,
            youtube_shorts: true,
            sound: true,
            total_cleaned: 0,
            history: Vec::new(),
            ignore_list: default_ignore_list(),
            skipped_version: String::new(),
            acknowledged_version: String::new(),
            notified_version: String::new(),
            extra_blocklist: Vec::new(),
            extra_prefixes: Vec::new(),
            enable_clipboard_commands: true,
            rules_updated_at: 0,
        }
    }
}

/// Read the config file if it is there and readable.
///
/// `None` covers both "no file yet" and "the file is not valid", and in both
/// cases the caller keeps the settings it already has: a write must not fail
/// because another process left the file in a state this one cannot parse.
pub(crate) fn read_config_file(path: &Path) -> Option<Config> {
    let text = fs::read_to_string(path).ok()?;
    parse_config(&text).ok()
}

/// Parse a config file the way the Go loader did.
///
/// A key that is absent keeps its default. So does a key that is present as
/// `null`: the Go encoder writes `null` for an empty slice, so a config written
/// by v3.0.0 carries `"history": null`, and the struct that decoded it kept the
/// value it already had. Both cases are handled here by dropping the null keys
/// before serde fills in the defaults.
pub(crate) fn parse_config(text: &str) -> std::result::Result<Config, serde_json::Error> {
    let mut value: JsonValue = serde_json::from_str(text)?;
    if let JsonValue::Object(map) = &mut value {
        map.retain(|_, item| !item.is_null());
    }
    serde_json::from_value(value)
}

/// Resolve the OS config directory the same way Go's `os.UserConfigDir` does.
pub fn user_config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(PathBuf::from)
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
        })
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
    }
}

/// What a file looked like the last time this engine read or wrote it.
///
/// Size and modification time together: an edit nearly always moves both, and
/// one of them moving is enough to say the file is not the one in memory.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileSignature {
    modified: Option<SystemTime>,
    length: u64,
}

/// The signature of the file at `path`, or `None` when there is no such file.
pub(crate) fn file_signature(path: &Path) -> Option<FileSignature> {
    let metadata = fs::metadata(path).ok()?;
    Some(FileSignature {
        modified: metadata.modified().ok(),
        length: metadata.len(),
    })
}

/// A fingerprint of a file's bytes, for the changes the stat cannot see.
pub(crate) fn text_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Append a suffix to a path's final component (`exe` -> `exe.old`).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Mark a file as executable on Unix; a no-op elsewhere.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::Permissions::from_mode(0o755);
        fs::set_permissions(path, permissions)
            .map_err(|err| Error::Message(format!("cannot set executable permission: {err}")))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Write a value as pretty JSON with a trailing newline (Go's `SetIndent("", "  ")`).
///
/// The bytes go to a sibling file that is renamed into place, so a crash or a
/// full disk mid-write leaves the previous file intact instead of a truncated
/// one that the next start would have to throw away. The sibling is per process
/// and per write, so two writers cannot share it.
pub(crate) fn write_json_file<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    /// Distinguishes the writes one process makes.
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    // The temp name carries the pid and a counter. The pid alone covered two
    // processes - a `purelink config set` beside a running daemon is the normal
    // case - but not two writes in one: two updates in the same process, a menu
    // click while the ticker fires, both wrote `<path>.<pid>.tmp` and renamed it,
    // so one could rename the other's half-written file into place.
    let mut temp = path.as_os_str().to_os_string();
    temp.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let temp = PathBuf::from(temp);
    if let Err(err) = fs::write(&temp, &text) {
        let _ = fs::remove_file(&temp);
        return Err(Error::Io(err));
    }
    if fs::rename(&temp, path).is_err() {
        // Windows refuses to replace a file another process has open, and the
        // build before this one wrote in place and worked. Fall back to that
        // rather than lose the save, and leave no .tmp behind either way.
        let _ = fs::remove_file(&temp);
        fs::write(path, &text)?;
    }
    Ok(())
}

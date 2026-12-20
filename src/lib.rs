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
//! The engine began as a port of the Go implementation of PureLink (v3.0.0) and
//! still shares its config layout, its tracking-parameter list, its smart-command
//! grammar and its rules endpoint. It is not a line-for-line copy any more: the
//! cleaning rules have been fixed since (query fragments, host matching, the
//! spelling of kept parameters), the updater verifies checksums, and the network
//! paths answer [`Error::Unsupported`] on wasm32. Where behaviour deliberately
//! differs from the Go build, the function says so.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::OnceLock;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use url::Url;

/// Application name, used for the tray title, autostart entries and dialogs.
pub const APP_NAME: &str = "PureLink";
/// Version reported to the update checker and the CLI.
///
/// It comes from `Cargo.toml`, so a release bump is the only thing that has to
/// change. A hardcoded string here would make every new build offer itself an
/// update forever.
pub const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));
/// Directory created inside the OS config directory.
pub const CONFIG_DIR_NAME: &str = "PureLink";
/// File name of the user configuration.
pub const CONFIG_FILE_NAME: &str = "purelink_config.json";
/// File name of the downloaded tracking-rule blocklist.
pub const RULES_FILE_NAME: &str = "rules.json";
/// File name of the single-instance lock.
pub const LOCK_FILE_NAME: &str = "purelink.lock";
/// Largest response body the HTTP helper accepts, in bytes.
///
/// A release binary is a few megabytes; the cap only exists so a broken or
/// hostile response cannot grow the process without a bound.
#[cfg(not(target_arch = "wasm32"))]
const MAX_RESPONSE_BYTES: u64 = 256 * 1024 * 1024;
/// Remote blocklist refreshed by the background updater.
pub const UPDATE_URL: &str =
    "https://raw.githubusercontent.com/ahmedthebest31/PureLink/main/rules.json";
/// GitHub API endpoint used by the self-updater.
pub const GITHUB_RELEASE_URL: &str =
    "https://api.github.com/repos/ahmedthebest31/PureLink/releases/latest";
/// Human-facing release page.
pub const RELEASE_NOTES_URL: &str = "https://github.com/ahmedthebest31/PureLink/releases/latest";
/// Project page opened from the tray.
pub const PROJECT_URL: &str = "https://github.com/ahmedthebest31/PureLink";
/// How many cleaned links are kept in the recent-history ring.
pub const HISTORY_LIMIT: usize = 5;

/// Path segments that exist only to carry tracking, such as Amazon's
/// `/dp/<asin>/ref=sr_1_1` or the `/sspa/click` hop.
const TRACKING_PATH_PREFIXES: [&str; 2] = ["ref=", "ref_="];

/// Redirect wrappers: a host, the path it uses for wrapping, and the query
/// parameter that carries the real address.
const REDIRECT_WRAPPERS: [(&str, &str, &str); 5] = [
    ("google.com", "/url", "q"),
    ("l.facebook.com", "/l.php", "u"),
    ("out.reddit.com", "/", "url"),
    ("youtube.com", "/redirect", "q"),
    ("l.instagram.com", "/", "u"),
];

/// Domains that are treated as shorteners even when the URL is long.
const SHORTENERS: [&str; 28] = [
    "amzn.to",
    "bit.do",
    "bit.ly",
    "buff.ly",
    "clck.ru",
    "cutt.ly",
    "dlvr.it",
    "gg.gg",
    "goo.gl",
    "ift.tt",
    "is.gd",
    "lnkd.in",
    "ow.ly",
    "rb.gy",
    "rebrand.ly",
    "s.id",
    "shorturl.at",
    "shrtco.de",
    "snip.ly",
    "t.co",
    "t.ly",
    "tiny.cc",
    "tiny.one",
    "tinyurl.com",
    "trib.al",
    "u.to",
    "v.gd",
    "vk.cc",
];

/// The rule file that ships with this build, compiled in from the repository's
/// `rules.json`.
///
/// Compiling it in is what stops the file and the binary from drifting apart:
/// there is one list to edit, and a user who never fetches anything still gets
/// exactly the rules in the repository.
pub const BUNDLED_RULES: &str = include_str!("../rules.json");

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
    /// Last [`HISTORY_LIMIT`] cleaned links, newest first.
    pub history: Vec<String>,
    /// Host fragments that must never be touched.
    pub ignore_list: Vec<String>,
    /// Release the user dismissed, so it is not offered again.
    pub skipped_version: String,
    /// Version whose release notes the user has already opened. Until it
    /// matches [`APP_VERSION`], the tray marks the release-notes entry as new.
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
    /// after the last one, and a machine that restarts every day used to restart
    /// the seven-day wait with it, so the list never refreshed at all.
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
fn read_config_file(path: &Path) -> Option<Config> {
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
fn parse_config(text: &str) -> std::result::Result<Config, serde_json::Error> {
    let mut value: JsonValue = serde_json::from_str(text)?;
    if let JsonValue::Object(map) = &mut value {
        map.retain(|_, item| !item.is_null());
    }
    serde_json::from_value(value)
}

/// Validate a downloaded rule payload and decide whether it may replace the
/// local copy.
///
/// The local file is only ever written from the value this returns, so a broken
/// or older download leaves it untouched.
pub fn accept_downloaded_rules(current_version: u64, body: &str) -> Result<RuleConfig> {
    let incoming: RuleConfig = serde_json::from_str(body)
        .map_err(|err| Error::Message(format!("invalid rule format: {err}")))?;
    if incoming.blocklist.is_empty() {
        return Err(Error::Message("downloaded rules are empty".to_string()));
    }
    if incoming.version < current_version {
        return Err(Error::Message(format!(
            "downloaded rules are version {} and the local copy is version {}; keeping the local copy",
            incoming.version, current_version
        )));
    }
    Ok(incoming)
}

/// Shape of `rules.json`: the tracking parameters that get stripped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleConfig {
    /// Monotonic version of the rule set. A download carrying a lower number
    /// never replaces a higher one, so an older copy cannot win a race.
    #[serde(default)]
    pub version: u64,
    /// Query-parameter names removed from every cleaned URL.
    #[serde(default)]
    pub blocklist: Vec<String>,
    /// Parameter-name prefixes removed as well, for families that keep growing.
    #[serde(default)]
    pub prefixes: Vec<String>,
}

/// What kind of rule produced a [`CleanResult`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanKind {
    /// The input was empty or whitespace only; it is returned untouched.
    Empty,
    /// A `!command` handled the input.
    SmartCommand,
    /// A Windows path was normalised (and optionally mapped to WSL).
    WindowsPath,
    /// A URL was cleaned.
    Url,
    /// Input was not a URL, path or command, so it was returned untouched.
    Unchanged,
}

/// Structured outcome of [`Engine::clean`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanResult {
    /// Text that should replace the clipboard content.
    pub text: String,
    /// Which rule handled the input.
    pub kind: CleanKind,
}

impl CleanResult {
    /// Whether the text actually differs from the input it was built from.
    pub fn changed(&self, original: &str) -> bool {
        self.text != original
    }
}

/// The default tracking-parameter blocklist.
pub fn default_blocklist() -> Vec<String> {
    bundled_rules().blocklist
}

/// The rule set compiled into this binary.
///
/// The payload is part of the build, so a parse failure would mean a broken
/// build rather than bad input at runtime; the `bundled_rules_parse` test
/// covers it, and an empty set keeps this total instead of panicking.
pub fn bundled_rules() -> RuleConfig {
    serde_json::from_str(BUNDLED_RULES).unwrap_or_default()
}

/// The default ignore list (local addresses that are never rewritten).
pub fn default_ignore_list() -> Vec<String> {
    vec!["localhost".to_string(), "127.0.0.1".to_string()]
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

/// Mutable state guarded by one reader-writer lock, mirroring the Go `App` mutex.
struct State {
    config: Config,
    /// The rule set exactly as it was loaded or downloaded.
    rules: RuleConfig,
    /// The same set, folded and merged with the user's own names, ready for
    /// matching.
    folded: Arc<Folded>,
    /// What the settings file looked like when it was last read or written, so
    /// a hand edit can be noticed without parsing the file on every poll.
    config_signature: Option<FileSignature>,
    /// The same for `rules.json`: `purelink rules update` beside a running daemon
    /// used to leave it on the old blocklist until it restarted.
    rules_signature: Option<FileSignature>,
    /// A hash of the rule file's bytes as they were last read.
    ///
    /// The signature is size and modification time, and an edit that keeps the size
    /// and puts the old time back - `cp -p`, `tar x`, `rsync -t`, a restored backup,
    /// a container layer - is invisible to it.
    rules_hash: Option<u64>,
    /// Whether the rules in force are the ones compiled into this build.
    ///
    /// The runtime path falls back to them only when they are already what is in
    /// force: a list that is working is never replaced by the bundled one because a
    /// file happened to be unreadable at that moment.
    rules_are_bundled: bool,
}

/// What a file looked like the last time this engine read or wrote it.
///
/// Size and modification time together: an edit nearly always moves both, and
/// one of them moving is enough to say the file is not the one in memory.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileSignature {
    modified: Option<SystemTime>,
    length: u64,
}

/// The signature of the file at `path`, or `None` when there is no such file.
fn file_signature(path: &Path) -> Option<FileSignature> {
    let metadata = fs::metadata(path).ok()?;
    Some(FileSignature {
        modified: metadata.modified().ok(),
        length: metadata.len(),
    })
}

/// A fingerprint of a file's bytes, for the changes the stat cannot see.
fn text_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// How long the tracking-rule list stays current: the README's seven days.
pub const RULES_REFRESH_SECONDS: u64 = 7 * 24 * 60 * 60;

/// The current time in Unix seconds, or zero when the clock is before the epoch.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Seconds until the tracking-rule list is due for a refresh; zero means now.
///
/// `updated_at` is [`Config::rules_updated_at`], so zero - never refreshed - is
/// due immediately. Pure, because the answer is the whole feature: [`rules_refresh_due`]
/// is the question the daemon's ticker asks once a minute, and the README promises
/// the result. It says "due", not "fetch now": a caller that has just refreshed has to
/// notice when the answer is still zero and back off, or a stamp that does not advance
/// becomes a request loop.
pub fn rules_refresh_in(now: u64, updated_at: u64) -> u64 {
    // Zero is "never refreshed". So is a stamp further ahead than a whole period:
    // a clock that was wrong at the moment of one successful refresh and was then
    // corrected - a dead CMOS battery, a restored VM, a container RTC - would
    // otherwise freeze the blocklist until real time passed the bad stamp, and
    // `unix_now` returning zero before the epoch would otherwise stamp zero and
    // refresh in a loop with no sleep at all.
    if updated_at == 0 || updated_at > now.saturating_add(RULES_REFRESH_SECONDS) {
        return 0;
    }
    RULES_REFRESH_SECONDS.saturating_sub(now.saturating_sub(updated_at))
}

/// Whether the tracking-rule list is due for a refresh.
pub fn rules_refresh_due(now: u64, updated_at: u64) -> bool {
    rules_refresh_in(now, updated_at) == 0
}

/// Whether a finished run belongs in the recent history and the counter.
///
/// One rule for every caller, because there used to be two: a single run
/// recorded only cleaned links, while a batch recorded any line that came out
/// different, so piping a script counted converted Windows paths and smart
/// command output as cleaned links. The `history` key is documented as the last
/// cleaned *links*, and the tray menu that shows it is called "Recent History",
/// so a link the cleaner changed is the only thing that goes in.
fn belongs_in_history(result: &CleanResult, original: &str) -> bool {
    result.kind == CleanKind::Url && result.changed(original)
}

/// The link a cleaning run works on, once the first step has decided it is one.
struct Target {
    /// Address after unshortening and after a redirect wrapper was replaced.
    url: Url,
    /// Host of `url`, with its port when it has one.
    host: String,
    /// Query parameters in their original order and spelling.
    pairs: Vec<QueryPair>,
    /// Set when the address itself already differs from the input, so the
    /// result counts as changed even when nothing is removed from it.
    rewritten: bool,
    /// The text the final address was written as, kept for the one check that
    /// looks at the spelling of the URL rather than its parsed form: whether it
    /// had a path at all.
    address: String,
}

impl Target {
    /// Write the cleaned link back out, with its query parameters in order.
    fn render(&mut self) -> String {
        let encoded = encode_query(&self.pairs);
        self.url.set_query(if encoded.is_empty() {
            None
        } else {
            Some(&encoded)
        });
        let mut text = self.url.to_string();
        if has_empty_path(&self.address) {
            strip_empty_path_slash(&mut text);
        }
        text
    }
}

/// What the first cleaning step found: an answer, or a link to keep working on.
enum Step {
    /// A rule handled the whole input.
    Done(CleanResult),
    /// The input is a link.
    Link(Target),
}

/// The rule set as matching uses it: every name folded to lowercase once, with
/// the user's own extra names already merged in.
///
/// It sits behind an `Arc` in the state so a clipboard event clones a pointer
/// instead of rebuilding and re-folding seventy strings.
struct Folded {
    blocklist: Vec<String>,
    prefixes: Vec<String>,
}

impl State {
    /// A fresh state: the default settings and the rules compiled into this
    /// build.
    fn new(config: Config) -> Self {
        let mut state = Self {
            config,
            rules: RuleConfig::default(),
            folded: Arc::new(Folded {
                blocklist: Vec::new(),
                prefixes: Vec::new(),
            }),
            config_signature: None,
            rules_signature: None,
            rules_hash: None,
            rules_are_bundled: true,
        };
        state.install(bundled_rules());
        state
    }

    /// Make `rules` the active rule set. Every path that loads, downloads or
    /// falls back to a rule set goes through here, so the raw set and the folded
    /// one can never disagree about which set is in force.
    fn install(&mut self, rules: RuleConfig) {
        self.rules = rules;
        self.refold();
    }

    /// Rebuild the folded rule set from the rules in force and the user's own
    /// extra names.
    ///
    /// Only called when one of those changes: a rule set is installed, a config
    /// file is read, or a setting is written. Never on a read.
    fn refold(&mut self) {
        let fold = |extra: &[String], base: &[String]| -> Vec<String> {
            base.iter()
                .chain(extra.iter())
                .map(|name| name.to_lowercase())
                .collect()
        };
        self.folded = Arc::new(Folded {
            blocklist: fold(&self.config.extra_blocklist, &self.rules.blocklist),
            prefixes: fold(&self.config.extra_prefixes, &self.rules.prefixes),
        });
    }
}

/// Immutable snapshot of everything [`Engine::clean`] needs from the state.
struct Snapshot {
    enable_clipboard_commands: bool,
    wsl_mode: bool,
    unshorten: bool,
    cloud_boost: bool,
    youtube_shorts: bool,
    ignore_list: Vec<String>,
    /// Shared with the state rather than rebuilt: the folded set only changes
    /// when the rules or the user's extra names do.
    rules: Arc<Folded>,
}

/// The PureLink engine: settings, tracking rules and every cleaning rule.
///
/// One engine owns one config directory. It is cheap to share across threads
/// (`Engine` is `Send + Sync`) because all mutable state sits behind an
/// `RwLock`; concurrent readers never block each other.
pub struct Engine {
    state: RwLock<State>,
    config_path: PathBuf,
    rules_path: PathBuf,
}

impl Engine {
    /// Create an engine in the OS config directory (`<config>/PureLink`).
    ///
    /// The directory is created if missing. Settings and rules are *not* read
    /// here; call [`Engine::load`] for that, exactly like the Go constructor.
    pub fn new() -> Result<Self> {
        let base = user_config_dir()
            .ok_or_else(|| Error::Message("cannot resolve user config directory".to_string()))?;
        Self::with_dir(base.join(CONFIG_DIR_NAME))
    }

    /// Create an engine rooted at an explicit directory (used by tests and by
    /// `--config-dir`).
    pub fn with_dir(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|err| {
            Error::Message(format!(
                "cannot create config directory {}: {err}",
                dir.display()
            ))
        })?;
        Ok(Self {
            state: RwLock::new(State::new(Config::default())),
            config_path: dir.join(CONFIG_FILE_NAME),
            rules_path: dir.join(RULES_FILE_NAME),
        })
    }

    /// Path of `purelink_config.json`.
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Path of `rules.json`.
    pub fn rules_path(&self) -> &Path {
        &self.rules_path
    }

    /// Snapshot of the current settings.
    pub fn config(&self) -> Config {
        self.read_state().config.clone()
    }

    /// Snapshot of the active blocklist.
    pub fn rules(&self) -> Vec<String> {
        self.read_state().rules.blocklist.clone()
    }

    /// Version of the rule set currently in force.
    pub fn rules_version(&self) -> u64 {
        self.read_state().rules.version
    }

    /// Snapshot of the active prefixes.
    pub fn rule_prefixes(&self) -> Vec<String> {
        self.read_state().rules.prefixes.clone()
    }

    /// Read config and rules from disk.
    ///
    /// A missing config file is not an error (defaults are kept); an unreadable
    /// or malformed one is, and rules are then left untouched, matching the Go
    /// loader's early return.
    pub fn load(&self) -> Result<()> {
        self.load_config()
            .map_err(|err| err.context("config load"))?;
        self.load_rules().map_err(|err| err.context("rules load"))
    }

    /// Re-read the settings file when it changed since it was last read.
    ///
    /// The daemon cleans from memory, and the README tells the user to edit
    /// `purelink_config.json` by hand, but the file was only ever read at
    /// startup: a host added to `ignore_list` while the daemon ran was applied
    /// one link late, so the first link copied after the edit was still cleaned
    /// and only the second was left alone. A stat per poll is cheap and the file
    /// is parsed only when its size or its timestamp moved.
    ///
    /// Returns whether a parsed file replaced the settings in force. A file that
    /// changed but does not parse leaves them alone and returns false.
    pub fn refresh_config(&self) -> bool {
        let signature = file_signature(&self.config_path);
        if self.read_state().config_signature == signature {
            return false;
        }
        let text = match fs::read_to_string(&self.config_path) {
            Ok(text) => text,
            // Gone or unreadable: keep the settings in force rather than falling
            // back to defaults under the user, and wait for the next change.
            Err(_) => {
                self.write_state().config_signature = signature;
                return false;
            }
        };
        let mut state = self.write_state();
        // A file that does not parse is left where it is - it is being edited,
        // and moving it aside would fight the editor - but the signature is
        // recorded so the parse is not repeated until the file changes again.
        let installed = match parse_config(&text) {
            Ok(config) => {
                state.config = config;
                state.refold();
                true
            }
            Err(_) => false,
        };
        state.config_signature = signature;
        installed
    }

    /// Re-read the rule file when another process has written it.
    ///
    /// The list was read once, in [`Engine::load`], so `purelink rules update` -
    /// which the README presents as an immediate refresh - changed the file and
    /// left a running daemon on the old blocklist until it restarted. The daemon
    /// calls this on the same quarter-second pass as [`Engine::refresh_config`].
    pub fn refresh_rules(&self) -> Result<bool> {
        let signature = file_signature(&self.rules_path);
        // The file is about a kilobyte, so it is read and hashed on every pass: the
        // stat is not enough on its own, because a same-size edit with the old
        // modification time restored - `cp -p`, `tar x`, `rsync -t`, a restored
        // backup, a container layer - is invisible to it. The signature still saves
        // the parse.
        let text = match fs::read_to_string(&self.rules_path) {
            Ok(text) => text,
            // Gone or unreadable: keep the list in force and wait for the next
            // change rather than falling back under the user.
            Err(_) => {
                let mut state = self.write_state();
                state.rules_signature = signature;
                state.rules_hash = None;
                return Ok(false);
            }
        };
        let hash = text_hash(&text);
        {
            let state = self.read_state();
            if state.rules_signature == signature && state.rules_hash == Some(hash) {
                return Ok(false);
            }
        }
        let outcome = match serde_json::from_str::<RuleConfig>(&text) {
            Ok(rules) if !rules.blocklist.is_empty() => {
                let mut state = self.write_state();
                state.install(rules);
                state.rules_are_bundled = false;
                Ok(true)
            }
            // A file that does not load is not a reason to lose the list in force:
            // the read told us nothing, it did not tell us the rules are wrong. A
            // sync client writing in place, an editor's save or a filesystem error
            // used to replace eighty names with the sixty-six bundled ones, silently,
            // while the menu said the list was in force. The bundled rules come back
            // only when they are already what is in force, where there is nothing to
            // lose - which is what `load_rules` does at startup, when nothing is.
            Ok(_) => {
                self.keep_or_fall_back();
                Err(Error::Message(
                    "rules file has an empty blocklist".to_string(),
                ))
            }
            Err(err) => {
                self.keep_or_fall_back();
                Err(Error::Json(err))
            }
        };
        let mut state = self.write_state();
        state.rules_signature = signature;
        state.rules_hash = Some(hash);
        outcome
    }

    /// Mutate the settings through `f`, persist them, and return the new
    /// snapshot. Used by every tray toggle.
    pub fn mutate_config<F>(&self, f: F) -> Result<Config>
    where
        F: FnOnce(&mut Config),
    {
        let mut state = self.write_state();
        // This write replaces the whole file, and another process may have
        // written it since this one loaded: `purelink config set` beside a
        // running daemon would otherwise be reverted by the next tray toggle.
        // The file is the base, and `f` is the one change applied on top.
        if let Some(fresh) = read_config_file(&self.config_path) {
            state.config = fresh;
        }
        f(&mut state.config);
        // The user's own extra names are part of the folded set.
        state.refold();
        write_json_file(&self.config_path, &state.config)?;
        // This process wrote the file, so what is on disk is what it holds: the
        // signature is recorded here rather than read back as a change.
        state.config_signature = file_signature(&self.config_path);
        Ok(state.config.clone())
    }

    /// Replace the active blocklist and persist it to `rules.json`.
    pub fn set_rules(&self, rules: RuleConfig) -> Result<()> {
        // The guard is held across the write, like every other writer in this
        // file: dropping it at the semicolon let a second update run against a
        // state that was installed but not yet on disk, and both of them wrote the
        // same temp file.
        let mut state = self.write_state();
        // Installed only once the write worked: a failed write used to leave the
        // list in memory ahead of the file until the next restart, so the daemon
        // cleaned with rules it could not reload.
        write_json_file(&self.rules_path, &rules)?;
        state.install(rules);
        state.rules_are_bundled = false;
        // This process wrote the file, so it is not a change to pick up.
        state.rules_signature = file_signature(&self.rules_path);
        state.rules_hash = fs::read_to_string(&self.rules_path)
            .ok()
            .map(|text| text_hash(&text));
        Ok(())
    }

    /// Clean `input` and report which rule matched.
    ///
    /// Order of evaluation, identical to the Go `CleanText`:
    /// 1. empty input is returned untouched;
    /// 2. `!command` (when clipboard commands are enabled);
    /// 3. Windows path (optionally mapped to WSL);
    /// 4. anything that does not start with `http` is returned untouched;
    /// 5. URL cleaning: unshorten, ignore list, tracking parameters, YouTube
    ///    Shorts, cloud boost.
    pub fn clean(&self, input: &str) -> CleanResult {
        self.clean_explained(input).0
    }

    /// Clean `input` without recording it in the history or the counter.
    ///
    /// The daemon cleans on its worker and only knows afterwards whether the
    /// result reached the clipboard. Recording inside the clean put links in
    /// Recent History - and counted them - that the user never received.
    pub fn clean_unrecorded(&self, input: &str) -> CleanResult {
        self.clean_once(input).0
    }

    /// Clean several inputs without recording them.
    ///
    /// The one-shot `--copy` path records once the copy has happened: a refused
    /// copy used to leave the link in Recent History anyway.
    pub fn clean_batch_unrecorded(&self, inputs: &[String]) -> Vec<(CleanResult, Vec<String>)> {
        inputs.iter().map(|input| self.clean_once(input)).collect()
    }

    /// Record a cleaned link once it is known the user received it.
    ///
    /// The same rule the one-shot path applies inside
    /// [`Engine::clean_explained`]: only a changed link belongs in the history.
    pub fn record_written(&self, result: &CleanResult, original: &str) {
        if belongs_in_history(result, original) {
            self.record_cleaned(&result.text);
        }
    }

    /// Clean `input` and report, in plain words, what was changed and why.
    ///
    /// The text is the same as [`Engine::clean`] returns; the notes are what
    /// `purelink clean --explain` prints.
    pub fn clean_explained(&self, input: &str) -> (CleanResult, Vec<String>) {
        let outcome = self.clean_once(input);
        if belongs_in_history(&outcome.0, input) {
            self.record_cleaned(&outcome.0.text);
        }
        outcome
    }

    /// Clean several inputs, recording the history once at the end.
    ///
    /// The one-shot CLI called [`Engine::clean`] per line and every call
    /// rewrote the config file, so piping a thousand links meant a thousand
    /// writes of the same file. This records the whole run in one write, under
    /// the same rule as a single run: a link was cleaned and the text changed.
    pub fn clean_batch(&self, inputs: &[String]) -> Vec<(CleanResult, Vec<String>)> {
        let results: Vec<(CleanResult, Vec<String>)> =
            inputs.iter().map(|input| self.clean_once(input)).collect();
        let changed = inputs
            .iter()
            .zip(results.iter())
            .filter(|(input, (result, _))| belongs_in_history(result, input))
            .map(|(_, (result, _))| result.text.as_str());
        self.record_many(changed);
        results
    }

    /// One cleaning run, step by step: what the input is, what should be
    /// removed from it, and what has to be rewritten.
    fn clean_once(&self, input: &str) -> (CleanResult, Vec<String>) {
        let mut notes: Vec<String> = Vec::new();
        let snapshot = self.snapshot();
        let mut target = match self.unwrap_and_parse(input, &snapshot, &mut notes) {
            Step::Done(result) => return (result, notes),
            Step::Link(target) => target,
        };
        let removed = self.remove_parts(&mut target, &snapshot, &mut notes);
        let rewritten = self.apply_rewrites(&mut target, &snapshot, &mut notes);
        if !(target.rewritten || removed || rewritten) {
            // Nothing was removed and nothing was rewritten: hand back exactly
            // what came in rather than a re-serialised version of it.
            return (
                CleanResult {
                    text: input.to_string(),
                    kind: CleanKind::Url,
                },
                notes,
            );
        }
        (
            CleanResult {
                text: target.render(),
                kind: CleanKind::Url,
            },
            notes,
        )
    }

    /// The first step: decide what the input is, and follow a short link or a
    /// redirect wrapper to the address that should be cleaned.
    ///
    /// Answers outright when a rule handles the whole input (empty text, smart
    /// command, Windows path, plain text, a link that will not parse), and
    /// hands back the link to work on otherwise.
    fn unwrap_and_parse(&self, input: &str, snapshot: &Snapshot, notes: &mut Vec<String>) -> Step {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Step::Done(CleanResult {
                text: input.to_string(),
                kind: CleanKind::Empty,
            });
        }

        if snapshot.enable_clipboard_commands && trimmed.starts_with('!') {
            if let Some(result) = self.handle_command(trimmed) {
                return Step::Done(CleanResult {
                    text: result,
                    kind: CleanKind::SmartCommand,
                });
            }
        }

        if is_windows_path(trimmed) {
            return Step::Done(CleanResult {
                text: process_path(trimmed, snapshot.wsl_mode),
                kind: CleanKind::WindowsPath,
            });
        }

        // The scheme is case-insensitive (RFC 3986): `HTTPS://` and `Http://`
        // are the same scheme, and `Url::parse` accepts both.
        if !trimmed
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http"))
        {
            return Step::Done(CleanResult {
                text: input.to_string(),
                kind: CleanKind::Unchanged,
            });
        }

        let mut address = trimmed.to_string();
        if snapshot.unshorten && is_short_link(trimmed) {
            address = apply_short_link_hop(trimmed, resolve_url, notes);
        }

        let mut url = match Url::parse(&address) {
            Ok(url) => url,
            Err(_) => {
                return Step::Done(CleanResult {
                    text: address,
                    kind: CleanKind::Url,
                })
            }
        };

        // A wrapper is replaced by what it points at, then cleaned like any
        // other link. One level only.
        // Against the trimmed input: a link copied with spaces around it is the
        // same link, and counting the spaces as a change recorded it in the
        // history and the counter.
        let mut rewritten = address != input.trim();
        if let Some(inner) = unwrap_redirect(&url) {
            if let Ok(inner_url) = Url::parse(&inner) {
                notes.push(format!(
                    "unwrapped redirect from {} to {}",
                    host_with_port(&url),
                    inner
                ));
                url = inner_url;
                rewritten = true;
                // The link that will be rendered is the wrapper's target, so
                // that is the text the empty-path question is asked about: the
                // wrapper's own `/url` is not the address the user gets.
                address = inner;
            }
        }

        let host = host_with_port(&url);
        for ignored in &snapshot.ignore_list {
            if !ignored.is_empty() && host_matches(&host, ignored) {
                return Step::Done(CleanResult {
                    text: input.to_string(),
                    kind: CleanKind::Url,
                });
            }
        }

        Step::Link(Target {
            pairs: query_pairs(&url),
            host,
            // Whatever the two steps above did to the address itself. Nothing
            // has to be removed for the result to differ from the input.
            rewritten,
            address,
            url,
        })
    }

    /// The second step: remove what should not be there - tracking parameters,
    /// tracking-only path segments and query-style fragments - and say what
    /// went. Returns whether anything was removed.
    fn remove_parts(
        &self,
        target: &mut Target,
        snapshot: &Snapshot,
        notes: &mut Vec<String>,
    ) -> bool {
        let mut removed = false;
        let before = target.pairs.len();
        // `UTM_Source`, `utm_source` and `Utm_Source` are the same parameter.
        let mut dropped: Vec<String> = Vec::new();
        target.pairs.retain(|pair| {
            if is_tracking_parameter(&pair.key, snapshot) {
                dropped.push(pair.key.clone());
                false
            } else {
                true
            }
        });
        for key in dropped {
            notes.push(format!("removed parameter {key}"));
        }
        if target.pairs.len() != before {
            removed = true;
        }

        if let Some(fragment) = target.url.fragment() {
            if let Some((cleaned, dropped)) = clean_fragment(fragment, snapshot) {
                for key in dropped {
                    notes.push(format!("removed fragment parameter {key}"));
                }
                target.url.set_fragment(if cleaned.is_empty() {
                    None
                } else {
                    Some(&cleaned)
                });
                removed = true;
            }
        }

        if let Some((cleaned, dropped)) = clean_path_segments(target.url.path()) {
            for segment in dropped {
                notes.push(format!("removed path segment {segment}"));
            }
            target.url.set_path(&cleaned);
            removed = true;
        }
        removed
    }

    /// The third step: rewrite the links whose cleaned form is a different
    /// address, which is the YouTube Shorts and the cloud-share links. Returns
    /// whether anything was rewritten.
    fn apply_rewrites(
        &self,
        target: &mut Target,
        snapshot: &Snapshot,
        notes: &mut Vec<String>,
    ) -> bool {
        let mut rewritten = false;
        if snapshot.youtube_shorts {
            if let Some(video_id) =
                shorts_video_id(&target.host, target.url.path()).map(str::to_string)
            {
                target.url.set_path("/watch");
                set_query_pair(&mut target.pairs, "v", &video_id);
                notes.push("rewrote the YouTube Shorts link".to_string());
                rewritten = true;
            }
        }

        if snapshot.cloud_boost {
            // Only a share link can be turned into a direct download. Every
            // dropbox.com URL used to get `?dl=1`, so a pricing page came back
            // with a parameter that means nothing on it.
            let dropbox_path = target.url.path();
            // `/scl/fi/` and `/scl/fo/` are the share-link shapes Dropbox has handed
            // out by default for years - a file and a folder - and `dl=1` works on
            // them. They were missing, so the commonest Dropbox link a user copies
            // came back untouched while the README promised a direct download.
            if host_matches(&target.host, "dropbox.com")
                && (dropbox_path.starts_with("/s/")
                    || dropbox_path.starts_with("/sh/")
                    || dropbox_path.starts_with("/scl/"))
            {
                set_query_pair(&mut target.pairs, "dl", "1");
                notes.push("rewrote the Dropbox link for a direct download".to_string());
                rewritten = true;
            } else if host_matches(&target.host, "drive.google.com")
                && target.url.path().contains("/view")
            {
                let path = target.url.path().to_string();
                let parts: Vec<&str> = path.split('/').collect();
                for (index, part) in parts.iter().enumerate() {
                    if *part == "d" {
                        if let Some(id) = parts.get(index + 1) {
                            target.url.set_path("/uc");
                            set_query_pair(&mut target.pairs, "export", "download");
                            set_query_pair(&mut target.pairs, "id", id);
                            notes.push("rewrote the Drive link for a direct download".to_string());
                            rewritten = true;
                            break;
                        }
                    }
                }
            }
        }
        rewritten
    }

    /// Run the smart-command dispatcher.
    ///
    /// Returns `None` when the text is not a command or when the command's
    /// arguments were rejected, so the caller falls through to normal cleaning.
    pub fn handle_command(&self, input: &str) -> Option<String> {
        let parts: Vec<&str> = input.split_whitespace().collect();
        let command = parts.first()?.to_lowercase();
        match command.as_str() {
            "!wa" | "!whatsapp" => {
                if parts.len() < 2 {
                    return None;
                }
                let number: String = parts[1..].concat();
                whatsapp_link(&number).ok()
            }
            "!tg" | "!telegram" => {
                if parts.len() < 2 {
                    return None;
                }
                telegram_link(parts[1]).ok()
            }
            "!b64e" | "!base64encode" => {
                if parts.len() < 2 {
                    return None;
                }
                Some(encode_base64(&parts[1..].join(" ")))
            }
            "!b64d" | "!base64decode" => {
                if parts.len() < 2 {
                    return None;
                }
                decode_base64(&parts[1..].concat()).ok()
            }
            "!uuid" => Some(generate_uuid()),
            "!upper" | "!uppercase" => text_transform(parts.get(1..), |value| value.to_uppercase()),
            "!lower" | "!lowercase" => text_transform(parts.get(1..), |value| value.to_lowercase()),
            "!capitalize" => text_transform(parts.get(1..), capitalize_words),
            "!reverse" => text_transform(parts.get(1..), |value| value.chars().rev().collect()),
            "!trim" => text_transform(parts.get(1..), |value| value.to_string()),
            _ => None,
        }
    }

    /// Download the remote blocklist and store it as `rules.json`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn update_rules(&self, timeout: Duration) -> Result<()> {
        let response = http_request(Method::Get, UPDATE_URL, timeout, 10)?;
        if response.status != 200 {
            return Err(Error::Message(format!(
                "server returned status: {}",
                response.status
            )));
        }
        let incoming = accept_downloaded_rules(self.rules_version(), response.text()?)?;
        self.set_rules(incoming)
            .map_err(|err| Error::Message(format!("failed to persist rules: {err}")))?;
        // Recorded only once the list is on disk: this is what the next start
        // reads to decide whether a refresh is due. A failure to record it is not
        // a failed refresh - the list is in force and on disk - so it is not
        // reported as one: the cost is a refresh a week from the old stamp, not a
        // tray that says "Update failed" for an update that worked.
        let now = unix_now();
        let _ = self.mutate_config(|config| config.rules_updated_at = now);
        Ok(())
    }

    /// Ask GitHub for the latest release.
    ///
    /// The engine only reports what it found; showing dialogs is the caller's
    /// job. `force` mirrors the Go flag: when false, a release the user already
    /// skipped comes back as [`UpdateCheck::Skipped`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn check_for_updates(&self, force: bool) -> Result<UpdateCheck> {
        let response = http_request(Method::Get, GITHUB_RELEASE_URL, Duration::from_secs(15), 10)?;
        if response.status != 200 {
            return Err(Error::Message(format!(
                "update server returned status {}",
                response.status
            )));
        }
        let release: GithubRelease = serde_json::from_str(response.text()?)
            .map_err(|err| Error::Message(format!("failed to parse update response: {err}")))?;
        if release.tag_name.is_empty() {
            return Err(Error::Message("no version information found".to_string()));
        }
        if !force {
            let skipped = self.read_state().config.skipped_version.clone();
            if release.tag_name == skipped {
                return Ok(UpdateCheck::Skipped {
                    latest: release.tag_name,
                });
            }
        }
        if !is_newer_version(APP_VERSION, &release.tag_name) {
            return Ok(UpdateCheck::UpToDate {
                current: APP_VERSION.to_string(),
            });
        }
        let asset = asset_for_platform(&release.assets, &release.tag_name);
        let checksum = asset
            .as_ref()
            .and_then(|asset| checksum_url_for(&release.assets, &asset.name));
        // A release that publishes checksums for its files and not for this one
        // is a broken release, not an invitation to skip the check.
        if let Some(chosen) = &asset {
            let publishes_checksums = release
                .assets
                .iter()
                .any(|candidate| candidate.name.ends_with(".sha256"));
            if publishes_checksums && checksum.is_none() {
                return Err(Error::Message(format!(
                    "release {} publishes checksums but none for {}",
                    release.tag_name, chosen.name
                )));
            }
        }
        Ok(UpdateCheck::Available {
            current: APP_VERSION.to_string(),
            latest: release.tag_name,
            asset,
            checksum,
        })
    }

    /// Remember a release the user declined, so it is not offered again.
    pub fn skip_version(&self, version: &str) -> Result<()> {
        self.mutate_config(|config| config.skipped_version = version.to_string())?;
        Ok(())
    }

    /// Download `download_url` over the running executable and swap it in.
    ///
    /// The bytes are checked against `checksum_url` (when the release publishes
    /// one) and against the native executable header before anything is written,
    /// so a redirect page, an error page or a truncated transfer can never
    /// replace the binary. The previous binary is moved aside to `<exe>.old`
    /// (deleted on next start), so a failed swap can be rolled back. Returns the
    /// path of the new executable; the caller restarts the process.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn download_and_install(
        &self,
        download_url: &str,
        checksum_url: Option<&str>,
    ) -> Result<PathBuf> {
        let exe = std::env::current_exe()
            .map_err(|err| Error::Message(format!("cannot determine executable path: {err}")))?;
        // One download, one temporary name: two update offers overlapping used to
        // write the same `<exe>.new.tmp`, so the file renamed into place could be
        // the other download's - whose checksum was never checked.
        static DOWNLOADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let number = DOWNLOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_path = append_suffix(&exe, &format!(".new.{}.{number}.tmp", std::process::id()));
        let old_path = append_suffix(&exe, ".old");

        let response = http_request(Method::Get, download_url, Duration::from_secs(600), 10)?;
        if response.status != 200 {
            return Err(Error::Message(format!(
                "download failed with status {}",
                response.status
            )));
        }
        let bytes = response.body;
        verify_download(&bytes, checksum_url)?;

        fs::write(&tmp_path, &bytes).map_err(|err| {
            if err.kind() == std::io::ErrorKind::PermissionDenied {
                Error::Message(format!(
                    "the folder holding purelink is not writable ({}), so it cannot update itself. Download the new build from {RELEASE_NOTES_URL}",
                    tmp_path.display()
                ))
            } else {
                Error::Message(format!("cannot write downloaded binary: {err}"))
            }
        })?;
        set_executable(&tmp_path)?;

        if let Err(err) = fs::rename(&exe, &old_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(Error::Message(format!(
                "cannot rename current executable: {err}"
            )));
        }
        if let Err(err) = fs::rename(&tmp_path, &exe) {
            let _ = fs::rename(&old_path, &exe);
            return Err(Error::Message(format!(
                "cannot place new executable: {err}"
            )));
        }
        Ok(exe)
    }

    /// Not available on wasm32: the browser target has no HTTP client.
    #[cfg(target_arch = "wasm32")]
    pub fn update_rules(&self, _timeout: Duration) -> Result<()> {
        Err(Error::Unsupported)
    }

    /// Not available on wasm32: the browser target has no HTTP client.
    #[cfg(target_arch = "wasm32")]
    pub fn check_for_updates(&self, _force: bool) -> Result<UpdateCheck> {
        Err(Error::Unsupported)
    }

    /// Not available on wasm32: replacing a running binary makes no sense there.
    #[cfg(target_arch = "wasm32")]
    pub fn download_and_install(
        &self,
        _download_url: &str,
        _checksum_url: Option<&str>,
    ) -> Result<PathBuf> {
        Err(Error::Unsupported)
    }

    fn snapshot(&self) -> Snapshot {
        let state = self.read_state();
        Snapshot {
            enable_clipboard_commands: state.config.enable_clipboard_commands,
            wsl_mode: state.config.wsl_mode,
            unshorten: state.config.unshorten,
            cloud_boost: state.config.cloud_boost,
            youtube_shorts: state.config.youtube_shorts,
            ignore_list: state.config.ignore_list.clone(),
            rules: Arc::clone(&state.folded),
        }
    }

    fn record_cleaned(&self, result: &str) {
        self.record_many(std::iter::once(result));
    }

    /// Record cleaned links and save once, however many there are.
    fn record_many<'a>(&self, results: impl Iterator<Item = &'a str>) {
        let mut state = self.write_state();
        // Same rule as `mutate_config`: take the file as the base, so a setting
        // changed from the command line survives the next clean.
        if let Some(fresh) = read_config_file(&self.config_path) {
            state.config = fresh;
            // The file can carry extra names, and this is the only place a
            // running process picks them up: without the fold the setting is
            // loaded into the config and never reaches the matcher, so it does
            // nothing while the state says it is in force.
            state.refold();
        }
        let config = &mut state.config;
        let mut any = false;
        for result in results {
            config.total_cleaned += 1;
            let mut history: Vec<String> = config
                .history
                .iter()
                .filter(|item| item.as_str() != result)
                .cloned()
                .collect();
            history.insert(0, result.to_string());
            history.truncate(HISTORY_LIMIT);
            config.history = history;
            any = true;
        }
        if !any {
            return;
        }
        // The Go build ignored write errors here as well: a failed save must
        // never break cleaning.
        let _ = write_json_file(&self.config_path, &state.config);
        state.config_signature = file_signature(&self.config_path);
    }

    fn load_config(&self) -> Result<()> {
        let text = match fs::read_to_string(&self.config_path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(Error::Io(err)),
        };
        match parse_config(&text) {
            Ok(config) => {
                let mut state = self.write_state();
                state.config = config;
                // The file may carry different extra names than the defaults.
                state.refold();
                state.config_signature = file_signature(&self.config_path);
                Ok(())
            }
            Err(err) => {
                // The file may be hand-edited and worth fixing, so it is kept
                // instead of being overwritten with defaults. Moving it aside
                // also means the next start is clean and the user is told once.
                let mut broken = self.config_path.as_os_str().to_os_string();
                broken.push(".invalid");
                let broken = PathBuf::from(broken);
                let kept = fs::rename(&self.config_path, &broken).is_ok();
                let where_it_went = if kept {
                    format!(" It was kept as {}", broken.display())
                } else {
                    // Say where it is even when it could not be moved, so the
                    // dialog points at the file instead of only complaining.
                    format!(" It is still at {}", self.config_path.display())
                };
                Err(Error::Message(format!(
                    "the config file is not valid JSON ({err}), so defaults are in use.{where_it_went}"
                )))
            }
        }
    }

    fn load_rules(&self) -> Result<()> {
        if !self.rules_path.exists() {
            let initial = bundled_rules();
            let mut state = self.write_state();
            state.install(initial.clone());
            state.rules_are_bundled = true;
            drop(state);
            write_json_file(&self.rules_path, &initial)?;
            let mut state = self.write_state();
            state.rules_signature = file_signature(&self.rules_path);
            state.rules_hash = fs::read_to_string(&self.rules_path)
                .ok()
                .map(|text| text_hash(&text));
            return Ok(());
        }

        let text = match fs::read_to_string(&self.rules_path) {
            Ok(text) => text,
            Err(err) => {
                self.use_bundled_rules();
                return Err(Error::Io(err));
            }
        };
        match serde_json::from_str::<RuleConfig>(&text) {
            Ok(rules) if !rules.blocklist.is_empty() => {
                let mut state = self.write_state();
                state.install(rules);
                state.rules_are_bundled = false;
                state.rules_signature = file_signature(&self.rules_path);
                state.rules_hash = Some(text_hash(&text));
                Ok(())
            }
            Ok(_) => {
                self.use_bundled_rules();
                Err(Error::Message(
                    "rules file has an empty blocklist".to_string(),
                ))
            }
            Err(err) => {
                self.use_bundled_rules();
                Err(Error::Json(err))
            }
        }
    }

    /// Keep the rules in force, or fall back to the bundled ones when they already
    /// are what is in force.
    fn keep_or_fall_back(&self) {
        if self.read_state().rules_are_bundled {
            self.use_bundled_rules();
        }
    }

    /// Fall back to the rules compiled into this build.
    fn use_bundled_rules(&self) {
        let mut state = self.write_state();
        state.install(bundled_rules());
        state.rules_are_bundled = true;
        // The file is recorded as seen even though it was not used, so the parse is
        // not repeated on every pass. The hash is left alone: it is what the next
        // pass compares against, and the file has not changed.
        state.rules_signature = file_signature(&self.rules_path);
    }

    fn read_state(&self) -> RwLockReadGuard<'_, State> {
        match self.state.read() {
            Ok(guard) => guard,
            // A poisoned lock still holds valid data; keep serving reads.
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn write_state(&self) -> RwLockWriteGuard<'_, State> {
        match self.state.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Append a suffix to a path's final component (`exe` -> `exe.old`).
#[cfg(not(target_arch = "wasm32"))]
fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Mark a file as executable on Unix; a no-op elsewhere.
#[cfg(not(target_arch = "wasm32"))]
fn set_executable(path: &Path) -> Result<()> {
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
fn write_json_file<T: Serialize>(path: &Path, value: &T) -> Result<()> {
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

/// `C:\...` or a `\\server\share` UNC path.
///
/// The Go version inspected `rune(check[0])` with `unicode.IsLetter`; here the
/// first byte must be ASCII, which covers every real Windows drive letter.
pub fn is_windows_path(input: &str) -> bool {
    // The same quotes `unquote_path` strips: a single-quoted path was not
    // recognised at all, so it was returned unchanged even though the
    // conversion would have handled it.
    let check = input.trim_matches(|character| character == '"' || character == '\'');
    let bytes = check.as_bytes();
    // A drive letter only starts a path when a separator follows it. Without
    // that, "A: text" and "Note: something" were treated as paths and rewritten.
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    check.starts_with("\\\\")
}

/// Normalise a Windows path: strip quotes, use forward slashes, optionally map
/// the drive to WSL, and re-quote when the result contains a space.
pub fn process_path(input: &str, wsl_mode: bool) -> String {
    let clean = unquote_path(input);
    let clean = if wsl_mode { to_wsl_drive(clean) } else { clean };
    if clean.contains(' ') {
        format!("\"{clean}\"")
    } else {
        clean
    }
}

/// Strip the quotes a shell leaves on a pasted path and use forward slashes.
///
/// Both kinds are stripped in one pass, so a path a shell wrapped twice comes
/// back bare. This is the one place either of those happens: `process_path` and
/// `convert_to_wsl` used to spell it differently, and a path wrapped in both
/// quotes came back with one pair still on it.
fn unquote_path(input: &str) -> String {
    input
        .trim_matches(|character| character == '"' || character == '\'')
        .replace('\\', "/")
}

/// Convert a Windows path to its WSL `/mnt/<drive>/...` form.
pub fn convert_to_wsl(input: &str) -> String {
    to_wsl_drive(unquote_path(input))
}

/// Map a `C:/...` path to `/mnt/c/...`, leaving anything else alone.
fn to_wsl_drive(clean: String) -> String {
    let mut characters = clean.char_indices();
    let drive = match (characters.next(), characters.next()) {
        (Some((_, letter)), Some((1, ':'))) => Some(letter),
        _ => None,
    };
    if let Some(drive) = drive {
        let remainder = &clean[2..];
        let remainder = if remainder.starts_with('/') {
            remainder.to_string()
        } else {
            format!("/{remainder}")
        };
        return format!("/mnt/{}{remainder}", drive.to_ascii_lowercase());
    }
    clean
}

/// Whether `host` is `pattern` itself or one of its subdomains.
///
/// A substring test let `notexample.com` match an entry for `example.com`, and
/// `youtube.com.evil.test` pass as YouTube. The dot is the boundary that makes a
/// name a domain.
///
/// Both sides are normalised the same way first, because the ignore list is the
/// user's own privacy list and a near miss silently cleans a link they asked to
/// leave alone: `localhost:3000` and `[::1]:3000` are hosts with a port, `[::1]`
/// is a host with brackets, and `.Example.COM.` is still example.com.
fn host_matches(host: &str, pattern: &str) -> bool {
    let host = normalise_host(host);
    let pattern = normalise_host(pattern);
    if pattern.is_empty() || host.is_empty() {
        return false;
    }
    host == pattern || host.ends_with(&format!(".{pattern}"))
}

/// Lowercase a host, drop its port and any IPv6 brackets, and trim the dots a
/// user may have written around it.
fn normalise_host(value: &str) -> String {
    let mut host = value.trim().trim_matches('.').to_ascii_lowercase();
    // `[::1]:3000` -> `[::1]` -> `::1`; `example.com:8080` -> `example.com`.
    if let Some(rest) = host.strip_prefix('[') {
        if let Some((inner, _)) = rest.split_once(']') {
            return inner.to_string();
        }
    }
    if let Some((head, tail)) = host.rsplit_once(':') {
        // A colon inside a bare IPv6 address is not a port separator.
        if !head.contains(':') && tail.chars().all(|c| c.is_ascii_digit()) {
            host = head.to_string();
        }
    }
    host
}

/// The video id of a `youtube.com/shorts/<id>` link.
///
/// Only the first segment after `shorts` counts, and it has to be a real id:
/// eleven characters of the alphabet YouTube uses. Anything else is left alone
/// instead of being rewritten into a broken watch link.
fn shorts_video_id<'a>(host: &str, path: &'a str) -> Option<&'a str> {
    if !host_matches(host, "youtube.com") {
        return None;
    }
    let mut segments = path.trim_start_matches('/').split('/');
    if segments.next()? != "shorts" {
        return None;
    }
    let id = segments.next()?;
    let is_id = id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if is_id {
        Some(id)
    } else {
        None
    }
}

fn host_with_port(url: &Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        (None, _) => String::new(),
    }
}

/// True when the URL's host is a known shortener.
pub fn is_short_link(input: &str) -> bool {
    let Ok(url) = Url::parse(input) else {
        return false;
    };
    let host = host_with_port(&url);
    SHORTENERS
        .iter()
        .any(|shortener| host_matches(&host, shortener))
}

/// Follow one redirect hop without downloading the target body.
///
/// Mirrors the Go resolver: a HEAD request that refuses to follow redirects,
/// falling back to GET when HEAD fails at the transport level, and a 3 second
/// timeout. Returns the address to clean: the redirect target, or the short link
/// itself when the host does not redirect or cannot be reached.
#[cfg(not(target_arch = "wasm32"))]
pub fn resolve_url(short_url: &str) -> Result<String> {
    let timeout = Duration::from_secs(3);
    let response = match http_request(Method::Head, short_url, timeout, 0) {
        Ok(response) => response,
        Err(_) => match http_request(Method::Get, short_url, timeout, 0) {
            Ok(response) => response,
            Err(_) => return Ok(short_url.to_string()),
        },
    };
    if (300..400).contains(&response.status) {
        if let Some(location) = response.location {
            if let Ok(base) = Url::parse(short_url) {
                if let Ok(target) = base.join(&location) {
                    // Only a real redirect to a different web page counts. A
                    // Location pointing at a non-http scheme, or back at the
                    // same address, leaves the original URL alone.
                    let is_web = matches!(target.scheme(), "http" | "https");
                    if is_web && target.as_str() != short_url {
                        return Ok(target.to_string());
                    }
                }
            }
        }
    }
    Ok(short_url.to_string())
}

/// Following a short link needs an HTTP client, and the browser target has none.
///
/// It answers with [`Error::Unsupported`] exactly like the three other network
/// helpers (`update_rules`, `check_for_updates`, `download_and_install`), so a
/// wasm32 host is never told "the shortener did not redirect" when the truth is
/// "this build cannot ask". That matters in a browser: a host that believes the
/// hop was tried and failed may try it itself, from the page's origin.
#[cfg(target_arch = "wasm32")]
pub fn resolve_url(_short_url: &str) -> Result<String> {
    Err(Error::Unsupported)
}

/// Apply one shortener hop to `link` and record why it was skipped.
///
/// The hop is a parameter so both answers can be exercised on a host build: a
/// build with no network reports `Unsupported` and the link is left exactly as
/// it was, while a host build gets whatever the resolver found.
fn apply_short_link_hop(
    link: &str,
    resolve: impl FnOnce(&str) -> Result<String>,
    notes: &mut Vec<String>,
) -> String {
    match resolve(link) {
        Ok(resolved) => resolved,
        Err(Error::Unsupported) => {
            notes.push("short link left as is: this build has no network access".to_string());
            link.to_string()
        }
        Err(_) => link.to_string(),
    }
}

/// Return the address a known redirect wrapper points at.
///
/// Only one level is unwrapped, and only when the wrapped value is itself an
/// http(s) URL, so a wrapper around something else is left exactly as it came.
///
/// The target comes back as it was written inside the wrapper, not as a parsed
/// and re-serialised URL: parsing adds the `/` that an empty path does not have,
/// and that spelling is what decides whether the cleaned link keeps a slash.
fn unwrap_redirect(url: &Url) -> Option<String> {
    let host = host_with_port(url);
    let path = url.path();
    for (wrapper, prefix, parameter) in REDIRECT_WRAPPERS {
        if !host_matches(&host, wrapper) || !path.starts_with(prefix) {
            continue;
        }
        // `continue`, not `?`: a wrapper that matches on host and path but
        // carries no usable parameter says nothing about the wrappers after it,
        // and a future wrapper sharing a host would have been skipped.
        let Some(value) = url
            .query_pairs()
            .find(|(key, _)| key == parameter)
            .map(|(_, value)| value.into_owned())
        else {
            continue;
        };
        let Ok(inner) = Url::parse(&value) else {
            continue;
        };
        if matches!(inner.scheme(), "http" | "https") {
            return Some(value);
        }
    }
    None
}

/// Drop tracking-only segments from a path.
///
/// Returns `None` when nothing was removed, so an ordinary path is never
/// rewritten. `ref` on its own is a real segment on plenty of sites; only the
/// `ref=` and `ref_=` forms, and the `/sspa/click` pair, are treated as
/// tracking.
fn clean_path_segments(path: &str) -> Option<(String, Vec<String>)> {
    let segments: Vec<&str> = path.split('/').collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    let mut index = 0;
    while index < segments.len() {
        let segment = segments[index];
        if TRACKING_PATH_PREFIXES
            .iter()
            .any(|prefix| segment.starts_with(prefix))
        {
            removed.push(segment.to_string());
            index += 1;
            continue;
        }
        if segment == "sspa" && segments.get(index + 1) == Some(&"click") {
            removed.push("sspa/click".to_string());
            index += 2;
            continue;
        }
        kept.push(segment);
        index += 1;
    }
    if removed.is_empty() {
        None
    } else {
        Some((kept.join("/"), removed))
    }
}

/// Apply a text transform to the words after a command.
///
/// The command needs an argument: with nothing after it there is nothing to
/// transform, so the input falls through untouched instead of being emptied.
fn text_transform<F>(words: Option<&[&str]>, transform: F) -> Option<String>
where
    F: FnOnce(&str) -> String,
{
    let words = words?;
    if words.is_empty() {
        return None;
    }
    Some(transform(&words.join(" ")))
}

/// Uppercase the first letter of every word, the way the Android app does.
fn capitalize_words(value: &str) -> String {
    value
        .split(' ')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<String>>()
        .join(" ")
}

/// Whether a parameter name is on the tracking list, case-insensitively.
fn is_tracking_parameter(name: &str, snapshot: &Snapshot) -> bool {
    let folded = name.to_lowercase();
    let exact = snapshot
        .rules
        .blocklist
        .iter()
        .any(|blocked| blocked == &folded);
    let prefixed = snapshot
        .rules
        .prefixes
        .iter()
        .any(|prefix| !prefix.is_empty() && folded.starts_with(prefix.as_str()));
    exact || prefixed
}

/// Strip tracking parameters out of a fragment that holds query-style pairs.
///
/// Returns `None` when the fragment is a plain anchor (`#section`) or a route
/// (`#/inbox?x=1`), which must never be rewritten. Pieces are kept verbatim, so
/// nothing gets escaped a second time.
fn clean_fragment(fragment: &str, snapshot: &Snapshot) -> Option<(String, Vec<String>)> {
    if fragment.starts_with('/') || !fragment.contains('=') {
        return None;
    }
    // `#?utm_source=a` writes a query after the hash with its `?` marker. The
    // marker is not part of the first parameter name, so it is split off before
    // the names are compared and put back on the rebuilt fragment: the site
    // that wrote a query fragment keeps getting one.
    let (marker, body) = match fragment.strip_prefix('?') {
        Some(rest) => ("?", rest),
        None => ("", fragment),
    };
    // An empty piece is a stray `&` - `#utm_source=x&` has one - and skipping it
    // is what lets the parameter before it be stripped. A piece with no `=` is
    // still a reason to leave the whole fragment alone.
    let pieces: Vec<&str> = body.split('&').filter(|piece| !piece.is_empty()).collect();
    if pieces.iter().any(|piece| !piece.contains('=')) {
        return None;
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut dropped: Vec<String> = Vec::new();
    for piece in pieces {
        let key = piece.split_once('=').map(|(key, _)| key).unwrap_or(piece);
        if is_tracking_parameter(key, snapshot) {
            dropped.push(key.to_string());
        } else {
            kept.push(piece);
        }
    }
    if dropped.is_empty() {
        return None;
    }
    // Everything in the fragment was tracking, so the fragment goes away
    // entirely instead of leaving a bare `#` or `#?` behind.
    if kept.is_empty() {
        return Some((String::new(), dropped));
    }
    Some((format!("{marker}{}", kept.join("&")), dropped))
}

/// One query parameter: the decoded pair plus the exact text it arrived as.
#[derive(Debug, Clone, PartialEq, Eq)]
struct QueryPair {
    /// Decoded parameter name.
    key: String,
    /// Decoded value.
    value: String,
    /// The pair exactly as it was written in the URL, kept while the pair has
    /// not been rewritten. Without it every kept parameter was decoded and
    /// re-encoded, so `?q=a%20b` came back as `?q=a+b`: a link that lost one
    /// parameter came back with another one spelled differently.
    raw: Option<String>,
}

/// Query pairs in their original order, with their original spelling.
fn query_pairs(url: &Url) -> Vec<QueryPair> {
    let Some(raw) = url.query() else {
        return Vec::new();
    };
    raw.split('&')
        .filter(|piece| !piece.is_empty())
        .map(|piece| {
            let (key, value) = match piece.split_once('=') {
                Some((key, value)) => (key, value),
                None => (piece, ""),
            };
            QueryPair {
                key: query_unescape(key).unwrap_or_else(|_| key.to_string()),
                value: query_unescape(value).unwrap_or_else(|_| value.to_string()),
                raw: Some(piece.to_string()),
            }
        })
        .collect()
}

/// Set a query parameter, replacing every existing value (Go's `Values.Set`).
fn set_query_pair(pairs: &mut Vec<QueryPair>, key: &str, value: &str) {
    match pairs.iter().position(|existing| existing.key == key) {
        Some(first) => {
            pairs[first].value = value.to_string();
            // The pair is rewritten now, so it no longer has a spelling to keep.
            pairs[first].raw = None;
            let mut index = pairs.len();
            while index > first + 1 {
                index -= 1;
                if pairs[index].key == key {
                    pairs.remove(index);
                }
            }
        }
        None => pairs.push(QueryPair {
            key: key.to_string(),
            value: value.to_string(),
            raw: None,
        }),
    }
}

/// Serialise query pairs in the order they appear.
///
/// A pair that was never rewritten is written back exactly as it arrived; only a
/// rewritten or newly added one is escaped with [`query_escape`]. The Go build
/// sorted the keys; keeping the original order means a URL that loses a
/// parameter keeps the shape it arrived with.
fn encode_query(pairs: &[QueryPair]) -> String {
    let mut out = String::new();
    for pair in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        match &pair.raw {
            Some(raw) => out.push_str(raw),
            None => {
                out.push_str(&query_escape(&pair.key));
                out.push('=');
                out.push_str(&query_escape(&pair.value));
            }
        }
    }
    out
}

/// Percent-encode a string exactly like Go's `url.QueryEscape`: only
/// alphanumerics and `-_.~` survive, and a space becomes `+`.
pub fn query_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Decode a percent-encoded string the way Go's `url.QueryUnescape` does:
/// `+` becomes a space and `%XX` is unescaped.
///
/// Go hands back raw bytes and accepts invalid UTF-8; Rust returns an error
/// instead, because a `String` cannot hold those bytes.
pub fn query_unescape(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let hex = bytes.get(index + 1..index + 3).ok_or_else(|| {
                    Error::Message(format!("invalid URL escape \"{}\"", &input[index..]))
                })?;
                let high = hex_value(hex[0])?;
                let low = hex_value(hex[1])?;
                out.push(high * 16 + low);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| Error::Message("decoded text is not valid UTF-8".to_string()))
}

fn hex_value(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(Error::Message(format!(
            "invalid URL escape byte 0x{byte:02X}"
        ))),
    }
}

/// Whether the URL text has no path component at all (`https://host?x=1`).
fn has_empty_path(url: &str) -> bool {
    let Some(scheme_end) = url.find("://") else {
        return false;
    };
    let rest = &url[scheme_end + 3..];
    match rest.find(['/', '?', '#']) {
        None => true,
        Some(offset) => rest.as_bytes()[offset] != b'/',
    }
}

/// Drop the `/` the `url` crate inserts for empty paths, so output matches
/// Go's `https://example.com` instead of `https://example.com/`.
fn strip_empty_path_slash(url: &mut String) {
    let Some(scheme_end) = url.find("://") else {
        return;
    };
    let start = scheme_end + 3;
    let Some(offset) = url[start..].find(['/', '?', '#']) else {
        return;
    };
    let index = start + offset;
    if url.as_bytes().get(index) == Some(&b'/') {
        url.remove(index);
    }
}

/// Build the WhatsApp click-to-chat link from any phone-like string.
pub fn whatsapp_link(input: &str) -> Result<String> {
    let number: String = input.chars().filter(char::is_ascii_digit).collect();
    if number.len() < 7 || number.len() > 18 {
        return Err(Error::Message("invalid phone number length".to_string()));
    }
    Ok(format!("https://wa.me/{number}"))
}

/// Build the Telegram profile link from a username (leading `@` optional).
pub fn telegram_link(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let trimmed = trimmed.strip_prefix('@').unwrap_or(trimmed);
    if trimmed.len() < 4 || trimmed.len() > 40 || trimmed.contains(' ') {
        return Err(Error::Message("invalid username".to_string()));
    }
    if !trimmed
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err(Error::Message("invalid characters in username".to_string()));
    }
    Ok(format!("https://t.me/{trimmed}"))
}

/// Standard Base64 encoding.
pub fn encode_base64(input: &str) -> String {
    BASE64_STANDARD.encode(input.as_bytes())
}

/// Standard Base64 decoding.
pub fn decode_base64(input: &str) -> Result<String> {
    let bytes = BASE64_STANDARD
        .decode(input)
        .map_err(|err| Error::Message(err.to_string()))?;
    String::from_utf8(bytes)
        .map_err(|_| Error::Message("decoded text is not valid UTF-8".to_string()))
}

/// A random version 4 UUID in canonical lowercase form.
pub fn generate_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Percent-encode text for use in a query string.
pub fn url_encode(input: &str) -> String {
    query_escape(input)
}

/// Decode percent-encoded text.
pub fn url_decode(input: &str) -> Result<String> {
    query_unescape(input)
}

/// Pretty-print JSON with two-space indentation and sorted object keys.
///
/// Go's `json.MarshalIndent` sorts map keys, so the Rust version sorts them too
/// to keep the output identical. Go also HTML-escapes `<`, `>` and `&`; that
/// escaping is not reproduced.
pub fn format_json(input: &str) -> Result<String> {
    let value: JsonValue = serde_json::from_str(input)?;
    pretty_sorted(value)
}

/// Pretty-print a JSON value the way the Go build did: two-space indent, keys
/// sorted, recursively.
fn pretty_sorted(mut value: JsonValue) -> Result<String> {
    sort_json_keys(&mut value);
    serde_json::to_string_pretty(&value).map_err(Error::Json)
}

/// Current Unix time in whole seconds, as a string.
pub fn unix_timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
        .to_string()
}

/// Decode the payload segment of a JWT and pretty-print it.
pub fn decode_jwt_payload(input: &str) -> Result<String> {
    let parts: Vec<&str> = input.split('.').collect();
    if parts.len() < 2 {
        return Err(Error::Message("invalid JWT format".to_string()));
    }
    let payload = parts[1];
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .map_err(|err| Error::Message(format!("cannot decode JWT payload: {err}")))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| Error::Message("JWT payload is not valid UTF-8".to_string()))?;
    let value: JsonValue = serde_json::from_str(&text)
        .map_err(|err| Error::Message(format!("JWT payload is not valid JSON: {err}")))?;
    pretty_sorted(value)
}

fn sort_json_keys(value: &mut JsonValue) {
    match value {
        JsonValue::Object(map) => {
            let mut sorted: BTreeMap<String, JsonValue> = BTreeMap::new();
            for (key, mut item) in std::mem::take(map) {
                sort_json_keys(&mut item);
                sorted.insert(key, item);
            }
            for (key, item) in sorted {
                map.insert(key, item);
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                sort_json_keys(item);
            }
        }
        _ => {}
    }
}

/// HTTP verb used by the engine's few outbound requests.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Get,
    Head,
}

/// Minimal HTTP response: status, redirect target and the raw body.
///
/// The body stays bytes. Release binaries are downloaded through this type, and
/// decoding one as UTF-8 fails before a single byte reaches the disk.
#[cfg(not(target_arch = "wasm32"))]
struct HttpResponse {
    status: u16,
    location: Option<String>,
    body: Vec<u8>,
}

#[cfg(not(target_arch = "wasm32"))]
impl HttpResponse {
    /// The body as text, for the two responses that really are text: the GitHub
    /// release payload and the rules file.
    ///
    /// A downloaded binary never goes through here.
    fn text(&self) -> Result<&str> {
        std::str::from_utf8(&self.body).map_err(|err| {
            Error::Message(format!(
                "network error: response was not valid UTF-8: {err}"
            ))
        })
    }
}

/// Install the rustls crypto provider once per process.
///
/// The client is built with `rustls-no-provider` so the binary does not pull in
/// a second TLS stack; the provider has to be registered before the first
/// HTTPS call.
#[cfg(not(target_arch = "wasm32"))]
fn ensure_crypto_provider() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        // rustls 0.23.48 marks the *ring* provider as deprecated because it
        // has no post-quantum key exchange. It is still the provider we want:
        // it builds everywhere without a C toolchain of its own, which keeps
        // the four release targets reproducible. Swapping providers is a
        // one-line change here if that trade-off ever needs revisiting.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn build_agent(timeout: Duration, max_redirects: u32) -> ureq::Agent {
    ensure_crypto_provider();
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(max_redirects)
        .http_status_as_error(false)
        .user_agent(concat!("PureLink/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

#[cfg(not(target_arch = "wasm32"))]
fn http_request(
    method: Method,
    url: &str,
    timeout: Duration,
    max_redirects: u32,
) -> Result<HttpResponse> {
    let agent = build_agent(timeout, max_redirects);
    let mut response = match method {
        Method::Get => agent.get(url).call(),
        Method::Head => agent.head(url).call(),
    }
    .map_err(|err| Error::Message(format!("network error: {err}")))?;
    let status = response.status().as_u16();
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());
    let body = match method {
        Method::Get => response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_vec()
            .map_err(|err| Error::Message(format!("network error: {err}")))?,
        Method::Head => Vec::new(),
    };
    Ok(HttpResponse {
        status,
        location,
        body,
    })
}

/// Check a downloaded release binary before it is allowed to replace the
/// running executable.
///
/// The published `.sha256` is the strong check: it proves the bytes are the file
/// the release published and not an HTML page or a half-finished transfer. The
/// header check is the fallback for a release that publishes no checksums at
/// all; a release that publishes them and not for this asset never gets here,
/// because the update check refuses it.
#[cfg(not(target_arch = "wasm32"))]
fn verify_download(bytes: &[u8], checksum_url: Option<&str>) -> Result<()> {
    if bytes.is_empty() {
        return Err(Error::Message("the downloaded file is empty".to_string()));
    }
    if !looks_like_executable(bytes) {
        return Err(Error::Message(
            "the download is not a native executable, so a redirect or error page was served instead"
                .to_string(),
        ));
    }
    let Some(url) = checksum_url else {
        return Ok(());
    };
    let response = http_request(Method::Get, url, Duration::from_secs(30), 10)?;
    if response.status != 200 {
        return Err(Error::Message(format!(
            "checksum download failed with status {}",
            response.status
        )));
    }
    let expected = parse_checksum(response.text()?).ok_or_else(|| {
        Error::Message("the published checksum file has no sha256 line".to_string())
    })?;
    let actual = sha256_hex(bytes);
    if actual != expected {
        return Err(Error::Message(format!(
            "checksum mismatch: the release publishes {expected}, the downloaded file is {actual}"
        )));
    }
    Ok(())
}

/// Whether the first bytes are the header of a native executable.
///
/// Any of the three platforms' headers is accepted: the check is here to catch a
/// body that is not a binary at all, not to police the target triple.
#[cfg(not(target_arch = "wasm32"))]
fn looks_like_executable(bytes: &[u8]) -> bool {
    const MACHO: [&[u8]; 3] = [
        &[0xcf, 0xfa, 0xed, 0xfe],
        &[0xfe, 0xed, 0xfa, 0xcf],
        &[0xca, 0xfe, 0xba, 0xbe],
    ];
    let head = bytes.get(0..4).unwrap_or(&[]);
    bytes.starts_with(b"MZ") || bytes.starts_with(b"\x7fELF") || MACHO.contains(&head)
}

/// The sha256 of `bytes` as 64 lowercase hex characters.
#[cfg(not(target_arch = "wasm32"))]
fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The sha256 out of a `sha256sum` line, lowercased.
///
/// `sha256sum` writes `<hash>  <file>`; GitHub's own copies use the same shape,
/// and a bare hash is accepted too.
#[cfg(not(target_arch = "wasm32"))]
fn parse_checksum(text: &str) -> Option<String> {
    let hash: String = text
        .lines()
        .next()?
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .take(64)
        .collect();
    if hash.len() == 64 {
        Some(hash.to_ascii_lowercase())
    } else {
        None
    }
}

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

/// Subset of the GitHub "latest release" payload the updater needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct GithubRelease {
    /// Release tag, e.g. `v3.0.1`.
    #[serde(default)]
    pub tag_name: String,
    /// Attached binaries.
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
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

/// The URL of the `.sha256` file that belongs to `asset_name`, if the release
/// publishes one.
///
/// CI writes a checksum next to every binary it builds. A release that publishes
/// checksums and none for the chosen asset is rejected by the update check rather
/// than accepted on the header alone, so `None` here means the release publishes
/// no checksums at all.
pub fn checksum_url_for(assets: &[ReleaseAsset], asset_name: &str) -> Option<String> {
    let wanted = format!("{asset_name}.sha256");
    assets
        .iter()
        .find(|candidate| candidate.name == wanted)
        .map(|candidate| candidate.browser_download_url.clone())
        .filter(|url| !url.is_empty())
}

/// Whether starting this build should announce itself with a notification.
///
/// A first install stays silent. An upgrade announces once per version: the
/// stored version is empty on a config that predates the key, which `upgraded`
/// covers, and otherwise a different stored version means a new one.
pub fn should_announce_update(notified_version: &str, upgraded: bool, current: &str) -> bool {
    if notified_version.is_empty() {
        upgraded
    } else {
        notified_version != current
    }
}

/// The target triple this binary was built for, matching the release asset
/// names produced by CI.
pub fn host_target() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "x86_64-pc-windows-msvc"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "aarch64-pc-windows-msvc"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    )))]
    {
        "unknown"
    }
}

/// Pick the release asset for this platform.
///
/// The name has to match exactly. A `contains` test picked up anything that
/// carried the target triple, a `.tar.gz` next to the binary included, and the
/// Go-era words were even weaker: any file with "windows" and "amd64" in it
/// would do.
///
/// The Rust releases name their files `PureLink-<tag>-<target>`, with `.exe` on
/// Windows. The Go-era `os`/`arch` names are still accepted, so an older release
/// stays installable.
pub fn asset_for_platform(assets: &[ReleaseAsset], tag: &str) -> Option<ReleaseAsset> {
    let exe = if cfg!(windows) { ".exe" } else { "" };
    let candidates = [
        format!("PureLink-{tag}-{}{exe}", host_target()),
        go_era_asset_name(tag),
    ];
    for name in candidates {
        if let Some(asset) = assets.iter().find(|asset| asset.name == name) {
            return Some(asset.clone());
        }
    }
    None
}

/// The name the Go build gave its own asset (`PureLink-v3.0.0-windows-amd64.exe`).
fn go_era_asset_name(tag: &str) -> String {
    let os = std::env::consts::OS;
    let goos = if os == "macos" { "darwin" } else { os };
    let goarch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    let exe = if cfg!(windows) { ".exe" } else { "" };
    format!("PureLink-{tag}-{goos}-{goarch}{exe}")
}

/// Compare two `v`-prefixed dotted versions the way the Go updater did.
///
/// Non-numeric segments count as zero, which keeps tags such as `v3.1.0-beta`
/// comparable with `v3.0.0`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let current = current.strip_prefix('v').unwrap_or(current);
    let latest = latest.strip_prefix('v').unwrap_or(latest);
    let current_parts: Vec<&str> = current.split('.').collect();
    let latest_parts: Vec<&str> = latest.split('.').collect();
    let max_len = current_parts.len().max(latest_parts.len());
    for index in 0..max_len {
        let left = current_parts
            .get(index)
            .and_then(|part| part.parse::<i64>().ok())
            .unwrap_or(0);
        let right = latest_parts
            .get(index)
            .and_then(|part| part.parse::<i64>().ok())
            .unwrap_or(0);
        if right > left {
            return true;
        }
        if left > right {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_file_written_by_another_process_is_picked_up() {
        let dir = TempDir::new();
        let engine = Engine::with_dir(&dir.0).expect("engine");
        engine.load().expect("load");
        // A parameter the bundled list does not know.
        assert_eq!(
            engine.clean("https://example.com/?mytoken=1").text,
            "https://example.com/?mytoken=1"
        );
        // Another process - `purelink rules update`, in practice - appends it.
        let mut rules: RuleConfig =
            serde_json::from_str(&std::fs::read_to_string(engine.rules_path()).expect("rules"))
                .expect("parsed");
        rules.blocklist.push("mytoken".to_string());
        std::fs::write(
            engine.rules_path(),
            serde_json::to_string_pretty(&rules).expect("json"),
        )
        .expect("write");
        // The daemon's quarter-second pass picks it up.
        assert!(engine.refresh_rules().expect("refreshed"));
        assert_eq!(
            engine.clean("https://example.com/?mytoken=1").text,
            "https://example.com/"
        );
        // Nothing has changed since, so there is nothing to do.
        assert!(!engine.refresh_rules().expect("refreshed"));
    }

    #[test]
    fn a_broken_rule_file_keeps_the_list_in_force() {
        let dir = TempDir::new();
        let engine = Engine::with_dir(&dir.0).expect("engine");
        engine.load().expect("load");
        // A list that came from a download, with a name the bundled one does not have.
        let mut rules = bundled_rules();
        rules.blocklist.push("mytoken".to_string());
        engine.set_rules(rules).expect("set rules");
        assert_eq!(
            engine.clean("https://example.com/?mytoken=1").text,
            "https://example.com/"
        );
        // Another process leaves the file half-written.
        std::fs::write(engine.rules_path(), "{\"blocklist\": [\"a\", ").expect("write");
        assert!(engine.refresh_rules().is_err());
        // The list in force is untouched: the name it strips still goes.
        assert_eq!(
            engine.clean("https://example.com/?mytoken=1").text,
            "https://example.com/"
        );
        // And the broken file is not read and parsed again on every pass.
        assert!(!engine.refresh_rules().expect("no change"));
    }

    #[test]
    fn a_broken_rule_file_falls_back_when_the_bundled_rules_are_in_force() {
        let dir = TempDir::new();
        let engine = Engine::with_dir(&dir.0).expect("engine");
        engine.load().expect("load");
        // Nothing has replaced the bundled list, so the fallback costs nothing.
        std::fs::write(engine.rules_path(), "not json").expect("write");
        assert!(engine.refresh_rules().is_err());
        assert_eq!(
            engine.clean("https://example.com/?utm_source=x").text,
            "https://example.com/"
        );
    }

    #[test]
    fn the_rule_refresh_is_due_seven_days_after_the_last_one() {
        const DAY: u64 = 24 * 60 * 60;
        let now = 1_800_000_000;
        // Never refreshed: due at once.
        assert!(rules_refresh_due(now, 0));
        assert_eq!(rules_refresh_in(now, 0), 0);
        // Eight days ago: due.
        assert!(rules_refresh_due(now, now - 8 * DAY));
        // An hour ago: not due, and the wait is what is left of the week.
        assert!(!rules_refresh_due(now, now - 3600));
        assert_eq!(
            rules_refresh_in(now, now - 3600),
            RULES_REFRESH_SECONDS - 3600
        );
        // Exactly seven days: due.
        assert!(rules_refresh_due(now, now - RULES_REFRESH_SECONDS));
        // A stamp slightly ahead - the clock was corrected by minutes - waits one
        // period and then refreshes, which is harmless.
        assert_eq!(rules_refresh_in(now, now + 3600), RULES_REFRESH_SECONDS);
        // A stamp more than a period ahead is a clock that was badly wrong: treated
        // as never refreshed, so the list is not frozen until real time catches up.
        assert_eq!(rules_refresh_in(now, now + 10 * DAY), 0);
        assert!(rules_refresh_due(now, now + 10 * DAY));
        // Before the epoch `unix_now` is zero, which means never: due at once. The
        // function only says "due" - the daemon's ticker is what keeps a stamp that
        // will not advance from becoming a request loop, by waiting an hour after a
        // refresh that did not move it.
        assert_eq!(rules_refresh_in(0, 0), 0);
    }
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as TEST_URL_SAFE;

    /// Scratch config directory that cleans itself up.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("purelink-test-{}", generate_uuid()));
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_engine() -> (TempDir, Engine) {
        let dir = TempDir::new();
        let engine = Engine::with_dir(dir.path()).expect("engine should be created");
        (dir, engine)
    }

    /// A hand-edited extra name reaches the matcher on the clean that reads it.
    ///
    /// `record_many` takes the file as its base so a `config set` beside a
    /// running daemon survives the next clean, and that read has to fold the
    /// names it brings in: otherwise the setting is loaded, the state says it is
    /// in force, and nothing is matched.
    #[test]
    fn a_hand_edited_extra_name_is_folded_by_the_clean_that_reads_it() {
        let (dir, engine) = test_engine();
        let path = dir.path().join(CONFIG_FILE_NAME);
        engine.load().expect("config loaded");
        fs::write(&path, r#"{"extra_blocklist": ["mytoken"]}"#).expect("config written");
        // This clean is the one that re-reads the file, because it records.
        assert_eq!(
            engine.clean("https://example.com/a?utm_source=x").text,
            "https://example.com/a"
        );
        assert_eq!(engine.config().extra_blocklist, vec!["mytoken".to_string()]);
        assert_eq!(
            engine.clean("https://example.com/a?mytoken=1").text,
            "https://example.com/a"
        );

        fs::write(&path, r#"{"extra_prefixes": ["aff_"]}"#).expect("config rewritten");
        assert_eq!(
            engine.clean("https://example.com/a?utm_source=x").text,
            "https://example.com/a"
        );
        assert_eq!(engine.config().extra_prefixes, vec!["aff_".to_string()]);
        assert_eq!(
            engine.clean("https://example.com/a?aff_id=7").text,
            "https://example.com/a"
        );
    }

    /// A hand edit of the settings file is noticed while the daemon runs.
    ///
    /// The daemon cleans from memory, so a host added to `ignore_list` used to
    /// take effect one link late: the first link copied after the edit was still
    /// cleaned and only the second was left alone.
    #[test]
    fn a_hand_edited_config_takes_effect_on_the_next_poll() {
        let (dir, engine) = test_engine();
        let path = dir.path().join(CONFIG_FILE_NAME);
        fs::write(&path, r#"{"ignore_list": ["localhost"]}"#).expect("config written");
        engine.load().expect("config loaded");
        // Nothing has moved since the load, so nothing is read again.
        assert!(!engine.refresh_config());
        assert_eq!(
            engine.clean("https://example.com/x?utm_source=a").text,
            "https://example.com/x"
        );

        fs::write(&path, r#"{"ignore_list": ["localhost", "example.com"]}"#)
            .expect("config rewritten");
        assert!(engine.refresh_config());
        assert_eq!(
            engine.clean("https://example.com/x?utm_source=a").text,
            "https://example.com/x?utm_source=a"
        );
        // And the change is read once, not on every poll after it.
        assert!(!engine.refresh_config());
    }

    // ----------------------------------------------------------------- error

    #[test]
    fn errors_describe_themselves() {
        assert_eq!(Error::Message("boom".to_string()).to_string(), "boom");
        assert_eq!(
            Error::Unsupported.to_string(),
            "this operation is not available on this target"
        );
        // The two variants that keep a real cause keep it, and the cause is
        // still reachable as one.
        let io = Error::from(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"));
        assert_eq!(io.to_string(), "i/o error: gone");
        assert!(std::error::Error::source(&io).is_some());
        let json = Error::from(serde_json::from_str::<JsonValue>("nope").expect_err("invalid"));
        assert!(json.to_string().starts_with("invalid json: "));
        assert!(std::error::Error::source(&json).is_some());
        // Context goes in front and keeps the text.
        assert_eq!(
            Error::Message("bad".to_string())
                .context("rules load")
                .to_string(),
            "rules load: bad"
        );
    }

    // ---------------------------------------------------------------- config

    #[test]
    fn bundled_rules_parse() {
        let rules = bundled_rules();
        assert_eq!(rules.version, 2);
        assert!(rules.blocklist.len() >= 60);
        assert!(rules.blocklist.contains(&"utm_source".to_string()));
        assert!(rules.blocklist.contains(&"igsh".to_string()));
        assert!(rules.prefixes.contains(&"utm_".to_string()));
        // The compiled copy and the accessor can never disagree.
        assert_eq!(default_blocklist(), rules.blocklist);
    }

    #[test]
    fn default_config_enables_the_documented_defaults() {
        let config = Config::default();
        assert!(config.cloud_boost);
        assert!(config.youtube_shorts);
        assert!(config.sound);
        assert!(config.enable_clipboard_commands);
        assert!(!config.unshorten);
        assert!(!config.wsl_mode);
        assert_eq!(config.total_cleaned, 0);
        assert!(config.history.is_empty());
        assert_eq!(config.ignore_list, vec!["localhost", "127.0.0.1"]);
        assert!(config.skipped_version.is_empty());
    }

    #[test]
    fn missing_config_keys_keep_their_defaults() {
        let (dir, engine) = test_engine();
        fs::write(
            dir.path().join(CONFIG_FILE_NAME),
            r#"{"unshorten": true, "total_cleaned": 4}"#,
        )
        .expect("config written");
        engine.load().expect("load");

        let config = engine.config();
        assert!(config.unshorten);
        assert_eq!(config.total_cleaned, 4);
        // Keys absent from the file must not be reset to false.
        assert!(config.cloud_boost);
        assert!(config.youtube_shorts);
        assert!(config.sound);
        assert!(config.enable_clipboard_commands);
    }

    #[test]
    fn an_edit_made_beside_a_running_daemon_survives() {
        let (dir, engine) = test_engine();
        engine
            .mutate_config(|config| config.sound = true)
            .expect("saved");
        let path = dir.path().join(CONFIG_FILE_NAME);

        // Another process writes the file - `purelink config set` does exactly
        // this - so the engine's copy is now stale.
        fs::write(&path, r#"{"sound": false, "cloud_boost": false}"#).expect("written");

        // A clean records into the same file; the edit must not be reverted.
        engine.clean("https://example.com/a?utm_source=x");
        let on_disk = parse_config(&fs::read_to_string(&path).expect("read")).expect("parsed");
        assert!(!on_disk.sound, "the external edit was reverted");
        assert!(!on_disk.cloud_boost, "the external edit was reverted");
        assert_eq!(on_disk.total_cleaned, 1);
        assert_eq!(on_disk.history, vec!["https://example.com/a".to_string()]);

        // And the in-memory copy took the file's values, so the next read agrees.
        assert!(!engine.config().sound);
    }

    #[test]
    fn config_round_trips_through_disk() {
        let (dir, engine) = test_engine();
        engine
            .mutate_config(|config| {
                config.unshorten = true;
                config.wsl_mode = true;
                config.history = vec!["https://a.example".to_string()];
            })
            .expect("saved");

        let reloaded = Engine::with_dir(dir.path()).expect("engine");
        reloaded.load().expect("load");
        let config = reloaded.config();
        assert!(config.unshorten);
        assert!(config.wsl_mode);
        assert_eq!(config.history, vec!["https://a.example".to_string()]);
    }

    #[test]
    fn malformed_config_keeps_defaults() {
        let (dir, engine) = test_engine();
        fs::write(dir.path().join(CONFIG_FILE_NAME), "{not json").expect("written");
        // The load reports the problem instead of swallowing it, and the user's
        // file is kept next to the config rather than overwritten.
        assert!(engine.load().is_err());
        assert!(engine.config().cloud_boost);
        assert!(dir.path().join("purelink_config.json.invalid").exists());
        assert!(!dir.path().join(CONFIG_FILE_NAME).exists());
        // The next start is clean: nothing left to complain about.
        engine.load().expect("second load");
    }

    #[test]
    fn first_load_creates_the_rules_file() {
        let (dir, engine) = test_engine();
        engine.load().expect("load");
        assert!(dir.path().join(RULES_FILE_NAME).exists());
        assert_eq!(engine.rules(), default_blocklist());
    }

    #[test]
    fn rules_are_read_from_disk() {
        let (dir, engine) = test_engine();
        fs::write(
            dir.path().join(RULES_FILE_NAME),
            r#"{"blocklist": ["tracking"]}"#,
        )
        .expect("written");
        engine.load().expect("load");
        assert_eq!(engine.rules(), vec!["tracking".to_string()]);
    }

    #[test]
    fn broken_rules_fall_back_to_defaults() {
        let (dir, engine) = test_engine();
        fs::write(dir.path().join(RULES_FILE_NAME), "nonsense").expect("written");
        assert!(engine.load().is_err());
        assert_eq!(engine.rules(), default_blocklist());
    }

    #[test]
    fn set_rules_persists_and_updates_memory() {
        let (dir, engine) = test_engine();
        engine
            .set_rules(RuleConfig {
                version: 7,
                blocklist: vec!["alpha".to_string()],
                prefixes: vec!["beta_".to_string()],
            })
            .expect("rules saved");
        assert_eq!(engine.rules(), vec!["alpha".to_string()]);
        assert_eq!(engine.rule_prefixes(), vec!["beta_".to_string()]);
        assert_eq!(engine.rules_version(), 7);
        let written = fs::read_to_string(dir.path().join(RULES_FILE_NAME)).expect("read");
        assert!(written.contains("alpha"));
    }

    #[test]
    fn downloaded_rules_must_not_be_older() {
        let older = r#"{"version": 1, "blocklist": ["a"]}"#;
        assert!(accept_downloaded_rules(2, older).is_err());

        let same = r#"{"version": 2, "blocklist": ["a"]}"#;
        assert!(accept_downloaded_rules(2, same).is_ok());

        let newer = r#"{"version": 3, "blocklist": ["a"], "prefixes": ["x_"]}"#;
        let accepted = accept_downloaded_rules(2, newer).expect("newer rules accepted");
        assert_eq!(accepted.version, 3);
        assert_eq!(accepted.prefixes, vec!["x_".to_string()]);
    }

    #[test]
    fn broken_downloads_are_rejected() {
        assert!(accept_downloaded_rules(2, "not json at all").is_err());
        assert!(accept_downloaded_rules(2, r#"{"version": 3}"#).is_err());
        assert!(accept_downloaded_rules(2, r#"{"version": 3, "blocklist": []}"#).is_err());
    }

    #[test]
    fn the_clipboard_toggle_gates_smart_commands() {
        let (_dir, engine) = test_engine();
        assert!(engine.config().enable_clipboard_commands);

        // On: the clipboard watcher and `purelink clean` both call clean().
        assert_eq!(
            engine.clean("!wa +20 109 824 5058").kind,
            CleanKind::SmartCommand
        );
        assert_eq!(engine.clean("!uuid").kind, CleanKind::SmartCommand);
        assert_eq!(engine.clean("!upper hello").text, "HELLO");

        engine
            .mutate_config(|config| config.enable_clipboard_commands = false)
            .expect("config saved");

        // Off: nothing is rewritten on either path.
        assert_eq!(
            engine.clean("!wa +20 109 824 5058").text,
            "!wa +20 109 824 5058"
        );
        assert_eq!(engine.clean("!uuid").text, "!uuid");
        assert_eq!(engine.clean("!upper hello").text, "!upper hello");
        assert_ne!(engine.clean("!uuid").kind, CleanKind::SmartCommand);

        // `purelink command` is an explicit request, so it keeps working.
        assert!(engine.handle_command("!uuid").is_some());
    }

    #[test]
    fn text_transforms_match_the_android_app() {
        let (_dir, engine) = test_engine();
        let run = |text: &str| engine.clean(text).text;

        assert_eq!(run("!upper hello world"), "HELLO WORLD");
        assert_eq!(run("!lower HeLLo"), "hello");
        assert_eq!(run("!capitalize hello wide world"), "Hello Wide World");
        assert_eq!(run("!reverse abc"), "cba");
        assert_eq!(run("!trim   spaced   out  "), "spaced out");
        // With nothing to transform the entry is left alone.
        assert_eq!(run("!upper"), "!upper");
    }

    #[test]
    fn explain_reports_what_changed() {
        let (_dir, engine) = test_engine();
        let (result, notes) = engine.clean_explained(
            "https://www.google.com/url?q=https%3A%2F%2Fexample.com%2Fp%3Futm_source%3Dx%26id%3D7",
        );
        assert_eq!(result.text, "https://example.com/p?id=7");
        assert!(notes.iter().any(|note| note.contains("unwrapped redirect")));
        assert!(notes
            .iter()
            .any(|note| note.contains("removed parameter utm_source")));

        let (_, quiet) = engine.clean_explained("https://example.com/plain");
        assert!(quiet.is_empty());
    }

    #[test]
    fn tracking_path_segments_are_dropped() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine
                .clean("https://www.amazon.com/dp/B08N5WRWNW/ref=sr_1_1?keywords=x")
                .text,
            "https://www.amazon.com/dp/B08N5WRWNW?keywords=x"
        );
        assert_eq!(
            engine
                .clean("https://www.amazon.com/gp/product/B08/ref_=abc")
                .text,
            "https://www.amazon.com/gp/product/B08"
        );
        // A real segment that merely starts with the same letters is kept.
        assert_eq!(
            engine.clean("https://example.com/reference/page").text,
            "https://example.com/reference/page"
        );
    }

    #[test]
    fn the_user_can_add_their_own_parameters() {
        let (_dir, engine) = test_engine();
        engine
            .mutate_config(|config| {
                config.extra_blocklist = vec!["MyToken".to_string()];
                config.extra_prefixes = vec!["mc_".to_string()];
            })
            .expect("config saved");

        let result = engine.clean("https://example.com/p?mytoken=abc&mc_cid=1&keep=2");
        assert_eq!(result.text, "https://example.com/p?keep=2");

        // The folded set is rebuilt when the settings are written, so a name
        // added later is honoured straight away.
        engine
            .mutate_config(|config| config.extra_blocklist.push("Later".to_string()))
            .expect("config saved");
        assert_eq!(
            engine
                .clean("https://example.com/p?later=1&mytoken=2&keep=3")
                .text,
            "https://example.com/p?keep=3"
        );
    }

    #[test]
    fn fragments_holding_pairs_are_cleaned() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine.clean("https://example.com/a#utm_source=x&id=7").text,
            "https://example.com/a#id=7"
        );
        assert_eq!(
            engine.clean("https://example.com/a#fbclid=1&gclid=2").text,
            "https://example.com/a"
        );
        // A query written after the hash carries its `?` marker, which is not
        // part of the first parameter name.
        assert_eq!(
            engine.clean("https://example.com/a#?utm_source=x").text,
            "https://example.com/a"
        );
        assert_eq!(
            engine
                .clean("https://example.com/a#?utm_source=x&id=7")
                .text,
            "https://example.com/a#?id=7"
        );
        assert_eq!(
            engine
                .clean("https://example.com/a#?utm_source=x&utm_medium=y")
                .text,
            "https://example.com/a"
        );
        // A parameter that is not tracking keeps the fragment as it was.
        assert_eq!(
            engine.clean("https://example.com/a#?id=7&page=2").text,
            "https://example.com/a#?id=7&page=2"
        );
        // Plain anchors and hash routes are never rewritten.
        assert_eq!(
            engine.clean("https://example.com/a#section").text,
            "https://example.com/a#section"
        );
        assert_eq!(
            engine
                .clean("https://example.com/#/inbox?utm_source=x")
                .text,
            "https://example.com/#/inbox?utm_source=x"
        );
    }

    #[test]
    fn redirect_wrappers_are_unwrapped_and_cleaned() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine.clean(
                "https://www.google.com/url?q=https://example.com/p%3Futm_source%3Dnews%26id%3D7&sa=D"
            ).text,
            "https://example.com/p?id=7"
        );
        assert_eq!(
            engine
                .clean("https://l.facebook.com/l.php?u=https%3A%2F%2Fexample.com%2Fa%3Ffbclid%3Dx")
                .text,
            "https://example.com/a"
        );
        assert_eq!(
            engine
                .clean("https://out.reddit.com/r?url=https%3A%2F%2Fexample.com%2Fb")
                .text,
            "https://example.com/b"
        );
        // A search page is not a wrapper.
        assert_eq!(
            engine.clean("https://www.google.com/search?q=rust").text,
            "https://www.google.com/search?q=rust"
        );
        // A wrapper around something that is not a web address stays put.
        assert!(engine
            .clean("https://out.reddit.com/t3?url=javascript%3Aalert(1)")
            .text
            .starts_with("https://out.reddit.com/"));
    }

    #[test]
    fn a_url_with_nothing_to_remove_is_returned_verbatim() {
        let (_dir, engine) = test_engine();
        let input = "https://example.com/a%20b?z=1&a=2";
        assert_eq!(engine.clean(input).text, input);
        let kept_order = engine
            .clean("https://example.com/p?z=1&utm_source=x&a=2")
            .text;
        assert_eq!(kept_order, "https://example.com/p?z=1&a=2");
    }

    #[test]
    fn parameter_names_match_regardless_of_case() {
        let (_dir, engine) = test_engine();
        let result = engine.clean("https://example.com/p?UTM_Source=news&Fbclid=abc&Keep=1");
        assert!(result.text.contains("Keep=1"));
        assert!(!result.text.to_lowercase().contains("utm_source"));
        assert!(!result.text.to_lowercase().contains("fbclid"));
    }

    #[test]
    fn prefixes_are_stripped_alongside_exact_names() {
        let (_dir, engine) = test_engine();
        engine
            .set_rules(RuleConfig {
                version: 3,
                blocklist: vec!["fbclid".to_string()],
                prefixes: vec!["utm_".to_string()],
            })
            .expect("rules saved");

        let result =
            engine.clean("https://example.com/p?utm_source=news&utm_id=42&fbclid=abc&keep=1");
        assert_eq!(result.text, "https://example.com/p?keep=1");

        // A prefix must not swallow an unrelated parameter. The cleaner keeps
        // its own parameter order, so only membership is asserted here.
        let untouched = engine.clean("https://example.com/p?utmfree=1&keep=1");
        assert!(untouched.text.contains("utmfree=1"));
        assert!(untouched.text.contains("keep=1"));
    }

    // -------------------------------------------------------------- cleaning

    #[test]
    fn empty_input_is_returned_untouched() {
        let (_dir, engine) = test_engine();
        let result = engine.clean("   ");
        assert_eq!(result.text, "   ");
        assert_eq!(result.kind, CleanKind::Empty);
        assert!(!result.changed("   "));
    }

    #[test]
    fn plain_text_is_returned_untouched() {
        let (_dir, engine) = test_engine();
        let result = engine.clean("just some words");
        assert_eq!(result.text, "just some words");
        assert_eq!(result.kind, CleanKind::Unchanged);
    }

    #[test]
    fn strips_tracking_parameters() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine
                .clean("https://example.com/article?utm_source=news&utm_medium=email&id=7")
                .text,
            "https://example.com/article?id=7"
        );
    }

    #[test]
    fn strips_every_parameter_when_none_remain() {
        let (_dir, engine) = test_engine();
        // The input has a "/" path, so the slash survives, exactly like Go.
        assert_eq!(
            engine
                .clean("https://example.com/?fbclid=abc&gclid=def")
                .text,
            "https://example.com/"
        );
    }

    #[test]
    fn keeps_fragments() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine
                .clean("https://example.com/page?si=123#section-2")
                .text,
            "https://example.com/page#section-2"
        );
    }

    #[test]
    fn keeps_query_parameters_in_their_original_order() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine
                .clean("https://example.com/?z=1&utm_source=x&a=2")
                .text,
            "https://example.com/?z=1&a=2"
        );
    }

    #[test]
    fn keeps_duplicate_keys_in_order() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine.clean("https://example.com/?tag=b&tag=a").text,
            "https://example.com/?tag=b&tag=a"
        );
    }

    #[test]
    fn the_ignore_list_matches_ports_and_ipv6() {
        let (_dir, engine) = test_engine();
        engine
            .mutate_config(|config| {
                config.ignore_list.push("localhost:3000".to_string());
                config.ignore_list.push("[::1]".to_string());
                config.ignore_list.push("corp.internal".to_string());
            })
            .expect("saved");
        // A port in the entry is not part of the host name.
        let port_entry = "http://localhost:3000/admin?utm_source=x";
        assert_eq!(engine.clean(port_entry).text, port_entry);
        // A bracketed IPv6 host matches, with or without a port.
        let v6 = "http://[::1]/admin?utm_source=x";
        assert_eq!(engine.clean(v6).text, v6);
        let v6_port = "http://[::1]:8080/admin?utm_source=x";
        assert_eq!(engine.clean(v6_port).text, v6_port);
        // A plain domain entry still matches itself and its subdomains.
        let plain = "https://corp.internal/x?utm_source=y";
        assert_eq!(engine.clean(plain).text, plain);
    }

    #[test]
    fn ignore_list_returns_the_original_input() {
        let (_dir, engine) = test_engine();
        let input = "http://localhost:8080/path?utm_source=x";
        let result = engine.clean(input);
        assert_eq!(result.text, input);
        assert!(!result.changed(input));
    }

    #[test]
    fn ignore_list_matches_custom_entries() {
        let (_dir, engine) = test_engine();
        engine
            .mutate_config(|config| config.ignore_list.push("corp.internal".to_string()))
            .expect("saved");
        let input = "https://corp.internal/wiki?utm_campaign=q4";
        assert_eq!(engine.clean(input).text, input);
        // A name that merely contains the entry is a different site.
        let lookalike = "https://notcorp.internal/wiki?utm_campaign=q4";
        assert_eq!(
            engine.clean(lookalike).text,
            "https://notcorp.internal/wiki"
        );
        // A real subdomain of an ignored domain is still ignored.
        let subdomain = "https://wiki.corp.internal/x?utm_campaign=q4";
        assert_eq!(engine.clean(subdomain).text, subdomain);
    }

    #[test]
    fn empty_ignore_entries_never_match() {
        let (_dir, engine) = test_engine();
        engine
            .mutate_config(|config| config.ignore_list = vec![String::new()])
            .expect("saved");
        assert_eq!(
            engine.clean("https://example.com/?utm_source=x").text,
            "https://example.com/"
        );
    }

    #[test]
    fn bare_host_keeps_go_style_output() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine.clean("https://example.com?utm_source=x").text,
            "https://example.com"
        );
    }

    #[test]
    fn youtube_shorts_become_watch_links() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine
                .clean("https://www.youtube.com/shorts/dQw4w9WgXcQ?si=track")
                .text,
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
    }

    #[test]
    fn youtube_shorts_can_be_disabled() {
        let (_dir, engine) = test_engine();
        engine
            .mutate_config(|config| config.youtube_shorts = false)
            .expect("saved");
        assert_eq!(
            engine
                .clean("https://www.youtube.com/shorts/dQw4w9WgXcQ?si=track")
                .text,
            "https://www.youtube.com/shorts/dQw4w9WgXcQ"
        );
    }

    #[test]
    fn dropbox_links_get_direct_download_flag() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine
                .clean("https://www.dropbox.com/s/abc/report.pdf?dl=0")
                .text,
            "https://www.dropbox.com/s/abc/report.pdf?dl=1"
        );
        // The share-link shape Dropbox has used by default for years, with its
        // token: a file and a folder.
        assert_eq!(
            engine
                .clean("https://www.dropbox.com/scl/fi/x/y.pdf?rlkey=k&dl=0")
                .text,
            "https://www.dropbox.com/scl/fi/x/y.pdf?rlkey=k&dl=1"
        );
        assert_eq!(
            engine
                .clean("https://www.dropbox.com/scl/fo/abc/DEF?rlkey=k&dl=0")
                .text,
            "https://www.dropbox.com/scl/fo/abc/DEF?rlkey=k&dl=1"
        );
    }

    #[test]
    fn google_drive_view_links_become_direct_downloads() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine
                .clean("https://drive.google.com/file/d/FILEID/view?usp=sharing")
                .text,
            "https://drive.google.com/uc?usp=sharing&export=download&id=FILEID"
        );
    }

    #[test]
    fn cloud_boost_can_be_disabled() {
        let (_dir, engine) = test_engine();
        engine
            .mutate_config(|config| config.cloud_boost = false)
            .expect("saved");
        assert_eq!(
            engine
                .clean("https://www.dropbox.com/s/abc/report.pdf")
                .text,
            "https://www.dropbox.com/s/abc/report.pdf"
        );
    }

    #[test]
    fn cleaning_updates_history_and_the_counter() {
        let (_dir, engine) = test_engine();
        engine.clean("https://example.com/one?utm_source=x");
        let config = engine.config();
        assert_eq!(config.total_cleaned, 1);
        assert_eq!(config.history, vec!["https://example.com/one".to_string()]);
    }

    #[test]
    fn unchanged_input_does_not_touch_the_history() {
        let (_dir, engine) = test_engine();
        engine.clean("https://example.com/clean");
        let config = engine.config();
        assert_eq!(config.total_cleaned, 0);
        assert!(config.history.is_empty());
    }

    #[test]
    fn only_cleaned_links_are_recorded_however_they_arrive() {
        let (_dir, engine) = test_engine();
        let lines: Vec<String> = [
            "https://example.com/a?utm_source=x",
            "!upper hello",
            r"C:\Users\ahmed\file.txt",
            "hello",
            "https://example.com/b#?utm_medium=y",
        ]
        .iter()
        .map(|line| line.to_string())
        .collect();
        engine.clean_batch(&lines);

        // The batch and a single run agree: two links were cleaned, the smart
        // command and the Windows path were not recorded as links.
        let config = engine.config();
        assert_eq!(config.total_cleaned, 2);
        assert_eq!(
            config.history,
            vec![
                "https://example.com/b".to_string(),
                "https://example.com/a".to_string()
            ]
        );

        engine.clean("!upper hello");
        engine.clean(r"C:\Users\ahmed\file.txt");
        assert_eq!(engine.config().total_cleaned, 2);
    }

    #[test]
    fn a_wrapped_link_renders_like_the_direct_one() {
        let (_dir, engine) = test_engine();
        // Both forms lose the trailing slash the url crate adds for an empty
        // path; the wrapper used to keep it, because the emptiness was decided
        // from the wrapper's own text.
        assert_eq!(
            engine.clean("https://example.com?utm_source=x").text,
            "https://example.com"
        );
        assert_eq!(
            engine
                .clean("https://www.google.com/url?q=https%3A%2F%2Fexample.com%3Futm_source%3Dx")
                .text,
            "https://example.com"
        );
        assert_eq!(
            engine
                .clean(
                    "https://www.google.com/url?q=https%3A%2F%2Fexample.com%2Fa%3Futm_source%3Dx"
                )
                .text,
            "https://example.com/a"
        );
    }

    #[test]
    fn cloud_boost_leaves_a_non_share_dropbox_link_alone() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine
                .clean("https://www.dropbox.com/s/abc/report.pdf?dl=0")
                .text,
            "https://www.dropbox.com/s/abc/report.pdf?dl=1"
        );
        assert_eq!(
            engine
                .clean("https://www.dropbox.com/sh/abc/report.pdf")
                .text,
            "https://www.dropbox.com/sh/abc/report.pdf?dl=1"
        );
        assert_eq!(
            engine
                .clean("https://www.dropbox.com/scl/fi/x/y.pdf?rlkey=k")
                .text,
            "https://www.dropbox.com/scl/fi/x/y.pdf?rlkey=k&dl=1"
        );
        // A marketing page is not a share and gets no download flag.
        assert_eq!(
            engine
                .clean("https://www.dropbox.com/business/pricing")
                .text,
            "https://www.dropbox.com/business/pricing"
        );
        assert_eq!(
            engine.clean("https://www.dropbox.com/").text,
            "https://www.dropbox.com/"
        );
    }

    #[test]
    fn the_scheme_is_matched_without_regard_to_case() {
        let (_dir, engine) = test_engine();
        // A plain link, a Shorts link and a redirect wrapper, each in the
        // shapes a browser or a chat client may hand over.
        assert_eq!(
            engine.clean("HTTPS://example.com/a?utm_source=x").text,
            "https://example.com/a"
        );
        assert_eq!(
            engine.clean("Http://example.com/a?utm_source=x").text,
            "http://example.com/a"
        );
        assert_eq!(
            engine
                .clean("HTTPS://WWW.YOUTUBE.COM/shorts/dQw4w9WgXcQ?si=track")
                .text,
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
        assert_eq!(
            engine
                .clean(
                    "HTTPS://WWW.GOOGLE.COM/url?q=https%3A%2F%2Fexample.com%2Fa%3Futm_source%3Dx"
                )
                .text,
            "https://example.com/a"
        );
        // Mixed case is still not a link when the word is not the scheme.
        assert_eq!(engine.clean("Http something").text, "Http something");
    }

    #[test]
    fn short_link_and_wrapper_checks_use_the_same_host_boundary() {
        // The dot is the boundary: a lookalike host is not the real one.
        assert!(is_short_link("https://bit.ly/abc"));
        assert!(is_short_link("https://www.bit.ly/abc"));
        assert!(!is_short_link("https://bit.ly.evil.test/abc"));
        assert!(!is_short_link("https://notbit.ly/abc"));
        assert!(!is_short_link("https://example.com/bit.ly"));
        // A host with a port is still that host, in both checks.
        assert!(is_short_link("https://bit.ly:8080/abc"));
        assert_eq!(
            unwrap_redirect(
                &Url::parse("https://www.google.com:443/url?q=https://example.com").unwrap()
            ),
            // The target as it was written, not as a parsed URL: an empty path
            // stays empty so the cleaned link does not grow a slash.
            Some("https://example.com".to_string())
        );
        assert_eq!(
            unwrap_redirect(
                &Url::parse("https://google.com.evil.test/url?q=https://example.com").unwrap()
            ),
            None
        );
    }

    #[test]
    fn history_is_deduplicated_and_capped() {
        let (_dir, engine) = test_engine();
        for index in 0..7 {
            engine.clean(&format!("https://example.com/p{index}?utm_source=x"));
        }
        engine.clean("https://example.com/p3?utm_source=x");

        let history = engine.config().history;
        assert_eq!(history.len(), HISTORY_LIMIT);
        assert_eq!(history[0], "https://example.com/p3");
        assert_eq!(
            history.iter().filter(|item| **item == history[0]).count(),
            1
        );
    }

    // ----------------------------------------------------------------- paths

    #[test]
    fn windows_paths_are_detected() {
        assert!(is_windows_path(r"C:\Users\ahmed"));
        assert!(is_windows_path("C:/Users/ahmed"));
        assert!(is_windows_path(r"\\server\share\file"));
        assert!(!is_windows_path("https://example.com"));
        assert!(!is_windows_path("a"));
        // A drive letter alone is a sentence, not a location.
        assert!(!is_windows_path("A: text"));
        assert!(!is_windows_path("Note: something"));
        assert!(!is_windows_path("C:"));
    }

    #[test]
    fn windows_paths_are_normalised() {
        let (_dir, engine) = test_engine();
        let result = engine.clean(r#"C:\Users\ahmed\file.txt"#);
        assert_eq!(result.text, "C:/Users/ahmed/file.txt");
        assert_eq!(result.kind, CleanKind::WindowsPath);
    }

    #[test]
    fn wsl_mode_maps_the_drive() {
        let (_dir, engine) = test_engine();
        engine
            .mutate_config(|config| config.wsl_mode = true)
            .expect("saved");
        assert_eq!(engine.clean(r"C:\Projects\app").text, "/mnt/c/Projects/app");
    }

    #[test]
    fn paths_with_spaces_are_quoted() {
        assert_eq!(
            process_path(r#""C:\My Files\a.txt""#, false),
            "\"C:/My Files/a.txt\""
        );
    }

    #[test]
    fn convert_to_wsl_handles_edge_cases() {
        assert_eq!(convert_to_wsl(r"D:\data"), "/mnt/d/data");
        assert_eq!(convert_to_wsl("D:data"), "/mnt/d/data");
        assert_eq!(convert_to_wsl(r"relative\path"), "relative/path");
        assert_eq!(convert_to_wsl(""), "");
        // Quotes of either kind come off in one pass, the same way for the WSL
        // conversion and for a cleaned path.
        assert_eq!(convert_to_wsl(r#""D:\data""#), "/mnt/d/data");
        assert_eq!(convert_to_wsl("'D:\\data'"), "/mnt/d/data");
        assert_eq!(
            process_path(r#"'"C:\My Files\a.txt"'"#, false),
            "\"C:/My Files/a.txt\""
        );
    }

    // -------------------------------------------------------- smart commands

    #[test]
    fn whatsapp_command_builds_a_link() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine.clean("!wa +20 109 824 5058").text,
            "https://wa.me/201098245058"
        );
        assert_eq!(
            engine.clean("!whatsapp 201098245058").text,
            "https://wa.me/201098245058"
        );
    }

    #[test]
    fn whatsapp_command_rejects_bad_numbers() {
        let (_dir, engine) = test_engine();
        assert_eq!(engine.clean("!wa 123").text, "!wa 123");
        assert!(whatsapp_link("123").is_err());
        assert!(whatsapp_link("1234567890123456789").is_err());
        assert_eq!(
            whatsapp_link("+1 (555) 010-9999").unwrap(),
            "https://wa.me/15550109999"
        );
    }

    #[test]
    fn telegram_command_builds_a_link() {
        let (_dir, engine) = test_engine();
        assert_eq!(
            engine.clean("!tg ahmed_the_best").text,
            "https://t.me/ahmed_the_best"
        );
        assert_eq!(engine.clean("!telegram @ahmed").text, "https://t.me/ahmed");
    }

    #[test]
    fn telegram_command_rejects_bad_usernames() {
        let (_dir, engine) = test_engine();
        assert_eq!(engine.clean("!tg abc").text, "!tg abc");
        assert!(telegram_link("abc").is_err());
        assert!(telegram_link("bad name").is_err());
        assert!(telegram_link("bad-name").is_err());
        assert!(telegram_link("a").is_err());
    }

    #[test]
    fn base64_commands_round_trip() {
        let (_dir, engine) = test_engine();
        assert_eq!(engine.clean("!b64e hello world").text, "aGVsbG8gd29ybGQ=");
        assert_eq!(engine.clean("!b64d aGVsbG8gd29ybGQ=").text, "hello world");
        assert_eq!(engine.clean("!base64encode hi").text, encode_base64("hi"));
        assert_eq!(engine.clean("!b64d not-base64!").text, "!b64d not-base64!");
    }

    #[test]
    fn uuid_command_returns_a_v4_uuid() {
        let (_dir, engine) = test_engine();
        let uuid = engine.clean("!uuid").text;
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid.as_bytes()[14], b'4');
        assert_eq!(uuid.as_bytes()[8], b'-');
        assert_eq!(engine.clean("!uuid").kind, CleanKind::SmartCommand);
    }

    #[test]
    fn commands_can_be_switched_off() {
        let (_dir, engine) = test_engine();
        engine
            .mutate_config(|config| config.enable_clipboard_commands = false)
            .expect("saved");
        assert_eq!(engine.clean("!uuid").text, "!uuid");
    }

    #[test]
    fn unknown_commands_fall_through() {
        let (_dir, engine) = test_engine();
        assert_eq!(engine.clean("!nope value").text, "!nope value");
        assert!(engine.handle_command("!nope").is_none());
        assert!(engine.handle_command("plain").is_none());
        assert!(engine.handle_command("").is_none());
    }

    #[test]
    fn commands_without_arguments_are_ignored() {
        let (_dir, engine) = test_engine();
        assert_eq!(engine.clean("!wa").text, "!wa");
        assert_eq!(engine.clean("!b64e").text, "!b64e");
    }

    // ------------------------------------------------------- developer tools

    #[test]
    fn base64_helpers_handle_unicode() {
        let encoded = encode_base64("مرحبا");
        assert_eq!(decode_base64(&encoded).unwrap(), "مرحبا");
        assert!(decode_base64("@@@").is_err());
    }

    #[test]
    fn url_encoding_matches_go() {
        assert_eq!(url_encode("a b~c*d"), "a+b~c%2Ad");
        assert_eq!(url_decode("a+b%2Ac").unwrap(), "a b*c");
        assert!(url_decode("%zz").is_err());
        assert!(url_decode("%4").is_err());
    }

    #[test]
    fn json_is_pretty_printed_with_sorted_keys() {
        let formatted = format_json(r#"{"b":1,"a":{"d":2,"c":[3,{"z":0,"y":1}]}}"#).unwrap();
        assert_eq!(
            formatted,
            "{\n  \"a\": {\n    \"c\": [\n      3,\n      {\n        \"y\": 1,\n        \"z\": 0\n      }\n    ],\n    \"d\": 2\n  },\n  \"b\": 1\n}"
        );
        assert!(format_json("nope").is_err());
    }

    #[test]
    fn unix_timestamp_is_numeric() {
        let stamp = unix_timestamp();
        assert!(stamp.parse::<u64>().is_ok());
        assert!(stamp.len() >= 10);
    }

    #[test]
    fn jwt_payload_is_decoded_and_sorted() {
        let payload = TEST_URL_SAFE.encode(r#"{"sub":"1","name":"Ahmed"}"#);
        let token = format!("header.{payload}.signature");
        let decoded = decode_jwt_payload(&token).unwrap();
        assert_eq!(decoded, "{\n  \"name\": \"Ahmed\",\n  \"sub\": \"1\"\n}");
        assert!(decode_jwt_payload("nodots").is_err());
        assert!(decode_jwt_payload("a.!!!.c").is_err());
    }

    // -------------------------------------------------------------- updater

    #[test]
    fn version_comparison_follows_the_go_rules() {
        assert!(is_newer_version("v3.0.0", "v3.0.1"));
        assert!(is_newer_version("v2.9.9", "v3.0.0"));
        assert!(is_newer_version("v3.0.0", "v3.0.0.1"));
        assert!(!is_newer_version("v3.0.0", "v3.0.0"));
        assert!(!is_newer_version("v3.1.0", "v3.0.9"));
        assert!(!is_newer_version("v3.0.0", "v3.0.0-beta"));
    }

    #[test]
    fn update_announcement_is_silent_on_a_first_install() {
        assert!(!should_announce_update("", false, "v4.0.0"));
        assert!(should_announce_update("", true, "v4.0.0"));
        assert!(should_announce_update("v3.0.0", true, "v4.0.0"));
        assert!(!should_announce_update("v4.0.0", true, "v4.0.0"));
    }

    #[test]
    fn release_asset_matching_is_exact() {
        let tag = "v9.9.9";
        let binary = format!("PureLink-{tag}-{}", host_target());
        let assets = vec![
            ReleaseAsset {
                name: format!("PureLink-{tag}-windows-amd64.exe"),
                browser_download_url: "windows".to_string(),
            },
            ReleaseAsset {
                name: binary.clone(),
                browser_download_url: "host".to_string(),
            },
        ];
        assert_eq!(
            asset_for_platform(&assets, tag).map(|asset| asset.browser_download_url),
            Some("host".to_string())
        );
        // The checksum beside it is not the binary.
        let with_checksum = vec![
            ReleaseAsset {
                name: format!("{binary}.sha256"),
                browser_download_url: "checksum".to_string(),
            },
            ReleaseAsset {
                name: binary.clone(),
                browser_download_url: "binary".to_string(),
            },
        ];
        assert_eq!(
            asset_for_platform(&with_checksum, tag).map(|asset| asset.browser_download_url),
            Some("binary".to_string())
        );
        // A name that only contains the triple is not the binary either.
        let decoy = vec![ReleaseAsset {
            name: format!("{binary}.tar.gz"),
            browser_download_url: "decoy".to_string(),
        }];
        assert!(asset_for_platform(&decoy, tag).is_none());
        assert!(asset_for_platform(&[], tag).is_none());
    }

    #[test]
    fn checksum_files_are_found_next_to_their_binary() {
        let binary = format!("PureLink-v9.9.9-{}", host_target());
        let assets = vec![
            ReleaseAsset {
                name: "PureLink-v9.9.9-windows-amd64.exe".to_string(),
                browser_download_url: "legacy".to_string(),
            },
            ReleaseAsset {
                name: format!("{binary}.sha256"),
                browser_download_url: "checksum".to_string(),
            },
        ];
        assert_eq!(
            checksum_url_for(&assets, &binary),
            Some("checksum".to_string())
        );
        // The v4.0.0 Go-era aliases ship without a checksum of their own, and
        // that has to be an answer, not a failure.
        assert_eq!(
            checksum_url_for(&assets, "PureLink-v9.9.9-windows-amd64.exe"),
            None
        );
    }

    #[test]
    fn checksum_parsing_reads_a_sha256sum_line() {
        let line =
            "47A5E98DBA4DD3DF68E9D721714E94D81883ECC50845BD619007E0FF4E58AFBF  PureLink.exe\n";
        assert_eq!(
            parse_checksum(line).as_deref(),
            Some("47a5e98dba4dd3df68e9d721714e94d81883ecc50845bd619007e0ff4e58afbf")
        );
        assert_eq!(parse_checksum("deadbeef  short.txt\n"), None);
        assert_eq!(parse_checksum(""), None);
    }

    #[test]
    fn a_download_has_to_be_an_executable() {
        assert!(looks_like_executable(b"MZ\x90\x00"));
        assert!(looks_like_executable(b"\x7fELF\x02\x01"));
        assert!(looks_like_executable(&[0xcf, 0xfa, 0xed, 0xfe, 0x00, 0x00]));
        assert!(!looks_like_executable(b"<!DOCTYPE html>"));
        assert!(!looks_like_executable(b""));
    }

    #[test]
    fn sha256_matches_the_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn a_build_without_network_leaves_short_links_alone() {
        // The wasm32 build answers Unsupported, exactly like the three network
        // helpers, so the link stays byte for byte what it was and the reason is
        // recorded instead of the hop being reported as "did not redirect".
        let mut notes = Vec::new();
        let link = apply_short_link_hop(
            "https://bit.ly/abc",
            |_| Err(Error::Unsupported),
            &mut notes,
        );
        assert_eq!(link, "https://bit.ly/abc");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("no network"));
    }

    #[test]
    fn a_short_link_hop_replaces_the_link_when_it_resolves() {
        let mut notes = Vec::new();
        let link = apply_short_link_hop(
            "https://bit.ly/abc",
            |_| Ok("https://example.com/x?utm_source=a".to_string()),
            &mut notes,
        );
        assert_eq!(link, "https://example.com/x?utm_source=a");
        assert!(notes.is_empty());
    }

    #[test]
    fn kept_query_pairs_keep_their_spelling() {
        let (_dir, engine) = test_engine();
        // One tracking parameter goes; the survivor is not re-encoded.
        assert_eq!(
            engine
                .clean("https://example.com/a?q=a%20b&utm_source=x")
                .text,
            "https://example.com/a?q=a%20b"
        );
        assert_eq!(
            engine
                .clean("https://example.com/a?x=%7E&utm_source=1")
                .text,
            "https://example.com/a?x=%7E"
        );
        // A pair the app rewrites is escaped normally.
        assert_eq!(
            engine
                .clean("https://youtube.com/shorts/dQw4w9WgXcQ?si=track")
                .text,
            "https://youtube.com/watch?v=dQw4w9WgXcQ"
        );
    }

    #[test]
    fn short_links_are_detected() {
        assert!(is_short_link("https://bit.ly/abc"));
        assert!(is_short_link("https://www.bit.ly/abc"));
        assert!(is_short_link("https://t.co/xyz"));
        assert!(is_short_link("https://cutt.ly/abc"));
        // A short path on a normal host is not a shortener: nothing about the
        // length of a URL may trigger a network request.
        assert!(!is_short_link("https://example.com/a"));
        assert!(!is_short_link("https://example.com/x"));
        assert!(!is_short_link(
            "https://example.com/a/very/long/path/that/is/not/short"
        ));
        assert!(!is_short_link("not a url"));
    }

    #[test]
    fn query_escape_matches_go_query_escape() {
        assert_eq!(query_escape("a b"), "a+b");
        assert_eq!(query_escape("~_-."), "~_-.");
        assert_eq!(query_escape("a/b"), "a%2Fb");
        assert_eq!(query_escape("ü"), "%C3%BC");
        assert_eq!(query_escape(""), "");
    }
}

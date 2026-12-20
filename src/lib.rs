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
mod updater;

#[cfg(not(target_arch = "wasm32"))]
pub use updater::*;

#[cfg(not(target_arch = "wasm32"))]
use std::sync::OnceLock;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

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
pub(crate) const CONFIG_DIR_NAME: &str = "PureLink";
/// File name of the user configuration.
pub(crate) const CONFIG_FILE_NAME: &str = "purelink_config.json";
/// File name of the downloaded tracking-rule blocklist.
pub(crate) const RULES_FILE_NAME: &str = "rules.json";
/// File name of the single-instance lock.
pub const LOCK_FILE_NAME: &str = "purelink.lock";
/// Largest response body the HTTP helper accepts, in bytes.
///
/// A release binary is a few megabytes; the cap only exists so a broken or
/// hostile response cannot grow the process without a bound.
#[cfg(not(target_arch = "wasm32"))]
const MAX_RESPONSE_BYTES: u64 = 256 * 1024 * 1024;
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
pub(crate) const BUNDLED_RULES: &str = include_str!("../rules.json");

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
pub(crate) fn accept_downloaded_rules(current_version: u64, body: &str) -> Result<RuleConfig> {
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
pub(crate) fn bundled_rules() -> RuleConfig {
    serde_json::from_str(BUNDLED_RULES).unwrap_or_default()
}

/// The default ignore list (local addresses that are never rewritten).
pub(crate) fn default_ignore_list() -> Vec<String> {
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
pub(crate) const RULES_REFRESH_SECONDS: u64 = 7 * 24 * 60 * 60;

/// HTTP verb used by the engine's few outbound requests.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Get,
    Head,
}

/// Minimal HTTP response: status, redirect target and the raw body.
///
/// The body stays bytes. Release binaries are downloaded through this type, and
/// decoding one as UTF-8 fails before a single byte reaches the disk.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct HttpResponse {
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
pub(crate) fn http_request(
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
pub(crate) fn rules_refresh_in(now: u64, updated_at: u64) -> u64 {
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
pub(crate) fn is_windows_path(input: &str) -> bool {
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
pub(crate) fn process_path(input: &str, wsl_mode: bool) -> String {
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
pub(crate) fn is_short_link(input: &str) -> bool {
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
pub(crate) fn resolve_url(short_url: &str) -> Result<String> {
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
pub(crate) fn resolve_url(_short_url: &str) -> Result<String> {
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
pub(crate) fn query_escape(input: &str) -> String {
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
pub(crate) fn query_unescape(input: &str) -> Result<String> {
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

#[cfg(test)]
mod tests;

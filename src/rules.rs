//! The tracking-rule blocklist: the shape of the file, the bundled copy, and
//! when the next refresh is due.

#[cfg(not(target_arch = "wasm32"))]
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

/// The rule file that ships with this build, compiled in from the repository's
/// `rules.json`.
///
/// Compiling it in is what stops the file and the binary from drifting apart:
/// there is one list to edit, and a user who never fetches anything still gets
/// exactly the rules in the repository.
pub(crate) const BUNDLED_RULES: &str = include_str!("../rules.json");

/// Validate a downloaded rule payload and decide whether it may replace the
/// local copy.
///
/// The local file is only ever written from the value this returns, so a broken
/// or older download leaves it untouched.
#[cfg(not(target_arch = "wasm32"))]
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

/// The default tracking-parameter blocklist.
#[cfg(test)]
pub(crate) fn default_blocklist() -> Vec<String> {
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

/// How long the tracking-rule list stays current: the README's seven days.
pub(crate) const RULES_REFRESH_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Seconds until the tracking-rule list is due for a refresh; zero means now.
///
/// `updated_at` is [`Config::rules_updated_at`](crate::Config::rules_updated_at), so
/// zero - never refreshed - is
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

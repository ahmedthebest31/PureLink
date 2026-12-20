//! The cleaning pipeline: one link in, one result out, and the steps that get
//! there.

use crate::state::Snapshot;
use crate::text::{has_empty_path, query_escape, query_unescape, strip_empty_path_slash};
use crate::{Error, Result};
use url::Url;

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

/// Structured outcome of [`Engine::clean`](crate::Engine::clean).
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

/// Whether a finished run belongs in the recent history and the counter.
///
/// One rule for every caller, whether a run came in alone or as one line of a
/// batch: the `history` key is documented as the last cleaned *links*, and the
/// tray menu that shows it is called "Recent History", so a link the cleaner
/// changed is the only thing that goes in. A converted Windows path or a smart
/// command's output is neither, so it stays out.
pub(crate) fn belongs_in_history(result: &CleanResult, original: &str) -> bool {
    result.kind == CleanKind::Url && result.changed(original)
}

/// The link a cleaning run works on, once the first step has decided it is one.
pub(crate) struct Target {
    /// Address after unshortening and after a redirect wrapper was replaced.
    pub(crate) url: Url,
    /// Host of `url`, with its port when it has one.
    pub(crate) host: String,
    /// Query parameters in their original order and spelling.
    pub(crate) pairs: Vec<QueryPair>,
    /// Set when the address itself already differs from the input, so the
    /// result counts as changed even when nothing is removed from it.
    pub(crate) rewritten: bool,
    /// The text the final address was written as, kept for the one check that
    /// looks at the spelling of the URL rather than its parsed form: whether it
    /// had a path at all.
    pub(crate) address: String,
}

impl Target {
    /// Write the cleaned link back out, with its query parameters in order.
    pub(crate) fn render(&mut self) -> String {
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
pub(crate) enum Step {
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
pub(crate) struct Folded {
    pub(crate) blocklist: Vec<String>,
    pub(crate) prefixes: Vec<String>,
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
pub(crate) fn host_matches(host: &str, pattern: &str) -> bool {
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
pub(crate) fn shorts_video_id<'a>(host: &str, path: &'a str) -> Option<&'a str> {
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

pub(crate) fn host_with_port(url: &Url) -> String {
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

/// Apply one shortener hop to `link` and record why it was skipped.
///
/// The hop is a parameter so both answers can be exercised on a host build: a
/// build with no network reports `Unsupported` and the link is left exactly as
/// it was, while a host build gets whatever the resolver found.
pub(crate) fn apply_short_link_hop(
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
pub(crate) fn unwrap_redirect(url: &Url) -> Option<String> {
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
pub(crate) fn clean_path_segments(path: &str) -> Option<(String, Vec<String>)> {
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

/// Whether a parameter name is on the tracking list, case-insensitively.
pub(crate) fn is_tracking_parameter(name: &str, snapshot: &Snapshot) -> bool {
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
pub(crate) fn clean_fragment(fragment: &str, snapshot: &Snapshot) -> Option<(String, Vec<String>)> {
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
pub(crate) struct QueryPair {
    /// Decoded parameter name.
    pub(crate) key: String,
    /// Decoded value.
    value: String,
    /// The pair exactly as it was written in the URL, kept while the pair has
    /// not been rewritten. Without it every kept parameter was decoded and
    /// re-encoded, so `?q=a%20b` came back as `?q=a+b`: a link that lost one
    /// parameter came back with another one spelled differently.
    raw: Option<String>,
}

/// Query pairs in their original order, with their original spelling.
pub(crate) fn query_pairs(url: &Url) -> Vec<QueryPair> {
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
pub(crate) fn set_query_pair(pairs: &mut Vec<QueryPair>, key: &str, value: &str) {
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

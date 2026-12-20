//! Text tools: the encoders, decoders and small transforms the one-shot
//! commands and the cleaning pipeline share.

use crate::{Error, Result};
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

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
/// back bare. This is the one place either of those happens, so `process_path`
/// and `convert_to_wsl` cannot disagree about it, and a path wrapped in both
/// quotes cannot come back with one pair still on it.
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

/// Apply a text transform to the words after a command.
///
/// The command needs an argument: with nothing after it there is nothing to
/// transform, so the input falls through untouched instead of being emptied.
pub(crate) fn text_transform<F>(words: Option<&[&str]>, transform: F) -> Option<String>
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
pub(crate) fn capitalize_words(value: &str) -> String {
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
pub(crate) fn has_empty_path(url: &str) -> bool {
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
pub(crate) fn strip_empty_path_slash(url: &mut String) {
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

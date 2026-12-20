//! The self-updater: the release check, the download, its checksum, and the asset
//! names that match a build to a release file.
//!
//! Everything that talks to GitHub lives here, apart from the engine: the rule list's
//! own refresh stays with the rules it installs.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::{
    append_suffix, http_request, set_executable, Engine, Error, Method, Result, APP_VERSION,
    RELEASE_NOTES_URL,
};

/// GitHub API endpoint used by the self-updater.
pub const GITHUB_RELEASE_URL: &str =
    "https://api.github.com/repos/ahmedthebest31/PureLink/releases/latest";

impl Engine {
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
pub(crate) fn verify_download(bytes: &[u8], checksum_url: Option<&str>) -> Result<()> {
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
pub(crate) fn looks_like_executable(bytes: &[u8]) -> bool {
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
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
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
pub(crate) fn parse_checksum(text: &str) -> Option<String> {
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

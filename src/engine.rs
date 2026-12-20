//! [`Engine`]: the user-facing object that owns the state, the rules and the
//! pipeline.

use crate::clean::{
    apply_short_link_hop, belongs_in_history, clean_fragment, clean_path_segments, host_matches,
    host_with_port, is_short_link, is_tracking_parameter, query_pairs, set_query_pair,
    shorts_video_id, unwrap_redirect, CleanKind, CleanResult, Step, Target,
};
use crate::config::{
    file_signature, parse_config, read_config_file, text_hash, user_config_dir, write_json_file,
    Config, CONFIG_DIR_NAME, CONFIG_FILE_NAME, RULES_FILE_NAME,
};
#[cfg(target_arch = "wasm32")]
use crate::http::resolve_url;
#[cfg(not(target_arch = "wasm32"))]
use crate::http::{http_request, resolve_url, Method};
#[cfg(not(target_arch = "wasm32"))]
use crate::rules::accept_downloaded_rules;
use crate::rules::{bundled_rules, RuleConfig};
use crate::state::{Snapshot, State};
#[cfg(not(target_arch = "wasm32"))]
use crate::text::unix_now;
use crate::text::{
    capitalize_words, decode_base64, encode_base64, generate_uuid, is_windows_path, process_path,
    telegram_link, text_transform, whatsapp_link,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::UPDATE_URL;
use crate::{Error, Result, HISTORY_LIMIT};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;
use url::Url;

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
            // must not swap the list in force for the sixty-six bundled ones behind
            // the menu's back. The bundled rules come back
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
        // Installed only once the write worked: the list in memory never runs
        // ahead of the file, so the daemon never cleans with rules it could not
        // reload.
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
    /// copy leaves nothing in Recent History.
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
            // Only a share link can be turned into a direct download: `?dl=1` on
            // any other dropbox.com page is a parameter that means nothing there.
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
    ///
    /// The three network entry points answer [`Error::Unsupported`] here rather
    /// than being absent, so a caller never has to know which target it is on.
    #[cfg(target_arch = "wasm32")]
    pub fn update_rules(&self, _timeout: Duration) -> Result<()> {
        Err(Error::Unsupported)
    }

    /// Not available on wasm32: the browser target has no HTTP client.
    #[cfg(target_arch = "wasm32")]
    pub fn check_for_updates(&self, _force: bool) -> Result<crate::UpdateCheck> {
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

    pub(crate) fn read_state(&self) -> RwLockReadGuard<'_, State> {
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

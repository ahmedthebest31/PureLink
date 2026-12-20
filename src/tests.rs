//! The engine's tests.
//!
//! Kept out of `lib.rs` so the engine reads as code: every test here was in the
//! module before the split, with the same names.

use super::*;
use crate::clean::*;
use crate::config::*;
use crate::rules::*;
use crate::text::*;
use crate::updater::{
    asset_for_platform, checksum_url_for, is_newer_version, looks_like_executable, parse_checksum,
    sha256_hex,
};
use base64::Engine as _;
use serde_json::Value as JsonValue;
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;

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

    fs::write(&path, r#"{"ignore_list": ["localhost", "example.com"]}"#).expect("config rewritten");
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

    let result = engine.clean("https://example.com/p?utm_source=news&utm_id=42&fbclid=abc&keep=1");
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
            .clean("https://www.google.com/url?q=https%3A%2F%2Fexample.com%2Fa%3Futm_source%3Dx")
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
            .clean("HTTPS://WWW.GOOGLE.COM/url?q=https%3A%2F%2Fexample.com%2Fa%3Futm_source%3Dx")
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
    let line = "47A5E98DBA4DD3DF68E9D721714E94D81883ECC50845BD619007E0FF4E58AFBF  PureLink.exe\n";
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

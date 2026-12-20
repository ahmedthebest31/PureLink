//! Command line surface, one-shot modes and the tray daemon.
//!
//! The Go build had no command line at all: it only ran as a tray daemon. The
//! migration spec asks for "interactive/one-shot modes" alongside the daemon, so
//! this module adds a small, dependency-free argument parser on top of the same
//! engine. Every cleaning rule, smart command and developer tool exposed here is
//! the one the tray uses, so a one-shot run and a clipboard run cannot drift
//! apart.
//!
//! ```text
//! purelink                       # tray daemon (the Go behaviour)
//! purelink clean "https://x/?utm_source=a"
//! purelink command "!wa +201098245058"
//! purelink config set unshorten true
//! ```

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, ExitCode};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use fs2::FileExt;
use purelink::{
    convert_to_wsl, decode_base64, decode_jwt_payload, encode_base64, format_json, generate_uuid,
    telegram_link, unix_timestamp, url_decode, url_encode, whatsapp_link, CleanKind, Config,
    Engine, UpdateCheck, APP_NAME, APP_VERSION, LOCK_FILE_NAME, PROJECT_URL, RELEASE_NOTES_URL,
};

use crate::tray::{self, Action, Tray};

const EXIT_FAILURE: u8 = 1;

/// Set on the process a self-update starts, so it waits for the old one to let
/// go of the single-instance lock instead of losing the race and quitting.
const RESTART_ENV: &str = "PURELINK_RESTART";

const EXIT_USAGE: u8 = 2;

/// Reported when a second copy loses the single-instance lock.
///
/// It is not a failure: the Run key and the macOS launch agent both start a copy
/// at login, and a launch agent that is loaded while PureLink is already running
/// starts another one immediately.
const ALREADY_RUNNING: &str = "PureLink is already running!";

const USAGE: &str = "\
PureLink - privacy guard and clipboard cleaner

USAGE:
    purelink                          Start the tray daemon (default)
    purelink tray                     Start the tray daemon explicitly
    purelink <URL>                    Clean a link (same as `clean`)
    purelink clean [TEXT...]          Clean text, stdin, or the clipboard
    purelink clean --explain          Clean and list what was removed, and why
    purelink command <TEXT...>        Run a smart command (!wa, !tg, !b64e, !b64d, !uuid)
    purelink wa <NUMBER>              Build a WhatsApp link
    purelink tg <USERNAME>            Build a Telegram link
    purelink b64e <TEXT...>           Base64-encode text
    purelink b64d <TEXT...>           Base64-decode text
    purelink urlencode <TEXT...>      Percent-encode text
    purelink urldecode <TEXT...>      Decode percent-encoded text
    purelink json [TEXT...]           Pretty-print JSON
    purelink timestamp                Print the current Unix timestamp
    purelink jwt <TOKEN>              Decode a JWT payload
    purelink wsl <PATH>               Convert a Windows path to WSL form
    purelink config <show|path|get KEY|set KEY VALUE|reset>
    purelink rules <show|path|update>
    purelink update <check|install>
    purelink version                  Print the version
    purelink help                     Print this help

OPTIONS:
    --config-dir <DIR>   Use a different config directory
    --clipboard          Read the input from the clipboard
    --copy               Copy the result back to the clipboard
    --json               Machine-readable output where it applies
    --explain            With clean: list every change and the rule behind it
";

/// Global options accepted before or after the command name.
#[derive(Debug, Default, Clone)]
struct Options {
    config_dir: Option<PathBuf>,
    clipboard: bool,
    copy: bool,
    json: bool,
    explain: bool,
}

/// Everything the user can ask the binary to do.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    Tray,
    Clean(Vec<String>),
    Smart(Vec<String>),
    Whatsapp(Vec<String>),
    Telegram(Vec<String>),
    Base64Encode(Vec<String>),
    Base64Decode(Vec<String>),
    UrlEncode(Vec<String>),
    UrlDecode(Vec<String>),
    Json(Vec<String>),
    Timestamp,
    Jwt(String),
    Wsl(String),
    Config(ConfigCommand),
    Rules(RulesCommand),
    Update(UpdateCommand),
    Version,
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigCommand {
    Show,
    Path,
    Get(String),
    Set(String, String),
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RulesCommand {
    Show,
    Path,
    Update,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateCommand {
    Check,
    Install,
}

/// Parse the argument vector, rejecting anything the usage text does not cover.
fn parse(args: &[OsString]) -> Result<(Options, Command), String> {
    let mut options = Options::default();
    let mut positional: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].to_string_lossy().to_string();
        match arg.as_str() {
            "--config-dir" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--config-dir needs a directory".to_string())?;
                options.config_dir = Some(PathBuf::from(value));
            }
            "--clipboard" => options.clipboard = true,
            "--copy" => options.copy = true,
            "--json" => options.json = true,
            "--explain" => options.explain = true,
            "-h" | "--help" => positional.insert(0, "help".to_string()),
            "-V" | "--version" => positional.insert(0, "version".to_string()),
            other if other.starts_with("--") => {
                return Err(format!("unknown option: {other}"));
            }
            other => positional.push(other.to_string()),
        }
        index += 1;
    }

    let (name, rest) = match positional.split_first() {
        Some((name, rest)) => (name.as_str(), rest.to_vec()),
        None => return Ok((options, Command::Tray)),
    };

    let command = match name {
        // A bare link is the most natural thing to paste after the binary name,
        // so it means `clean` rather than an unknown command.
        link if link.starts_with("http://") || link.starts_with("https://") => {
            Command::Clean(positional.clone())
        }
        "tray" | "daemon" => Command::Tray,
        "clean" => Command::Clean(rest),
        "command" => Command::Smart(rest),
        "wa" | "whatsapp" => Command::Whatsapp(rest),
        "tg" | "telegram" => Command::Telegram(rest),
        "b64e" | "base64encode" => Command::Base64Encode(rest),
        "b64d" | "base64decode" => Command::Base64Decode(rest),
        "urlencode" => Command::UrlEncode(rest),
        "urldecode" => Command::UrlDecode(rest),
        "json" => Command::Json(rest),
        "timestamp" => Command::Timestamp,
        "jwt" => Command::Jwt(rest.first().cloned().unwrap_or_default()),
        "wsl" => Command::Wsl(rest.join(" ")),
        "config" => Command::Config(parse_config(&rest)?),
        "rules" => Command::Rules(parse_rules(&rest)?),
        "update" => Command::Update(parse_update(&rest)?),
        "version" => Command::Version,
        "help" => Command::Help,
        other => return Err(format!("unknown command: {other}")),
    };
    Ok((options, command))
}

fn parse_config(rest: &[String]) -> Result<ConfigCommand, String> {
    match rest.first().map(String::as_str) {
        Some("show") | None => Ok(ConfigCommand::Show),
        Some("path") => Ok(ConfigCommand::Path),
        Some("reset") => Ok(ConfigCommand::Reset),
        Some("get") => rest
            .get(1)
            .map(|key| ConfigCommand::Get(key.clone()))
            .ok_or_else(|| "config get needs a key".to_string()),
        Some("set") => match (rest.get(1), rest.get(2)) {
            (Some(key), Some(value)) => Ok(ConfigCommand::Set(key.clone(), value.clone())),
            _ => Err("config set needs a key and a value".to_string()),
        },
        Some(other) => Err(format!("unknown config subcommand: {other}")),
    }
}

fn parse_rules(rest: &[String]) -> Result<RulesCommand, String> {
    match rest.first().map(String::as_str) {
        Some("show") | None => Ok(RulesCommand::Show),
        Some("path") => Ok(RulesCommand::Path),
        Some("update") => Ok(RulesCommand::Update),
        Some(other) => Err(format!("unknown rules subcommand: {other}")),
    }
}

fn parse_update(rest: &[String]) -> Result<UpdateCommand, String> {
    match rest.first().map(String::as_str) {
        Some("check") | None => Ok(UpdateCommand::Check),
        Some("install") => Ok(UpdateCommand::Install),
        Some(other) => Err(format!("unknown update subcommand: {other}")),
    }
}

/// Entry point used by `main`.
pub fn run(args: Vec<OsString>) -> ExitCode {
    let (options, command) = match parse(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            attach_console();
            eprintln!("error: {message}");
            eprintln!();
            eprint!("{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    };

    // The tray must stay quiet; every one-shot command prints, so it needs the
    // console the Windows GUI subsystem does not give it.
    if !matches!(command, Command::Tray) {
        attach_console();
    }

    let daemon = matches!(command, Command::Tray);
    match dispatch(&options, &command) {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            // A second copy losing the lock is normal and expected: the launch
            // agent on macOS and the Run key on Windows both start one at login.
            // Say so only when a person could be reading it.
            if daemon && message == ALREADY_RUNNING {
                if started_from_a_terminal() {
                    eprintln!("{ALREADY_RUNNING}");
                }
                return ExitCode::SUCCESS;
            }
            eprintln!("error: {message}");
            // A daemon that cannot start has no terminal to complain on: the
            // window is the only place the user will see it.
            if daemon {
                message_error(APP_NAME, &message);
            }
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn dispatch(options: &Options, command: &Command) -> Result<u8, String> {
    match command {
        Command::Help => {
            print!("{USAGE}");
            Ok(0)
        }
        Command::Version => {
            println!("{APP_NAME} {APP_VERSION}");
            Ok(0)
        }
        Command::Tray => run_daemon(options),
        _ => {
            let (engine, warning, _) = open_engine(options)?;
            if let Some(warning) = warning {
                eprintln!("warning: {warning}");
            }
            run_once(&engine, options, command)
        }
    }
}

/// Open the engine, and report a config file that had to be set aside.
///
/// A malformed config is a warning, never a hard failure: the engine falls back
/// to defaults. The message is returned so the caller can show it once, in a
/// dialog for the tray and on stderr for a one-shot command.
/// Returns the engine, a config problem worth reporting, and whether a config
/// file was already there before loading.
///
/// That last flag is what tells an upgrade from a first install, so it has to be
/// read before `load`: a config that had to be set aside is moved during the
/// load, and a first install would then look like an upgrade and announce
/// "updated to vX" on a machine that just installed it.
fn open_engine(options: &Options) -> Result<(Engine, Option<String>, bool), String> {
    let engine = match &options.config_dir {
        Some(dir) => Engine::with_dir(dir.clone()),
        None => Engine::new(),
    }
    .map_err(|err| err.to_string())?;
    let existed = engine.config_path().exists();
    let warning = engine.load().err().map(|err| err.to_string());
    Ok((engine, warning, existed))
}

/// Read the text a one-shot command should work on.
/// Split a stdin payload into the entries to clean, one per non-empty line.
fn split_input_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim_end_matches('\r').trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

/// Everything a `clean` run should process, in order.
fn clean_inputs(options: &Options, words: &[String]) -> Result<Vec<String>, String> {
    if !words.is_empty() {
        return Ok(vec![words.join(" ")]);
    }
    if options.clipboard {
        return read_clipboard()
            .map(|text| vec![text])
            .ok_or_else(|| "cannot read the clipboard".to_string());
    }
    let mut text = String::new();
    io::stdin()
        .lock()
        .read_to_string(&mut text)
        .map_err(|err| format!("cannot read stdin: {err}"))?;
    Ok(split_input_lines(&text))
}

fn input_text(options: &Options, words: &[String]) -> Result<String, String> {
    if !words.is_empty() {
        return Ok(words.join(" "));
    }
    if options.clipboard {
        return read_clipboard().ok_or_else(|| "cannot read the clipboard".to_string());
    }
    let mut text = String::new();
    io::stdin()
        .lock()
        .read_to_string(&mut text)
        .map_err(|err| format!("cannot read stdin: {err}"))?;
    Ok(text.trim_end_matches('\n').to_string())
}

/// Emit a result, optionally copying it back to the clipboard.
fn emit(options: &Options, value: &str, kind: CleanKind) -> Result<u8, String> {
    if options.json {
        let payload = serde_json::json!({
            "output": value,
            "kind": format!("{kind:?}"),
        });
        println!("{payload}");
    } else {
        println!("{value}");
    }
    if options.copy && !write_clipboard(value) {
        return Err("cannot write to the clipboard".to_string());
    }
    Ok(0)
}

fn run_once(engine: &Engine, options: &Options, command: &Command) -> Result<u8, String> {
    match command {
        Command::Clean(words) => {
            let inputs = clean_inputs(options, words)?;
            if inputs.len() > 1 && options.copy {
                return Err("cannot copy several results to the clipboard".to_string());
            }
            for (result, notes) in engine.process_batch(&inputs) {
                if options.explain {
                    println!("{}", result.text);
                    if notes.is_empty() {
                        println!("  nothing to change");
                    }
                    for note in &notes {
                        println!("  {note}");
                    }
                    continue;
                }
                emit(options, &result.text, result.kind)?;
            }
            Ok(0)
        }
        Command::Smart(words) => {
            let input = input_text(options, words)?;
            match engine.handle_command(input.trim()) {
                Some(result) => emit(options, &result, CleanKind::SmartCommand),
                None => Err(format!("not a recognised command: {}", input.trim())),
            }
        }
        Command::Whatsapp(words) => {
            let input = input_text(options, words)?;
            let link = whatsapp_link(&input).map_err(|err| err.to_string())?;
            emit(options, &link, CleanKind::SmartCommand)
        }
        Command::Telegram(words) => {
            let input = input_text(options, words)?;
            let link = telegram_link(&input).map_err(|err| err.to_string())?;
            emit(options, &link, CleanKind::SmartCommand)
        }
        Command::Base64Encode(words) => {
            let input = input_text(options, words)?;
            emit(options, &encode_base64(&input), CleanKind::SmartCommand)
        }
        Command::Base64Decode(words) => {
            let input = input_text(options, words)?;
            let decoded = decode_base64(&input).map_err(|err| err.to_string())?;
            emit(options, &decoded, CleanKind::SmartCommand)
        }
        Command::UrlEncode(words) => {
            let input = input_text(options, words)?;
            emit(options, &url_encode(&input), CleanKind::SmartCommand)
        }
        Command::UrlDecode(words) => {
            let input = input_text(options, words)?;
            let decoded = url_decode(&input).map_err(|err| err.to_string())?;
            emit(options, &decoded, CleanKind::SmartCommand)
        }
        Command::Json(words) => {
            let input = input_text(options, words)?;
            let formatted = format_json(&input).map_err(|err| err.to_string())?;
            emit(options, &formatted, CleanKind::SmartCommand)
        }
        Command::Timestamp => emit(options, &unix_timestamp(), CleanKind::SmartCommand),
        Command::Jwt(token) => {
            let payload = decode_jwt_payload(token).map_err(|err| err.to_string())?;
            emit(options, &payload, CleanKind::SmartCommand)
        }
        Command::Wsl(path) => {
            let converted = convert_to_wsl(path);
            emit(options, &converted, CleanKind::WindowsPath)
        }
        Command::Config(action) => run_config(engine, options, action),
        Command::Rules(action) => run_rules(engine, options, action),
        Command::Update(action) => run_update(engine, options, action),
        Command::Tray | Command::Help | Command::Version => Ok(0),
    }
}

fn run_config(engine: &Engine, options: &Options, action: &ConfigCommand) -> Result<u8, String> {
    match action {
        ConfigCommand::Show => {
            let text =
                serde_json::to_string_pretty(&engine.config()).map_err(|err| err.to_string())?;
            println!("{text}");
            Ok(0)
        }
        ConfigCommand::Path => {
            println!("{}", engine.config_path().display());
            Ok(0)
        }
        ConfigCommand::Get(key) => {
            let config = engine.config();
            let value = config_value(&config, key)?;
            println!("{value}");
            Ok(0)
        }
        ConfigCommand::Set(key, value) => {
            // Validate against a copy first: a rejected key must not touch the
            // file, and an unchanged value must not either.
            let mut probe = engine.config();
            let changed = apply_config_value(&mut probe, key, value)?;
            if changed {
                engine
                    .mutate_config(|config| {
                        let _ = apply_config_value(config, key, value);
                    })
                    .map_err(|err| err.to_string())?;
            }
            if !options.json {
                if changed {
                    println!("{key} updated");
                } else {
                    println!("{key} unchanged");
                }
            }
            Ok(0)
        }
        ConfigCommand::Reset => {
            let defaults = Config::default();
            engine
                .mutate_config(|config| *config = defaults.clone())
                .map_err(|err| err.to_string())?;
            println!("configuration reset to defaults");
            Ok(0)
        }
    }
}

fn run_rules(engine: &Engine, options: &Options, action: &RulesCommand) -> Result<u8, String> {
    match action {
        RulesCommand::Show => {
            if options.json {
                // The version and the prefixes are part of the rule set: a
                // script that reads --json needs them to tell one set from
                // another, and only the blocklist was ever printed.
                let rules = serde_json::json!({
                    "version": engine.rules_version(),
                    "blocklist": engine.rules(),
                    "prefixes": engine.rule_prefixes(),
                });
                println!("{rules}");
            } else {
                for rule in engine.rules() {
                    println!("{rule}");
                }
            }
            Ok(0)
        }
        RulesCommand::Path => {
            println!("{}", engine.rules_path().display());
            Ok(0)
        }
        RulesCommand::Update => {
            engine
                .update_rules(Duration::from_secs(10))
                .map_err(|err| err.to_string())?;
            println!("rules updated ({} entries)", engine.rules().len());
            Ok(0)
        }
    }
}

fn run_update(engine: &Engine, _options: &Options, action: &UpdateCommand) -> Result<u8, String> {
    let check = engine
        .check_for_updates(true)
        .map_err(|err| err.to_string())?;
    match check {
        UpdateCheck::UpToDate { current } => {
            println!("up to date ({current})");
            Ok(0)
        }
        UpdateCheck::Skipped { latest } => {
            println!("release {latest} was skipped");
            Ok(0)
        }
        UpdateCheck::Available {
            current,
            latest,
            asset,
            checksum,
        } => {
            let asset = match asset {
                Some(asset) => asset,
                None => {
                    return Err(format!(
                        "no compatible binary for {} in release {latest}",
                        purelink::host_target()
                    ))
                }
            };
            if matches!(action, UpdateCommand::Check) {
                println!("update available: {current} -> {latest}");
                println!("{}", asset.browser_download_url);
                return Ok(0);
            }
            let path = engine
                .download_and_install(&asset.browser_download_url, checksum.as_deref())
                .map_err(|err| err.to_string())?;
            println!("installed {latest} at {}", path.display());
            println!("restart PureLink to run the new version");
            Ok(0)
        }
    }
}

fn config_value(config: &Config, key: &str) -> Result<String, String> {
    let value = match key {
        "unshorten" => config.unshorten.to_string(),
        "wsl_mode" => config.wsl_mode.to_string(),
        "cloud_boost" => config.cloud_boost.to_string(),
        "youtube_shorts" => config.youtube_shorts.to_string(),
        "sound" => config.sound.to_string(),
        "total_cleaned" => config.total_cleaned.to_string(),
        "history" => config.history.join(","),
        "ignore_list" => config.ignore_list.join(","),
        "extra_blocklist" => config.extra_blocklist.join(","),
        "extra_prefixes" => config.extra_prefixes.join(","),
        "skipped_version" => config.skipped_version.clone(),
        "enable_clipboard_commands" => config.enable_clipboard_commands.to_string(),
        other => return Err(format!("unknown config key: {other}")),
    };
    Ok(value)
}

/// Apply one `config set`.
///
/// Returns whether anything actually changed, and refuses keys that do not
/// exist and keys the application owns: `config set` used to accept any word and
/// print "updated" even when nothing had been written.
fn apply_config_value(config: &mut Config, key: &str, value: &str) -> Result<bool, String> {
    let before = config.clone();
    let flag = matches!(value, "true" | "1" | "yes" | "on");
    match key {
        "unshorten" => config.unshorten = flag,
        "wsl_mode" => config.wsl_mode = flag,
        "cloud_boost" => config.cloud_boost = flag,
        "youtube_shorts" => config.youtube_shorts = flag,
        "sound" => config.sound = flag,
        "enable_clipboard_commands" => config.enable_clipboard_commands = flag,
        "skipped_version" => config.skipped_version = value.to_string(),
        "ignore_list" => {
            config.ignore_list = value
                .split(',')
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect()
        }
        "extra_blocklist" => {
            config.extra_blocklist = value
                .split(',')
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect()
        }
        "extra_prefixes" => {
            config.extra_prefixes = value
                .split(',')
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect()
        }
        "total_cleaned" | "history" => {
            return Err(format!(
                "{key} is read-only: PureLink keeps it up to date itself"
            ))
        }
        other => return Err(format!("unknown config key: {other}")),
    }
    Ok(*config != before)
}

// ------------------------------------------------------------- system glue

/// Give a one-shot command a console to print on.
///
/// The binary is built for the Windows GUI subsystem so the tray never opens a
/// console window, which also means a command started from a terminal has no
/// console attached and every println! goes nowhere. Attaching to the parent's
/// console (or creating one when there is no parent) and rebinding the standard
/// handles is what makes the documented CLI exist on Windows at all.
#[cfg(target_os = "windows")]
fn attach_console() {
    use std::sync::Once;
    use windows_sys::Win32::System::Console::{
        AllocConsole, AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
        STD_OUTPUT_HANDLE,
    };

    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: no pointers cross this boundary except the ones inside
        // bind_console_handles, which are documented there.
        unsafe {
            // Each handle is judged on its own: stdout can be a file someone
            // redirected to while stderr still has nowhere to go, and a lost
            // stderr is a lost error message.
            let output_missing = handle_is_missing(GetStdHandle(STD_OUTPUT_HANDLE));
            let error_missing = handle_is_missing(GetStdHandle(STD_ERROR_HANDLE));
            if !output_missing && !error_missing {
                return;
            }
            // AttachConsole fails when the process already has a console, which
            // is the normal case for one handle missing and one working.
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 && output_missing && error_missing {
                AllocConsole();
            }
            bind_console_handles(output_missing, error_missing);
        }
    });
}

/// Whether a standard handle points at nothing.
#[cfg(target_os = "windows")]
fn handle_is_missing(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
    handle.is_null() || handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
}

/// Point the missing standard handles at the console, and leave the others alone.
///
/// A handle that already works is a console, or a file the caller redirected to:
/// replacing it would send `purelink clean url > out.txt` to the screen instead of
/// the file, and create a window for a process that had none.
#[cfg(target_os = "windows")]
fn bind_console_handles(output_missing: bool, error_missing: bool) {
    use std::ptr;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};

    // SAFETY: the name is a NUL-terminated buffer that outlives the call, and the
    // handle is only installed as a standard handle.
    unsafe {
        let name = wide("CONOUT$");
        let handle = CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        );
        if handle_is_missing(handle) {
            return;
        }
        if output_missing {
            SetStdHandle(STD_OUTPUT_HANDLE, handle);
        }
        if error_missing {
            SetStdHandle(STD_ERROR_HANDLE, handle);
        }
    }
}

/// Nothing to do on the other platforms: they always have their standard
/// streams.
#[cfg(not(target_os = "windows"))]
fn attach_console() {}

/// Whether this process was started from a terminal, so a line printed on the way
/// out would actually be read.
///
/// A login item and the Run key start the daemon with no terminal at all; a person
/// who types `purelink` does.
#[cfg(target_os = "windows")]
fn started_from_a_terminal() -> bool {
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };

    // SAFETY: no pointers cross this boundary except the ones inside
    // bind_console_handles, which are documented there.
    unsafe {
        if !handle_is_missing(GetStdHandle(STD_OUTPUT_HANDLE)) {
            // A console, or a file a shell redirected to.
            return true;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return false;
        }
        // Attached: give the missing handles somewhere to go before printing.
        let output_missing = handle_is_missing(GetStdHandle(STD_OUTPUT_HANDLE));
        let error_missing = handle_is_missing(GetStdHandle(STD_ERROR_HANDLE));
        bind_console_handles(output_missing, error_missing);
        true
    }
}

/// The same question on the other platforms, where the answer is the terminal.
#[cfg(not(target_os = "windows"))]
fn started_from_a_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() || std::io::stderr().is_terminal()
}

/// Read the clipboard, if the platform lets us.
fn read_clipboard() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok()
}

/// Whether the text is already a `/mnt/<drive>` path, with or without the rest.
fn is_wsl_path(text: &str) -> bool {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("/mnt/") else {
        return false;
    };
    let mut characters = rest.chars();
    matches!(characters.next(), Some(letter) if letter.is_ascii_alphabetic())
        && matches!(characters.next(), None | Some('/'))
}

/// The clipboard text, or the reason there is none.
fn clipboard_text() -> Result<String, String> {
    match read_clipboard() {
        Some(text) if !text.is_empty() => Ok(text),
        Some(_) => Err("The clipboard is empty.".to_string()),
        None => Err("The clipboard could not be read.".to_string()),
    }
}

/// Put a tool's result on the clipboard and say what happened.
///
/// Every one of these tools beeped whether or not anything had been copied, so a
/// decode that failed looked exactly like one that worked. Success beeps now; a
/// failure shows the tool's own message.
fn deliver(outcome: Result<String, String>) {
    match outcome {
        Ok(text) if !text.is_empty() => {
            if write_clipboard(&text) {
                beep();
            } else {
                message_error(
                    "Clipboard",
                    "The result could not be copied to the clipboard.",
                );
            }
        }
        Ok(_) => message_error("Clipboard", "There was nothing to copy."),
        Err(err) => message_error("Clipboard", &err),
    }
}

/// Write the clipboard, reporting whether it worked.
fn write_clipboard(text: &str) -> bool {
    match arboard::Clipboard::new() {
        Ok(mut clipboard) => clipboard.set_text(text.to_string()).is_ok(),
        Err(_) => false,
    }
}

/// Short audible confirmation.
fn beep() {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
        // SAFETY: MessageBeep only needs the predefined system sound id.
        unsafe {
            MessageBeep(0xFFFF_FFFF);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        use std::io::Write;
        let _ = io::stderr().write_all(&[0x07]);
        let _ = io::stderr().flush();
    }
}

/// Spawn a helper process without flashing a console window on Windows.
fn quiet_command(program: &str) -> ProcessCommand {
    #[allow(unused_mut)]
    let mut command = ProcessCommand::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Open a file or URL with the platform handler.
fn open_target(target: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = quiet_command("cmd")
            .args(["/c", "start", "", target])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = quiet_command("open").arg(target).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = quiet_command("xdg-open").arg(target).spawn();
    }
}

/// Modal information dialog.
fn message(title: &str, body: &str) {
    #[cfg(target_os = "windows")]
    {
        show_windows_message(title, body, Dialog::Info);
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display dialog {} with title {} buttons {{\"OK\"}} default button \"OK\"",
            applescript_string(body),
            applescript_string(title)
        );
        let _ = quiet_command("osascript").args(["-e", &script]).status();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let status = quiet_command("zenity")
            .args(["--info", "--title", title, "--text", body])
            .status();
        if status.is_err() {
            eprintln!("{title}: {body}");
        }
    }
}

/// Modal error dialog: the same box with the error icon.
fn message_error(title: &str, body: &str) {
    #[cfg(target_os = "windows")]
    {
        show_windows_message(title, body, Dialog::Error);
    }
    #[cfg(not(target_os = "windows"))]
    {
        // The other platforms pick their icon from the call itself, so the same
        // dialog carries the error text.
        message(title, body);
    }
}

/// Modal yes/no dialog, defaulting to "no" when no dialog tool exists.
fn confirm(title: &str, body: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        return show_windows_message(title, body, Dialog::Question);
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display dialog {} with title {} buttons {{\"No\", \"Yes\"}} default button \"No\"",
            applescript_string(body),
            applescript_string(title)
        );
        return match quiet_command("osascript").args(["-e", &script]).output() {
            Ok(output) => String::from_utf8_lossy(&output.stdout).contains("Yes"),
            Err(_) => false,
        };
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        match quiet_command("zenity")
            .args(["--question", "--title", title, "--text", body])
            .status()
        {
            Ok(status) => status.success(),
            Err(_) => {
                eprintln!("{title}: {body} (no dialog tool available, assuming no)");
                false
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn applescript_string(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// What a Windows message box is for. The icon follows from it, so a plain
/// notice no longer arrives with the error icon.
#[cfg(target_os = "windows")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialog {
    Info,
    Error,
    Question,
}

/// Window handle of the tray, so a dialog belongs to the app instead of
/// floating over whatever else is on screen.
#[cfg(target_os = "windows")]
static DIALOG_PARENT: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

#[cfg(target_os = "windows")]
fn set_dialog_parent(handle: isize) {
    DIALOG_PARENT.store(handle, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(target_os = "windows")]
fn show_windows_message(title: &str, body: &str, kind: Dialog) -> bool {
    use std::ptr;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION,
        MB_OK, MB_YESNO,
    };

    let wide_title = wide(title);
    let wide_body = wide(body);
    let style = match kind {
        Dialog::Info => MB_OK | MB_ICONINFORMATION,
        Dialog::Error => MB_OK | MB_ICONERROR,
        // The safe answer is the one that changes nothing, so it is the default.
        Dialog::Question => MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
    };
    let parent = DIALOG_PARENT.load(std::sync::atomic::Ordering::Relaxed) as *mut _;
    // SAFETY: both strings are NUL-terminated UTF-16 buffers that outlive the
    // call, and the parent is the tray window handle or a null one.
    let answer = unsafe { MessageBoxW(parent, wide_body.as_ptr(), wide_title.as_ptr(), style) };
    kind == Dialog::Question && answer == IDYES
}

#[cfg(target_os = "windows")]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

// ----------------------------------------------------------- notification

/// Announce a completed update with one system notification.
///
/// Best effort by design: it runs on a background thread, every failure is
/// swallowed, and a platform without a notification service simply stays quiet.
/// The (new) marker on the release-notes entry is independent of this and is
/// cleared only by opening the entry.
fn notify_update(tray_handle: Option<isize>) {
    let title = format!("PureLink updated to {APP_VERSION}");
    let body = "Open the tray menu and View Release Notes to see what changed.";

    #[cfg(target_os = "windows")]
    {
        if let Some(handle) = tray_handle {
            thread::spawn(move || windows_balloon(handle, &title, &body));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = tray_handle;
        let script = format!(
            "display notification {} with title {}",
            applescript_string(body),
            applescript_string(&title)
        );
        let _ = quiet_command("osascript").args(["-e", &script]).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = tray_handle;
        let _ = quiet_command("notify-send")
            .args([title.as_str(), body])
            .spawn();
    }
}

#[cfg(target_os = "windows")]
fn windows_balloon(tray_handle: isize, title: &str, body: &str) {
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
        NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{LoadIconW, IDI_APPLICATION};

    // A private icon id, so the balloon never collides with the real tray icon.
    const BALLOON_ID: u32 = 0x504C_0001;

    let build = |flags: u32| -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = tray_handle as *mut core::ffi::c_void;
        data.uID = BALLOON_ID;
        data.uFlags = flags;
        if flags & NIF_INFO != 0 {
            data.dwInfoFlags = NIIF_INFO;
            // SAFETY: the destination arrays are fixed-size UTF-16 buffers that
            // belong to `data`, and copy_wide never writes past their end.
            unsafe {
                data.hIcon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
                copy_wide(&mut data.szTip, "PureLink");
                copy_wide(&mut data.szInfoTitle, title);
                copy_wide(&mut data.szInfo, body);
            }
        }
        data
    };

    let added = build(NIF_ICON | NIF_TIP | NIF_INFO);
    // SAFETY: `added` is a fully initialised NOTIFYICONDATAW for this process.
    if unsafe { Shell_NotifyIconW(NIM_ADD, &added) } == 0 {
        return;
    }

    // The icon only exists to carry the balloon; take it away once the balloon
    // has had time to be seen.
    thread::sleep(Duration::from_secs(15));
    let removed = build(0);
    // SAFETY: same window handle and icon id that NIM_ADD just accepted.
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &removed);
    }
}

#[cfg(target_os = "windows")]
fn copy_wide(destination: &mut [u16], value: &str) {
    let encoded: Vec<u16> = value.encode_utf16().collect();
    let count = encoded.len().min(destination.len().saturating_sub(1));
    destination[..count].copy_from_slice(&encoded[..count]);
    if let Some(end) = destination.get_mut(count) {
        *end = 0;
    }
}

// -------------------------------------------------------------- autostart

/// The launchd label of the macOS login item.
#[cfg(target_os = "macos")]
const LAUNCH_AGENT_LABEL: &str = "com.ahmedsamy.purelink";

/// Escape the characters an XML text node cannot carry raw.
#[cfg(target_os = "macos")]
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Startup registration: a launchd agent on macOS, an XDG desktop entry on the
/// other Unix systems, a Run key on Windows.
struct Autostart {
    name: String,
    exec: PathBuf,
}

impl Autostart {
    fn new() -> Self {
        let exec = std::env::current_exe().unwrap_or_else(|_| PathBuf::from(APP_NAME));
        Self {
            name: APP_NAME.to_string(),
            exec,
        }
    }

    #[cfg(target_os = "windows")]
    fn key_path(&self) -> String {
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run".to_string()
    }

    fn enable(&self) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            let status = quiet_command("reg")
                .args([
                    "add",
                    &self.key_path(),
                    "/v",
                    &self.name,
                    "/t",
                    "REG_SZ",
                    "/d",
                    &format!("\"{}\"", self.exec.display()),
                    "/f",
                ])
                .status()
                .map_err(|err| err.to_string())?;
            if status.success() {
                Ok(())
            } else {
                Err("reg add failed".to_string())
            }
        }
        #[cfg(target_os = "macos")]
        {
            // macOS does not read XDG autostart entries at all; the launchd
            // agent is the only mechanism that starts a login item, so the old
            // desktop file was a silent no-op that still reported success.
            let path = self.plist_path()?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
            }
            let contents = self.launch_agent();
            if std::fs::read_to_string(&path).ok().as_deref() == Some(contents.as_str()) {
                // Already installed and pointing at this binary: nothing to do,
                // and re-loading a loaded agent is an error launchd reports.
                return Ok(());
            }
            std::fs::write(&path, &contents).map_err(|err| err.to_string())?;
            let status = quiet_command("launchctl")
                .arg("load")
                .arg("-w")
                .arg(&path)
                .status()
                .map_err(|err| err.to_string())?;
            if status.success() {
                Ok(())
            } else {
                // A plist launchd will not load is not a startup entry; do not
                // leave one behind that pretends to be.
                let _ = std::fs::remove_file(&path);
                Err("launchctl could not load the launch agent".to_string())
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let path = self.desktop_path()?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
            }
            // The value is quoted: a path with a space in it ("Program Files")
            // was written bare, and neither the Run key nor the desktop entry
            // would have started anything.
            let entry = format!(
                "[Desktop Entry]\nType=Application\nName={}\nExec=\"{}\"\nHidden=false\nNoDisplay=false\nX-GNOME-Autostart-enabled=true\n",
                self.name,
                self.exec.display()
            );
            std::fs::write(path, entry).map_err(|err| err.to_string())
        }
    }

    fn disable(&self) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            let status = quiet_command("reg")
                .args(["delete", &self.key_path(), "/v", &self.name, "/f"])
                .status()
                .map_err(|err| err.to_string())?;
            if status.success() {
                Ok(())
            } else {
                Err("reg delete failed".to_string())
            }
        }
        #[cfg(target_os = "macos")]
        {
            let path = self.plist_path()?;
            let _ = quiet_command("launchctl")
                .arg("unload")
                .arg("-w")
                .arg(&path)
                .status();
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err.to_string()),
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let path = self.desktop_path()?;
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err.to_string()),
            }
        }
    }

    fn is_enabled(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            match quiet_command("reg")
                .args(["query", &self.key_path(), "/v", &self.name])
                .output()
            {
                Ok(output) => output.status.success(),
                Err(_) => false,
            }
        }
        #[cfg(target_os = "macos")]
        {
            match self.plist_path() {
                Ok(path) => path.exists(),
                Err(_) => false,
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            match self.desktop_path() {
                Ok(path) => path.exists(),
                Err(_) => false,
            }
        }
    }

    /// The launchd agent that starts PureLink at login.
    #[cfg(target_os = "macos")]
    fn launch_agent(&self) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>Label</key>\n\
             \t<string>{label}</string>\n\
             \t<key>ProgramArguments</key>\n\
             \t<array>\n\
             \t\t<string>{exe}</string>\n\
             \t</array>\n\
             \t<key>RunAtLoad</key>\n\
             \t<true/>\n\
             </dict>\n\
             </plist>\n",
            label = LAUNCH_AGENT_LABEL,
            exe = xml_escape(&self.exec.display().to_string()),
        )
    }

    #[cfg(target_os = "macos")]
    fn plist_path(&self) -> Result<PathBuf, String> {
        let home = std::env::var_os("HOME").ok_or_else(|| "cannot resolve HOME".to_string())?;
        Ok(PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist")))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn desktop_path(&self) -> Result<PathBuf, String> {
        let config_dir = purelink::user_config_dir()
            .ok_or_else(|| "cannot resolve the user config directory".to_string())?;
        Ok(config_dir
            .join("autostart")
            .join(format!("{}.desktop", self.name)))
    }
}

// ---------------------------------------------------------------- locking

/// Single-instance lock held for the lifetime of the daemon.
struct InstanceLock {
    #[allow(dead_code)]
    file: std::fs::File,
}

fn acquire_lock(engine: &Engine) -> Result<InstanceLock, String> {
    let path = engine
        .config_path()
        .parent()
        .map(|dir| dir.join(LOCK_FILE_NAME))
        .ok_or_else(|| "cannot resolve the lock file path".to_string())?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|err| format!("cannot open the lock file: {err}"))?;

    let already_running = || ALREADY_RUNNING.to_string();
    if std::env::var_os(RESTART_ENV).is_none() {
        file.try_lock_exclusive().map_err(|_| already_running())?;
        return Ok(InstanceLock { file });
    }

    // The restart after a self-update is spawned before this process has
    // finished exiting, so give it a few seconds to take the lock.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(InstanceLock { file }),
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
            Err(_) => return Err(already_running()),
        }
    }
}

/// Remove the `<exe>.old` backup from a previous self-update.
fn cleanup_old_binaries() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut backup = exe.into_os_string();
    backup.push(".old");
    let _ = std::fs::remove_file(PathBuf::from(backup));
}

/// Notices the daemon main loop shows on behalf of worker threads.
enum Notice {
    Info {
        title: String,
        body: String,
    },
    Error {
        title: String,
        body: String,
    },
    UpdateCheck {
        result: Result<UpdateCheck, String>,
        silent: bool,
    },
    Installed(Result<PathBuf, String>),
}

/// Spawn a worker that refreshes the tracking rules.
fn spawn_rules_update(engine: Arc<Engine>, sender: Sender<Notice>) {
    thread::spawn(move || {
        let notice = match engine.update_rules(Duration::from_secs(10)) {
            Ok(()) => Notice::Info {
                title: "Success".to_string(),
                body: "Filters updated successfully!".to_string(),
            },
            Err(err) => Notice::Error {
                title: "Error".to_string(),
                body: format!("Update failed: {err}"),
            },
        };
        let _ = sender.send(notice);
    });
}

/// Spawn a worker that asks GitHub for a new release.
///
/// `silent` keeps the answer off the screen (that is the startup check), and
/// `force` decides whether a release the user already declined may be offered
/// again.
fn spawn_update_check(engine: Arc<Engine>, sender: Sender<Notice>, silent: bool, force: bool) {
    thread::spawn(move || {
        let result = engine
            .check_for_updates(force)
            .map_err(|err| err.to_string());
        let _ = sender.send(Notice::UpdateCheck { result, silent });
    });
}

/// Spawn a worker that downloads and swaps in a release binary.
fn spawn_install(
    engine: Arc<Engine>,
    sender: Sender<Notice>,
    url: String,
    checksum: Option<String>,
) {
    thread::spawn(move || {
        let result = engine
            .download_and_install(&url, checksum.as_deref())
            .map_err(|err| err.to_string());
        let _ = sender.send(Notice::Installed(result));
    });
}

/// The tray daemon: tray icon, clipboard watcher, menu dispatch, updater.
fn run_daemon(options: &Options) -> Result<u8, String> {
    cleanup_old_binaries();
    let (engine, config_warning, upgraded) = open_engine(options)?;
    let engine = Arc::new(engine);
    let _lock = acquire_lock(&engine)?;

    // macOS needs AppKit initialised before the tray icon exists, so the run
    // loop gets one slice first. Other platforms have nothing to pump yet.
    #[cfg(target_os = "macos")]
    tray::pump();

    let tray = Tray::build(&engine).map_err(|err| err.to_string())?;
    #[cfg(target_os = "windows")]
    set_dialog_parent(tray.window_handle());
    let autostart = Autostart::new();
    let startup_enabled = autostart.is_enabled();
    tray.set_startup_checked(startup_enabled);
    // A winget upgrade or a download from the releases page leaves the old
    // startup entry pointing at the copy that used to be installed. That copy
    // then starts with Windows, the new one exits with "already running", and
    // the tray the user sees is the old build. Point the entry at this binary.
    if startup_enabled {
        if let Err(err) = autostart.enable() {
            eprintln!("warning: could not refresh the startup entry: {err}");
        }
    }

    // A config file that could not be read is reported once, in a dialog: on
    // Windows there is no console to print to, and silently running on defaults
    // would look like the user's settings vanished.
    if let Some(warning) = config_warning {
        message("Configuration", &warning);
    }

    // One system notification for a new version: never on a first install, and
    // never twice for the same version.
    let notified = engine.config().notified_version;
    if purelink::should_announce_update(&notified, upgraded, APP_VERSION) {
        #[cfg(target_os = "windows")]
        let handle: Option<isize> = Some(tray.window_handle());
        #[cfg(not(target_os = "windows"))]
        let handle: Option<isize> = None;
        notify_update(handle);
    }
    if notified != APP_VERSION {
        let _ = engine.mutate_config(|config| config.notified_version = APP_VERSION.to_string());
    }

    let (sender, receiver) = mpsc::channel::<Notice>();
    // Silent and not forced: a new release never interrupts a launch, and one
    // the user already declined is not offered again until they ask.
    spawn_update_check(Arc::clone(&engine), sender.clone(), true, false);

    let ticker_engine = Arc::clone(&engine);
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(7 * 24 * 60 * 60));
        if let Err(err) = ticker_engine.update_rules(Duration::from_secs(10)) {
            eprintln!("rules update failed: {err}");
        }
    });

    let mut paused = false;
    let mut last_text = read_clipboard().unwrap_or_default();
    let mut last_seen = Instant::now();
    let mut next_clipboard = Instant::now();
    let mut next_sync = Instant::now() + Duration::from_millis(250);

    loop {
        tray::pump();

        while let Some(action) = Tray::next_action() {
            if let Some(code) = handle_action(
                action,
                &engine,
                &tray,
                &autostart,
                &sender,
                &mut paused,
                &mut last_text,
            ) {
                return Ok(code);
            }
        }

        while let Ok(notice) = receiver.try_recv() {
            if let Some(code) = show_notice(notice, &engine, &tray, &sender) {
                return Ok(code);
            }
        }

        let now = Instant::now();
        if !paused && now >= next_clipboard {
            next_clipboard = now + Duration::from_millis(500);
            if let Some(text) = read_clipboard() {
                let now = Instant::now();
                if !text.is_empty()
                    && (text != last_text || now - last_seen >= Duration::from_secs(1))
                {
                    last_seen = now;
                    let result = engine.process(&text);
                    if result.text != text {
                        write_clipboard(&result.text);
                        last_text = result.text.clone();
                        tray.sync_history(&engine.config().history);
                        if engine.config().sound {
                            beep();
                        }
                    } else {
                        last_text = text;
                    }
                }
            }
        }

        if Instant::now() >= next_sync {
            next_sync = Instant::now() + Duration::from_millis(250);
            tray.sync(&engine.config());
        }

        thread::sleep(Duration::from_millis(25));
    }
}

/// Show a worker notice, returning an exit code when the daemon must stop.
fn show_notice(
    notice: Notice,
    engine: &Arc<Engine>,
    tray: &Tray,
    sender: &Sender<Notice>,
) -> Option<u8> {
    match notice {
        Notice::Info { title, body } => {
            message(&title, &body);
            beep();
        }
        Notice::Error { title, body } => message(&title, &body),
        Notice::UpdateCheck { result, silent } => {
            match result {
                Err(err) => {
                    if !silent {
                        message_error(
                            "Update Error",
                            &format!("Failed to check for updates: {err}"),
                        );
                    }
                }
                Ok(UpdateCheck::UpToDate { current }) => {
                    if !silent {
                        message(
                            "Up to Date",
                            &format!("You are on the latest version ({current})."),
                        );
                    }
                }
                Ok(UpdateCheck::Skipped { latest }) => {
                    if !silent {
                        message_error("Update Error", &format!("Release {latest} was skipped."));
                    }
                }
                Ok(UpdateCheck::Available {
                    current,
                    latest,
                    asset,
                    checksum,
                }) => {
                    // The startup check only records what it found. Asking the
                    // question is the job of the explicit menu entry, so a
                    // freshly installed build is never greeted by a dialog.
                    if silent {
                        // No dialog at startup, but the user has to be able to
                        // find out: the tray tooltip carries the notice until
                        // "Check for App Updates" is used.
                        eprintln!("update available: {current} -> {latest}");
                        tray.set_update_available(&latest);
                        return None;
                    }
                    let body = format!(
                        "You are on {current}. Update {latest} is available.\nDo you want to download and install it now?"
                    );
                    if !confirm("Update Available", &body) {
                        let _ = engine.skip_version(&latest);
                        return None;
                    }
                    match asset {
                        Some(asset) => spawn_install(
                            Arc::clone(engine),
                            sender.clone(),
                            asset.browser_download_url,
                            checksum,
                        ),
                        None => message_error(
                            "Update Error",
                            &format!(
                                "No compatible binary found for {} in this release.",
                                purelink::host_target()
                            ),
                        ),
                    }
                }
            }
        }
        Notice::Installed(result) => match result {
            Ok(exe) => {
                let _ = ProcessCommand::new(&exe)
                    .args(std::env::args_os().skip(1))
                    .env(RESTART_ENV, "1")
                    .spawn();
                return Some(0);
            }
            Err(err) => message_error("Update Error", &format!("Failed to install update: {err}")),
        },
    }
    None
}

/// Apply one menu action.
fn handle_action(
    action: Action,
    engine: &Arc<Engine>,
    tray: &Tray,
    autostart: &Autostart,
    sender: &Sender<Notice>,
    paused: &mut bool,
    last_text: &mut String,
) -> Option<u8> {
    match action {
        Action::TogglePause => {
            *paused = !*paused;
            tray.set_paused(*paused);
            tray.set_status_text(if *paused {
                "Status: Paused"
            } else {
                "Status: Active"
            });
        }
        Action::HistoryItem(index) => {
            let config = engine.config();
            if let Some(entry) = config.history.get(index) {
                write_clipboard(entry);
                if config.sound {
                    beep();
                }
            }
        }
        Action::WhatsApp => {
            if let Some(text) = read_clipboard() {
                if let Ok(link) = whatsapp_link(&text) {
                    write_clipboard(&link);
                    beep();
                }
            }
        }
        Action::Telegram => {
            if let Some(text) = read_clipboard() {
                if let Ok(link) = telegram_link(&text) {
                    write_clipboard(&link);
                    beep();
                }
            }
        }
        Action::UpdateFilters => spawn_rules_update(Arc::clone(engine), sender.clone()),
        Action::CheckUpdates => spawn_update_check(Arc::clone(engine), sender.clone(), false, true),
        Action::ReleaseNotes => {
            open_target(RELEASE_NOTES_URL);
            // Opening the notes is the acknowledgement, so the marker clears
            // here and stays cleared for this version.
            if engine.config().acknowledged_version != APP_VERSION {
                let _ = engine
                    .mutate_config(|config| config.acknowledged_version = APP_VERSION.to_string());
                tray.sync(&engine.config());
            }
        }
        Action::OpenProject => open_target(PROJECT_URL),
        Action::ToggleYoutubeShorts => {
            toggle_flag(engine, |config| &mut config.youtube_shorts, false);
            tray.sync(&engine.config());
        }
        Action::ToggleCloudBoost => {
            toggle_flag(engine, |config| &mut config.cloud_boost, true);
            tray.sync(&engine.config());
        }
        Action::ToggleCommands => {
            toggle_flag(
                engine,
                |config| &mut config.enable_clipboard_commands,
                false,
            );
            tray.sync(&engine.config());
        }
        Action::ClearData => {
            let _ = engine.mutate_config(|config| {
                config.total_cleaned = 0;
                config.history.clear();
            });
            tray.sync(&engine.config());
            message("Data Cleared", "Cleaned count and history have been reset.");
        }
        Action::ToggleWslMode => {
            toggle_flag(engine, |config| &mut config.wsl_mode, true);
            tray.sync(&engine.config());
        }
        Action::ConvertWsl => deliver(clipboard_text().and_then(|text| {
            let converted = convert_to_wsl(&text);
            if converted != text {
                return Ok(converted);
            }
            // Only claim it is already converted when it really is: every word
            // on the clipboard used to be told it was a WSL path.
            if is_wsl_path(&text) {
                Err("That text is already a WSL path.".to_string())
            } else {
                Err("That text is not a Windows path, so there is nothing to convert.".to_string())
            }
        })),
        Action::Base64Encode => deliver(clipboard_text().map(|text| encode_base64(&text))),
        Action::Base64Decode => deliver(
            clipboard_text().and_then(|text| decode_base64(&text).map_err(|err| err.to_string())),
        ),
        Action::GenerateUuid => deliver(Ok(generate_uuid())),
        Action::UrlEncode => deliver(clipboard_text().map(|text| url_encode(&text))),
        Action::UrlDecode => deliver(
            clipboard_text().and_then(|text| url_decode(&text).map_err(|err| err.to_string())),
        ),
        Action::FormatJson => deliver(
            clipboard_text().and_then(|text| format_json(&text).map_err(|err| err.to_string())),
        ),
        Action::UnixTimestamp => deliver(Ok(unix_timestamp())),
        Action::DecodeJwt => deliver(
            clipboard_text()
                .and_then(|text| decode_jwt_payload(&text).map_err(|err| err.to_string())),
        ),
        Action::ToggleSound => {
            toggle_flag(engine, |config| &mut config.sound, true);
            tray.sync(&engine.config());
        }
        Action::ToggleUnshorten => {
            toggle_flag(engine, |config| &mut config.unshorten, true);
            tray.sync(&engine.config());
        }
        Action::ToggleStartup => {
            if autostart.is_enabled() {
                match autostart.disable() {
                    Ok(()) => {
                        tray.set_startup_checked(false);
                        message(
                            "Startup Disabled",
                            "PureLink will no longer run on startup.",
                        );
                        beep();
                    }
                    Err(err) => message("Error", &format!("Failed to disable startup: {err}")),
                }
            } else {
                match autostart.enable() {
                    Ok(()) => {
                        tray.set_startup_checked(true);
                        message(
                            "Startup Enabled",
                            "PureLink will now run automatically when you log in.",
                        );
                        beep();
                    }
                    Err(err) => message("Error", &format!("Failed to enable startup: {err}")),
                }
            }
        }
        Action::OpenConfig => open_target(&engine.config_path().display().to_string()),
        Action::Quit => {
            let _ = engine.save();
            return Some(0);
        }
    }
    // Keep the watcher from re-cleaning what the tray just wrote.
    if let Some(text) = read_clipboard() {
        *last_text = text;
    }
    None
}

/// Flip a boolean setting, beeping when it is switched on.
fn toggle_flag<F>(engine: &Engine, field: F, beep_on_enable: bool)
where
    F: Fn(&mut Config) -> &mut bool,
{
    let mut enabled = false;
    let _ = engine.mutate_config(|config| {
        let slot = field(config);
        *slot = !*slot;
        enabled = *slot;
    });
    if enabled && beep_on_enable {
        beep();
    }
}

/// Human-readable description of the current platform, for diagnostics.
#[allow(dead_code)]
fn platform_label() -> String {
    format!("{}/{}", std::env::consts::OS, purelink::host_target())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_bare_url_means_clean() {
        let (_, command) = parse(&args(&["https://example.com/?utm_source=x"])).expect("parsed");
        assert_eq!(
            command,
            Command::Clean(vec!["https://example.com/?utm_source=x".to_string()])
        );
    }

    #[test]
    fn stdin_lines_are_split_into_entries() {
        let split =
            split_input_lines("https://a.com/?utm_source=x\n\nhttps://b.com/?utm_source=y\r\n  \n");
        assert_eq!(
            split,
            vec!["https://a.com/?utm_source=x", "https://b.com/?utm_source=y"]
        );
        assert!(split_input_lines("\n\n").is_empty());
    }

    #[test]
    fn no_arguments_starts_the_daemon() {
        let (options, command) = parse(&args(&[])).expect("parsed");
        assert_eq!(command, Command::Tray);
        assert!(!options.clipboard);
    }

    #[test]
    fn flags_can_come_before_or_after_the_command() {
        let (options, command) = parse(&args(&["--json", "clean", "hello"])).expect("parsed");
        assert!(options.json);
        assert_eq!(command, Command::Clean(vec!["hello".to_string()]));

        let (options, command) = parse(&args(&["clean", "hello", "--clipboard"])).expect("parsed");
        assert!(options.clipboard);
        assert_eq!(command, Command::Clean(vec!["hello".to_string()]));
    }

    #[test]
    fn config_dir_is_captured() {
        let (options, _) = parse(&args(&["--config-dir", "/tmp/x", "tray"])).expect("parsed");
        assert_eq!(options.config_dir, Some(PathBuf::from("/tmp/x")));
    }

    #[test]
    fn unknown_flags_and_commands_are_rejected() {
        assert!(parse(&args(&["--nope"])).is_err());
        assert!(parse(&args(&["frobnicate"])).is_err());
        assert!(parse(&args(&["--config-dir"])).is_err());
    }

    #[test]
    fn subcommands_are_parsed() {
        assert_eq!(
            parse(&args(&["config", "set", "sound", "false"]))
                .expect("parsed")
                .1,
            Command::Config(ConfigCommand::Set("sound".to_string(), "false".to_string()))
        );
        assert_eq!(
            parse(&args(&["rules", "update"])).expect("parsed").1,
            Command::Rules(RulesCommand::Update)
        );
        assert_eq!(
            parse(&args(&["update", "install"])).expect("parsed").1,
            Command::Update(UpdateCommand::Install)
        );
        assert_eq!(
            parse(&args(&["jwt", "a.b.c"])).expect("parsed").1,
            Command::Jwt("a.b.c".to_string())
        );
    }

    #[test]
    fn a_bare_mnt_drive_is_a_wsl_path() {
        assert!(is_wsl_path("/mnt/c"));
        assert!(is_wsl_path("/mnt/c/Users/ahmed"));
        assert!(is_wsl_path("  /mnt/d  "));
        assert!(!is_wsl_path("/mnt/"));
        assert!(!is_wsl_path("/mnt/1/x"));
        assert!(!is_wsl_path("/media/c"));
        assert!(!is_wsl_path("C:/Users/ahmed"));
    }

    #[test]
    fn config_values_can_be_read_and_written() {
        let mut config = Config::default();
        assert_eq!(config_value(&config, "cloud_boost").unwrap(), "true");
        assert!(apply_config_value(&mut config, "cloud_boost", "false").unwrap());
        assert!(!config.cloud_boost);
        assert!(apply_config_value(&mut config, "ignore_list", "a, b").unwrap());
        assert_eq!(config.ignore_list, vec!["a".to_string(), "b".to_string()]);
        assert!(config_value(&config, "nope").is_err());
        // Setting the value it already has changes nothing and says so.
        assert!(!apply_config_value(&mut config, "cloud_boost", "false").unwrap());
        // Unknown and application-owned keys are refused instead of ignored.
        assert!(apply_config_value(&mut config, "nope", "1").is_err());
        assert!(apply_config_value(&mut config, "total_cleaned", "0").is_err());
        assert!(apply_config_value(&mut config, "history", "x").is_err());
    }
}

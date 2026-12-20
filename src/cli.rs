//! Command line surface: argument parsing and the one-shot commands.
//!
//! PureLink v3.0.0 had no command line: it only ran as a tray daemon. This
//! module adds a small, dependency-free argument parser on top of the same
//! engine, for interactive and one-shot use beside the daemon. Every cleaning rule, smart command and developer tool exposed here is
//! the one the tray uses, so a one-shot run and a clipboard run cannot drift
//! apart.
//!
//! ```text
//! purelink                       # tray daemon
//! purelink clean "https://x/?utm_source=a"
//! purelink command "!wa +201098245058"
//! purelink config set unshorten true
//! ```

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use purelink::{
    convert_to_wsl, decode_base64, decode_jwt_payload, encode_base64, format_json, telegram_link,
    unix_timestamp, url_decode, url_encode, whatsapp_link, CleanKind, Config, Engine, UpdateCheck,
    APP_NAME, APP_VERSION,
};

use crate::daemon::{run_daemon, running_copy, LockOwner, ALREADY_RUNNING};
use crate::platform::{
    attach_console, message_and_wait, read_clipboard, started_from_a_terminal, warn,
    write_clipboard_for,
};
use crate::session::{open_engine, Options};

/// How long `--copy` keeps serving the clipboard before the command exits.
///
/// The daemon holds its handle for as long as it runs; a one-shot command cannot,
/// and on X11 and Wayland the content is served by the process that set it. Long
/// enough for a clipboard manager to take it over (it does so in milliseconds)
/// and for a paste made in that window to be answered, short enough that the
/// command still returns at once.
const COPY_HOLD: Duration = Duration::from_millis(500);

const EXIT_FAILURE: u8 = 1;

const EXIT_USAGE: u8 = 2;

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
    --startup            Passed by the login entry: a start at login never shows a dialog
";

/// The help for one command: the usage lines that cover it, then the options.
///
/// Answers `None` for a word the usage text does not cover, so the caller prints
/// the whole thing rather than nothing.
fn command_help(name: &str) -> Option<String> {
    let name = match name {
        "daemon" => "tray",
        "whatsapp" => "wa",
        "telegram" => "tg",
        "base64encode" => "b64e",
        "base64decode" => "b64d",
        other => other,
    };
    let mut text = String::from("PureLink - privacy guard and clipboard cleaner\n\nUSAGE:\n");
    let mut matched = false;
    for line in USAGE.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("purelink ") {
            if rest.split_whitespace().next() == Some(name) {
                matched = true;
                text.push_str(line);
                text.push('\n');
            }
        }
    }
    if !matched {
        return None;
    }
    text.push_str("\nOPTIONS:\n");
    for line in USAGE
        .lines()
        .skip_while(|line| !line.starts_with("OPTIONS:"))
        .skip(1)
    {
        text.push_str(line);
        text.push('\n');
    }
    Some(text)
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
    Jwt(Vec<String>),
    Wsl(Vec<String>),
    Config(ConfigCommand),
    Rules(RulesCommand),
    Update(UpdateCommand),
    Version,
    /// Help for one command, or the whole usage text when there is no command.
    Help(Option<String>),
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
    let mut wants_help = false;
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
            // Written into the login entry, never typed by a person. It is what
            // tells a start at login apart from a double-click, which is the one
            // difference that decides whether a lost lock shows a dialog.
            "--startup" => options.startup = true,
            // Remembered rather than pushed into the positional list: putting
            // "help" in front threw away the command it was asked about, so
            // `purelink clean --help` printed the whole usage text.
            "-h" | "--help" => wants_help = true,
            "-V" | "--version" => positional.insert(0, "version".to_string()),
            other if other.starts_with("--") => {
                return Err(format!("unknown option: {other}"));
            }
            other => positional.push(other.to_string()),
        }
        index += 1;
    }

    if wants_help {
        return Ok((options, Command::Help(positional.first().cloned())));
    }

    let (name, rest) = match positional.split_first() {
        Some((name, rest)) => (name.as_str(), rest.to_vec()),
        None => return Ok((options, Command::Tray)),
    };

    let command = match name {
        // A bare link is the most natural thing to paste after the binary name,
        // so it means `clean` rather than an unknown command.
        link if has_http_scheme(link) => Command::Clean(positional.clone()),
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
        "jwt" => Command::Jwt(rest),
        "wsl" => Command::Wsl(rest),
        "config" => Command::Config(parse_config(&rest)?),
        "rules" => Command::Rules(parse_rules(&rest)?),
        "update" => Command::Update(parse_update(&rest)?),
        "version" => Command::Version,
        "help" => Command::Help(rest.first().cloned()),
        other => return Err(format!("unknown command: {other}")),
    };
    Ok((options, command))
}

/// Whether the word starts with an http or https scheme, in any case.
fn has_http_scheme(word: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        word.get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    })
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
            warn(&format!("error: {message}"));
            warn("");
            let _ = write!(io::stderr(), "{USAGE}");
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
                // Two launches have to stay quiet, and they are the ones nobody
                // is watching: a start from the login entry (the entry passes
                // --startup, so it is not a guess) and a process another copy
                // started for itself. A dialog at login is exactly the kind of
                // thing a tray app must never do.
                let quiet = options.startup || is_replacement();
                if quiet {
                    if started_from_a_terminal() {
                        warn(ALREADY_RUNNING);
                    }
                    return ExitCode::SUCCESS;
                }
                // A person started this copy while another one is running.
                // Nothing on screen says so, and the running copy may be a
                // different build in a different folder, so the message names it.
                let text = already_running_message(&options);
                if started_from_a_terminal() {
                    warn(&text);
                } else {
                    message_and_wait(APP_NAME, &text);
                }
                return ExitCode::SUCCESS;
            }
            warn(&format!("error: {message}"));
            // A daemon that cannot start has no terminal to complain on: the
            // window is the only place the user will see it.
            //
            // A replacement started by a running daemon is the exception: it holds
            // the single-instance lock while it starts, and a modal box would hold
            // it for as long as nobody dismisses it, so the next launch would be
            // told the app is already running. It writes to stderr and exits,
            // which is what lets the process that started it take the lock back.
            if daemon && !is_replacement() {
                // Waited for: the process ends here, and a dialog on a thread
                // would go with it.
                message_and_wait(APP_NAME, &message);
            }
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn dispatch(options: &Options, command: &Command) -> Result<u8, String> {
    match command {
        Command::Help(about) => {
            let text = about
                .as_deref()
                .and_then(command_help)
                .unwrap_or_else(|| USAGE.to_string());
            let _ = write!(io::stdout().lock(), "{text}");
            Ok(0)
        }
        Command::Version => {
            emit(&format!("{APP_NAME} {APP_VERSION}"))?;
            Ok(0)
        }
        Command::Tray => run_daemon(options),
        _ => {
            let (engine, warning, _) = open_engine(options)?;
            if let Some(warning) = warning {
                warn(&format!("warning: {warning}"));
            }
            run_once(&engine, options, command)
        }
    }
}

/// Split a stdin payload into the entries to clean, one per non-empty line.
fn split_input_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim_end_matches('\r').trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

/// Whether this process was started by a running daemon rather than by a person.
fn is_replacement() -> bool {
    std::env::var_os("PURELINK_RESTART").is_some()
        || std::env::var_os("PURELINK_CLIPBOARD_RESTART").is_some()
}

/// What to tell someone who started a second copy by hand.
///
/// Whoever clicks has no idea another copy exists - that is the whole problem -
/// so the box names the copy that is running, where it is, and the settings
/// folder both copies share. When the running copy is an older build that does
/// not record itself, the message says so rather than leaving a blank.
fn already_running_message(options: &Options) -> String {
    let this = std::env::current_exe()
        .map(|exe| exe.display().to_string())
        .unwrap_or_else(|_| APP_NAME.to_string());
    let mut text =
        format!("PureLink is already running.\n\nThe copy you just started:\n  {this}\n\n");
    if let Some(running) = running_copy(options) {
        match &running.owner {
            LockOwner::Named(exe) if exe.display().to_string() != this => {
                text.push_str(&format!(
                    "The copy that is running:\n  {}\n\n",
                    exe.display()
                ));
            }
            LockOwner::Named(_) => text.push_str("The copy that is running is this same build.\n\n"),
            LockOwner::NotRecorded => text.push_str(
                "The copy that is running was started by an older build, so it does not name itself here.\n\n",
            ),
            // Something was written and cannot be believed - a half-written file,
            // a file another program owns, a file someone edited. Saying "an older
            // build" here would be a claim the file does not support.
            LockOwner::Unreadable => text.push_str(
                "The copy that is running did not leave a name this build can read, so its path is unknown.\n\n",
            ),
        }
        text.push_str(&format!(
            "Both copies read the same settings folder:\n  {}\n\n",
            running.config_dir.display()
        ));
    }
    text.push_str(
        "Click the PureLink tray icon to use the running copy - it may be hidden behind the overflow arrow. To start this copy instead, quit the other one first.",
    );
    text
}

/// Write one line to stdout, treating a closed pipe as success.
///
/// `println!` panics when the reader has gone - `purelink config show | head -2`
/// did, with exit 101 - and the release profile is `panic = "abort"`, so that was
/// a crash rather than the quiet exit a filter in a pipeline should get.
fn emit(text: &str) -> Result<(), String> {
    let mut out = io::stdout().lock();
    match writeln!(out, "{text}") {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(format!("cannot write to stdout: {err}")),
    }
}

/// Everything a `clean` run should process, in order.
///
/// A copied paragraph is one entry, while a piped script is one entry per line.
fn clean_inputs(options: &Options, words: &[String]) -> Result<Vec<String>, String> {
    if !words.is_empty() {
        return Ok(vec![words.join(" ")]);
    }
    Ok(entries_from(gathered_input(options)?))
}

/// The entries a `clean` run should process, for the input it was given.
///
/// One entry for a copied paragraph, whatever it looks like: `--copy` has one
/// result to copy, `--json` one object to print and `--explain` one block. One
/// entry per line for a piped script.
fn entries_from(source: Source) -> Vec<String> {
    match source {
        Source::Clipboard(text) => vec![text],
        Source::Stdin(text) => split_input_lines(&text),
    }
}

/// The text one command works on.
fn input_text(options: &Options, words: &[String]) -> Result<String, String> {
    if !words.is_empty() {
        return Ok(words.join(" "));
    }
    Ok(gathered_input(options)?
        .text()
        .trim_end_matches('\n')
        .to_string())
}

/// Where a command's input came from, when it was not given as words.
///
/// The two sources are not interchangeable: a piped script is a list of entries,
/// while a copied paragraph is one entry even when it holds line breaks.
enum Source {
    Clipboard(String),
    Stdin(String),
}

impl Source {
    fn text(self) -> String {
        match self {
            Self::Clipboard(text) | Self::Stdin(text) => text,
        }
    }
}

/// The input a command did not get as words: the clipboard, or stdin.
fn gathered_input(options: &Options) -> Result<Source, String> {
    if options.clipboard {
        return read_clipboard()
            .map(Source::Clipboard)
            .ok_or_else(|| "cannot read the clipboard".to_string());
    }
    let mut text = String::new();
    io::stdin()
        .lock()
        .read_to_string(&mut text)
        .map_err(|err| format!("cannot read stdin: {err}"))?;
    Ok(Source::Stdin(text))
}

/// Print a result, and copy it back to the clipboard when `--copy` asks for it.
fn print_result(options: &Options, value: &str, kind: CleanKind) -> Result<u8, String> {
    if options.json {
        let payload = serde_json::json!({
            "output": value,
            "kind": format!("{kind:?}"),
        });
        emit(&format!("{payload}"))?;
    } else {
        emit(value)?;
    }
    if options.copy && value.is_empty() {
        return Err("there was nothing to copy".to_string());
    }
    if options.copy && !write_clipboard_for(value, COPY_HOLD) {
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
            // `--copy` with nothing to copy is a failure, and the tray says so
            // too: an empty pipe must not exit 0 having printed and copied
            // nothing.
            if inputs.is_empty() && options.copy {
                return Err("there was nothing to copy".to_string());
            }
            // `--copy` records the link only once the copy worked, like the daemon:
            // a refused copy leaves nothing in Recent History.
            let copy = options.copy;
            let original = inputs.first().cloned().unwrap_or_default();
            let results = if copy {
                engine.clean_batch_unrecorded(&inputs)
            } else {
                engine.clean_batch(&inputs)
            };
            for (result, notes) in results {
                if options.explain {
                    if options.json {
                        let payload = serde_json::json!({
                            "output": result.text,
                            "kind": format!("{:?}", result.kind),
                            "notes": notes,
                        });
                        emit(&format!("{payload}"))?;
                    } else {
                        emit(&result.text)?;
                        if notes.is_empty() {
                            emit("  nothing to change")?;
                        }
                        for note in &notes {
                            emit(&format!("  {note}"))?;
                        }
                    }
                    // `--copy` asked for the result on the clipboard, and the
                    // explanation goes to the screen: both happen. An empty result
                    // is the one case `print_result` refuses, and it refuses it
                    // here too - copying nothing over whatever the clipboard held
                    // is not what `--copy` asked for.
                    if options.copy && result.text.is_empty() {
                        return Err("there was nothing to copy".to_string());
                    }
                    if options.copy && !write_clipboard_for(&result.text, COPY_HOLD) {
                        return Err("cannot write to the clipboard".to_string());
                    }
                    if copy {
                        engine.record_written(&result, &original);
                    }
                    continue;
                }
                print_result(options, &result.text, result.kind)?;
                if copy {
                    // `print_result` returns only when the copy it was asked for
                    // worked.
                    engine.record_written(&result, &original);
                }
            }
            Ok(0)
        }
        Command::Smart(words) => {
            let input = input_text(options, words)?;
            match engine.handle_command(input.trim()) {
                Some(result) => print_result(options, &result, CleanKind::SmartCommand),
                None => Err(format!("not a recognised command: {}", input.trim())),
            }
        }
        Command::Whatsapp(words) => {
            let input = input_text(options, words)?;
            let link = whatsapp_link(&input).map_err(|err| err.to_string())?;
            print_result(options, &link, CleanKind::SmartCommand)
        }
        Command::Telegram(words) => {
            let input = input_text(options, words)?;
            let link = telegram_link(&input).map_err(|err| err.to_string())?;
            print_result(options, &link, CleanKind::SmartCommand)
        }
        Command::Base64Encode(words) => {
            let input = input_text(options, words)?;
            print_result(options, &encode_base64(&input), CleanKind::SmartCommand)
        }
        Command::Base64Decode(words) => {
            let input = input_text(options, words)?;
            let decoded = decode_base64(&input).map_err(|err| err.to_string())?;
            print_result(options, &decoded, CleanKind::SmartCommand)
        }
        Command::UrlEncode(words) => {
            let input = input_text(options, words)?;
            print_result(options, &url_encode(&input), CleanKind::SmartCommand)
        }
        Command::UrlDecode(words) => {
            let input = input_text(options, words)?;
            let decoded = url_decode(&input).map_err(|err| err.to_string())?;
            print_result(options, &decoded, CleanKind::SmartCommand)
        }
        Command::Json(words) => {
            let input = input_text(options, words)?;
            let formatted = format_json(&input).map_err(|err| err.to_string())?;
            print_result(options, &formatted, CleanKind::SmartCommand)
        }
        Command::Timestamp => print_result(options, &unix_timestamp(), CleanKind::SmartCommand),
        // Both take their input the way every other tool does, so `--clipboard`
        // and a pipe reach them too: `--clipboard jwt` prints the token, not an
        // empty line.
        Command::Jwt(words) => {
            let token = input_text(options, words)?;
            let payload = decode_jwt_payload(&token).map_err(|err| err.to_string())?;
            print_result(options, &payload, CleanKind::SmartCommand)
        }
        Command::Wsl(words) => {
            let path = input_text(options, words)?;
            let converted = convert_to_wsl(&path);
            print_result(options, &converted, CleanKind::WindowsPath)
        }
        Command::Config(action) => run_config(engine, options, action),
        Command::Rules(action) => run_rules(engine, options, action),
        Command::Update(action) => run_update(engine, options, action),
        // dispatch answers the tray, help and version itself; the compiler still
        // needs an arm to see this match as exhaustive.
        _ => Ok(0),
    }
}

fn run_config(engine: &Engine, options: &Options, action: &ConfigCommand) -> Result<u8, String> {
    match action {
        ConfigCommand::Show => {
            let text =
                serde_json::to_string_pretty(&engine.config()).map_err(|err| err.to_string())?;
            emit(&text)?;
            Ok(0)
        }
        ConfigCommand::Path => {
            emit(&format!("{}", engine.config_path().display()))?;
            Ok(0)
        }
        ConfigCommand::Get(key) => {
            let config = engine.config();
            let value = config_value(&config, key)?;
            emit(&value)?;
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
            if options.json {
                // Every other command emits an object with --json; this one
                // printed nothing at all.
                emit(&serde_json::json!({ "key": key, "changed": changed }).to_string())?;
            } else if changed {
                emit(&format!("{key} updated"))?;
            } else {
                emit(&format!("{key} unchanged"))?;
            }
            Ok(0)
        }
        ConfigCommand::Reset => {
            let defaults = Config::default();
            engine
                .mutate_config(|config| *config = defaults.clone())
                .map_err(|err| err.to_string())?;
            emit("configuration reset to defaults")?;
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
                emit(&format!("{rules}"))?;
            } else {
                for rule in engine.rules() {
                    emit(&rule)?;
                }
            }
            Ok(0)
        }
        RulesCommand::Path => {
            emit(&format!("{}", engine.rules_path().display()))?;
            Ok(0)
        }
        RulesCommand::Update => {
            engine
                .update_rules(Duration::from_secs(10))
                .map_err(|err| err.to_string())?;
            emit(&format!("rules updated ({} entries)", engine.rules().len()))?;
            Ok(0)
        }
    }
}

fn run_update(engine: &Engine, _options: &Options, action: &UpdateCommand) -> Result<u8, String> {
    // `check` is a question: a release the user already declined comes back as
    // skipped and the answer says so. `install` is an instruction, so it looks
    // at the release whatever was declined before.
    let force = matches!(action, UpdateCommand::Install);
    let check = engine
        .check_for_updates(force)
        .map_err(|err| err.to_string())?;
    match check {
        UpdateCheck::UpToDate { current } => {
            emit(&format!("up to date ({current})"))?;
            Ok(0)
        }
        UpdateCheck::Skipped { latest } => {
            emit(&format!("release {latest} was skipped"))?;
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
                emit(&format!("update available: {current} -> {latest}"))?;
                emit(&asset.browser_download_url)?;
                return Ok(0);
            }
            let path = engine
                .download_and_install(&asset.browser_download_url, checksum.as_deref())
                .map_err(|err| err.to_string())?;
            emit(&format!("installed {latest} at {}", path.display()))?;
            emit("restart PureLink to run the new version")?;
            Ok(0)
        }
    }
}

/// Split a comma-separated setting into its entries, dropping the blanks.
fn parse_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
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
        "rules_updated_at" => config.rules_updated_at.to_string(),
        other => return Err(format!("unknown config key: {other}")),
    };
    Ok(value)
}

/// Apply one `config set`.
///
/// Returns whether anything actually changed, and refuses keys that do not
/// exist and keys the application owns, so `config set` cannot print "updated"
/// for something it did not write.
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
        "ignore_list" => config.ignore_list = parse_list(value),
        "extra_blocklist" => config.extra_blocklist = parse_list(value),
        "extra_prefixes" => config.extra_prefixes = parse_list(value),
        "total_cleaned" | "history" | "rules_updated_at" => {
            return Err(format!(
                "{key} is read-only: PureLink keeps it up to date itself"
            ))
        }
        other => return Err(format!("unknown config key: {other}")),
    }
    Ok(*config != before)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_help_for_one_command_is_that_command() {
        let text = command_help("clean").expect("help for clean");
        assert!(text.contains("purelink clean [TEXT...]"));
        assert!(text.contains("purelink clean --explain"));
        assert!(!text.contains("purelink json"));
        assert!(text.contains("--copy"));
        // An alias asks for the help of the name it stands for.
        assert_eq!(command_help("whatsapp"), command_help("wa"));
        // A word the usage text does not cover gets the whole thing instead.
        assert_eq!(command_help("frobnicate"), None);
    }

    #[test]
    fn help_after_a_command_keeps_the_command() {
        let (_, command) = parse(&args(&["clean", "--help"])).expect("parsed");
        assert_eq!(command, Command::Help(Some("clean".to_string())));
        let (_, command) = parse(&args(&["--help"])).expect("parsed");
        assert_eq!(command, Command::Help(None));
    }

    #[test]
    fn a_bare_url_means_clean() {
        let (_, command) = parse(&args(&["https://example.com/?utm_source=x"])).expect("parsed");
        assert_eq!(
            command,
            Command::Clean(vec!["https://example.com/?utm_source=x".to_string()])
        );
        // The scheme is case-insensitive here too, or the parser refuses a link
        // the engine would clean.
        let (_, command) = parse(&args(&["HTTPS://EXAMPLE.COM/A?UTM_SOURCE=X"])).expect("parsed");
        assert_eq!(
            command,
            Command::Clean(vec!["HTTPS://EXAMPLE.COM/A?UTM_SOURCE=X".to_string()])
        );
        assert!(parse(&args(&["Http://example.com"])).is_ok());
    }

    #[test]
    fn a_clipboard_paragraph_is_one_entry_while_stdin_is_split() {
        // The rule the round-4 regression broke, tested where it is applied.
        let paragraph = "first line\nsecond line\n";
        assert_eq!(
            entries_from(Source::Clipboard(paragraph.to_string())),
            vec![paragraph]
        );
        assert_eq!(
            entries_from(Source::Stdin(paragraph.to_string())),
            vec!["first line", "second line"]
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
            Command::Jwt(vec!["a.b.c".to_string()])
        );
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

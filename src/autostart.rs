//! Startup registration: a launchd agent on macOS, an XDG desktop entry on the
//! other Unix systems, a Run key on Windows.

#[cfg(not(target_os = "windows"))]
use std::io;
use std::path::{Path, PathBuf};

use purelink::APP_NAME;

#[cfg(any(target_os = "windows", target_os = "macos"))]
use crate::platform::quiet_command;

/// The launchd label of the macOS login item.
#[cfg(target_os = "macos")]
const LAUNCH_AGENT_LABEL: &str = "com.ahmedsamy.purelink";

/// The argument every login entry passes, so a start at login is recognisable.
const STARTUP_ARGUMENT: &str = "--startup";

/// Escape the characters an XML text node cannot carry raw.
#[cfg(any(target_os = "macos", test))]
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The login entry itself: the name it registers under and the binary it starts.
pub(crate) struct Autostart {
    /// The name the entry registers under: the desktop entry's `Name=` and the
    /// Run key's value name. macOS registers by label, so it has no use for it.
    #[cfg(not(target_os = "macos"))]
    name: String,
    exec: PathBuf,
    /// The config directory in use. It does not move the entry - the XDG spec
    /// reads only `$XDG_CONFIG_HOME/autostart`, and the Run key and the launch
    /// agent have fixed homes too - it is passed to the entry as `--config-dir`
    /// so a login start reads the same settings this process does.
    config_dir: Option<PathBuf>,
}

/// The arguments a login entry starts the binary with: the binary, the marker
/// that says this start came from the login entry, and the config directory
/// when one was chosen.
///
/// The marker is what keeps a login start quiet: a copy started at login that
/// finds PureLink already running exits without a dialog, while a copy a person
/// started says so. Without it the two are the same command line.
///
/// Pure so the generated text can be tested without writing anything.
fn entry_arguments(program: &Path, config_dir: Option<&Path>) -> Vec<String> {
    let mut arguments = vec![program.display().to_string(), STARTUP_ARGUMENT.to_string()];
    if let Some(dir) = config_dir {
        arguments.push("--config-dir".to_string());
        arguments.push(dir.display().to_string());
    }
    arguments
}

/// The arguments of a login entry, each in double quotes and separated by a
/// space, so a path with a space in it starts what it names.
///
/// The Windows Run value is the only caller, and a test build needs it on every
/// host so the text can be checked anywhere.
#[cfg(any(target_os = "windows", test))]
fn quoted_arguments(program: &Path, config_dir: Option<&Path>) -> String {
    entry_arguments(program, config_dir)
        .iter()
        .map(|argument| format!("\"{argument}\""))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `Exec=` value of a desktop entry: every argument quoted, so a path with a
/// space in it starts what it names.
///
/// Compiled where the desktop entry is written, and in tests so the text can be
/// checked on any machine: Windows has no desktop entry and would otherwise carry
/// two functions nothing calls.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn desktop_exec(program: &Path, config_dir: Option<&Path>) -> String {
    entry_arguments(program, config_dir)
        .iter()
        .map(|argument| xdg_quote(argument))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Quote one argument for the `Exec=` key.
///
/// The desktop entry spec hands the value to a shell-like parser and then expands
/// field codes in it, so a double quote, a backslash, a dollar sign or a backtick
/// inside the quotes has to be escaped - plain quoting leaves them live, and a
/// config directory called `$HOME` or `50%` produced an entry the session either
/// mis-parsed or refused. A literal percent is doubled, because a single one
/// starts a field code such as `%f`.
///
/// The Windows Run value is a command line, not an Exec value, and keeps
/// `quoted_arguments`.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn xdg_quote(argument: &str) -> String {
    let mut quoted = String::with_capacity(argument.len() + 2);
    quoted.push('"');
    for character in argument.chars() {
        match character {
            // The value is a string before it is a quoted argument, and the two
            // escapes stack: the spec spells a literal dollar sign inside a quoted
            // argument as `\\$` in the file, and a literal backslash - escaped
            // once for the quoting and once for the string - as four backslashes.
            '"' | '$' | '`' => {
                quoted.push_str("\\\\");
                quoted.push(character);
            }
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

/// The desktop entry itself, as written to the autostart directory.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn desktop_entry(name: &str, program: &Path, config_dir: Option<&Path>) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\nHidden=false\nNoDisplay=false\nX-GNOME-Autostart-enabled=true\n",
        exec = desktop_exec(program, config_dir)
    )
}

/// The value of the Windows Run entry: the same arguments, quoted as one command
/// line.
#[cfg(any(target_os = "windows", test))]
fn run_value(program: &Path, config_dir: Option<&Path>) -> String {
    quoted_arguments(program, config_dir)
}

/// The `ProgramArguments` block of the launch agent.
#[cfg(any(target_os = "macos", test))]
fn plist_arguments(program: &Path, config_dir: Option<&Path>) -> String {
    entry_arguments(program, config_dir)
        .iter()
        .map(|argument| format!("\t\t<string>{}</string>\n", xml_escape(argument)))
        .collect()
}

impl Autostart {
    pub(crate) fn new(config_dir: Option<&Path>) -> Self {
        let exec = std::env::current_exe().unwrap_or_else(|_| PathBuf::from(APP_NAME));
        Self {
            #[cfg(not(target_os = "macos"))]
            name: APP_NAME.to_string(),
            exec,
            config_dir: config_dir.map(Path::to_path_buf),
        }
    }

    #[cfg(target_os = "windows")]
    fn key_path(&self) -> String {
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run".to_string()
    }

    pub(crate) fn enable(&self) -> Result<(), String> {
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
                    &run_value(&self.exec, self.config_dir.as_deref()),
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
            let entry = desktop_entry(&self.name, &self.exec, self.config_dir.as_deref());
            std::fs::write(path, entry).map_err(|err| err.to_string())
        }
    }

    pub(crate) fn disable(&self) -> Result<(), String> {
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

    pub(crate) fn is_enabled(&self) -> bool {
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
             {arguments}\t</array>\n\
             \t<key>RunAtLoad</key>\n\
             \t<true/>\n\
             </dict>\n\
             </plist>\n",
            label = LAUNCH_AGENT_LABEL,
            arguments = plist_arguments(&self.exec, self.config_dir.as_deref()),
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
        // `$XDG_CONFIG_HOME/autostart`, which is where the session reads startup
        // entries. A `--config-dir` does not move it: an entry anywhere else is
        // never read, and the menu then claims a startup item that cannot start.
        let config_dir = purelink::user_config_dir()
            .ok_or_else(|| "cannot resolve the user config directory".to_string())?;
        Ok(desktop_path_in(&config_dir, &self.name))
    }
}

/// Where the desktop entry goes, given the config home.
///
/// Pure so the answer can be checked without touching a real profile.
#[cfg(all(unix, not(target_os = "macos")))]
fn desktop_path_in(config_home: &Path, name: &str) -> PathBuf {
    config_home
        .join("autostart")
        .join(format!("{name}.desktop"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program() -> PathBuf {
        PathBuf::from("/opt/PureLink/purelink")
    }

    #[test]
    fn a_login_entry_starts_the_binary_and_the_config_directory() {
        let dir = Path::new("/home/ahmed/.config/PureLink-test");
        assert_eq!(
            desktop_exec(&program(), Some(dir)),
            "\"/opt/PureLink/purelink\" \"--startup\" \"--config-dir\" \"/home/ahmed/.config/PureLink-test\""
        );
        assert_eq!(
            run_value(&program(), Some(dir)),
            "\"/opt/PureLink/purelink\" \"--startup\" \"--config-dir\" \"/home/ahmed/.config/PureLink-test\""
        );
        assert_eq!(
            plist_arguments(&program(), Some(dir)),
            "\t\t<string>/opt/PureLink/purelink</string>\n\t\t<string>--startup</string>\n\t\t<string>--config-dir</string>\n\t\t<string>/home/ahmed/.config/PureLink-test</string>\n"
        );
    }

    #[test]
    fn without_a_config_directory_the_entry_is_the_binary_and_the_marker() {
        assert_eq!(
            desktop_exec(&program(), None),
            "\"/opt/PureLink/purelink\" \"--startup\""
        );
        assert_eq!(
            run_value(&program(), None),
            "\"/opt/PureLink/purelink\" \"--startup\""
        );
        assert_eq!(
            plist_arguments(&program(), None),
            "\t\t<string>/opt/PureLink/purelink</string>\n\t\t<string>--startup</string>\n"
        );
        let entry = desktop_entry("PureLink", &program(), None);
        assert!(entry.contains("Exec=\"/opt/PureLink/purelink\" \"--startup\"\n"));
        assert!(entry.starts_with("[Desktop Entry]\nType=Application\n"));
    }

    #[test]
    fn an_exec_argument_escapes_what_the_key_treats_specially() {
        // The value is a string (so a backslash is written as two) and then a
        // quoted argument (so the backslash that escapes a reserved character is
        // itself escaped): a literal dollar sign inside quotes is `\\$` in the
        // file, and a literal backslash is four.
        assert_eq!(xdg_quote("plain"), r#""plain""#);
        assert_eq!(xdg_quote("with a space"), r#""with a space""#);
        assert_eq!(xdg_quote(r#"a"b"#), r#""a\\"b""#);
        assert_eq!(xdg_quote("a$b"), r#""a\\$b""#);
        assert_eq!(xdg_quote("a`b"), r#""a\\`b""#);
        assert_eq!(xdg_quote(r"a\b"), r#""a\\\\b""#);
        // A single percent starts a field code, and the spec escapes a literal one
        // by doubling it: a config directory called `50%` has to stay `50%`.
        assert_eq!(xdg_quote("50%"), r#""50%%""#);
    }

    #[test]
    fn a_desktop_entry_survives_an_awkward_config_directory() {
        // A directory that is every one of those at once.
        let dir = Path::new(r#"/home/ahmed/50% "quoted" $HOME `date` back\slash"#);
        assert_eq!(
            desktop_exec(&program(), Some(dir)),
            r#""/opt/PureLink/purelink" "--startup" "--config-dir" "/home/ahmed/50%% \\"quoted\\" \\$HOME \\`date\\` back\\\\slash""#
        );
        // The Run key is a Windows command line: no field codes and no second
        // escape level, so only the quoting applies.
        assert_eq!(
            run_value(&program(), Some(dir)),
            r#""/opt/PureLink/purelink" "--startup" "--config-dir" "/home/ahmed/50% "quoted" $HOME `date` back\slash""#
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_desktop_entry_lives_in_the_xdg_autostart_directory() {
        let autostart = Autostart::new(Some(Path::new("/tmp/somewhere-else")));
        let config_home = purelink::user_config_dir().expect("a config directory");
        assert_eq!(
            autostart.desktop_path().expect("a path"),
            config_home
                .join("autostart")
                .join(format!("{APP_NAME}.desktop"))
        );
        // A custom config directory does not move the entry: nothing would read it.
        assert_eq!(
            desktop_path_in(Path::new("/home/ahmed/.config"), "PureLink"),
            PathBuf::from("/home/ahmed/.config/autostart/PureLink.desktop")
        );
    }
}

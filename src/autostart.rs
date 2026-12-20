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

/// Escape the characters an XML text node cannot carry raw.
#[cfg(target_os = "macos")]
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The login entry itself: the name it registers under and the binary it starts.
pub(crate) struct Autostart {
    name: String,
    exec: PathBuf,
    /// The config directory in use, so `--config-dir` moves the login entry with
    /// the settings it belongs to instead of always writing the default one.
    dir: Option<PathBuf>,
}

impl Autostart {
    pub(crate) fn new(config_dir: Option<&Path>) -> Self {
        let exec = std::env::current_exe().unwrap_or_else(|_| PathBuf::from(APP_NAME));
        Self {
            name: APP_NAME.to_string(),
            exec,
            dir: config_dir.map(Path::to_path_buf),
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
        let config_dir = match &self.dir {
            Some(dir) => dir.clone(),
            None => purelink::user_config_dir()
                .ok_or_else(|| "cannot resolve the user config directory".to_string())?,
        };
        Ok(config_dir
            .join("autostart")
            .join(format!("{}.desktop", self.name)))
    }
}

//! System tray icon and menu model.
//!
//! The menu mirrors the Go systray layout one entry at a time, including the
//! submenu structure, the checkbox toggles and the five-entry recent history.
//!
//! Everything here runs on the main thread: the daemon loop in [`crate::cli`]
//! pumps platform events, drains [`MenuEvent`]s, and applies menu changes. That
//! is a hard requirement on macOS, where AppKit menus may only be touched from
//! the main thread.
//!
//! On macOS the process deliberately keeps the default `Regular` activation
//! policy, so PureLink shows up in the Dock while it runs. Neither this crate
//! nor muda/tray-icon changes the policy; nothing here should switch it to
//! `Accessory`.

use std::cell::{Cell, RefCell};
use std::fmt;

use tray_icon::menu::{
    CheckMenuItem, ContextMenu, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use purelink::{Config, Engine, APP_NAME, APP_VERSION, HISTORY_LIMIT};

/// Embedded tray artwork, the same `icon.png` the Go build embedded.
const ICON_PNG: &[u8] = include_bytes!("../icon.png");
/// Edge length the artwork is scaled to for the tray.
const ICON_EDGE: u32 = 64;

const ID_STATUS: &str = "status";
const ID_HISTORY: &str = "history";
const ID_HISTORY_ITEM: &str = "history-item-";
const ID_WHATSAPP: &str = "whatsapp";
const ID_TELEGRAM: &str = "telegram";
const ID_UPDATE_FILTERS: &str = "update-filters";
/// The menu entry that asks GitHub, and the same entry once a release is waiting.
const CHECK_UPDATES_LABEL: &str = "Check for App Updates";
const ID_CHECK_UPDATES: &str = "check-updates";
const ID_RELEASE_NOTES: &str = "release-notes";
const ID_YOUTUBE_SHORTS: &str = "youtube-shorts";
const ID_CLOUD_BOOST: &str = "cloud-boost";
const ID_CLIPBOARD_COMMANDS: &str = "clipboard-commands";
const ID_CLEAR_DATA: &str = "clear-data";
const ID_WSL_MODE: &str = "wsl-mode";
const ID_CONVERT_WSL: &str = "convert-wsl";
const ID_BASE64_ENCODE: &str = "base64-encode";
const ID_BASE64_DECODE: &str = "base64-decode";
const ID_UUID: &str = "uuid";
const ID_URL_ENCODE: &str = "url-encode";
const ID_URL_DECODE: &str = "url-decode";
const ID_FORMAT_JSON: &str = "format-json";
const ID_UNIX_TIMESTAMP: &str = "unix-timestamp";
const ID_DECODE_JWT: &str = "decode-jwt";
const ID_PAUSE: &str = "pause";
const ID_SOUND: &str = "sound";
const ID_UNSHORTEN: &str = "unshorten";
const ID_STARTUP: &str = "startup";
const ID_OPEN_CONFIG: &str = "open-config";
const ID_OPEN_PROJECT: &str = "open-project";
const ID_QUIT: &str = "quit";

/// Release-notes label, and the one used until the user opens it.
const RELEASE_NOTES_LABEL: &str = "View Release Notes";
const RELEASE_NOTES_NEW_LABEL: &str = "View Release Notes (new)";
/// The update entry says so in its own text, not only in the tooltip: a tooltip
/// is not announced by a screen reader, and the tooltip is the only other place a
/// waiting release shows up.
const CHECK_UPDATES_NEW_LABEL: &str = "Check for App Updates (update available)";

const TOOLTIP_ACTIVE: &str = "PureLink - Filtering Active";
const TOOLTIP_PAUSED: &str = "PureLink - Filtering Paused";

/// A tray/menu failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayError(String);

impl TrayError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for TrayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TrayError {}

impl From<tray_icon::menu::Error> for TrayError {
    fn from(value: tray_icon::menu::Error) -> Self {
        Self(value.to_string())
    }
}

impl From<tray_icon::Error> for TrayError {
    fn from(value: tray_icon::Error) -> Self {
        Self(value.to_string())
    }
}

/// Every user action the menu can trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Pause or resume clipboard cleaning.
    TogglePause,
    /// Copy the history entry at this index back to the clipboard.
    HistoryItem(usize),
    /// Format the clipboard as a WhatsApp link.
    WhatsApp,
    /// Format the clipboard as a Telegram link.
    Telegram,
    /// Download the latest tracking rules.
    UpdateFilters,
    /// Ask GitHub for a newer release.
    CheckUpdates,
    /// Open the releases page.
    ReleaseNotes,
    /// Open the project page in the browser.
    OpenProject,
    /// Toggle the YouTube Shorts rewrite.
    ToggleYoutubeShorts,
    /// Toggle the Dropbox/Drive rewrite.
    ToggleCloudBoost,
    /// Toggle clipboard commands.
    ToggleCommands,
    /// Reset the counter and history.
    ClearData,
    /// Toggle WSL path mode.
    ToggleWslMode,
    /// Convert the clipboard to a WSL path once.
    ConvertWsl,
    /// Base64-encode the clipboard.
    Base64Encode,
    /// Base64-decode the clipboard.
    Base64Decode,
    /// Copy a fresh UUID.
    GenerateUuid,
    /// Percent-encode the clipboard.
    UrlEncode,
    /// Decode percent-encoded clipboard text.
    UrlDecode,
    /// Pretty-print clipboard JSON.
    FormatJson,
    /// Copy the current Unix timestamp.
    UnixTimestamp,
    /// Decode a JWT payload from the clipboard.
    DecodeJwt,
    /// Toggle the notification beep.
    ToggleSound,
    /// Toggle link unshortening.
    ToggleUnshorten,
    /// Toggle run-on-startup.
    ToggleStartup,
    /// Open the config file in the default editor.
    OpenConfig,
    /// Exit PureLink.
    Quit,
}

/// Map a menu id back to its action.
pub fn action_for(id: &MenuId) -> Option<Action> {
    let raw: &str = id.as_ref();
    if let Some(index) = raw.strip_prefix(ID_HISTORY_ITEM) {
        return index.parse::<usize>().ok().map(Action::HistoryItem);
    }
    Some(match raw {
        ID_WHATSAPP => Action::WhatsApp,
        ID_TELEGRAM => Action::Telegram,
        ID_UPDATE_FILTERS => Action::UpdateFilters,
        ID_CHECK_UPDATES => Action::CheckUpdates,
        ID_RELEASE_NOTES => Action::ReleaseNotes,
        ID_YOUTUBE_SHORTS => Action::ToggleYoutubeShorts,
        ID_CLOUD_BOOST => Action::ToggleCloudBoost,
        ID_CLIPBOARD_COMMANDS => Action::ToggleCommands,
        ID_CLEAR_DATA => Action::ClearData,
        ID_WSL_MODE => Action::ToggleWslMode,
        ID_CONVERT_WSL => Action::ConvertWsl,
        ID_BASE64_ENCODE => Action::Base64Encode,
        ID_BASE64_DECODE => Action::Base64Decode,
        ID_UUID => Action::GenerateUuid,
        ID_URL_ENCODE => Action::UrlEncode,
        ID_URL_DECODE => Action::UrlDecode,
        ID_FORMAT_JSON => Action::FormatJson,
        ID_UNIX_TIMESTAMP => Action::UnixTimestamp,
        ID_DECODE_JWT => Action::DecodeJwt,
        ID_PAUSE => Action::TogglePause,
        ID_SOUND => Action::ToggleSound,
        ID_UNSHORTEN => Action::ToggleUnshorten,
        ID_STARTUP => Action::ToggleStartup,
        ID_OPEN_CONFIG => Action::OpenConfig,
        ID_OPEN_PROJECT => Action::OpenProject,
        ID_QUIT => Action::Quit,
        _ => return None,
    })
}

/// Handles to every menu entry, so the daemon loop can update them in place.
///
/// Entries that are only ever read through a menu event (the one-shot tools,
/// for example) still keep their handle here: the tray owns them for its whole
/// lifetime, and holding the handle is what keeps that ownership obvious.
#[allow(dead_code)]
pub struct Items {
    /// "Status: Active" label.
    pub status: MenuItem,
    /// Recent history submenu.
    pub history: Submenu,
    history_items: RefCell<Vec<MenuItem>>,
    /// Convert to WhatsApp.
    pub whatsapp: MenuItem,
    /// Convert to Telegram.
    pub telegram: MenuItem,
    /// Update Filters Now.
    pub update_filters: MenuItem,
    /// Check for App Updates.
    pub check_updates: MenuItem,
    /// View Release Notes.
    pub release_notes: MenuItem,
    /// YouTube Shorts Fix.
    pub youtube_shorts: CheckMenuItem,
    /// Cloud Boost.
    pub cloud_boost: CheckMenuItem,
    /// Clipboard Commands.
    pub clipboard_commands: CheckMenuItem,
    /// Clear Data and History.
    pub clear_data: MenuItem,
    /// WSL Path Mode.
    pub wsl_mode: CheckMenuItem,
    /// Convert Clipboard to WSL Path.
    pub convert_wsl: MenuItem,
    /// Base64 Encode.
    pub base64_encode: MenuItem,
    /// Base64 Decode.
    pub base64_decode: MenuItem,
    /// Generate UUID.
    pub uuid: MenuItem,
    /// URL Encode.
    pub url_encode: MenuItem,
    /// URL Decode.
    pub url_decode: MenuItem,
    /// Format JSON.
    pub format_json: MenuItem,
    /// Unix Timestamp.
    pub unix_timestamp: MenuItem,
    /// Decode JWT Payload.
    pub decode_jwt: MenuItem,
    /// Pause/Resume Protection.
    pub pause: MenuItem,
    /// Play Sound.
    pub sound: CheckMenuItem,
    /// Unshorten Links.
    pub unshorten: CheckMenuItem,
    /// Run on Startup.
    pub startup: CheckMenuItem,
    /// Open Config File.
    pub open_config: MenuItem,
    /// Open Project Page.
    pub open_project: MenuItem,
    /// Quit.
    pub quit: MenuItem,
}

/// The live tray icon plus its menu handles.
pub struct Tray {
    icon: TrayIcon,
    items: Items,
    /// The history the submenu currently shows, so it is only rebuilt when the
    /// list really changed. Rebuilding it on every tick destroyed and recreated
    /// five menu items four times a second.
    shown_history: RefCell<Vec<String>>,
    /// Whether filtering is paused, kept here so the tooltip can be composed
    /// from it and from the update notice.
    paused: Cell<bool>,
    /// A release found by the silent startup check. It is not a dialog: it is
    /// the line in the tooltip that tells the user an update exists at all.
    update_available: RefCell<Option<String>>,
}

impl Tray {
    /// Build the tray icon and the full menu.
    pub fn build(engine: &Engine) -> Result<Self, TrayError> {
        let status = MenuItem::with_id(ID_STATUS, "Status: Active", false, None);
        let history = Submenu::with_id(ID_HISTORY, "Recent History", true);

        let whatsapp = MenuItem::with_id(ID_WHATSAPP, "Convert to WhatsApp", true, None);
        let telegram = MenuItem::with_id(ID_TELEGRAM, "Convert to Telegram", true, None);
        let social = Submenu::with_items("Social Tools", true, &[&whatsapp, &telegram])?;

        let update_filters = MenuItem::with_id(ID_UPDATE_FILTERS, "Update Filters Now", true, None);
        let check_updates = MenuItem::with_id(ID_CHECK_UPDATES, CHECK_UPDATES_LABEL, true, None);
        let release_notes =
            MenuItem::with_id(ID_RELEASE_NOTES, RELEASE_NOTES_NEW_LABEL, true, None);
        let updates = Submenu::with_items(
            "Updates & Rules",
            true,
            &[&update_filters, &check_updates, &release_notes],
        )?;

        let config = engine.config();
        let youtube_shorts = CheckMenuItem::with_id(
            ID_YOUTUBE_SHORTS,
            "YouTube Shorts Fix",
            true,
            config.youtube_shorts,
            None,
        );
        let cloud_boost = CheckMenuItem::with_id(
            ID_CLOUD_BOOST,
            "Cloud Boost",
            true,
            config.cloud_boost,
            None,
        );
        let clipboard_commands = CheckMenuItem::with_id(
            ID_CLIPBOARD_COMMANDS,
            "Clipboard Commands",
            true,
            config.enable_clipboard_commands,
            None,
        );
        let clear_data = MenuItem::with_id(ID_CLEAR_DATA, "Clear Data & History", true, None);
        let advanced = Submenu::with_items(
            "Advanced Settings",
            true,
            &[
                &youtube_shorts,
                &cloud_boost,
                &clipboard_commands,
                &clear_data,
            ],
        )?;

        let wsl_mode =
            CheckMenuItem::with_id(ID_WSL_MODE, "WSL Path Mode", true, config.wsl_mode, None);
        let convert_wsl =
            MenuItem::with_id(ID_CONVERT_WSL, "Convert Clipboard to WSL Path", true, None);
        let base64_encode = MenuItem::with_id(ID_BASE64_ENCODE, "Base64 Encode", true, None);
        let base64_decode = MenuItem::with_id(ID_BASE64_DECODE, "Base64 Decode", true, None);
        let uuid = MenuItem::with_id(ID_UUID, "Generate UUID", true, None);
        let url_encode = MenuItem::with_id(ID_URL_ENCODE, "URL Encode", true, None);
        let url_decode = MenuItem::with_id(ID_URL_DECODE, "URL Decode", true, None);
        let format_json = MenuItem::with_id(ID_FORMAT_JSON, "Format JSON", true, None);
        let unix_timestamp = MenuItem::with_id(ID_UNIX_TIMESTAMP, "Unix Timestamp", true, None);
        let decode_jwt = MenuItem::with_id(ID_DECODE_JWT, "Decode JWT Payload", true, None);
        let developer = Submenu::with_items(
            "Developer Tools",
            true,
            &[
                &wsl_mode,
                &convert_wsl,
                &base64_encode,
                &base64_decode,
                &uuid,
                &url_encode,
                &url_decode,
                &format_json,
                &unix_timestamp,
                &decode_jwt,
            ],
        )?;

        let pause = MenuItem::with_id(ID_PAUSE, "Pause Protection", true, None);
        let sound = CheckMenuItem::with_id(ID_SOUND, "Play Sound", true, config.sound, None);
        let unshorten = CheckMenuItem::with_id(
            ID_UNSHORTEN,
            "Unshorten Links",
            true,
            config.unshorten,
            None,
        );
        let startup = CheckMenuItem::with_id(ID_STARTUP, "Run on Startup", true, false, None);
        let open_config = MenuItem::with_id(ID_OPEN_CONFIG, "Open Config File", true, None);
        let open_project = MenuItem::with_id(ID_OPEN_PROJECT, "Open Project Page", true, None);
        let quit = MenuItem::with_id(ID_QUIT, "Quit", true, None);

        let separator_one = PredefinedMenuItem::separator();
        let separator_two = PredefinedMenuItem::separator();
        let separator_three = PredefinedMenuItem::separator();
        let separator_four = PredefinedMenuItem::separator();

        let menu = Menu::new();
        menu.append_items(&[
            &status,
            &separator_one,
            &history,
            &separator_two,
            &social,
            &updates,
            &advanced,
            &developer,
            &separator_three,
            &pause,
            &sound,
            &unshorten,
            &startup,
            &separator_four,
            &open_project,
            &open_config,
            &quit,
        ])?;

        let icon = load_icon().ok_or_else(|| TrayError::new("cannot decode the tray icon"))?;
        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu) as Box<dyn ContextMenu>)
            .with_tooltip(TOOLTIP_ACTIVE)
            .with_title(APP_NAME)
            .with_icon(icon)
            .build()?;

        let items = Items {
            status,
            history,
            history_items: RefCell::new(Vec::new()),
            whatsapp,
            telegram,
            update_filters,
            check_updates,
            release_notes,
            youtube_shorts,
            cloud_boost,
            clipboard_commands,
            clear_data,
            wsl_mode,
            convert_wsl,
            base64_encode,
            base64_decode,
            uuid,
            url_encode,
            url_decode,
            format_json,
            unix_timestamp,
            decode_jwt,
            pause,
            sound,
            unshorten,
            startup,
            open_config,
            open_project,
            quit,
        };

        let tray = Self {
            icon: tray_icon,
            items,
            shown_history: RefCell::new(Vec::new()),
            paused: Cell::new(false),
            update_available: RefCell::new(None),
        };
        tray.sync(&config);
        Ok(tray)
    }

    /// Native window handle behind the tray icon, used to hang the update
    /// balloon off it on Windows.
    #[cfg(target_os = "windows")]
    pub fn window_handle(&self) -> isize {
        self.icon.window_handle() as isize
    }

    /// Apply the current engine settings to the menu labels and checkboxes.
    pub fn sync(&self, config: &Config) {
        // A version whose notes have not been opened yet stays marked, across
        // restarts, until the user clicks it once.
        if config.acknowledged_version == APP_VERSION {
            self.items.release_notes.set_text(RELEASE_NOTES_LABEL);
        } else {
            self.items.release_notes.set_text(RELEASE_NOTES_NEW_LABEL);
        }
        self.items.youtube_shorts.set_checked(config.youtube_shorts);
        self.items.cloud_boost.set_checked(config.cloud_boost);
        self.items
            .clipboard_commands
            .set_checked(config.enable_clipboard_commands);
        self.items.wsl_mode.set_checked(config.wsl_mode);
        self.items.sound.set_checked(config.sound);
        self.items.unshorten.set_checked(config.unshorten);
        if *self.shown_history.borrow() != config.history {
            self.sync_history(&config.history);
        }
    }

    /// Rebuild the "Recent History" submenu from the stored entries.
    ///
    /// The Go build created five hidden placeholders and revealed them one by
    /// one; the menu API used here cannot hide an entry, so the submenu is
    /// rebuilt with exactly the entries that exist.
    pub fn sync_history(&self, history: &[String]) {
        *self.shown_history.borrow_mut() = history.to_vec();
        let mut current = self.items.history_items.borrow_mut();
        for item in current.iter() {
            let _ = self.items.history.remove(item);
        }
        current.clear();

        for (index, entry) in history.iter().take(HISTORY_LIMIT).enumerate() {
            let label = truncate_label(entry);
            let item = MenuItem::with_id(format!("{ID_HISTORY_ITEM}{index}"), label, true, None);
            if self.items.history.append(&item).is_ok() {
                current.push(item);
            }
        }
    }

    /// Reflect the pause state in the menu label and the tooltip.
    pub fn set_paused(&self, paused: bool) {
        self.paused.set(paused);
        if paused {
            self.items.pause.set_text("Resume Protection");
        } else {
            self.items.pause.set_text("Pause Protection");
        }
        self.refresh_tooltip();
    }

    /// Note that a release is waiting.
    ///
    /// The startup check is silent by design, but silence is not the same as
    /// invisible: the tooltip is where the finding shows up without a dialog.
    pub fn set_update_available(&self, latest: &str) {
        *self.update_available.borrow_mut() = Some(latest.to_string());
        self.items.check_updates.set_text(CHECK_UPDATES_NEW_LABEL);
        self.refresh_tooltip();
    }

    /// Compose the tooltip from the pause state and any waiting release.
    fn refresh_tooltip(&self) {
        let state = if self.paused.get() {
            TOOLTIP_PAUSED
        } else {
            TOOLTIP_ACTIVE
        };
        let tip = match &*self.update_available.borrow() {
            Some(latest) => format!("{state} - update {latest} available"),
            None => state.to_string(),
        };
        let _ = self.icon.set_tooltip(Some(&tip));
    }

    /// Update the status line at the top of the menu.
    pub fn set_status_text(&self, text: &str) {
        self.items.status.set_text(text);
    }

    /// Update the "Run on Startup" checkbox.
    pub fn set_startup_checked(&self, checked: bool) {
        self.items.startup.set_checked(checked);
    }

    /// Pop one pending menu action, if any.
    pub fn next_action() -> Option<Action> {
        loop {
            match MenuEvent::receiver().try_recv() {
                Ok(event) => {
                    if let Some(action) = action_for(&event.id) {
                        return Some(action);
                    }
                }
                Err(_) => return None,
            }
        }
    }
}

/// Shorten a history entry for the menu, keeping the full text in the tooltip
/// position (the Go build cut at 47 characters and appended an ellipsis).
fn truncate_label(entry: &str) -> String {
    if entry.chars().count() > 50 {
        let mut short: String = entry.chars().take(47).collect();
        short.push_str("...");
        short
    } else {
        entry.to_string()
    }
}

/// Decode the embedded PNG and scale it down for the tray.
fn load_icon() -> Option<Icon> {
    let decoder = png::Decoder::new(std::io::Cursor::new(ICON_PNG));
    let mut reader = decoder.read_info().ok()?;
    let size = reader.output_buffer_size()?;
    let mut buffer = vec![0; size];
    let info = reader.next_frame(&mut buffer).ok()?;
    let width = info.width;
    let height = info.height;
    if width == 0 || height == 0 {
        return None;
    }

    // Normalise to RGBA so the icon works on every backend.
    let pixels: Vec<[u8; 4]> = match info.color_type {
        png::ColorType::Rgba => buffer[..info.buffer_size()]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| [pixel[0], pixel[1], pixel[2], pixel[3]])
            .collect(),
        png::ColorType::Rgb => buffer[..info.buffer_size()]
            .as_chunks::<3>()
            .0
            .iter()
            .map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        png::ColorType::Grayscale => buffer[..info.buffer_size()]
            .iter()
            .map(|value| [*value, *value, *value, 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => buffer[..info.buffer_size()]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pixel| [pixel[0], pixel[0], pixel[0], pixel[1]])
            .collect(),
        png::ColorType::Indexed => return None,
    };

    let source = ImageBuffer {
        width: width as usize,
        height: height as usize,
        pixels,
    };
    let scaled = source.scale_to(ICON_EDGE);
    let mut rgba = Vec::with_capacity(scaled.pixels.len() * 4);
    for pixel in &scaled.pixels {
        rgba.extend_from_slice(pixel);
    }
    Icon::from_rgba(rgba, scaled.width as u32, scaled.height as u32).ok()
}

struct ImageBuffer {
    width: usize,
    height: usize,
    pixels: Vec<[u8; 4]>,
}

impl ImageBuffer {
    /// Nearest-neighbour downscale to a square edge, which is plenty for a
    /// tray glyph and needs no image-processing dependency.
    fn scale_to(&self, edge: u32) -> Self {
        let edge = edge.max(1) as usize;
        let mut pixels = Vec::with_capacity(edge * edge);
        for y in 0..edge {
            let source_y = y * self.height / edge;
            for x in 0..edge {
                let source_x = x * self.width / edge;
                let index = source_y * self.width + source_x;
                pixels.push(self.pixels.get(index).copied().unwrap_or([0, 0, 0, 255]));
            }
        }
        Self {
            width: edge,
            height: edge,
            pixels,
        }
    }
}

/// Pump the platform event loop once.
///
/// The daemon loop calls this every few milliseconds. On Linux the KSNI backend
/// runs its own D-Bus worker thread, so there is nothing to pump; Windows needs
/// a Win32 message pump; macOS needs a slice of the main run loop.
pub fn pump() {
    #[cfg(target_os = "windows")]
    pump_windows();
    #[cfg(target_os = "macos")]
    pump_macos();
}

#[cfg(target_os = "windows")]
fn pump_windows() {
    use std::ptr;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    // SAFETY: the message struct is zero-initialised and only read back by the
    // Win32 calls below, which is the documented way to pump a thread's queue.
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        while PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_REMOVE) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(target_os = "macos")]
fn pump_macos() {
    use std::os::raw::{c_double, c_void};
    use std::sync::OnceLock;

    // Signatures follow the Apple headers: `CFRunLoopRunInMode` returns a
    // `CFRunLoopRunResult`, which is a C enum and therefore an `int`, and
    // `NSApplicationLoad` returns a `BOOL`, which is a signed char.
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRunLoopRunInMode(
            mode: *const c_void,
            seconds: c_double,
            return_after_source_handled: u8,
        ) -> i32;
        static kCFRunLoopDefaultMode: *const c_void;
    }

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        fn NSApplicationLoad() -> i8;
    }

    static INITIALISED: OnceLock<()> = OnceLock::new();
    INITIALISED.get_or_init(|| {
        // SAFETY: NSApplicationLoad initialises AppKit for a process that has no
        // NSApplication object of its own, which is exactly the tray-only case.
        unsafe {
            NSApplicationLoad();
        }
    });

    // SAFETY: the run loop call takes a constant mode string and a timeout, and
    // processes whatever AppKit queued for the main thread.
    unsafe {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, 1);
    }
}

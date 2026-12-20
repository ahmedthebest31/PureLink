//! System tray icon and menu model.
//!
//! The menu mirrors the Go systray layout one entry at a time, including the
//! submenu structure, the checkbox toggles and the five-entry recent history.
//!
//! Everything here runs on the main thread: the daemon loop in [`crate::daemon`]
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
    CheckMenuItem, ContextMenu, IsMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem,
    Submenu,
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Pause or resume clipboard cleaning.
    TogglePause,
    /// Copy this history entry back to the clipboard.
    ///
    /// The text, not its position: a clean between the menu being built and the
    /// click shifted every entry after it, so a click copied a different link.
    HistoryItem(String),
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

/// Where an entry sits in the menu.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    /// The status line at the very top.
    Status,
    /// The "Social Tools" submenu.
    Social,
    /// The "Updates & Rules" submenu.
    Updates,
    /// The "Advanced Settings" submenu.
    Advanced,
    /// The "Developer Tools" submenu.
    Developer,
    /// The toggles above the last separator.
    Options,
    /// The entries below the last separator.
    Footer,
}

/// What a menu entry is.
#[derive(Clone, Copy)]
enum Kind {
    /// A plain, clickable entry.
    Item,
    /// A checkbox showing one setting from the config.
    Setting(fn(&Config) -> bool),
    /// A checkbox whose state is set from outside the config: "Run on Startup"
    /// shows whether the login entry exists, which the daemon asks the platform.
    External,
    /// A label that cannot be clicked, for the status line.
    Label,
}

/// One entry of the tray menu: the only list an entry appears in.
///
/// The id, the label, the action it fires, what kind of entry it is and where it
/// lives. The menu is built from this table, an id is looked up in it, and the
/// settings sync walks it, so adding an entry is one row here and nothing else.
struct Entry {
    id: &'static str,
    label: &'static str,
    action: Option<Action>,
    kind: Kind,
    group: Group,
}

impl Entry {
    /// A plain, clickable entry.
    const fn item(id: &'static str, label: &'static str, action: Action, group: Group) -> Self {
        Self {
            id,
            label,
            action: Some(action),
            kind: Kind::Item,
            group,
        }
    }

    /// A checkbox showing one setting.
    const fn setting(
        id: &'static str,
        label: &'static str,
        action: Action,
        setting: fn(&Config) -> bool,
        group: Group,
    ) -> Self {
        Self {
            id,
            label,
            action: Some(action),
            kind: Kind::Setting(setting),
            group,
        }
    }

    /// A checkbox whose state does not come from the config.
    const fn checkbox(id: &'static str, label: &'static str, action: Action, group: Group) -> Self {
        Self {
            id,
            label,
            action: Some(action),
            kind: Kind::External,
            group,
        }
    }

    /// A label that cannot be clicked.
    const fn label(id: &'static str, text: &'static str, group: Group) -> Self {
        Self {
            id,
            label: text,
            action: None,
            kind: Kind::Label,
            group,
        }
    }
}

/// The menu, top to bottom and submenu by submenu.
///
/// One row per entry: the whole menu is readable at once, and an entry is added
/// by adding a row. The layout is hand-kept because rustfmt would put every
/// argument on its own line.
#[rustfmt::skip]
const ENTRIES: &[Entry] = &[
    Entry::label(ID_STATUS, "Status: Active", Group::Status),
    Entry::item(ID_WHATSAPP, "Convert to WhatsApp", Action::WhatsApp, Group::Social),
    Entry::item(ID_TELEGRAM, "Convert to Telegram", Action::Telegram, Group::Social),
    Entry::item(ID_UPDATE_FILTERS, "Update Filters Now", Action::UpdateFilters, Group::Updates),
    Entry::item(ID_CHECK_UPDATES, CHECK_UPDATES_LABEL, Action::CheckUpdates, Group::Updates),
    Entry::item(
        ID_RELEASE_NOTES, RELEASE_NOTES_NEW_LABEL, Action::ReleaseNotes, Group::Updates,
    ),
    Entry::setting(
        ID_YOUTUBE_SHORTS, "YouTube Shorts Fix", Action::ToggleYoutubeShorts,
        |c| c.youtube_shorts, Group::Advanced,
    ),
    Entry::setting(
        ID_CLOUD_BOOST, "Cloud Boost", Action::ToggleCloudBoost,
        |c| c.cloud_boost, Group::Advanced,
    ),
    Entry::setting(
        ID_CLIPBOARD_COMMANDS, "Clipboard Commands", Action::ToggleCommands,
        |c| c.enable_clipboard_commands, Group::Advanced,
    ),
    Entry::item(ID_CLEAR_DATA, "Clear Data & History", Action::ClearData, Group::Advanced),
    Entry::setting(
        ID_WSL_MODE, "WSL Path Mode", Action::ToggleWslMode,
        |c| c.wsl_mode, Group::Developer,
    ),
    Entry::item(
        ID_CONVERT_WSL, "Convert Clipboard to WSL Path", Action::ConvertWsl, Group::Developer,
    ),
    Entry::item(ID_BASE64_ENCODE, "Base64 Encode", Action::Base64Encode, Group::Developer),
    Entry::item(ID_BASE64_DECODE, "Base64 Decode", Action::Base64Decode, Group::Developer),
    Entry::item(ID_UUID, "Generate UUID", Action::GenerateUuid, Group::Developer),
    Entry::item(ID_URL_ENCODE, "URL Encode", Action::UrlEncode, Group::Developer),
    Entry::item(ID_URL_DECODE, "URL Decode", Action::UrlDecode, Group::Developer),
    Entry::item(ID_FORMAT_JSON, "Format JSON", Action::FormatJson, Group::Developer),
    Entry::item(ID_UNIX_TIMESTAMP, "Unix Timestamp", Action::UnixTimestamp, Group::Developer),
    Entry::item(ID_DECODE_JWT, "Decode JWT Payload", Action::DecodeJwt, Group::Developer),
    Entry::item(ID_PAUSE, "Pause Protection", Action::TogglePause, Group::Options),
    Entry::setting(
        ID_SOUND, "Play Sound", Action::ToggleSound,
        |c| c.sound, Group::Options,
    ),
    Entry::setting(
        ID_UNSHORTEN, "Unshorten Links", Action::ToggleUnshorten,
        |c| c.unshorten, Group::Options,
    ),
    Entry::checkbox(ID_STARTUP, "Run on Startup", Action::ToggleStartup, Group::Options),
    Entry::item(ID_OPEN_PROJECT, "Open Project Page", Action::OpenProject, Group::Footer),
    Entry::item(ID_OPEN_CONFIG, "Open Config File", Action::OpenConfig, Group::Footer),
    Entry::item(ID_QUIT, "Quit", Action::Quit, Group::Footer),
];

/// Map a menu id back to its action.
pub fn action_for(id: &MenuId) -> Option<Action> {
    let raw: &str = id.as_ref();
    if let Some(entry) = raw.strip_prefix(ID_HISTORY_ITEM) {
        return Some(Action::HistoryItem(entry.to_string()));
    }
    ENTRIES
        .iter()
        .find(|entry| entry.id == raw)
        .and_then(|entry| entry.action.clone())
}

/// A created entry: the menu API has one type per kind, so both are kept here.
enum Widget {
    Item(MenuItem),
    Check(CheckMenuItem),
}

impl Widget {
    /// The widget in the form the menu API takes.
    fn as_menu_item(&self) -> &dyn IsMenuItem {
        match self {
            Self::Item(item) => item,
            Self::Check(item) => item,
        }
    }
}

/// Handles to the menu entries the daemon changes after the menu is built.
///
/// Every entry from [`ENTRIES`] is created once and kept here in the same order,
/// so the settings sync can walk the table and the widgets together. The entries
/// whose label or state changes on their own are reached by id.
struct MenuHandles {
    /// Recent history submenu.
    pub history: Submenu,
    history_items: RefCell<Vec<MenuItem>>,
    /// Every entry from [`ENTRIES`], in table order.
    widgets: Vec<Widget>,
}

impl MenuHandles {
    /// The plain entry with this id.
    fn item(&self, id: &str) -> Option<&MenuItem> {
        ENTRIES
            .iter()
            .zip(self.widgets.iter())
            .find(|(entry, _)| entry.id == id)
            .and_then(|(_, widget)| match widget {
                Widget::Item(item) => Some(item),
                Widget::Check(_) => None,
            })
    }

    /// The checkbox with this id.
    fn check(&self, id: &str) -> Option<&CheckMenuItem> {
        ENTRIES
            .iter()
            .zip(self.widgets.iter())
            .find(|(entry, _)| entry.id == id)
            .and_then(|(_, widget)| match widget {
                Widget::Check(item) => Some(item),
                Widget::Item(_) => None,
            })
    }

    /// The entries of one group, in table order.
    fn in_group(&self, group: Group) -> Vec<&dyn IsMenuItem> {
        ENTRIES
            .iter()
            .zip(self.widgets.iter())
            .filter(|(entry, _)| entry.group == group)
            .map(|(_, widget)| widget.as_menu_item())
            .collect()
    }
}

/// The live tray icon plus its menu handles.
pub struct Tray {
    icon: TrayIcon,
    items: MenuHandles,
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
        let config = engine.config();

        // One pass over the table creates every entry, in table order.
        let mut widgets: Vec<Widget> = Vec::with_capacity(ENTRIES.len());
        for entry in ENTRIES {
            widgets.push(match entry.kind {
                Kind::Item => Widget::Item(MenuItem::with_id(entry.id, entry.label, true, None)),
                Kind::Label => Widget::Item(MenuItem::with_id(entry.id, entry.label, false, None)),
                Kind::Setting(setting) => Widget::Check(CheckMenuItem::with_id(
                    entry.id,
                    entry.label,
                    true,
                    setting(&config),
                    None,
                )),
                Kind::External => Widget::Check(CheckMenuItem::with_id(
                    entry.id,
                    entry.label,
                    true,
                    false,
                    None,
                )),
            });
        }

        let items = MenuHandles {
            history: Submenu::with_id(ID_HISTORY, "Recent History", true),
            history_items: RefCell::new(Vec::new()),
            widgets,
        };

        let social = Submenu::with_items("Social Tools", true, &items.in_group(Group::Social))?;
        let updates =
            Submenu::with_items("Updates & Rules", true, &items.in_group(Group::Updates))?;
        let advanced =
            Submenu::with_items("Advanced Settings", true, &items.in_group(Group::Advanced))?;
        let developer =
            Submenu::with_items("Developer Tools", true, &items.in_group(Group::Developer))?;

        let separator_one = PredefinedMenuItem::separator();
        let separator_two = PredefinedMenuItem::separator();
        let separator_three = PredefinedMenuItem::separator();
        let separator_four = PredefinedMenuItem::separator();

        let menu = Menu::new();
        {
            let mut top: Vec<&dyn IsMenuItem> = Vec::new();
            top.extend(items.in_group(Group::Status));
            top.push(&separator_one);
            top.push(&items.history);
            top.push(&separator_two);
            top.push(&social);
            top.push(&updates);
            top.push(&advanced);
            top.push(&developer);
            top.push(&separator_three);
            top.extend(items.in_group(Group::Options));
            top.push(&separator_four);
            top.extend(items.in_group(Group::Footer));
            menu.append_items(&top)?;
        }

        let icon = load_icon().ok_or_else(|| TrayError::new("cannot decode the tray icon"))?;
        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu) as Box<dyn ContextMenu>)
            .with_tooltip(TOOLTIP_ACTIVE)
            .with_title(APP_NAME)
            .with_icon(icon)
            .build()?;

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

    /// Apply the current engine settings to the menu.
    ///
    /// Only what changed is written: this runs four times a second, and a
    /// widget that already shows the value is left alone.
    pub fn sync(&self, config: &Config) {
        // A version whose notes have not been opened yet stays marked, across
        // restarts, until the user clicks it once.
        let notes = if config.acknowledged_version == APP_VERSION {
            RELEASE_NOTES_LABEL
        } else {
            RELEASE_NOTES_NEW_LABEL
        };
        if let Some(item) = self.items.item(ID_RELEASE_NOTES) {
            if item.text() != notes {
                item.set_text(notes);
            }
        }
        for (entry, widget) in ENTRIES.iter().zip(self.items.widgets.iter()) {
            let (Kind::Setting(setting), Widget::Check(item)) = (entry.kind, widget) else {
                continue;
            };
            let wanted = setting(config);
            if item.is_checked() != wanted {
                item.set_checked(wanted);
            }
        }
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
        // An item that could not be taken out of the submenu is still in it, so
        // it stays in the list of what the submenu holds: forgetting it made the
        // next rebuild add a second copy of the same entry.
        let mut kept = Vec::new();
        for item in current.iter() {
            if self.items.history.remove(item).is_err() {
                kept.push(item.clone());
            }
        }
        current.clear();
        current.extend(kept);

        for entry in history.iter().take(HISTORY_LIMIT) {
            let label = truncate_label(entry);
            // The id carries the entry itself, so the click cannot land on a
            // different one.
            let item = MenuItem::with_id(format!("{ID_HISTORY_ITEM}{entry}"), label, true, None);
            if self.items.history.append(&item).is_ok() {
                current.push(item);
            }
        }
    }

    /// Reflect the pause state in the menu label and the tooltip.
    pub fn set_paused(&self, paused: bool) {
        self.paused.set(paused);
        let label = if paused {
            "Resume Protection"
        } else {
            "Pause Protection"
        };
        if let Some(item) = self.items.item(ID_PAUSE) {
            if item.text() != label {
                item.set_text(label);
            }
        }
        self.refresh_tooltip();
    }

    /// Note that a release is waiting.
    ///
    /// The startup check is silent by design, but silence is not the same as
    /// invisible: the tooltip is where the finding shows up without a dialog.
    pub fn set_update_available(&self, latest: &str) {
        *self.update_available.borrow_mut() = Some(latest.to_string());
        if let Some(item) = self.items.item(ID_CHECK_UPDATES) {
            if item.text() != CHECK_UPDATES_NEW_LABEL {
                item.set_text(CHECK_UPDATES_NEW_LABEL);
            }
        }
        self.refresh_tooltip();
    }

    /// Note that there is no release waiting after all.
    ///
    /// The entry said "update available" until the process restarted, so a check
    /// that came back up to date left the menu claiming the opposite.
    pub fn clear_update_available(&self) {
        *self.update_available.borrow_mut() = None;
        if let Some(item) = self.items.item(ID_CHECK_UPDATES) {
            if item.text() != CHECK_UPDATES_LABEL {
                item.set_text(CHECK_UPDATES_LABEL);
            }
        }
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
        if let Some(item) = self.items.item(ID_STATUS) {
            if item.text() != text {
                item.set_text(text);
            }
        }
    }

    /// Update the "Run on Startup" checkbox.
    pub fn set_startup_checked(&self, checked: bool) {
        if let Some(item) = self.items.check(ID_STARTUP) {
            if item.is_checked() != checked {
                item.set_checked(checked);
            }
        }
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

/// Shorten a history entry for the menu: 47 characters and an ellipsis once the
/// entry is longer than 50, the cut the Go build made. The entry has no tooltip,
/// so the full text is not shown anywhere - it stays in the config and comes back
/// the next time the entry is cleaned.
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

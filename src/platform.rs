//! Everything that talks to the desktop: the Windows console, the dialogs, the
//! clipboard, the system notification and the helper processes they spawn.
//!
//! Each platform picks its own tool behind the same function, so the command
//! line and the daemon never carry a `cfg` block of their own.

// Only the terminal bell needs it, and that is the branch macOS does not have.
#[cfg(all(unix, not(target_os = "macos")))]
use std::io;
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use purelink::APP_VERSION;

/// Counts the writes [`write_clipboard`] has made.
static WRITES: AtomicU64 = AtomicU64::new(0);

/// Give a one-shot command a console to print on.
///
/// The binary is built for the Windows GUI subsystem so the tray never opens a
/// console window, which also means a command started from a terminal has no
/// console attached and every println! goes nowhere. Attaching to the parent's
/// console (or creating one when there is no parent) and rebinding the standard
/// handles is what makes the documented CLI exist on Windows at all.
#[cfg(target_os = "windows")]
pub(crate) fn attach_console() {
    use std::sync::Once;
    use windows_sys::Win32::System::Console::{AllocConsole, AttachConsole, ATTACH_PARENT_PROCESS};

    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let (output_missing, error_missing) = missing_standard_handles();
        if !output_missing && !error_missing {
            return;
        }
        // SAFETY: no pointers cross this boundary except the ones inside
        // bind_console_handles, which are documented there.
        unsafe {
            // AttachConsole fails when the process already has a console, which
            // is the normal case for one handle missing and one working.
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 && output_missing && error_missing {
                AllocConsole();
            }
        }
        bind_console_handles(output_missing, error_missing);
    });
}

/// Which of the two standard output handles point at nothing.
///
/// Each is judged on its own: stdout can be a file someone redirected to while
/// stderr still has nowhere to go, and a lost stderr is a lost error message.
#[cfg(target_os = "windows")]
fn missing_standard_handles() -> (bool, bool) {
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};

    // SAFETY: GetStdHandle takes a constant id and returns a handle; no pointers
    // cross this boundary.
    unsafe {
        (
            handle_is_missing(GetStdHandle(STD_OUTPUT_HANDLE)),
            handle_is_missing(GetStdHandle(STD_ERROR_HANDLE)),
        )
    }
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
pub(crate) fn attach_console() {}

/// Whether this process was started from a terminal, so a line printed on the way
/// out would actually be read.
///
/// A login item and the Run key start the daemon with no terminal at all; a person
/// who types `purelink` does.
#[cfg(target_os = "windows")]
pub(crate) fn started_from_a_terminal() -> bool {
    use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};

    let (output_missing, _) = missing_standard_handles();
    if !output_missing {
        // A console, or a file a shell redirected to.
        return true;
    }
    // SAFETY: AttachConsole takes a constant id; no pointers cross this
    // boundary except the ones inside bind_console_handles, documented there.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
        return false;
    }
    // Attached: give the missing handles somewhere to go before printing.
    let (output_missing, error_missing) = missing_standard_handles();
    bind_console_handles(output_missing, error_missing);
    true
}

/// The same question on the other platforms, where the answer is the terminal.
#[cfg(not(target_os = "windows"))]
pub(crate) fn started_from_a_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() || std::io::stderr().is_terminal()
}

/// The process's clipboard handle, created on first use.
///
/// It has to outlive the write. On X11 the handle owns the selection: the
/// content is served by the process that set it, and dropping the handle hands
/// it to a clipboard manager if one is running and destroys it when none is. A
/// handle per call therefore loses every write on a desktop without a clipboard
/// manager - the cleaned link is written, the handle drops, and the paste comes
/// back empty - and it opened and closed an X connection twice a second in the
/// daemon besides.
static CLIPBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);

/// How long a caller waits for another thread to finish with the handle.
///
/// A read stuck on a frozen clipboard owner holds the handle for as long as the
/// platform lets it, and a menu click must not wait that out: it says the
/// clipboard is busy instead.
const LOCK_WAIT: Duration = Duration::from_secs(1);

/// Why a clipboard call did not happen.
enum ClipError {
    /// Another thread was still using the handle after [`LOCK_WAIT`].
    Busy,
    /// The clipboard itself refused, for the reason arboard gives.
    Refused(arboard::Error),
}

impl From<arboard::Error> for ClipError {
    fn from(error: arboard::Error) -> Self {
        Self::Refused(error)
    }
}

/// Take the handle, waiting up to `wait` for whoever is using it.
fn lock_clipboard(
    wait: Duration,
) -> Result<MutexGuard<'static, Option<arboard::Clipboard>>, ClipError> {
    let deadline = Instant::now() + wait;
    loop {
        match CLIPBOARD.try_lock() {
            Ok(guard) => return Ok(guard),
            // A panic in one caller must not cost the process its clipboard.
            Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(ClipError::Busy);
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// Whether a handle that answered with `error` is still usable.
///
/// An empty clipboard, a clipboard another program is holding and a format that
/// cannot be converted all leave the handle connected, and dropping it for one
/// of those would throw away the selection this process owns. A dead connection
/// arrives as [`arboard::Error::Unknown`] - the X server restarted, the session
/// ended, the compositor went away - and that handle has to go, or every later
/// call fails on it for the rest of the process's life.
fn handle_survives(error: &arboard::Error) -> bool {
    !matches!(error, arboard::Error::Unknown { .. })
}

/// Run `action` with the clipboard handle, creating it if this is the first use.
///
/// A call that reports a dead connection drops the handle so the next one opens a
/// new one. Keeping it meant a single X server restart silenced the daemon for
/// good: the slot was only ever filled when it was empty, so a dead handle stayed
/// in it and every later read and write failed on it.
fn with_clipboard<T>(
    action: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
) -> Result<T, ClipError> {
    let mut guard = lock_clipboard(LOCK_WAIT)?;
    if guard.is_none() {
        *guard = Some(arboard::Clipboard::new()?);
    }
    // The slot was filled just above.
    let clipboard = guard.as_mut().ok_or(ClipError::Busy)?;
    let outcome = action(clipboard).map_err(ClipError::Refused);
    if let Err(ClipError::Refused(error)) = &outcome {
        if !handle_survives(error) {
            *guard = None;
        }
    }
    outcome
}

/// Read the clipboard, if the platform lets us.
pub(crate) fn read_clipboard() -> Option<String> {
    with_clipboard(|clipboard| clipboard.get_text()).ok()
}

/// What a clipboard read found.
pub(crate) enum ClipboardRead {
    /// The text on the clipboard.
    Text(String),
    /// A clipboard that works and holds nothing this process can read as text.
    Empty,
    /// Another thread held the handle, so nothing was read.
    Busy,
    /// The connection to the display is gone, and this process cannot rebuild it.
    ///
    /// arboard keeps its X11 connection in a process-global, and that global is
    /// only torn down while its own server thread is still alive: once the
    /// connection breaks, the thread has exited, the reference count never falls
    /// back to what the teardown wants, and every later `Clipboard::new()` hands
    /// the dead connection back. Dropping the handle is still the right thing to
    /// do - it costs nothing and it is what recovers a handle that died for
    /// another reason - but the caller has to know that only a fresh process gets
    /// the clipboard back after a display restart.
    Lost,
}

/// Read the clipboard and say whether the connection itself is gone.
pub(crate) fn read_clipboard_state() -> ClipboardRead {
    match with_clipboard(|clipboard| clipboard.get_text()) {
        Ok(text) if !text.is_empty() => ClipboardRead::Text(text),
        Ok(_) => ClipboardRead::Empty,
        Err(ClipError::Refused(error)) if !handle_survives(&error) => ClipboardRead::Lost,
        // Another thread had the handle: nothing was read, and the caller must not
        // mistake that for an empty clipboard.
        Err(ClipError::Busy) => ClipboardRead::Busy,
        // Another program is holding the clipboard: nothing was read, and it is
        // not an empty clipboard either - treating it as one cleared the
        // lost-connection state, counted toward a replacement's trial and spent the
        // startup snapshot on a read that never happened.
        Err(ClipError::Refused(arboard::Error::ClipboardOccupied)) => ClipboardRead::Busy,
        // A clipboard that holds no text is not a lost connection.
        Err(_) => ClipboardRead::Empty,
    }
}

/// How long a menu click waits for the clipboard before answering.
///
/// A frozen clipboard owner holds a read for up to twenty-four seconds on X11 and
/// for ever on Wayland; the loop that answers a click is the same one that pumps
/// the tray, so it gets an answer or gives up.
pub(crate) const CLICK_WAIT: Duration = Duration::from_secs(2);

/// The clipboard text, or the reason there is none, within `wait`.
pub(crate) fn clipboard_text_within(wait: Duration) -> Result<String, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    // The thread may outlive the wait: it is blocked in the platform read and ends
    // when that returns.
    thread::spawn(move || {
        let _ = sender.send(read_clipboard());
    });
    match receiver.recv_timeout(wait) {
        Ok(Some(text)) if !text.is_empty() => Ok(text),
        Ok(Some(_)) => Err("The clipboard is empty.".to_string()),
        Ok(None) => Err("The clipboard could not be read.".to_string()),
        Err(_) => {
            Err("The clipboard did not answer in time: another program is holding it.".to_string())
        }
    }
}

/// Put a tool's result on the clipboard and say what happened.
///
/// Named for where it delivers: every tray tool ends here, and a result that
/// could not be copied has to say so rather than beep as if it worked.
///
/// The caller decides whether success rings, because "Play Sound" is a setting
/// and this function does not read the config: one owner, no scattered checks.
///
/// Every one of these tools beeped whether or not anything had been copied, so a
/// decode that failed looked exactly like one that worked. Success beeps now; a
/// failure shows the tool's own message.
pub(crate) fn deliver_to_clipboard(outcome: Result<String, String>, beep_on_success: bool) {
    match outcome {
        Ok(text) if !text.is_empty() => {
            if write_clipboard(&text) {
                if beep_on_success {
                    beep();
                }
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
pub(crate) fn write_clipboard(text: &str) -> bool {
    let written = with_clipboard(|clipboard| clipboard.set_text(text.to_string())).is_ok();
    if written {
        // Lets a caller that did not make the write itself - the daemon's menu
        // dispatch - see that the clipboard changed.
        WRITES.fetch_add(1, Ordering::Relaxed);
    }
    written
}

/// Write the clipboard and keep serving it for `hold` before returning.
///
/// The daemon can write and carry on: its handle lives as long as it does. A
/// one-shot command cannot, and on X11 and Wayland the content is served by the
/// process that set it. Writing and exiting at once therefore left an empty
/// clipboard behind - `--copy` printed the cleaned link, exited 0, and the paste
/// came back with nothing - because there was no longer anyone to answer the
/// request. Holding the write open is what lets a clipboard manager take the
/// content over, and what answers a paste made inside that window on a desktop
/// that has no manager.
pub(crate) fn write_clipboard_for(text: &str, hold: Duration) -> bool {
    #[cfg(all(unix, not(target_os = "macos")))]
    let written = {
        use arboard::SetExtLinux;
        let deadline = Instant::now() + hold;
        with_clipboard(|clipboard| clipboard.set().wait_until(deadline).text(text.to_string()))
            .is_ok()
    };
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let written = {
        // The other platforms copy the content into the system clipboard, so
        // there is nothing left to serve once the call returns. The write is
        // counted once, below: going through `write_clipboard` counted it twice,
        // which made the daemon's staleness check think a tool had written after
        // every copy it made itself.
        let _ = hold;
        with_clipboard(|clipboard| clipboard.set_text(text.to_string())).is_ok()
    };
    if written {
        WRITES.fetch_add(1, Ordering::Relaxed);
    }
    written
}

/// How many writes this process has made, so a caller can tell whether the
/// action it just ran put something on the clipboard.
pub(crate) fn clipboard_writes() -> u64 {
    WRITES.load(Ordering::Relaxed)
}

/// Short audible confirmation.
pub(crate) fn beep() {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
        // SAFETY: MessageBeep only needs the predefined system sound id.
        unsafe {
            MessageBeep(0xFFFF_FFFF);
        }
    }
    #[cfg(target_os = "macos")]
    {
        // The system sound, played by the same helper every other child process
        // here goes through: no console, no wait.
        spawn_detached(quiet_command("afplay").arg("/System/Library/Sounds/Glass.aiff"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // A terminal bell is silent when stderr is not a terminal, and the
        // daemon is normally started by an autostart entry with no terminal at
        // all, so the sound has to come from a player: canberra speaks the
        // freedesktop sound theme, paplay plays a file. The bell is what is left
        // when neither exists.
        // Both players are run on a thread of their own and waited for: canberra
        // being installed is not the same as it playing anything, and a machine
        // with canberra but no sound theme got silence instead of the fallback.
        // The wait is why this is not the caller's thread.
        thread::spawn(|| {
            let play = |command: &mut ProcessCommand| {
                // The player's own complaints go nowhere: with no sound server it
                // writes two lines about PulseAudio to the daemon's stderr on every
                // cleaned link, which is the journal on a desktop start.
                command
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false)
            };
            let played = play(quiet_command("canberra-gtk-play").args(["--id=message"]))
                || play(
                    quiet_command("paplay").arg("/usr/share/sounds/freedesktop/stereo/bell.oga"),
                );
            if !played {
                use std::io::Write;
                let _ = io::stderr().write_all(&[0x07]);
                let _ = io::stderr().flush();
            }
        });
    }
}

/// Spawn a helper process without flashing a console window on Windows.
pub(crate) fn quiet_command(program: &str) -> ProcessCommand {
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

/// Say something on stderr without risking the process.
///
/// The release profile is `panic = "abort"` and `eprintln!` panics on a closed
/// stderr, so a daemon whose error stream was redirected to something that went
/// away would abort on its next warning - the 7-day rules ticker is the first
/// place that could happen, hours after anyone was watching.
pub(crate) fn warn(message: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{message}");
}

/// Start a helper process and reap it on a thread of its own.
///
/// Rust does not reap a `Child` that is dropped, so every spawn-and-forget left a
/// zombie behind for as long as this process lived: six cleans under the daemon
/// produced six `paplay <defunct>` children, and a long session would have
/// collected one per beep, notification and "open the release notes". The wait
/// runs on a detached thread, so the caller still does not block on the helper
/// and nothing is left for the init process to clean up.
///
/// Reports whether the helper started at all, which is how the beep falls back to
/// the terminal bell when no player is installed.
pub(crate) fn spawn_detached(command: &mut ProcessCommand) -> bool {
    match command.spawn() {
        Ok(mut child) => {
            thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// Open a file or URL with the platform handler.
///
/// The helper is spawned and forgotten, so a helper that could not be started
/// used to fail in silence: "Open Config File", "Open Project Page" and "View
/// Release Notes" then looked like a dead click, with nothing on screen to say
/// why. The failure is reported the way every other tray tool reports one.
pub(crate) fn open_target(target: &str) {
    #[cfg(target_os = "windows")]
    let started = spawn_detached(quiet_command("cmd").args(["/c", "start", "", target]));
    #[cfg(target_os = "macos")]
    let started = spawn_detached(quiet_command("open").arg(target));
    #[cfg(all(unix, not(target_os = "macos")))]
    let started = spawn_detached(quiet_command("xdg-open").arg(target));

    if !started {
        message_error(
            "PureLink",
            &format!(
                "Could not open {target}.\n\nThe helper that opens links and files could not be started, so open it by hand."
            ),
        );
    }
}

/// Modal information dialog, shown without holding the caller's thread.
pub(crate) fn message(title: &str, body: &str) {
    #[cfg(target_os = "windows")]
    show_on_a_thread(title, body, Dialog::Info);
    #[cfg(not(target_os = "windows"))]
    unix_message(title, body);
}

/// Show a Windows box on a thread of its own.
///
/// MessageBoxW pumps this thread's messages, so the tray kept answering while a
/// box was open - but the thread that pumps it is also the thread that reads the
/// clipboard, so every copy made with a box on screen went uncleaned until
/// somebody dismissed it, and a box left open overnight stopped cleaning for the
/// night. A notice is not worth that: the box moves to a thread of its own and
/// the watcher keeps watching.
///
/// The box still belongs to the tray window, so Windows disables that window
/// while the box is open - which is what happened before too, except that the
/// window was not pumping at all while the loop sat inside the dialog.
#[cfg(target_os = "windows")]
fn show_on_a_thread(title: &str, body: &str, kind: Dialog) {
    let title = title.to_string();
    let body = body.to_string();
    thread::spawn(move || {
        show_windows_message(&title, &body, kind);
    });
}

/// The Unix half of [`message`]: a helper process, on a thread of its own.
#[cfg(not(target_os = "windows"))]
fn unix_message(title: &str, body: &str) {
    // The dialog helper below blocks until the box is dismissed, and the daemon
    // calls this from the loop that watches the clipboard and pumps the menu: an
    // open notice used to stop cleaning and queue every menu click behind it. It
    // runs on a thread of its own instead.
    //
    // A zenity that hangs on a broken display would otherwise leave a thread
    // behind for every notice, for the life of the process. Four boxes at once is
    // more than a person can read; beyond that the notification daemon gets the
    // message.
    static OPEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if OPEN.load(Ordering::Relaxed) >= 4 {
        // A tray app started at login has no console to read, and the case the cap
        // exists for - a dialog helper hanging on a broken display - is exactly
        // when nobody is looking at stderr. The overflow goes to the notification
        // daemon instead.
        notify_quietly(title, body);
        return;
    }
    OPEN.fetch_add(1, Ordering::Relaxed);
    let title = title.to_string();
    let body = body.to_string();
    thread::spawn(move || {
        /// Gives the slot back however the dialog ends.
        struct Slot;
        impl Drop for Slot {
            fn drop(&mut self) {
                OPEN.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let _slot = Slot;
        show_unix_message(&title, &body);
    });
}

/// Say something as a desktop notification, without a dialog and without a thread
/// that could hang.
#[cfg(not(target_os = "windows"))]
fn notify_quietly(title: &str, body: &str) {
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display notification {} with title {}",
            applescript_string(body),
            applescript_string(title)
        );
        spawn_detached(quiet_command("osascript").args(["-e", &script]));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        spawn_detached(quiet_command("notify-send").args([title, body]));
    }
}

/// Show a notice and wait for it to be dismissed.
///
/// For a caller that is about to exit: the daemon's failed start has no console
/// on Windows and nothing else to say, so the box is the whole message and the
/// process has to stay alive until it has been read.
pub(crate) fn message_and_wait(title: &str, body: &str) {
    #[cfg(target_os = "windows")]
    {
        show_windows_message(title, body, Dialog::Info);
    }
    #[cfg(not(target_os = "windows"))]
    show_unix_message(title, body);
}

/// The blocking half of [`message`], on the thread that shows it.
#[cfg(not(target_os = "windows"))]
fn show_unix_message(title: &str, body: &str) {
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
        // Only a spawn failure used to fall back to the console, so a zenity that
        // started and exited non-zero - no display, no session bus, which is
        // exactly when the message matters - dropped it silently.
        if !matches!(status, Ok(status) if status.success()) {
            warn(&format!("{title}: {body}"));
        }
    }
}

/// Modal error dialog: the same box with the error icon.
pub(crate) fn message_error(title: &str, body: &str) {
    #[cfg(target_os = "windows")]
    show_on_a_thread(title, body, Dialog::Error);
    #[cfg(not(target_os = "windows"))]
    {
        // The other platforms pick their icon from the call itself, so the same
        // dialog carries the error text.
        unix_message(title, body);
    }
}

/// Modal yes/no dialog, defaulting to "no" when no dialog tool exists.
pub(crate) fn confirm(title: &str, body: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        show_windows_message(title, body, Dialog::Question)
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display dialog {} with title {} buttons {{\"No\", \"Yes\"}} default button \"No\"",
            applescript_string(body),
            applescript_string(title)
        );
        match quiet_command("osascript").args(["-e", &script]).output() {
            Ok(output) => String::from_utf8_lossy(&output.stdout).contains("Yes"),
            Err(_) => false,
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        match quiet_command("zenity")
            .args(["--question", "--title", title, "--text", body])
            .status()
        {
            Ok(status) => status.success(),
            Err(_) => {
                warn(&format!(
                    "{title}: {body} (no dialog tool available, assuming no)"
                ));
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
pub(crate) fn set_dialog_parent(handle: isize) {
    DIALOG_PARENT.store(handle, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(target_os = "windows")]
fn show_windows_message(title: &str, body: &str, kind: Dialog) -> bool {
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
pub(crate) fn notify_update(tray_handle: Option<isize>) {
    let title = format!("PureLink updated to {APP_VERSION}");
    let body = "Open the tray menu and View Release Notes to see what changed.";

    #[cfg(target_os = "windows")]
    {
        if let Some(handle) = tray_handle {
            thread::spawn(move || windows_balloon(handle, &title, body));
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
        spawn_detached(quiet_command("osascript").args(["-e", &script]));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = tray_handle;
        spawn_detached(quiet_command("notify-send").args([title.as_str(), body]));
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
#[cfg(test)]
mod tests {
    use super::*;

    /// The handle is only thrown away when the connection itself is gone.
    ///
    /// Dropping it for an empty clipboard would lose the selection this process
    /// owns, and dropping it for a clipboard another program holds would make the
    /// retry in the watcher pointless; keeping a dead one is the bug that
    /// silenced the daemon after an X server restart.
    #[test]
    fn only_a_dead_connection_costs_the_handle() {
        assert!(handle_survives(&arboard::Error::ContentNotAvailable));
        assert!(handle_survives(&arboard::Error::ClipboardOccupied));
        assert!(handle_survives(&arboard::Error::ClipboardNotSupported));
        assert!(handle_survives(&arboard::Error::ConversionFailure));
        assert!(!handle_survives(&arboard::Error::Unknown {
            description: "X11 server connection timed out because it was unreachable".to_string(),
        }));
    }

    /// A helper that cannot be started is reported.
    ///
    /// `open_target` is the caller that matters: a click on "Open Config File",
    /// "Open Project Page" or "View Release Notes" did nothing at all when its
    /// helper was missing, because the result of the spawn was thrown away.
    #[test]
    fn a_helper_that_cannot_start_is_reported() {
        assert!(!spawn_detached(&mut quiet_command(
            "/nonexistent/purelink-helper"
        )));
    }
}

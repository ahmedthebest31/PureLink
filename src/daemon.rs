//! The tray daemon: the single-instance lock, the clipboard watcher, the menu
//! dispatch, the updater and the notices its workers report back.

use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use fs2::FileExt;
use purelink::{
    convert_to_wsl, decode_base64, decode_jwt_payload, encode_base64, format_json, generate_uuid,
    telegram_link, unix_timestamp, url_decode, url_encode, whatsapp_link, CleanResult, Config,
    Engine, UpdateCheck, APP_VERSION, LOCK_FILE_NAME, PROJECT_URL, RELEASE_NOTES_URL,
};

use crate::autostart::Autostart;
#[cfg(target_os = "windows")]
use crate::platform::set_dialog_parent;
use crate::platform::{
    beep, clipboard_text_within, clipboard_writes, confirm, deliver_to_clipboard, message,
    message_and_wait, message_error, notify_update, open_target, read_clipboard_state, warn,
    write_clipboard, ClipboardRead, CLICK_WAIT,
};
use crate::session::{open_engine, Options};
use crate::tray::{self, Action, Tray};

/// Set on the process a self-update starts, so it waits for the old one to let
/// go of the single-instance lock instead of losing the race and quitting.
const RESTART_ENV: &str = "PURELINK_RESTART";

/// Set on a process this daemon started to get its clipboard back, so a display
/// that keeps dropping the connection cannot turn into a restart loop.
const CLIPBOARD_RESTART_ENV: &str = "PURELINK_CLIPBOARD_RESTART";

/// Carries the pause state into a replacement, which would otherwise come back
/// unpaused and reset the status line.
const PAUSED_ENV: &str = "PURELINK_PAUSED";

/// The file a replacement writes once it holds the lock and its tray is up.
const READY_ENV: &str = "PURELINK_READY_FILE";

/// How long the old process waits for that acknowledgement.
///
/// It has to outlast the replacement's own start - up to three seconds for the
/// lock and five tray attempts two seconds apart - or the handoff gives up on a
/// process that is still coming up.
const READY_TIMEOUT: Duration = Duration::from_secs(15);

/// Whether this process is a replacement that has not yet read the clipboard.
///
/// A process started by the daemon to get its clipboard back may restart itself
/// again only after a read has worked: one that cannot read at all is the end of
/// the chain and says so instead of spawning another.
static REPLACEMENT_ON_TRIAL: AtomicBool = AtomicBool::new(false);

/// How many refused clipboard writes in a row the watcher retries.
///
/// At one poll per 500 ms this is four seconds: long enough for a program that
/// grabbed the clipboard to let go of it, short enough that the daemon stops
/// rewriting at a clipboard that will not take anything.
const WRITE_ATTEMPTS: u32 = 8;

/// Reported when a second copy loses the single-instance lock.
///
/// It is not a failure: the Run key and the macOS launch agent both start a copy
/// at login, and a launch agent that is loaded while PureLink is already running
/// starts another one immediately. `cli::run` reads it to pick the exit code.
pub(crate) const ALREADY_RUNNING: &str = "PureLink is already running!";

/// Single-instance lock held for the lifetime of the daemon.
struct InstanceLock {
    /// The lock lives as long as this handle: the file stays locked while the
    /// process holds it open, so the field exists to keep it open and is never
    /// read.
    #[allow(dead_code)]
    file: std::fs::File,
}

/// What the copy holding the single-instance lock left behind for the next one.
pub(crate) struct RunningCopy {
    /// The executable the owner file names, as far as it can be trusted.
    pub(crate) owner: LockOwner,
    /// The settings folder both copies read.
    pub(crate) config_dir: PathBuf,
}

/// What the file beside the lock says about the copy that holds it.
///
/// Three states, because the message says something different for each and must
/// never invent a path: nothing written at all, something written that cannot be
/// believed, and a name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LockOwner {
    /// No owner file: the running copy does not record itself.
    NotRecorded,
    /// The file is there but unreadable, empty, or not in the shape written here.
    Unreadable,
    /// The executable the owner named.
    Named(PathBuf),
}

/// The copy that holds the lock, as the losing process can see it.
///
/// Best effort by design: a copy that does not record itself - an older build -
/// still gives the settings folder back, and the caller says the path is unknown
/// instead of inventing one.
pub(crate) fn running_copy(options: &Options) -> Option<RunningCopy> {
    let engine = match &options.config_dir {
        Some(dir) => Engine::with_dir(dir.clone()),
        None => Engine::new(),
    }
    .ok()?;
    let config_dir = engine.config_path().parent()?.to_path_buf();
    let owner = read_lock_owner(&owner_path(&config_dir.join(LOCK_FILE_NAME)));
    Some(RunningCopy { owner, config_dir })
}

/// The file that names the copy holding the lock.
///
/// It sits beside the lock and is deliberately not the lock itself. The lock is
/// held with `LockFileEx`, and Windows enforces a byte-range lock on reads, so the
/// file the owner has locked cannot be read by the process that wants to name it -
/// which is exactly the process that needs to. One file, one job.
fn owner_path(lock: &Path) -> PathBuf {
    let mut name = lock.as_os_str().to_os_string();
    name.push(".owner");
    PathBuf::from(name)
}

/// Read the owner file, and say what can be believed of it.
fn read_lock_owner(path: &Path) -> LockOwner {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_owner(&text),
        // Nothing written: a copy that does not record itself.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => LockOwner::NotRecorded,
        // There but unreadable - another program holding it, a permission that
        // changed under it - which is not the same as nothing written.
        Err(_) => LockOwner::Unreadable,
    }
}

/// Parse the owner file.
///
/// The shape is fixed and checked rather than searched: a `pid=` line holding
/// digits, then an `exe=` line holding an absolute path. Anything else is
/// [`LockOwner::Unreadable`] - a half-written file, a file another program owns, a
/// file someone edited - because this name is shown to a person as the copy that
/// is running, and a wrong path is worse than no path. Lines after the two are
/// ignored, so a field can be added later without making every older file
/// nonsense.
pub(crate) fn parse_owner(text: &str) -> LockOwner {
    let mut lines = text.lines();
    let Some(pid) = lines.next().and_then(|line| line.strip_prefix("pid=")) else {
        return LockOwner::Unreadable;
    };
    if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return LockOwner::Unreadable;
    }
    let Some(exe) = lines.next().and_then(|line| line.strip_prefix("exe=")) else {
        return LockOwner::Unreadable;
    };
    let path = PathBuf::from(exe);
    if exe.is_empty() || !path.is_absolute() {
        return LockOwner::Unreadable;
    }
    LockOwner::Named(path)
}

/// Record who holds the lock, so the next copy can name it.
///
/// Written to the file beside the lock, which nobody locks, and truncated every
/// time: a process that died must not leave a name behind that the next copy would
/// believe. Every failure is ignored - a copy that cannot say who it is still holds
/// the lock, and the next one then reports the path as unknown.
fn record_lock_owner(lock_path: &Path) {
    let mut text = format!("pid={}\n", std::process::id());
    if let Ok(exe) = std::env::current_exe() {
        text.push_str("exe=");
        text.push_str(&exe.display().to_string());
        text.push('\n');
    }
    let path = owner_path(lock_path);
    if std::fs::write(&path, text).is_err() {
        // A file left from the previous owner would name the wrong copy, so a
        // write that failed takes it away rather than leaving it standing.
        let _ = std::fs::remove_file(&path);
    }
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
        record_lock_owner(&path);
        return Ok(InstanceLock { file });
    }

    // The restart after a self-update is spawned before this process has
    // finished exiting, so give it a few seconds to take the lock.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => {
                record_lock_owner(&path);
                return Ok(InstanceLock { file });
            }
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

/// What the watcher should do about a lost clipboard connection.
#[derive(Debug, PartialEq, Eq)]
enum Restart {
    /// Nothing: no loss, or one this process cannot answer for.
    No,
    /// Start a replacement.
    Spawn,
    /// This process is an unproven replacement: report the loss instead of
    /// starting another.
    GiveUp,
}

/// Decide that, as a pure function of what the loop knows.
///
/// A loss only counts when this process has read the clipboard successfully at
/// least once (otherwise it is a replacement whose display is not back), the
/// display is reachable, and no restart has been tried for this loss. A
/// replacement still on trial reports the loss instead of starting another
/// process: it has read the clipboard, so the display is back, and losing it
/// again that soon is not something another start can fix.
fn restart_decision(
    lost: bool,
    worked: bool,
    tried: bool,
    display_ready: bool,
    on_trial: bool,
) -> Restart {
    if !(lost && worked && !tried && display_ready) {
        return Restart::No;
    }
    if on_trial {
        Restart::GiveUp
    } else {
        Restart::Spawn
    }
}

/// How long a lost clipboard is waited for before the daemon stops holding the
/// single-instance lock.
///
/// A display that never comes back leaves this process alive and invisible: its
/// tray died with the display, it cannot read the clipboard again, and the next
/// login's autostart is told "already running" and quits - so the tray never comes
/// back at all, and nothing says why.
const LOST_GIVE_UP: Duration = Duration::from_secs(5 * 60);

/// How long a fresh launch may fail to read the clipboard before it says so.
///
/// A process that has never read the clipboard is not restarted - it may be a
/// replacement whose display is not back - so the give-up timer never fires for it,
/// and on a session it cannot read (a Wayland compositor that will not hand it over,
/// a display it cannot reach) the tray sits there looking alive while every copy does
/// nothing. It says so once, a few seconds in.
const UNREADABLE_GRACE: Duration = Duration::from_secs(10);

/// How many times a stopped clipboard thread is replaced before the loop stops
/// trying and says so.
const WORKER_RESPAWNS: u32 = 3;

/// How many good reads a replacement needs before its trial is over.
const TRIAL_READS: u32 = 10;

/// The trial a replacement's clipboard connection is on.
///
/// A replacement that has read the clipboard is not yet trusted with another
/// restart: a display that comes back and drops again within seconds would
/// otherwise turn into a chain of restarts, each one leaving the user with a new
/// process and no working clipboard. Ten good reads - about five seconds at the
/// poll interval - is what counts as having settled.
#[derive(Default)]
struct Trial {
    good_reads: u32,
}

impl Trial {
    /// Note a read that worked, and say whether the trial is now over.
    fn note_read(&mut self) -> bool {
        self.good_reads += 1;
        self.good_reads >= TRIAL_READS
    }
}

/// What this process knows about the clipboard connection it lost.
#[derive(Default)]
struct Recovery {
    /// The display connection is gone and the clipboard has to be rebuilt in a
    /// new process.
    lost: bool,
    /// A restart has been tried for this loss.
    tried: bool,
    /// When the loss was first seen, so a display that never comes back can be
    /// given up on.
    lost_since: Option<Instant>,
}

impl Recovery {
    /// A read that happened: whatever loss this process knew about is over.
    ///
    /// The attempt goes with it. Kept for the life of the process, one failed or
    /// refused restart disabled recovery for good: a display that came back and
    /// was lost a second time was never answered, and the daemon watched a
    /// clipboard it could no longer read.
    fn read_worked(&mut self) {
        self.lost = false;
        self.tried = false;
        self.lost_since = None;
    }

    /// A read that could not happen because the connection is gone.
    fn read_lost(&mut self) {
        self.lost = true;
        // The first loss keeps the time: a display that stays away is what the
        // give-up timer is about, not the last failed read.
        self.lost_since.get_or_insert_with(Instant::now);
    }

    /// How long the clipboard has been lost, if it is lost.
    fn lost_for(&self) -> Option<Duration> {
        self.lost_since.map(|since| since.elapsed())
    }

    /// Decide what to do about the connection.
    ///
    /// It records nothing: an attempt is only spent once something was actually
    /// started, and only the caller knows whether that happened.
    fn decide(&self, worked: bool, display_ready: bool, on_trial: bool) -> Restart {
        restart_decision(self.lost, worked, self.tried, display_ready, on_trial)
    }

    /// This loss has been answered: do not answer it twice.
    fn record_attempt(&mut self) {
        self.tried = true;
    }
}

/// What became of an attempt to hand the clipboard to a new process.
enum Handoff {
    /// The replacement is up, holds the lock and has its own tray.
    HandedOver,
    /// A child was started but never acknowledged: it was killed and the lock is
    /// back with this process.
    Abandoned,
    /// No child was started at all - the executable could not be found, or it
    /// could not be run - and the lock was never released.
    NotStarted,
}

/// Whether an answer about the clipboard is older than a write to it.
fn answer_is_stale(writes_now: u64, writes_at_request: u64) -> bool {
    writes_now != writes_at_request
}

/// How many times a process tries to build its tray.
fn tray_attempts(replacement: bool) -> u32 {
    if replacement {
        5
    } else {
        1
    }
}

/// One piece of work for the clipboard thread.
enum ClipboardJob {
    /// Read the clipboard.
    Read,
    /// Clean this text, which the watcher has just decided is new.
    Clean(String),
    /// Write a result whose write was refused a moment ago.
    ///
    /// The clean has already run, and with Unshorten on it was a HEAD and a GET:
    /// cleaning again for every retry repeated those round trips for the same link.
    Write {
        original: String,
        result: CleanResult,
    },
}

/// What that thread sends back.
enum ClipboardDone {
    Read(ClipboardRead),
    Cleaned {
        original: String,
        result: CleanResult,
        outcome: CleanOutcome,
    },
}

/// What happened to the cleaned text.
///
/// The write is decided on the worker, after the clean and before it: a clean can
/// take seconds (Unshorten is a HEAD and then a GET), and a link copied while it
/// ran is the user's newest one. Writing the old result over it destroyed that
/// copy - it never reached the clipboard as anything but the previous link, and
/// the next poll then saw the cleaned old text and had nothing to do.
#[derive(Debug, PartialEq, Eq)]
enum CleanOutcome {
    /// The clipboard still held the text the clean came from, and the result is
    /// on it now.
    Written,
    /// The clipboard refused the write. It still holds the original.
    Refused,
    /// Cleaning changed nothing, so nothing was written.
    Unchanged,
    /// The clipboard holds something else now: a copy landed while the clean ran,
    /// or it could not be read. Nothing was written and the next poll cleans what
    /// is really there.
    Replaced,
}

/// Whether the cleaned text may go back on the clipboard.
///
/// Only when the clipboard still holds the text the clean came from: a copy that
/// landed while the clean ran is the user's newest link, and writing over it
/// destroys it before anything reads it.
fn may_write_cleaned(cleaned: &str, original: &str, current: &ClipboardRead) -> bool {
    cleaned != original && matches!(current, ClipboardRead::Text(text) if text == original)
}

/// What the outcome of a clean is, given what the clipboard holds and whether the
/// write it asked for happened.
///
/// Pure, so all four answers - and a clipboard that is lost or busy - can be
/// checked without one.
fn decide_clean_outcome(
    cleaned: &str,
    original: &str,
    current: &ClipboardRead,
    wrote: bool,
) -> CleanOutcome {
    if cleaned == original {
        CleanOutcome::Unchanged
    } else if may_write_cleaned(cleaned, original, current) {
        if wrote {
            CleanOutcome::Written
        } else {
            CleanOutcome::Refused
        }
    } else {
        // A copy landed, or the clipboard could not be read: nothing was written
        // and the next poll cleans what is really there.
        CleanOutcome::Replaced
    }
}

/// Tells the loop the clipboard thread is gone, however it went.
///
/// A `Drop` guard rather than a message at the end of the thread: a panic unwinds
/// through it just the same, and a thread that simply returns says so too. Without
/// it the loop keeps `busy` set, never sends another read, and the tray keeps
/// answering while nothing is ever cleaned again - a process that looks alive and
/// does nothing.
struct GoneOnExit(Arc<AtomicBool>);

impl Drop for GoneOnExit {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// The clipboard thread and the channels the loop talks to it over.
struct Workers {
    jobs: Sender<ClipboardJob>,
    done: Receiver<ClipboardDone>,
    gone: Arc<AtomicBool>,
}

impl Workers {
    /// Start the clipboard thread over `engine`.
    fn spawn(engine: Arc<Engine>) -> Self {
        Self::spawn_with(move |job| {
            Some(match job {
                ClipboardJob::Read => ClipboardDone::Read(read_clipboard_state()),
                ClipboardJob::Write { original, result } => {
                    // Only the write is retried: the clipboard still has to hold the
                    // text the result came from, so a copy that landed in between is
                    // not written over.
                    let current = read_clipboard_state();
                    let wrote = may_write_cleaned(&result.text, &original, &current)
                        && write_clipboard(&result.text);
                    let outcome = decide_clean_outcome(&result.text, &original, &current, wrote);
                    ClipboardDone::Cleaned {
                        original,
                        result,
                        outcome,
                    }
                }
                ClipboardJob::Clean(text) => {
                    // Unrecorded: the counter and the history are written by the
                    // loop, and only for a result that reached the clipboard.
                    let result = engine.clean_unrecorded(&text);
                    // Confirm and write here, not in the loop: the loop must never
                    // block on arboard, and the answer the user cares about is
                    // whether the clipboard still holds what was cleaned.
                    let current = read_clipboard_state();
                    // The read and the write are two calls, so a copy that lands
                    // between them is still written over: arboard has no
                    // compare-and-swap, and this is as close as it gets.
                    let wrote = may_write_cleaned(&result.text, &text, &current)
                        && write_clipboard(&result.text);
                    let outcome = decide_clean_outcome(&result.text, &text, &current, wrote);
                    ClipboardDone::Cleaned {
                        original: text,
                        result,
                        outcome,
                    }
                }
            })
        })
    }

    /// Start a thread whose handler is given, so a test can make it stop.
    fn spawn_with<F>(mut handle: F) -> Self
    where
        F: FnMut(ClipboardJob) -> Option<ClipboardDone> + Send + 'static,
    {
        let (jobs, job_rx) = mpsc::channel::<ClipboardJob>();
        let (done, done_rx) = mpsc::channel::<ClipboardDone>();
        let gone = Arc::new(AtomicBool::new(false));
        let thread_gone = Arc::clone(&gone);
        thread::spawn(move || {
            let _gone = GoneOnExit(thread_gone);
            for job in job_rx {
                let Some(answer) = handle(job) else {
                    continue;
                };
                if done.send(answer).is_err() {
                    break;
                }
            }
        });
        Self {
            jobs,
            done: done_rx,
            gone,
        }
    }

    /// Hand a job over. False means the thread is no longer there.
    fn send(&self, job: ClipboardJob) -> bool {
        self.jobs.send(job).is_ok()
    }

    /// What the thread finished since the last pass.
    fn next_answer(&self) -> Option<ClipboardDone> {
        self.done.try_recv().ok()
    }

    /// Whether the thread has stopped. Answering twice gives the same answer: the
    /// loop asks on every pass.
    fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }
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
    /// "Clear Data & History" was confirmed on a worker and the reset is done.
    Cleared,
}

/// Run `work` on its own thread and report the notice back to the daemon loop.
///
/// Every worker has the same shape - take the engine, produce one notice, send
/// it - so that shape is written once here.
fn spawn_worker<F>(engine: Arc<Engine>, sender: Sender<Notice>, work: F)
where
    F: FnOnce(&Engine) -> Notice + Send + 'static,
{
    thread::spawn(move || {
        let notice = work(&engine);
        let _ = sender.send(notice);
    });
}

/// Spawn a worker that refreshes the tracking rules.
fn spawn_rules_update(engine: Arc<Engine>, sender: Sender<Notice>) {
    spawn_worker(engine, sender, |engine| {
        match engine.update_rules(Duration::from_secs(10)) {
            Ok(()) => Notice::Info {
                title: "Success".to_string(),
                body: "Filters updated successfully!".to_string(),
            },
            Err(err) => Notice::Error {
                title: "Error".to_string(),
                body: format!("Update failed: {err}"),
            },
        }
    });
}

/// Spawn a worker that asks GitHub for a new release.
///
/// `silent` keeps the answer off the screen (that is the startup check), and
/// `force` decides whether a release the user already declined may be offered
/// again.
fn spawn_update_check(engine: Arc<Engine>, sender: Sender<Notice>, silent: bool, force: bool) {
    spawn_worker(engine, sender, move |engine| {
        let result = engine
            .check_for_updates(force)
            .map_err(|err| err.to_string());
        Notice::UpdateCheck { result, silent }
    });
}

/// Ask whether to install the waiting release, then do it.
///
/// The question and the download both happen off the daemon loop, so the watcher
/// keeps watching and the menu keeps answering while the box is on screen.
fn spawn_update_offer(
    engine: Arc<Engine>,
    sender: Sender<Notice>,
    current: String,
    latest: String,
    url: Option<String>,
    checksum: Option<String>,
) {
    thread::spawn(move || {
        let body = format!(
            "You are on {current}. Update {latest} is available.\nDo you want to download and install it now?"
        );
        if !confirm("Update Available", &body) {
            let _ = engine.skip_version(&latest);
            return;
        }
        let Some(url) = url else {
            let _ = sender.send(Notice::Error {
                title: "Update Error".to_string(),
                body: format!(
                    "No compatible binary found for {} in this release.",
                    purelink::host_target()
                ),
            });
            return;
        };
        let result = engine
            .download_and_install(&url, checksum.as_deref())
            .map_err(|err| err.to_string());
        let _ = sender.send(Notice::Installed(result));
    });
}

/// How long the rule ticker waits before looking again when nothing is due.
const TICKER_POLL: Duration = Duration::from_secs(60);

/// How long it waits after a refresh that failed, or one that left the list due.
const TICKER_RETRY: Duration = Duration::from_secs(60 * 60);

/// One pass of the rule ticker: refresh the list when it is due, and answer how long to
/// wait before the next pass.
///
/// The thread body is one call to this in a loop, so the decision can be read - and,
/// when nothing is due, tested - without a network or a week of waiting.
fn ticker_pass(engine: &Engine, now: u64) -> Duration {
    if !purelink::rules_refresh_due(now, engine.config().rules_updated_at) {
        // A minute at a time, not the whole wait. The stamp can become due while this
        // sleeps - `purelink config reset` sets it to zero, which is what the README
        // documents - and `thread::sleep` counts monotonic time, which stops while the
        // machine is suspended, so a laptop asleep for a week came back with the refresh
        // still days away. One config read a minute is nothing next to the loop's forty
        // passes a second.
        return TICKER_POLL;
    }
    if let Err(err) = engine.update_rules(Duration::from_secs(10)) {
        warn(&format!("rules update failed: {err}"));
        // A failed refresh must not turn into a busy loop: an hour, then try again.
        return TICKER_RETRY;
    }
    // A successful refresh normally moves the stamp, so the next pass finds nothing to
    // do. It does not always: the stamp write is best-effort, so a read-only config
    // directory, a full disk or a lock on the file leaves it where it was - and before
    // the epoch `unix_now` is zero, which means "never refreshed". Recomputing then
    // answered "now" again and fetched at once, over and over, limited only by the HTTP
    // timeout: the host and the disk hammered for as long as the daemon ran.
    if purelink::rules_refresh_due(purelink::unix_now(), engine.config().rules_updated_at) {
        return TICKER_RETRY;
    }
    TICKER_POLL
}

/// Refresh the tracking-rule list when it is due, for as long as the daemon runs.
fn rules_ticker(engine: Arc<Engine>) {
    loop {
        let wait = ticker_pass(&engine, purelink::unix_now());
        thread::sleep(wait);
    }
}

/// The tray daemon: tray icon, clipboard watcher, menu dispatch, updater.
pub(crate) fn run_daemon(options: &Options) -> Result<u8, String> {
    cleanup_old_binaries();
    let (engine, config_warning, upgraded) = open_engine(options)?;
    let engine = Arc::new(engine);
    // Held in an Option: the handoff to a replacement releases it, and takes it
    // back if the replacement never comes up.
    let mut lock = Some(acquire_lock(&engine)?);

    // macOS needs AppKit initialised before the tray icon exists, so the run
    // loop gets one slice first. Other platforms have nothing to pump yet.
    #[cfg(target_os = "macos")]
    tray::pump();

    // A replacement started by this daemon comes up while the display it was
    // waiting for may still be settling, so it retries before giving up. A normal
    // launch does not: if the display is not there, that is the answer.
    let clipboard_replacement = std::env::var_os(CLIPBOARD_RESTART_ENV).is_some();
    let replacement = std::env::var_os(RESTART_ENV).is_some() || clipboard_replacement;
    let tray = build_tray(&engine, tray_attempts(replacement))?;
    // Tell the process that started us that the lock and the tray are both ours.
    // Until it hears that, it keeps its own lock and its own tray, and a
    // replacement that dies on the way up leaves something running.
    if let Some(path) = std::env::var_os(READY_ENV) {
        let _ = std::fs::write(path, b"1");
    }
    #[cfg(target_os = "windows")]
    set_dialog_parent(tray.window_handle());
    // The login entry belongs beside the settings it starts: `--config-dir`
    // moves both.
    let autostart = Autostart::new(engine.config_path().parent());
    let startup_enabled = autostart.is_enabled();
    tray.set_startup_checked(startup_enabled);
    // A winget upgrade or a download from the releases page leaves the startup
    // entry pointing at the previous install. That copy then starts with Windows,
    // the new one exits with "already running", and the tray the user sees is the
    // old build. Point the entry at this binary.
    if startup_enabled {
        if let Err(err) = autostart.enable() {
            warn(&format!("could not refresh the startup entry: {err}"));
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

    // The rule list is refreshed on the clock, not seven days after this process
    // started: a desktop that reboots every day restarted that wait with it, so the
    // list never refreshed and the README's "every 7 days" was never true on any
    // machine that is not left running for a week.
    let ticker_engine = Arc::clone(&engine);
    thread::spawn(move || rules_ticker(ticker_engine));

    // The watcher owns everything the loop remembers about the clipboard: the worker
    // thread, the text it last saw, the read schedule and the recovery state. The loop
    // below keeps the tray, the menu and the notices.
    if std::env::var_os(CLIPBOARD_RESTART_ENV).is_some() {
        REPLACEMENT_ON_TRIAL.store(true, Ordering::Relaxed);
    }
    let mut watcher = Watcher::new(
        Arc::clone(&engine),
        clipboard_replacement,
        // A replacement comes back the way it went: pause is not something a recovery
        // may quietly undo, and the status line has to say which state it is in.
        std::env::var_os(PAUSED_ENV).is_some_and(|value| value == "1"),
    );
    watcher.show_state(&tray);

    loop {
        tray::pump();

        while let Some(action) = Tray::next_action() {
            if let Some(code) = handle_action(action, &mut watcher, &tray, &autostart, &sender) {
                return Ok(code);
            }
        }

        while let Ok(notice) = receiver.try_recv() {
            if let Some(code) = show_notice(notice, &engine, &tray, &sender) {
                return Ok(code);
            }
        }

        if let Some(code) = watcher.tick(&tray, &mut lock, Instant::now())? {
            return Ok(code);
        }

        thread::sleep(Duration::from_millis(25));
    }
}

/// Everything the clipboard watcher remembers between passes.
///
/// One field per thing the pass keeps between calls, each with what it guards, so
/// the watcher can be read without scrolling through the loop body.
struct Watcher {
    engine: Arc<Engine>,
    /// The clipboard thread and the channels the loop talks to it over.
    workers: Workers,
    /// How many times the thread has been replaced, so a panic that repeats does not
    /// become a restart loop of its own.
    respawns: u32,
    /// Whether the "thread kept stopping" message has been shown.
    worker_warned: bool,
    /// One job in flight at a time: the thread is busy until it answers, so a frozen
    /// clipboard owner costs a poll instead of the loop.
    busy: bool,
    /// The write counter when the job was handed over: a tool that wrote after that
    /// has already dealt with the text the answer brings back.
    job_writes: u64,
    /// The clipboard was already there when the watcher started, so the first read is
    /// the snapshot and nothing is cleaned from it.
    first_read: bool,
    /// Whether this process has ever read the clipboard. A process that never managed
    /// it is not restarted: it is the replacement, and its display is not back yet.
    clipboard_worked: bool,
    /// What this process knows about a lost clipboard connection, and what it has
    /// already tried about it.
    recovery: Recovery,
    /// A replacement's connection is on trial until it has settled.
    trial: Trial,
    /// The give-up message is a dialog, and a display that flaps can reach that state
    /// more than once: once is enough.
    gave_up: bool,
    /// The same for a restart that could not even be started.
    restart_failed: bool,
    /// How many starts in a row failed before a child existed.
    spawn_failures: u32,
    /// The text whose write was refused, with its result, so the retry is a write
    /// rather than another clean.
    refused_write: Option<(String, CleanResult)>,
    /// How many writes in a row were refused, so a clipboard another program is
    /// holding is retried for a moment and then let go.
    refused_writes: u32,
    /// A clipboard another program is holding refuses the write; say so once rather
    /// than rewriting and beeping at it every tick.
    clipboard_warned: bool,
    /// Whether a launch that cannot read the clipboard has said so.
    said_unreadable: bool,
    /// The text this process last saw on the clipboard.
    last_text: String,
    /// When the next clipboard read may be sent.
    next_clipboard: Instant,
    /// When the menu is next synced with the settings and rule files.
    next_sync: Instant,
    /// Whether the display answers, sampled once a second rather than every pass.
    display_ready_now: bool,
    /// When the display is sampled again.
    next_display_check: Instant,
    /// Whether the user paused cleaning. Reads continue while paused.
    paused: bool,
    /// Whether this process was started to take the clipboard over from another.
    clipboard_replacement: bool,
}

impl Watcher {
    fn new(engine: Arc<Engine>, clipboard_replacement: bool, paused: bool) -> Self {
        Self {
            workers: Workers::spawn(Arc::clone(&engine)),
            engine,
            respawns: 0,
            worker_warned: false,
            busy: false,
            job_writes: clipboard_writes(),
            first_read: true,
            clipboard_worked: false,
            recovery: Recovery::default(),
            trial: Trial::default(),
            gave_up: false,
            restart_failed: false,
            spawn_failures: 0,
            refused_write: None,
            refused_writes: 0,
            clipboard_warned: false,
            said_unreadable: false,
            last_text: String::new(),
            next_clipboard: Instant::now(),
            next_sync: Instant::now() + Duration::from_millis(250),
            display_ready_now: display_ready(),
            next_display_check: Instant::now() + Duration::from_secs(1),
            paused,
            clipboard_replacement,
        }
    }

    /// Put the watcher's state on the tray: the pause flag and the status line.
    fn show_state(&self, tray: &Tray) {
        tray.set_paused(self.paused);
        tray.set_status_text(if self.paused {
            "Status: Paused"
        } else {
            "Status: Active"
        });
    }

    /// One pass of the watcher: notice a stopped thread, take its answer, decide the
    /// next read and the next restart, and sync the menu.
    ///
    /// `Some(code)` means the daemon should stop with that code.
    fn tick(
        &mut self,
        tray: &Tray,
        lock: &mut Option<InstanceLock>,
        now: Instant,
    ) -> Result<Option<u8>, String> {
        self.check_workers();

        if let Some(answer) = self.workers.next_answer() {
            self.busy = false;
            match answer {
                ClipboardDone::Read(read) => self.handle_read(read),
                ClipboardDone::Cleaned {
                    original,
                    result,
                    outcome,
                } => self.handle_cleaned(tray, original, result, outcome),
            }
        }

        self.poll_clipboard(now);

        if let Some(code) = self.check_display(lock, now)? {
            return Ok(Some(code));
        }

        self.notice_unreadable();
        self.sync_settings(tray, now);

        Ok(None)
    }

    /// Replace a clipboard thread that stopped.
    ///
    /// Without this, `self.busy` stays set for ever: no read is sent again, so no
    /// answer arrives, so nothing notices.
    fn check_workers(&mut self) {
        // A clipboard thread that stopped would otherwise leave `self.busy` set for
        // ever: no read is sent again, so no answer arrives, so nothing notices.
        if self.workers.is_gone() {
            self.busy = false;
            if self.respawns < WORKER_RESPAWNS {
                self.respawns += 1;
                warn("the clipboard thread stopped; starting a new one");
                self.workers = Workers::spawn(Arc::clone(&self.engine));
            } else if !self.worker_warned {
                self.worker_warned = true;
                message_error(
                    "Clipboard",
                    "PureLink's clipboard thread kept stopping. Restart PureLink.",
                );
            }
        }
    }

    /// Take one answer from the clipboard thread.
    fn handle_read(&mut self, read: ClipboardRead) {
        // Only a read that happened says anything about the connection
        // or the clipboard: `Busy` means another thread held the
        // handle and nothing was read at all.
        if matches!(read, ClipboardRead::Text(_) | ClipboardRead::Empty) {
            // The connection is back, so a loss seen before this one
            // is spent: without this, a replacement that saw one bad
            // read before its first good one restarted again the
            // moment it worked.
            self.recovery.read_worked();
            // A read that works says the machine is back to normal, so
            // the streak of starts that failed is over too: kept for the
            // life of the process, it made every later loss give up
            // after one failure however long ago the cause went away.
            self.spawn_failures = 0;
            if !self.clipboard_worked {
                self.clipboard_worked = true;
            }
            if REPLACEMENT_ON_TRIAL.load(Ordering::Relaxed) && self.trial.note_read() {
                // It has settled: a display lost from here on may
                // restart again.
                REPLACEMENT_ON_TRIAL.store(false, Ordering::Relaxed);
            }
        }
        if matches!(read, ClipboardRead::Lost) {
            self.recovery.read_lost();
        }
        if matches!(read, ClipboardRead::Busy) {
            // Nothing was read, so the snapshot is still owed.
        } else if self.first_read {
            // Whatever the clipboard holds when the watcher starts was
            // there before this process was: it is the snapshot, not
            // something to clean. This is the first *answer*, not the
            // first text - a clipboard that is empty at launch must
            // not make the next copy look like the snapshot.
            if let ClipboardRead::Text(text) = &read {
                self.last_text = text.clone();
            }
            // An empty clipboard is a snapshot as well; a lost
            // connection is not.
            if !matches!(read, ClipboardRead::Lost) {
                self.first_read = false;
            }
        } else if let ClipboardRead::Text(text) = read {
            // A menu tool that wrote after this read was asked for has
            // already put its own result on the clipboard, and the
            // loop recorded it as the text it last saw. Cleaning the
            // pre-click text now would overwrite that result.
            let stale = answer_is_stale(clipboard_writes(), self.job_writes);
            if !stale && !self.paused {
                // Paused leaves `self.last_text` alone, so resuming cleans
                // whatever is on the clipboard then - including a link
                // copied while protection was paused. The other choice
                // is to remember it as seen and never clean it, and for
                // a tool whose job is the next link you paste, cleaning
                // it on resume is the side to err on.
                // Only text that is not the one this loop last saw is
                // cleaned, which is what "cleaned once" means.
                if !text.is_empty() && text != self.last_text {
                    // The cleaning runs on the worker too: with
                    // Unshorten on it is a HEAD plus a GET fallback,
                    // seconds each, so a short link must not freeze the
                    // tray for all of them.
                    // One job in flight: the clean counts, or the loop
                    // reads again while it runs and answers with the
                    // text the clean is about to replace.
                    let job = match &self.refused_write {
                        Some((original, result)) if original == &text => ClipboardJob::Write {
                            original: text.clone(),
                            result: result.clone(),
                        },
                        _ => ClipboardJob::Clean(text.clone()),
                    };
                    self.job_writes = clipboard_writes();
                    if self.workers.send(job) {
                        self.busy = true;
                    } else {
                        self.last_text = text;
                    }
                } else {
                    self.last_text = text;
                }
            }
        }
    }

    /// Record what a finished clean did to the clipboard.
    fn handle_cleaned(
        &mut self,
        tray: &Tray,
        original: String,
        result: CleanResult,
        outcome: CleanOutcome,
    ) {
        match outcome {
            // A copy landed while the clean ran. It is the user's newest
            // link and it is untouched on the clipboard; `self.last_text` stays
            // where it was, so the next poll reads it as new and cleans it.
            CleanOutcome::Replaced => {
                self.refused_writes = 0;
                self.refused_write = None;
            }
            CleanOutcome::Unchanged => {
                self.last_text = original;
                self.refused_write = None;
                // Every outcome but a refusal ends the streak: seven
                // refusals and then one copy that was replaced left the
                // counter at seven, so the next single refusal hit the
                // limit and the raw text was accepted as seen - never
                // cleaned again.
                self.refused_writes = 0;
            }
            CleanOutcome::Written => {
                self.last_text = result.text.clone();
                self.refused_writes = 0;
                self.refused_write = None;
                self.clipboard_warned = false;
                // Only now is it true that the user has this link: the
                // clean recorded it before the write was even attempted, so
                // a copy that landed during the clean left a link in Recent
                // History that was never on the clipboard.
                self.engine.record_written(&result, &original);
                tray.sync_history(&self.engine.config().history);
                if self.engine.config().sound {
                    beep();
                }
            }
            CleanOutcome::Refused => {
                // The next attempt writes this result again instead of
                // cleaning the same link a second time.
                self.refused_write = Some((original.clone(), result.clone()));
                // The write was refused, so the raw link is still on the
                // clipboard: leave `self.last_text` alone and try again on the
                // next ticks. Recording it as seen instead gave up the
                // cleaning for good.
                self.refused_writes += 1;
                if self.refused_writes >= WRITE_ATTEMPTS {
                    // Refused for a few seconds on end: accept the raw text
                    // so the loop stops rewriting at a clipboard that will
                    // not take it.
                    self.last_text = original;
                    // And drop the result: it was computed under the rules in
                    // force at the first attempt, and the user copying this
                    // link again later has to get a fresh clean.
                    self.refused_write = None;
                }
                if !self.clipboard_warned {
                    self.clipboard_warned = true;
                    message_error(
                    "Clipboard",
                    "The cleaned link could not be written back: another program is holding the clipboard.",
                );
                }
            }
        }
    }

    /// Ask for a read when the thread is free and the half second is up.
    fn poll_clipboard(&mut self, now: Instant) {
        // Paused keeps reading. The read is the only thing that notices a display
        // that went away, and without it a paused daemon whose tray died with the
        // compositor stays alive, invisible, holding the single-instance lock -
        // so the next launch says "already running" and the tray can never come
        // back. Only the cleaning of the text is skipped.
        if !self.busy && now >= self.next_clipboard {
            self.next_clipboard = now + Duration::from_millis(500);
            // The baseline this read's answer is judged against. It is only
            // written where a job is handed over: overwriting it while a clean
            // was out made the clean look fresh after a tool had written.
            self.job_writes = clipboard_writes();
            self.busy = self.workers.send(ClipboardJob::Read);
        }
    }

    /// Sample the display, and answer a lost clipboard connection.
    ///
    /// Returns `Some(code)` when this process has to stop: it handed the lock to a
    /// replacement, or it gave up and stopped holding it.
    fn check_display(
        &mut self,
        lock: &mut Option<InstanceLock>,
        now: Instant,
    ) -> Result<Option<u8>, String> {
        // A display restart takes the clipboard connection with it, and arboard
        // cannot rebuild it inside this process. A new process can, and it
        // rebuilds the tray as well - the same restart broke that too.
        // Once a second is enough for a display that comes and goes, and it keeps
        // the loop from opening a socket to the X server forty times a second.
        if now >= self.next_display_check {
            self.next_display_check = now + Duration::from_secs(1);
            self.display_ready_now = display_ready();
        }
        match self.recovery.decide(
            self.clipboard_worked,
            self.display_ready_now,
            REPLACEMENT_ON_TRIAL.load(Ordering::Relaxed),
        ) {
            Restart::No => {}
            Restart::GiveUp => {
                self.recovery.record_attempt();
                if !self.gave_up {
                    self.gave_up = true;
                    message_error(
                        "Clipboard",
                        "PureLink lost its connection to the clipboard and could not get it back. Restart PureLink to reconnect.",
                    );
                }
            }
            // The sample can be up to a second old, and the promise this branch
            // keeps is that a restart never goes into a display that is still down.
            // One more connect() settles it; if the display just went away, the next
            // pass samples again and decides.
            Restart::Spawn if display_ready() => {
                match restart_for_clipboard(&self.engine, lock, self.paused) {
                    Ok(Handoff::HandedOver) => return Ok(Some(0)),
                    // A child was started, so this loss is answered: it is gone, the
                    // lock is back, and the message says what to do.
                    Ok(Handoff::Abandoned) => self.recovery.record_attempt(),
                    // Nothing was started, so nothing answered this loss. The next
                    // pass tries again, and the user is told what to do meanwhile -
                    // once, because a spawn that keeps failing would otherwise open a
                    // dialog every twenty-five milliseconds.
                    Ok(Handoff::NotStarted) => {
                        // A spawn that keeps failing - the binary removed or replaced
                        // under this process, a noexec mount - would otherwise be
                        // retried on every pass, forty times a second for as long as the
                        // clipboard stays lost. Three tries, then the loss counts as
                        // answered and the message stands.
                        self.spawn_failures += 1;
                        if self.spawn_failures >= 3 {
                            self.recovery.record_attempt();
                        }
                        if !self.restart_failed {
                            self.restart_failed = true;
                            message_error(
                            "PureLink",
                            "PureLink could not restart to reconnect to the clipboard. Quit it and start it again.",
                        );
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            Restart::Spawn => {}
        }

        // The display has not come back and a restart cannot happen: stop holding
        // the lock so the next launch starts cleanly instead of being told another
        // copy is running.
        if !self.display_ready_now
            && self
                .recovery
                .lost_for()
                .is_some_and(|gone| gone >= LOST_GIVE_UP)
        {
            warn("the display did not come back; exiting so the next launch can start");
            // The lock goes first: the whole point of stopping is that the next launch
            // can start, and a dialog that is never dismissed - or a zenity that can
            // reach a display this process cannot - would otherwise keep the process
            // alive, invisible, holding the lock this exit exists to release.
            lock.take();
            // The last message before this process ends, so it waits: `message_error`
            // shows the dialog on a detached thread, and the return on the next line
            // races it - this is the one notice that explains why the tray vanished.
            message_and_wait(
                "PureLink",
                "PureLink lost its connection to the display and is stopping. Start it again to bring the tray back.",
            );
            return Ok(Some(0));
        }
        Ok(None)
    }

    /// Say once that the clipboard cannot be read at all.
    fn notice_unreadable(&mut self) {
        // A launch that has never read the clipboard and is not a replacement says so
        // once: nothing else will. It is not restarted (its display may simply not be
        // back), and the five-minute give-up needs a display that is gone.
        // Not `replacement`: a self-update restart sets RESTART_ENV without being a
        // clipboard replacement, and its clipboard is expected to work.
        if !self.clipboard_worked
            && !self.clipboard_replacement
            && !self.said_unreadable
            && self
                .recovery
                .lost_for()
                .is_some_and(|gone| gone >= UNREADABLE_GRACE)
        {
            self.said_unreadable = true;
            message_error(
                "Clipboard",
                "PureLink cannot read the clipboard. Restart it, and check that it can reach your desktop session.",
            );
        }
    }

    /// Re-read the settings and the rules, then bring the menu up to date.
    fn sync_settings(&mut self, tray: &Tray, now: Instant) {
        if now >= self.next_sync {
            self.next_sync = now + Duration::from_millis(250);
            // A setting edited in the file while the daemon runs is read here,
            // before the menu is synced: the README tells the user to edit the
            // file by hand, and a new ignore entry has to take effect on the next
            // pass, not the next start.
            self.engine.refresh_config();
            // A `purelink rules update` beside this process writes the same file:
            // the blocklist it installs has to reach this daemon too, or the menu
            // entry the README presents as an immediate refresh does nothing until
            // the next start.
            if let Err(err) = self.engine.refresh_rules() {
                warn(&format!("rules load: {err}"));
                // Once per change: `refresh_rules` only reports a file it has not
                // seen before, so a broken file says so once rather than four times a
                // second - and the rules in force are untouched, which the message
                // says, because the user's protection did not change.
                message_error(
                    "Tracking rules",
                    &format!(
                        "The rule file could not be read, so the rules already in force are still being used. {err}"
                    ),
                );
            }
            tray.sync(&self.engine.config());
        }
    }
}

/// Build the tray, retrying while a display settles.
///
/// One attempt for an ordinary launch, a few for a process this daemon started to
/// get its clipboard back: that one comes up the moment the display socket
/// exists, which is not the same moment the display is ready to be talked to.
fn build_tray(engine: &Engine, attempts: u32) -> Result<Tray, String> {
    let mut last = String::new();
    for attempt in 0..attempts {
        if attempt > 0 {
            thread::sleep(Duration::from_secs(2));
        }
        match Tray::build(engine) {
            Ok(tray) => return Ok(tray),
            Err(err) => last = err.to_string(),
        }
    }
    Err(last)
}

/// Start this binary again so the clipboard is rebuilt in a new process.
///
/// Returns whether a replacement was started. A process that is itself the
/// replacement does not start another one: it says what happened and keeps
/// running, so a display that keeps dropping the connection cannot turn into a
/// restart loop.
///
/// An error means this process no longer holds the lock and cannot take it back:
/// the caller stops with it rather than watching a clipboard it cannot protect.
fn restart_for_clipboard(
    engine: &Engine,
    lock: &mut Option<InstanceLock>,
    paused: bool,
) -> Result<Handoff, String> {
    let Ok(exe) = std::env::current_exe() else {
        return Ok(Handoff::NotStarted);
    };
    let mut command = ProcessCommand::new(exe);
    command
        .args(std::env::args_os().skip(1))
        .env(RESTART_ENV, "1")
        .env(CLIPBOARD_RESTART_ENV, "1")
        .env(PAUSED_ENV, if paused { "1" } else { "0" });
    // The bus this process was given is the one its replacement should use.
    if let Some(address) = handoff_bus_address(
        std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().as_deref(),
        login_bus().as_deref(),
    ) {
        command.env("DBUS_SESSION_BUS_ADDRESS", address);
    }
    // The acknowledgement file: the replacement writes to it once it holds the
    // lock and its tray is up.
    let ready = std::env::temp_dir().join(format!("purelink-ready-{}.flag", std::process::id()));
    let _ = std::fs::remove_file(&ready);
    command.env(READY_ENV, &ready);
    let Ok(mut child) = command.spawn() else {
        return Ok(Handoff::NotStarted);
    };
    // The lock has to go before the replacement can take it, and it can only
    // report that it is up after taking it.
    lock.take();
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut handed_over = false;
    while Instant::now() < deadline {
        if ready.exists() {
            handed_over = true;
            break;
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    let _ = std::fs::remove_file(&ready);
    if handed_over {
        return Ok(Handoff::HandedOver);
    }
    // It never said it was up. Kill it before taking the lock back: a live child
    // that still holds the lock would leave this process watching with no lock at
    // all, so a later launch would be told "already running" by a process nobody
    // can see, and the tray could never come back.
    let _ = child.kill();
    let _ = child.wait();
    // Take the lock back and carry on: a restart that leaves nothing running is
    // worse than a watcher that has stopped watching.
    match acquire_lock(engine) {
        Ok(instance) => {
            *lock = Some(instance);
            message_error(
                "PureLink",
                "PureLink could not restart to reconnect to the clipboard. Quit it and start it again.",
            );
            Ok(Handoff::Abandoned)
        }
        // Something else took it while the replacement was being killed. Running
        // without it would put two watchers on one clipboard, and the visible one
        // would be the one a later launch reports as already running.
        Err(err) => Err(format!(
            "the clipboard connection was lost, and the lock could not be taken back: {err}"
        )),
    }
}

/// The bus address a replacement is started with.
///
/// A child that inherits an address that no longer answers fails exactly as a
/// child with no address does, so inheriting is the safe default - and the old
/// code did the opposite: it removed the address whenever it was not a
/// `unix:path=` one and left the replacement to find the login bus at a path that
/// may not exist. Under `dbus-run-session` it does not, and the replacement died
/// on `unix:path=/run/user/<uid>/bus: No such file or directory`, leaving the
/// daemon with no clipboard for the rest of its life.
///
/// Only an abstract socket is replaced, and only by a login bus that is really
/// there: that is the one case where the address may die with whatever launched
/// this process.
fn handoff_bus_address(inherited: Option<&str>, login_bus: Option<&Path>) -> Option<String> {
    let inherited = inherited?;
    if inherited.contains("unix:path=") {
        return Some(inherited.to_string());
    }
    match login_bus {
        Some(bus) => Some(format!("unix:path={}", bus.display())),
        None => Some(inherited.to_string()),
    }
}

/// The login session's bus, when it is there to be used.
fn login_bus() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)?;
    let bus = runtime.join("bus");
    bus.exists().then_some(bus)
}

/// Whether the display this process talks to is up again.
///
/// A restart into a display that is still down would leave the user with nothing
/// running: the new process cannot build its tray and exits. On X11 the server's
/// socket in `/tmp/.X11-unix` is what says it is back; a display that is not a
/// local `:N` - a remote one, or none at all on Wayland - has nothing to wait for.
#[cfg(all(unix, not(target_os = "macos")))]
fn display_ready() -> bool {
    let Some(display) = std::env::var_os("DISPLAY") else {
        return true;
    };
    let display = display.to_string_lossy().into_owned();
    let number: String = match display.strip_prefix(':') {
        Some(rest) => rest.chars().take_while(char::is_ascii_digit).collect(),
        None => String::new(),
    };
    if number.is_empty() {
        return true;
    }
    // A socket file proves nothing: an X server killed with SIGKILL leaves its
    // socket behind, `display_ready` said yes, and the replacement was started
    // into a display that was not there. It built what it could, wrote its ready
    // flag, and the old daemon exited - leaving one process whose clipboard could
    // not work. Connecting is the test that a server is actually listening.
    std::os::unix::net::UnixStream::connect(format!("/tmp/.X11-unix/X{number}")).is_ok()
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
fn display_ready() -> bool {
    true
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
            if engine.config().sound {
                beep();
            }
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
                    // The answer is "nothing waiting", so the entry that said
                    // otherwise goes back to its plain label.
                    tray.clear_update_available();
                    if !silent {
                        message(
                            "Up to Date",
                            &format!("You are on the latest version ({current})."),
                        );
                    }
                }
                // A skip is only reported by an unforced check, and the one
                // unforced check is the silent startup one: there is nothing to
                // show here. The menu asks with force, which is how a release
                // the user declined comes back.
                Ok(UpdateCheck::Skipped { .. }) => {}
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
                        warn(&format!("update available: {current} -> {latest}"));
                        tray.set_update_available(&latest);
                        return None;
                    }
                    // Asked on a worker: a modal box on this thread stops the
                    // watcher and the menu until it is dismissed.
                    spawn_update_offer(
                        Arc::clone(engine),
                        sender.clone(),
                        current,
                        latest,
                        asset.map(|asset| asset.browser_download_url),
                        checksum,
                    );
                }
            }
        }
        Notice::Cleared => {
            message("Data Cleared", "Cleaned count and history have been reset.");
        }
        Notice::Installed(result) => match result {
            Ok(exe) => {
                let started = ProcessCommand::new(&exe)
                    .args(std::env::args_os().skip(1))
                    .env(RESTART_ENV, "1")
                    .spawn();
                if let Err(err) = started {
                    // The new binary is in place but cannot run: keep the old one
                    // going rather than exiting into nothing.
                    message_error(
                        "Update Error",
                        &format!("The update was installed but could not be started: {err}"),
                    );
                    return None;
                }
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
    watcher: &mut Watcher,
    tray: &Tray,
    autostart: &Autostart,
    sender: &Sender<Notice>,
) -> Option<u8> {
    let engine = &watcher.engine;
    // One owner decides whether a tool rings, and it reads the setting once.
    let sound = engine.config().sound;
    // What the clipboard held before this action, so the watcher's bookkeeping
    // below only runs for an action that actually wrote to it.
    let writes_before = clipboard_writes();
    match action {
        Action::TogglePause => {
            watcher.paused = !watcher.paused;
            tray.set_paused(watcher.paused);
            tray.set_status_text(if watcher.paused {
                "Status: Paused"
            } else {
                "Status: Active"
            });
        }
        // The same delivery as every other clipboard tool: a history entry that
        // could not be copied must not ring as if it had been, so the result of
        // the write is delivered, not dropped.
        Action::HistoryItem(entry) => deliver_to_clipboard(Ok(entry), sound),
        // Both go through the same delivery as the developer tools: a clipboard
        // that is not a number or a username still delivers its text, so the click
        // never looks broken.
        Action::WhatsApp => deliver_to_clipboard(
            clipboard_text_within(CLICK_WAIT)
                .and_then(|text| whatsapp_link(&text).map_err(|err| err.to_string())),
            sound,
        ),
        Action::Telegram => deliver_to_clipboard(
            clipboard_text_within(CLICK_WAIT)
                .and_then(|text| telegram_link(&text).map_err(|err| err.to_string())),
            sound,
        ),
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
            // The counter and the history are gone for good, so ask first - the
            // updater asks before it changes anything, and this destroys more.
            // Asked on a worker, like the update offer: the loop is the only
            // thread that pumps the tray and watches the clipboard.
            let engine = Arc::clone(engine);
            let sender = sender.clone();
            thread::spawn(move || {
                if !confirm(
                    "Clear Data & History",
                    "This resets the cleaned count and the recent history. The settings and the filter rules are kept. Continue?",
                ) {
                    return;
                }
                let _ = engine.mutate_config(|config| {
                    config.total_cleaned = 0;
                    config.history.clear();
                });
                // The menu follows from the next sync, which compares the history
                // it shows with the one in the config.
                let _ = sender.send(Notice::Cleared);
            });
        }
        Action::ToggleWslMode => {
            toggle_flag(engine, |config| &mut config.wsl_mode, true);
            tray.sync(&engine.config());
        }
        Action::ConvertWsl => deliver_to_clipboard(
            clipboard_text_within(CLICK_WAIT).and_then(|text| {
                let converted = convert_to_wsl(&text);
                if converted != text {
                    return Ok(converted);
                }
                // Only claim it is already converted when it really is: a word that
                // is not a WSL path gets converted.
                if is_wsl_path(&text) {
                    Err("That text is already a WSL path.".to_string())
                } else {
                    Err(
                        "That text is not a Windows path, so there is nothing to convert."
                            .to_string(),
                    )
                }
            }),
            sound,
        ),
        Action::Base64Encode => deliver_to_clipboard(
            clipboard_text_within(CLICK_WAIT).map(|text| encode_base64(&text)),
            sound,
        ),
        Action::Base64Decode => deliver_to_clipboard(
            clipboard_text_within(CLICK_WAIT)
                .and_then(|text| decode_base64(&text).map_err(|err| err.to_string())),
            sound,
        ),
        Action::GenerateUuid => deliver_to_clipboard(Ok(generate_uuid()), sound),
        Action::UrlEncode => deliver_to_clipboard(
            clipboard_text_within(CLICK_WAIT).map(|text| url_encode(&text)),
            sound,
        ),
        Action::UrlDecode => deliver_to_clipboard(
            clipboard_text_within(CLICK_WAIT)
                .and_then(|text| url_decode(&text).map_err(|err| err.to_string())),
            sound,
        ),
        Action::FormatJson => deliver_to_clipboard(
            clipboard_text_within(CLICK_WAIT)
                .and_then(|text| format_json(&text).map_err(|err| err.to_string())),
            sound,
        ),
        Action::UnixTimestamp => deliver_to_clipboard(Ok(unix_timestamp()), sound),
        Action::DecodeJwt => deliver_to_clipboard(
            clipboard_text_within(CLICK_WAIT)
                .and_then(|text| decode_jwt_payload(&text).map_err(|err| err.to_string())),
            sound,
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
                        if sound {
                            beep();
                        }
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
                        if sound {
                            beep();
                        }
                    }
                    Err(err) => message("Error", &format!("Failed to enable startup: {err}")),
                }
            }
        }
        Action::OpenConfig => open_target(&engine.config_path().display().to_string()),
        Action::Quit => {
            // Nothing to flush: every change saves itself. A save here would
            // write this process's copy over a `purelink config set` made from
            // the command line while the daemon was running.
            return Some(0);
        }
    }
    // Keep the watcher from re-cleaning what the tray just wrote - but only when
    // the tray wrote something. Doing it after every action recorded the raw
    // link a user had just copied, and the daemon then never cleaned it.
    if clipboard_writes() != writes_before {
        if let Ok(text) = clipboard_text_within(CLICK_WAIT) {
            watcher.last_text = text;
        }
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
    if enabled && beep_on_enable && engine.config().sound {
        beep();
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_restart_decision_needs_a_loss_a_working_read_and_a_display() {
        // The case the watcher exists for: it read the clipboard, then the
        // display went away, and the display is back.
        assert_eq!(
            restart_decision(true, true, false, true, false),
            Restart::Spawn
        );
        // Nothing lost.
        assert_eq!(
            restart_decision(false, true, false, true, false),
            Restart::No
        );
        // Never read: a replacement whose display is not back yet.
        assert_eq!(
            restart_decision(true, false, false, true, false),
            Restart::No
        );
        // Already tried for this loss.
        assert_eq!(restart_decision(true, true, true, true, false), Restart::No);
        // The display is still down: a replacement would fail its own start.
        assert_eq!(
            restart_decision(true, true, false, false, false),
            Restart::No
        );
        // An unproven replacement: report instead of chaining another start.
        assert_eq!(
            restart_decision(true, true, false, true, true),
            Restart::GiveUp
        );
    }

    #[test]
    fn a_replacement_keeps_the_bus_this_process_was_given() {
        let login = Path::new("/run/user/1000/bus");
        // The login bus: passed on as it is.
        assert_eq!(
            handoff_bus_address(Some("unix:path=/tmp/bus9.sock"), Some(login)).as_deref(),
            Some("unix:path=/tmp/bus9.sock")
        );
        // An abstract socket, with a login bus there to use instead.
        assert_eq!(
            handoff_bus_address(Some("unix:abstract=/tmp/dbus-abc,guid=12"), Some(login))
                .as_deref(),
            Some("unix:path=/run/user/1000/bus")
        );
        // An abstract socket and no login bus: inherit it. A child with a dead
        // address fails the way a child with none does, and the old code handed it
        // a path that was not there at all.
        assert_eq!(
            handoff_bus_address(Some("unix:abstract=/tmp/dbus-abc,guid=12"), None).as_deref(),
            Some("unix:abstract=/tmp/dbus-abc,guid=12")
        );
        // No address at all: nothing to pass on.
        assert_eq!(handoff_bus_address(None, Some(login)), None);
    }

    #[test]
    fn the_outcome_of_a_clean_is_decided_from_what_the_clipboard_holds() {
        let original = "https://example.com/a?utm_source=x";
        let cleaned = "https://example.com/a";
        let holds_original = ClipboardRead::Text(original.to_string());
        let holds_a_copy = ClipboardRead::Text("https://example.com/b".to_string());

        // The clipboard still holds what was cleaned, and the write went through.
        assert_eq!(
            decide_clean_outcome(cleaned, original, &holds_original, true),
            CleanOutcome::Written
        );
        // It still holds it, and the write was refused.
        assert_eq!(
            decide_clean_outcome(cleaned, original, &holds_original, false),
            CleanOutcome::Refused
        );
        // Cleaning changed nothing, so nothing is written either way.
        assert_eq!(
            decide_clean_outcome(original, original, &holds_original, false),
            CleanOutcome::Unchanged
        );
        // A copy landed while the clean ran: it is left alone.
        assert_eq!(
            decide_clean_outcome(cleaned, original, &holds_a_copy, false),
            CleanOutcome::Replaced
        );
        // A clipboard that could not be read is never written over, whatever the
        // caller claims about the write.
        assert_eq!(
            decide_clean_outcome(cleaned, original, &ClipboardRead::Lost, true),
            CleanOutcome::Replaced
        );
        assert_eq!(
            decide_clean_outcome(cleaned, original, &ClipboardRead::Busy, true),
            CleanOutcome::Replaced
        );
        assert_eq!(
            decide_clean_outcome(cleaned, original, &ClipboardRead::Empty, true),
            CleanOutcome::Replaced
        );
        // And only a match asks for a write at all.
        assert!(may_write_cleaned(cleaned, original, &holds_original));
        assert!(!may_write_cleaned(cleaned, original, &holds_a_copy));
        assert!(!may_write_cleaned(original, original, &holds_original));
    }

    #[test]
    fn a_lost_clipboard_remembers_when_it_was_first_lost() {
        let mut recovery = Recovery::default();
        assert!(recovery.lost_for().is_none());
        recovery.read_worked();
        recovery.read_lost();
        assert!(recovery.lost_for().is_some());
        // A second failed read keeps the original time: the timer is about how long
        // the display has been gone, not how long ago the last read failed.
        recovery.read_lost();
        assert!(recovery.lost_for().is_some());
        // Reading again ends it, so a display that comes back is not given up on.
        recovery.read_worked();
        assert!(recovery.lost_for().is_none());
    }

    #[test]
    fn a_restart_that_never_started_does_not_spend_the_attempt() {
        let mut recovery = Recovery::default();
        recovery.read_worked();
        recovery.read_lost();
        assert_eq!(recovery.decide(true, true, false), Restart::Spawn);
        // The spawn failed, so nothing was started and nothing is recorded: the
        // next pass tries again. Before this the attempt was spent on the
        // decision, and the clipboard stayed dead for the life of the process.
        assert_eq!(recovery.decide(true, true, false), Restart::Spawn);
        // A child that was started and then abandoned does answer the loss.
        recovery.record_attempt();
        assert_eq!(recovery.decide(true, true, false), Restart::No);
    }

    #[test]
    fn the_rule_ticker_waits_a_minute_when_the_list_is_current() {
        let dir = std::env::temp_dir().join(format!("purelink-ticker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Engine::with_dir(&dir).expect("engine");
        engine.load().expect("load");
        let now = purelink::unix_now();
        engine
            .mutate_config(|config| config.rules_updated_at = now)
            .expect("stamp");
        // Nothing is due, so the pass does no network work and asks to be woken in a
        // minute - which is what makes a stamp that becomes due while it sleeps, or a
        // machine that was suspended, noticed.
        assert_eq!(ticker_pass(&engine, now), TICKER_POLL);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_clipboard_thread_that_panics_is_noticed_and_can_be_replaced() {
        // The thread stops the way a panic stops it: nothing is sent back, and the
        // loop has to find out on its own. Before this it kept `busy` set, sent no
        // read ever again, and the tray answered while nothing was cleaned.
        let workers = Workers::spawn_with(|_job| panic!("the clipboard thread died"));
        assert!(workers.send(ClipboardJob::Read));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !workers.is_gone() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(workers.is_gone());
        assert!(!workers.send(ClipboardJob::Read));

        // And the replacement the loop starts is a working one.
        let replacement =
            Workers::spawn_with(|_job| Some(ClipboardDone::Read(ClipboardRead::Empty)));
        assert!(replacement.send(ClipboardJob::Read));
        let mut answer = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while answer.is_none() && Instant::now() < deadline {
            answer = replacement.next_answer();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(
            answer,
            Some(ClipboardDone::Read(ClipboardRead::Empty))
        ));
    }

    #[test]
    fn a_replacement_is_on_trial_until_it_has_read_a_few_times() {
        let mut trial = Trial::default();
        for _ in 1..TRIAL_READS {
            assert!(!trial.note_read());
        }
        assert!(trial.note_read());
    }

    #[test]
    fn a_read_that_works_reopens_recovery_for_the_next_loss() {
        let mut recovery = Recovery::default();
        // The clipboard was read, then the display went away and the display is
        // back: one restart is owed.
        recovery.read_worked();
        recovery.read_lost();
        assert_eq!(recovery.decide(true, true, false), Restart::Spawn);
        // The replacement never came up: the attempt is recorded, so no second
        // try for this one loss.
        recovery.record_attempt();
        assert_eq!(recovery.decide(true, true, false), Restart::No);
        // It reads again, so that loss is over - and so is the attempt. A display
        // lost a second time has to be answered again; before this it was not,
        // and the daemon spent the rest of its life with a dead clipboard.
        recovery.read_worked();
        assert_eq!(recovery.decide(true, true, false), Restart::No);
        recovery.read_lost();
        assert_eq!(recovery.decide(true, true, false), Restart::Spawn);
    }

    #[test]
    fn an_answer_is_stale_when_something_wrote_meanwhile() {
        assert!(!answer_is_stale(7, 7));
        assert!(answer_is_stale(8, 7));
        assert!(answer_is_stale(7, 8));
    }

    #[test]
    fn only_a_replacement_retries_its_tray() {
        assert_eq!(tray_attempts(false), 1);
        assert_eq!(tray_attempts(true), 5);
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

    /// The owner file names a path to a person, so only the shape that is written
    /// is believed: anything else has to come back as unreadable rather than as a
    /// path the dialog would present as the copy that is running.
    #[test]
    fn the_owner_file_is_only_believed_in_the_shape_it_is_written() {
        // Absolute on every host the tests run on, Windows included.
        let exe = std::env::temp_dir().join("purelink.exe");
        let exe = exe.display().to_string();

        assert_eq!(
            parse_owner(&format!("pid=4321\nexe={exe}\n")),
            LockOwner::Named(PathBuf::from(&exe))
        );
        // A field added later is not a reason to stop believing the two here.
        assert_eq!(
            parse_owner(&format!("pid=4321\nexe={exe}\nsomething=else\n")),
            LockOwner::Named(PathBuf::from(&exe))
        );

        // Every shape below is something the file could hold and must not turn
        // into a path: empty, a stranger's text, no pid, no exe, a pid that is not
        // a number, an empty path, a relative path, and the lines in the wrong
        // order.
        for nonsense in [
            "".to_string(),
            "hello\n".to_string(),
            "pid=4321\n".to_string(),
            format!("exe={exe}\n"),
            format!("pid=abc\nexe={exe}\n"),
            "pid=4321\nexe=\n".to_string(),
            "pid=4321\nexe=relative/purelink.exe\n".to_string(),
            format!("exe={exe}\npid=4321\n"),
        ] {
            assert_eq!(
                parse_owner(&nonsense),
                LockOwner::Unreadable,
                "this should not have been believed: {nonsense:?}"
            );
        }
    }

    /// The pair round-trips, and the lock file itself is never written to.
    #[test]
    fn the_owner_file_is_written_beside_the_lock_and_read_back() {
        let dir = std::env::temp_dir().join(format!("purelink-owner-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let lock = dir.join(LOCK_FILE_NAME);
        // The lock is a file this test does not have to hold: only its name is
        // used to place the owner file beside it.
        let _ = std::fs::write(&lock, b"");

        record_lock_owner(&lock);

        assert_eq!(std::fs::read(&lock).expect("the lock file"), b"");
        let owner = read_lock_owner(&owner_path(&lock));
        assert_eq!(
            owner,
            LockOwner::Named(std::env::current_exe().expect("the test binary"))
        );
        // A second owner overwrites the first rather than leaving it behind.
        record_lock_owner(&lock);
        assert!(matches!(
            read_lock_owner(&owner_path(&lock)),
            LockOwner::Named(_)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Nothing written and something unreadable are different answers.
    #[test]
    fn a_missing_owner_file_is_not_an_unreadable_one() {
        let dir = std::env::temp_dir().join(format!("purelink-owner-none-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let missing = dir.join("purelink.lock.owner");
        assert_eq!(read_lock_owner(&missing), LockOwner::NotRecorded);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

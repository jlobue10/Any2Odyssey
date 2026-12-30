//! Shared application state and the supervisor loop. The GUI thread renders
//! from it; a poller thread drives worker supervision, named events, tray
//! menu and hotkey events every 250 ms, so everything keeps working while the
//! controls window is hidden in the tray. A hotkey, a tray command or a
//! finished start or stop wakes the poller at once; the 250 ms tick is what
//! notices everything else.

use std::sync::{mpsc, Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use any2odyssey_core::lens_link::Link;
use any2odyssey_core::log::Logger;
use any2odyssey_core::paths;
use any2odyssey_core::prefs::{CaptureMode, Preferences, UiSettings};
use any2odyssey_core::status::WorkerStatus;
use any2odyssey_core::supervisor::{Action, Supervisor};
use any2odyssey_core::update::{self, Comparison, UpdateState};

use crate::platform::{self, ControlEvents, Worker};

pub const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Lets another thread end the poller's wait early. A wake-up that arrives
/// while the poller is busy is kept for its next wait, so none is lost.
pub struct PollWake {
    pending: Mutex<bool>,
    signal: Condvar,
}

impl PollWake {
    pub const fn new() -> PollWake {
        PollWake {
            pending: Mutex::new(false),
            signal: Condvar::new(),
        }
    }

    pub fn notify(&self) {
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.signal.notify_one();
    }

    /// Wait for a wake-up, at most `timeout`. True when woken early.
    pub fn wait(&self, timeout: Duration) -> bool {
        let pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut pending, _) = self
            .signal
            .wait_timeout_while(pending, timeout, |pending| !*pending)
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *pending)
    }
}

static POLL_WAKE: PollWake = PollWake::new();

/// Run the poller's next tick now instead of up to [`POLL_INTERVAL`] from
/// now. Takes no lock but its own, so it is safe from any thread, including
/// a window procedure and a thread that holds `Core`.
pub fn wake_poller() {
    POLL_WAKE.notify();
}

/// Events a library hands to a callback on the GUI thread (hotkeys, the tray
/// icon and its menu), kept until the poller drains them. Pushing one wakes
/// the poller, so a hotkey acts when it is pressed rather than at the next
/// tick.
pub struct Forwarded<T>(Mutex<Vec<T>>);

impl<T> Forwarded<T> {
    pub const fn new() -> Forwarded<T> {
        Forwarded(Mutex::new(Vec::new()))
    }

    pub fn push(&self, event: T) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        wake_poller();
    }

    /// Everything pushed since the last call, oldest first.
    pub fn take(&self) -> Vec<T> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// How long the answer to a user action stays on the status line while a
/// running worker keeps reporting the same state. See `show_worker_state`.
const ACTION_STATUS_HOLD: Duration = Duration::from_secs(6);

/// The name of the button that switches the lens board's USB port off and
/// on. `lens_link::UNREACHED_ADVICE` names it too; a test keeps them alike.
pub const LENS_RESET_BUTTON: &str = "Reset 3D lens connection";
/// The status line while that is under way: Windows' question first, then
/// Samsung's service, which finds the board again by itself.
const LENS_RESET_ASKING: &str =
    "Resetting the 3D lens connection. Windows asks for permission first: answer Yes.";
const LENS_RESET_WAITING: &str = "The lens board's USB port was switched off and on. Waiting for Samsung's 3D service to find the board again, which takes up to a minute.";
const LENS_RESET_DONE: &str = "The 3D lens connection is back. Turn 3D on.";
const LENS_RESET_NOT_YET: &str = "The lens board's USB port was switched off and on, but Samsung's 3D service has not found the board again. Wait a minute and turn 3D on, or switch the monitor off and on.";
/// How long the board is left alone after its port was cycled before the
/// service's log is read: Windows needs a second or two to find it again,
/// and until the service has noticed, its log says what it said before.
const LENS_RESET_SETTLE: Duration = Duration::from_secs(3);
/// How long the service is then waited for. It looks for the board every
/// 24 seconds; on the PC this was written on it had it after 13.
const LENS_RESET_PATIENCE: Duration = Duration::from_secs(75);
const LENS_RESET_PAUSE: Duration = Duration::from_secs(1);

/// The button that resets the lens board's connection: whether it is there
/// and what it is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LensReset {
    /// The last start did not end because of the lens board: no button.
    Hidden,
    /// It did (`lens_link`): the button is shown.
    Offered,
    /// The button was pressed: shown, and of no effect until that has ended.
    Running,
}

/// What the thread behind the button reports.
enum LensNews {
    /// The port was switched off and on; Samsung's service is waited for.
    Cycled,
    /// How it ended: the service has the board again, or why not.
    Ended(Result<(), String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenshotRequest {
    pub path: std::path::PathBuf,
    pub dark: bool,
    pub help_page: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowChoice {
    pub handle: isize,
    pub title: String,
}

/// Commands the poller or menus want the GUI thread to execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiRequest {
    ShowControls,
    ShowHelp,
    ShowAbout,
    ToggleTheme,
    MinimizeToTray,
    Quit,
}

/// Menu commands shared by the tray menu and the right-click menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuCommand {
    ShowControls,
    Toggle,
    RestoreOverlay,
    KeepOverlayOnTop(bool),
    AlwaysConvertDesktop,
    SideBySide,
    AiMode,
    Restart,
    Help,
    About,
    CheckUpdates,
    ToggleTheme,
    ViewLogs,
    MinimizeToTray,
    Quit,
}

enum WorkerResult {
    Started {
        generation: u64,
        result: Result<Worker, String>,
    },
    Stopped(Option<String>),
}

/// State changed by the poller that the GUI actually displays. Keeping one
/// small snapshot avoids scheduling a full redraw for an unchanged poll.
struct UiState {
    status: String,
    prefs: Preferences,
    wanted: bool,
    exiting: bool,
    update: UpdateState,
    lens_reset: LensReset,
}

impl UiState {
    fn capture(core: &Core) -> Self {
        Self {
            status: core.status.clone(),
            prefs: core.prefs.clone(),
            wanted: core.wanted(),
            exiting: core.exiting,
            update: core.update.clone(),
            lens_reset: core.lens_reset,
        }
    }

    fn needs_repaint(&self, core: &Core) -> bool {
        !core.requests.is_empty()
            || self.status != core.status
            || self.prefs != core.prefs
            || self.wanted != core.wanted()
            || self.exiting != core.exiting
            || self.update != core.update
            || self.lens_reset != core.lens_reset
    }
}

pub struct Core {
    pub prefs: Preferences,
    pub ui: UiSettings,
    pub status: String,
    /// The status line answers a deliberate user action ("Automatic recovery
    /// cancelled") and must survive the settling of an operation that was
    /// already in flight. Cleared by the next user-initiated start, stop or
    /// apply, which write their own status.
    status_sticky: bool,
    /// The state the running worker last reported, as last shown.
    worker_state: Option<String>,
    /// A status line something other than the worker wrote while the worker
    /// was running, and when the poller first saw it.
    held_status: Option<(String, Instant)>,
    settings_load_error: Option<String>,
    /// What `settings.json` holds: the preferences as last written by this
    /// process. `None` until the first successful save, so each session
    /// proves once that the file can be written; after that a save of
    /// unchanged preferences is skipped. See `save_preferences`.
    saved_prefs: Option<Preferences>,
    pub supervisor: Supervisor,
    pub worker: Option<Worker>,
    operation: Option<mpsc::Receiver<WorkerResult>>,
    generation: u64,
    /// Result of the background update check, see `check_updates`.
    pub update: UpdateState,
    update_task: Option<mpsc::Receiver<Result<Comparison, String>>>,
    /// The button under the status line, see [`LensReset`].
    pub lens_reset: LensReset,
    lens_task: Option<mpsc::Receiver<LensNews>>,
    pub windows: Vec<WindowChoice>,
    windows_refreshed: bool,
    pub selected_window: Option<isize>,
    pub hotkeys_ok: bool,
    pub start_requested: bool,
    /// Isolated preview (screenshots, UI checks): never starts a worker or writes preferences.
    pub preview: bool,
    /// `--screenshot FILE [--dark] [--help-page]`: render, save, exit.
    pub screenshot: Option<ScreenshotRequest>,
    /// How the screenshot ended, so the process can exit non-zero when the
    /// image was never delivered or could not be saved.
    pub screenshot_outcome: Option<Result<(), String>>,
    pub exiting: bool,
    pub requests: Vec<UiRequest>,
    pub logger: Logger,
    events: Option<ControlEvents>,
    pub controls_hwnd: isize,
}

impl Core {
    pub fn new(logger: Logger, events: Option<ControlEvents>, start_requested: bool) -> Core {
        Self::initialize(logger, events, start_requested, false)
    }

    pub fn new_preview(logger: Logger) -> Core {
        Self::initialize(logger, None, false, true)
    }

    fn initialize(
        logger: Logger,
        events: Option<ControlEvents>,
        start_requested: bool,
        preview: bool,
    ) -> Core {
        // Preview isolation must precede preference loading: normal startup
        // can import and save legacy settings before the UI is constructed.
        let loaded = if preview {
            Ok(Preferences::default())
        } else {
            load_preferences(&logger)
        };
        let (prefs, settings_load_error) = match loaded {
            Ok(prefs) => (prefs, None),
            Err(error) => {
                logger.log(&error);
                (
                    Preferences {
                        auto_convert: false,
                        check_updates: false,
                        ..Default::default()
                    },
                    Some(error),
                )
            }
        };
        let ui = if preview {
            UiSettings::default()
        } else {
            let (ui, problem) = UiSettings::load();
            if let Some(problem) = problem {
                // Presentation settings are not worth a recovery prompt, but
                // the theme and the update-check timestamp silently reset, so
                // leave a trace before the next save overwrites the file.
                logger.log(&format!(
                    "ui-settings.json could not be read and was reset to defaults: {problem}"
                ));
            }
            let swept = any2odyssey_core::fsutil::remove_stale_temporaries(&paths::data_dir());
            if swept > 0 {
                logger.log(&format!(
                    "Removed {swept} stale temporary file(s) left by an interrupted write."
                ));
            }
            ui
        };
        let saved_prefs = settings_taken_as_saved(&prefs, settings_load_error.is_some());
        let core = Core {
            supervisor: Supervisor::new(prefs.recover),
            prefs,
            ui,
            status: settings_load_error
                .as_deref()
                .map(settings_recovery_message)
                .unwrap_or_else(|| "Ready".into()),
            status_sticky: false,
            worker_state: None,
            held_status: None,
            settings_load_error,
            saved_prefs,
            worker: None,
            operation: None,
            generation: 0,
            update: UpdateState::Unchecked,
            update_task: None,
            lens_reset: LensReset::Hidden,
            lens_task: None,
            windows: Vec::new(),
            windows_refreshed: false,
            selected_window: None,
            hotkeys_ok: false,
            start_requested,
            preview,
            screenshot: None,
            screenshot_outcome: None,
            exiting: false,
            requests: Vec::new(),
            logger,
            events,
            controls_hwnd: 0,
        };
        // The window list is seeded off the first paint instead, by spawn_window_seed from the
        // GUI's run(): enumerating the desktop asks every window for its title across processes,
        // and the first frame should not wait for an application that does not answer.
        core
    }

    pub fn log(&self, message: &str) {
        self.logger.log(message);
    }

    /// Write the preferences to `settings.json` unless that is what the
    /// file already holds.
    ///
    /// Every start, restart, Apply and recovery relaunch passes through
    /// here, several of them twice (Start saves and then `start_worker`
    /// saves again), and each write is flushed to disk while the caller
    /// holds the lock the GUI takes every frame. Only the last copy this
    /// process wrote successfully counts as saved: a failed write leaves
    /// that record alone, so the same preferences are tried again by the
    /// next caller and keep blocking Start, Apply and Restart until a
    /// write succeeds.
    pub fn save_preferences(&mut self) -> bool {
        self.prefs.recover = self.supervisor.recover;
        if self.preview {
            return true;
        }
        if let Some(error) = &self.settings_load_error {
            self.status = settings_recovery_message(error);
            return false;
        }
        // The saved form is the sanitized one; compare like with like.
        self.prefs.sanitize();
        if self.saved_prefs.as_ref() == Some(&self.prefs) {
            return true;
        }
        if let Err(e) = self.prefs.save() {
            self.status = format!("Could not save preferences: {e}");
            self.log(&self.status);
            return false;
        }
        self.saved_prefs = Some(self.prefs.clone());
        true
    }

    pub fn save_ui(&self) {
        if self.preview {
            return;
        }
        if let Err(e) = self.ui.save() {
            self.log(&format!("Could not save desktop theme: {e}"));
        }
    }

    pub fn wanted(&self) -> bool {
        self.supervisor.wanted
    }

    pub fn worker_running(&mut self) -> bool {
        match self.worker.as_mut() {
            Some(w) => w.has_exited().is_none(),
            None => false,
        }
    }

    pub fn refresh_windows(&mut self) {
        let worker_pid = self.worker.as_ref().map(Worker::pid);
        let windows = platform::list_windows(worker_pid)
            .into_iter()
            .map(|(handle, title)| WindowChoice { handle, title })
            .collect();
        self.set_windows(windows);
    }

    fn seed_windows(&mut self, windows: Vec<WindowChoice>) {
        if !self.windows_refreshed {
            self.set_windows(windows);
        }
    }

    fn set_windows(&mut self, windows: Vec<WindowChoice>) {
        self.windows_refreshed = true;
        self.windows = windows;
        // A refreshed list is not consent to capture its first entry. Require
        // a choice at launch, and clear a choice whose window has disappeared.
        if self
            .selected_window
            .is_some_and(|selected| !self.windows.iter().any(|w| w.handle == selected))
        {
            self.selected_window = None;
        }
    }

    pub fn start_conversion(&mut self) {
        // A deferred quit is waiting for the worker to stop. A start asked
        // for now (the button, Ctrl+Alt+F10, --toggle, a tray command) could
        // not launch anything, but it did mark conversion as wanted again,
        // which flipped the button and tray labels and suppressed the "3D is
        // off" report while the process was on its way out.
        if self.exiting {
            return;
        }
        // The lens board is off the bus, or Samsung's service has not found
        // it again: a start now ends as the last one did, and its message
        // would take the place of what the reset has to say.
        if self.lens_reset == LensReset::Running {
            return;
        }
        self.status_sticky = false;
        if !self.save_preferences() {
            return;
        }
        self.supervisor.start_requested();
        self.start_worker();
    }

    /// The button under the status line: switch the lens board's USB port
    /// off and on, as an administrator, and wait for Samsung's service to
    /// find the board again. The answer arrives through `poll`.
    pub fn reset_lens_connection(&mut self) {
        if self.preview {
            self.status = "Preview mode: the lens connection is not reset.".into();
            return;
        }
        self.begin_lens_reset(
            platform::reset_lens_board,
            platform::lens_link,
            LENS_RESET_SETTLE,
            LENS_RESET_PATIENCE,
        );
    }

    /// [`Core::reset_lens_connection`] with what it does and how long it
    /// waits handed in. Nothing happens unless the button is there, and
    /// nothing while conversion is on or on its way: the board is not taken
    /// from under an engine that is starting.
    fn begin_lens_reset(
        &mut self,
        reset: impl FnOnce() -> Result<(), String> + Send + 'static,
        link: impl Fn() -> Link + Send + 'static,
        settle: Duration,
        patience: Duration,
    ) {
        if self.exiting
            || self.lens_reset != LensReset::Offered
            || self.wanted()
            || self.operation.is_some()
            || self.worker.is_some()
        {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.lens_task = Some(rx);
        self.lens_reset = LensReset::Running;
        self.status_sticky = false;
        self.status = LENS_RESET_ASKING.into();
        self.log("Reset 3D lens connection: asking Windows to switch the lens board's USB port off and on.");
        std::thread::spawn(move || {
            // Windows' question, the request itself and the service's next
            // look at the board take up to a minute and a half together.
            let ended = reset().and_then(|()| {
                let _ = tx.send(LensNews::Cycled);
                wake_poller();
                std::thread::sleep(settle);
                let waited = Instant::now();
                loop {
                    if link() == Link::Reached {
                        return Ok(());
                    }
                    if waited.elapsed() >= patience {
                        return Err(LENS_RESET_NOT_YET.to_owned());
                    }
                    std::thread::sleep(LENS_RESET_PAUSE.min(patience));
                }
            });
            let _ = tx.send(LensNews::Ended(ended));
            wake_poller();
        });
    }

    fn poll_lens_reset(&mut self) {
        loop {
            let news = match self.lens_task.as_ref().map(|rx| rx.try_recv()) {
                Some(Ok(news)) => news,
                Some(Err(mpsc::TryRecvError::Disconnected)) => LensNews::Ended(Err(
                    "The lens connection reset stopped unexpectedly. See logs.".to_owned(),
                )),
                _ => return,
            };
            match news {
                LensNews::Cycled => {
                    self.status = LENS_RESET_WAITING.into();
                    self.log("Reset 3D lens connection: the port was switched off and on.");
                }
                LensNews::Ended(ended) => {
                    self.lens_task = None;
                    // Still there after a reset that did not help: it can be
                    // tried again, and the monitor's power is the other way.
                    self.lens_reset = match ended {
                        Ok(()) => LensReset::Hidden,
                        Err(_) => LensReset::Offered,
                    };
                    self.status = ended.err().unwrap_or_else(|| LENS_RESET_DONE.to_owned());
                    self.log(&format!("Reset 3D lens connection: {}", self.status));
                }
            }
        }
    }

    /// Show the button after a start that ended because Samsung's service
    /// cannot reach the lens board, and take it away after any other.
    fn offer_lens_reset(&mut self, offered: bool) {
        if self.lens_reset != LensReset::Running {
            self.lens_reset = if offered {
                LensReset::Offered
            } else {
                LensReset::Hidden
            };
        }
    }

    pub fn stop_conversion(&mut self) {
        self.status_sticky = false;
        self.supervisor.stop_requested();
        self.stop_worker();
        self.status = if self.operation.is_some() {
            "Stopping 3D…"
        } else {
            "3D is off. Your normal desktop is restored."
        }
        .into();
    }

    pub fn toggle(&mut self) {
        if self.wanted() {
            self.stop_conversion();
        } else {
            self.start_conversion();
        }
    }

    /// Apply settings / restart conversion.
    pub fn apply(&mut self) {
        self.status_sticky = false;
        if self.settings_load_error.is_some() && !self.preview {
            // Apply is the explicit choice to replace unreadable settings.
            // Startup, hide, quit and ordinary saves leave the original alone.
            self.prefs.recover = self.supervisor.recover;
            match self.prefs.save_recovering_to(&paths::settings_file()) {
                Ok(backup) => {
                    if let Some(backup) = backup {
                        self.log(&format!(
                            "Previous settings preserved at {}",
                            backup.display()
                        ));
                    }
                    self.settings_load_error = None;
                    self.saved_prefs = Some(self.prefs.clone());
                }
                Err(error) => {
                    self.status =
                        format!("Could not recover preferences; original left unchanged: {error}");
                    self.log(&self.status);
                    return;
                }
            }
        } else if !self.save_preferences() {
            return;
        }
        if self.wanted() {
            self.stop_worker();
            self.start_worker();
        } else {
            self.status = "Preferences saved.".into();
        }
    }

    pub fn restart(&mut self) {
        // No start while the lens board is being reset; see `start_conversion`.
        if self.exiting || self.lens_reset == LensReset::Running {
            return;
        }
        self.status_sticky = false;
        if !self.save_preferences() {
            return;
        }
        self.stop_worker();
        self.supervisor.start_requested();
        self.start_worker();
    }

    fn start_worker(&mut self) {
        if self.preview {
            self.status = "Preview mode: conversion is not started.".into();
            return;
        }
        if self.exiting || !self.wanted() || self.operation.is_some() || self.worker_running() {
            return;
        }
        if !self.save_preferences() {
            self.supervisor.start_failed();
            return;
        }
        let preferences = self.prefs.clone();
        let source = self.selected_window.unwrap_or(0);
        if self.prefs.mode == CaptureMode::Window && source == 0 {
            self.status = "Choose a source window and click Apply first.".into();
            self.supervisor.start_failed();
            return;
        }
        let generation = self.generation;
        let (tx, rx) = mpsc::channel();
        self.operation = Some(rx);
        self.status = "Starting 3D — checking prerequisites and loading the AI model.".into();
        std::thread::spawn(move || {
            // Hashing, hardware discovery and process launch must not hold the
            // GUI's shared state lock. Cancellation is checked on completion.
            let result = platform::validate().and_then(|()| Worker::spawn(source, preferences));
            if let Err(mpsc::SendError(WorkerResult::Started {
                result: Ok(worker), ..
            })) = tx.send(WorkerResult::Started { generation, result })
            {
                // A closed receiver must never leave a newly spawned worker orphaned.
                worker.stop();
            }
            wake_poller();
        });
    }

    fn stop_worker(&mut self) {
        // Invalidate a start already in flight, including an Apply that changes
        // settings while prerequisite checks are still running.
        self.generation = self.generation.wrapping_add(1);
        if let Some(worker) = self.worker.take() {
            let (tx, rx) = mpsc::channel();
            self.operation = Some(rx);
            // A relaunch the user has just cancelled reports in and is stopped
            // here; its progress is not what the status line is about then.
            if !self.status_sticky {
                self.status = "Stopping 3D…".into();
            }
            std::thread::spawn(move || {
                let _ = tx.send(WorkerResult::Stopped(worker.stop()));
                // An Apply or Restart is waiting for this to start again.
                wake_poller();
            });
        }
    }

    fn poll_operation(&mut self) {
        let result = match self.operation.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(result)) => result,
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.operation = None;
                self.supervisor.start_failed();
                self.status = "Worker control task stopped unexpectedly. See logs.".into();
                self.log(&self.status);
                return;
            }
            _ => return,
        };
        self.operation = None;
        match result {
            WorkerResult::Started { generation, result } => match result {
                Ok(worker) => {
                    self.log(&format!("Started renderer PID {}", worker.pid()));
                    self.worker = Some(worker);
                    self.worker_state = None;
                    self.held_status = None;
                    // The checks before a start found nothing to say about
                    // the lens board this time.
                    self.offer_lens_reset(false);
                    if generation != self.generation || !self.wanted() || self.exiting {
                        self.stop_worker();
                    }
                }
                Err(e) if generation == self.generation && self.wanted() && !self.exiting => {
                    self.supervisor.start_failed();
                    self.offer_lens_reset(e == lens_board_unreached());
                    self.status = format!("Could not start conversion: {e}");
                    self.log(&self.status);
                }
                Err(_) => {
                    // A cancelled attempt must not override newer intent. But
                    // when the user turned 3D off while this start was still
                    // validating, "Stopping 3D…" is now stale: nothing else
                    // will report that the desktop is back to normal.
                    if !self.wanted() && self.worker.is_none() && !self.exiting {
                        self.report_off();
                    }
                }
            },
            WorkerResult::Stopped(message) => {
                if let Some(message) = message {
                    self.log(&message);
                }
                if !self.wanted() {
                    self.report_off();
                }
            }
        }
    }

    /// The settled state after a stop, unless the status line still carries
    /// the answer to the user action that caused it (recovery cancelled while
    /// its relaunch was in flight): that message already says 3D is off and
    /// how to turn it back on, and must not be replaced a moment later.
    fn report_off(&mut self) {
        if !self.status_sticky {
            self.status = "3D is off. Your normal desktop is restored.".into();
        }
    }

    /// Put the running worker's reported state on the status line.
    ///
    /// The poller reads that state four times a second and used to copy it
    /// every time, so anything else written to the line while 3D was active
    /// (a checkbox whose save failed, for one) was replaced within a tick
    /// and never read. A new state from the worker still shows at once. An
    /// unchanged one waits [`ACTION_STATUS_HOLD`] after another message
    /// appears, then takes the line back.
    fn show_worker_state(&mut self, state: String, now: Instant) {
        if self.worker_state.as_deref() != Some(state.as_str()) {
            self.worker_state = Some(state.clone());
            self.status = state;
            self.held_status = None;
            return;
        }
        if self.status == state {
            self.held_status = None;
            return;
        }
        match &self.held_status {
            Some((text, since)) if *text == self.status => {
                if now.duration_since(*since) >= ACTION_STATUS_HOLD {
                    self.status = state;
                    self.held_status = None;
                }
            }
            // A message the poller has not seen before: its hold starts now.
            _ => self.held_status = Some((self.status.clone(), now)),
        }
    }

    /// Start one background check; the answer arrives through `poll`. The
    /// network call never runs under the shared-state lock or in a preview.
    pub fn check_updates(&mut self) {
        if self.preview || self.update_task.is_some() {
            return;
        }
        self.update = UpdateState::Checking;
        let (tx, rx) = mpsc::channel();
        self.update_task = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(platform::check_updates());
            wake_poller();
        });
    }

    fn poll_update(&mut self) {
        let result = match self.update_task.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(result)) => result,
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                Err("the update check stopped unexpectedly".to_owned())
            }
            _ => return,
        };
        self.update_task = None;
        self.update = UpdateState::from_result(result);
        self.log(&format!("Update check: {}", self.update.summary()));
        if !matches!(self.update, UpdateState::Failed(_)) {
            self.ui.last_update_check = Some(update::now_unix());
            self.save_ui();
        }
    }

    pub fn ready_to_exit(&self) -> bool {
        self.exiting && self.operation.is_none() && self.worker.is_none()
    }

    /// Emergency cleanup when the native window closes without the normal
    /// deferred Quit flow. The caller performs these waits outside Core's lock.
    pub fn take_shutdown(&mut self) -> impl FnOnce() {
        self.exiting = true;
        self.supervisor.stop_requested();
        let worker = self.worker.take();
        let operation = self.operation.take();
        move || {
            if let Some(worker) = worker {
                worker.stop();
            }
            if let Some(rx) = operation {
                if let Ok(WorkerResult::Started {
                    result: Ok(worker), ..
                }) = rx.recv()
                {
                    worker.stop();
                }
            }
        }
    }

    pub fn restore_overlay(&mut self) {
        let running = self.worker_running();
        match self.worker.as_ref() {
            Some(w) if running => {
                w.restore();
                self.log("Overlay restore requested.");
            }
            _ => self.status = "Turn on 3D before restoring its overlay.".into(),
        }
    }

    pub fn recover_changed(&mut self, enabled: bool) {
        let running = self.worker_running();
        if let Some(message) = self.supervisor.recover_changed(enabled, running) {
            // The cancelled relaunch may still be validating; when its result
            // arrives, the settling messages must not replace this answer.
            self.status = message;
            self.status_sticky = true;
        }
        self.save_preferences();
    }

    /// Queue a command for the GUI thread. While a deferred quit runs, the
    /// window must stay where it is: a show request (tray double-click,
    /// Ctrl+Alt+F9, the menus) would un-hide and activate the controls for
    /// the seconds the worker takes to stop, stealing the focus from a game
    /// just as `--show` did before 0.8.5. Such requests are dropped; the
    /// others (theme, tray, quit) still apply.
    pub fn request(&mut self, request: UiRequest) {
        if self.exiting
            && matches!(
                request,
                UiRequest::ShowControls | UiRequest::ShowHelp | UiRequest::ShowAbout
            )
        {
            return;
        }
        self.requests.push(request);
    }

    pub fn menu(&mut self, command: MenuCommand) {
        match command {
            MenuCommand::ShowControls => self.request(UiRequest::ShowControls),
            MenuCommand::Toggle => self.toggle(),
            MenuCommand::RestoreOverlay => self.restore_overlay(),
            MenuCommand::KeepOverlayOnTop(value) => {
                self.prefs.keep_overlay_on_top = value;
                if !self.save_preferences() {
                    return;
                }
                if self.wanted() {
                    self.stop_worker();
                    self.start_worker();
                }
            }
            MenuCommand::AlwaysConvertDesktop => {
                self.prefs.mode = CaptureMode::Desktop;
                self.prefs.side_by_side = false;
                if !self.save_preferences() {
                    return;
                }
                self.stop_conversion();
                self.start_conversion();
            }
            MenuCommand::SideBySide | MenuCommand::AiMode => {
                self.prefs.side_by_side = command == MenuCommand::SideBySide;
                if !self.save_preferences() {
                    return;
                }
                if self.wanted() {
                    self.stop_worker();
                    self.start_worker();
                }
            }
            MenuCommand::Restart => self.restart(),
            MenuCommand::Help => self.request(UiRequest::ShowHelp),
            MenuCommand::About => self.request(UiRequest::ShowAbout),
            MenuCommand::CheckUpdates => {
                self.check_updates();
                self.request(UiRequest::ShowAbout);
            }
            MenuCommand::ToggleTheme => self.request(UiRequest::ToggleTheme),
            MenuCommand::ViewLogs => platform::open_path(&paths::data_dir()),
            MenuCommand::MinimizeToTray => self.request(UiRequest::MinimizeToTray),
            MenuCommand::Quit => self.quit(),
        }
    }

    pub fn quit(&mut self) {
        if self.exiting {
            return;
        }
        self.exiting = true;
        // The poller may drain Show and Quit in the same batch. Remove
        // previously accepted shows as well as refusing new ones in request.
        self.requests.retain(|request| {
            !matches!(
                request,
                UiRequest::ShowControls | UiRequest::ShowHelp | UiRequest::ShowAbout
            )
        });
        self.save_preferences();
        self.stop_conversion();
        // Keep the window and poller responsive until background cleanup finishes.
    }

    /// One supervision tick: external requests, worker state, recovery.
    pub fn poll(&mut self, now: Instant) {
        if let Some(events) = &self.events {
            if events.quit.is_signaled() {
                self.quit();
                return;
            }
            let (show, toggle) = (events.show.is_signaled(), events.toggle.is_signaled());
            // During a deferred quit `request` drops the show, so the window
            // does not come back for a frame; the `--show` launch that set
            // the event has already exited 0 and is not told.
            if show {
                self.request(UiRequest::ShowControls);
            }
            if toggle {
                self.toggle();
            }
        }
        self.poll_update();
        self.poll_lens_reset();
        self.poll_operation();
        if self.operation.is_some() {
            return;
        }
        if self.exiting {
            if self.ready_to_exit() && !self.requests.contains(&UiRequest::Quit) {
                self.requests.push(UiRequest::Quit);
            }
            return;
        }
        let exited = self.worker.as_mut().and_then(|w| w.has_exited());
        match (self.worker.is_some(), exited) {
            (false, _) => {
                if self.supervisor.tick_without_worker(now) == Action::StartWorker {
                    self.start_worker();
                }
            }
            (true, Some(code)) => {
                // The worker's error paths write their reason to
                // worker-status.json before exiting. Read it while the pid
                // still matches, so the status line carries it instead of
                // only a number; the log keeps the line as well.
                let reason = self.worker.as_ref().and_then(|w| read_status(w.pid()));
                self.worker = None;
                self.offer_lens_reset(
                    code == any2odyssey_core::status::exit_code::LENS_BOARD_UNREACHED,
                );
                self.status = self.supervisor.worker_exited(code, reason.as_deref(), now);
                self.log(&format!(
                    "Renderer exited with code {code}: {}",
                    self.status
                ));
            }
            (true, None) => {
                let pid = self.worker.as_ref().map(Worker::pid);
                if let Some(status) = pid.and_then(read_worker_status) {
                    if status.ready {
                        // This start, or this recovery attempt, succeeded.
                        self.supervisor.worker_ready(now);
                    }
                    self.show_worker_state(status.state, now);
                }
            }
        }
    }
}

/// What the checks before a start say when Samsung's service cannot reach
/// the lens board, as `platform::validate` hands it on.
fn lens_board_unreached() -> String {
    any2odyssey_core::engine::EngineError::LensBoardUnreached.to_string()
}

/// The status file, when it was written by the worker with this pid.
fn read_worker_status(worker_pid: u32) -> Option<WorkerStatus> {
    // Read four times a second under the shared-state lock: never more
    // than a status file can be, whatever is put in its place.
    let text = any2odyssey_core::fsutil::read_to_string_limited(
        &paths::worker_status_file(),
        any2odyssey_core::fsutil::SMALL_FILE_LIMIT,
    )
    .ok()?;
    let status: WorkerStatus = serde_json::from_str(&text).ok()?;
    (status.pid == worker_pid).then_some(status)
}

fn read_status(worker_pid: u32) -> Option<String> {
    read_worker_status(worker_pid).map(|status| status.state)
}

/// Open a page from an update result in the browser. Only GitHub's own hosts
/// pass; anything else is ignored. The check runs here, synchronously; the
/// launch itself runs on its own thread because it can take a moment and
/// the caller holds the shared state inside a GUI frame.
pub fn open_release_url(url: &str) {
    if !update::allowed_url(url) {
        return;
    }
    #[cfg(windows)]
    platform::open_url(url);
    #[cfg(not(windows))]
    {
        let url = url.to_owned();
        std::thread::spawn(move || {
            let _ = open::that_detached(url);
        });
    }
}

fn settings_recovery_message(error: &str) -> String {
    format!("{error}. Automatic conversion is disabled, and so is the daily update check until you turn it back on from the About page. Fix the settings file and reopen, or choose settings and click Apply to save them with a backup of the original.")
}

/// Load preferences, importing Any2Odd's file when ours does not exist.
fn load_preferences(logger: &Logger) -> Result<Preferences, String> {
    load_preferences_from(
        logger,
        &paths::settings_file(),
        paths::legacy_any2odd_settings_file().as_deref(),
    )
}

/// What `settings.json` is taken to hold when the program starts.
///
/// Where conversion runs (Windows) nothing: the first save of a session
/// writes, which proves once that the file can be written. Elsewhere the
/// preferences as loaded: every one of them steers Samsung's conversion,
/// nothing in those builds changes them, and the save on the way out wrote
/// a `settings.json` of Windows defaults (automatic conversion, the tray,
/// the update check) into a Linux profile the first time the viewer was
/// closed. A file that could not be read is never taken as saved.
fn settings_taken_as_saved(loaded: &Preferences, load_failed: bool) -> Option<Preferences> {
    settings_taken_as_saved_on(cfg!(windows), loaded, load_failed)
}

fn settings_taken_as_saved_on(
    converts: bool,
    loaded: &Preferences,
    load_failed: bool,
) -> Option<Preferences> {
    (!converts && !load_failed).then(|| loaded.clone())
}

/// Only damage to our own file is an error (and gates automatic start and
/// the saves until Apply, see `Core::initialize`). Any2Odd's file is a
/// courtesy import: failures are logged without blocking the controls, but
/// automatic conversion and update checks stay off until the user opts in.
fn load_preferences_from(
    logger: &Logger,
    own: &std::path::Path,
    legacy: Option<&std::path::Path>,
) -> Result<Preferences, String> {
    if !own
        .try_exists()
        .map_err(|e| format!("Could not inspect saved settings: {e}"))?
    {
        if let Some(legacy) = legacy {
            let imported = legacy.try_exists().and_then(|exists| {
                if exists {
                    Preferences::load_from(legacy).map(Some)
                } else {
                    Ok(None)
                }
            });
            match imported {
                Ok(Some(mut imported)) => {
                    imported
                        .save_to(own)
                        .map_err(|e| format!("Could not import legacy settings: {e}"))?;
                    logger.log(&format!("Imported preferences from {}", legacy.display()));
                    return Ok(imported);
                }
                Ok(None) => {}
                Err(e) => {
                    logger.log(&format!(
                        "Could not import Any2Odd's settings from {}: {e}. Starting with automatic conversion and update checks disabled; Any2Odd's file is left as it is.",
                        legacy.display()
                    ));
                    return Ok(Preferences {
                        auto_convert: false,
                        check_updates: false,
                        ..Default::default()
                    });
                }
            }
        }
    }
    Preferences::load_from(own).map_err(|e| format!("Could not load saved settings: {e}"))
}

/// Seed the window list off the GUI thread. Enumerating the desktop asks every window for its
/// title across processes, and one application that does not answer must not decide when the
/// controls first paint. The list arrives by a repaint of its own; until it does, the combo
/// says "Choose a window" and Refresh still works.
pub fn spawn_window_seed(core: Arc<Mutex<Core>>, ctx: egui::Context) {
    std::thread::Builder::new()
        .name("any2odyssey-window-seed".into())
        .spawn(move || {
            // The enumeration runs without the lock: it asks every window for its title across
            // processes, and the GUI takes the lock every frame, so a hung application must not
            // be able to hold the list — and with it the frames — up. Only the short read of
            // the worker's pid and the store of the result take it.
            //
            // The list leaves the worker's own windows out by its pid. A worker that started
            // while the desktop was being enumerated (a start asked for at launch) was not known
            // then, so its windows may be in the list: enumerate once more with its pid rather
            // than offer them as sources. Past that, the list is left to Refresh.
            let worker_pid = |core: &Arc<Mutex<Core>>| {
                core.lock()
                    .map(|core| core.worker.as_ref().map(Worker::pid))
                    .ok()
                    .flatten()
            };
            for _ in 0..3 {
                let pid = worker_pid(&core);
                let windows: Vec<WindowChoice> = platform::list_windows(pid)
                    .into_iter()
                    .map(|(handle, title)| WindowChoice { handle, title })
                    .collect();
                let Ok(mut core) = core.lock() else { break };
                if core.worker.as_ref().map(Worker::pid) == pid {
                    core.seed_windows(windows);
                    break;
                }
            }
            ctx.request_repaint();
        })
        .expect("window-seed thread");
}

/// Start the poller thread. It wakes the GUI (and un-hides the window when
/// another instance or a hotkey asks for the controls).
pub fn spawn_poller(core: Arc<Mutex<Core>>, ctx: egui::Context) {
    std::thread::Builder::new()
        .name("any2odyssey-poller".into())
        .spawn(move || loop {
            POLL_WAKE.wait(POLL_INTERVAL);
            let mut show = false;
            let mut quit = false;
            let repaint;
            let hwnd;
            {
                let Ok(mut core) = core.lock() else { break };
                let previous = UiState::capture(&core);
                crate::hotkeys::drain(&mut core);
                #[cfg(windows)]
                crate::tray::drain(&mut core);
                core.poll(Instant::now());
                if core.requests.contains(&UiRequest::ShowControls)
                    || core.requests.contains(&UiRequest::ShowHelp)
                    || core.requests.contains(&UiRequest::ShowAbout)
                {
                    show = true;
                }
                if core.requests.contains(&UiRequest::Quit) {
                    quit = true;
                }
                hwnd = core.controls_hwnd;
                repaint = previous.needs_repaint(&core);
            }
            // Cross-thread Win32 window calls can synchronously dispatch on
            // the GUI thread. Never hold Core while making them. Only a show
            // request un-hides the window: a quit from the tray or `--quit`
            // while hidden must not flash the controls and steal the focus
            // from a game for one frame. The repaint wakes eframe's loop so
            // the frame turns the Quit request into a window close; a hidden
            // window still gets that frame because `hide_window` minimizes
            // instead of hiding (see platform).
            if show {
                platform::show_window(hwnd);
            }
            if repaint {
                ctx.request_repaint();
            }
            if quit {
                // The frame normally closes the window within milliseconds.
                // Should it never come (no paint message reaches the window),
                // the worker is already stopped and the preferences saved, so
                // ending the process is the right outcome, not a zombie that
                // only Task Manager can remove.
                //
                // Only then. This used to end the process when the time was
                // up whether the window had closed or not, and with the
                // window closed the program is still at work: it waits for
                // an output's helper to leave and ends one that does not,
                // after a time of the same length that starts later than
                // this one. A helper that hung was so left behind with its
                // window and the lens on, under a line in the log saying
                // that the window had not closed.
                ctx.request_repaint();
                let deadline = Instant::now() + QUIT_GRACE;
                while Instant::now() < deadline && !ENDING.window_has_closed() {
                    std::thread::sleep(QUIT_LOOK);
                }
                if ENDING.end_without_the_window() {
                    if let Ok(core) = core.lock() {
                        core.log(
                            "The window did not close after the quit request; exiting directly.",
                        );
                    }
                    std::process::exit(0);
                }
                // The window has closed: the program ends by itself.
                break;
            }
        })
        .expect("poller thread");
}

/// How long the poller gives the GUI to close the window after a quit
/// request before it ends the process itself.
const QUIT_GRACE: Duration = Duration::from_secs(3);
/// How often it looks whether the window has closed in that time.
const QUIT_LOOK: Duration = Duration::from_millis(20);

/// Who ends the program after a quit request: the main thread, once the
/// window has closed, or the poller, when the window does not close. It is
/// one or the other, whichever says so first.
pub(crate) struct Ending(std::sync::atomic::AtomicU8);

impl Ending {
    const UNDECIDED: u8 = 0;
    const WINDOW_CLOSED: u8 = 1;
    const WITHOUT_THE_WINDOW: u8 = 2;

    const fn new() -> Ending {
        Ending(std::sync::atomic::AtomicU8::new(Ending::UNDECIDED))
    }

    fn decide(&self, how: u8) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        match self
            .0
            .compare_exchange(Ending::UNDECIDED, how, SeqCst, SeqCst)
        {
            Ok(_) => true,
            Err(decided) => decided == how,
        }
    }

    /// The window has closed and the main thread finishes the program.
    /// False when the poller has given up on the window a moment ago and
    /// is ending the process.
    pub(crate) fn window_closed(&self) -> bool {
        self.decide(Ending::WINDOW_CLOSED)
    }

    fn window_has_closed(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst) == Ending::WINDOW_CLOSED
    }

    /// The window has had its time: whether the poller is to end the
    /// process, which it is not once the window has closed.
    fn end_without_the_window(&self) -> bool {
        self.decide(Ending::WITHOUT_THE_WINDOW)
    }
}

/// See [`Ending`]. The main thread says here that the window has closed.
pub(crate) static ENDING: Ending = Ending::new();

pub fn version_line() -> &'static str {
    // VERSION and TARGET_DISPLAY are compile-time constants, so this line
    // never changes and the controls ask for it every frame. Caching it
    // removes the per-frame format; the one leaked string lives for the
    // process, the trade the font caches in the app already make.
    static LINE: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    LINE.get_or_init(|| {
        Box::leak(
            format!(
                "Version {}  ·  {}",
                any2odyssey_core::VERSION,
                any2odyssey_core::TARGET_DISPLAY
            )
            .into_boxed_str(),
        )
    })
}

pub fn shortcuts_line() -> &'static str {
    "Ctrl+Alt+F10  On / off    ·    Ctrl+Alt+F9  Controls    ·    Ctrl+Alt+F8  Restore overlay    ·    F1  Help"
}

#[cfg(test)]
mod tests {
    use super::*;

    static SETTINGS_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn the_poller_ends_the_process_only_while_the_window_has_not_closed() {
        // The window never closes: the poller ends the process, and says
        // so each time it is asked.
        let ending = Ending::new();
        assert!(!ending.window_has_closed());
        assert!(ending.end_without_the_window());
        assert!(ending.end_without_the_window());
        // A window that closes after that is too late to be waited for.
        assert!(!ending.window_closed());
        assert!(!ending.window_has_closed());

        // The window closes in time: the poller leaves the ending to the
        // main thread, however long that takes over the helpers.
        let ending = Ending::new();
        assert!(ending.window_closed());
        assert!(ending.window_has_closed());
        assert!(!ending.end_without_the_window());
        assert!(ending.window_closed());
        assert!(ending.window_has_closed());
    }

    fn preview() -> (tempfile::TempDir, Core) {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new_preview(Logger::new(dir.path().join("test.log")));
        (dir, core)
    }

    /// Poll until the lens reset has ended.
    fn lens_reset_ended(core: &mut Core) {
        for _ in 0..2_000 {
            core.poll(Instant::now());
            if core.lens_reset != LensReset::Running {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the lens reset never ended: {}", core.status);
    }

    #[test]
    fn the_lens_reset_is_run_once_and_takes_the_button_away_when_the_board_is_back() {
        let (_dir, mut core) = preview();
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (go, wait) = mpsc::channel::<()>();
        let reset = {
            let runs = runs.clone();
            move || {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // Windows' question, open until it is answered.
                wait.recv().map_err(|_| "never answered".to_owned())
            }
        };
        // Not offered: nothing to press, and nothing happens.
        core.begin_lens_reset(|| Ok(()), || Link::Reached, Duration::ZERO, Duration::ZERO);
        assert_eq!(core.lens_reset, LensReset::Hidden);
        assert_eq!(core.status, "Ready");

        core.lens_reset = LensReset::Offered;
        core.begin_lens_reset(reset, || Link::Reached, Duration::ZERO, Duration::ZERO);
        assert_eq!(core.lens_reset, LensReset::Running);
        assert_eq!(core.status, LENS_RESET_ASKING);
        // Pressed again, and Turn on 3D, while the question is open.
        core.begin_lens_reset(
            || panic!("a second reset was started"),
            || Link::Reached,
            Duration::ZERO,
            Duration::ZERO,
        );
        core.start_conversion();
        core.menu(MenuCommand::Restart);
        core.toggle();
        core.poll(Instant::now());
        assert!(!core.wanted(), "3D was started under the reset");
        assert_eq!(core.status, LENS_RESET_ASKING);
        assert_eq!(core.lens_reset, LensReset::Running);

        go.send(()).unwrap();
        lens_reset_ended(&mut core);
        assert_eq!(core.lens_reset, LensReset::Hidden);
        assert_eq!(core.status, LENS_RESET_DONE);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        // 3D can be turned on again (a preview starts nothing and says so).
        core.start_conversion();
        assert!(core.wanted());
    }

    #[test]
    fn a_lens_reset_that_did_not_help_says_why_and_leaves_the_button() {
        // Windows' question answered with No, a worker that could not do it.
        let (_dir, mut core) = preview();
        core.lens_reset = LensReset::Offered;
        core.begin_lens_reset(
            || Err("Windows asked and was told no.".to_owned()),
            || panic!("the service was waited for after a reset that did not run"),
            Duration::ZERO,
            Duration::ZERO,
        );
        lens_reset_ended(&mut core);
        assert_eq!(core.lens_reset, LensReset::Offered);
        assert_eq!(core.status, "Windows asked and was told no.");

        // The port was cycled and Samsung's service still has no board.
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let link = {
            let asked = asked.clone();
            move || {
                asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Link::Unreached
            }
        };
        core.begin_lens_reset(|| Ok(()), link, Duration::ZERO, Duration::ZERO);
        lens_reset_ended(&mut core);
        assert_eq!(core.lens_reset, LensReset::Offered);
        assert_eq!(core.status, LENS_RESET_NOT_YET);
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);

        // The thread behind it died: the button comes back all the same.
        core.begin_lens_reset(
            || panic!("as a bug would"),
            || Link::Reached,
            Duration::ZERO,
            Duration::ZERO,
        );
        lens_reset_ended(&mut core);
        assert_eq!(core.lens_reset, LensReset::Offered);
        assert!(
            core.status.contains("stopped unexpectedly"),
            "{}",
            core.status
        );
    }

    #[test]
    fn the_service_is_waited_for_until_it_has_the_board_again() {
        let (_dir, mut core) = preview();
        core.lens_reset = LensReset::Offered;
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let link = {
            let asked = asked.clone();
            // Still failing, then nothing new in its log, then connected.
            move || match asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Link::Unreached,
                1 => Link::Unknown,
                _ => Link::Reached,
            }
        };
        core.begin_lens_reset(|| Ok(()), link, Duration::ZERO, Duration::from_secs(60));
        lens_reset_ended(&mut core);
        assert_eq!(core.lens_reset, LensReset::Hidden);
        assert_eq!(core.status, LENS_RESET_DONE);
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn the_lens_reset_is_offered_by_the_start_that_ended_because_of_the_board() {
        let (_dir, mut core) = preview();
        let refuse = |core: &mut Core, why: String| {
            core.supervisor.start_requested();
            let (tx, rx) = mpsc::channel();
            tx.send(WorkerResult::Started {
                generation: core.generation,
                result: Err(why),
            })
            .unwrap();
            core.operation = Some(rx);
            core.poll(Instant::now());
        };
        refuse(&mut core, lens_board_unreached());
        assert_eq!(core.lens_reset, LensReset::Offered);
        assert_eq!(
            core.status,
            "Could not start conversion: Samsung's 3D service cannot reach the Odyssey's lens board. Use Reset 3D lens connection, or switch the monitor off and on, then turn 3D on again."
        );
        assert!(!core.wanted());
        // The line sends the reader to the button by the button's own name.
        assert!(any2odyssey_core::lens_link::UNREACHED_ADVICE.contains(LENS_RESET_BUTTON));

        // The next start is refused for another reason: the monitor was
        // switched off, as the line also suggested.
        refuse(
            &mut core,
            any2odyssey_core::engine::EngineError::CameraUnavailable.to_string(),
        );
        assert_eq!(core.lens_reset, LensReset::Hidden);

        // Nothing but a start takes the button away, and not one that is
        // refused while the reset is at work.
        core.lens_reset = LensReset::Running;
        core.offer_lens_reset(false);
        assert_eq!(core.lens_reset, LensReset::Running);
        // While it is at work or 3D is wanted, the button does nothing.
        core.lens_reset = LensReset::Offered;
        core.supervisor.start_requested();
        core.begin_lens_reset(
            || panic!("the board was reset under a start"),
            || Link::Reached,
            Duration::ZERO,
            Duration::ZERO,
        );
        assert_eq!(core.lens_reset, LensReset::Offered);
    }

    struct RestoreDataDir(Option<std::ffi::OsString>);

    impl Drop for RestoreDataDir {
        fn drop(&mut self) {
            if let Some(old) = self.0.take() {
                std::env::set_var(paths::DATA_DIR_ENV, old);
            } else {
                std::env::remove_var(paths::DATA_DIR_ENV);
            }
        }
    }

    #[test]
    fn preview_initialization_ignores_saved_settings_and_never_saves_them() {
        let _guard = SETTINGS_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let _restore = RestoreDataDir(std::env::var_os(paths::DATA_DIR_ENV));
        std::env::set_var(paths::DATA_DIR_ENV, dir.path());
        let settings = dir.path().join("settings.json");
        let ui = dir.path().join("ui-settings.json");
        let saved_ui = br#"{"DarkMode":true,"LastUpdateCheck":1800000000}"#;
        std::fs::write(&ui, saved_ui).unwrap();
        for original in [
            br#"{"Mode":"Window","AutoConvert":false,"Depth":1.5}"#.as_slice(),
            b"damaged preferences".as_slice(),
        ] {
            std::fs::write(&settings, original).unwrap();
            let mut core = Core::new_preview(Logger::new(dir.path().join("test.log")));
            assert!(core.preview);
            assert_eq!(core.prefs, Preferences::default());
            assert_eq!(core.ui, UiSettings::default());
            assert!(core.settings_load_error.is_none());
            assert!(core.windows.is_empty());
            core.prefs.depth = 1.25;
            core.apply();
            core.save_ui();
            core.check_updates();
            core.quit();
            assert!(core.operation.is_none());
            assert!(core.update_task.is_none());
            assert_eq!(std::fs::read(&settings).unwrap(), original);
            assert_eq!(std::fs::read(&ui).unwrap(), saved_ui);
        }
        std::fs::remove_file(&settings).unwrap();
        let mut core = Core::new_preview(Logger::new(dir.path().join("test.log")));
        core.apply();
        assert!(
            !settings.exists(),
            "previews do not create or import preferences"
        );
    }

    #[test]
    fn damaged_settings_block_launch_and_autosave_until_explicit_apply() {
        let _guard = SETTINGS_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let _restore = RestoreDataDir(std::env::var_os(paths::DATA_DIR_ENV));
        std::env::set_var(paths::DATA_DIR_ENV, dir.path());
        let path = dir.path().join("settings.json");
        let original = br#"{"Mode":"Window","AutoConvert":false,"CheckUpdates":false,"Depth":"#;
        std::fs::write(&path, original).unwrap();
        let make_core = || Core::new(Logger::new(dir.path().join("test.log")), None, true);
        let mut core = make_core();
        assert!(!core.prefs.auto_convert);
        assert!(
            !core.prefs.check_updates,
            "unreadable preferences must not enable automatic network checks"
        );
        assert!(core.settings_load_error.is_some());
        assert!(core.status.contains("Automatic conversion is disabled"));
        core.start_conversion();
        assert!(!core.wanted());
        assert!(core.operation.is_none());
        assert!(!core.save_preferences());
        core.quit();
        assert_eq!(std::fs::read(&path).unwrap(), original);

        let mut core = make_core();
        core.prefs.mode = CaptureMode::Window;
        core.prefs.depth = 1.25;
        core.apply();
        assert!(core.settings_load_error.is_none());
        assert!(!core.wanted());
        let saved = Preferences::load_from(&path).unwrap();
        assert_eq!(saved.mode, CaptureMode::Window);
        assert_eq!(saved.depth, 1.25);
        assert!(!saved.auto_convert);
        assert!(!saved.check_updates);
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("settings-recovery-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(), original);
        assert!(make_core().settings_load_error.is_none());
    }

    #[test]
    fn a_damaged_any2odd_file_is_logged_and_skipped_not_treated_as_our_damage() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("settings.json");
        let legacy = dir.path().join("Odyssey3DCompanion").join("settings.json");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let log = dir.path().join("test.log");
        let logger = Logger::new(log.clone());
        // Readable legacy file: imported and written as our own.
        std::fs::write(&legacy, br#"{"Mode":"Active","AutoConvert":false}"#).unwrap();
        let prefs = load_preferences_from(&logger, &own, Some(&legacy)).unwrap();
        assert_eq!(prefs.mode, CaptureMode::Active);
        assert!(!prefs.auto_convert);
        assert!(own.exists());
        // Damaged legacy file: no error or write, but no automatic work.
        std::fs::remove_file(&own).unwrap();
        std::fs::write(&legacy, b"not json").unwrap();
        let prefs = load_preferences_from(&logger, &own, Some(&legacy)).unwrap();
        assert_eq!(
            prefs,
            Preferences {
                auto_convert: false,
                check_updates: false,
                ..Default::default()
            }
        );
        assert!(!own.exists(), "nothing is imported from a damaged file");
        assert_eq!(std::fs::read(&legacy).unwrap(), b"not json");
        assert!(std::fs::read_to_string(&log)
            .unwrap()
            .contains("Could not import Any2Odd's settings"));
        // A legacy path that does not exist imports nothing and writes nothing.
        std::fs::remove_file(&legacy).unwrap();
        let prefs = load_preferences_from(&logger, &own, Some(&legacy)).unwrap();
        assert_eq!(prefs, Preferences::default());
        assert!(!own.exists());
        // Our own file still gates: a damaged one is the error it always was.
        std::fs::write(&own, b"damaged").unwrap();
        assert!(load_preferences_from(&logger, &own, Some(&legacy)).is_err());
    }

    #[test]
    fn failed_legacy_import_never_enables_automatic_work() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("settings.json");
        let legacy = dir.path().join("legacy.json");
        let logger = Logger::new(dir.path().join("test.log"));
        // A truncated file can still contain the old opt-outs; failing to
        // parse it must not turn desktop capture or network checks back on.
        std::fs::write(
            &legacy,
            br#"{"AutoConvert":false,"CheckUpdates":false,"Mode":"Window","#,
        )
        .unwrap();
        let check = |path: &std::path::Path| {
            let prefs = load_preferences_from(&logger, &own, Some(path)).unwrap();
            assert!(
                !prefs.auto_convert,
                "failed import enabled desktop conversion"
            );
            assert!(!prefs.check_updates, "failed import enabled update checks");
            assert!(!own.exists());
        };
        check(&legacy);
        // Some OSes report a path below a regular file as an inspection
        // error; others report it as absent. Exercise the error when present.
        let blocked = legacy.join("settings.json");
        if blocked.try_exists().is_err() {
            check(&blocked);
        }
        // An existing directory cannot be read as a settings file.
        std::fs::remove_file(&legacy).unwrap();
        std::fs::create_dir(&legacy).unwrap();
        check(&legacy);
        // A valid current file remains authoritative, including opt-ins.
        let mut saved = Preferences::default();
        saved.save_to(&own).unwrap();
        assert_eq!(
            load_preferences_from(&logger, &own, Some(&legacy)).unwrap(),
            saved
        );
    }

    #[test]
    fn unreadable_settings_cannot_be_replaced_without_a_backup() {
        let _guard = SETTINGS_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let _restore = RestoreDataDir(std::env::var_os(paths::DATA_DIR_ENV));
        std::env::set_var(paths::DATA_DIR_ENV, dir.path());
        let path = dir.path().join("settings.json");
        std::fs::create_dir(&path).unwrap();
        let mut core = Core::new(Logger::new(dir.path().join("test.log")), None, false);
        core.apply();
        assert!(core.settings_load_error.is_some());
        assert!(!core.prefs.auto_convert);
        assert!(!core.wanted());
        assert!(path.is_dir());
    }

    #[test]
    fn failed_save_blocks_start_apply_and_restart() {
        let _guard = SETTINGS_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        // A directory at settings.json reliably refuses replacement on both OSes.
        let settings = dir.path().join("settings.json");
        std::fs::create_dir(&settings).unwrap();
        // Restored by the guard even when an assertion below fails, so a
        // failure cannot point later tests at a deleted directory.
        let _restore = RestoreDataDir(std::env::var_os(paths::DATA_DIR_ENV));
        std::env::set_var(paths::DATA_DIR_ENV, dir.path());
        let mut core = isolated(dir.path());
        core.preview = false;
        core.prefs.mode = CaptureMode::Window;
        core.selected_window = Some(42);
        for action in [Core::start_conversion, Core::apply, Core::restart] {
            action(&mut core);
            assert!(!core.wanted());
            assert!(core.operation.is_none());
            assert_eq!(core.generation, 0);
            assert!(core.status.starts_with("Could not save preferences:"));
        }
    }

    #[test]
    fn failed_menu_save_keeps_the_existing_worker_running() {
        let _guard = SETTINGS_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let _restore = RestoreDataDir(std::env::var_os(paths::DATA_DIR_ENV));
        std::env::set_var(paths::DATA_DIR_ENV, dir.path());
        // Refuse every settings write without depending on OS permissions.
        std::fs::create_dir(dir.path().join("settings.json")).unwrap();
        for command in [
            MenuCommand::KeepOverlayOnTop(false),
            MenuCommand::SideBySide,
            MenuCommand::AiMode,
            MenuCommand::AlwaysConvertDesktop,
        ] {
            let mut core = isolated(dir.path());
            core.preview = false;
            core.prefs.mode = CaptureMode::Window;
            core.prefs.side_by_side = true;
            core.supervisor.start_requested();
            core.worker = Some(Worker::fake());
            let pid = core.worker.as_ref().unwrap().pid();

            core.menu(command);

            assert!(
                core.wanted(),
                "{command:?}: conversion intent was cancelled"
            );
            assert_eq!(core.generation, 0, "{command:?}: stop was requested");
            assert!(
                core.operation.is_none(),
                "{command:?}: worker control task started"
            );
            assert_eq!(core.worker.as_ref().map(Worker::pid), Some(pid));
            assert!(core.status.starts_with("Could not save preferences:"));
            core.take_shutdown()();
        }
    }

    #[test]
    fn a_build_without_conversion_writes_no_settings_it_did_not_change() {
        let _guard = SETTINGS_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let _restore = RestoreDataDir(std::env::var_os(paths::DATA_DIR_ENV));
        std::env::set_var(paths::DATA_DIR_ENV, dir.path());
        let settings = dir.path().join("settings.json");
        let defaults = Preferences::default();
        // Windows: nothing is taken as saved, the first save writes.
        assert_eq!(settings_taken_as_saved_on(true, &defaults, false), None);
        // Elsewhere what was loaded is, unless the file could not be read.
        assert_eq!(
            settings_taken_as_saved_on(false, &defaults, false),
            Some(defaults.clone())
        );
        assert_eq!(settings_taken_as_saved_on(false, &defaults, true), None);

        // A first start and a quit, as the program does them.
        let mut core = Core::new(Logger::new(dir.path().join("test.log")), None, false);
        core.quit();
        assert_eq!(
            settings.exists(),
            cfg!(windows),
            "settings.json after a start and a quit that changed nothing"
        );
        // A file from an earlier version is read and left as it is.
        let earlier = br#"{"Mode":"Active","AutoConvert":false,"Depth":1.5}"#;
        std::fs::write(&settings, earlier).unwrap();
        let mut core = Core::new(Logger::new(dir.path().join("test.log")), None, false);
        assert_eq!(core.prefs.depth, 1.5);
        if !cfg!(windows) {
            core.quit();
            assert_eq!(std::fs::read(&settings).unwrap(), earlier);
        }
        // A change is still written everywhere.
        let mut core = Core::new(Logger::new(dir.path().join("test.log")), None, false);
        core.prefs.depth = 1.25;
        assert!(core.save_preferences());
        assert_eq!(Preferences::load_from(&settings).unwrap().depth, 1.25);
    }

    #[test]
    fn unchanged_preferences_are_written_once_and_a_failed_save_is_retried() {
        let _guard = SETTINGS_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let _restore = RestoreDataDir(std::env::var_os(paths::DATA_DIR_ENV));
        std::env::set_var(paths::DATA_DIR_ENV, dir.path());
        let settings = dir.path().join("settings.json");
        let mut core = isolated(dir.path());
        core.preview = false;

        // The first save of a session always writes, even defaults.
        assert!(core.save_preferences());
        let first = std::fs::read(&settings).unwrap();
        // Removing the file shows whether a later call wrote it again.
        std::fs::remove_file(&settings).unwrap();
        assert!(core.save_preferences());
        assert!(core.save_preferences());
        assert!(!settings.exists(), "unchanged preferences were rewritten");

        // A change is written, including one only the supervisor holds.
        core.prefs.depth = 1.25;
        assert!(core.save_preferences());
        assert_eq!(Preferences::load_from(&settings).unwrap().depth, 1.25);
        core.supervisor.recover = false;
        assert!(core.save_preferences());
        assert!(!Preferences::load_from(&settings).unwrap().recover);

        // An out-of-range value is saved, and compared, in its clamped form.
        core.prefs.depth = 99.0;
        assert!(core.save_preferences());
        std::fs::remove_file(&settings).unwrap();
        core.prefs.depth = 99.0;
        assert!(core.save_preferences());
        assert!(!settings.exists(), "the clamped value was already saved");

        // A failed save stays failed for as long as the write fails, and
        // the same preferences are written once it can succeed.
        std::fs::create_dir(&settings).unwrap();
        core.prefs.side_by_side = true;
        for _ in 0..2 {
            assert!(!core.save_preferences());
            assert!(core.status.starts_with("Could not save preferences:"));
        }
        std::fs::remove_dir(&settings).unwrap();
        assert!(core.save_preferences());
        assert!(Preferences::load_from(&settings).unwrap().side_by_side);
        assert_ne!(std::fs::read(&settings).unwrap(), first);
    }

    #[test]
    fn a_wake_up_ends_the_poll_wait_early_and_is_never_lost() {
        let wake = Arc::new(PollWake::new());
        // Nothing pending: the wait runs out.
        assert!(!wake.wait(Duration::from_millis(20)));
        // Signalled while nobody waits (the poller is busy): the next wait
        // returns at once, and only once.
        wake.notify();
        wake.notify();
        let started = Instant::now();
        assert!(wake.wait(Duration::from_secs(30)));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!wake.wait(Duration::from_millis(20)));
        // Signalled from another thread during the wait.
        let waker = {
            let wake = wake.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                wake.notify();
            })
        };
        let started = Instant::now();
        assert!(wake.wait(Duration::from_secs(30)));
        assert!(started.elapsed() < Duration::from_secs(10));
        waker.join().unwrap();
    }

    #[test]
    fn forwarded_events_come_out_once_in_order() {
        let queue = Forwarded::new();
        assert!(queue.take().is_empty());
        queue.push(1);
        queue.push(2);
        assert_eq!(queue.take(), vec![1, 2]);
        assert!(queue.take().is_empty());
        queue.push(3);
        assert_eq!(queue.take(), vec![3]);
    }

    fn isolated(dir: &std::path::Path) -> Core {
        Core {
            prefs: Preferences::default(),
            ui: UiSettings::default(),
            status: "Ready".into(),
            status_sticky: false,
            worker_state: None,
            held_status: None,
            settings_load_error: None,
            saved_prefs: None,
            supervisor: Supervisor::new(true),
            worker: None,
            operation: None,
            generation: 0,
            update: UpdateState::Unchecked,
            update_task: None,
            lens_reset: LensReset::Hidden,
            lens_task: None,
            windows: Vec::new(),
            windows_refreshed: false,
            selected_window: None,
            hotkeys_ok: false,
            start_requested: false,
            preview: true,
            screenshot: None,
            screenshot_outcome: None,
            exiting: false,
            requests: Vec::new(),
            logger: Logger::new(dir.join("test.log")),
            events: None,
            controls_hwnd: 0,
        }
    }

    #[test]
    fn pending_operation_does_not_block_poll_and_quit_waits_for_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = isolated(dir.path());
        let (tx, rx) = mpsc::channel();
        core.operation = Some(rx);
        core.poll(Instant::now());
        assert!(core.operation.is_some());
        core.quit();
        core.poll(Instant::now());
        assert!(!core.ready_to_exit());
        assert!(!core.requests.contains(&UiRequest::Quit));
        tx.send(WorkerResult::Stopped(None))
            .unwrap_or_else(|_| panic!("receiver closed"));
        core.poll(Instant::now());
        assert!(core.ready_to_exit());
        assert!(core.requests.contains(&UiRequest::Quit));
    }

    #[test]
    fn cancelled_start_failure_does_not_erase_newer_start_intent() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = isolated(dir.path());
        core.supervisor.start_requested();
        let generation = core.generation;
        let (tx, rx) = mpsc::channel();
        core.operation = Some(rx);
        core.stop_worker(); // Invalidate the old launch, as Apply does.
        tx.send(WorkerResult::Started {
            generation,
            result: Err("cancelled attempt".into()),
        })
        .unwrap_or_else(|_| panic!("receiver closed"));
        core.poll_operation();
        assert!(core.wanted());
        assert_eq!(core.status, "Ready");
        assert!(core.operation.is_none());
    }

    #[test]
    fn turning_off_during_a_failing_start_reports_the_desktop_restored() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = isolated(dir.path());
        core.supervisor.start_requested();
        let generation = core.generation;
        let (tx, rx) = mpsc::channel();
        core.operation = Some(rx);
        core.status = "Starting 3D — checking prerequisites and loading the AI model.".into();
        core.stop_conversion(); // Turn off while the start is still validating.
        assert_eq!(core.status, "Stopping 3D…");
        tx.send(WorkerResult::Started {
            generation,
            result: Err("missing engine".into()),
        })
        .unwrap_or_else(|_| panic!("receiver closed"));
        core.poll_operation();
        assert!(!core.wanted());
        assert!(core.operation.is_none());
        assert_eq!(core.status, "3D is off. Your normal desktop is restored.");
    }

    #[test]
    fn cancelling_recovery_keeps_its_message_when_the_relaunch_settles() {
        use any2odyssey_core::supervisor::RECOVERY_DELAY;
        const CANCELLED: &str = "Automatic recovery cancelled. Turn on 3D to restart manually.";
        let dir = tempfile::tempdir().unwrap();
        for relaunch_succeeds in [true, false] {
            let mut core = isolated(dir.path());
            core.supervisor.start_requested();
            let now = Instant::now();
            // The worker dies, recovery queues a retry, the retry fires and
            // its launch is validating when the user unchecks recovery.
            core.status = core.supervisor.worker_exited(1, None, now);
            assert!(core.supervisor.retry_pending());
            assert_eq!(
                core.supervisor.tick_without_worker(now + RECOVERY_DELAY),
                Action::StartWorker
            );
            let generation = core.generation;
            let (tx, rx) = mpsc::channel();
            core.operation = Some(rx);
            core.status = "Starting 3D — checking prerequisites and loading the AI model.".into();
            core.recover_changed(false);
            assert!(!core.wanted());
            assert_eq!(core.status, CANCELLED);
            let result = if relaunch_succeeds {
                Ok(Worker::fake())
            } else {
                Err("missing engine".to_owned())
            };
            tx.send(WorkerResult::Started { generation, result })
                .unwrap_or_else(|_| panic!("receiver closed"));
            // A launched worker is stopped on arrival; wait for that stop to
            // report in so both settling messages have had their chance.
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                core.poll(Instant::now());
                if core.operation.is_none() || Instant::now() > deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(core.operation.is_none(), "the stop never reported in");
            assert!(core.worker.is_none());
            assert!(!core.wanted());
            assert_eq!(core.status, CANCELLED, "relaunch ok: {relaunch_succeeds}");
            // The next deliberate action speaks for itself again.
            core.start_conversion();
            assert!(!core.status_sticky);
            assert_ne!(core.status, CANCELLED);
        }
    }

    #[test]
    fn an_unchanged_worker_state_does_not_erase_an_action_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = isolated(dir.path());
        let t0 = Instant::now();
        let tick = |n: u32| t0 + POLL_INTERVAL * n;
        let active = || "3D active".to_owned();
        core.status = "Starting 3D".into();
        core.show_worker_state(active(), tick(0));
        assert_eq!(
            core.status, "3D active",
            "news from the worker shows at once"
        );
        core.show_worker_state(active(), tick(1));
        assert!(core.held_status.is_none());

        // A checkbox save fails while 3D is active.
        let failed = "Could not save preferences: disk full";
        core.status = failed.into();
        let hold_ticks = (ACTION_STATUS_HOLD.as_millis() / POLL_INTERVAL.as_millis()) as u32;
        for n in 2..2 + hold_ticks {
            core.show_worker_state(active(), tick(n));
            assert_eq!(core.status, failed, "erased after {n} ticks");
        }
        core.show_worker_state(active(), tick(2 + hold_ticks));
        assert_eq!(core.status, "3D active", "the worker's state returns");

        // A second message during a hold gets a full hold of its own.
        core.status = failed.into();
        core.show_worker_state(active(), tick(100));
        core.status = "Preferences saved.".into();
        core.show_worker_state(active(), tick(100 + hold_ticks - 1));
        core.show_worker_state(active(), tick(100 + hold_ticks));
        assert_eq!(core.status, "Preferences saved.");

        // A changed worker state is never held back.
        core.show_worker_state("Desktop capture error: lost".into(), tick(101 + hold_ticks));
        assert_eq!(core.status, "Desktop capture error: lost");
        assert!(core.held_status.is_none());
    }

    #[test]
    fn current_start_failure_clears_intent_and_reports_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = isolated(dir.path());
        core.supervisor.start_requested();
        let (tx, rx) = mpsc::channel();
        core.operation = Some(rx);
        tx.send(WorkerResult::Started {
            generation: core.generation,
            result: Err("missing engine".into()),
        })
        .unwrap_or_else(|_| panic!("receiver closed"));
        core.poll_operation();
        assert!(!core.wanted());
        assert!(core.status.contains("missing engine"));
    }
    #[test]
    fn unchanged_polls_do_not_redraw_but_status_commands_and_quit_do() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = isolated(dir.path());
        let previous = UiState::capture(&core);
        for _ in 0..10 {
            core.poll(Instant::now());
            assert!(!previous.needs_repaint(&core));
        }
        core.status = "3D active".into();
        assert!(previous.needs_repaint(&core));
        let previous = UiState::capture(&core);
        core.prefs.side_by_side = true;
        assert!(previous.needs_repaint(&core));
        let previous = UiState::capture(&core);
        core.requests.push(UiRequest::ShowControls);
        assert!(previous.needs_repaint(&core));
        core.requests.clear();
        core.quit();
        assert!(previous.needs_repaint(&core));
    }

    #[test]
    fn show_requests_are_dropped_during_a_deferred_quit() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = isolated(dir.path());
        core.menu(MenuCommand::ShowControls);
        assert_eq!(core.requests, vec![UiRequest::ShowControls]);
        // These requests arrived before Quit but have not reached a frame.
        core.request(UiRequest::ShowHelp);
        core.request(UiRequest::ShowAbout);
        core.request(UiRequest::ToggleTheme);
        core.quit();
        for command in [
            MenuCommand::ShowControls,
            MenuCommand::Help,
            MenuCommand::About,
            MenuCommand::CheckUpdates,
        ] {
            core.menu(command);
        }
        core.request(UiRequest::ShowControls); // the hotkey and tray path
        assert!(
            !core.requests.iter().any(|r| matches!(
                r,
                UiRequest::ShowControls | UiRequest::ShowHelp | UiRequest::ShowAbout
            )),
            "{:?}",
            core.requests
        );
        core.request(UiRequest::ToggleTheme);
        assert!(core.requests.contains(&UiRequest::ToggleTheme));
        core.poll(Instant::now());
        assert!(core.requests.contains(&UiRequest::Quit));
    }

    #[test]
    fn nothing_starts_or_is_wanted_again_during_a_deferred_quit() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = isolated(dir.path());
        core.supervisor.start_requested();
        // A stop is still in flight when the requests arrive.
        let (_tx, rx) = mpsc::channel();
        core.operation = Some(rx);
        core.quit();
        assert!(!core.wanted());
        let status = core.status.clone();
        core.toggle(); // the button, the hotkey, --toggle
        core.start_conversion();
        core.restart();
        core.menu(MenuCommand::AlwaysConvertDesktop);
        core.menu(MenuCommand::Restart);
        assert!(!core.wanted(), "a start was accepted while quitting");
        assert_eq!(core.status, status);
        assert!(core.exiting);
    }

    #[test]
    fn refreshing_sources_never_selects_an_unrequested_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = isolated(dir.path());
        let choices = |handles: &[isize]| {
            handles
                .iter()
                .map(|&handle| WindowChoice {
                    handle,
                    title: format!("Window {handle}"),
                })
                .collect()
        };
        core.set_windows(choices(&[10, 20]));
        assert_eq!(core.selected_window, None, "startup requires a choice");
        core.selected_window = Some(20);
        core.set_windows(choices(&[30, 20, 10]));
        assert_eq!(core.selected_window, Some(20), "retain a valid choice");
        // The startup scan completes after Refresh and lacks the newly selected window.
        core.seed_windows(choices(&[10]));
        assert_eq!(core.windows.len(), 3);
        assert_eq!(core.selected_window, Some(20));
        core.set_windows(choices(&[30, 10]));
        assert_eq!(core.selected_window, None, "do not substitute another app");
        core.set_windows(choices(&[20, 30, 10]));
        assert_eq!(core.selected_window, None, "do not revive a cleared choice");
    }

    #[test]
    fn update_results_arrive_through_poll_and_record_the_check_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = isolated(dir.path());
        core.check_updates();
        assert_eq!(core.update, UpdateState::Unchecked, "previews never check");
        let release = update::parse_latest_release(r#"{"tag_name":"v99.0.0"}"#).unwrap();
        let (tx, rx) = mpsc::channel();
        core.update_task = Some(rx);
        core.update = UpdateState::Checking;
        tx.send(Ok(Comparison::Available(release.clone()))).unwrap();
        let previous = UiState::capture(&core);
        core.poll(Instant::now());
        assert_eq!(core.update, UpdateState::Available(release));
        assert!(core.ui.last_update_check.is_some());
        assert!(core.update_task.is_none());
        assert!(previous.needs_repaint(&core), "a new result wakes the UI");

        let (tx, rx) = mpsc::channel::<Result<Comparison, String>>();
        core.update_task = Some(rx);
        core.ui.last_update_check = None;
        drop(tx);
        core.poll(Instant::now());
        assert!(matches!(core.update, UpdateState::Failed(_)));
        assert_eq!(core.ui.last_update_check, None, "failures do not count");
    }
}

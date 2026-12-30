//! The renderer worker process: `Any2OdysseyWorker.exe --worker <event> <parentPid> <sourceHwnd> <preferencesJson>`.
//! It validates prerequisites, loads Samsung's engine, owns the capture
//! surface and the overlay controller, and reports status through
//! `worker-status.json` until the parent signals its stop event, exits, or
//! the engine closes.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use any2odyssey_core::engine::{
    start_wait, StartWait, ENGINE_CORE_HINT, ENGINE_LOADING_STATUS, ENGINE_LOAD_TIMEOUT_SECS,
    ENGINE_READY_TIMEOUT_SECS, ENGINE_SLOW_LOAD_SECS,
};
use any2odyssey_core::frame_wake::DispatchDeadline;
use any2odyssey_core::ipc;
use any2odyssey_core::lens_link;
use any2odyssey_core::log::Logger;
use any2odyssey_core::paths;
use any2odyssey_core::prefs::{CaptureMode, Preferences};
use any2odyssey_core::status::{exit_code, WorkerStatus};
use windows::Win32::Foundation::{HWND, LPARAM, WAIT_EVENT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, TerminateProcess, WaitForMultipleObjects, INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DisableProcessWindowsGhosting, DispatchMessageW, GetMessageW, PostThreadMessageW,
    TranslateMessage, MSG, WM_TIMER,
};

use crate::engine::{self, EngineLibrary};
use crate::ipc::{Event, InstanceGuard};
use crate::mirror::{
    self, Mirror, TIMER_OVERLAY, TIMER_POLL, TIMER_UPDATE, WM_FRAME_ARRIVED, WM_STOP_WAKE,
};
use crate::overlay::OverlayController;
use crate::pace::{self, Change, Counts, EnginePace, Governor, GpuPriority, Sharing, Why};
use crate::processes::{current_pid, ParentWatch};
use crate::source_notice::SourceNotice;
use crate::start_notice::StartNotice;
use crate::win;

/// How long the controls wait for a signalled worker before killing it
/// (`Worker::stop` in the app crate). The in-process watchdog uses the same
/// grace: past it the controls would have killed us if they were still there,
/// so a worker alive after it was either orphaned or is stuck.
const WATCHDOG_GRACE: Duration = Duration::from_secs(7);

/// WM_QUIT ended the loop without any of its own stop paths having run.
const UNREQUESTED_QUIT_LOG: &str =
    "The message loop ended without a stop request; stopping the engine.";
const UNREQUESTED_QUIT_STATUS: &str =
    "Conversion stopped: the message loop ended without a stop request.";

/// The engine invoked its `closed` callback without being asked: the case
/// recovery exists for, so it exits with the renderer error code rather than
/// as a clean stop.
const ENGINE_CLOSED_LOG: &str = "The engine closed itself; stopping. See the conversion log.";
const ENGINE_CLOSED_STATUS: &str =
    "Conversion stopped: the engine closed itself. See conversion log.";

fn report(state: &str) {
    let _ = any2odyssey_core::fsutil::write_json_atomic(
        &paths::worker_status_file(),
        &WorkerStatus::now(state, current_pid()),
    );
}

/// End this process now, without `ExitProcess`: that runs every DLL's detach
/// under the loader lock, which the vendor engine and its CUDA/ONNX/LeiaSR
/// dependencies can block for good (see the two callers' comments). The
/// kernel destroys the overlay window and releases the renderer mutex with
/// the process either way.
fn terminate_self(code: i32) {
    // SAFETY: terminating our own process with a plain exit code.
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), code as u32) };
}

/// Longest panic message copied into the log line. A message is normally one
/// sentence; one that carries a dumped buffer must not turn into a megabyte
/// log line written from inside the panic hook.
const PANIC_MESSAGE_LIMIT: usize = 400;

/// The `companion.log` line and the status-file state for a panic in the
/// worker. The status stays short and names only the place: it ends up on the
/// controls' status line; the message itself is in the log.
fn panic_report(
    message: Option<&str>,
    location: Option<(&str, u32)>,
    thread_id: u32,
) -> (String, String) {
    let place = match location {
        Some((file, line)) => format!("{file}:{line}"),
        None => "an unknown location".to_owned(),
    };
    let message = message.map(str::trim).filter(|m| !m.is_empty());
    let message = match message {
        Some(m) if m.len() > PANIC_MESSAGE_LIMIT => {
            let mut end = PANIC_MESSAGE_LIMIT;
            while !m.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}…", &m[..end])
        }
        Some(m) => m.to_owned(),
        None => "no message".to_owned(),
    };
    (
        format!("Renderer panicked at {place} (thread {thread_id}): {message}. Ending the worker."),
        format!("Renderer error: internal fault at {place}. See companion.log."),
    )
}

/// A panic must not unwind out of the worker. The release profile unwinds, so
/// a panic on the message-loop thread would run the runtime's `ExitProcess`,
/// the loader-lock detach path the clean exit avoids, with the watchdog not
/// necessarily armed: a blocked detach leaves a frozen topmost click-through
/// overlay and the renderer mutex held. A panic on any other thread (the
/// watchdog, a capture callback) would end only that thread and leave the
/// loop running without it. Either way: say what happened where the controls
/// and the user will look, then end the process the way a clean stop does.
///
/// The hook runs on the panicking thread before any unwinding. It takes no
/// lock of ours: `Logger` opens, appends and closes on every call, and the
/// status file is published by rename, so a panic raised while another
/// thread is logging cannot deadlock here.
fn install_panic_hook(logger: Arc<Logger>) {
    static PANICKED: AtomicBool = AtomicBool::new(false);
    std::panic::set_hook(Box::new(move |info| {
        if PANICKED.swap(true, Ordering::AcqRel) {
            // Another thread is already reporting its panic. Give it time to
            // finish writing, then make sure the process ends regardless.
            std::thread::sleep(Duration::from_secs(2));
            terminate_self(exit_code::RENDERER_ERROR);
            std::process::abort();
        }
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
        let location = info.location().map(|l| (l.file(), l.line()));
        // SAFETY: no preconditions.
        let thread_id = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
        let (line, status) = panic_report(message, location, thread_id);
        logger.log(&line);
        report(&status);
        terminate_self(exit_code::RENDERER_ERROR);
        // Not reached unless TerminateProcess failed; abort also skips the
        // DLL detach calls.
        std::process::abort();
    }));
}

/// Backstop for a message loop that cannot reach its own stop checks: an
/// engine `Stop` that never returns, a wndproc blocked inside the engine, or
/// a loop starved in some way the deadlines do not cover. The loop normally
/// notices the stop event or a dead parent within a poll interval and exits
/// on its own; this thread only acts when `finished` is still clear a full
/// grace period after either handle was signalled, so a slow but progressing
/// shutdown under the grace is never cut short. Without it, a click-through
/// topmost overlay would stay on screen with nothing left to remove it.
///
/// It is also what makes a stop prompt: the moment either handle is
/// signalled it posts [`WM_STOP_WAKE`] to `loop_thread`, so a loop blocked in
/// `GetMessageW` runs its stop checks at once instead of at its next
/// half-second poll. The post is a courtesy on top of that poll, never a
/// replacement: a thread without a message queue yet, or a nested message
/// pump that swallows the message, only costs the old delay.
fn spawn_watchdog(
    parent: ParentWatch,
    stop: Event,
    finished: Arc<AtomicBool>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    loop_thread: u32,
) {
    let thread_log = log.clone();
    let spawned = std::thread::Builder::new()
        .name("watchdog".into())
        .spawn(move || {
            let handles = [parent.handle(), stop.handle()];
            // SAFETY: the handles are owned by this closure for its whole life
            // and carry SYNCHRONIZE access. The stop event is manual-reset, so
            // satisfying this wait does not consume the signal the message
            // loop polls for.
            let woken = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if woken != WAIT_OBJECT_0 && woken != WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
                // WAIT_FAILED: nothing to wait on; the loop's own polls stay
                // in charge, but say so, or a dead backstop leaves no trace.
                thread_log("Watchdog: wait failed; the message loop's own checks remain the only stop path.");
                return;
            }
            // SAFETY: posting a thread message has no memory-safety
            // preconditions; a thread id that is stale or has no queue makes
            // the call fail, which is ignored.
            let _ = unsafe { PostThreadMessageW(loop_thread, WM_STOP_WAKE, WPARAM(0), LPARAM(0)) };
            // The wait reports the lowest signalled index, so controls that
            // asked for a stop and then quit would read as "went away". Ask
            // the event itself: a requested stop is the more specific cause.
            let reason = engine::stop_cause(
                stop.is_signaled(),
                engine::STOP_SELF_INITIATED.load(Ordering::Acquire),
            );
            std::thread::sleep(WATCHDOG_GRACE);
            if finished.load(Ordering::Acquire) {
                return;
            }
            thread_log(&format!(
                "Watchdog: the message loop did not stop within {} s after {reason}; exiting.",
                WATCHDOG_GRACE.as_secs()
            ));
            // Not `std::process::exit`: ExitProcess runs every DLL's detach
            // under the loader lock, and the thread we are rescuing may be
            // blocked inside the engine holding exactly what its DllMain
            // needs. TerminateProcess skips all of that; the kernel destroys
            // the overlay window with the process either way.
            terminate_self(exit_code::RENDERER_ERROR);
        });
    if let Err(e) = spawned {
        log(&format!("Watchdog thread not started: {e}"));
    }
}

pub fn run(event_name: &str, parent_pid: u32, source_hwnd: isize, prefs: Preferences) -> i32 {
    let logger = Arc::new(Logger::default_location());
    install_panic_hook(logger.clone());
    let log: Arc<dyn Fn(&str) + Send + Sync> = {
        let l = logger.clone();
        Arc::new(move |m: &str| l.log(m))
    };
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    // Samsung's engine shows its output window and then loads its model on
    // that window's thread, which answers nothing until it is done: three
    // seconds as a rule, a minute and a half after a graphics driver update.
    // Windows counts a window like that as a program that stopped responding
    // after five seconds: a click on it puts a "not responding" stand-in in
    // its place, and closing that ends this process in the middle of the load
    // (exit code 0xCFFFFFFF, an Application Hang in the event log). The
    // window is neither stuck nor the user's to close: the controls stop this
    // worker, and its watchdog ends it when they cannot. Before any window
    // exists, for the whole process.
    // SAFETY: no preconditions.
    unsafe { DisableProcessWindowsGhosting() };
    // A non-zero source is the window the controls selected for Window/Active
    // capture; 0 legitimately means "the whole desktop". Validate the non-zero
    // case here so a stale or forged handle fails with a clear message instead
    // of surfacing deep inside the mirror path.
    if source_hwnd != 0 && !win::is_window(HWND(source_hwnd as *mut _)) {
        log("Renderer error: the source window is not valid.");
        report("Renderer error: the source window is not valid.");
        return exit_code::PREREQUISITES_FAILED;
    }
    // Set once `run_inner` has returned on any path: only then have the loop,
    // the engine's Stop and the surface teardown all completed. The watchdog
    // stands down so the final log and status lines below are written and
    // the real exit code, not its generic one, reaches the controls.
    let finished = Arc::new(AtomicBool::new(false));
    let result = run_inner(
        event_name,
        parent_pid,
        source_hwnd,
        &prefs,
        log.clone(),
        finished.clone(),
    );
    finished.store(true, Ordering::Release);
    let code = match result {
        Ok(ready) => {
            log("Renderer stopped cleanly.");
            if ready {
                exit_code::READY_AND_STOPPED_CLEANLY
            } else {
                exit_code::NEVER_BECAME_READY
            }
        }
        Err(Exit { code, message }) => {
            if let Some(m) = message {
                log(&m);
                report(&m);
            }
            code
        }
    };
    // End the process here rather than returning into `std::process::exit`.
    // ExitProcess would run DLL_PROCESS_DETACH for the vendor engine and its
    // CUDA/ONNX/LeiaSR dependencies under the loader lock, after killing the
    // engine's remaining threads mid-flight, with the watchdog already stood
    // down: a detach that blocks would leave an invisible process holding the
    // renderer mutex, so every later start reports "another renderer is
    // running". Nothing is lost by skipping it: stdio is null, the status
    // file and log lines above are complete, and the engine is never
    // FreeLibrary'd anyway.
    terminate_self(code);
    code
}

struct Exit {
    code: i32,
    message: Option<String>,
}

/// The sharing of the GPU between the engine and the program shown (see
/// [`pace`]), as the worker's poll drives it.
struct GpuSharing {
    governor: Governor,
    /// The time one frame of a paced engine lasts.
    period: Duration,
    /// The hook could not be set: the engine is left alone for this run.
    failed: bool,
    began: Instant,
    /// The engine's counts at the end of the last stretch judged.
    last: Option<(Instant, Counts)>,
    foreground: isize,
    focus_changed: bool,
    /// Lines written about focus changes, which can be many.
    focus_lines: u32,
}

/// The engine's frames are counted from this long after it is ready.
const SHARING_GRACE: Duration = Duration::from_secs(3);
/// The shortest stretch the engine's frame rate is read over.
const SHARING_STRETCH: Duration = Duration::from_millis(450);

impl GpuSharing {
    fn new(refresh_hz: Option<f64>, sharing: Sharing) -> Option<GpuSharing> {
        let period = pace::period(refresh_hz?);
        Some(GpuSharing {
            governor: Governor::new(period, sharing)?,
            period,
            failed: false,
            began: Instant::now(),
            last: None,
            foreground: 0,
            focus_changed: false,
            focus_lines: 0,
        })
    }

    /// Called at every poll once the engine's output is attached;
    /// `ready_for` is how long the engine has been showing 3D.
    fn poll(
        &mut self,
        ready_for: Option<Duration>,
        engine_pace: &RefCell<Option<EnginePace>>,
        output: HWND,
        log: &dyn Fn(&str),
    ) {
        // Not while the engine loads its model: its thread takes no
        // messages then, and its first frames come slowly.
        if self.failed || ready_for.is_none_or(|time| time < SHARING_GRACE) {
            return;
        }
        let mut engine_pace = engine_pace.borrow_mut();
        let Some(pace) = engine_pace.as_ref() else {
            match EnginePace::start(output) {
                Ok(pace) => *engine_pace = Some(pace),
                Err(e) => {
                    self.failed = true;
                    log(&format!(
                        "The engine's frames cannot be counted ({e}); the GPU is not shared with the program shown."
                    ));
                }
            }
            return;
        };
        let foreground = win::foreground().0 as isize;
        self.focus_changed |= std::mem::replace(&mut self.foreground, foreground) != foreground;
        let now = Instant::now();
        let counts = pace.counts();
        let Some((then, before)) = self.last else {
            self.last = Some((now, counts));
            self.focus_changed = false;
            return;
        };
        let stretch = now.duration_since(then);
        if stretch < SHARING_STRETCH {
            return;
        }
        self.last = Some((now, counts));
        let change = self.governor.window(pace::Window {
            now: now.duration_since(self.began).as_secs_f64(),
            seconds: stretch.as_secs_f64(),
            frames: counts.frames - before.frames,
            waited: counts.waited.saturating_sub(before.waited).as_secs_f64(),
            focus_changed: std::mem::take(&mut self.focus_changed),
        });
        match change {
            None => {}
            Some(Change::Share { rate }) => {
                // The pace first: the priority is for a paced engine only.
                pace.hold(Some(self.period));
                match pace::set_gpu_priority(GpuPriority::Realtime) {
                    Ok(()) => {
                        if self.focus_lines <= FOCUS_LINES {
                            log(&format!(
                                "Sharing the GPU with the program shown: the engine was getting {rate:.0} frames a second, and now draws one per {:.2} ms, ahead of other programs.",
                                self.period.as_secs_f64() * 1000.0
                            ));
                        }
                    }
                    Err(e) => {
                        pace.hold(None);
                        self.governor.give_up();
                        log(&format!(
                            "The GPU is not shared with the program shown: Windows refused the scheduling priority ({e})."
                        ));
                    }
                }
            }
            Some(Change::Free(why)) => {
                // The priority first: an engine that is not paced must not
                // have it.
                let _ = pace::set_gpu_priority(GpuPriority::Normal);
                pace.hold(None);
                match why {
                    Why::FocusChanged => {
                        self.focus_lines += 1;
                        if self.focus_lines <= FOCUS_LINES {
                            log(&format!(
                                "Another window is in front: the engine draws at its own rate again until it is seen starved{}.",
                                if self.focus_lines == FOCUS_LINES {
                                    " (said for the last time in this run, as is the sharing that follows)"
                                } else {
                                    ""
                                }
                            ));
                        }
                    }
                    Why::TooHeavy { busy } => log(&format!(
                        "The GPU is no longer shared with the program shown: the engine needs {:.0}% of the time between two frames, which leaves too little for other programs if it goes first.",
                        busy * 100.0
                    )),
                    Why::Stalled => log(
                        "The GPU is no longer shared with the program shown: the engine stopped taking its window messages.",
                    ),
                }
            }
        }
    }
}

/// Focus changes written to the log per run.
const FOCUS_LINES: u32 = 5;

fn fail(code: i32, message: impl Into<String>) -> Exit {
    Exit {
        code,
        message: Some(message.into()),
    }
}

fn run_inner(
    event_name: &str,
    parent_pid: u32,
    source_hwnd: isize,
    prefs: &Preferences,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    finished: Arc<AtomicBool>,
) -> Result<bool, Exit> {
    let Some(_guard) = InstanceGuard::acquire(ipc::RENDERER_MUTEX)
        .map_err(|e| fail(exit_code::RENDERER_ERROR, format!("Renderer error: {e}")))?
    else {
        report("Another companion renderer is running.");
        log("Another companion renderer is running; this one exits.");
        return Err(Exit {
            code: exit_code::ALREADY_RUNNING,
            message: None,
        });
    };
    if let Err(e) = engine::validate() {
        log(&format!("Prerequisite check failed: {e}"));
        // The controls asked the same a moment ago and were not told of the
        // lens board: Samsung's service has failed at it once more since.
        // Under the code the controls show their reset button for, with
        // the words the timeout below uses (the advice follows the code).
        let lens_board = matches!(e, any2odyssey_core::engine::EngineError::LensBoardUnreached);
        let code = if lens_board {
            report(&format!("{}.", lens_link::UNREACHED_STATUS));
            exit_code::LENS_BOARD_UNREACHED
        } else {
            report(&e.to_string());
            exit_code::PREREQUISITES_FAILED
        };
        return Err(Exit {
            code,
            message: None,
        });
    }
    let stop_event = Event::open(event_name).map_err(|e| {
        fail(
            exit_code::RENDERER_ERROR,
            format!("Renderer error: stop event: {e}"),
        )
    })?;
    let restore_event =
        Event::open(&format!("{event_name}{}", ipc::RESTORE_SUFFIX)).map_err(|e| {
            fail(
                exit_code::RENDERER_ERROR,
                format!("Renderer error: restore event: {e}"),
            )
        })?;
    // Hold the parent open for the whole run: a held handle pins the process
    // object, so a recycled PID can never be mistaken for a living parent.
    let parent = ParentWatch::open(parent_pid).ok_or_else(|| {
        fail(
            exit_code::RENDERER_ERROR,
            "Renderer error: the controls process is not running.",
        )
    })?;
    // A toggle that was undone, or a parent that quit, while prerequisites
    // ran: nothing is on screen yet, so leave without touching Samsung's
    // settings file or loading the engine and its dependency tree, which
    // takes seconds the controls' 7-second stop clock is already counting.
    let stopped_early = || stop_event.is_signaled() || !parent.is_alive();
    if stopped_early() {
        log("Stop requested during the prerequisite checks; the engine was not loaded.");
        return Ok(false);
    }
    // The engine reads depth/pop-out and output flags from Samsung's file.
    // Do not load or start it with stale values after a failed Apply.
    any2odyssey_core::overlay_settings::update_file(
        &paths::samsung_overlay_settings_file(),
        &paths::overlay_backup_file(),
        prefs.side_by_side,
        prefs.depth,
        prefs.popout,
    )
    .map_err(|e| {
        fail(
            exit_code::RENDERER_ERROR,
            format!("Could not update Samsung overlay settings; conversion was not started: {e}"),
        )
    })?;
    // Duplicates, so the watchdog's wait never touches a handle this function
    // is about to close. A missing backstop is logged, not fatal: the loop's
    // own checks still cover every ordinary stop.
    // SAFETY: no preconditions. This thread runs the message loop below.
    let loop_thread = unsafe { GetCurrentThreadId() };
    match (parent.try_clone(), stop_event.try_clone()) {
        (Ok(parent), Ok(stop)) => spawn_watchdog(parent, stop, finished, log.clone(), loop_thread),
        (Err(e), _) | (_, Err(e)) => log(&format!("Watchdog not started: {e}")),
    }
    let library = EngineLibrary::load()
        .map_err(|e| fail(exit_code::RENDERER_ERROR, format!("Renderer error: {e}")))?;
    let (screen, device_name, _) = win::primary_monitor().ok_or_else(|| {
        fail(
            exit_code::RENDERER_ERROR,
            "Renderer error: no primary monitor",
        )
    })?;
    // Loading the engine can take seconds; a stop that arrived meanwhile must
    // not create the capture.
    if stopped_early() {
        log("Stop requested before the capture was created; the engine was not started.");
        return Ok(false);
    }
    let mut surface = Mirror::new(
        prefs,
        parent_pid,
        HWND(source_hwnd as *mut _),
        screen,
        &device_name,
        log.clone(),
    )
    .map_err(|e| fail(exit_code::RENDERER_ERROR, format!("Renderer error: {e}")))?;
    if let Some(border) = surface.capture().and_then(|c| c.border.take()) {
        let _ = any2odyssey_core::fsutil::write_json_atomic(
            &paths::capture_border_status_file(),
            &border.status(current_pid()),
        );
    }
    let overlay_log = log.clone();
    let mut overlay = OverlayController::new(
        parent_pid,
        prefs.keep_overlay_on_top,
        prefs.mode == CaptureMode::Desktop,
        Box::new(move |m| overlay_log(m)),
    );

    report("Starting conversion");
    surface.show(overlay.capture_safe()).map_err(|e| {
        fail(
            exit_code::RENDERER_ERROR,
            format!("Desktop capture error: {e}"),
        )
    })?;
    let begun = Instant::now();
    let mut readiness = any2odyssey_core::log_readiness::LogReadiness::snapshot(
        &paths::samsung_conversion_log_file(),
        any2odyssey_core::engine::ENGINE_READY_MARKER,
    )
    .map_err(|e| {
        fail(
            exit_code::RENDERER_ERROR,
            format!("Cannot snapshot conversion log: {e}"),
        )
    })?;
    // Building the capture can take seconds (the capture-border broker waits
    // up to 10 s); a stop that arrived meanwhile must not start the model.
    if stopped_early() {
        log("Stop requested before the engine started; leaving without it.");
        return Ok(false);
    }
    library.start(surface.hwnd(), prefs.side_by_side, ENGINE_CORE_HINT);
    let mut started = true;
    let hwnd = surface.hwnd();
    // The hook on the engine's thread through which the GPU is shared with
    // the program shown (see `pace`), set once the engine's output is
    // attached. The shutdown closure takes it off before the engine is
    // stopped.
    let engine_pace: RefCell<Option<EnginePace>> = RefCell::new(None);
    let mut gpu_sharing = GpuSharing::new(
        crate::capture::wgc::plausible_refresh(crate::display_color::refresh_rate(&device_name)),
        Sharing::from_environment(),
    );
    let mut ready_at: Option<Instant> = None;
    // Set once the engine's output has answered: its model is loaded and it
    // draws. Until then the engine is in the middle of its load.
    let engine_running = Cell::new(false);
    // The engine's Stop is for an engine that runs. No release has called it
    // during a load: the loop used to wait for the engine's thread for the
    // whole of it, and a stop requested meanwhile ended with the controls
    // killing the worker seven seconds later. Ending the process is what
    // happened then and is what happens now, at once: nothing of the engine
    // is on the screen yet but its black window, which goes with the process.
    let stop_engine = |started: &mut bool| {
        if !std::mem::replace(started, false) {
            return;
        }
        if engine_running.get() {
            library.stop(&stop_event);
        } else {
            log("The engine was still loading its model; ending the worker without the engine's Stop.");
        }
    };
    // An idle loop is woken only by these timers; without them the stop event
    // and the parent's liveness would go unevaluated between frames.
    if !mirror::set_timer(hwnd, TIMER_POLL, Mirror::poll_interval().as_millis() as u32)
        || !mirror::set_timer(hwnd, TIMER_OVERLAY, 100)
    {
        stop_engine(&mut started);
        return Err(fail(
            exit_code::RENDERER_ERROR,
            "Renderer error: could not start the poll timer",
        ));
    }

    let mut ready = false;
    // When the engine's output first answered, and whether a load longer
    // than any ordinary one has been announced.
    let mut answered_at: Option<Instant> = None;
    let mut slow_load_told = false;
    // The note on the Odyssey during such a load.
    let start_notice = StartNotice::default();
    // Shared, not captured by unique borrow, so the loop can read them while
    // the shutdown closure is alive. `failure` holds the exit code of the
    // first error that stopped the loop; later errors are already ignored.
    let closing = Cell::new(false);
    let failure: Cell<Option<i32>> = Cell::new(None);
    let shutdown = |surface: &mut Mirror, started: &mut bool, code: Option<i32>| {
        if closing.replace(true) {
            return;
        }
        failure.set(code);
        mirror::kill_timer(hwnd, TIMER_POLL);
        mirror::kill_timer(hwnd, TIMER_OVERLAY);
        mirror::kill_timer(hwnd, TIMER_UPDATE);
        start_notice.close();
        // The hook comes off before the engine's thread ends, and the
        // priority before the hook: whatever goes wrong from here on, the
        // engine is not ahead of every other program without a pace.
        if let Some(pace) = engine_pace.borrow_mut().take() {
            let _ = pace::set_gpu_priority(GpuPriority::Normal);
            drop(pace);
        }
        stop_engine(started);
        surface.close();
    };

    let mut overlay_deadline = DispatchDeadline::new(Instant::now(), Duration::from_millis(100));
    let mut poll_deadline = DispatchDeadline::new(Instant::now(), Mirror::poll_interval());
    // Window modes only: the status line while there is no source to show.
    let mut source_notice = SourceNotice::default();
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if closing.get() {
            // The stop reason is already in worker-status.json and the
            // surface is destroyed. Only pump the engine's own windows until
            // WM_QUIT; a late overlay or capture error must not overwrite it.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            continue;
        }
        // Timers wake an idle loop; deadlines also run between posted frames
        // so sustained capture cannot starve stop, liveness or overlay checks.
        // The watchdog's wake-up runs the same checks without waiting for
        // the deadline: it means a stop was requested or the controls ended.
        let now = Instant::now();
        let stop_wake = msg.hwnd.0.is_null() && msg.message == WM_STOP_WAKE;
        if poll_deadline.due(now) || stop_wake {
            // Three triggers end the loop here; only the first is a clean,
            // requested stop. Name each in the log so companion.log tells a
            // user stop from the engine giving up or the controls vanishing.
            if stop_event.is_signaled() {
                log("Stop requested; stopping the engine.");
                shutdown(&mut surface, &mut started, None);
                continue;
            }
            if !parent.is_alive() {
                // Nobody is left to read the code, but the log and status
                // file should not call an orphaned stop clean.
                log("The controls process ended; stopping the engine.");
                report("Conversion stopped: the controls process ended.");
                shutdown(&mut surface, &mut started, Some(exit_code::RENDERER_ERROR));
                continue;
            }
            if engine::ENGINE_CLOSED.load(Ordering::Acquire) {
                log(ENGINE_CLOSED_LOG);
                report(ENGINE_CLOSED_STATUS);
                shutdown(&mut surface, &mut started, Some(exit_code::RENDERER_ERROR));
                continue;
            }
            if !ready
                && overlay.attached()
                && readiness.poll_or_report(|e| {
                    log(&format!(
                        "Cannot read Samsung's conversion log: {e}. Readiness cannot be detected until it can be read."
                    ))
                })
            {
                ready = true;
                // `ready` in the status file, not the wording of the state,
                // tells the controls that this start or recovery succeeded.
                let state = format!(
                    "3D active — click-through overlay; {}",
                    if prefs.keep_overlay_on_top {
                        "stays above apps"
                    } else {
                        "Ctrl+Alt+F8 restores it"
                    }
                );
                let _ = any2odyssey_core::fsutil::write_json_atomic(
                    &paths::worker_status_file(),
                    &WorkerStatus::ready_now(state, current_pid()),
                );
                // A window mode that started without a source has its notice
                // up; "3D active" over a surface showing nothing would hide it.
                source_notice.status_written();
            }
            if ready && ready_at.is_none() {
                ready_at = Some(Instant::now());
            }
            if let (Some(sharing), Some(output)) = (gpu_sharing.as_mut(), overlay.output()) {
                sharing.poll(ready_at.map(|at| at.elapsed()), &engine_pace, output, &*log);
            }
            if !ready
                && answered_at.is_none()
                && !slow_load_told
                && begun.elapsed() >= Duration::from_secs(ENGINE_SLOW_LOAD_SECS)
            {
                // The Odyssey shows the engine's black window and nothing
                // else until the model is loaded. Say what is going on where
                // the user looks: on that screen and in the status line.
                slow_load_told = true;
                log(&format!(
                    "The engine is still loading its model after {ENGINE_SLOW_LOAD_SECS} s. After a graphics driver update its GPU kernels are compiled again, which can take a minute or two; waiting up to {ENGINE_LOAD_TIMEOUT_SECS} s."
                ));
                report(ENGINE_LOADING_STATUS);
                source_notice.status_written();
                if let Err(e) = start_notice.show(screen) {
                    log(&format!(
                        "Could not show the note about the long start: {e}"
                    ));
                }
            }
            let waited = if ready {
                StartWait::Waiting
            } else {
                start_wait(begun.elapsed(), answered_at.map(|at| at.elapsed()))
            };
            if waited != StartWait::Waiting {
                // Same code a pre-ready stop produced before; the supervisor
                // treats those exits alike, only the log line distinguishes
                // them. A lens board Samsung's service cannot reach has a
                // code of its own: the next start would end the same way.
                let mut code = exit_code::NEVER_BECAME_READY;
                if waited == StartWait::LoadTimedOut {
                    report("The 3D engine did not finish loading. See conversion log.");
                    log(&format!(
                        "The engine did not load its model within {ENGINE_LOAD_TIMEOUT_SECS} s; ending the worker."
                    ));
                } else if lens_link::read_installed() == lens_link::Link::Unreached {
                    // It was not so, or not yet said twice, when the
                    // prerequisites were checked.
                    code = exit_code::LENS_BOARD_UNREACHED;
                    report(&format!("{}.", lens_link::UNREACHED_STATUS));
                    log(&format!(
                        "Conversion did not initialize within {ENGINE_READY_TIMEOUT_SECS} s of the engine's output answering, and Samsung's 3D service says in its own log that it cannot reach the Odyssey's lens board (\"Unable to reach display\" under {}); stopping the engine. The board's USB port has to be switched off and on: Reset 3D lens connection in the controls, or the monitor's power.",
                        lens_link::SERVICE_LOG_DIR
                    ));
                } else {
                    report("Conversion did not initialize. See conversion log.");
                    log(&format!(
                        "Conversion did not initialize within {ENGINE_READY_TIMEOUT_SECS} s of the engine's output answering; stopping the engine."
                    ));
                }
                shutdown(&mut surface, &mut started, Some(code));
                continue;
            }
        }
        if overlay_deadline.due(now) {
            // The engine may close between two polls; re-showing its window
            // now would race its own teardown.
            if engine::ENGINE_CLOSED.load(Ordering::Acquire) {
                log(ENGINE_CLOSED_LOG);
                report(ENGINE_CLOSED_STATUS);
                shutdown(&mut surface, &mut started, Some(exit_code::RENDERER_ERROR));
                continue;
            }
            let ticked = overlay.tick(restore_event.is_signaled());
            // Before the error is looked at: a tick that fails once the
            // engine's thread has answered (styles its window did not take,
            // an output that cannot be kept out of the capture) ends an
            // engine that runs, and that is ended with its Stop. Only a
            // tick that succeeded said so, and such a failure at the first
            // answer was logged as a model still loading.
            if overlay.answered() {
                engine_running.set(true);
            }
            if let Err(e) = ticked {
                log(&format!("Overlay error: {e}"));
                report(&e);
                shutdown(&mut surface, &mut started, Some(exit_code::RENDERER_ERROR));
                continue;
            }
            if answered_at.is_none() && overlay.attached() {
                // The model is loaded and the engine draws: from here its
                // Stop is the way to end it, and the ready limit counts.
                // The note goes before the desktop is captured.
                answered_at = Some(Instant::now());
                engine_running.set(true);
                start_notice.close();
                if slow_load_told {
                    log(&format!(
                        "The engine's output answered {} s after its start.",
                        begun.elapsed().as_secs()
                    ));
                }
            }
        }
        if msg.hwnd == hwnd && msg.message == WM_TIMER {
            if msg.wParam.0 == TIMER_UPDATE {
                let result = surface.tick(overlay.capture_safe());
                if let Err(e) = result {
                    log(&format!("Desktop capture failed: {e}"));
                    report(&format!("Desktop capture error: {e}"));
                    shutdown(&mut surface, &mut started, Some(exit_code::RENDERER_ERROR));
                } else if let Some(shown) = surface.take_source_change() {
                    source_notice.source_changed(shown);
                }
            }
            continue;
        }
        if msg.hwnd == hwnd && msg.message == WM_FRAME_ARRIVED {
            if let Err(e) = surface.frame_arrived(overlay.capture_safe()) {
                log(&format!("Desktop capture failed: {e}"));
                report(&format!("Desktop capture error: {e}"));
                shutdown(&mut surface, &mut started, Some(exit_code::RENDERER_ERROR));
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    if !closing.get() {
        // WM_QUIT reached the loop although nothing here asked for it: the
        // capture surface was destroyed from outside, or code running on this
        // thread posted a quit. Not a clean stop, and the status file still
        // says whatever the last poll wrote; name it before the engine's Stop,
        // which the watchdog may have to cut short.
        log(UNREQUESTED_QUIT_LOG);
        report(UNREQUESTED_QUIT_STATUS);
        stop_engine(&mut started);
        return Err(Exit {
            code: exit_code::RENDERER_ERROR,
            message: None,
        });
    }
    if let Some(code) = failure.get() {
        // The reason is already in worker-status.json and the log; a message
        // here would overwrite it with something less specific.
        return Err(Exit {
            code,
            message: None,
        });
    }
    Ok(ready)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_is_reported_with_its_place_and_a_bounded_message() {
        let (line, status) = panic_report(
            Some("index out of bounds"),
            Some(("crates/windows/src/mirror.rs", 318)),
            4242,
        );
        assert_eq!(
            line,
            "Renderer panicked at crates/windows/src/mirror.rs:318 (thread 4242): index out of bounds. Ending the worker."
        );
        // The controls quote the status after "Last renderer status:"; the
        // prefix is the one every other renderer failure uses.
        assert_eq!(
            status,
            "Renderer error: internal fault at crates/windows/src/mirror.rs:318. See companion.log."
        );
        // A payload that is neither &str nor String, and no location.
        let (line, status) = panic_report(None, None, 1);
        assert!(line.contains("an unknown location") && line.contains("no message"));
        assert!(status.starts_with("Renderer error: internal fault at an unknown location"));
        assert!(panic_report(Some("  \n"), None, 1).0.contains("no message"));
    }

    #[test]
    fn the_watchdog_wakes_the_message_loop_as_soon_as_a_stop_is_signalled() {
        use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_NOREMOVE, PM_REMOVE};

        // A name of its own, never the real instance's objects.
        let name = format!(
            "Local\\Any2Odyssey-wake-test-{}",
            crate::ipc::new_session_id()
        );
        let stop = Event::create(&name, true).unwrap();
        let parent = ParentWatch::open(current_pid()).expect("own process opens");
        // Already "finished": the watchdog under test must only wake the
        // loop and then stand down, never terminate the test process.
        let finished = Arc::new(AtomicBool::new(true));
        let mut msg = MSG::default();
        // Give this thread its message queue before anything is posted.
        let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
        let loop_thread = unsafe { GetCurrentThreadId() };
        spawn_watchdog(
            parent,
            stop.try_clone().unwrap(),
            finished,
            Arc::new(|_: &str| {}),
            loop_thread,
        );
        // Nothing is posted while neither handle is signalled.
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !unsafe { PeekMessageW(&mut msg, None, WM_STOP_WAKE, WM_STOP_WAKE, PM_REMOVE) }
                .as_bool()
        );
        stop.set().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut woken = false;
        while !woken && Instant::now() < deadline {
            woken = unsafe { PeekMessageW(&mut msg, None, WM_STOP_WAKE, WM_STOP_WAKE, PM_REMOVE) }
                .as_bool();
            if !woken {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(woken, "no wake-up was posted after the stop event");
        assert!(msg.hwnd.0.is_null() && msg.message == WM_STOP_WAKE);
    }

    #[test]
    fn a_long_panic_message_is_cut_on_a_character_boundary() {
        // 'é' is two bytes, so the limit falls inside a character for one
        // of these two lengths.
        for lead in ["", "x"] {
            let long = format!("{lead}{}", "é".repeat(PANIC_MESSAGE_LIMIT));
            let (line, status) = panic_report(Some(&long), Some(("a.rs", 1)), 1);
            assert!(line.contains('…'), "{line}");
            assert!(
                line.len() < PANIC_MESSAGE_LIMIT + 120,
                "log line not bounded: {} bytes",
                line.len()
            );
            assert!(!status.contains('é'), "the status carries no message");
        }
        let exact = "y".repeat(PANIC_MESSAGE_LIMIT);
        assert!(!panic_report(Some(&exact), None, 1).0.contains('…'));
    }
}

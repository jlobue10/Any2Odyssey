//! Keeps Samsung's renderer window (created inside our worker process)
//! click-through, non-activating, hidden from Alt+Tab, excluded from desktop
//! capture and, optionally, topmost — without ever stealing keyboard focus.

use std::time::{Duration, Instant};

use any2odyssey_core::ipc;
use windows::Win32::Foundation::HWND;

use crate::processes::current_pid;
use crate::taskbar;
use crate::win::{
    self, desired_overlay_ex_style, INPUT_SAFE_EX_STYLES, WS_EX_APPWINDOW_BIT, WS_EX_TOPMOST_BIT,
};

/// With Keep 3D above apps (the default) every foreground change raises the
/// output. One log line each would fill `companion.log`, which is only moved
/// aside when a process starts, with every Alt+Tab and click on another window; these raises are
/// summarised at most this often. A requested restore is always logged.
const RAISE_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// How long one tick waits for the engine's thread to answer before the
/// output is made click-through. The engine shows its output window first
/// and loads its model after, on that window's thread, which answers nothing
/// until the model is loaded: three seconds as a rule, a minute and a half
/// when the GPU kernels have to be compiled again after a graphics driver
/// update. Every call that changes the window waits for that thread, so the
/// first of them held the worker's loop for the whole load: no stop request
/// was seen, no status written, and the ready limit ran out unnoticed and
/// ended the engine the moment it was up.
const ANSWER_WAIT: Duration = Duration::from_millis(20);

pub struct OverlayController {
    worker_pid: u32,
    parent_pid: u32,
    keep_on_top: bool,
    exclude_from_capture: bool,
    output: Option<HWND>,
    previous_focus: HWND,
    last_raise: Option<Instant>,
    /// When a foreground-change raise was last logged, and how many have
    /// happened since.
    raise_logged: Option<Instant>,
    raises_unlogged: u32,
    verify_taskbar_at: Option<Instant>,
    /// When the order of the desktop's windows was last looked at.
    order_checked: Option<Instant>,
    /// A requested restore that has not been carried out yet. The request
    /// arrives once (an auto-reset event), possibly before Samsung's output
    /// window exists.
    restore_pending: bool,
    configured: bool,
    /// The engine's thread has answered once: its model is loaded and it
    /// draws, whatever became of the window's styles afterwards.
    answered: bool,
    pub log: Box<dyn Fn(&str)>,
}

impl OverlayController {
    pub fn new(
        parent_pid: u32,
        keep_on_top: bool,
        exclude_from_capture: bool,
        log: Box<dyn Fn(&str)>,
    ) -> OverlayController {
        OverlayController {
            worker_pid: current_pid(),
            parent_pid,
            keep_on_top,
            exclude_from_capture,
            output: None,
            previous_focus: HWND::default(),
            last_raise: None,
            raise_logged: None,
            raises_unlogged: 0,
            verify_taskbar_at: None,
            order_checked: None,
            restore_pending: false,
            configured: false,
            answered: false,
            log,
        }
    }

    /// The engine's output is there, its thread has answered and the window
    /// has its input-safe styles: the model is loaded and the engine draws.
    pub fn attached(&self) -> bool {
        self.configured && self.output.is_some_and(win::is_window)
    }

    /// The engine's output window, once it is attached.
    pub fn output(&self) -> Option<HWND> {
        self.output.filter(|_| self.attached())
    }

    /// The engine's thread has answered at some tick: the engine has loaded
    /// its model and runs. True from then on, also where that tick or a
    /// later one failed (styles the window did not take, an output that
    /// could not be kept out of the capture), so that the engine is then
    /// ended with its Stop.
    pub fn answered(&self) -> bool {
        self.answered
    }

    /// Desktop capture may run only once the output is excluded from capture;
    /// otherwise the converted image would be captured again (feedback).
    pub fn capture_safe(&self) -> bool {
        self.attached() && self.output.is_some_and(win::is_capture_excluded)
    }

    fn find_output(&self) -> Option<HWND> {
        let mut found = None;
        win::enum_windows(|h| {
            if found.is_none()
                && win::process_id(h) == self.worker_pid
                && win::class_name(h) == ipc::ENGINE_OUTPUT_CLASS
                // Not `win::title`: that would send a message to the engine's
                // window thread and wait while it is busy loading the model.
                && ipc::is_output_title(&win::stored_title(h))
            {
                found = Some(h);
            }
        });
        found
    }

    /// Called every 100 ms. `restore` forces the output back on top. The
    /// caller reads it from an auto-reset event, so it is true for one tick
    /// only, and it is kept here until a raise has been carried out: a
    /// request made while the engine was still starting, before its output
    /// window existed, was dropped at the early return below.
    pub fn tick(&mut self, restore: bool) -> Result<(), String> {
        self.restore_pending |= restore;
        let restore = self.restore_pending;
        if !self.output.is_some_and(win::is_window) {
            self.output = None;
            self.configured = false;
            self.output = self.find_output();
            let Some(_) = self.output else { return Ok(()) };
        }
        let output = self.output.expect("set above");
        // Not before the engine's thread answers: see `ANSWER_WAIT`. Once
        // it does it is in its drawing loop and answers between two frames.
        if !self.configured && !win::answers(output, ANSWER_WAIT) {
            return Ok(());
        }
        self.answered = true;
        let old = win::ex_style(output);
        let next = desired_overlay_ex_style(old);
        let changed = old != next;
        if changed {
            win::set_ex_style(output, next);
            // Win32 applies a GWL_EXSTYLE change only once SetWindowPos has
            // been told the frame changed; this must not depend on whether
            // the keep-on-top raise below runs. The styles are verified
            // afterwards, so a refused notification needs no handling here.
            let _ = win::set_window_pos(
                output,
                None,
                None,
                win::SWP_NOSIZE_NOMOVE_NOACTIVATE | win::SWP_NOZORDER | win::SWP_FRAMECHANGED,
            );
        }
        if !self.configured || changed {
            let _ = win::set_title(output, ipc::OUTPUT_WINDOW_TITLE);
            // Alpha 255 keeps the image intact. LAYERED + TRANSPARENT passes
            // real mouse input to other processes.
            win::set_layer_alpha(output, 255)
                .map_err(|e| format!("Could not make the 3D output click-through: {e}"))?;
            let actual = win::ex_style(output);
            if actual & INPUT_SAFE_EX_STYLES != INPUT_SAFE_EX_STYLES
                || actual & WS_EX_APPWINDOW_BIT != 0
            {
                return Err("The 3D output did not accept its input-safe styles.".into());
            }
            (self.log)(&format!("Renderer overlay configured: click-through, no activation, hidden from Alt+Tab; HWND {:?}", output.0));
            // Cosmetic: a missing or restarting shell must not stop conversion.
            // The input-safety checks above remain fatal.
            match taskbar::remove_renderer_tab(output) {
                Ok(()) => (self.log)(
                    "Removed native renderer taskbar entry so Windows auto-hide can resume.",
                ),
                Err(e) => (self.log)(&format!(
                    "Could not remove the renderer taskbar entry (retrying once): {e}"
                )),
            }
            // Shell registration is asynchronous; verify once more shortly.
            self.verify_taskbar_at = Some(Instant::now() + Duration::from_secs(2));
            self.configured = true;
        }
        if self.exclude_from_capture && !self.capture_safe() {
            let ok = win::set_capture_excluded(output).is_ok() && self.capture_safe();
            if !ok {
                return Err("Windows could not exclude the 3D output from desktop capture; conversion stopped to prevent image feedback.".into());
            }
            (self.log)("3D output excluded from desktop capture to prevent feedback.");
        }
        if self
            .verify_taskbar_at
            .is_some_and(|at| Instant::now() >= at)
        {
            let _ = taskbar::remove_renderer_tab(output);
            self.verify_taskbar_at = None;
        }
        let focus = win::foreground();
        let focus_changed = focus != self.previous_focus;
        self.previous_focus = focus;
        if !restore && !self.keep_on_top {
            return Ok(());
        }
        let hidden = win::is_iconic(output) || !win::is_visible(output);
        // The output itself is not as it has to be: raised whatever is
        // above it.
        let displaced = changed || hidden || old & WS_EX_TOPMOST_BIT == 0;
        let order_due = self
            .order_checked
            .is_none_or(|t| t.elapsed() >= ORDER_CHECK);
        if !(restore || displaced || focus_changed || order_due) {
            return Ok(());
        }
        // Looking the windows up sends nothing to any of them.
        let order = self.order(output);
        self.order_checked = Some(Instant::now());
        let raise_due = self
            .last_raise
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
        // The output used to be raised once a second whatever was above it,
        // and with a window of the controls on the screen that raise was
        // sent, not posted. The controls always have such a window (the one
        // their event loop keeps, 16 pixels wide), so it was sent every
        // time: the capture thread waited for the engine's thread to take
        // the request apart, three to six of its frames, and no frame
        // reached the engine meanwhile (90 to 190 ms out of every 1.2 s,
        // measured with a game on the screen). Now the output is raised
        // when something is above it that it has to be above, at most once
        // a second, and every request is posted.
        if should_raise(restore, displaced, order.covered, focus_changed, raise_due) {
            if hidden {
                win::show_window_async(output, win::SW_SHOWNOACTIVATE);
            }
            let flags =
                win::SWP_NOSIZE_NOMOVE_NOACTIVATE | win::SWP_SHOWWINDOW | win::SWP_ASYNCWINDOWPOS;
            win::set_window_pos(output, Some(win::hwnd_topmost()), None, flags)
                .map_err(|e| format!("Could not restore the 3D overlay: {e}"))?;
            // The controls stay reachable above the output, without being
            // activated. They belong to another process, and two posted
            // requests are carried out by two threads in either order:
            // where the controls end up below the output, the next look at
            // the order (the next tick) raises them alone.
            self.raise_controls(&order.controls);
            self.order_checked = None;
            self.last_raise = Some(Instant::now());
            self.restore_pending = false;
            if restore {
                (self.log)(&format!(
                    "Restored 3D overlay without activation; foreground HWND {:?}",
                    focus.0
                ));
            } else if focus_changed {
                self.raises_unlogged = self.raises_unlogged.saturating_add(1);
                if self
                    .raise_logged
                    .is_none_or(|t| t.elapsed() >= RAISE_LOG_INTERVAL)
                {
                    (self.log)(&format!(
                        "Raised 3D overlay without activation after a foreground change ({} since the last such line); foreground HWND {:?}",
                        self.raises_unlogged, focus.0
                    ));
                    self.raise_logged = Some(Instant::now());
                    self.raises_unlogged = 0;
                }
            }
        } else if !order.controls_below.is_empty() {
            // Only the controls are out of place: the output is not touched.
            self.raise_controls(&order.controls_below);
        }
        Ok(())
    }

    /// Post a raise to each of the controls' windows, without activating it.
    fn raise_controls(&self, controls: &[HWND]) {
        for &h in controls {
            let _ = win::set_window_pos(
                h,
                Some(win::hwnd_topmost()),
                None,
                win::SWP_NOSIZE_NOMOVE_NOACTIVATE | win::SWP_ASYNCWINDOWPOS,
            );
        }
    }

    /// Where the output stands among the windows on the desktop.
    fn order(&self, output: HWND) -> Order {
        let area = win::window_rect(output);
        let mut placed = Vec::new();
        let mut below = false;
        win::enum_windows(|h| {
            if h == output {
                below = true;
                placed.push((Placed::Output, h));
                return;
            }
            if !win::is_visible(h) || win::is_iconic(h) {
                return;
            }
            let pid = win::process_id(h);
            if pid == self.parent_pid {
                placed.push((Placed::Controls, h));
            } else if !below
                && pid != self.worker_pid
                && area.is_some_and(|area| {
                    win::window_rect(h).is_some_and(|r| !r.is_empty() && r.intersects(&area))
                })
                && !win::is_cloaked(h)
            {
                placed.push((Placed::Covering, h));
            }
        });
        read_order(&placed)
    }
}

/// How long one look at the order of the desktop's windows stands. The look
/// lists every top-level window, which is too much for every tick and cheap
/// four times a second.
const ORDER_CHECK: Duration = Duration::from_millis(250);

/// What a window on the desktop is to the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placed {
    /// The engine's output itself.
    Output,
    /// A window of the controls that is on the screen.
    Controls,
    /// Another program's window that is on the screen, not cloaked, and
    /// shares pixels with the output.
    Covering,
}

/// The order of the windows as far as the output is concerned.
#[derive(Debug, Default, PartialEq, Eq)]
struct Order {
    /// Another program's window is above the output and over its area.
    covered: bool,
    /// Every window of the controls that is on the screen.
    controls: Vec<HWND>,
    /// Those of them that are below the output.
    controls_below: Vec<HWND>,
}

/// Read `placed`, the windows that matter from the top of the Z order down.
fn read_order(placed: &[(Placed, HWND)]) -> Order {
    let mut order = Order::default();
    let mut below = false;
    for &(what, window) in placed {
        match what {
            Placed::Output => below = true,
            Placed::Controls => {
                order.controls.push(window);
                if below {
                    order.controls_below.push(window);
                }
            }
            Placed::Covering => order.covered |= !below,
        }
    }
    order
}

/// Whether the output is raised at this tick.
///
/// A requested restore and an output that is not as it has to be (`displaced`:
/// its styles were just set, it is hidden or minimized, or it lost its
/// topmost style) are raised at once. Otherwise it is raised only where
/// another program's window is above it: at once when the foreground window
/// just changed, which is when such a window comes up, and at most once a
/// second (`raise_due`) while one stays there, for a window that Windows
/// keeps above every other.
fn should_raise(
    restore: bool,
    displaced: bool,
    covered: bool,
    focus_changed: bool,
    raise_due: bool,
) -> bool {
    restore || displaced || (covered && (focus_changed || raise_due))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW,
        WS_POPUP,
    };

    fn window(id: usize) -> HWND {
        HWND(id as *mut _)
    }

    #[test]
    fn the_output_is_covered_only_by_a_window_above_it() {
        // Nothing but the output and the controls above it, as while a game
        // is played with the controls in the tray: no raise.
        let quiet = read_order(&[(Placed::Controls, window(1)), (Placed::Output, window(2))]);
        assert!(!quiet.covered);
        assert_eq!(quiet.controls, [window(1)]);
        assert!(quiet.controls_below.is_empty());

        // Another program's window above the output covers it; one below
        // does not (the survey leaves those out, but the reading must not
        // depend on that).
        let covered = read_order(&[
            (Placed::Covering, window(3)),
            (Placed::Controls, window(1)),
            (Placed::Output, window(2)),
        ]);
        assert!(covered.covered);
        let below = read_order(&[(Placed::Output, window(2)), (Placed::Covering, window(3))]);
        assert!(!below.covered);

        // The controls below the output are named, each of them, and those
        // above it are not.
        let sunk = read_order(&[
            (Placed::Controls, window(1)),
            (Placed::Output, window(2)),
            (Placed::Controls, window(4)),
            (Placed::Controls, window(5)),
        ]);
        assert!(!sunk.covered);
        assert_eq!(sunk.controls, [window(1), window(4), window(5)]);
        assert_eq!(sunk.controls_below, [window(4), window(5)]);

        assert_eq!(read_order(&[]), Order::default());
    }

    #[test]
    fn an_output_with_nothing_above_it_is_left_alone() {
        // (restore, displaced, covered, focus changed, a second since the last raise)
        // The steady state of a game being played: every tick, for hours.
        assert!(!should_raise(false, false, false, false, true));
        // A foreground change with nothing above the output: the game's own
        // windows trading the foreground among themselves.
        assert!(!should_raise(false, false, false, true, true));
        // Something came up above it with the foreground change: at once.
        assert!(should_raise(false, false, true, true, false));
        // Something stays above it: once a second, not every tick.
        assert!(should_raise(false, false, true, false, true));
        assert!(!should_raise(false, false, true, false, false));
        // A requested restore and an output out of its place: always.
        assert!(should_raise(true, false, false, false, false));
        assert!(should_raise(false, true, false, false, false));
    }

    /// Run `test` on a thread whose windows are on a desktop of their own,
    /// which is never shown: the raise under test shows its window, topmost,
    /// and that belongs on nobody's screen. Where Windows gives no such
    /// desktop the test runs on the one it was started on.
    ///
    /// `tag` keeps the tests apart: a desktop is opened by name, and two
    /// tests on one desktop would find each other's stand-in window.
    fn on_a_desktop_of_its_own(tag: &str, test: impl FnOnce() + Send) {
        use std::ptr::null;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn CreateDesktopW(
                name: *const u16,
                device: *const u16,
                mode: *const std::ffi::c_void,
                flags: u32,
                access: u32,
                security: *const std::ffi::c_void,
            ) -> isize;
            fn SetThreadDesktop(desktop: isize) -> i32;
            fn CloseDesktop(desktop: isize) -> i32;
        }
        const GENERIC_ALL: u32 = 0x1000_0000;
        let name = win::wide(&format!("Any2Odyssey-overlay-test-{tag}-{}", current_pid()));
        // SAFETY: a NUL-terminated name that outlives the call; the other
        // pointers are optional and absent.
        let desktop =
            unsafe { CreateDesktopW(name.as_ptr(), null(), null(), 0, GENERIC_ALL, null()) };
        let outcome = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    if desktop != 0 {
                        // SAFETY: a new thread, which has no window yet.
                        let _ = unsafe { SetThreadDesktop(desktop) };
                    }
                    test()
                })
                .join()
        });
        if desktop != 0 {
            // SAFETY: the handle made above; its one thread has ended.
            let _ = unsafe { CloseDesktop(desktop) };
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    unsafe extern "system" fn procedure(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    /// A stand-in for the engine's window, of its class and with its title,
    /// in this process and on the calling thread.
    fn output_window() -> HWND {
        static CLASS: std::sync::Once = std::sync::Once::new();
        let class_name = win::wide(ipc::ENGINE_OUTPUT_CLASS);
        let title = win::wide(ipc::ENGINE_OUTPUT_TITLE);
        CLASS.call_once(|| {
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            assert_ne!(unsafe { RegisterClassW(&class) }, 0);
        });
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap()
    }

    /// Ctrl+Alt+F8 while the engine is still starting. The request is an
    /// auto-reset event, read once; with no output window yet it was dropped
    /// at the early return, under a log line that it had been asked for.
    #[test]
    fn a_restore_asked_for_before_the_output_window_exists_is_carried_out_when_it_comes() {
        on_a_desktop_of_its_own("restore", || {
            let lines: Rc<RefCell<Vec<String>>> = Rc::default();
            let sink = lines.clone();
            // Keep 3D above apps off: nothing but a requested restore raises.
            let mut controller = OverlayController::new(
                0,
                false,
                false,
                Box::new(move |line| sink.borrow_mut().push(line.to_owned())),
            );
            let restores = || {
                lines
                    .borrow()
                    .iter()
                    .filter(|line| line.starts_with("Restored 3D overlay without activation"))
                    .count()
            };
            controller.tick(true).unwrap();
            controller.tick(false).unwrap();
            assert!(!controller.attached() && restores() == 0);

            // The 3D picture comes.
            let window = output_window();

            controller.tick(false).unwrap();
            assert!(controller.attached());
            assert_eq!(restores(), 1, "{:?}", lines.borrow());
            // The request is spent: the next tick does not restore again.
            controller.tick(false).unwrap();
            assert_eq!(restores(), 1, "{:?}", lines.borrow());
            // With the window there a request is carried out at once.
            controller.tick(true).unwrap();
            assert_eq!(restores(), 2, "{:?}", lines.borrow());
            unsafe { DestroyWindow(window) }.unwrap();
        });
    }

    /// The engine's window while the model loads: on the screen, of its
    /// class and with its title, and its thread answers nothing. Making it
    /// click-through waits for that thread, so it was the worker's loop that
    /// stood still for the whole load (92 s after a graphics driver update).
    #[test]
    fn an_output_whose_thread_does_not_answer_is_left_alone_until_it_does() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, PeekMessageW, MSG, PM_REMOVE,
        };
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetThreadDesktop(thread: u32) -> isize;
            fn SetThreadDesktop(desktop: isize) -> i32;
        }
        /// Lets the stand-in's thread go whatever becomes of the test.
        struct Release<'a>(&'a AtomicBool, &'a AtomicBool);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
                self.1.store(true, Ordering::Release);
            }
        }

        on_a_desktop_of_its_own("busy", || {
            // SAFETY: no preconditions; the handle is the calling thread's.
            let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
            let (made, window) = mpsc::channel::<isize>();
            let (loaded, done) = (AtomicBool::new(false), AtomicBool::new(false));
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    // SAFETY: a new thread, which has no window yet.
                    let _ = unsafe { SetThreadDesktop(desktop) };
                    let output = output_window();
                    made.send(output.0 as isize).unwrap();
                    // "Loading the model". Not for ever: code that waits for
                    // this thread must fail the test, not hang it.
                    let began = Instant::now();
                    while !loaded.load(Ordering::Acquire)
                        && began.elapsed() < Duration::from_secs(10)
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    // The drawing loop: messages are answered between frames.
                    let mut msg = MSG::default();
                    while !done.load(Ordering::Acquire) {
                        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                            unsafe { DispatchMessageW(&msg) };
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    unsafe { DestroyWindow(output) }.unwrap();
                });
                let _release = Release(&loaded, &done);
                let output = HWND(window.recv().unwrap() as *mut _);
                let mut controller = OverlayController::new(0, false, false, Box::new(|_| {}));
                let styles = win::ex_style(output);

                let began = Instant::now();
                for _ in 0..5 {
                    controller.tick(false).unwrap();
                }
                assert!(
                    began.elapsed() < Duration::from_secs(2),
                    "five ticks took {:?}: they waited for the busy thread",
                    began.elapsed()
                );
                assert!(!controller.attached() && !controller.answered());
                assert_eq!(win::ex_style(output), styles, "changed before it answered");

                loaded.store(true, Ordering::Release);
                let deadline = Instant::now() + Duration::from_secs(5);
                while !controller.attached() && Instant::now() < deadline {
                    controller.tick(false).unwrap();
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    controller.attached(),
                    "not attached once the thread answered"
                );
                assert!(controller.answered());
                assert_eq!(
                    win::ex_style(output) & INPUT_SAFE_EX_STYLES,
                    INPUT_SAFE_EX_STYLES
                );
            });
        });
    }
}

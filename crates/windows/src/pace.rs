//! Sharing the GPU between Samsung's engine and the program being shown.
//!
//! Left alone, the engine draws a 3D frame as often as the GPU lets it, and
//! a frame costs it most of ten milliseconds of an RTX 5090 at 3840 x 2160.
//! A game on the same card wants all of it too, and Windows serves the
//! program in the foreground first: with a game in front the engine was
//! left 27 uneven frames a second while the game drew 170, two thirds of
//! which nobody saw, since the picture on the screen is the engine's.
//!
//! When that happens the two are made to share, the way a VR compositor
//! shares with a game ([`Governor`] decides when):
//!
//! - **The engine draws at a fixed pace**, one frame per captured frame
//!   ([`period`]), so what it takes from the card is bounded.
//! - **Its work is done first** ([`set_gpu_priority`]), so those frames are
//!   on time whatever the game does, and the game has all the rest. Measured
//!   on the same scene: 60 even 3D frames a second, and 76 of the game's.
//!
//! One without the other is of no use. Ahead of a game in the foreground
//! only the realtime class counts, and an engine in that class that is not
//! paced leaves the game three frames a second and the desktop twenty; a
//! paced engine that waits its turn behind the game is as starved as
//! before. So the priority is only ever given to an engine that is seen to
//! keep its pace with time to spare, and taken back the moment it is not.
//!
//! The pace is kept on the engine's own thread, between two of its frames:
//! the engine takes its window messages once per frame, a `WH_GETMESSAGE`
//! hook on that thread (a thread of this process, so no library is injected
//! anywhere) sees a message of ours each time, and waits there until the
//! frame is due. Nothing of the engine is patched, and nothing depends on
//! the graphics driver: the swap interval of the engine's OpenGL context
//! can be set the same way, and the driver reports it set, but the engine
//! draws on at its own rate.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, GetCurrentProcess, SetEvent, SetWaitableTimer, Sleep,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetWindowThreadProcessId, PostThreadMessageW, RegisterWindowMessageW,
    SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, MSG, PM_REMOVE, WH_GETMESSAGE,
};

/// The message that marks one frame of the engine; 0 while no pace is kept.
static MESSAGE: AtomicU32 = AtomicU32::new(0);
/// The time one frame lasts, in nanoseconds; 0 lets the engine run.
static PERIOD_NS: AtomicU64 = AtomicU64::new(0);
/// When the last frame was let go, on [`now_ns`]'s clock. Written by the
/// engine's thread only.
static RELEASED_NS: AtomicU64 = AtomicU64::new(0);
/// Frames seen since the hook was set, and the time they were held back.
static FRAMES: AtomicU64 = AtomicU64::new(0);
static WAITED_NS: AtomicU64 = AtomicU64::new(0);

/// Two messages of ours taken this close together belong to one of the
/// engine's rounds through its queue, not to two frames.
const SAME_ROUND_NS: u64 = 1_000_000;

/// The longest pace kept: a frame of a fifth of a second is no 3D picture.
const LONGEST: Duration = Duration::from_millis(200);

/// Handles that live as long as the process: the engine's thread may be
/// waiting on one when a pace ends, so they are never closed.
struct Waits {
    /// A high-resolution timer the engine's thread waits on.
    timer: isize,
    /// Set by the engine's thread when it has taken our message: time to
    /// post the next one.
    next: isize,
}

static WAITS: OnceLock<Waits> = OnceLock::new();
static CLOCK: OnceLock<Instant> = OnceLock::new();

fn now_ns() -> u64 {
    CLOCK.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

fn waits() -> Result<&'static Waits, String> {
    if let Some(waits) = WAITS.get() {
        return Ok(waits);
    }
    // CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS. Windows 10
    // 1803 and later; an older one gets the ordinary timer.
    // SAFETY: plain object creation, no names.
    let timer = unsafe { CreateWaitableTimerExW(None, None, 0x2, 0x1F_0003) }
        .or_else(|_| unsafe { CreateWaitableTimerExW(None, None, 0, 0x1F_0003) })
        .map_err(|e| format!("timer not made: {e}"))?;
    let next =
        unsafe { CreateEventW(None, false, false, None) }.map_err(|e| format!("event: {e}"))?;
    Ok(WAITS.get_or_init(|| Waits {
        timer: timer.0 as isize,
        next: next.0 as isize,
    }))
}

/// Runs on the engine's thread, between two of its frames. It must not
/// panic.
unsafe extern "system" fn on_message(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // HC_ACTION, for a message that is taken off the queue: a look at the
    // queue without taking the message would run this twice.
    if code == 0 && wparam.0 == PM_REMOVE.0 as usize && lparam.0 != 0 {
        // SAFETY: for HC_ACTION Windows passes a valid MSG.
        let message = unsafe { &*(lparam.0 as *const MSG) };
        let ours = MESSAGE.load(Ordering::Acquire);
        if ours != 0 && message.hwnd.0.is_null() && message.message == ours {
            frame();
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// One frame of the engine begins: hold it until it is due.
fn frame() {
    let Some(waits) = WAITS.get() else {
        return;
    };
    let now = now_ns();
    let last = RELEASED_NS.load(Ordering::Relaxed);
    let since = now.saturating_sub(last);
    if since >= SAME_ROUND_NS {
        let period = PERIOD_NS.load(Ordering::Relaxed);
        let mut released = now;
        if since < period {
            wait(waits, period - since);
            // Frames are counted from when the last was due, not from when
            // this thread woke, so that a late wake-up does not make every
            // later frame late; a wake-up that is very late starts anew.
            released = last + period;
            let woke = now_ns();
            WAITED_NS.fetch_add(woke.saturating_sub(now), Ordering::Relaxed);
            if woke > released + period / 4 {
                released = woke;
            }
        }
        RELEASED_NS.store(released, Ordering::Relaxed);
        FRAMES.fetch_add(1, Ordering::Relaxed);
    }
    // SAFETY: an event of this process that is never closed.
    let _ = unsafe { SetEvent(HANDLE(waits.next as *mut _)) };
}

fn wait(waits: &Waits, ns: u64) {
    let timer = HANDLE(waits.timer as *mut _);
    let due = -((ns / 100).max(1) as i64);
    let most = (ns / 1_000_000) as u32 + 2;
    // SAFETY: a timer of this process that is never closed; `due` outlives
    // the call.
    unsafe {
        if SetWaitableTimer(timer, &due, 0, None, None, false).is_ok() {
            WaitForSingleObject(timer, most);
        } else {
            Sleep(most);
        }
    }
}

/// What the engine's thread has done since the hook was set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Frames begun.
    pub frames: u64,
    /// The time frames were held back to keep the pace: the engine's spare
    /// time.
    pub waited: Duration,
}

/// The hook on the engine's thread: it counts the engine's frames, and
/// holds them to a pace when one is set.
pub struct EnginePace {
    hook: HHOOK,
    stop: Arc<AtomicBool>,
    poster: Option<JoinHandle<()>>,
}

impl EnginePace {
    /// Hook the thread that owns `output`, the engine's window. The engine
    /// runs on at its own rate until [`EnginePace::hold`].
    pub fn start(output: HWND) -> Result<EnginePace, String> {
        // SAFETY: a plain query; a window that is gone gives thread 0.
        let thread = unsafe { GetWindowThreadProcessId(output, None) };
        if thread == 0 {
            return Err("the engine's window has no thread".into());
        }
        // SAFETY: a constant, NUL-terminated name.
        let message = unsafe { RegisterWindowMessageW(windows::core::w!("Any2OdysseyEnginePace")) };
        if message == 0 {
            return Err(format!(
                "message not registered: {}",
                windows::core::Error::from_thread()
            ));
        }
        let waits = waits()?;
        now_ns();
        FRAMES.store(0, Ordering::Relaxed);
        WAITED_NS.store(0, Ordering::Relaxed);
        set_period(None);
        MESSAGE.store(message, Ordering::Release);
        // SAFETY: the procedure is a function of this program and the thread
        // one of this process, so no module handle is needed.
        let hook = unsafe { SetWindowsHookExW(WH_GETMESSAGE, Some(on_message), None, thread) }
            .map_err(|e| format!("hook not set: {e}"))?;
        // One message of ours waits in the engine's queue at every frame:
        // when the engine's thread has taken one, the next is posted. It
        // cannot be posted from the hook itself, where the engine would
        // take it in the same round through its queue, without end.
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let next = waits.next;
        let poster = std::thread::Builder::new()
            .name("engine pace".into())
            .spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    // SAFETY: posting a thread message carries no pointers;
                    // a thread that has ended makes it fail, no more.
                    let _ = unsafe { PostThreadMessageW(thread, message, WPARAM(0), LPARAM(0)) };
                    // Without an answer for a second (the message was
                    // lost, or the engine is busy) another is sent.
                    unsafe { WaitForSingleObject(HANDLE(next as *mut _), 1000) };
                }
            })
            .map_err(|e| {
                let _ = unsafe { UnhookWindowsHookEx(hook) };
                format!("thread not started: {e}")
            })?;
        Ok(EnginePace {
            hook,
            stop,
            poster: Some(poster),
        })
    }

    pub fn counts(&self) -> Counts {
        Counts {
            frames: FRAMES.load(Ordering::Relaxed),
            waited: Duration::from_nanos(WAITED_NS.load(Ordering::Relaxed)),
        }
    }

    /// Hold each of the engine's frames until `period` after the one
    /// before, from its next frame on; `None` lets it run.
    pub fn hold(&self, period: Option<Duration>) {
        set_period(period);
    }
}

fn set_period(period: Option<Duration>) {
    let ns = period.map_or(0, |p| p.min(LONGEST).as_nanos() as u64);
    PERIOD_NS.store(ns, Ordering::Relaxed);
}

impl Drop for EnginePace {
    fn drop(&mut self) {
        set_period(None);
        MESSAGE.store(0, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        if let Some(waits) = WAITS.get() {
            // SAFETY: an event of this process that is never closed.
            let _ = unsafe { SetEvent(HANDLE(waits.next as *mut _)) };
        }
        if let Some(poster) = self.poster.take() {
            let _ = poster.join();
        }
        // SAFETY: the hook this value set.
        let _ = unsafe { UnhookWindowsHookEx(self.hook) };
    }
}

/// `D3DKMT_SCHEDULINGPRIORITYCLASS`: the order in which Windows hands the
/// GPU to the processes that have work for it.
///
/// Windows serves the program in the foreground ahead of every class but
/// the last: above normal and high change nothing for an engine behind a
/// game. Realtime is the class of compositors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum GpuPriority {
    Normal = 2,
    Realtime = 5,
}

#[link(name = "gdi32", kind = "raw-dylib")]
unsafe extern "system" {
    fn D3DKMTSetProcessSchedulingPriorityClass(process: HANDLE, class: i32) -> i32;
    fn D3DKMTGetProcessSchedulingPriorityClass(process: HANDLE, class: *mut i32) -> i32;
}

/// The GPU scheduling priority class this process has now, as Windows'
/// number for it (2 is normal, 5 realtime).
pub fn gpu_priority_class() -> Result<i32, String> {
    let mut class = -1;
    // SAFETY: the pseudo handle of this process and a valid out pointer.
    let status =
        unsafe { D3DKMTGetProcessSchedulingPriorityClass(GetCurrentProcess(), &mut class) };
    if status == 0 {
        Ok(class)
    } else {
        Err(format!("status {:#010x}", status as u32))
    }
}

/// Have this process's GPU work (the engine's and the capture's) scheduled
/// with `priority`. Needs no elevation. The error is the NTSTATUS.
pub fn set_gpu_priority(priority: GpuPriority) -> Result<(), String> {
    // SAFETY: the pseudo handle of this process and a plain enumeration.
    let status =
        unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), priority as i32) };
    if status == 0 {
        Ok(())
    } else {
        Err(format!("status {:#010x}", status as u32))
    }
}

/// The time one frame of a paced engine lasts on a display of `refresh_hz`:
/// as many refreshes as a captured frame.
pub fn period(refresh_hz: f64) -> Duration {
    Duration::from_secs_f64(crate::capture::wgc::refreshes_per_frame(refresh_hz) / refresh_hz)
}

/// `ANY2ODYSSEY_GPU_SHARING`: `off` leaves the engine alone as in 1.1.5,
/// `always` shares from the start whether or not the engine is starved.
/// Anything else, or nothing, shares when it is.
pub const SHARING_ENV: &str = "ANY2ODYSSEY_GPU_SHARING";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sharing {
    Off,
    WhenStarved,
    Always,
}

impl Sharing {
    pub fn from_setting(setting: Option<&str>) -> Sharing {
        match setting.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("off") => Sharing::Off,
            Some("always") => Sharing::Always,
            _ => Sharing::WhenStarved,
        }
    }

    pub fn from_environment() -> Sharing {
        Sharing::from_setting(std::env::var(SHARING_ENV).ok().as_deref())
    }
}

/// What the engine's thread did over a stretch of time (half a second or
/// so), for the [`Governor`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    /// When the stretch ended, in seconds on any steady clock.
    pub now: f64,
    /// How long it was, in seconds.
    pub seconds: f64,
    pub frames: u64,
    /// Seconds the engine's frames were held back in it.
    pub waited: f64,
    /// Another window came to the foreground in it.
    pub focus_changed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    /// Pace the engine and put its work first. `rate` is what it was
    /// getting, in frames a second.
    Share { rate: f64 },
    /// Let the engine run and wait its turn, as Windows has it.
    Free(Why),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Why {
    /// Another program is in front: whether the engine is still starved is
    /// found out anew.
    FocusChanged,
    /// The engine needs this share of the time between two frames (0 to 1):
    /// put first, it would leave too little for anything else.
    TooHeavy { busy: f64 },
    /// The engine's thread stopped taking its messages, so nothing holds it
    /// to a pace.
    Stalled,
}

/// Decides when the engine and the program shown share the GPU.
///
/// The engine runs free, as it always has, until it is seen starved: its
/// frame rate well under the paced one, which on a card with room it
/// exceeds. Then it is paced and put first. It stays so while it keeps the
/// pace with time to spare; when another window comes to the foreground it
/// is let go and looked at again, since a game that is no longer in front
/// (or has ended) no longer starves it.
#[derive(Debug)]
pub struct Governor {
    /// Frames a second of a paced engine.
    target: f64,
    always: bool,
    sharing: bool,
    /// The stretch in which the mode changed has some of both: not judged.
    settled: bool,
    /// Stretches in a row in which a free engine was starved.
    starved: u8,
    /// Stretches in a row in which a paced engine had too little time to
    /// spare.
    heavy: u8,
    /// Times sharing had to be ended because the engine was too heavy or
    /// stalled; forgiven after a minute of sharing that went well.
    strikes: u8,
    /// No sharing before this time (seconds on the caller's clock).
    quiet_until: f64,
    entered: f64,
}

/// A free engine is starved under this share of the paced rate.
const STARVED: f64 = 0.8;
/// Under this many frames a second the engine is not starved but stuck or
/// loading, and no priority helps it.
const SLOWEST: f64 = 5.0;
/// A paced engine that is busy for more than this share of its time has
/// too little to spare to be put first.
const HEAVY: f64 = 0.8;
/// After this many strikes the engine is left alone for the rest of the run.
const STRIKES_OUT: u8 = 2;
/// Seconds without sharing after a strike, times the number of strikes.
const QUIET: f64 = 30.0;
/// Seconds of sharing that went well after which strikes are forgiven.
const FORGIVEN: f64 = 60.0;

impl Governor {
    pub fn new(period: Duration, sharing: Sharing) -> Option<Governor> {
        if sharing == Sharing::Off || period.is_zero() {
            return None;
        }
        Some(Governor {
            target: 1.0 / period.as_secs_f64(),
            always: sharing == Sharing::Always,
            sharing: false,
            settled: true,
            starved: 0,
            heavy: 0,
            strikes: 0,
            quiet_until: 0.0,
            entered: 0.0,
        })
    }

    pub fn sharing(&self) -> bool {
        self.sharing
    }

    /// Sharing could not be set up (the priority was refused): the engine
    /// is left alone for the rest of the run.
    pub fn give_up(&mut self) {
        self.sharing = false;
        self.strikes = STRIKES_OUT;
    }

    pub fn window(&mut self, w: Window) -> Option<Change> {
        if w.seconds <= 0.0 {
            return None;
        }
        if !std::mem::replace(&mut self.settled, true) {
            return None;
        }
        let rate = w.frames as f64 / w.seconds;
        if !self.sharing {
            if self.strikes >= STRIKES_OUT || w.now < self.quiet_until {
                self.starved = 0;
                return None;
            }
            let starved = rate >= SLOWEST && (self.always || rate < self.target * STARVED);
            self.starved = if starved { self.starved + 1 } else { 0 };
            if self.starved < 2 {
                return None;
            }
            self.sharing = true;
            self.settled = false;
            self.heavy = 0;
            self.entered = w.now;
            return Some(Change::Share { rate });
        }
        let busy = (1.0 - w.waited / w.seconds).clamp(0.0, 1.0);
        self.heavy = if busy > HEAVY { self.heavy + 1 } else { 0 };
        let why = if w.frames == 0 {
            Why::Stalled
        } else if self.heavy >= 2 {
            Why::TooHeavy { busy }
        } else if w.focus_changed && !self.always {
            Why::FocusChanged
        } else {
            if w.now - self.entered >= FORGIVEN {
                self.strikes = 0;
            }
            return None;
        };
        self.sharing = false;
        self.settled = false;
        if why == Why::FocusChanged {
            // Starved once more, it shares again at once.
            self.starved = 1;
        } else {
            self.starved = 0;
            self.strikes += 1;
            self.quiet_until = w.now + QUIET * f64::from(self.strikes);
        }
        Some(Change::Free(why))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: Duration = Duration::from_nanos(16_666_667);

    /// Half a second at `rate` frames a second of which the engine's thread
    /// was busy for the share `busy`.
    fn half(now: f64, rate: f64, busy: f64) -> Window {
        Window {
            now,
            seconds: 0.5,
            frames: (rate * 0.5) as u64,
            waited: 0.5 * (1.0 - busy),
            focus_changed: false,
        }
    }

    fn focus(mut window: Window) -> Window {
        window.focus_changed = true;
        window
    }

    #[test]
    fn the_paced_frame_lasts_as_long_as_a_captured_one() {
        let ms = |hz: f64| (period(hz).as_secs_f64() * 1e5).round() / 100.0;
        assert_eq!(ms(120.0), 16.67);
        assert_eq!(ms(60.0), 16.67);
        assert_eq!(ms(144.0), 13.89);
        assert_eq!(ms(240.0), 16.67);
    }

    #[test]
    fn the_switch_turns_sharing_off_or_on_from_the_start() {
        assert_eq!(Sharing::from_setting(None), Sharing::WhenStarved);
        assert_eq!(Sharing::from_setting(Some("")), Sharing::WhenStarved);
        assert_eq!(Sharing::from_setting(Some("auto")), Sharing::WhenStarved);
        assert_eq!(Sharing::from_setting(Some(" OFF ")), Sharing::Off);
        assert_eq!(Sharing::from_setting(Some("always")), Sharing::Always);
        assert!(Governor::new(PERIOD, Sharing::Off).is_none());
        assert!(Governor::new(Duration::ZERO, Sharing::Always).is_none());
    }

    #[test]
    fn an_engine_with_the_card_to_itself_is_left_alone() {
        let mut governor = Governor::new(PERIOD, Sharing::WhenStarved).unwrap();
        for i in 0..40 {
            // 70 to 90 frames a second: what the engine does on a desktop.
            let rate = if i % 2 == 0 { 70.0 } else { 90.0 };
            assert_eq!(
                governor.window(focus(half(f64::from(i) * 0.5, rate, 1.0))),
                None
            );
        }
        // One slow stretch (a window was opened) is no starving.
        assert_eq!(governor.window(half(20.0, 30.0, 1.0)), None);
        assert_eq!(governor.window(half(20.5, 80.0, 1.0)), None);
        assert_eq!(governor.window(half(21.0, 30.0, 1.0)), None);
        assert!(!governor.sharing());
    }

    #[test]
    fn an_engine_starved_by_a_game_shares_and_goes_on_sharing() {
        let mut governor = Governor::new(PERIOD, Sharing::WhenStarved).unwrap();
        // The figures of a game in front of the engine on an RTX 5090.
        assert_eq!(governor.window(half(0.5, 27.0, 1.0)), None);
        let change = governor.window(half(1.0, 27.0, 1.0));
        assert!(matches!(change, Some(Change::Share { rate }) if (rate - 26.0).abs() < 1.5));
        assert!(governor.sharing());
        // The stretch of the change is not judged, whatever it shows.
        assert_eq!(governor.window(half(1.5, 40.0, 1.0)), None);
        // Then: sixty frames, each with time to spare.
        for i in 0..200 {
            assert_eq!(
                governor.window(half(2.0 + f64::from(i) * 0.5, 60.0, 0.55)),
                None
            );
        }
        // One stretch with little to spare (a heavy scene) changes nothing.
        assert_eq!(governor.window(half(102.0, 58.0, 0.9)), None);
        assert_eq!(governor.window(half(102.5, 60.0, 0.6)), None);
        assert!(governor.sharing());
    }

    #[test]
    fn when_another_window_comes_to_the_front_the_engine_is_looked_at_again() {
        let mut governor = Governor::new(PERIOD, Sharing::WhenStarved).unwrap();
        governor.window(half(0.5, 27.0, 1.0));
        governor.window(half(1.0, 27.0, 1.0));
        governor.window(half(1.5, 60.0, 0.5));
        // Alt+Tab away from the game: it draws less in the background.
        assert_eq!(
            governor.window(focus(half(2.0, 60.0, 0.5))),
            Some(Change::Free(Why::FocusChanged))
        );
        assert_eq!(governor.window(half(2.5, 70.0, 1.0)), None);
        assert_eq!(governor.window(half(3.0, 85.0, 1.0)), None);
        assert!(!governor.sharing());
        // Back in the game: starved, and sharing again a second later.
        assert_eq!(governor.window(focus(half(3.5, 40.0, 1.0))), None);
        assert!(matches!(
            governor.window(half(4.0, 27.0, 1.0)),
            Some(Change::Share { .. })
        ));
        // A focus change that left the game in front (a launcher's window
        // came and went): let go, found starved in the first stretch that
        // is judged, and sharing again.
        governor.window(half(4.5, 60.0, 0.5));
        assert_eq!(
            governor.window(focus(half(5.0, 60.0, 0.5))),
            Some(Change::Free(Why::FocusChanged))
        );
        assert_eq!(governor.window(half(5.5, 45.0, 1.0)), None);
        assert!(matches!(
            governor.window(half(6.0, 27.0, 1.0)),
            Some(Change::Share { .. })
        ));
    }

    #[test]
    fn an_engine_too_heavy_to_be_put_first_is_let_go_and_then_left_alone() {
        let mut governor = Governor::new(PERIOD, Sharing::WhenStarved).unwrap();
        // A card on which the engine alone does 40 frames a second.
        governor.window(half(0.5, 40.0, 1.0));
        assert!(matches!(
            governor.window(half(1.0, 40.0, 1.0)),
            Some(Change::Share { .. })
        ));
        governor.window(half(1.5, 40.0, 1.0));
        assert_eq!(governor.window(half(2.0, 40.0, 1.0)), None);
        let change = governor.window(half(2.5, 40.0, 0.97));
        assert!(matches!(change, Some(Change::Free(Why::TooHeavy { busy })) if busy > 0.9));
        // Not tried again for half a minute...
        for i in 0..59 {
            assert_eq!(
                governor.window(half(3.0 + f64::from(i) * 0.5, 40.0, 1.0)),
                None
            );
        }
        // ...then once more, and after the second time never again.
        assert_eq!(governor.window(half(33.0, 40.0, 1.0)), None);
        assert!(matches!(
            governor.window(half(33.5, 40.0, 1.0)),
            Some(Change::Share { .. })
        ));
        governor.window(half(34.0, 40.0, 1.0));
        governor.window(half(34.5, 40.0, 1.0));
        assert!(matches!(
            governor.window(half(35.0, 40.0, 1.0)),
            Some(Change::Free(Why::TooHeavy { .. }))
        ));
        for i in 0..2000 {
            assert_eq!(
                governor.window(half(36.0 + f64::from(i) * 0.5, 40.0, 1.0)),
                None
            );
        }
    }

    #[test]
    fn a_strike_is_forgiven_after_a_minute_of_sharing_that_went_well() {
        let mut governor = Governor::new(PERIOD, Sharing::WhenStarved).unwrap();
        let mut now = 0.0;
        let mut step = |governor: &mut Governor, rate: f64, busy: f64| {
            now += 0.5;
            governor.window(half(now, rate, busy))
        };
        step(&mut governor, 27.0, 1.0);
        step(&mut governor, 27.0, 1.0);
        step(&mut governor, 60.0, 0.5);
        step(&mut governor, 55.0, 0.95);
        assert!(matches!(
            step(&mut governor, 55.0, 0.95),
            Some(Change::Free(Why::TooHeavy { .. }))
        ));
        // Half a minute later it shares again, and this time it goes well.
        let mut waited = 0;
        while !matches!(step(&mut governor, 27.0, 1.0), Some(Change::Share { .. })) {
            waited += 1;
            assert!(waited < 70, "not shared again after a first strike");
        }
        assert!(waited >= 59, "shared again after {waited} half seconds");
        for _ in 0..130 {
            assert_eq!(step(&mut governor, 60.0, 0.5), None);
        }
        // So a second heavy spell is a first strike again, not the last.
        step(&mut governor, 55.0, 0.95);
        assert!(matches!(
            step(&mut governor, 55.0, 0.95),
            Some(Change::Free(Why::TooHeavy { .. }))
        ));
        let mut waited = 0;
        while !matches!(step(&mut governor, 27.0, 1.0), Some(Change::Share { .. })) {
            waited += 1;
            assert!(waited < 70, "left alone for good after a forgiven strike");
        }
    }

    #[test]
    fn an_engine_that_stops_taking_its_messages_loses_its_place_at_once() {
        let mut governor = Governor::new(PERIOD, Sharing::Always).unwrap();
        // "Always" shares without being starved, and through focus changes.
        assert_eq!(governor.window(half(0.5, 80.0, 1.0)), None);
        assert!(matches!(
            governor.window(half(1.0, 80.0, 1.0)),
            Some(Change::Share { .. })
        ));
        governor.window(half(1.5, 60.0, 0.5));
        assert_eq!(governor.window(focus(half(2.0, 60.0, 0.5))), None);
        // Nothing holds an engine that takes no messages to its pace.
        assert_eq!(
            governor.window(half(2.5, 0.0, 1.0)),
            Some(Change::Free(Why::Stalled))
        );
        assert!(!governor.sharing());
        // An engine that is stuck or loading is not starved.
        let mut governor = Governor::new(PERIOD, Sharing::WhenStarved).unwrap();
        for i in 0..20 {
            assert_eq!(governor.window(half(f64::from(i) * 0.5, 2.0, 1.0)), None);
        }
    }

    #[test]
    fn a_refused_priority_ends_sharing_for_the_run() {
        let mut governor = Governor::new(PERIOD, Sharing::WhenStarved).unwrap();
        governor.window(half(0.5, 27.0, 1.0));
        assert!(governor.window(half(1.0, 27.0, 1.0)).is_some());
        governor.give_up();
        for i in 0..200 {
            assert_eq!(
                governor.window(half(1.5 + f64::from(i) * 0.5, 27.0, 1.0)),
                None
            );
        }
    }

    /// A thread that takes its messages once per "frame" and draws as fast
    /// as it can is counted, held to the pace when one is set, and runs
    /// free again when it is taken off. On a message-only window: nothing
    /// shows.
    #[test]
    fn a_thread_that_draws_as_fast_as_it_can_is_held_to_the_pace() {
        use std::sync::mpsc;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, HWND_MESSAGE,
            WINDOW_EX_STYLE, WINDOW_STYLE,
        };

        let (made, window) = mpsc::channel::<isize>();
        let (done, finished) = mpsc::channel::<()>();
        let drawn = Arc::new(AtomicU64::new(0));
        let frames = drawn.clone();
        let thread = std::thread::spawn(move || {
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    windows::core::w!("STATIC"),
                    None,
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            }
            .unwrap();
            made.send(hwnd.0 as isize).unwrap();
            let mut msg = MSG::default();
            let began = Instant::now();
            while finished.try_recv().is_err() && began.elapsed() < Duration::from_secs(30) {
                // As GLFW does: every message there is, then a frame.
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    unsafe { DispatchMessageW(&msg) };
                }
                std::thread::sleep(Duration::from_millis(2));
                frames.fetch_add(1, Ordering::Relaxed);
            }
            unsafe { DestroyWindow(hwnd) }.unwrap();
        });
        let hwnd = HWND(window.recv().unwrap() as *mut _);
        let count = |time: Duration| {
            let before = drawn.load(Ordering::Relaxed);
            std::thread::sleep(time);
            drawn.load(Ordering::Relaxed) - before
        };

        let pace = EnginePace::start(hwnd).unwrap();
        // Not held yet: counted, at the thread's own rate.
        std::thread::sleep(Duration::from_millis(100));
        let before = pace.counts();
        let free = count(Duration::from_secs(1));
        let counted = pace.counts().frames - before.frames;
        assert!(free >= 50, "{free} frames in a second without a pace");
        assert!(
            counted * 10 >= free * 8 && counted <= free + 5,
            "{counted} of {free} frames counted"
        );
        assert_eq!(pace.counts().waited, Duration::ZERO);

        pace.hold(Some(Duration::from_millis(50)));
        std::thread::sleep(Duration::from_millis(200));
        let before = pace.counts();
        let held = count(Duration::from_secs(1));
        // Twenty a second; a frame more or less at the edges, and room for a
        // slow machine, which only makes them fewer.
        assert!(
            (8..=22).contains(&held),
            "{held} frames in a second at 50 ms"
        );
        let waited = pace.counts().waited - before.waited;
        assert!(
            waited >= Duration::from_millis(500) && waited <= Duration::from_millis(1100),
            "{waited:?} waited in a second"
        );

        pace.hold(None);
        let again = count(Duration::from_secs(1));
        assert!(
            again > held * 2,
            "{again} frames in a second with the pace off"
        );

        drop(pace);
        let after = count(Duration::from_millis(500));
        assert!(
            after > held,
            "{after} frames in half a second after the hook"
        );
        done.send(()).unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn this_process_may_put_its_own_gpu_work_first_and_back() {
        // No elevation is needed for one's own process.
        set_gpu_priority(GpuPriority::Realtime).unwrap();
        assert_eq!(gpu_priority_class(), Ok(5));
        set_gpu_priority(GpuPriority::Normal).unwrap();
        assert_eq!(gpu_priority_class(), Ok(2));
    }
}

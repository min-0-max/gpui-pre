//! Frames of a covered window.
//!
//! The display link of a window out of sight stops, so a frame GPUI asks for
//! there would never draw, and whatever waits on a frame of the window (a
//! reply sent after the frame, a capture) would wait until the window shows.
//! While the window is covered, each requested frame is drawn by a run loop
//! timer instead, one display refresh after the start of the last frame, or at
//! once when that time has passed. A covered window asking for nothing draws
//! nothing.

use core_foundation::base::TCFType;
use core_foundation::date::CFAbsoluteTimeGetCurrent;
use core_foundation::runloop::{
    CFRunLoop, CFRunLoopTimer, CFRunLoopTimerContext, CFRunLoopTimerInvalidate, CFRunLoopTimerRef,
    CFRunLoopTimerSetNextFireDate, kCFRunLoopCommonModes,
};
use std::{
    cell::Cell,
    ffi::c_void,
    ptr,
    time::{Duration, Instant},
};

/// Seconds until a timer that is not armed fires: never, in practice.
const NEVER: f64 = 1.0e10;

/// The refresh interval used until the window's screen reports one.
pub(crate) const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_nanos(16_666_667);

struct Pacing {
    covered: Cell<bool>,
    armed: Cell<bool>,
    last_frame: Cell<Option<Instant>>,
    interval: Cell<Duration>,
    fired: Box<dyn Fn()>,
}

/// Draws the requested frames of a covered window through a timer.
pub(crate) struct CoveredFrames {
    timer: CFRunLoopTimer,
    pacing: Box<Pacing>,
}

impl CoveredFrames {
    /// Creates the timer, unarmed, on `run_loop` in the common modes, so it
    /// also fires during a resize or a menu's tracking. `fired` draws a frame.
    pub(crate) fn new(run_loop: &CFRunLoop, fired: impl Fn() + 'static) -> Self {
        let pacing = Box::new(Pacing {
            covered: Cell::new(false),
            armed: Cell::new(false),
            last_frame: Cell::new(None),
            interval: Cell::new(DEFAULT_REFRESH_INTERVAL),
            fired: Box::new(fired),
        });
        let mut context = CFRunLoopTimerContext {
            version: 0,
            info: ptr::from_ref::<Pacing>(&pacing).cast_mut().cast(),
            retain: None,
            release: None,
            copyDescription: None,
        };
        // A repeating timer stays valid after it fires, so it is armed again by
        // moving its fire date rather than by making a new one per frame.
        let timer = CFRunLoopTimer::new(
            unsafe { CFAbsoluteTimeGetCurrent() } + NEVER,
            NEVER,
            0,
            0,
            fire,
            &mut context,
        );
        run_loop.add_timer(&timer, unsafe { kCFRunLoopCommonModes });
        Self { timer, pacing }
    }

    /// Tells whether the window is covered, with its screen's refresh
    /// interval. Uncovering drops an armed frame: the display link draws it.
    pub(crate) fn set_covered(&self, covered: bool, interval: Duration) {
        let pacing = &self.pacing;
        pacing.covered.set(covered);
        pacing.interval.set(interval);
        if !covered && pacing.armed.replace(false) {
            self.set_fire_in(NEVER);
        }
    }

    /// Asks for a frame. While the window is covered and no frame is armed,
    /// arms one for a refresh after the start of the last frame, or at once
    /// when that has passed; otherwise does nothing.
    pub(crate) fn wake(&self) {
        let pacing = &self.pacing;
        if !pacing.covered.get() || pacing.armed.replace(true) {
            return;
        }
        let delay = pacing.last_frame.get().map_or(Duration::ZERO, |began| {
            pacing.interval.get().saturating_sub(began.elapsed())
        });
        self.set_fire_in(delay.as_secs_f64());
    }

    /// Records the start of a frame, from whatever source drew it.
    pub(crate) fn frame_began(&self) {
        self.pacing.last_frame.set(Some(Instant::now()));
    }

    pub(crate) fn is_covered(&self) -> bool {
        self.pacing.covered.get()
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.pacing.armed.get()
    }

    fn set_fire_in(&self, seconds: f64) {
        unsafe {
            CFRunLoopTimerSetNextFireDate(
                self.timer.as_concrete_TypeRef(),
                CFAbsoluteTimeGetCurrent() + seconds,
            )
        };
    }
}

impl Drop for CoveredFrames {
    fn drop(&mut self) {
        // The timer's context points at `pacing`, which is freed next.
        unsafe { CFRunLoopTimerInvalidate(self.timer.as_concrete_TypeRef()) };
    }
}

extern "C" fn fire(_: CFRunLoopTimerRef, info: *mut c_void) {
    // SAFETY: `info` is the `Pacing` the timer was made with, which outlives
    // the timer: `CoveredFrames` invalidates it before freeing `Pacing`.
    let pacing = unsafe { &*info.cast::<Pacing>() };
    if !pacing.armed.replace(false) {
        return;
    }
    pacing.last_frame.set(Some(Instant::now()));
    (pacing.fired)();
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_foundation::runloop::{CFRunLoopRunInMode, kCFRunLoopDefaultMode};
    use std::rc::Rc;

    /// The bound within which a requested frame must draw: far above one
    /// refresh, so a slow test host does not fail it.
    const BOUND: Duration = Duration::from_secs(2);

    /// Runs this thread's run loop until a frame stops it or `bound` passes,
    /// and returns whether a frame stopped it.
    fn run_until_frame(bound: Duration) -> bool {
        // kCFRunLoopRunStopped
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, bound.as_secs_f64(), 0) == 2 }
    }

    fn counting_frames() -> (CoveredFrames, Rc<Cell<usize>>) {
        let frames = Rc::new(Cell::new(0));
        let covered = CoveredFrames::new(&CFRunLoop::get_current(), {
            let frames = frames.clone();
            move || {
                frames.set(frames.get() + 1);
                CFRunLoop::get_current().stop();
            }
        });
        (covered, frames)
    }

    #[test]
    fn a_covered_window_draws_a_requested_frame() {
        let (covered, frames) = counting_frames();
        covered.set_covered(true, DEFAULT_REFRESH_INTERVAL);
        covered.wake();
        assert!(run_until_frame(BOUND), "no frame within {BOUND:?}");
        assert_eq!(frames.get(), 1);
        assert!(!covered.is_armed());
    }

    #[test]
    fn requests_before_a_covered_frame_draw_it_once() {
        let (covered, frames) = counting_frames();
        covered.set_covered(true, DEFAULT_REFRESH_INTERVAL);
        covered.wake();
        covered.wake();
        covered.wake();
        assert!(run_until_frame(BOUND), "no frame within {BOUND:?}");
        assert!(!run_until_frame(Duration::from_millis(100)));
        assert_eq!(frames.get(), 1);
    }

    #[test]
    fn a_covered_frame_follows_the_last_frame_by_a_refresh() {
        let interval = Duration::from_millis(50);
        let (covered, frames) = counting_frames();
        covered.set_covered(true, interval);
        covered.frame_began();
        let began = Instant::now();
        covered.wake();
        assert!(run_until_frame(BOUND), "no frame within {BOUND:?}");
        assert!(began.elapsed() >= interval - Duration::from_millis(2));
        assert_eq!(frames.get(), 1);
    }

    #[test]
    fn a_frame_asked_for_by_a_covered_frame_draws_next() {
        // An animation asks for its next frame while drawing one.
        let frames = Rc::new(Cell::new(0));
        let covered: Rc<Cell<Option<Rc<CoveredFrames>>>> = Rc::default();
        let timer = Rc::new(CoveredFrames::new(&CFRunLoop::get_current(), {
            let frames = frames.clone();
            let covered = covered.clone();
            move || {
                frames.set(frames.get() + 1);
                if frames.get() < 3 {
                    let timer = covered.take().expect("the timer");
                    timer.wake();
                    covered.set(Some(timer));
                } else {
                    CFRunLoop::get_current().stop();
                }
            }
        }));
        covered.set(Some(timer.clone()));
        timer.set_covered(true, Duration::from_millis(10));
        timer.wake();
        assert!(run_until_frame(BOUND), "no third frame within {BOUND:?}");
        assert_eq!(frames.get(), 3);
        covered.take();
    }

    #[test]
    fn a_covered_window_without_requests_draws_nothing() {
        let (covered, frames) = counting_frames();
        covered.set_covered(true, DEFAULT_REFRESH_INTERVAL);
        assert!(!run_until_frame(Duration::from_millis(100)));
        assert_eq!(frames.get(), 0);
    }

    #[test]
    fn a_shown_window_leaves_its_frames_to_the_display_link() {
        let (covered, frames) = counting_frames();
        covered.set_covered(false, DEFAULT_REFRESH_INTERVAL);
        covered.wake();
        assert!(!covered.is_armed());
        assert!(!run_until_frame(Duration::from_millis(100)));
        assert_eq!(frames.get(), 0);
    }

    #[test]
    fn showing_the_window_drops_an_armed_frame() {
        let (covered, frames) = counting_frames();
        covered.set_covered(true, Duration::from_millis(50));
        covered.frame_began();
        covered.wake();
        covered.set_covered(false, DEFAULT_REFRESH_INTERVAL);
        assert!(!run_until_frame(Duration::from_millis(150)));
        assert_eq!(frames.get(), 0);
    }
}

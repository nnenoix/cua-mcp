//! Quiet-window click guard: right before a click on the user's desktop, read the user's own
//! mouse for a few milliseconds and hold the click while the user is mid-click or about to click.
//! No hooks and no background sampling: two reads (`GetAsyncKeyState`, `GetCursorPos`) every 2 ms,
//! only while a click waits.

use std::time::{Duration, Instant};

/// Button bits of a sample.
pub const LEFT: u8 = 1;
pub const RIGHT: u8 = 2;
pub const MIDDLE: u8 = 4;

/// One read of the user's mouse; `t` counts from the guard's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseSample {
    pub t: Duration,
    pub x: i32,
    pub y: i32,
    pub buttons: u8,
}

/// Why a click still waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// Too few reads yet to tell a still mouse from a moving one.
    Probe,
    /// The user is mid-click or dragging.
    ButtonDown,
    /// The cursor was fast and is slowing down: a human click usually follows in 30-70 ms.
    Decelerating,
}

/// Why a click may go now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// No button down, and the cursor is still or cruising.
    Clear,
    /// The user's buttons all came up: the click lands in the human inter-click gap.
    Released,
    /// The cursor sped up again after slowing: the user moved on.
    SpedUp,
    /// The cursor slowed down but no click came.
    NoClick,
    /// The hard cap.
    Timeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Fire(Cause),
    Wait(Hold),
}

/// The pause between reads.
pub const STEP: Duration = Duration::from_millis(2);
/// A click always goes by this long after the first read.
pub const MAX_WAIT: Duration = Duration::from_millis(220);
/// Reads before a click goes on a quiet mouse: two steps tell still from moving and show a slowdown.
const PROBE: usize = 3;
/// px/ms: a cursor this fast is travelling, not homing in on a target.
const FAST: f64 = 0.8;
/// px/ms: this slow after FAST, the cursor is on its target.
const SLOW: f64 = 0.15;
/// A slowdown counts only this soon after the cursor was FAST.
const RECENT: Duration = Duration::from_millis(30);
/// The human click follows a slowdown within this.
const DECEL_WAIT: Duration = Duration::from_millis(65);
/// Speeding up is judged over this window so one coarse report of a 125 Hz mouse is not moving on.
const PACE: Duration = Duration::from_millis(8);

/// What the samples so far say about clicking now.
pub fn decide(samples: &[MouseSample]) -> Decision {
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
        return Decision::Wait(Hold::Probe);
    };
    if last.t.saturating_sub(first.t) >= MAX_WAIT {
        return Decision::Fire(Cause::Timeout);
    }
    if last.buttons != 0 {
        return Decision::Wait(Hold::ButtonDown);
    }
    if samples.iter().any(|s| s.buttons != 0) {
        return Decision::Fire(Cause::Released);
    }
    if samples.len() < PROBE {
        return Decision::Wait(Hold::Probe);
    }
    match motion(samples) {
        Motion::Steady => Decision::Fire(Cause::Clear),
        Motion::Slowing => Decision::Wait(Hold::Decelerating),
        Motion::Slowed { at } if pace(samples, at) > FAST => Decision::Fire(Cause::SpedUp),
        Motion::Slowed { at } if last.t.saturating_sub(at) >= DECEL_WAIT => Decision::Fire(Cause::NoClick),
        Motion::Slowed { .. } => Decision::Wait(Hold::Decelerating),
    }
}

/// What the cursor did over the reads.
enum Motion {
    /// Still, cruising, or never fast.
    Steady,
    /// Fast within RECENT and slower now, but not yet SLOW.
    Slowing,
    /// Fell under SLOW within RECENT of being fast, at this read.
    Slowed { at: Duration },
}

fn motion(samples: &[MouseSample]) -> Motion {
    // Each step between reads: when it ended and how fast the cursor went.
    let steps: Vec<(Duration, f64)> = samples.windows(2).map(|w| (w[1].t, speed(&w[0], &w[1]))).collect();
    let fast_before = |i: usize| steps[..i].iter().any(|&(t, v)| v > FAST && steps[i].0.saturating_sub(t) <= RECENT);
    if let Some(i) = (0..steps.len()).find(|&i| steps[i].1 < SLOW && fast_before(i)) {
        return Motion::Slowed { at: steps[i].0 };
    }
    match steps.len().checked_sub(1) {
        Some(last) if steps[last].1 < FAST && fast_before(last) => Motion::Slowing,
        _ => Motion::Steady,
    }
}

fn distance(a: &MouseSample, b: &MouseSample) -> f64 {
    f64::from(b.x - a.x).hypot(f64::from(b.y - a.y))
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// px/ms between two reads.
fn speed(a: &MouseSample, b: &MouseSample) -> f64 {
    let ms = millis(b.t.saturating_sub(a.t));
    if ms > 0.0 { distance(a, b) / ms } else { 0.0 }
}

/// px/ms over the last PACE (or across a longer stall gap), counting no motion from before `since`.
fn pace(samples: &[MouseSample], since: Duration) -> f64 {
    let Some(last) = samples.last() else { return 0.0 };
    if last.t <= since {
        return 0.0;
    }
    let from = since.max(last.t.saturating_sub(PACE));
    let start = samples
        .iter()
        .rfind(|s| s.t <= from && s.t >= since)
        .or_else(|| samples.iter().find(|s| s.t >= since))
        .unwrap_or(last);
    let elapsed = last.t.saturating_sub(start.t).max(PACE);
    distance(start, last) / millis(elapsed)
}

/// The user's mouse and a clock, so the timing loop runs without Win32 in tests.
pub trait Mouse {
    fn sample(&mut self) -> MouseSample;
    fn sleep(&mut self, d: Duration);
}

/// How a guarded click was let go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub cause: Cause,
    /// From the first read to the read that let the click go.
    pub waited: Duration,
    /// The last reason the click was held past the probe; None when it never was.
    pub held: Option<Hold>,
}

/// Read the mouse every STEP until `decide` lets the click go.
pub fn wait_for_quiet(mouse: &mut impl Mouse) -> Verdict {
    let mut samples: Vec<MouseSample> = Vec::with_capacity(8);
    let mut held = None;
    loop {
        samples.push(mouse.sample());
        match decide(&samples) {
            Decision::Fire(cause) => {
                let waited = samples[samples.len() - 1].t.saturating_sub(samples[0].t);
                return Verdict { cause, waited, held };
            }
            Decision::Wait(Hold::Probe) => {}
            Decision::Wait(h) => held = Some(h),
        }
        mouse.sleep(STEP);
    }
}

/// The user's real mouse: physical buttons and the cursor, read only when asked.
struct UserMouse {
    start: Instant,
}

impl Mouse for UserMouse {
    fn sample(&mut self) -> MouseSample {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VIRTUAL_KEY, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut p = POINT::default();
        // Fails on a desktop the user does not see; a still (0, 0) then lets the click go.
        let _ = unsafe { GetCursorPos(&mut p) };
        // The high bit (a negative value) is "down now".
        let down = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0;
        let buttons = [(VK_LBUTTON, LEFT), (VK_RBUTTON, RIGHT), (VK_MBUTTON, MIDDLE)]
            .into_iter()
            .filter(|&(vk, _)| down(vk))
            .fold(0, |b, (_, bit)| b | bit);
        MouseSample { t: self.start.elapsed(), x: p.x, y: p.y, buttons }
    }

    fn sleep(&mut self, d: Duration) {
        // std's sleep uses a high-resolution waitable timer, so 2 ms stays near 2 ms.
        std::thread::sleep(d)
    }
}

/// Hold a click on the user's desktop until the user's own mouse is quiet; logs only a real hold.
pub fn yield_to_user() {
    let v = wait_for_quiet(&mut UserMouse { start: Instant::now() });
    if let Some(h) = v.held {
        crate::log!("click guard: held {} ms ({h:?}), fired: {:?}", v.waited.as_millis(), v.cause);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: u8 = 0;

    /// A scripted mouse on a fake clock: reads cost nothing, sleeps advance time exactly.
    struct Script<F: Fn(f64) -> (f64, f64, u8)> {
        at: F,
        now: Duration,
        reads: usize,
        slept: Vec<Duration>,
    }

    impl<F: Fn(f64) -> (f64, f64, u8)> Script<F> {
        fn new(at: F) -> Self {
            Script { at, now: Duration::ZERO, reads: 0, slept: Vec::new() }
        }
    }

    impl<F: Fn(f64) -> (f64, f64, u8)> Mouse for Script<F> {
        fn sample(&mut self) -> MouseSample {
            self.reads += 1;
            let (x, y, buttons) = (self.at)(self.now.as_secs_f64() * 1000.0);
            MouseSample { t: self.now, x: x.round() as i32, y: y.round() as i32, buttons }
        }
        fn sleep(&mut self, d: Duration) {
            self.slept.push(d);
            self.now += d;
        }
    }

    fn run(at: impl Fn(f64) -> (f64, f64, u8)) -> Verdict {
        wait_for_quiet(&mut Script::new(at))
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// 2 px/ms until 2 ms in, then 0.5 px/ms for 2 ms, then a near-still homing drift.
    fn flick_then_slow(t: f64) -> f64 {
        if t <= 2.0 {
            2.0 * t
        } else if t <= 4.0 {
            4.0 + 0.5 * (t - 2.0)
        } else {
            5.0 + 0.05 * (t - 4.0)
        }
    }

    #[test]
    fn a_still_mouse_with_no_button_down_fires_after_a_probe_of_a_few_ms() {
        let v = run(|_| (640.0, 360.0, UP));
        assert_eq!(v.cause, Cause::Clear);
        assert!(v.waited <= ms(6), "the common case adds no wait beyond the probe: {:?}", v.waited);
        assert_eq!(v.held, None);
    }

    #[test]
    fn a_steadily_cruising_mouse_fires_after_the_probe() {
        let v = run(|t| (100.0 + 1.5 * t, 200.0 + 0.5 * t, UP));
        assert_eq!(v.cause, Cause::Clear);
        assert!(v.waited <= ms(6), "{:?}", v.waited);
        assert_eq!(v.held, None);
    }

    #[test]
    fn a_flick_that_slows_into_a_click_holds_until_the_button_is_released() {
        let v = run(|t| (flick_then_slow(t), 0.0, if (30.0..120.0).contains(&t) { LEFT } else { UP }));
        assert_eq!(v.cause, Cause::Released);
        assert_eq!(v.waited, ms(120), "fires on the first read after the release, never before");
        assert_eq!(v.held, Some(Hold::ButtonDown));
    }

    #[test]
    fn a_button_already_held_holds_until_it_is_released_then_fires_at_once() {
        let v = run(|t| (10.0, 10.0, if t < 50.0 { RIGHT } else { UP }));
        assert_eq!(v.cause, Cause::Released);
        assert_eq!(v.waited, ms(50));
        assert_eq!(v.held, Some(Hold::ButtonDown));
    }

    #[test]
    fn a_slowdown_without_a_click_fires_about_65_ms_later() {
        let v = run(|t| (flick_then_slow(t), 0.0, UP));
        assert_eq!(v.cause, Cause::NoClick);
        assert!((ms(65)..=ms(75)).contains(&v.waited), "{:?}", v.waited);
        assert_eq!(v.held, Some(Hold::Decelerating));
    }

    #[test]
    fn a_cursor_that_speeds_up_again_after_slowing_fires_without_waiting_for_a_click() {
        let v = run(|t| (if t < 20.0 { flick_then_slow(t) } else { flick_then_slow(20.0) + 2.0 * (t - 20.0) }, 0.0, UP));
        assert_eq!(v.cause, Cause::SpedUp);
        assert!((ms(20)..=ms(30)).contains(&v.waited), "{:?}", v.waited);
    }

    #[test]
    fn a_coarse_125_hz_mouse_cruising_is_let_go_by_its_next_report() {
        // 8 px jumps every 8 ms read as fast-then-still between reports.
        let v = run(|t| (8.0 * ((t + 7.0) / 8.0).floor(), 0.0, UP));
        assert_eq!(v.cause, Cause::SpedUp);
        assert!(v.waited <= ms(12), "{:?}", v.waited);
    }

    #[test]
    fn a_button_held_forever_never_holds_the_click_past_the_hard_cap() {
        let v = run(|t| (t, t, MIDDLE));
        assert_eq!(v.cause, Cause::Timeout);
        assert_eq!(v.waited, MAX_WAIT);
    }

    #[test]
    fn the_loop_reads_the_mouse_only_while_a_click_waits_with_two_ms_between_reads() {
        let mut still = Script::new(|_| (5.0, 5.0, UP));
        wait_for_quiet(&mut still);
        assert_eq!(still.reads, 3);
        assert_eq!(still.slept, vec![STEP, STEP]);

        let mut held = Script::new(|t| (5.0, 5.0, if t < 9.0 { LEFT } else { UP }));
        let v = wait_for_quiet(&mut held);
        assert_eq!(held.reads, 6, "reads at 0, 2, .. 10 ms; the one at 10 ms sees the release");
        assert_eq!(v.waited, ms(10));
    }

    #[test]
    fn one_read_of_a_held_button_already_says_wait() {
        let s = |t: u64, x: i32, buttons: u8| MouseSample { t: ms(t), x, y: 0, buttons };
        assert_eq!(decide(&[s(0, 0, LEFT)]), Decision::Wait(Hold::ButtonDown));
        assert_eq!(decide(&[s(0, 0, UP)]), Decision::Wait(Hold::Probe));
        assert_eq!(decide(&[s(0, 0, UP), s(2, 0, UP), s(4, 0, UP)]), Decision::Fire(Cause::Clear));
    }

    #[test]
    fn pace_handles_scheduling_stall_wider_than_window() {
        let s = |t: u64, x: i32| MouseSample { t: ms(t), x, y: 0, buttons: UP };
        // Fast flick (0..2), slowdown (2..6), then a 20 ms scheduling stall during which cursor sped up (40 px / 20 ms = 2.0 > FAST).
        let fast_stall = [s(0, 0), s(2, 6), s(4, 7), s(6, 7), s(26, 47)];
        assert_eq!(decide(&fast_stall), Decision::Fire(Cause::SpedUp));

        // Same 20 ms stall with only 8 px slow drift (8 / 20 = 0.4 < FAST): must stay Decelerating, not fire SpedUp.
        let slow_stall = [s(0, 0), s(2, 6), s(4, 7), s(6, 7), s(26, 15)];
        assert_eq!(decide(&slow_stall), Decision::Wait(Hold::Decelerating));
    }
}

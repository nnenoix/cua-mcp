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
pub fn yield_to_user() -> Verdict {
    let v = wait_for_quiet(&mut UserMouse { start: Instant::now() });
    if let Some(h) = v.held {
        crate::log!("click guard: held {} ms ({h:?}), fired: {:?}", v.waited.as_millis(), v.cause);
    }
    v
}

/// Bitmask of physically held user keyboard modifier keys.
pub const MOD_CTRL: u8 = 1;
pub const MOD_ALT: u8 = 2;
pub const MOD_SHIFT: u8 = 4;
pub const MOD_WIN: u8 = 8;

/// Poll step while waiting for a user modifier key (`Alt`/`Ctrl`/`Shift`/`Win`) to be released.
pub const MOD_STEP: Duration = Duration::from_millis(5);
/// Hard cap waiting for held modifiers before refusing so posted keys/clicks never merge into
/// `Alt+Enter`/`Ctrl+W`/`Ctrl+Wheel` while allowing human `Alt+Tab` switcher holds (0.7-1.8 s).
pub const MOD_MAX_WAIT: Duration = Duration::from_millis(2_000);
/// Brief settle after modifier release so Windows finishes routing the user's own `WM_KEYUP` / `Alt+Tab`.
pub const MOD_SETTLE: Duration = Duration::from_millis(30);

pub fn format_modifiers(mask: u8) -> String {
    let mut parts = Vec::with_capacity(4);
    if mask & MOD_CTRL != 0 {
        parts.push("Ctrl");
    }
    if mask & MOD_ALT != 0 {
        parts.push("Alt");
    }
    if mask & MOD_SHIFT != 0 {
        parts.push("Shift");
    }
    if mask & MOD_WIN != 0 {
        parts.push("Win");
    }
    parts.join("+")
}

/// Physical keyboard modifier reader and clock, injectable for deterministic tests.
pub trait Modifiers {
    fn held(&mut self) -> u8;
    fn elapsed(&self) -> Duration;
    fn sleep(&mut self, d: Duration);
    fn cancelled(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModVerdict {
    /// No modifier key was held at entry (zero wait).
    Clear,
    /// User released `seen` after `waited` (including settle); safe to post.
    Released { seen: u8, waited: Duration },
    /// User kept holding `still_held` past `MOD_MAX_WAIT` (or call cancelled); refuse to avoid unintended chords.
    StillHeld { still_held: u8, waited: Duration },
}

/// Wait until physical `Ctrl`/`Alt`/`Shift`/`Win` keys are released (plus a brief settle),
/// returning immediately with zero sleep when none are held.
pub fn wait_for_modifiers_clear(m: &mut impl Modifiers) -> ModVerdict {
    let first = m.held();
    if first == 0 {
        return ModVerdict::Clear;
    }
    let mut seen = first;
    let mut cur = first;
    loop {
        if m.cancelled() || m.elapsed() >= MOD_MAX_WAIT {
            return ModVerdict::StillHeld { still_held: if cur != 0 { cur } else { seen }, waited: m.elapsed() };
        }
        m.sleep(MOD_STEP);
        cur = m.held();
        seen |= cur;
        if cur == 0 {
            let settle = MOD_SETTLE.min(MOD_MAX_WAIT.saturating_sub(m.elapsed()));
            if !settle.is_zero() {
                m.sleep(settle);
            }
            cur = m.held();
            if cur == 0 {
                return ModVerdict::Released { seen, waited: m.elapsed() };
            }
            seen |= cur;
        }
    }
}

/// Instant read of currently held physical `Ctrl`/`Alt`/`Shift`/`Win` keys (0 when none; ~1 us).
pub fn held_modifiers_now() -> u8 {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    let down = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0;
    let mut mask = 0u8;
    if down(VK_CONTROL) {
        mask |= MOD_CTRL;
    }
    if down(VK_MENU) {
        mask |= MOD_ALT;
    }
    if down(VK_SHIFT) {
        mask |= MOD_SHIFT;
    }
    if down(VK_LWIN) || down(VK_RWIN) {
        mask |= MOD_WIN;
    }
    mask
}

struct UserModifiers {
    start: Instant,
}

impl Modifiers for UserModifiers {
    fn held(&mut self) -> u8 {
        held_modifiers_now()
    }

    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    fn cancelled(&self) -> bool {
        crate::workers::is_cancelled()
    }
}

/// Instant check (zero sleep when idle) and bounded wait for physical `Ctrl`/`Alt`/`Shift`/`Win`
/// release on the user's desktop so posted keys/clicks never combine with user-held modifiers.
pub fn yield_to_user_modifiers() -> ModVerdict {
    let v = wait_for_modifiers_clear(&mut UserModifiers { start: Instant::now() });
    match v {
        ModVerdict::Clear => {}
        ModVerdict::Released { seen, waited } => {
            crate::log!("modifier guard: waited {} ms for {} release", waited.as_millis(), format_modifiers(seen));
        }
        ModVerdict::StillHeld { still_held, waited } => {
            crate::log!("modifier guard: refused after {} ms, user still holds {}", waited.as_millis(), format_modifiers(still_held));
        }
    }
    v
}

/// Poll step while waiting for a quiet cursor window before a brief `SetCursorPos` warp.
pub const WARP_QUIET_STEP: Duration = Duration::from_millis(5);
/// Hard cap waiting for the user's cursor and modifiers to settle before refusing a `warp` action.
pub const WARP_QUIET_MAX_WAIT: Duration = Duration::from_millis(2_000);
/// Hardware idle threshold (`GetLastInputInfo`) for the zero-sleep pre-warp fast path.
pub const WARP_FAST_IDLE_MS: u64 = 90;
/// Stationary cursor window required after the user moved the mouse or held a mouse button.
pub const WARP_STILL_AFTER_MOTION: Duration = Duration::from_millis(45);
/// Short probe confirming recent hardware input was keyboard-only (e.g. typing in PowerShell).
pub const WARP_STILL_TYPING_ONLY: Duration = Duration::from_millis(15);

/// One read of the user's cursor, mouse buttons, modifiers, and hardware-input idle age.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarpSample {
    pub t: Duration,
    pub x: i32,
    pub y: i32,
    pub buttons: u8,
    pub mods: u8,
    pub hw_idle_ms: u64,
}

/// Injectable probe for `wait_for_warp_quiet` so all warp-guard scenarios run deterministically in unit tests.
pub trait WarpProbe {
    fn sample(&mut self) -> WarpSample;
    fn sleep(&mut self, d: Duration);
    fn cancelled(&self) -> bool {
        false
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WarpQuietVerdict {
    Clear { waited: Duration, reason: &'static str },
    Busy { waited: Duration, reason: String },
}

/// Wait for a genuinely stationary mouse (`buttons == 0`, cursor still for `45 ms` after any
/// motion/click) and released keyboard modifiers (`mods == 0` for `MOD_SETTLE`) before warping the
/// cursor. Never fires mid-move on a cruising mouse, while returning in `0 ms` when idle and in
/// `15 ms` when the user is typing regular keys in another window without touching the mouse.
pub fn wait_for_warp_quiet(p: &mut impl WarpProbe) -> WarpQuietVerdict {
    let first = p.sample();
    if first.buttons == 0 && first.mods == 0 && first.hw_idle_ms >= WARP_FAST_IDLE_MS {
        return WarpQuietVerdict::Clear { waited: Duration::ZERO, reason: "idle" };
    }
    let start_t = first.t;
    let (mut anchor_x, mut anchor_y) = (first.x, first.y);
    let mut still_since = first.t;
    let mut saw_motion = false;
    let mut saw_button = first.buttons != 0;
    let mut last_mod_down_t: Option<Duration> = (first.mods != 0).then_some(first.t);
    let mut cur = first;
    loop {
        let waited = cur.t.saturating_sub(start_t);
        if waited > Duration::ZERO && cur.buttons == 0 && cur.mods == 0 {
            let mod_settled = last_mod_down_t.is_none_or(|mt| cur.t.saturating_sub(mt) >= MOD_SETTLE);
            let needed_still = if saw_motion || saw_button {
                WARP_STILL_AFTER_MOTION
            } else {
                WARP_STILL_TYPING_ONLY
            };
            if mod_settled && cur.t.saturating_sub(still_since) >= needed_still {
                let reason = if saw_motion || saw_button {
                    "mouse_settled"
                } else if last_mod_down_t.is_some() {
                    "modifiers_released"
                } else {
                    "keyboard_only"
                };
                return WarpQuietVerdict::Clear { waited, reason };
            }
        }
        if p.cancelled() || waited >= WARP_QUIET_MAX_WAIT {
            let reason = if p.cancelled() {
                "cancelled".to_string()
            } else if cur.buttons != 0 {
                "user is holding a mouse button".to_string()
            } else if cur.mods != 0 {
                format!("user is holding {}", format_modifiers(cur.mods))
            } else if saw_motion {
                "user is actively moving the mouse".to_string()
            } else {
                "user input remained active".to_string()
            };
            return WarpQuietVerdict::Busy { waited, reason };
        }
        p.sleep(WARP_QUIET_STEP);
        cur = p.sample();
        let moved = (cur.x - anchor_x).abs() > 1 || (cur.y - anchor_y).abs() > 1;
        if moved {
            saw_motion = true;
            anchor_x = cur.x;
            anchor_y = cur.y;
            still_since = cur.t;
        }
        if cur.buttons != 0 {
            saw_button = true;
            anchor_x = cur.x;
            anchor_y = cur.y;
            still_since = cur.t;
        }
        if cur.mods != 0 {
            last_mod_down_t = Some(cur.t);
        }
    }
}

/// Raw `LASTINPUTINFO.dwTime` tick of the user's last physical mouse/keyboard event.
pub fn last_hardware_input_tick() -> Option<u32> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut lii = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe { GetLastInputInfo(&mut lii) }.as_bool().then_some(lii.dwTime)
}

/// Milliseconds elapsed since the user's last physical mouse or keyboard event.
pub fn hardware_idle_ms() -> u64 {
    use windows::Win32::System::SystemInformation::GetTickCount;
    last_hardware_input_tick().map_or(u64::MAX, |dw| u64::from(unsafe { GetTickCount() }.wrapping_sub(dw)))
}

struct UserWarpProbe {
    start: Instant,
}

impl WarpProbe for UserWarpProbe {
    fn sample(&mut self) -> WarpSample {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, VIRTUAL_KEY, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
        };
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut p = POINT::default();
        let _ = unsafe { GetCursorPos(&mut p) };
        let down = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0;
        let buttons = [(VK_LBUTTON, LEFT), (VK_RBUTTON, RIGHT), (VK_MBUTTON, MIDDLE)]
            .into_iter()
            .filter(|&(vk, _)| down(vk))
            .fold(0, |b, (_, bit)| b | bit);
        WarpSample {
            t: self.start.elapsed(),
            x: p.x,
            y: p.y,
            buttons,
            mods: held_modifiers_now(),
            hw_idle_ms: hardware_idle_ms(),
        }
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    fn cancelled(&self) -> bool {
        crate::workers::is_cancelled()
    }
}

/// Pre-warp cursor + modifier quiet guard on the user's live desktop.
pub fn yield_for_warp() -> WarpQuietVerdict {
    let v = wait_for_warp_quiet(&mut UserWarpProbe { start: Instant::now() });
    match &v {
        WarpQuietVerdict::Clear { waited, .. } if waited.is_zero() => {}
        WarpQuietVerdict::Clear { waited, reason } => {
            crate::log!("warp guard: waited {} ms ({reason})", waited.as_millis());
        }
        WarpQuietVerdict::Busy { waited, reason } => {
            crate::log!("warp guard: refused after {} ms ({reason})", waited.as_millis());
        }
    }
    v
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

    struct ModScript<F: Fn(u64) -> u8> {
        at: F,
        now: Duration,
        sleeps: Vec<Duration>,
    }
    impl<F: Fn(u64) -> u8> ModScript<F> {
        fn new(at: F) -> Self {
            Self { at, now: Duration::ZERO, sleeps: Vec::new() }
        }
    }
    impl<F: Fn(u64) -> u8> Modifiers for ModScript<F> {
        fn held(&mut self) -> u8 {
            (self.at)(self.now.as_millis() as u64)
        }
        fn elapsed(&self) -> Duration {
            self.now
        }
        fn sleep(&mut self, d: Duration) {
            self.sleeps.push(d);
            self.now += d;
        }
    }

    #[test]
    fn modifiers_clear_adds_zero_wait() {
        let mut s = ModScript::new(|_| 0);
        assert_eq!(wait_for_modifiers_clear(&mut s), ModVerdict::Clear);
        assert!(s.sleeps.is_empty(), "zero sleep when no modifier is held");
    }

    #[test]
    fn brief_alt_tab_waits_for_release_plus_settle_before_posting() {
        // Simulates user holding Alt for 120 ms (e.g. Alt+Tab) right as agent tries to post Enter.
        let mut s = ModScript::new(|t| if t < 120 { MOD_ALT } else { 0 });
        assert_eq!(
            wait_for_modifiers_clear(&mut s),
            ModVerdict::Released { seen: MOD_ALT, waited: ms(120) + MOD_SETTLE }
        );
    }

    #[test]
    fn re_pressed_modifier_during_settle_keeps_waiting() {
        // User releases Alt at 50 ms, then presses Ctrl from 60..95 ms during the settle window.
        let mut s = ModScript::new(|t| if t < 50 { MOD_ALT } else if (60..95).contains(&t) { MOD_CTRL } else { 0 });
        let v = wait_for_modifiers_clear(&mut s);
        assert_eq!(
            v,
            ModVerdict::Released { seen: MOD_ALT | MOD_CTRL, waited: ms(95) + MOD_SETTLE }
        );
    }

    #[test]
    fn continuously_held_modifier_refuses_instead_of_colliding() {
        let mut s = ModScript::new(|_| MOD_CTRL | MOD_SHIFT);
        assert_eq!(
            wait_for_modifiers_clear(&mut s),
            ModVerdict::StillHeld { still_held: MOD_CTRL | MOD_SHIFT, waited: MOD_MAX_WAIT }
        );
        assert_eq!(format_modifiers(MOD_CTRL | MOD_ALT | MOD_SHIFT | MOD_WIN), "Ctrl+Alt+Shift+Win");
    }

    struct WarpScript<F: Fn(u64) -> (i32, i32, u8, u8, u64)> {
        at: F,
        now: Duration,
        sleeps: Vec<Duration>,
    }

    impl<F: Fn(u64) -> (i32, i32, u8, u8, u64)> WarpScript<F> {
        fn new(at: F) -> Self {
            Self { at, now: Duration::ZERO, sleeps: Vec::new() }
        }
    }

    impl<F: Fn(u64) -> (i32, i32, u8, u8, u64)> WarpProbe for WarpScript<F> {
        fn sample(&mut self) -> WarpSample {
            let (x, y, buttons, mods, hw_idle_ms) = (self.at)(self.now.as_millis() as u64);
            WarpSample { t: self.now, x, y, buttons, mods, hw_idle_ms }
        }
        fn sleep(&mut self, d: Duration) {
            self.sleeps.push(d);
            self.now += d;
        }
    }

    #[test]
    fn warp_guard_idle_desktop_fires_with_zero_sleep() {
        let mut s = WarpScript::new(|_| (500, 300, UP, 0, 250));
        assert_eq!(
            wait_for_warp_quiet(&mut s),
            WarpQuietVerdict::Clear { waited: Duration::ZERO, reason: "idle" }
        );
        assert!(s.sleeps.is_empty());
    }

    #[test]
    fn warp_guard_never_fires_mid_move_on_cruising_mouse() {
        // User moves mouse steadily at 2 px/ms for 220 ms, then stops at (940, 300).
        let mut s = WarpScript::new(|t| {
            if t < 220 {
                (500 + (t as i32) * 2, 300, UP, 0, 0)
            } else {
                (940, 300, UP, 0, t - 220)
            }
        });
        assert_eq!(
            wait_for_warp_quiet(&mut s),
            WarpQuietVerdict::Clear {
                waited: ms(220) + WARP_STILL_AFTER_MOTION,
                reason: "mouse_settled",
            }
        );
    }

    #[test]
    fn warp_guard_allows_typing_in_powershell_and_waits_for_shift_release() {
        // Plain typing (no modifiers, mouse untouched, hw_idle_ms=10) clears after 15 ms probe.
        let mut plain = WarpScript::new(|_| (400, 400, UP, 0, 10));
        assert_eq!(
            wait_for_warp_quiet(&mut plain),
            WarpQuietVerdict::Clear { waited: WARP_STILL_TYPING_ONLY, reason: "keyboard_only" }
        );

        // Typing uppercase / pipe with Shift held 0..60 ms waits for Shift release + 30 ms settle.
        let mut shifted = WarpScript::new(|t| (400, 400, UP, if t < 60 { MOD_SHIFT } else { 0 }, 5));
        assert_eq!(
            wait_for_warp_quiet(&mut shifted),
            WarpQuietVerdict::Clear { waited: ms(85), reason: "modifiers_released" }
        );
    }

    #[test]
    fn warp_guard_waits_out_human_alt_tab_and_refuses_nonstop_drag() {
        // Human holds Alt in Alt+Tab switcher for 1100 ms, then releases.
        let mut alt_tab = WarpScript::new(|t| (600, 500, UP, if t < 1_100 { MOD_ALT } else { 0 }, 0));
        assert_eq!(
            wait_for_warp_quiet(&mut alt_tab),
            WarpQuietVerdict::Clear { waited: ms(1_125), reason: "modifiers_released" }
        );

        // User drags continuously past WARP_QUIET_MAX_WAIT: refuses cleanly without yanking cursor.
        let mut drag = WarpScript::new(|t| (100 + t as i32, 200, LEFT, 0, 0));
        assert_eq!(
            wait_for_warp_quiet(&mut drag),
            WarpQuietVerdict::Busy {
                waited: WARP_QUIET_MAX_WAIT,
                reason: "user is holding a mouse button".into(),
            }
        );
    }
}

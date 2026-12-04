//! UI change tracking: out-of-context WinEvents per watched process bump a generation counter for
//! the top-level window they come from. UIA providers raise these too (UIA-to-MSAA bridge), so a
//! cached snapshot stays valid until the generation moves.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Threading::{
    AttachThreadInput, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, GetCurrentThreadId, INFINITE,
    OpenProcess, PROCESS_SYNCHRONIZE, ResetEvent, SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
    WaitForSingleObject,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_END, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND,
    GA_ROOT, GetAncestor, GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, KillTimer, MSG, OBJID_CARET, OBJID_CURSOR, OBJID_WINDOW, PostThreadMessageW, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    SetForegroundWindow, SetTimer, SetWindowPos, TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP,
    WM_TIMER,
};
use windows::core::PCWSTR;

#[derive(Default)]
struct Changes {
    /// Change generation per top-level window (UI events and our own actions).
    gens: HashMap<isize, u64>,
    /// Time of the last UI event per top-level window.
    last: HashMap<isize, Instant>,
    /// When our last action on a window started.
    acted: HashMap<isize, Instant>,
    /// Threads in `wait_change`: the window each waits on and the event that wakes it.
    waiting: Vec<(isize, isize)>,
}

impl Changes {
    /// A window changed: count it and wake the threads waiting on it.
    fn bump(&mut self, key: isize) {
        *self.gens.entry(key).or_insert(0) += 1;
        for (_, event) in self.waiting.iter().filter(|(k, _)| *k == key) {
            unsafe {
                let _ = SetEvent(HANDLE(*event as *mut core::ffi::c_void));
            }
        }
    }
}

/// A thread's way to sleep until a change wakes it or a time passes: an event and a
/// high-resolution timer (a condvar's timeout rounds up to the 15.6 ms clock tick).
struct Waker {
    event: HANDLE,
    timer: HANDLE,
}

impl Waker {
    fn new() -> Option<Waker> {
        unsafe {
            let event = CreateEventW(None, false, false, PCWSTR::null()).ok()?;
            match CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) {
                Ok(timer) => Some(Waker { event, timer }),
                Err(_) => {
                    let _ = CloseHandle(event);
                    None
                }
            }
        }
    }

    /// Until the event is set or `d` has passed.
    fn sleep(&self, d: Duration) {
        // A relative due time: negative, in 100 ns units.
        let due = -((d.as_nanos() / 100).max(1) as i64);
        unsafe {
            if SetWaitableTimer(self.timer, &due, 0, None, None, false).is_ok() {
                let _ = WaitForMultipleObjects(&[self.event, self.timer], false, INFINITE);
            } else {
                let _ = WaitForSingleObject(self.event, d.as_millis().max(1) as u32);
            }
        }
    }
}

impl Drop for Waker {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.timer);
        }
    }
}

thread_local! {
    static WAKER: Option<Waker> = Waker::new();
}

struct Tracker {
    thread: u32,
    watched: Mutex<HashSet<u32>>,
    /// Processes whose hook is installed (events from then on are seen).
    hooked: Mutex<HashSet<u32>>,
    changes: Mutex<Changes>,
}

static TRACKER: OnceLock<Tracker> = OnceLock::new();

const WM_WATCH: u32 = WM_APP + 7;
const WM_SWEEP: u32 = WM_APP + 8;
const WM_GUARD: u32 = WM_APP + 9;

/// A just-launched process: its windows are held off the screen and kept from the foreground.
struct Guard {
    until: Instant,
    /// The window in front when the launch began; it gets the foreground back.
    front: isize,
    /// Times one of its windows was moved off the screen.
    moved: u32,
    /// Whether it took the foreground, and where the foreground ended up.
    took: Front,
}

/// A guarded process and the foreground.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Front {
    /// It never took it.
    Untouched,
    /// It took it and the window that had it has it again.
    Returned,
    /// It took it and kept it: the window that had it could not be given it back.
    Kept,
}

static GUARDS: std::sync::LazyLock<Mutex<HashMap<u32, Guard>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

fn desktop() -> RECT {
    unsafe {
        let (x, y) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
        RECT { left: x, top: y, right: x + GetSystemMetrics(SM_CXVIRTUALSCREEN), bottom: y + GetSystemMetrics(SM_CYVIRTUALSCREEN) }
    }
}

fn move_off_screen(h: HWND) {
    unsafe {
        let _ = SetWindowPos(h, None, crate::win::PARK_X, crate::win::PARK_Y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    }
}

/// A top-level window of a guarded launch showed up or moved: put it back off the screen.
fn hold_off_screen(h: HWND) {
    let mut guards = GUARDS.lock().unwrap();
    let Some(g) = guards.get_mut(&pid_of(h)).filter(|g| Instant::now() < g.until) else { return };
    let mut rect = RECT::default();
    unsafe {
        if GetWindowRect(h, &mut rect).is_err() {
            return;
        }
        if should_park(rect, desktop(), IsWindowVisible(h).as_bool(), IsIconic(h).as_bool()) {
            move_off_screen(h);
            g.moved += 1;
        }
    }
}

unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _event: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    let mut guards = GUARDS.lock().unwrap();
    let Some(g) = guards.get_mut(&pid_of(hwnd)).filter(|g| Instant::now() < g.until) else { return };
    let front = HWND(g.front as *mut core::ffi::c_void);
    let back = g.front != 0 && unsafe { IsWindow(Some(front)).as_bool() && give_foreground(front) };
    g.took = if back { Front::Returned } else { Front::Kept };
    let who = |h: HWND| crate::win::exe_name(&crate::win::process_path(pid_of(h)));
    let now = unsafe { GetForegroundWindow() };
    crate::log!("guard: {} took the foreground; it was with {:?} {}; given back: {back}; now with {:?} {}", who(hwnd), front.0, who(front), now.0, who(now));
    move_off_screen(hwnd);
}

/// Hand the foreground to `to`. A background process may not set it, but a thread sharing the
/// input state of the thread that has it may; the two are attached only for the call.
unsafe fn give_foreground(to: HWND) -> bool {
    unsafe {
        let theirs = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let ours = GetCurrentThreadId();
        let attached = theirs != 0 && theirs != ours && AttachThreadInput(ours, theirs, true).as_bool();
        let _ = SetForegroundWindow(to);
        if attached {
            let _ = AttachThreadInput(ours, theirs, false);
        }
        GetForegroundWindow() == to
    }
}

/// The window in front before a launch. Taken before the process starts: by the time its pid is
/// known, the app may already be in front itself.
#[derive(Clone, Copy, Debug)]
pub struct Before(isize);

pub fn before_launch() -> Before {
    Before(unsafe { GetForegroundWindow() }.0 as isize)
}

/// Guard a process that was just started, for `time`: its windows stay off the screen and the
/// foreground goes back to the window that had it before the launch if the process takes it.
pub fn guard(pid: u32, Before(front): Before, time: Duration) {
    {
        let mut guards = GUARDS.lock().unwrap();
        let now = Instant::now();
        guards.retain(|_, g| g.until > now);
        guards.insert(pid, Guard { until: now + time, front, moved: 0, took: Front::Untouched });
    }
    watch(pid);
    unsafe {
        let _ = PostThreadMessageW(tracker().thread, WM_GUARD, WPARAM(0), LPARAM(0));
    }
}

/// How long the foreground hook is still needed: until the last guard ends; None once all have.
fn guard_left(guards: &HashMap<u32, Guard>, now: Instant) -> Option<Duration> {
    guards.values().map(|g| g.until).max().filter(|u| *u > now).map(|u| u - now)
}

/// On the hook thread (UnhookWinEvent works only there): install the foreground hook while a
/// guard lasts, with a timer for when the last one ends, and remove both once none is left.
unsafe fn follow_guards(hook: &mut HWINEVENTHOOK, timer: &mut usize) {
    let left = guard_left(&GUARDS.lock().unwrap(), Instant::now());
    unsafe {
        match left {
            Some(left) => {
                if hook.is_invalid() {
                    *hook = SetWinEventHook(
                        EVENT_SYSTEM_FOREGROUND,
                        EVENT_SYSTEM_FOREGROUND,
                        None,
                        Some(on_foreground),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                    );
                }
                // Passing the running timer's id moves it instead of adding another.
                *timer = SetTimer(None, *timer, left.as_millis() as u32 + 1, None);
            }
            None => {
                if !hook.is_invalid() {
                    let _ = UnhookWinEvent(*hook);
                    *hook = HWINEVENTHOOK::default();
                }
                if *timer != 0 {
                    let _ = KillTimer(None, *timer);
                    *timer = 0;
                }
            }
        }
    }
}

/// What a guarded launch did that the agent should know (once).
pub fn guard_note(pid: u32) -> Option<String> {
    let mut guards = GUARDS.lock().unwrap();
    let g = guards.get_mut(&pid)?;
    let mut parts = Vec::new();
    match std::mem::replace(&mut g.took, Front::Untouched) {
        Front::Untouched => {}
        Front::Returned => parts.push("it took the foreground when it started and cua-mcp gave it back (target isolate runs apps like this where they cannot)".to_string()),
        Front::Kept => parts.push("it took the foreground when it started and cua-mcp could not hand it back: the user may need to click their window again".to_string()),
    }
    if g.moved > 0 {
        parts.push(format!("it put a window on the screen {} time(s) and cua-mcp moved it back off-screen", g.moved));
        g.moved = 0;
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}
/// While hooks are installed, processes that exited are looked for this often.
const SWEEP_MS: u32 = 30_000;

/// A process's hook and a handle that tells when the process exits (invalid if it cannot be opened).
type Hook = (HWINEVENTHOOK, HANDLE);

/// Unhook processes that exited and drop what was kept for windows that no longer exist.
fn sweep_now(hooks: &mut HashMap<u32, Hook>) {
    let exited: Vec<u32> = hooks
        .iter()
        .filter(|(_, (_, p))| !p.is_invalid() && unsafe { WaitForSingleObject(*p, 0) } == WAIT_OBJECT_0)
        .map(|(pid, _)| *pid)
        .collect();
    let Some(t) = TRACKER.get() else { return };
    for pid in exited {
        if let Some((h, p)) = hooks.remove(&pid) {
            unsafe {
                let _ = UnhookWinEvent(h);
                let _ = CloseHandle(p);
            }
        }
        t.hooked.lock().unwrap().remove(&pid);
        t.watched.lock().unwrap().remove(&pid);
    }
    let window = |k: &isize| unsafe { IsWindow(Some(HWND(*k as *mut core::ffi::c_void))).as_bool() };
    let mut c = t.changes.lock().unwrap();
    c.gens.retain(|k, _| window(k));
    c.last.retain(|k, _| window(k));
    c.acted.retain(|k, _| window(k));
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, _event: u32, hwnd: HWND, id_object: i32, _: i32, _: u32, _: u32) {
    if hwnd.is_invalid() || id_object == OBJID_CURSOR.0 || id_object == OBJID_CARET.0 {
        return;
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let key = if root.is_invalid() { hwnd.0 as isize } else { root.0 as isize };
    if (_event == EVENT_OBJECT_SHOW || _event == EVENT_OBJECT_LOCATIONCHANGE) && id_object == OBJID_WINDOW.0 && root == hwnd {
        hold_off_screen(hwnd);
    }
    if let Some(t) = TRACKER.get() {
        let mut c = t.changes.lock().unwrap();
        c.last.insert(key, Instant::now());
        c.bump(key);
    }
}

fn tracker() -> &'static Tracker {
    TRACKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("winevents".into())
            .spawn(move || unsafe {
                let mut msg = MSG::default();
                // Create the queue before announcing the thread id.
                let _ = windows::Win32::UI::WindowsAndMessaging::PeekMessageW(&mut msg, None, 0, 0, windows::Win32::UI::WindowsAndMessaging::PM_NOREMOVE);
                let _ = tx.send(GetCurrentThreadId());
                let mut hooks: HashMap<u32, Hook> = HashMap::new();
                let mut timer = 0usize;
                let mut foreground = HWINEVENTHOOK::default();
                let mut guard_timer = 0usize;
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    if msg.message == WM_WATCH {
                        let pid = msg.wParam.0 as u32;
                        let h = SetWinEventHook(
                            EVENT_OBJECT_CREATE,
                            EVENT_OBJECT_END,
                            None,
                            Some(on_event),
                            pid,
                            0,
                            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                        );
                        if let Some(t) = TRACKER.get() {
                            if h.is_invalid() {
                                t.watched.lock().unwrap().remove(&pid);
                            } else {
                                hooks.insert(pid, (h, OpenProcess(PROCESS_SYNCHRONIZE, false, pid).unwrap_or_default()));
                                t.hooked.lock().unwrap().insert(pid);
                                if timer == 0 {
                                    timer = SetTimer(None, 0, SWEEP_MS, None);
                                }
                            }
                        }
                        continue;
                    }
                    let thread_timer = msg.message == WM_TIMER && msg.hwnd.is_invalid();
                    if msg.message == WM_GUARD || (thread_timer && guard_timer != 0 && msg.wParam.0 == guard_timer) {
                        follow_guards(&mut foreground, &mut guard_timer);
                        continue;
                    }
                    if msg.message == WM_SWEEP || thread_timer {
                        sweep_now(&mut hooks);
                        if hooks.is_empty() && timer != 0 {
                            let _ = KillTimer(None, timer);
                            timer = 0;
                        }
                        continue;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .expect("spawn winevents");
        let thread = rx.recv().unwrap_or(0);
        Tracker {
            thread,
            watched: Mutex::new(HashSet::new()),
            hooked: Mutex::new(HashSet::new()),
            changes: Mutex::new(Changes::default()),
        }
    })
}

/// Start tracking changes in a process (idempotent).
pub fn watch(pid: u32) {
    let t = tracker();
    if t.watched.lock().unwrap().insert(pid) {
        unsafe {
            let _ = PostThreadMessageW(t.thread, WM_WATCH, WPARAM(pid as usize), LPARAM(0));
        }
    }
}

/// A window of a guarded launch must leave the screen: it is shown, not minimized, and some of it
/// lies on the desktop.
pub fn should_park(rect: RECT, screen: RECT, visible: bool, minimized: bool) -> bool {
    visible && !minimized && rect.left < screen.right && rect.right > screen.left && rect.top < screen.bottom && rect.bottom > screen.top
}

/// Look now for processes that exited (a target went away).
pub fn sweep() {
    if let Some(t) = TRACKER.get() {
        unsafe {
            let _ = PostThreadMessageW(t.thread, WM_SWEEP, WPARAM(0), LPARAM(0));
        }
    }
}

/// True once events from this process are being received.
pub fn hooked(pid: u32) -> bool {
    tracker().hooked.lock().unwrap().contains(&pid)
}

/// Current change generation of a top-level window.
pub fn generation(h: HWND) -> u64 {
    tracker().changes.lock().unwrap().gens.get(&(h.0 as isize)).copied().unwrap_or(0)
}

/// Our action on a window starts now (events from here on are its effects).
pub fn acting(h: HWND) {
    tracker().changes.lock().unwrap().acted.insert(h.0 as isize, Instant::now());
}

/// Time of the last UI event from a window.
pub fn last_event(h: HWND) -> Option<Instant> {
    tracker().changes.lock().unwrap().last.get(&(h.0 as isize)).copied()
}

/// When our last action on a window started.
pub fn acted_at(h: HWND) -> Option<Instant> {
    tracker().changes.lock().unwrap().acted.get(&(h.0 as isize)).copied()
}

/// Mark a window changed (after our own actions).
pub fn bump(h: HWND) {
    tracker().changes.lock().unwrap().bump(h.0 as isize);
}

/// Wait until the change generation of `h` moves past `seen`, at most `timeout`; the generation
/// then. A UI event or `bump` of that window ends the wait at once.
pub fn wait_change(h: HWND, seen: u64, timeout: Duration) -> u64 {
    let t = tracker();
    let key = h.0 as isize;
    let deadline = Instant::now() + timeout;
    WAKER.with(|w| {
        let mut c = t.changes.lock().unwrap();
        loop {
            let g = c.gens.get(&key).copied().unwrap_or(0);
            let now = Instant::now();
            if g != seen || now >= deadline {
                return g;
            }
            let Some(w) = w else {
                drop(c);
                std::thread::sleep(deadline - now);
                c = t.changes.lock().unwrap();
                continue;
            };
            // Registered under the same lock that bumps, so no change slips between look and sleep.
            let me = w.event.0 as isize;
            unsafe {
                let _ = ResetEvent(w.event);
            }
            c.waiting.push((key, me));
            drop(c);
            w.sleep(deadline - now);
            c = t.changes.lock().unwrap();
            c.waiting.retain(|(_, e)| *e != me);
        }
    })
}

/// When the window counts as settled: `quiet` after its last UI event since `start`, or
/// `first` after `start` if no event came at all.
pub fn quiet_until(last: Option<Instant>, start: Instant, first: Duration, quiet: Duration) -> Instant {
    match last.filter(|l| *l >= start) {
        Some(l) => l + quiet,
        None => start + first,
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settles_a_quiet_period_after_the_last_event() {
        let t0 = Instant::now();
        let (first, quiet) = (Duration::from_millis(100), Duration::from_millis(30));
        assert_eq!(quiet_until(None, t0, first, quiet), t0 + first, "no event: wait for a first one");
        let e = t0 + Duration::from_millis(5);
        assert_eq!(quiet_until(Some(e), t0, first, quiet), e + quiet);
        let before = t0.checked_sub(Duration::from_millis(50)).unwrap();
        assert_eq!(quiet_until(Some(before), t0, first, quiet), t0 + first, "events before the action do not count");
    }
}

#[cfg(test)]
mod wait_tests {
    use super::*;

    /// A window key no real window uses: only these tests change its generation.
    fn fake(n: usize) -> HWND {
        HWND((0x7ffe_0000 + n * 4) as *mut core::ffi::c_void)
    }

    fn bump_later(key: isize, after: Duration) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            std::thread::sleep(after);
            bump(HWND(key as *mut core::ffi::c_void));
        })
    }

    #[test]
    fn a_change_wakes_the_wait_at_once() {
        let h = fake(1);
        let seen = generation(h);
        let t = Instant::now();
        let bumper = bump_later(h.0 as isize, Duration::from_millis(20));
        let now = wait_change(h, seen, Duration::from_secs(5));
        let took = t.elapsed();
        bumper.join().unwrap();
        assert_eq!(now, seen + 1);
        assert!(took >= Duration::from_millis(20) && took < Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn a_change_made_before_the_wait_ends_it_at_once() {
        let h = fake(2);
        let seen = generation(h);
        bump(h);
        let t = Instant::now();
        assert_eq!(wait_change(h, seen, Duration::from_secs(5)), seen + 1);
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    }

    #[test]
    fn without_a_change_the_wait_ends_at_its_timeout() {
        let h = fake(3);
        let seen = generation(h);
        let t = Instant::now();
        assert_eq!(wait_change(h, seen, Duration::from_millis(30)), seen);
        let took = t.elapsed();
        assert!(took >= Duration::from_millis(30) && took < Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn a_change_of_another_window_does_not_end_the_wait() {
        let (h, other) = (fake(4), fake(5));
        let seen = generation(h);
        let t = Instant::now();
        let bumper = bump_later(other.0 as isize, Duration::from_millis(5));
        assert_eq!(wait_change(h, seen, Duration::from_millis(60)), seen);
        let took = t.elapsed();
        bumper.join().unwrap();
        assert!(took >= Duration::from_millis(60), "{took:?}");
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    const SCREEN: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };

    #[test]
    fn a_shown_window_on_the_desktop_is_parked() {
        assert!(should_park(RECT { left: 300, top: 300, right: 700, bottom: 700 }, SCREEN, true, false));
        assert!(should_park(RECT { left: -390, top: 10, right: 10, bottom: 410 }, SCREEN, true, false), "partly on screen");
    }

    #[test]
    fn a_guarded_launch_reports_what_it_did_once() {
        let pid = u32::MAX - 7;
        GUARDS.lock().unwrap().insert(pid, Guard { until: Instant::now() + Duration::from_secs(5), front: 0, moved: 2, took: Front::Returned });
        let note = guard_note(pid).unwrap_or_default();
        assert!(note.contains("took the foreground") && note.contains("gave it back") && note.contains("2 time(s)"), "{note}");
        assert_eq!(guard_note(pid), None, "told once");
        assert_eq!(guard_note(pid - 1), None, "not guarded");
        GUARDS.lock().unwrap().remove(&pid);
    }

    #[test]
    fn a_foreground_that_could_not_be_returned_is_not_reported_as_returned() {
        let pid = u32::MAX - 9;
        GUARDS.lock().unwrap().insert(pid, Guard { until: Instant::now() + Duration::from_secs(5), front: 0, moved: 0, took: Front::Kept });
        let note = guard_note(pid).unwrap_or_default();
        assert!(note.contains("took the foreground") && !note.contains("gave it back"), "{note}");
        GUARDS.lock().unwrap().remove(&pid);
    }

    #[test]
    fn the_foreground_hook_is_kept_until_the_last_guard_ends() {
        let now = Instant::now();
        let guard = |left_ms: i64| {
            let until = if left_ms >= 0 { now + Duration::from_millis(left_ms as u64) } else { now.checked_sub(Duration::from_millis(-left_ms as u64)).unwrap() };
            Guard { until, front: 0, moved: 0, took: Front::Untouched }
        };
        let mut guards = HashMap::new();
        assert_eq!(guard_left(&guards, now), None, "no launch guarded: no hook");
        guards.insert(1, guard(-50));
        assert_eq!(guard_left(&guards, now), None, "every guard expired: unhook");
        guards.insert(2, guard(4000));
        guards.insert(3, guard(9000));
        assert_eq!(guard_left(&guards, now), Some(Duration::from_millis(9000)), "kept until the last one ends");
        guards.remove(&3);
        assert_eq!(guard_left(&guards, now), Some(Duration::from_millis(4000)));
        assert_eq!(guard_left(&guards, now + Duration::from_millis(4000)), None, "unhooked once it ends");
    }

    #[test]
    fn parked_hidden_or_minimized_windows_are_left_alone() {
        let parked = RECT { left: -12000, top: -12000, right: -11600, bottom: -11600 };
        assert!(!should_park(parked, SCREEN, true, false));
        assert!(!should_park(RECT { left: 300, top: 300, right: 700, bottom: 700 }, SCREEN, false, false), "hidden");
        assert!(!should_park(RECT { left: 300, top: 300, right: 700, bottom: 700 }, SCREEN, true, true), "minimized");
    }
}

//! UI change tracking: out-of-context WinEvents per watched process bump a generation counter for
//! the top-level window they come from. UIA providers raise these too (UIA-to-MSAA bridge), so a
//! cached snapshot stays valid until the generation moves. Which child windows raised them is kept
//! too, so a look can read only those again.

use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Threading::{
    AttachThreadInput, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, GetCurrentThreadId, INFINITE,
    OpenProcess, PROCESS_SYNCHRONIZE, ResetEvent, SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
    WaitForSingleObject,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_END, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_PARENTCHANGE, EVENT_OBJECT_REORDER, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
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
    /// What changed per top-level window since its last look (`take_dirty`).
    dirty: HashMap<isize, DirtyWindow>,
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

    /// Our own action on a top-level window: what it changed is unknown, so the next look is whole.
    fn acted_on(&mut self, key: isize) {
        self.dirty.insert(key, DirtyWindow::unknown());
        self.bump(key);
    }

    /// A UI event from `hwnd`, a window under the top-level window `root` (or `root` itself).
    fn event(&mut self, root: isize, hwnd: isize, event: u32) {
        self.last.insert(root, Instant::now());
        self.dirty.entry(root).or_insert_with(DirtyWindow::unknown).note(root, hwnd, event);
        self.bump(root);
    }

    /// What changed in `root` since the last call for it; from then on its events are followed.
    fn take_dirty(&mut self, root: isize) -> Dirty {
        match self.dirty.insert(root, DirtyWindow::default()) {
            None => Dirty::Full,
            Some(d) => d.into(),
        }
    }

    /// Atomically read `root`'s generation and take what changed since the last look.
    fn take_dirty_with_generation(&mut self, root: isize) -> (u64, Dirty) {
        let generation = self.gens.get(&root).copied().unwrap_or(0);
        (generation, self.take_dirty(root))
    }
}

/// What changed in a top-level window since its last look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dirty {
    /// No UI event came.
    Clean,
    /// Only these child windows raised events (sorted).
    Partial(Vec<HWND>),
    /// The window itself or its structure changed, too many children did, or it was not followed.
    Full,
}

/// Distinct dirty children a window may have before it is read whole again.
const MAX_DIRTY_CHILDREN: usize = 8;

/// Events of one top-level window since its last look.
#[derive(Default, Debug)]
struct DirtyWindow {
    full: bool,
    children: HashSet<isize>,
}

impl DirtyWindow {
    /// Events that came before the window was followed: what they changed is unknown.
    fn unknown() -> DirtyWindow {
        DirtyWindow { full: true, children: HashSet::new() }
    }

    fn note(&mut self, root: isize, hwnd: isize, event: u32) {
        if self.full || (!structural(event) && self.children.contains(&hwnd)) {
            return;
        }
        if hwnd == root || structural(event) || self.children.len() >= MAX_DIRTY_CHILDREN {
            self.full = true;
            self.children.clear();
        } else {
            self.children.insert(hwnd);
        }
    }
}

impl From<DirtyWindow> for Dirty {
    fn from(d: DirtyWindow) -> Dirty {
        if d.full {
            return Dirty::Full;
        }
        if d.children.is_empty() {
            return Dirty::Clean;
        }
        let mut v: Vec<isize> = d.children.into_iter().collect();
        v.sort_unstable();
        Dirty::Partial(v.into_iter().map(|h| HWND(h as *mut core::ffi::c_void)).collect())
    }
}

/// Events that add, remove, show, hide or move objects in the tree: the window's structure changed.
fn structural(event: u32) -> bool {
    [
        EVENT_OBJECT_CREATE,
        EVENT_OBJECT_DESTROY,
        EVENT_OBJECT_SHOW,
        EVENT_OBJECT_HIDE,
        EVENT_OBJECT_REORDER,
        EVENT_OBJECT_PARENTCHANGE,
        EVENT_OBJECT_CLOAKED,
        EVENT_OBJECT_UNCLOAKED,
    ]
    .contains(&event)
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
    /// Last flush request the hook thread got to, and how waiters hear of it.
    flushed: Mutex<u64>,
    caught_up: Condvar,
    /// Serializes flush sequence assignment with `PostThreadMessageW(WM_FLUSH)` so sequences arrive in order.
    flush_send: Mutex<u64>,
}

static TRACKER: OnceLock<Tracker> = OnceLock::new();

const WM_WATCH: u32 = WM_APP + 7;
const WM_SWEEP: u32 = WM_APP + 8;
const WM_GUARD: u32 = WM_APP + 9;
const WM_FLUSH: u32 = WM_APP + 10;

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
    let pid = pid_of(h);
    let active = {
        let guards = GUARDS.lock().unwrap();
        guards.get(&pid).is_some_and(|g| Instant::now() < g.until)
    };
    if !active {
        return;
    }
    let mut rect = RECT::default();
    let moved = unsafe {
        if GetWindowRect(h, &mut rect).is_err() {
            return;
        }
        if should_park(rect, desktop(), IsWindowVisible(h).as_bool(), IsIconic(h).as_bool()) {
            move_off_screen(h);
            true
        } else {
            false
        }
    };
    if moved {
        let mut guards = GUARDS.lock().unwrap();
        if let Some(g) = guards.get_mut(&pid) {
            g.moved += 1;
        }
    }
}

unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _event: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    let pid = pid_of(hwnd);
    let front_raw = {
        let guards = GUARDS.lock().unwrap();
        match guards.get(&pid).filter(|g| Instant::now() < g.until) {
            Some(g) => g.front,
            None => return,
        }
    };
    let front = HWND(front_raw as *mut core::ffi::c_void);
    let back = front_raw != 0 && unsafe { IsWindow(Some(front)).as_bool() && give_foreground(front) };
    {
        let mut guards = GUARDS.lock().unwrap();
        if let Some(g) = guards.get_mut(&pid) {
            g.took = if back { Front::Returned } else { Front::Kept };
        }
    }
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
    let live: Option<HashSet<u32>> = hooks
        .values()
        .any(|(_, p)| p.is_invalid())
        .then(|| crate::win::running_processes().into_iter().map(|(pid, _)| pid).collect());
    let exited: Vec<u32> = hooks
        .iter()
        .filter(|(pid, (_, p))| {
            if p.is_invalid() {
                live.as_ref().is_some_and(|set| !set.contains(pid))
            } else {
                unsafe { WaitForSingleObject(*p, 0) == WAIT_OBJECT_0 }
            }
        })
        .map(|(pid, _)| *pid)
        .collect();
    let Some(t) = TRACKER.get() else { return };
    for pid in exited {
        if let Some((h, p)) = hooks.remove(&pid) {
            unsafe {
                let _ = UnhookWinEvent(h);
                if !p.is_invalid() {
                    let _ = CloseHandle(p);
                }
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
    c.dirty.retain(|k, _| window(k));
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, event: u32, hwnd: HWND, id_object: i32, _: i32, _: u32, _: u32) {
    if hwnd.is_invalid() || id_object == OBJID_CURSOR.0 || id_object == OBJID_CARET.0 {
        return;
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    if (event == EVENT_OBJECT_SHOW || event == EVENT_OBJECT_LOCATIONCHANGE) && id_object == OBJID_WINDOW.0 && root == hwnd {
        hold_off_screen(hwnd);
    }
    record(event, hwnd, root);
}

/// Count an event against its top-level window. Whatever object of `hwnd` it names (the window,
/// its client area, an item), that object lies in `hwnd`'s own tree, so `hwnd` is what changed.
fn record(event: u32, hwnd: HWND, root: HWND) {
    let key = if root.is_invalid() { hwnd.0 as isize } else { root.0 as isize };
    if let Some(t) = TRACKER.get() {
        t.changes.lock().unwrap().event(key, hwnd.0 as isize, event);
    }
}

/// A UI event as the hook reports it (events of this process never reach the hook).
#[cfg(test)]
pub(crate) fn note_event(event: u32, hwnd: HWND) {
    tracker();
    record(event, hwnd, unsafe { GetAncestor(hwnd, GA_ROOT) });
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
                    if msg.message == WM_FLUSH {
                        // Out-of-context events queued before this message were handled before it.
                        if let Some(t) = TRACKER.get() {
                            let mut f = t.flushed.lock().unwrap();
                            *f = (*f).max(msg.wParam.0 as u64);
                            t.caught_up.notify_all();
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
            flushed: Mutex::new(0),
            caught_up: Condvar::new(),
            flush_send: Mutex::new(0),
        }
    })
}

/// Wait until the hook thread has handled the events already queued to it, at most `timeout`;
/// false if it did not get there in time.
pub fn flush(timeout: Duration) -> bool {
    let t = tracker();
    let n = {
        let mut seq = t.flush_send.lock().unwrap();
        let next = *seq + 1;
        if unsafe { PostThreadMessageW(t.thread, WM_FLUSH, WPARAM(next as usize), LPARAM(0)) }.is_err() {
            return false;
        }
        *seq = next;
        next
    };
    let deadline = Instant::now() + timeout;
    let mut f = t.flushed.lock().unwrap();
    while *f < n {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        f = t.caught_up.wait_timeout(f, deadline - now).unwrap().0;
    }
    true
}

/// What changed in a top-level window since the last call for it (Full the first time); the
/// generation moves with every event counted here.
#[allow(dead_code)]
pub fn take_dirty(root: HWND) -> Dirty {
    tracker().changes.lock().unwrap().take_dirty(root.0 as isize)
}

/// Atomically read `root`'s generation and take what changed since the last call for it.
pub fn take_dirty_with_generation(root: HWND) -> (u64, Dirty) {
    tracker().changes.lock().unwrap().take_dirty_with_generation(root.0 as isize)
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
    tracker().changes.lock().unwrap().acted_on(h.0 as isize);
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
mod dirty_tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_REORDER, EVENT_OBJECT_STATECHANGE,
    };

    const ROOT: isize = 0x100;

    fn h(v: isize) -> HWND {
        HWND(v as *mut core::ffi::c_void)
    }

    /// Changes of a window that was looked at once (its tracking starts then).
    fn looked_at() -> Changes {
        let mut c = Changes::default();
        assert_eq!(c.take_dirty(ROOT), Dirty::Full, "never looked at: read whole");
        c
    }

    #[test]
    fn a_window_that_was_never_looked_at_is_read_whole_and_then_clean() {
        let mut c = looked_at();
        assert_eq!(c.take_dirty(ROOT), Dirty::Clean, "nothing happened since the look");
    }

    #[test]
    fn events_before_the_first_look_make_it_whole() {
        let mut c = Changes::default();
        c.event(ROOT, 0x201, EVENT_OBJECT_NAMECHANGE);
        assert_eq!(c.take_dirty(ROOT), Dirty::Full, "what happened before tracking started is unknown");
        assert_eq!(c.take_dirty(ROOT), Dirty::Clean);
    }

    #[test]
    fn child_events_are_partial_and_taking_them_resets() {
        let mut c = looked_at();
        let g = c.gens.get(&ROOT).copied().unwrap_or(0);
        c.event(ROOT, 0x202, EVENT_OBJECT_NAMECHANGE);
        c.event(ROOT, 0x201, EVENT_OBJECT_STATECHANGE);
        c.event(ROOT, 0x202, EVENT_OBJECT_NAMECHANGE);
        assert_eq!(c.gens.get(&ROOT).copied(), Some(g + 3), "every event still moves the generation");
        assert!(c.last.contains_key(&ROOT));
        assert_eq!(c.take_dirty(ROOT), Dirty::Partial(vec![h(0x201), h(0x202)]));
        assert_eq!(c.take_dirty(ROOT), Dirty::Clean, "taken once");
    }

    #[test]
    fn our_own_action_makes_the_next_look_whole() {
        let mut c = looked_at();
        let g = c.gens.get(&ROOT).copied().unwrap_or(0);
        c.event(ROOT, 0x201, EVENT_OBJECT_NAMECHANGE);
        c.acted_on(ROOT);
        assert_eq!(c.gens.get(&ROOT).copied(), Some(g + 2));
        assert_eq!(c.take_dirty(ROOT), Dirty::Full, "an action may change what raises no event");
        assert_eq!(c.take_dirty(ROOT), Dirty::Clean);
    }

    #[test]
    fn structural_events_make_it_whole() {
        for event in [EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE, EVENT_OBJECT_REORDER] {
            let mut c = looked_at();
            c.event(ROOT, 0x201, EVENT_OBJECT_NAMECHANGE);
            c.event(ROOT, 0x202, event);
            c.event(ROOT, 0x203, EVENT_OBJECT_NAMECHANGE);
            assert_eq!(c.take_dirty(ROOT), Dirty::Full, "event {event:#x}");
            assert_eq!(c.take_dirty(ROOT), Dirty::Clean);
            c.event(ROOT, 0x201, EVENT_OBJECT_NAMECHANGE);
            c.event(ROOT, 0x201, event);
            assert_eq!(c.take_dirty(ROOT), Dirty::Full, "event {event:#x} of a child that was already dirty");
        }
    }

    #[test]
    fn an_event_of_the_window_itself_makes_it_whole() {
        let mut c = looked_at();
        c.event(ROOT, ROOT, EVENT_OBJECT_NAMECHANGE);
        assert_eq!(c.take_dirty(ROOT), Dirty::Full);
    }

    #[test]
    fn eight_dirty_children_are_partial_and_a_ninth_makes_it_whole() {
        let mut c = looked_at();
        for i in 0..8 {
            c.event(ROOT, 0x300 + i, EVENT_OBJECT_NAMECHANGE);
        }
        c.event(ROOT, 0x300, EVENT_OBJECT_NAMECHANGE);
        match c.take_dirty(ROOT) {
            Dirty::Partial(list) => assert_eq!(list.len(), 8, "another event of a dirty child adds nothing"),
            other => panic!("{other:?}"),
        }
        for i in 0..9 {
            c.event(ROOT, 0x300 + i, EVENT_OBJECT_NAMECHANGE);
        }
        assert_eq!(c.take_dirty(ROOT), Dirty::Full);
    }

    #[test]
    fn windows_are_tracked_apart() {
        let other = 0x900;
        let mut c = looked_at();
        assert_eq!(c.take_dirty(other), Dirty::Full);
        c.event(other, other, EVENT_OBJECT_NAMECHANGE);
        c.event(ROOT, 0x201, EVENT_OBJECT_NAMECHANGE);
        assert_eq!(c.take_dirty(ROOT), Dirty::Partial(vec![h(0x201)]));
        assert_eq!(c.take_dirty(other), Dirty::Full);
    }

    #[test]
    fn a_flush_returns_once_the_hook_thread_has_caught_up() {
        let t = Instant::now();
        assert!(flush(Duration::from_secs(2)), "the hook thread answers");
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    }

    #[test]
    fn take_dirty_with_generation_reads_generation_and_resets_dirty_together() {
        let mut c = Changes::default();
        assert_eq!(c.take_dirty_with_generation(ROOT), (0, Dirty::Full));
        c.event(ROOT, 0x201, EVENT_OBJECT_NAMECHANGE);
        c.event(ROOT, 0x202, EVENT_OBJECT_STATECHANGE);
        assert_eq!(c.take_dirty_with_generation(ROOT), (2, Dirty::Partial(vec![h(0x201), h(0x202)])));
        assert_eq!(c.take_dirty_with_generation(ROOT), (2, Dirty::Clean));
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

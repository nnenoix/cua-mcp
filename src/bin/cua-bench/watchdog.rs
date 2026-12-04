//! FocusWatchdog: records every foreground change and every injected mouse/keyboard event on the
//! user's desktop. A foreground change with no real user input just before it, or any injected input,
//! is a violation of "zero focus steal".

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND, GetCursorPos, GetForegroundWindow, GetMessageW, KBDLLHOOKSTRUCT,
    KillTimer, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PostThreadMessageW, SetTimer, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT, WM_MOUSEMOVE, WM_QUIT, WM_TIMER,
};

#[derive(Clone, Debug)]
pub struct FgChange {
    pub at_ms: u128,
    pub process: String,
    pub title: String,
    pub class: String,
    pub user_caused: bool,
    /// It undoes the change before it, which nobody asked for: the window that had the
    /// foreground has it again.
    pub undo: bool,
    hwnd: isize,
}

/// A window a browser process showed: what it was, and the command line of its process.
#[derive(Clone, Debug)]
pub struct Shown {
    pub line: String,
    pub cmd: String,
}

#[derive(Debug, Default)]
pub struct WatchLog {
    pub fg: Vec<FgChange>,
    /// Top-level windows a browser process showed on the user's desktop.
    pub browser_shows: Vec<Shown>,
    pub injected_mouse: u32,
    pub injected_keys: u32,
    pub user_events: u32,
    pub cursor_moved_by_others: bool,
    started: Option<Instant>,
    last_user: Option<Instant>,
    /// The foreground window when watching began, and the last one seen.
    first_fg: isize,
    last_fg: isize,
}

/// Every foreground change, from the WinEvent and from polling (an event can go missing): each
/// window it moves to is recorded once.
fn record(hwnd: HWND) {
    let h = hwnd.0 as isize;
    let mut g = log().lock().unwrap();
    if h == 0 || h == g.last_fg {
        return;
    }
    let undo = match g.fg.last() {
        Some(prev) if !prev.user_caused => h == g.fg.iter().rev().nth(1).map_or(g.first_fg, |c| c.hwnd),
        _ => false,
    };
    let pid = cua_mcp::win::pid_of(hwnd);
    let process = cua_mcp::win::exe_name(&cua_mcp::win::process_path(pid));
    let title = cua_mcp::win::title(hwnd);
    let class = cua_mcp::win::class(hwnd);
    let user_caused = g.last_user.is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
    let at_ms = g.started.map(|s| s.elapsed().as_millis()).unwrap_or(0);
    g.last_fg = h;
    g.fg.push(FgChange { at_ms, process, title, class, user_caused, undo, hwnd: h });
}

static LOG: OnceLock<Mutex<WatchLog>> = OnceLock::new();

fn log() -> &'static Mutex<WatchLog> {
    LOG.get_or_init(|| Mutex::new(WatchLog::default()))
}

unsafe extern "system" fn mouse_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 {
        let m = unsafe { &*(l.0 as *const MSLLHOOKSTRUCT) };
        let mut g = log().lock().unwrap();
        if m.flags & LLMHF_INJECTED != 0 {
            g.injected_mouse += 1;
        } else if w.0 as u32 != WM_MOUSEMOVE || g.last_user.is_none_or(|t| t.elapsed() > Duration::from_millis(200)) {
            g.user_events += 1;
            g.last_user = Some(Instant::now());
        } else {
            g.last_user = Some(Instant::now());
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}

unsafe extern "system" fn key_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 {
        let k = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        let mut g = log().lock().unwrap();
        if k.flags & LLKHF_INJECTED != Default::default() {
            g.injected_keys += 1;
        } else {
            g.user_events += 1;
            g.last_user = Some(Instant::now());
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}

unsafe extern "system" fn fg_proc(_: HWINEVENTHOOK, _event: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    record(hwnd);
}

unsafe extern "system" fn show_proc(_: HWINEVENTHOOK, _event: u32, hwnd: HWND, obj: i32, child: i32, _: u32, _: u32) {
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetWindow, GetWindowLongW, GetWindowRect};
    if obj != 0 || child != 0 || unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
        return;
    }
    let pid = cua_mcp::win::pid_of(hwnd);
    let exe = cua_mcp::win::exe_name(&cua_mcp::win::process_path(pid));
    if !exe.eq_ignore_ascii_case("msedge.exe") && !exe.eq_ignore_ascii_case("chrome.exe") {
        return;
    }
    let cmd = cua_mcp::win::command_line(pid).unwrap_or_default();
    let kind = cmd.split_whitespace().find_map(|t| t.strip_prefix("--type=").map(str::to_string)).unwrap_or_else(|| "browser".into());
    let mut r = windows::Win32::Foundation::RECT::default();
    let (style, ex, owner) = unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
        (GetWindowLongW(hwnd, GWL_STYLE) as u32, GetWindowLongW(hwnd, GWL_EXSTYLE) as u32, GetWindow(hwnd, GW_OWNER).map(|o| o.0 as isize).unwrap_or(0))
    };
    let mut g = log().lock().unwrap();
    let at = g.started.map(|s| s.elapsed().as_millis()).unwrap_or(0);
    let line = format!(
        "{at} ms show {:#x} {exe} pid {pid} ({kind}) class {} \"{}\" style {style:#010x} ex {ex:#010x} {}x{} at {},{} owner {owner:#x}",
        hwnd.0 as isize,
        cua_mcp::win::class(hwnd),
        cua_mcp::win::title(hwnd),
        r.right - r.left,
        r.bottom - r.top,
        r.left,
        r.top
    );
    g.browser_shows.push(Shown { line, cmd });
}

pub struct Watch {
    thread: u32,
    join: std::thread::JoinHandle<()>,
    cursor0: POINT,
}

pub fn start() -> Watch {
    {
        let fg = unsafe { GetForegroundWindow() }.0 as isize;
        let mut g = log().lock().unwrap();
        *g = WatchLog { started: Some(Instant::now()), first_fg: fg, last_fg: fg, ..WatchLog::default() };
    }
    let mut cursor0 = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cursor0);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || unsafe {
        let hmod = GetModuleHandleW(None).map(|h| HINSTANCE(h.0)).ok();
        let fg = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(fg_proc), 0, 0, WINEVENT_OUTOFCONTEXT);
        let shows = SetWinEventHook(EVENT_OBJECT_SHOW, EVENT_OBJECT_SHOW, None, Some(show_proc), 0, 0, WINEVENT_OUTOFCONTEXT);
        let mh = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hmod, 0).ok();
        let kh = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_proc), hmod, 0).ok();
        let poll = SetTimer(None, 0, 10, None);
        let _ = tx.send(GetCurrentThreadId());
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_TIMER {
                record(GetForegroundWindow());
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = KillTimer(None, poll);
        if let Some(h) = mh {
            let _ = UnhookWindowsHookEx(h);
        }
        if let Some(h) = kh {
            let _ = UnhookWindowsHookEx(h);
        }
        let _ = UnhookWinEvent(fg);
        let _ = UnhookWinEvent(shows);
    });
    let thread = rx.recv().unwrap_or(0);
    Watch { thread, join, cursor0 }
}

impl Watch {
    pub fn stop(self) -> WatchLog {
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let _ = self.join.join();
        let mut now = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut now);
        }
        let mut g = log().lock().unwrap();
        g.cursor_moved_by_others = (now.x != self.cursor0.x || now.y != self.cursor0.y) && g.user_events == 0;
        std::mem::take(&mut *g)
    }
}

impl WatchLog {
    /// Foreground changes nobody asked for, plus injected input: each one is a violation.
    pub fn violations(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .fg
            .iter()
            .filter(|c| !c.user_caused && !c.undo)
            .map(|c| format!("foreground -> {} \"{}\" ({}) at {}ms without user input", c.process, c.title, c.class, c.at_ms))
            .collect();
        if self.injected_mouse > 0 {
            v.push(format!("{} injected mouse events", self.injected_mouse));
        }
        if self.injected_keys > 0 {
            v.push(format!("{} injected key events", self.injected_keys));
        }
        if self.cursor_moved_by_others {
            v.push("cursor moved without user input".into());
        }
        v
    }
}

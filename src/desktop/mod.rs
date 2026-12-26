//! Desktop driver: windows on the user's desktop through UI Automation patterns and window
//! messages, never the real mouse, keyboard or focus.
#![allow(non_upper_case_globals)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO, PostMessageW, WM_CLOSE};

use crate::engine::{DAction, DCond, Driver, Frame, Kind, Pointer, TargetInfo, is_app_id};
use crate::model::RawSnapshot;
use crate::win;
use launch::{cleanup_isolated_package_in_session, is_own_console_window, is_parked_agent_browser, packaged_refusal, resolved_app_name};
use uia::{Cached, Uia};

pub use launch::park_restore;

pub fn ensure_mta() {
    win::hold_mta();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// UIA objects are free-threaded in the MTA, which every caller joins first.
struct Agile<T>(T);
unsafe impl<T> Send for Agile<T> {}
unsafe impl<T> Sync for Agile<T> {}

pub mod events;
pub mod input;
pub mod isolate_env;
pub mod menu;
pub mod vfocus;
mod actions;
mod click_guard;
mod pe;
mod launch;
mod uia;

pub struct DesktopDriver {
    uia: Agile<Uia>,
    /// Elements of the last snapshot per window, by key.
    elements: Mutex<HashMap<String, HashMap<String, Agile<IUIAutomationElement>>>>,
    /// Last snapshot per window with the UI version it was taken at.
    cache: Mutex<HashMap<String, Cached>>,
    texts: Mutex<HashMap<String, (Version, Instant, String)>>,
    /// Child-window fingerprint just before our last action per window.
    before: Mutex<HashMap<String, u64>>,
    /// Windows this driver launched (only these may be closed).
    launched: Mutex<HashSet<String>>,
    /// Launched windows by the process the launch guard watches.
    guarded: Mutex<HashMap<String, u32>>,
    /// Real keyboard and mouse (inside the child session) instead of background messages.
    real_input: bool,
    /// A classic menu shown as read from its HMENU, per window (background mode).
    menus: Mutex<HashMap<String, Vec<menu::Item>>>,
    /// Per window: whether this process's input can reach it (read once; a window keeps its process).
    reach: Mutex<HashMap<String, Reach>>,
    /// PIDs started by this driver (excluded when detecting conflicting user-session instances).
    launched_pids: Mutex<HashSet<u32>>,
    /// Normalized `\windowsapps\<pkg>\` roots for packaged apps launched inside isolated sessions,
    /// used on `close` to clean up lingering tray/stub helpers strictly within this session.
    launched_packages: Mutex<HashMap<String, String>>,
    /// One-time notes attached to a launched window (e.g., isolated profile redirection).
    launch_notes: Mutex<HashMap<String, String>>,
    /// Opt-in virtual-focus hook clients attached to specific unprotected Session 1 windows.
    vfocus: Mutex<HashMap<String, Arc<vfocus::VFocusClient>>>,
    /// Per-window concise feedback from the last `perform` (e.g. UIA scroll percentage telemetry).
    action_notes: Mutex<HashMap<String, String>>,
    /// Modifiers currently held down on a window via `DAction::KeyDown` (background posted mode).
    pub(super) agent_held_mods: Mutex<HashMap<String, crate::steps::Mods>>,
    /// Last `GetLastInputInfo().dwTime` tick sanitized per `(top_hwnd, target_hwnd)`.
    pub(super) cleared_mod_tick: Mutex<HashMap<(isize, isize), u32>>,
}

struct Reach {
    /// Why UIPI keeps our input from the window; None when it does not or that cannot be told.
    refusal: Option<String>,
    /// The agent was told.
    told: bool,
}

/// Why UIPI keeps this process's input and messages from `h`.
fn uipi_refusal(h: HWND) -> Option<String> {
    static OURS: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    let ours = (*OURS.get_or_init(crate::security::own_integrity))?;
    let pid = win::content_pid(h);
    let theirs = crate::security::integrity_of(pid);
    let app = win::exe_name(&win::process_path(pid));
    crate::security::uipi_refusal(if app.is_empty() { "this app" } else { &app }, ours, theirs)
}

/// Watch WinEvents for `h` (both its frame host and, for UWP `ApplicationFrameWindow`, its hosted
/// `CoreWindow` process). True once the content process's hook is installed.
fn watch_window(h: HWND) -> bool {
    let frame_pid = win::pid_of(h);
    let content_pid = win::content_pid(h);
    events::watch(frame_pid);
    if content_pid != frame_pid {
        events::watch(content_pid);
    }
    events::hooked(content_pid)
}

/// What a cached look depends on: the WinEvent generation and the child-window fingerprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Version {
    generation: u64,
    fp: u64,
}

fn version_with_gen(h: HWND, generation: u64) -> Version {
    let mut v = Version { generation, fp: win::child_fingerprint(h) };
    // A menu opening or closing over the window is a change of what it shows.
    for p in win::popups_over(h) {
        v.generation = v.generation.wrapping_add(events::generation(p)).wrapping_add(1);
        v.fp = v.fp.rotate_left(7) ^ (p.0 as u64) ^ win::child_fingerprint(p);
    }
    v
}

fn version(h: HWND) -> Version {
    version_with_gen(h, events::generation(h))
}

/// Keys of the items of a classic menu read from its HMENU ("menu:<position>").
const MENU_KEY: &str = "menu:";

/// A window is settled this long after its last change...
const SETTLE_QUIET: Duration = Duration::from_millis(12);
/// ...or this long after our action if nothing changed at all.
const SETTLE_FIRST: Duration = Duration::from_millis(80);
/// How often waits look again when no change event wakes them (static labels raise none).
const POLL: Duration = Duration::from_millis(4);

fn hwnd(handle: &str) -> Result<HWND, String> {
    win::hwnd_from(handle).ok_or_else(|| "window is gone".to_string())
}

impl DesktopDriver {
    pub fn new() -> Result<DesktopDriver, String> {
        Ok(DesktopDriver {
            uia: Agile(Uia::new()?),
            elements: Mutex::new(HashMap::new()),
            cache: Mutex::new(HashMap::new()),
            texts: Mutex::new(HashMap::new()),
            before: Mutex::new(HashMap::new()),
            launched: Mutex::new(HashSet::new()),
            guarded: Mutex::new(HashMap::new()),
            real_input: false,
            menus: Mutex::new(HashMap::new()),
            reach: Mutex::new(HashMap::new()),
            launched_pids: Mutex::new(HashSet::new()),
            launched_packages: Mutex::new(HashMap::new()),
            launch_notes: Mutex::new(HashMap::new()),
            vfocus: Mutex::new(HashMap::new()),
            action_notes: Mutex::new(HashMap::new()),
            agent_held_mods: Mutex::new(HashMap::new()),
            cleared_mod_tick: Mutex::new(HashMap::new()),
        })
    }

    /// Why UIPI keeps our input from the window, and whether the agent had heard it before; this
    /// call counts as telling it.
    fn refusal(&self, handle: &str, h: HWND) -> Option<(String, bool)> {
        let mut m = self.reach.lock().unwrap();
        let r = m.entry(handle.to_string()).or_insert_with(|| Reach { refusal: uipi_refusal(h), told: false });
        let told = std::mem::replace(&mut r.told, true);
        r.refusal.clone().map(|why| (why, told))
    }

    /// Treat a window as started by this driver (the master vouches for it after an agent restart).
    pub fn adopt(&self, handle: &str) {
        self.launched.lock().unwrap().insert(handle.to_string());
    }

    /// For the session agent: apps start normally on the (invisible) child session desktop and
    /// get real keyboard and mouse input.
    pub fn with_real_input() -> Result<DesktopDriver, String> {
        Ok(DesktopDriver { real_input: true, ..DesktopDriver::new()? })
    }

    pub(super) fn append_action_note(&self, handle: &str, note: String) {
        if note.is_empty() {
            return;
        }
        let mut map = self.action_notes.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(handle) {
            Some(existing) if !existing.is_empty() => {
                existing.push_str("; ");
                existing.push_str(&note);
            }
            _ => {
                map.insert(handle.to_string(), note);
            }
        }
    }

    fn check(&self, handle: &str, cond: &DCond) -> Result<bool, String> {
        Ok(match cond {
            DCond::Text(t) => self.text_cached(handle)?.to_lowercase().contains(&t.to_lowercase()),
            DCond::NoText(t) => !self.text_cached(handle)?.to_lowercase().contains(&t.to_lowercase()),
            DCond::Title(t) => win::title(hwnd(handle)?).to_lowercase().contains(&t.to_lowercase()),
            DCond::Url(_) => false,
            DCond::Exists(k) => self.snapshot(handle, false)?.elements.iter().any(|e| e.key == *k),
            DCond::Gone(k) => !self.snapshot(handle, false)?.elements.iter().any(|e| e.key == *k),
            DCond::Value(k, v) => {
                let el = match self.element(handle, k) {
                    Ok(e) => e,
                    Err(_) => return Ok(false),
                };
                let cur = unsafe { el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
                    .ok()
                    .and_then(|p| unsafe { p.CurrentValue() }.ok())
                    .map(|b| b.to_string())
                    .unwrap_or_default();
                cur.trim() == v.trim()
            }
            DCond::Changed(fp) => self.fingerprint(handle)? != *fp,
        })
    }
}

/// The desktop the user sees; a desktop made with CreateDesktop is never shown.
fn users_desktop(desktop: &str) -> bool {
    desktop.eq_ignore_ascii_case("Default")
}

fn focus_of(h: HWND) -> Option<HWND> {
    let query = |w: HWND| -> Option<HWND> {
        unsafe {
            let tid = GetWindowThreadProcessId(w, None);
            let mut gi = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
            GetGUIThreadInfo(tid, &mut gi).ok()?;
            (!gi.hwndFocus.is_invalid()).then_some(gi.hwndFocus)
        }
    };
    if let Some(core) = win::uwp_content_window(h) {
        return query(core).or(Some(core));
    }
    query(h)
}

impl Driver for DesktopDriver {
    fn alive(&self, handle: &str) -> bool {
        win::hwnd_from(handle).is_some()
    }

    fn window_pid(&self, handle: &str) -> Result<u32, String> {
        Some(win::content_pid(hwnd(handle)?)).filter(|&p| p != 0).ok_or_else(|| "window is gone".into())
    }

    fn take_note(&self, handle: &str) -> Option<String> {
        let uipi = win::hwnd_from(handle).and_then(|h| self.refusal(handle, h)).filter(|(_, told)| !told).map(|(why, _)| why);
        let guard = self.guarded.lock().unwrap().get(handle).copied().and_then(events::guard_note);
        let launch = self.launch_notes.lock().unwrap().remove(handle);
        let notes: Vec<String> = uipi.into_iter().chain(guard).chain(launch).collect();
        (!notes.is_empty()).then(|| notes.join("; "))
    }

    fn forget(&self, handle: &str) {
        let top_raw = win::hwnd_from(handle).map(|h| h.0 as isize);
        self.reach.lock().unwrap().remove(handle);
        self.guarded.lock().unwrap().remove(handle);
        self.launched_packages.lock().unwrap().remove(handle);
        self.launch_notes.lock().unwrap().remove(handle);
        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        self.agent_held_mods.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        if let Some(raw) = top_raw {
            self.cleared_mod_tick.lock().unwrap_or_else(|e| e.into_inner()).retain(|(t, _), _| *t != raw);
        }
        let vf = self.vfocus.lock().unwrap().remove(handle);
        if let Some(vf) = vf {
            let _ = vf.detach();
        }
        self.elements.lock().unwrap().remove(handle);
        self.cache.lock().unwrap().remove(handle);
        self.texts.lock().unwrap().remove(handle);
        self.menus.lock().unwrap().remove(handle);
        self.before.lock().unwrap().remove(handle);
        self.launched.lock().unwrap().remove(handle);
        events::sweep();
    }

    fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        let f = filter.map(str::to_lowercase);
        let me = std::process::id();
        Ok(win::app_windows()
            .into_iter()
            .filter(|h| win::pid_of(*h) != me && !is_own_console_window(*h))
            // Parked agent browser windows are listed as tabs, not windows; user browser windows
            // launched/parked via `target launch` stay listed so they can be driven via UIA.
            .filter(|h| !is_parked_agent_browser(*h))
            .map(|h| TargetInfo {
                kind: Kind::Window,
                handle: win::handle_of(h),
                title: win::title(h),
                app: resolved_app_name(win::content_pid(h), &win::process_path(win::pid_of(h))),
            })
            .filter(|t| f.as_ref().is_none_or(|f| t.title.to_lowercase().contains(f) || t.app.to_lowercase().contains(f)))
            .collect())
    }

    fn launch(&self, app: &str, args: &str) -> Result<TargetInfo, String> {
        let desktop = win::thread_desktop();
        let t = if is_app_id(app) {
            if let Some(why) = packaged_refusal(&desktop) {
                return Err(why);
            }
            self.launch_packaged(app, args)?
        } else if self.real_input {
            self.launch_shown(app, args)?
        } else if users_desktop(&desktop) {
            self.launch_parked(app, args)?
        } else {
            self.launch_unseen(app, args)?
        };
        if let Some(h) = win::hwnd_from(&t.handle) {
            self.wait_web_content(h);
        }
        Ok(t)
    }

    fn close(&self, handle: &str) -> Result<(), String> {
        if !self.launched.lock().unwrap().contains(handle) {
            return Err("this window was not started by cua-mcp; close it yourself".into());
        }
        let h = hwnd(handle)?;
        let pkg_root = self
            .launched_packages
            .lock()
            .unwrap()
            .get(handle)
            .cloned()
            .or_else(|| self.real_input.then(|| win::uwp_package_root(&win::process_path(win::content_pid(h)))).flatten());
        unsafe { PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0)) }.map_err(|e| e.to_string())?;
        let is_gone = || unsafe {
            !windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(h)).as_bool()
                || !windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h).as_bool()
        };
        let deadline = Instant::now() + Duration::from_millis(700);
        let mut gone = false;
        while Instant::now() < deadline {
            if is_gone() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        if !gone {
            return Err(
                "WM_CLOSE was sent, but the window stayed open (likely a save/confirm dialog); observe it and dismiss the prompt"
                    .into(),
            );
        }
        self.forget(handle);
        if self.real_input
            && let Some(pkg_root) = pkg_root
        {
            // Brief grace period for UWP DB/state flush, then reap lingering tray stubs strictly in this session.
            std::thread::sleep(Duration::from_millis(150));
            cleanup_isolated_package_in_session(&pkg_root);
        }
        Ok(())
    }

    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String> {
        self.snapshot_parts(handle, all).map(|(snap, _)| snap)
    }

    fn text(&self, handle: &str) -> Result<String, String> {
        self.text_of(handle)
    }

    fn text_at(&self, handle: &str, at: &Pointer) -> Result<String, String> {
        self.text_at_uia(handle, at)
    }

    fn take_action_note(&self, handle: &str) -> Option<String> {
        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).remove(handle)
    }

    fn desktop_state(&self, handle: &str) -> Option<crate::engine::DesktopState> {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::System::SystemInformation::GetTickCount;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
        use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow, IsWindowVisible};

        if self.real_input || !users_desktop(&win::thread_desktop()) {
            return None;
        }
        let h = win::hwnd_from(handle)?;
        let fg = unsafe { GetForegroundWindow() };
        let fg_app = if fg.is_invalid() {
            String::new()
        } else {
            let pid = win::content_pid(fg);
            let path = win::process_path(win::pid_of(fg));
            resolved_app_name(pid, &path)
        };
        let mut lii = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        let last_input_tick = if unsafe { GetLastInputInfo(&mut lii) }.as_bool() { lii.dwTime } else { 0 };
        let now_tick = unsafe { GetTickCount() };
        let mut pt = POINT::default();
        let cursor = unsafe { GetCursorPos(&mut pt) }.is_ok().then_some((pt.x, pt.y));
        Some(crate::engine::DesktopState {
            target_is_fg: !fg.is_invalid() && fg == h,
            fg_hwnd: fg.0 as isize,
            fg_app,
            target_hwnd: h.0 as isize,
            target_minimized: win::is_minimized(h),
            target_visible: unsafe { IsWindowVisible(h) }.as_bool(),
            last_input_tick,
            now_tick,
            cursor,
        })
    }

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        let h = win::hwnd_from(handle);
        // Input to a higher integrity level is dropped without an error; say why instead.
        if let Some((why, _)) = h.and_then(|h| self.refusal(handle, h)) {
            return Err(why);
        }
        let on_menu = matches!(action, DAction::Click { at: Pointer::Key(k), .. } if k.starts_with(MENU_KEY));
        if !on_menu && self.menus.lock().unwrap().contains_key(handle) {
            self.show_menu(handle, None);
            if matches!(action, DAction::Key { chord } if chord.key == "Escape" && chord.mods == crate::steps::Mods::default()) {
                return Ok(());
            }
        }
        // Before `acting`, so settling counts from the action and not from the wait.
        self.guard_user_input(handle, action)?;
        if let Some(h) = h {
            self.before.lock().unwrap().insert(handle.to_string(), win::child_fingerprint(h));
            events::acting(h);
        }
        let r = if self.real_input {
            self.perform_real(handle, action)
        } else if let Some(vf) = self.vfocus.lock().unwrap().get(handle).cloned() {
            self.perform_vfocus(handle, &vf, action)
        } else {
            self.perform_inner(handle, action)
        };
        if let Some(h) = h {
            events::bump(h);
        }
        r
    }

    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        self.wait_inner(handle, cond, timeout)
    }

    fn settle(&self, handle: &str, timeout: Duration) {
        self.settle_inner(handle, timeout)
    }

    fn fingerprint(&self, handle: &str) -> Result<String, String> {
        self.fingerprint_inner(handle)
    }

    fn capture(&self, handle: &str) -> Result<Frame, String> {
        let h = hwnd(handle)?;
        if win::is_minimized(h) {
            return Err("this window is minimized so Windows paused its DWM surface; keep it unminimized behind your game for background capture".into());
        }
        crate::vision::capture_window(h)
    }

    fn locator(&self, handle: &str, key: &str) -> Option<String> {
        let h = win::hwnd_from(handle)?;
        let el = self.element(handle, key).ok()?;
        self.raw_element(h, key, &el).locator
    }

    fn mark(&self, handle: &str, action: &DAction) -> Option<crate::hud::Mark> {
        use crate::hud::Mark;
        let h = win::hwnd_from(handle)?;
        if !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h) }.as_bool()
            || win::is_minimized(h)
            || win::is_cloaked(h)
        {
            return None;
        }
        let target = Some(h.0 as isize);
        let rect = |k: &str| -> Option<(i32, i32, i32, i32)> {
            ensure_mta();
            let r = unsafe { self.element(handle, k).ok()?.CurrentBoundingRectangle() }.ok()?;
            (r.right > r.left && r.bottom > r.top).then_some((r.left, r.top, r.right - r.left, r.bottom - r.top))
        };
        match action {
            DAction::Click { at, .. }
            | DAction::Hover { at, .. }
            | DAction::MouseDown { at, .. }
            | DAction::MouseUp { at, .. }
            | DAction::Drag { to: at, .. } => {
                let click = matches!(action, DAction::Click { .. } | DAction::MouseDown { .. } | DAction::Drag { .. });
                match at {
                    Pointer::Pixel(x, y) => {
                        let (cx, cy, _, _) = win::client_rect_screen(h)?;
                        Some(Mark { point: Some((cx + x.round() as i32, cy + y.round() as i32)), rect: None, click, target })
                    }
                    Pointer::Key(k) => {
                        let r = rect(k)?;
                        Some(Mark { point: Some((r.0 + r.2 / 2, r.1 + r.3 / 2)), rect: Some(r), click, target })
                    }
                }
            }
            DAction::Type { into: Some(k), .. } | DAction::ScrollTo { key: k } | DAction::Select { key: k, .. } => {
                Some(Mark { point: None, rect: Some(rect(k)?), click: false, target })
            }
            _ => None,
        }
    }

    fn find(&self, handle: &str, locator: &str) -> Result<Option<String>, String> {
        let h = hwnd(handle)?;
        let aid = locator.split_whitespace().find_map(|p| p.strip_prefix("aid="));
        for (k, el) in self.elements_of(handle, true)?.0 {
            let raw = self.raw_element(h, &k, &el);
            let Some(l) = &raw.locator else { continue };
            if l == locator || aid.is_some_and(|a| l.split_whitespace().any(|p| p.strip_prefix("aid=") == Some(a))) {
                return Ok(Some(k));
            }
        }
        Ok(None)
    }

    fn clipboard_get(&self) -> Result<String, String> {
        if !self.real_input {
            return Err("clipboard is blocked on WinSta0 to keep your clipboard untouched; use isolate: \"child\"".into());
        }
        input::read_clipboard()
    }

    fn clipboard_set(&self, text: &str) -> Result<(), String> {
        if !self.real_input {
            return Err("clipboard is blocked on WinSta0 to keep your clipboard untouched; use isolate: \"child\"".into());
        }
        input::write_clipboard(text)
    }

    fn resize(&self, handle: &str, spec: &crate::engine::ResizeSpec) -> Result<(), String> {
        use windows::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos};
        let h = hwnd(handle)?;
        match spec {
            crate::engine::ResizeSpec::Reset => {
                Err("resize reset is only for browser viewport overrides; pass WxH for desktop windows".into())
            }
            crate::engine::ResizeSpec::Size { width, height, .. } => unsafe {
                SetWindowPos(h, None, 0, 0, *width as i32, *height as i32, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE)
                    .map_err(|e| format!("resize window: {e}"))
            },
        }
    }

    fn attach_vfocus(&self, handle: &str, games: &[String]) -> Result<(), String> {
        if self.real_input {
            return Err("vfocus is only for WinSta0 desktop windows; child-session targets already have real input".into());
        }
        let h = hwnd(handle)?;
        let pid = win::content_pid(h);
        {
            let vf = self.vfocus.lock().unwrap();
            if vf.contains_key(handle) {
                return Ok(());
            }
            if let Some((other_handle, _)) = vf.iter().find(|(_, client)| client.pid() == pid) {
                return Err(format!(
                    "vfocus is already attached to another window ({other_handle}) of pid {pid}; detach it first"
                ));
            }
        }
        let client = Arc::new(vfocus::VFocusClient::attach(h, games)?);
        let mut vf = self.vfocus.lock().unwrap();
        if vf.contains_key(handle) {
            drop(vf);
            let _ = client.detach();
            return Ok(());
        }
        if let Some((other_handle, _)) = vf.iter().find(|(_, c)| c.pid() == pid) {
            let other = other_handle.clone();
            drop(vf);
            let _ = client.detach();
            return Err(format!(
                "vfocus is already attached to another window ({other}) of pid {pid}; detach it first"
            ));
        }
        vf.insert(handle.to_string(), client);
        Ok(())
    }

    fn detach_vfocus(&self, handle: &str) -> Result<(), String> {
        let vf = self
            .vfocus
            .lock()
            .unwrap()
            .remove(handle)
            .ok_or("vfocus is not attached to this window")?;
        vf.detach()
    }

    fn has_vfocus(&self, handle: &str) -> bool {
        self.vfocus.lock().unwrap().contains_key(handle)
    }

    fn shutdown(&self) {
        let all: Vec<Arc<vfocus::VFocusClient>> = self.vfocus.lock().unwrap().drain().map(|(_, v)| v).collect();
        for vf in all {
            let _ = vf.detach();
        }
    }
}

impl DesktopDriver {
    /// Re-check the condition on each change event of the window, and every POLL for changes
    /// without one; unchanged looks come from the cache, so this is cheap.
    fn wait_inner(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        let start = Instant::now();
        let deadline = start + timeout;
        let h = win::hwnd_from(handle);
        loop {
            if crate::workers::is_cancelled() {
                return Err("request cancelled".into());
            }
            // Read before the check, so a change during it ends the next wait at once.
            let seen = h.map(|h| (h, events::generation(h)));
            if self.check(handle, cond)? {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let poll = if now.saturating_duration_since(start) < Duration::from_millis(200) {
                POLL
            } else {
                Duration::from_millis(150)
            };
            let next = deadline.min(now + poll) - now;
            match seen {
                Some((h, g)) => {
                    events::wait_change(h, g, next);
                }
                None => std::thread::sleep(next),
            }
        }
    }

    /// Wait until the window stops changing after our action: SETTLE_QUIET after its last change
    /// event or child-window change, or SETTLE_FIRST after the action if nothing changed.
    /// Without change events, until two looks 40 ms apart agree.
    fn settle_inner(&self, handle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        if let Some(h) = win::hwnd_from(handle)
            && watch_window(h) {
                // Causal queue-drain barrier: returns as soon as the target UI thread has processed
                // queued messages up to our action (bounded at 50 ms if the app is hung).
                let _ = unsafe {
                    windows::Win32::UI::WindowsAndMessaging::SendMessageTimeoutW(
                        h,
                        windows::Win32::UI::WindowsAndMessaging::WM_NULL,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                        windows::Win32::UI::WindowsAndMessaging::SMTO_ABORTIFHUNG
                            | windows::Win32::UI::WindowsAndMessaging::SMTO_NORMAL,
                        50,
                        None,
                    )
                };
                let start = events::acted_at(h).filter(|t| t.elapsed() < Duration::from_secs(5)).unwrap_or_else(Instant::now);
                let mut fp = self.before.lock().unwrap().get(handle).copied().unwrap_or_else(|| win::child_fingerprint(h));
                let mut changed: Option<Instant> = None;
                let mut looked: Option<Version> = None;
                loop {
                    if crate::workers::is_cancelled() {
                        return;
                    }
                    let seen = events::generation(h);
                    let now_fp = win::child_fingerprint(h);
                    if now_fp != fp {
                        fp = now_fp;
                        changed = Some(Instant::now());
                    }
                    let last = events::last_event(h).filter(|l| *l >= start).max(changed);
                    // Take the next look during the quiet period: if nothing else moves, the
                    // caller's look after settling is a cache hit.
                    if last.is_some() {
                        let v = Version { generation: seen, fp };
                        if looked != Some(v) {
                            let _ = self.snapshot(handle, false);
                            looked = Some(v);
                        }
                    }
                    // Opening hotkeys pass timeout >= 2s so slow Electron/Qt modals (e.g. VS Code
                    // Ctrl+Shift+P Command Palette) get up to 240 ms for their first WinEvent and a
                    // 40 ms quiet window so background UIA ticks don't cut off modal mount.
                    let (first_wait, quiet_wait) = if timeout >= Duration::from_millis(2_000) {
                        (Duration::from_millis(240), Duration::from_millis(40))
                    } else {
                        (SETTLE_FIRST, SETTLE_QUIET)
                    };
                    let until = events::quiet_until(last, start, first_wait, quiet_wait);
                    let now = Instant::now();
                    if now >= until || now >= deadline {
                        return;
                    }
                    // Settling ends on time alone, so an early wake on an event only adds looks
                    // while the app is still busy; POLL bounds how late a child-window change is seen.
                    std::thread::sleep(until.min(deadline).min(now + POLL) - now);
                }
            }
        let mut last = self.fingerprint_inner(handle).unwrap_or_default();
        let mut stable = 0;
        while Instant::now() < deadline && stable < 2 {
            if crate::workers::is_cancelled() {
                return;
            }
            std::thread::sleep(Duration::from_millis(40));
            let now = self.fingerprint_inner(handle).unwrap_or_default();
            if now == last {
                stable += 1;
            } else {
                stable = 0;
                last = now;
            }
        }
    }

    fn fingerprint_inner(&self, handle: &str) -> Result<String, String> {
        let s = self.snapshot(handle, false)?;
        let mut acc: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |b: &[u8]| {
            for x in b {
                acc ^= *x as u64;
                acc = acc.wrapping_mul(0x100_0000_01b3);
            }
        };
        feed(s.title.as_bytes());
        for e in &s.elements {
            feed(e.key.as_bytes());
            feed(e.name.as_bytes());
            feed(e.value.as_deref().unwrap_or("").as_bytes());
            feed(&e.flags.0.to_le_bytes());
        }
        Ok(format!("{acc:x}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steps::Mods;
    use windows::core::PCWSTR;

    #[test]
    fn a_window_our_input_cannot_reach_is_refused_with_the_reason_told_once() {
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE};
        // A message-only window: never shown, and of this process.
        let h = unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), windows::core::w!("STATIC"), PCWSTR::null(), WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, None, None) }
            .expect("message-only window");
        let handle = win::handle_of(h);
        let d = DesktopDriver::new().expect("UIA");
        assert_eq!(d.take_note(&handle), None, "this process's own window is reachable");
        // What reading an elevated app's window gives.
        let elevated = |d: &DesktopDriver| d.reach.lock().unwrap().insert(handle.clone(), Reach { refusal: Some("UIPI blocks it".into()), told: false });
        elevated(&d);
        assert_eq!(d.perform(&handle, &DAction::Wheel { at: None, dx: 0.0, dy: 120.0, mods: Mods::default() }), Err("UIPI blocks it".into()));
        assert_eq!(d.take_note(&handle), None, "the failed action already said it");
        elevated(&d);
        assert_eq!(d.take_note(&handle).as_deref(), Some("UIPI blocks it"), "told on the first look");
        assert_eq!(d.take_note(&handle), None, "and once");
        unsafe {
            let _ = DestroyWindow(h);
        }
    }

    #[test]
    fn forget_clears_menus_and_cached_window_state() {
        let d = DesktopDriver::new().expect("UIA");
        let handle = "deadbeef";
        d.menus.lock().unwrap().insert(handle.into(), Vec::new());
        d.texts.lock().unwrap().insert(handle.into(), (Version { generation: 1, fp: 2 }, Instant::now(), "hi".into()));
        d.before.lock().unwrap().insert(handle.into(), 42);
        d.launched.lock().unwrap().insert(handle.into());
        d.forget(handle);
        assert!(!d.menus.lock().unwrap().contains_key(handle));
        assert!(!d.texts.lock().unwrap().contains_key(handle));
        assert!(!d.before.lock().unwrap().contains_key(handle));
        assert!(!d.launched.lock().unwrap().contains(handle));
    }
}

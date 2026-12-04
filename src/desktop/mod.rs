//! Desktop driver: windows on the user's desktop through UI Automation patterns and window
//! messages, never the real mouse, keyboard or focus.
#![allow(non_upper_case_globals)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, SAFEARRAY};
use windows::Win32::System::Ole::{SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTF_USEPOSITION,
    STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO, PostMessageW, SW_SHOWNOACTIVATE, SendMessageTimeoutW,
    ShowWindow, SMTO_ABORTIFHUNG, WM_CHAR, WM_CLOSE,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_SETTEXT,
};
use windows::core::{BSTR, HSTRING, Interface, PCWSTR, PWSTR};

use crate::engine::{DAction, DCond, Driver, Frame, Kind, Pointer, TargetInfo, is_app_id};
use crate::model::{Flags, RawElement, RawSnapshot, Rect, Role};
use crate::steps::{Button, Chord, Mods};
use crate::win;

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

const INTERACTIVE: [UIA_CONTROLTYPE_ID; 15] = [
    UIA_ButtonControlTypeId,
    UIA_SplitButtonControlTypeId,
    UIA_CheckBoxControlTypeId,
    UIA_RadioButtonControlTypeId,
    UIA_ComboBoxControlTypeId,
    UIA_EditControlTypeId,
    UIA_DocumentControlTypeId,
    UIA_HyperlinkControlTypeId,
    UIA_ListItemControlTypeId,
    UIA_TreeItemControlTypeId,
    UIA_DataItemControlTypeId,
    UIA_MenuItemControlTypeId,
    UIA_TabItemControlTypeId,
    UIA_SliderControlTypeId,
    UIA_SpinnerControlTypeId,
];

fn role_of(ct: UIA_CONTROLTYPE_ID, class: &str) -> Role {
    match ct {
        UIA_ButtonControlTypeId | UIA_SplitButtonControlTypeId => Role::Button,
        UIA_CheckBoxControlTypeId => {
            if class.contains("ToggleSwitch") {
                Role::Switch
            } else {
                Role::Check
            }
        }
        UIA_RadioButtonControlTypeId => Role::Radio,
        UIA_ComboBoxControlTypeId => Role::Combo,
        UIA_EditControlTypeId => Role::Input,
        UIA_DocumentControlTypeId => Role::Text,
        UIA_HyperlinkControlTypeId => Role::Link,
        UIA_ListItemControlTypeId | UIA_TreeItemControlTypeId | UIA_DataItemControlTypeId => Role::Item,
        UIA_MenuItemControlTypeId => Role::Menu,
        UIA_TabItemControlTypeId => Role::Tab,
        UIA_SliderControlTypeId | UIA_SpinnerControlTypeId => Role::Slider,
        _ => Role::Other,
    }
}

fn runtime_key(el: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let sa: *mut SAFEARRAY = el.GetRuntimeId().ok()?;
        if sa.is_null() {
            return None;
        }
        let lo = SafeArrayGetLBound(sa, 1).ok()?;
        let hi = SafeArrayGetUBound(sa, 1).ok()?;
        let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut key = String::from("r");
        if SafeArrayAccessData(sa, &mut data).is_ok() {
            let n = (hi - lo + 1).max(0) as usize;
            let s = std::slice::from_raw_parts(data as *const i32, n);
            for v in s {
                key.push('.');
                key.push_str(&format!("{v:x}"));
            }
            let _ = SafeArrayUnaccessData(sa);
        }
        let _ = SafeArrayDestroy(sa);
        Some(key)
    }
}

fn var_str(v: &VARIANT) -> Option<String> {
    BSTR::try_from(v).ok().map(|b| b.to_string())
}

fn cached_bool(el: &IUIAutomationElement, p: UIA_PROPERTY_ID) -> bool {
    unsafe { el.GetCachedPropertyValue(p) }.ok().and_then(|v| bool::try_from(&v).ok()).unwrap_or(false)
}

fn cached_i32(el: &IUIAutomationElement, p: UIA_PROPERTY_ID) -> Option<i32> {
    unsafe { el.GetCachedPropertyValue(p) }.ok().and_then(|v| i32::try_from(&v).ok())
}

struct Uia {
    auto: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    interactive: IUIAutomationCondition,
    text_cond: IUIAutomationCondition,
}

impl Uia {
    fn new() -> Result<Uia, String> {
        ensure_mta();
        unsafe {
            let auto: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).map_err(|e| format!("UIA: {e}"))?;
            if let Ok(a2) = auto.cast::<IUIAutomation2>() {
                // Pattern calls must never move keyboard focus.
                let _ = a2.SetAutoSetFocus(false);
                let _ = a2.SetConnectionTimeout(2000);
                let _ = a2.SetTransactionTimeout(5000);
            }
            let cache = auto.CreateCacheRequest().map_err(|e| e.to_string())?;
            for p in [
                UIA_ControlTypePropertyId,
                UIA_NamePropertyId,
                UIA_AutomationIdPropertyId,
                UIA_ClassNamePropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_IsEnabledPropertyId,
                UIA_HasKeyboardFocusPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_NativeWindowHandlePropertyId,
                UIA_ValueValuePropertyId,
                UIA_ValueIsReadOnlyPropertyId,
                UIA_ToggleToggleStatePropertyId,
                UIA_SelectionItemIsSelectedPropertyId,
                UIA_ExpandCollapseExpandCollapseStatePropertyId,
                UIA_IsValuePatternAvailablePropertyId,
                UIA_IsTogglePatternAvailablePropertyId,
                UIA_IsSelectionItemPatternAvailablePropertyId,
                UIA_IsExpandCollapsePatternAvailablePropertyId,
            ] {
                cache.AddProperty(p).map_err(|e| e.to_string())?;
            }
            let mut cond: Option<IUIAutomationCondition> = None;
            for ct in INTERACTIVE {
                let c = auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(ct.0)).map_err(|e| e.to_string())?;
                cond = Some(match cond {
                    None => c,
                    Some(prev) => auto.CreateOrCondition(&prev, &c).map_err(|e| e.to_string())?,
                });
            }
            let interactive = cond.ok_or("no condition")?;
            let mut tc: Option<IUIAutomationCondition> = None;
            for ct in [UIA_TextControlTypeId, UIA_EditControlTypeId, UIA_DocumentControlTypeId, UIA_ButtonControlTypeId, UIA_ListItemControlTypeId, UIA_HeaderItemControlTypeId, UIA_GroupControlTypeId] {
                let c = auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(ct.0)).map_err(|e| e.to_string())?;
                tc = Some(match tc {
                    None => c,
                    Some(prev) => auto.CreateOrCondition(&prev, &c).map_err(|e| e.to_string())?,
                });
            }
            Ok(Uia { auto, cache, interactive, text_cond: tc.ok_or("no condition")? })
        }
    }
}

pub mod events;
pub mod input;
pub mod isolate_env;
pub mod menu;
pub mod vfocus;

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

fn version(h: HWND) -> Version {
    let mut v = Version { generation: events::generation(h), fp: win::child_fingerprint(h) };
    // A menu opening or closing over the window is a change of what it shows.
    for p in win::popups_over(h) {
        v.generation = v.generation.wrapping_add(events::generation(p)).wrapping_add(1);
        v.fp = v.fp.rotate_left(7) ^ (p.0 as u64) ^ win::child_fingerprint(p);
    }
    v
}

/// Keys of the items of a classic menu read from its HMENU ("menu:<position>").
const MENU_KEY: &str = "menu:";

/// A window is settled this long after its last change...
const SETTLE_QUIET: Duration = Duration::from_millis(30);
/// ...or this long after our action if nothing changed at all.
const SETTLE_FIRST: Duration = Duration::from_millis(100);
/// How often waits look again when no change event wakes them (static labels raise none).
const POLL: Duration = Duration::from_millis(10);

struct Cached {
    version: Version,
    at: Instant,
    all: bool,
    snap: RawSnapshot,
}

/// How long a launched app's windows are held off the screen and kept from the foreground.
const LAUNCH_GUARD: Duration = Duration::from_secs(10);

/// A cached snapshot is trusted this long even without change events.
const CACHE_MAX_AGE: Duration = Duration::from_secs(10);

/// How long a launch waits at most for a Chromium window's web content to be in the tree.
const WEB_CONTENT_MAX: Duration = Duration::from_secs(6);
const WEB_CONTENT_POLL: Duration = Duration::from_millis(150);

/// What a Chromium window's tree holds of its page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    NoDocument,
    /// A document with nothing to act on yet (a page whose script builds the UI starts so).
    Empty,
    Content,
}

/// Looks a page with nothing to act on must hold still to be taken as it is (~2 s).
const QUIET_LOOKS: usize = 13;

/// (element count, page) sampled from the first UI Automation query on: the web content is in
/// once the page has something to act on and the count held for the last three looks, or the
/// page has not changed at all for `QUIET_LOOKS`.
fn web_content_ready(samples: &[(usize, Page)]) -> bool {
    let held = |n: usize, ok: &dyn Fn(Page) -> bool| {
        samples.len() >= n && samples[samples.len() - n..].iter().all(|s| ok(s.1) && s.0 == samples[samples.len() - 1].0)
    };
    held(3, &|p| p == Page::Content) || held(QUIET_LOOKS, &|p| p != Page::NoDocument)
}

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

    /// Screen point (physical) of a pointer: an element's center or client pixels.
    fn screen_point(&self, handle: &str, at: &Pointer) -> Result<(i32, i32), String> {
        match at {
            Pointer::Pixel(x, y) => {
                let (cx, cy, _, _) = win::client_rect_screen(hwnd(handle)?).ok_or("window is gone")?;
                Ok((cx + x.round() as i32, cy + y.round() as i32))
            }
            Pointer::Key(k) => {
                ensure_mta();
                let el = self.element(handle, k)?;
                let r = unsafe { el.CurrentBoundingRectangle() }.map_err(|e| e.to_string())?;
                if r.right <= r.left || r.bottom <= r.top {
                    return Err("the element has no area on screen; scroll it into view first".into());
                }
                Ok(((r.left + r.right) / 2, (r.top + r.bottom) / 2))
            }
        }
    }

    fn perform_real(&self, handle: &str, action: &DAction) -> Result<(), String> {
        let h = hwnd(handle)?;
        match action {
            DAction::ScrollTo { key } => return self.scroll_into_view(handle, key),
            DAction::Select { key, option } => return self.select_option(handle, key, option),
            DAction::Navigate { .. } => return Err("navigate works on browser tabs".into()),
            _ => {}
        }
        input::bring_to_front(h)?;
        match action {
            DAction::Click { at, button, count, mods } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::click(x, y, *button, *count, *mods)
            }
            DAction::Hover { at } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::move_to(x, y)
            }
            DAction::Drag { from, to, button, mods, duration_ms } => {
                let (x1, y1) = self.screen_point(handle, from)?;
                let (x2, y2) = self.screen_point(handle, to)?;
                input::drag(x1, y1, x2, y2, *button, *mods, *duration_ms)
            }
            DAction::MouseDown { at, button, mods } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::mouse_down(x, y, *button, *mods)
            }
            DAction::MouseUp { at, button, mods } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::mouse_up(x, y, *button, *mods)
            }
            DAction::Type { into, text, .. } => {
                if let Some(k) = into {
                    let (x, y) = self.screen_point(handle, &Pointer::Key(k.clone()))?;
                    input::click(x, y, Button::Left, 1, Mods::default())?;
                }
                // Windows 11 RichEditD2DPT (Notepad) coalesces SendInput VK_PACKET bursts and drops
                // long async PostMessageW(WM_CHAR) bursts; synchronous SendMessageTimeoutW(WM_CHAR)
                // waits for each character to be processed and is lossless for arbitrarily long text.
                if focus_of(h).is_some_and(|f| win::class(f) == "RichEditD2DPT") {
                    self.send_chars(handle, text)
                } else {
                    input::type_text(text)
                }
            }
            DAction::InjectFile { .. } => Err("paste_file/drop_file works on browser tabs only".into()),
            DAction::Key { chord } => input::chord(chord),
            DAction::KeyDown { chord } => input::key_down(chord),
            DAction::KeyUp { chord } => input::key_up(chord),
            DAction::Wheel { at, dx, dy, mods } => {
                let (x, y) = match at {
                    Some(p) => self.screen_point(handle, p)?,
                    None => {
                        let (cx, cy, cw, ch) = win::client_rect_screen(h).ok_or("window is gone")?;
                        (cx + cw / 2, cy + ch / 2)
                    }
                };
                input::move_to(x, y)?;
                input::wheel(*dx, *dy, *mods)
            }
            DAction::ScrollTo { .. } | DAction::Select { .. } | DAction::Navigate { .. } => unreachable!("handled above"),
        }
    }

    /// Start an app normally, in front: the child session desktop is never on the user's screen.
    fn launch_shown(&self, app: &str, args: &str) -> Result<TargetInfo, String> {
        let exe = resolve_exe(app).ok_or_else(|| format!("cannot find '{app}'"))?;
        let conflict = isolate_env::another_instance_running(&exe, &mut self.launched_pids.lock().unwrap());
        let plan = isolate_env::plan(&exe, args, conflict, &crate::config::data_dir());
        isolate_env::prepare(&plan);
        let env = plan.env.as_deref().map(isolate_env::env_block);
        let si = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
        let before_wins = snapshot_app_windows();
        let pid = spawn_with_env(&exe, &plan.args, &si, PROCESS_CREATION_FLAGS(0), env.as_deref())?;
        self.launched_pids.lock().unwrap().insert(pid);
        let h = wait_window(pid, &exe, &before_wins, true)?;
        let real_pid = win::content_pid(h);
        let app_name = resolved_app_name(real_pid, &exe);
        if real_pid != 0 && !app_name.eq_ignore_ascii_case("applicationframehost.exe") {
            self.launched_pids.lock().unwrap().insert(real_pid);
        }
        let _ = input::bring_to_front(h);
        let handle = win::handle_of(h);
        self.launched.lock().unwrap().insert(handle.clone());
        if let Some(note) = plan.note {
            self.launch_notes.lock().unwrap().insert(handle.clone(), note);
        }
        Ok(TargetInfo { kind: Kind::Window, handle, title: win::title(h), app: app_name })
    }

    fn elements_of(&self, handle: &str, all: bool) -> Result<Vec<(String, IUIAutomationElement)>, String> {
        ensure_mta();
        let h = hwnd(handle)?;
        let u = &self.uia.0;
        let t0 = Instant::now();
        let root = unsafe { u.auto.ElementFromHandle(h) }.map_err(|e| format!("UIA window: {e}"))?;
        let t1 = t0.elapsed();
        let arr = unsafe { root.FindAllBuildCache(TreeScope_Descendants, &u.interactive, &u.cache) }.map_err(|e| format!("UIA find: {e}"))?;
        let t2 = t0.elapsed();
        let n = unsafe { arr.Length() }.unwrap_or(0);
        if std::env::var_os("CUA_TRACE_UIA").is_some() {
            crate::log!("uia root {}us find {}us n={n}", t1.as_micros(), (t2 - t1).as_micros());
        }
        let (cx, cy, cw, ch) = win::client_rect_screen(h).unwrap_or((0, 0, 0, 0));
        let mut out = Vec::with_capacity(n as usize);
        let mut seen = HashSet::new();
        let mut take = |arr: &IUIAutomationElementArray, area: RECT| {
            for i in 0..unsafe { arr.Length() }.unwrap_or(0) {
                let Ok(el) = (unsafe { arr.GetElement(i) }) else { continue };
                if !all {
                    let r = unsafe { el.CachedBoundingRectangle() }.unwrap_or_default();
                    let visible = r.right > r.left && r.bottom > r.top && r.right > area.left && r.bottom > area.top && r.left < area.right && r.top < area.bottom;
                    if !visible {
                        continue;
                    }
                }
                // Some toolkits (Qt) also list an open popup's items under the window itself.
                if let Some(k) = runtime_key(&el)
                    && seen.insert(k.clone())
                {
                    out.push((k, el));
                }
            }
        };
        // The client area, and a classic menu bar above it (it lies outside the client area).
        let mut area = RECT { left: cx, top: cy, right: cx + cw, bottom: cy + ch };
        if let Some(bar) = win::menu_bar(h) {
            area = RECT { left: area.left.min(bar.left), top: area.top.min(bar.top), right: area.right.max(bar.right), bottom: area.bottom.max(bar.bottom) };
        }
        take(&arr, area);
        // Menus and drop-downs open as windows of their own: their items belong to this window's list.
        for p in win::popups_over(h) {
            let mut area = RECT::default();
            let found = unsafe { u.auto.ElementFromHandle(p) }.and_then(|r| unsafe { r.FindAllBuildCache(TreeScope_Descendants, &u.interactive, &u.cache) });
            if let Ok(parr) = found
                && unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(p, &mut area) }.is_ok()
            {
                take(&parr, area);
            }
        }
        Ok(out)
    }

    fn raw_element(&self, h: HWND, key: &str, el: &IUIAutomationElement) -> RawElement {
        let (cx, cy, _, _) = win::client_rect_screen(h).unwrap_or((0, 0, 0, 0));
        unsafe {
            let ct = el.CachedControlType().unwrap_or(UIA_CustomControlTypeId);
            let class = el.CachedClassName().map(|b| b.to_string()).unwrap_or_default();
            let role = role_of(ct, &class);
            let mut name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
            let aid = el.CachedAutomationId().map(|b| b.to_string()).unwrap_or_default();
            let has_value = cached_bool(el, UIA_IsValuePatternAvailablePropertyId);
            let mut value = if has_value {
                el.GetCachedPropertyValue(UIA_ValueValuePropertyId).ok().and_then(|v| var_str(&v))
            } else {
                None
            };
            if cached_bool(el, UIA_IsPasswordPropertyId) {
                value = value.map(|v| if v.is_empty() { v } else { "•••".into() });
            }
            if matches!(role, Role::Button | Role::Link | Role::Item | Role::Menu | Role::Tab | Role::Check | Role::Radio) && value.as_deref() == Some(name.as_str()) {
                value = None;
            }
            if name.is_empty() && role == Role::Text {
                name = "document".into();
            }
            let mut f = 0u16;
            if !el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true) {
                f |= Flags::DISABLED;
            }
            // State properties are only meaningful where the pattern exists.
            if cached_bool(el, UIA_IsTogglePatternAvailablePropertyId) {
                match cached_i32(el, UIA_ToggleToggleStatePropertyId) {
                    Some(1) => f |= Flags::CHECKED,
                    Some(2) => f |= Flags::MIXED,
                    _ => {}
                }
            }
            if cached_bool(el, UIA_IsSelectionItemPatternAvailablePropertyId) && cached_bool(el, UIA_SelectionItemIsSelectedPropertyId) {
                f |= Flags::SELECTED;
            }
            if cached_bool(el, UIA_IsExpandCollapsePatternAvailablePropertyId) {
                match cached_i32(el, UIA_ExpandCollapseExpandCollapseStatePropertyId) {
                    Some(0) if role != Role::Item || class.contains("Tree") => f |= Flags::COLLAPSED,
                    Some(1) => f |= Flags::EXPANDED,
                    _ => {}
                }
            }
            if el.CachedHasKeyboardFocus().map(|b| b.as_bool()).unwrap_or(false) {
                f |= Flags::FOCUSED;
            }
            if has_value && cached_bool(el, UIA_ValueIsReadOnlyPropertyId) && role == Role::Input {
                f |= Flags::READONLY;
            }
            let r = el.CachedBoundingRectangle().unwrap_or_default();
            let locator = {
                let n = crate::model::clip(&name, 60).replace('"', "'");
                if !aid.is_empty() && !aid.chars().all(|c| c.is_ascii_digit()) {
                    Some(format!("aid={aid} role={} name=\"{n}\"", role.code()))
                } else {
                    Some(format!("role={} name=\"{n}\"", role.code()))
                }
            };
            RawElement {
                key: key.to_string(),
                role,
                name,
                value,
                flags: Flags(f),
                rect: Rect { x: (r.left - cx) as f64, y: (r.top - cy) as f64, w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64 },
                locator,
            }
        }
    }

    fn element(&self, handle: &str, key: &str) -> Result<IUIAutomationElement, String> {
        if let Some(e) = self.elements.lock().unwrap().get(handle).and_then(|m| m.get(key)) {
            return Ok(e.0.clone());
        }
        // Not in the last snapshot: look again.
        for (k, el) in self.elements_of(handle, true)? {
            if k == key {
                return Ok(el);
            }
        }
        Err("element is gone".into())
    }

    fn native_hwnd(el: &IUIAutomationElement) -> Option<HWND> {
        unsafe { el.CachedNativeWindowHandle() }.ok().filter(|h| !h.is_invalid()).or_else(|| unsafe { el.CurrentNativeWindowHandle() }.ok().filter(|h| !h.is_invalid()))
    }

/// Classic BUTTON controls: do what a click does (state + BN_CLICKED to the parent) without
    /// BM_CLICK, which needs the window active and makes UIA's proxy activate it.
    fn press_win32_button(&self, b: HWND) -> Result<(), String> {
        use windows::Win32::UI::WindowsAndMessaging::{
            BM_GETCHECK, BM_SETCHECK, BN_CLICKED, GW_HWNDNEXT, GW_HWNDPREV, GWL_STYLE, GetDlgCtrlID, GetParent, GetWindow,
            GetWindowLongW, WM_COMMAND, WS_GROUP,
        };
        use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
        let send = |h: HWND, m: u32, wp: usize, lp: isize| -> isize {
            let mut res = 0usize;
            unsafe { SendMessageTimeoutW(h, m, WPARAM(wp), LPARAM(lp), SMTO_ABORTIFHUNG, 2000, Some(&mut res)) };
            res as isize
        };
        unsafe {
            if !IsWindowEnabled(b).as_bool() {
                return Err("the button is disabled".into());
            }
            let style = GetWindowLongW(b, GWL_STYLE) as u32;
            let kind = style & 0x0F;
            let class_of = |h: HWND| win::class(h).eq_ignore_ascii_case("Button");
            match kind {
                3 => {
                    // BS_AUTOCHECKBOX
                    let st = send(b, BM_GETCHECK, 0, 0);
                    send(b, BM_SETCHECK, if st == 1 { 0 } else { 1 }, 0);
                }
                6 => {
                    // BS_AUTO3STATE
                    let st = send(b, BM_GETCHECK, 0, 0);
                    send(b, BM_SETCHECK, ((st + 1) % 3) as usize, 0);
                }
                9 => {
                    // BS_AUTORADIOBUTTON: check it and clear the rest of its group
                    send(b, BM_SETCHECK, 1, 0);
                    // Unless it starts the group itself, walk back to the radio that does.
                    let mut h = b;
                    if style & WS_GROUP.0 == 0 {
                        loop {
                            match GetWindow(h, GW_HWNDPREV) {
                                Ok(p) if !p.is_invalid() && class_of(p) => {
                                    if (GetWindowLongW(p, GWL_STYLE) as u32) & 0x0F == 9 {
                                        send(p, BM_SETCHECK, 0, 0);
                                    }
                                    if (GetWindowLongW(p, GWL_STYLE) as u32) & WS_GROUP.0 != 0 {
                                        break;
                                    }
                                    h = p;
                                }
                                _ => break,
                            }
                        }
                    }
                    let mut h = b;
                    loop {
                        match GetWindow(h, GW_HWNDNEXT) {
                            Ok(n) if !n.is_invalid() && class_of(n) && (GetWindowLongW(n, GWL_STYLE) as u32) & WS_GROUP.0 == 0 => {
                                if (GetWindowLongW(n, GWL_STYLE) as u32) & 0x0F == 9 {
                                    send(n, BM_SETCHECK, 0, 0);
                                }
                                h = n;
                            }
                            _ => break,
                        }
                    }
                }
                7 => return Err("a group box has no action".into()),
                _ => {}
            }
            let id = GetDlgCtrlID(b) as usize;
            let parent = GetParent(b).map_err(|e| e.to_string())?;
            send(parent, WM_COMMAND, (BN_CLICKED as usize) << 16 | (id & 0xFFFF), b.0 as isize);
        }
        Ok(())
    }

    /// Default action without the mouse: Invoke, Toggle, Select, Expand, LegacyIAccessible.
    fn press(&self, handle: &str, key: &str) -> Result<(), String> {
        if let Some(i) = key.strip_prefix(MENU_KEY) {
            return self.press_menu_item(handle, i);
        }
        ensure_mta();
        let el = self.element(handle, key)?;
        if let Some(h) = Self::native_hwnd(&el)
            && win::class(h).eq_ignore_ascii_case("Button") {
                return self.press_win32_button(h);
            }
        unsafe {
            // A menu item with a submenu opens by Expand; its Invoke (Qt's) may do nothing.
            if el.CurrentControlType().is_ok_and(|t| t == UIA_MenuItemControlTypeId)
                && let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                && let Ok(st) = p.CurrentExpandCollapseState()
                && st != ExpandCollapseState_LeafNode
            {
                // A classic menu bar opens only for an active window: its menu is read instead.
                if st != ExpandCollapseState_Expanded
                    && let Some(h) = win::hwnd_from(handle)
                    && let Ok(name) = el.CurrentName()
                    && let Some(sub) = menu::bar_submenu(h, &name.to_string())
                {
                    self.show_menu(handle, Some(menu::items(sub)));
                    return Ok(());
                }
                return if st == ExpandCollapseState_Expanded { p.Collapse() } else { p.Expand() }.map_err(|e| format!("expand: {e}"));
            }
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                return p.Invoke().map_err(|e| format!("invoke: {e}"));
            }
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
                return p.Toggle().map_err(|e| format!("toggle: {e}"));
            }
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) {
                return p.Select().map_err(|e| format!("select: {e}"));
            }
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) {
                let st = p.CurrentExpandCollapseState().unwrap_or(ExpandCollapseState_Collapsed);
                return if st == ExpandCollapseState_Expanded { p.Collapse() } else { p.Expand() }.map_err(|e| format!("expand: {e}"));
            }
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                && p.DoDefaultAction().is_ok() {
                    return Ok(());
                }
        }
        // Classic controls accept posted clicks without focus.
        self.post_click(&el, Button::Left, 1, Mods::default())
    }

    /// The items of the classic menu shown for a window, as elements under its menu bar.
    fn menu_elements(&self, h: HWND, handle: &str) -> Vec<RawElement> {
        let Some(items) = self.menus.lock().unwrap().get(handle).cloned() else { return Vec::new() };
        let (cx, cy, _, _) = win::client_rect_screen(h).unwrap_or((0, 0, 0, 0));
        let (x, y) = win::menu_bar(h).map_or((0, 0), |b| (b.left - cx, b.bottom - cy));
        items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let mut f = 0u16;
                if !it.enabled {
                    f |= Flags::DISABLED;
                }
                if it.checked {
                    f |= Flags::CHECKED;
                }
                if it.sub.is_some() {
                    f |= Flags::COLLAPSED;
                }
                RawElement {
                    key: format!("{MENU_KEY}{i}"),
                    role: Role::Menu,
                    name: it.name.clone(),
                    value: None,
                    flags: Flags(f),
                    rect: crate::model::Rect { x: x as f64 + 8.0, y: y as f64 + 4.0 + 22.0 * i as f64, w: 200.0, h: 22.0 },
                    locator: None,
                }
            })
            .collect()
    }

    /// Show (Some) or close (None) the classic menu read for a window; its next look shows it.
    fn show_menu(&self, handle: &str, items: Option<Vec<menu::Item>>) {
        let mut m = self.menus.lock().unwrap();
        let changed = match items {
            Some(i) => {
                m.insert(handle.to_string(), i);
                true
            }
            None => m.remove(handle).is_some(),
        };
        if changed {
            self.cache.lock().unwrap().remove(handle);
        }
    }

    /// An item of a shown classic menu: a submenu shows next, a command runs through WM_COMMAND.
    fn press_menu_item(&self, handle: &str, index: &str) -> Result<(), String> {
        let h = hwnd(handle)?;
        let item = index
            .parse::<usize>()
            .ok()
            .and_then(|i| self.menus.lock().unwrap().get(handle).and_then(|m| m.get(i)).cloned())
            .ok_or("that menu is closed; open it again")?;
        if !item.enabled {
            return Err(format!("the menu item \"{}\" is disabled", item.name));
        }
        if let Some(sub) = item.sub {
            let sub = windows::Win32::UI::WindowsAndMessaging::HMENU(sub as *mut core::ffi::c_void);
            menu::open(h, sub, index.parse().unwrap_or(0));
            self.show_menu(handle, Some(menu::items(sub)));
            return Ok(());
        }
        self.show_menu(handle, None);
        menu::run(h, item.id)
    }

    fn post_click(&self, el: &IUIAutomationElement, button: Button, count: u8, mods: Mods) -> Result<(), String> {
        let target = Self::native_hwnd(el).ok_or("this element has no background action; use target isolate for real clicks")?;
        let r = unsafe { el.CachedBoundingRectangle().or_else(|_| el.CurrentBoundingRectangle()) }.unwrap_or_default();
        let (tx, ty, _, _) = win::client_rect_screen(target).ok_or("window is gone")?;
        let (x, y) = (((r.left + r.right) / 2 - tx).max(0), ((r.top + r.bottom) / 2 - ty).max(0));
        post_mouse(target, x, y, button, count, mods)
    }

    fn set_text(&self, handle: &str, key: &str, text: &str) -> Result<(), String> {
        ensure_mta();
        let el = self.element(handle, key)?;
        unsafe {
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                && p.SetValue(&BSTR::from(text)).is_ok() {
                    return Ok(());
                }
            if let Ok(num) = text.trim().parse::<f64>()
                && let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
                && p.SetValue(num).is_ok()
            {
                return Ok(());
            }
            if let Some(h) = Self::native_hwnd(&el) {
                let w: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
                let mut res = 0usize;
                let ok = SendMessageTimeoutW(h, WM_SETTEXT, WPARAM(0), LPARAM(w.as_ptr() as isize), SMTO_ABORTIFHUNG, 2000, Some(&mut res));
                if ok.0 != 0 {
                    return Ok(());
                }
            }
        }
        Err("this field takes no background input; use target isolate to type into it".into())
    }

    /// Insert text into a Win32 RichEdit control (`RichEditD2DPT`, Windows 11 Notepad): tries
    /// cross-process `EM_REPLACESEL` first (single atomic message, millisecond latency, preserves
    /// `\r\n` newlines and Unicode without dropping characters), falling back to synchronous
    /// `WM_CHAR` + `VK_RETURN` if the control declines `EM_REPLACESEL`.
    fn send_chars(&self, handle: &str, text: &str) -> Result<(), String> {
        use windows::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;
        const EM_REPLACESEL: u32 = 0x00C2;
        let h = hwnd(handle)?;
        let focus = focus_of(h).unwrap_or(h);
        let crlf = normalize_crlf(text);
        let wide: Vec<u16> = crlf.encode_utf16().chain(Some(0)).collect();
        let mut res = 0usize;
        let ok = unsafe {
            SendMessageTimeoutW(
                focus,
                EM_REPLACESEL,
                WPARAM(1),
                LPARAM(wide.as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                2000,
                Some(&mut res),
            )
        };
        if ok.0 != 0 {
            return Ok(());
        }
        for ch in text.chars() {
            if ch == '\n' {
                let mut r = 0usize;
                unsafe {
                    let _ = SendMessageTimeoutW(focus, WM_KEYDOWN, WPARAM(VK_RETURN.0 as usize), LPARAM(1), SMTO_ABORTIFHUNG, 1000, Some(&mut r));
                    let _ = SendMessageTimeoutW(focus, WM_KEYUP, WPARAM(VK_RETURN.0 as usize), LPARAM(0xC000_0001u32 as isize), SMTO_ABORTIFHUNG, 1000, Some(&mut r));
                }
                continue;
            }
            if ch == '\r' {
                continue;
            }
            let mut b = [0u16; 2];
            for u in ch.encode_utf16(&mut b) {
                let mut r = 0usize;
                let sent = unsafe { SendMessageTimeoutW(focus, WM_CHAR, WPARAM(*u as usize), LPARAM(1), SMTO_ABORTIFHUNG, 1000, Some(&mut r)) };
                if sent.0 == 0 {
                    return Err("the control did not accept text input".into());
                }
            }
        }
        Ok(())
    }

    /// Characters to the window's focused control, by posted messages.
    fn post_chars(&self, handle: &str, text: &str) -> Result<(), String> {
        let h = hwnd(handle)?;
        let focus = focus_of(h).unwrap_or(h);
        post_synthetic_focus(h, focus);
        for u in text.encode_utf16() {
            let ch = if u == b'\n' as u16 { b'\r' as u16 } else { u };
            unsafe { PostMessageW(Some(focus), WM_CHAR, WPARAM(ch as usize), LPARAM(1)) }.map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn post_key(&self, handle: &str, chord: &Chord) -> Result<(), String> {
        if chord.mods.ctrl || chord.mods.alt || chord.mods.meta {
            return Err(format!(
                "{} needs a real keyboard state; run the app with target isolate (child session) or target vfocus for hotkeys",
                chord.key
            ));
        }
        let h = hwnd(handle)?;
        let focus = focus_of(h).unwrap_or(h);
        post_synthetic_focus(h, focus);
        let def = crate::web::keys::key_def(chord);
        if def.vk == 0 {
            return self.post_chars(handle, &chord.key);
        }
        let ext_bit = if def.extended { 1u32 << 24 } else { 0 };
        unsafe {
            PostMessageW(Some(focus), WM_KEYDOWN, WPARAM(def.vk as usize), LPARAM((1u32 | ext_bit) as isize)).map_err(|e| e.to_string())?;
            if let Some(t) = def.text.as_deref().filter(|t| *t != "\r" || chord.key == "Enter" || chord.key == "NumpadEnter") {
                for u in t.encode_utf16() {
                    PostMessageW(Some(focus), WM_CHAR, WPARAM(u as usize), LPARAM(1)).map_err(|e| e.to_string())?;
                }
            }
            PostMessageW(Some(focus), WM_KEYUP, WPARAM(def.vk as usize), LPARAM((0xC000_0001u32 | ext_bit) as isize)).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn post_key_state(&self, handle: &str, chord: &Chord, down: bool) -> Result<(), String> {
        if chord.mods.ctrl || chord.mods.alt || chord.mods.meta {
            return Err(format!(
                "{} needs a real keyboard state; run the app with target isolate (child session) or target vfocus",
                chord.key
            ));
        }
        let h = hwnd(handle)?;
        let focus = focus_of(h).unwrap_or(h);
        let def = crate::web::keys::key_def(chord);
        if def.vk == 0 {
            return if down { self.post_chars(handle, &chord.key) } else { Ok(()) };
        }
        let ext_bit = if def.extended { 1u32 << 24 } else { 0 };
        unsafe {
            if down {
                post_synthetic_focus(h, focus);
                PostMessageW(Some(focus), WM_KEYDOWN, WPARAM(def.vk as usize), LPARAM((1u32 | ext_bit) as isize)).map_err(|e| e.to_string())?;
                if let Some(t) = def.text.as_deref().filter(|t| *t != "\r" || chord.key == "Enter" || chord.key == "NumpadEnter") {
                    for u in t.encode_utf16() {
                        PostMessageW(Some(focus), WM_CHAR, WPARAM(u as usize), LPARAM(1)).map_err(|e| e.to_string())?;
                    }
                }
            } else {
                PostMessageW(Some(focus), WM_KEYUP, WPARAM(def.vk as usize), LPARAM((0xC000_0001u32 | ext_bit) as isize)).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// Classic combo boxes: select by message and tell the parent, as a user's pick would.
    fn select_win32_combo(&self, combo: HWND, option: &str) -> Result<(), String> {
        use windows::Win32::UI::WindowsAndMessaging::{CB_ERR, CB_FINDSTRING, CB_FINDSTRINGEXACT, CB_SETCURSEL, CBN_SELCHANGE, GetDlgCtrlID, GetParent, WM_COMMAND};
        let w: Vec<u16> = option.encode_utf16().chain(Some(0)).collect();
        let send = |h: HWND, m: u32, wp: usize, lp: isize| -> isize {
            let mut res = 0usize;
            unsafe { SendMessageTimeoutW(h, m, WPARAM(wp), LPARAM(lp), SMTO_ABORTIFHUNG, 2000, Some(&mut res)) };
            res as isize
        };
        let mut idx = send(combo, CB_FINDSTRINGEXACT, usize::MAX, w.as_ptr() as isize);
        if idx == CB_ERR as isize {
            idx = send(combo, CB_FINDSTRING, usize::MAX, w.as_ptr() as isize);
        }
        if idx == CB_ERR as isize {
            return Err(format!("no option \"{option}\""));
        }
        send(combo, CB_SETCURSEL, idx as usize, 0);
        unsafe {
            let id = GetDlgCtrlID(combo) as usize;
            if let Ok(parent) = GetParent(combo) {
                send(parent, WM_COMMAND, (CBN_SELCHANGE as usize) << 16 | (id & 0xFFFF), combo.0 as isize);
            }
        }
        Ok(())
    }

    fn select_option(&self, handle: &str, key: &str, option: &str) -> Result<(), String> {
        ensure_mta();
        let el = self.element(handle, key)?;
        let class = unsafe { el.CachedClassName().or_else(|_| el.CurrentClassName()) }.map(|b| b.to_string()).unwrap_or_default();
        if class == "ComboBox"
            && let Some(h) = Self::native_hwnd(&el) {
                return self.select_win32_combo(h, option);
            }
        let u = &self.uia.0;
        unsafe {
            let ec = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId).ok();
            if let Some(p) = &ec {
                let _ = p.Expand();
            }
            let want = option.trim().to_lowercase();
            let items = el.FindAll(TreeScope_Descendants, &u.auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ListItemControlTypeId.0)).map_err(|e| e.to_string())?);
            let mut found: Option<IUIAutomationElement> = None;
            if let Ok(items) = items {
                let n = items.Length().unwrap_or(0);
                for i in 0..n {
                    if let Ok(it) = items.GetElement(i) {
                        let name = it.CurrentName().map(|b| b.to_string()).unwrap_or_default().to_lowercase();
                        if name == want || (found.is_none() && name.contains(&want)) {
                            found = Some(it);
                            if name == want {
                                break;
                            }
                        }
                    }
                }
            }
            let result = match &found {
                Some(it) => it
                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                    .map_err(|_| "option cannot be selected".to_string())
                    .and_then(|p| p.Select().map_err(|e| e.to_string())),
                None => match el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                    Ok(v) => v.SetValue(&BSTR::from(option)).map_err(|e| e.to_string()),
                    Err(_) => Err(format!("no option \"{option}\"")),
                },
            };
            if let Some(p) = &ec {
                let _ = p.Collapse();
            }
            result
        }
    }

    fn scroll_into_view(&self, handle: &str, key: &str) -> Result<(), String> {
        ensure_mta();
        let el = self.element(handle, key)?;
        unsafe {
            match el.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId) {
                Ok(p) => p.ScrollIntoView().map_err(|e| e.to_string()),
                Err(_) => Ok(()),
            }
        }
    }

    fn wheel(&self, handle: &str, dx: f64, dy: f64) -> Result<(), String> {
        ensure_mta();
        let h = hwnd(handle)?;
        let u = &self.uia.0;
        unsafe {
            let root = u.auto.ElementFromHandle(h).map_err(|e| e.to_string())?;
            let cond = u.auto.CreatePropertyCondition(UIA_IsScrollPatternAvailablePropertyId, &VARIANT::from(true)).map_err(|e| e.to_string())?;
            let sc = root.FindFirst(TreeScope_Subtree, &cond).map_err(|_| "nothing scrollable in this window".to_string())?;
            let p = sc.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).map_err(|e| e.to_string())?;
            let steps = |d: f64| ((d.abs() / 100.0).ceil() as i32).max(if d != 0.0 { 1 } else { 0 });
            let amt = |d: f64| if d > 0.0 { ScrollAmount_SmallIncrement } else { ScrollAmount_SmallDecrement };
            for _ in 0..steps(dy) {
                p.Scroll(ScrollAmount_NoAmount, amt(dy)).map_err(|e| e.to_string())?;
            }
            for _ in 0..steps(dx) {
                p.Scroll(amt(dx), ScrollAmount_NoAmount).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn text_of(&self, handle: &str) -> Result<String, String> {
        ensure_mta();
        let h = hwnd(handle)?;
        let u = &self.uia.0;
        let mut out = win::title(h);
        out.push('\n');
        unsafe {
            let root = u.auto.ElementFromHandle(h).map_err(|e| e.to_string())?;
            let arr = root.FindAllBuildCache(TreeScope_Descendants, &u.text_cond, &u.cache).map_err(|e| e.to_string())?;
            let n = arr.Length().unwrap_or(0);
            let mut seen = HashSet::new();
            for i in 0..n {
                let Ok(el) = arr.GetElement(i) else { continue };
                let name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
                let val = el.GetCachedPropertyValue(UIA_ValueValuePropertyId).ok().and_then(|v| var_str(&v)).unwrap_or_default();
                for t in [name, val] {
                    let t = t.trim().to_string();
                    if !t.is_empty() && seen.insert(t.clone()) {
                        out.push_str(&t);
                        out.push('\n');
                    }
                }
            }
        }
        Ok(out)
    }

    /// Window text, reused while change events say nothing moved.
    fn text_cached(&self, handle: &str) -> Result<String, String> {
        let h = hwnd(handle)?;
        let hooked = watch_window(h);
        let v = version(h);
        if hooked {
            if let Some((g, at, t)) = self.texts.lock().unwrap().get(handle)
                && *g == v && at.elapsed() < CACHE_MAX_AGE {
                    return Ok(t.clone());
                }
            let t = self.text_of(handle)?;
            self.texts.lock().unwrap().insert(handle.to_string(), (v, Instant::now(), t.clone()));
            return Ok(t);
        }
        self.text_of(handle)
    }

    fn check(&self, handle: &str, cond: &DCond) -> Result<bool, String> {
        Ok(match cond {
            DCond::Text(t) => self.text_cached(handle)?.to_lowercase().contains(&t.to_lowercase()),
            DCond::NoText(t) => !self.text_cached(handle)?.to_lowercase().contains(&t.to_lowercase()),
            DCond::Title(t) => win::title(hwnd(handle)?).to_lowercase().contains(&t.to_lowercase()),
            DCond::Url(_) => false,
            DCond::Exists(k) => self.elements_of(handle, false)?.iter().any(|(key, _)| key == k),
            DCond::Gone(k) => !self.elements_of(handle, false)?.iter().any(|(key, _)| key == k),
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

    /// Chromium (Electron apps, VS Code, Teams) builds its accessibility tree only once a UI
    /// Automation client asks, and builds it in the background: hold a launch until its web
    /// content is in the tree, so the first element list shows the app rather than a bare frame.
    fn wait_web_content(&self, h: HWND) {
        if !win::class(h).starts_with("Chrome_WidgetWin") {
            return;
        }
        ensure_mta();
        let handle = win::handle_of(h);
        let u = &self.uia.0;
        let Ok(document) = (unsafe { u.auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_DocumentControlTypeId.0)) }) else {
            return;
        };
        let page = || {
            let Ok(doc) = (unsafe { u.auto.ElementFromHandle(h).and_then(|r| r.FindFirst(TreeScope_Descendants, &document)) }) else {
                return Page::NoDocument;
            };
            // A page whose script builds the UI (VS Code's workbench) is an empty document at first.
            if unsafe { doc.FindFirst(TreeScope_Descendants, &u.interactive) }.is_ok() { Page::Content } else { Page::Empty }
        };
        let deadline = Instant::now() + WEB_CONTENT_MAX;
        let mut samples = Vec::new();
        loop {
            let n = self.elements_of(&handle, false).map(|v| v.len()).unwrap_or(0);
            samples.push((n, page()));
            if web_content_ready(&samples) || Instant::now() >= deadline {
                crate::log!("web content of {handle}: {samples:?}");
                return;
            }
            std::thread::sleep(WEB_CONTENT_POLL);
        }
    }

    /// Wait briefly for a freshly launched UWP `ApplicationFrameWindow` to mount its XAML content
    /// beyond the three titlebar buttons (Minimize/Maximize/Close), so the first snapshot shows the
    /// live app instead of an empty splash frame. Exits on the first poll if already ready.
    /// Returns true once content mounted (or for non-UWP frames).
    fn wait_uwp_content(&self, h: HWND, has_cross_session_conflict: bool) -> bool {
        if !win::is_uwp_frame(h) {
            return true;
        }
        let handle = win::handle_of(h);
        let max_wait = if has_cross_session_conflict { Duration::from_millis(1500) } else { Duration::from_secs(4) };
        let deadline = Instant::now() + max_wait;
        loop {
            let n = self.elements_of(&handle, false).map(|v| v.len()).unwrap_or(0);
            if uwp_content_ready(n) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Start a packaged (Store, MSIX) app by its AppUserModelID. Windows activates it itself, so it
    /// cannot be started off-screen: its window is parked as soon as it shows, and the launch guard
    /// gives the foreground back if it takes it.
    fn launch_packaged(&self, app_id: &str, args: &str) -> Result<TargetInfo, String> {
        use windows::Win32::System::Com::CLSCTX_LOCAL_SERVER;
        use windows::Win32::UI::Shell::{ACTIVATEOPTIONS, AO_NOERRORUI, AO_NOSPLASHSCREEN, ApplicationActivationManager, IApplicationActivationManager};
        let before = events::before_launch();
        let before_wins = snapshot_app_windows();
        let pid = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let m: IApplicationActivationManager =
                CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER).map_err(|e| format!("activation manager: {e}"))?;
            m.ActivateApplication(&HSTRING::from(app_id), &HSTRING::from(args), ACTIVATEOPTIONS(AO_NOERRORUI.0 | AO_NOSPLASHSCREEN.0))
                .map_err(|e| format!("start {app_id}: {e}"))?
        };
        self.launched_pids.lock().unwrap().insert(pid);
        let pid_path = win::process_path(pid);
        let pkg_root = win::uwp_package_root(&pid_path);
        if self.real_input {
            let h = wait_window(pid, app_id, &before_wins, true)?;
            let _ = input::bring_to_front(h);
            let handle = win::handle_of(h);
            self.launched.lock().unwrap().insert(handle.clone());
            let conflict = pkg_root.as_deref().and_then(find_cross_session_package_conflict);
            if let Some(root) = pkg_root {
                self.launched_packages.lock().unwrap().insert(handle.clone(), root);
            }
            let ready = self.wait_uwp_content(h, conflict.is_some());
            let content_pid = win::content_pid(h);
            let app_name = resolved_app_name(content_pid, &pid_path);
            if content_pid != 0 && !app_name.eq_ignore_ascii_case("applicationframehost.exe") {
                self.launched_pids.lock().unwrap().insert(content_pid);
            }
            if !ready
                && let Some((other_session, other_exe)) = conflict
            {
                self.launch_notes.lock().unwrap().insert(
                    handle.clone(),
                    format!(
                        "another instance of {other_exe} from the same Store package is running in session {other_session} and may hold shared LocalState locks; close or drive the session {other_session} instance"
                    ),
                );
            }
            return Ok(TargetInfo { kind: Kind::Window, handle, title: win::title(h), app: app_name });
        }
        events::guard(pid, before, LAUNCH_GUARD);
        let h = wait_window(pid, app_id, &before_wins, false)?;
        let real_pid = win::pid_of(h);
        let content_pid = win::content_pid(h);
        let guard_pid = if real_pid != 0 && real_pid != pid {
            events::guard(real_pid, before, LAUNCH_GUARD);
            real_pid
        } else {
            pid
        };
        park_restore(h);
        let handle = win::handle_of(h);
        self.launched.lock().unwrap().insert(handle.clone());
        self.guarded.lock().unwrap().insert(handle.clone(), guard_pid);
        Ok(TargetInfo { kind: Kind::Window, handle, title: win::title(h), app: resolved_app_name(content_pid, &pid_path) })
    }

    fn launch_parked(&self, app: &str, args: &str) -> Result<TargetInfo, String> {
        let exe = resolve_exe(app).ok_or_else(|| format!("cannot find '{app}'"))?;
        // A main window placed by the system opens off-screen and inactive; windows the app places
        // itself are moved off the screen by the launch guard as soon as they show.
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESHOWWINDOW | STARTF_USEPOSITION,
            wShowWindow: SW_SHOWNOACTIVATE.0 as u16,
            dwX: win::PARK_X as u32,
            dwY: win::PARK_Y as u32,
            ..Default::default()
        };
        let before = events::before_launch();
        let before_wins = snapshot_app_windows();
        let pid = spawn(&exe, args, &si, BELOW_NORMAL_PRIORITY_CLASS)?;
        events::guard(pid, before, LAUNCH_GUARD);
        let h = wait_window(pid, &exe, &before_wins, false)?;
        let real_pid = win::pid_of(h);
        let guard_pid = if real_pid != 0 && real_pid != pid {
            events::guard(real_pid, before, LAUNCH_GUARD);
            real_pid
        } else {
            pid
        };
        park_restore(h);
        let handle = win::handle_of(h);
        self.launched.lock().unwrap().insert(handle.clone());
        self.guarded.lock().unwrap().insert(handle.clone(), guard_pid);
        Ok(TargetInfo { kind: Kind::Window, handle, title: win::title(h), app: resolved_app_name(real_pid, &exe) })
    }

    /// On a desktop nobody sees (the hidden one of `target isolate`) windows keep the place the
    /// app gives them: there is nothing to hide, and OpenGL presents only where a window lies on
    /// a monitor.
    fn launch_unseen(&self, app: &str, args: &str) -> Result<TargetInfo, String> {
        let exe = resolve_exe(app).ok_or_else(|| format!("cannot find '{app}'"))?;
        let conflict = isolate_env::another_instance_running(&exe, &mut self.launched_pids.lock().unwrap());
        let plan = isolate_env::plan(&exe, args, conflict, &crate::config::data_dir());
        isolate_env::prepare(&plan);
        let env = plan.env.as_deref().map(isolate_env::env_block);
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: SW_SHOWNOACTIVATE.0 as u16,
            ..Default::default()
        };
        let before_wins = snapshot_app_windows();
        let pid = spawn_with_env(&exe, &plan.args, &si, BELOW_NORMAL_PRIORITY_CLASS, env.as_deref())?;
        self.launched_pids.lock().unwrap().insert(pid);
        let h = wait_window(pid, &exe, &before_wins, true)?;
        let real_pid = win::content_pid(h);
        let app_name = resolved_app_name(real_pid, &exe);
        if real_pid != 0 && !app_name.eq_ignore_ascii_case("applicationframehost.exe") {
            self.launched_pids.lock().unwrap().insert(real_pid);
        }
        let handle = win::handle_of(h);
        self.launched.lock().unwrap().insert(handle.clone());
        if let Some(note) = plan.note {
            self.launch_notes.lock().unwrap().insert(handle.clone(), note);
        }
        Ok(TargetInfo { kind: Kind::Window, handle, title: win::title(h), app: app_name })
    }
}

/// Start `exe` with `args` in its own folder, as Explorer does (some apps, Qt ones among them,
/// find their parts only from there); its process id.
fn spawn(exe: &str, args: &str, si: &STARTUPINFOW, flags: PROCESS_CREATION_FLAGS) -> Result<u32, String> {
    spawn_with_env(exe, args, si, flags, None)
}

fn spawn_with_env(exe: &str, args: &str, si: &STARTUPINFOW, flags: PROCESS_CREATION_FLAGS, env: Option<&[u16]>) -> Result<u32, String> {
    let cmd = if args.is_empty() { format!("\"{exe}\"") } else { format!("\"{exe}\" {args}") };
    let mut cmdw: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
    let dir = std::path::Path::new(exe).parent().filter(|d| d.is_dir()).map(|d| HSTRING::from(d.as_os_str()));
    let mut pi = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            &HSTRING::from(exe),
            Some(PWSTR(cmdw.as_mut_ptr())),
            None,
            None,
            false,
            flags | CREATE_UNICODE_ENVIRONMENT,
            env.map(|b| b.as_ptr().cast()),
            dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            si,
            &mut pi,
        )
        .map_err(|e| {
            if e.code() == windows::Win32::Foundation::ERROR_ELEVATION_REQUIRED.to_hresult() {
                format!("start {exe}: it runs only as administrator, and UIPI would keep cua-mcp's input from it anyway; run cua-mcp as administrator to drive it")
            } else {
                format!("start {exe}: {e}")
            }
        })?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(pi.dwProcessId)
}

/// The desktop the user sees; a desktop made with CreateDesktop is never shown.
fn users_desktop(desktop: &str) -> bool {
    desktop.eq_ignore_ascii_case("Default")
}

/// Windows starts a packaged app on the user's own desktop whoever asks: asked from any other
/// desktop (the hidden one of `target isolate`), it would show up in front of the user.
fn packaged_refusal(desktop: &str) -> Option<String> {
    (!users_desktop(desktop)).then(|| {
        "a packaged app (app id) is started by Windows on the user's own desktop, so the hidden desktop cannot hold it; use isolate: \"child\" (the child session) or target launch, which parks it".to_string()
    })
}

fn snapshot_app_windows() -> HashSet<isize> {
    win::app_windows().into_iter().map(|h| h.0 as isize).collect()
}

fn resolved_app_name(real_pid: u32, fallback_exe: &str) -> String {
    if real_pid != 0 {
        let name = win::exe_name(&win::process_path(real_pid));
        if !name.is_empty() {
            return name;
        }
    }
    win::exe_name(fallback_exe)
}

fn is_titled_visible(h: HWND) -> bool {
    let vis = unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h).as_bool() };
    vis && !win::is_cloaked(h) && !win::is_uwp_core_window(h) && !win::title(h).is_empty()
}

/// True when a UWP `ApplicationFrameWindow` has mounted interactive content beyond its 3 titlebar
/// caption buttons (Minimize, Maximize, Close).
fn uwp_content_ready(interactive_count: usize) -> bool {
    interactive_count > 3
}

/// True when a window is cua-mcp's own console host (e.g. Windows Terminal hosting `session-agent`).
fn is_own_console_window_meta(exe: &str, title: &str) -> bool {
    matches!(exe_stem(exe).as_str(), "windowsterminal" | "conhost" | "openconsole") && title.to_ascii_lowercase().contains("cua-mcp")
}

fn is_own_console_window(h: HWND) -> bool {
    let exe = win::exe_name(&win::process_path(win::pid_of(h)));
    is_own_console_window_meta(&exe, &win::title(h))
}

/// Normalize `\n` and bare `\r` to `\r\n` for Win32 Edit/RichEdit `EM_REPLACESEL`.
fn normalize_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push_str("\r\n");
        } else if c == '\n' {
            out.push_str("\r\n");
        } else {
            out.push(c);
        }
    }
    out
}

/// True when a Chromium command line belongs to cua-mcp's own parked agent browser profile.
fn is_agent_browser_cmdline(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("chrome-profile") && lower.contains("cua-mcp")
}

fn is_parked_agent_browser(h: HWND) -> bool {
    win::class(h).starts_with("Chrome_WidgetWin")
        && win::frame_bounds(h).is_some_and(|r| r.left <= win::PARK_X + 100)
        && win::command_line(win::pid_of(h)).is_some_and(|c| is_agent_browser_cmdline(&c))
}

/// If another process from the same Store package (`pkg_root`) is already running in a different
/// session, return `(session_id, exe_name)` so the caller can warn about shared `LocalState` locks.
fn find_cross_session_package_conflict(pkg_root: &str) -> Option<(u32, String)> {
    let mine = win::current_session();
    for (p, name) in win::running_processes() {
        let Some(sess) = win::session_of(p) else { continue };
        if sess == mine {
            continue;
        }
        let path = win::process_path(p);
        if win::uwp_package_root(&path).as_deref() == Some(pkg_root) {
            return Some((sess, if name.is_empty() { win::exe_name(&path) } else { name }));
        }
    }
    None
}

/// Terminate lingering background/tray helper processes of a Store package (`pkg_root`) strictly
/// within the current session after its last visible window has closed, so isolated child-session
/// launches never leave locked `LocalState` databases (e.g. Unigram `Telegram.Stub.exe` + `td.binlog`).
fn cleanup_isolated_package_in_session(pkg_root: &str) {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    let still_open = win::app_windows()
        .into_iter()
        .any(|w| win::uwp_package_root(&win::process_path(win::content_pid(w))).as_deref() == Some(pkg_root));
    if still_open {
        return;
    }
    let mine = win::current_session();
    let me = std::process::id();
    for (p, _) in win::running_processes() {
        if p == me || win::session_of(p) != Some(mine) {
            continue;
        }
        let path = win::process_path(p);
        if win::uwp_package_root(&path).as_deref() == Some(pkg_root) {
            unsafe {
                if let Ok(hp) = OpenProcess(PROCESS_TERMINATE, false, p) {
                    let _ = TerminateProcess(hp, 0);
                    let _ = CloseHandle(hp);
                }
            }
        }
    }
}

fn descendant_pids(root: u32, links: &[(u32, u32)]) -> HashSet<u32> {
    let mut tree = HashSet::new();
    tree.insert(root);
    let mut changed = true;
    while changed {
        changed = false;
        for &(pid, ppid) in links {
            if pid != 0 && tree.contains(&ppid) && tree.insert(pid) {
                changed = true;
            }
        }
    }
    tree.remove(&root);
    tree
}

fn exe_stem(path_or_name: &str) -> String {
    let name = win::exe_name(path_or_name).to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

fn exe_matches_launch(win_exe: &str, launched: &str) -> bool {
    let w = exe_stem(win_exe);
    if w.is_empty() {
        return false;
    }
    if is_app_id(launched) {
        if w == "applicationframehost" {
            return true;
        }
        let pkg = launched.split('_').next().unwrap_or(launched).to_ascii_lowercase();
        let short = pkg.strip_prefix("microsoft.").unwrap_or(&pkg).replace(['.', '-'], "");
        return w.len() >= 4 && !short.is_empty() && (short.contains(&w) || w.contains(&short));
    }
    let l = exe_stem(launched);
    if w == l {
        return true;
    }
    matches!(
        (l.as_str(), w.as_str()),
        ("calc", "calculatorapp" | "applicationframehost")
            | ("wt", "windowsterminal")
            | ("cmd" | "powershell" | "pwsh", "windowsterminal" | "conhost" | "openconsole")
            | ("pbrush", "mspaint")
            | ("write", "wordpad")
            | ("ms-settings", "systemsettings" | "applicationframehost")
    )
}

fn is_shell_background_exe(win_exe: &str, title: &str) -> bool {
    if is_own_console_window_meta(win_exe, title) {
        return true;
    }
    matches!(
        exe_stem(win_exe).as_str(),
        "" | "explorer"
            | "searchhost"
            | "startmenuexperiencehost"
            | "shellhost"
            | "textinputhost"
            | "widgetboard"
            | "crossdeviceresume"
            | "lockapp"
            | "runtimebroker"
            | "sihost"
            | "taskhostw"
            | "ctfmon"
            | "tabtip"
            | "cua-mcp"
            | "windowsterminal"
            | "conhost"
            | "openconsole"
    )
}

/// Wait for the first visible, titled window of a just-started app: direct non-CoreWindow PID
/// first, then UWP `ApplicationFrameWindow` hosting `pid` or a descendant, then descendant
/// processes (multi-process apps such as Windows 11 Notepad `/SESSION` or Electron), then brokered
/// / App Execution Alias windows that appear after launch (such as `calc.exe` ->
/// `ApplicationFrameHost.exe`).
fn wait_window(pid: u32, exe: &str, before_wins: &HashSet<isize>, isolated: bool) -> Result<HWND, String> {
    let started = Instant::now();
    let deadline = started + Duration::from_secs(15);
    let me = std::process::id();
    loop {
        let own: Vec<HWND> = win::windows_of(pid).into_iter().filter(|h| is_titled_visible(*h)).collect();
        if let Some(&h) = own.iter().find(|h| !before_wins.contains(&(h.0 as isize))).or_else(|| own.first()) {
            return Ok(h);
        }

        let links = win::processes_with_parents();
        let pid_alive = links.iter().any(|&(p, _)| p == pid);

        let desc = descendant_pids(pid, &links);
        let mut target_pids = desc.clone();
        target_pids.insert(pid);
        if let Some(frame) = win::uwp_frame_for_pids(&target_pids) {
            let fresh_frame = !before_wins.contains(&(frame.0 as isize));
            if fresh_frame || (is_app_id(exe) && started.elapsed() >= Duration::from_millis(350)) {
                return Ok(frame);
            }
        }
        if let Some(h) = win::windows_of_any(&desc)
            .into_iter()
            .find(|h| is_titled_visible(*h) && !before_wins.contains(&(h.0 as isize)))
        {
            return Ok(h);
        }

        let elapsed = started.elapsed();
        if !pid_alive || elapsed >= Duration::from_millis(350) {
            let fresh: Vec<(HWND, String, String, String)> = win::app_windows()
                .into_iter()
                .filter(|h| !before_wins.contains(&(h.0 as isize)) && win::pid_of(*h) != me)
                .map(|h| {
                    let frame_exe = win::exe_name(&win::process_path(win::pid_of(h)));
                    let content_exe = win::exe_name(&win::process_path(win::content_pid(h)));
                    (h, frame_exe, content_exe, win::title(h))
                })
                .collect();
            if let Some((h, _, _, _)) = fresh.iter().find(|(_, fexe, cexe, title)| {
                !is_own_console_window_meta(fexe, title)
                    && !is_own_console_window_meta(cexe, title)
                    && (exe_matches_launch(fexe, exe) || exe_matches_launch(cexe, exe))
            }) {
                return Ok(*h);
            }
            // Wait long enough for slow cold-starting MSIX/Electron apps to match by PID/descendant/exe
            // before falling back to any non-shell window on an isolated desktop.
            if isolated
                && elapsed >= Duration::from_secs(3)
                && let Some((h, _, _, _)) = fresh.iter().find(|(_, fexe, cexe, title)| !is_shell_background_exe(fexe, title) && !is_shell_background_exe(cexe, title))
            {
                return Ok(*h);
            }
        }

        if Instant::now() >= deadline {
            let desc_wins: Vec<String> = win::windows_of_any(&desc)
                .into_iter()
                .map(|h| {
                    let vis = unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h).as_bool() };
                    format!("{:x}(pid={} vis={vis} cloak={} cls={} title={:?})", h.0 as usize, win::pid_of(h), win::is_cloaked(h), win::class(h), win::title(h))
                })
                .collect();
            crate::log!("wait_window timeout pid={pid} alive={pid_alive} exe={exe} desc={desc:?} desc_wins={desc_wins:?}");
            return Err(format!("{exe} started (pid {pid}) but showed no window of its own in 15s"));
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Put a launched window off-screen without activating it. SetWindowPlacement is not used: it pulls
/// a placement that is off every monitor back onto the screen, which is what showed windows.
pub fn park_restore(h: HWND) {
    if win::is_minimized(h) {
        unsafe {
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        }
    }
    win::park_offscreen(h);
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

fn wm_mouse_info(button: Button, mods: Mods) -> (u32, u32, usize, usize) {
    use windows::Win32::UI::WindowsAndMessaging::{
        WM_MBUTTONDOWN, WM_MBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
    };
    let mk_mod = (if mods.shift { 0x0004usize } else { 0 }) | (if mods.ctrl { 0x0008usize } else { 0 });
    let (down, up, bmk, xhi) = match button {
        Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, 0x0001usize, 0usize),
        Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, 0x0002usize, 0usize),
        Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, 0x0010usize, 0usize),
        Button::Back => (WM_XBUTTONDOWN, WM_XBUTTONUP, 0x0020usize, 1usize << 16),
        Button::Forward => (WM_XBUTTONDOWN, WM_XBUTTONUP, 0x0040usize, 2usize << 16),
    };
    (down, up, xhi | bmk | mk_mod, xhi | mk_mod)
}

fn deepest_child_at(top: HWND, x: i32, y: i32) -> (HWND, LPARAM) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::MapWindowPoints;
    use windows::Win32::UI::WindowsAndMessaging::{CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, ChildWindowFromPointEx};
    let mut target = top;
    let mut p = POINT { x, y };
    unsafe {
        loop {
            let c = ChildWindowFromPointEx(target, p, CWP_SKIPINVISIBLE | CWP_SKIPDISABLED);
            if c.is_invalid() || c == target {
                break;
            }
            let mut pts = [p];
            MapWindowPoints(Some(target), Some(c), &mut pts);
            p = pts[0];
            target = c;
        }
    }
    let k = win::logical_scale(target);
    let (lx, ly) = ((p.x as f64 / k).round() as i32, (p.y as f64 / k).round() as i32);
    let lp = LPARAM(((ly as u32 as isize & 0xFFFF) << 16) | (lx as u32 as isize & 0xFFFF));
    (target, lp)
}

fn lparam_for(target: HWND, top: HWND, x: i32, y: i32) -> LPARAM {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::MapWindowPoints;
    let mut pts = [POINT { x, y }];
    if target != top {
        unsafe {
            MapWindowPoints(Some(top), Some(target), &mut pts);
        }
    }
    let k = win::logical_scale(target);
    let (lx, ly) = ((pts[0].x as f64 / k).round() as i32, (pts[0].y as f64 / k).round() as i32);
    LPARAM(((ly as u32 as isize & 0xFFFF) << 16) | (lx as u32 as isize & 0xFFFF))
}

/// Send window-local synthetic activation/focus messages without moving OS foreground focus.
/// Helps classic Win32/Qt/WPF controls accept background `PostMessage` clicks and typing while a
/// fullscreen game keeps the real system foreground.
fn post_synthetic_focus(top: HWND, target: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{WM_ACTIVATE, WM_NCACTIVATE, WM_SETFOCUS};
    unsafe {
        let _ = PostMessageW(Some(top), WM_NCACTIVATE, WPARAM(1), LPARAM(0));
        let _ = PostMessageW(Some(top), WM_ACTIVATE, WPARAM(1 /* WA_ACTIVE */), LPARAM(0));
        let _ = PostMessageW(Some(target), WM_SETFOCUS, WPARAM(0), LPARAM(0));
    }
}

/// Posted mouse messages at a physical client point of `top`, sent to the deepest child under it.
/// Posted coordinates are not DPI-virtualized, so they are converted to that child's own units.
/// Works for apps that read WM_*BUTTON* messages; apps that read the real cursor need child session or vfocus.
fn post_mouse(top: HWND, x: i32, y: i32, button: Button, count: u8, mods: Mods) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
    if mods.alt || mods.meta {
        return Err("Alt/Win modifier clicks need a real keyboard state; use target isolate (child session) or target vfocus".into());
    }
    let (target, lp) = deepest_child_at(top, x, y);
    let (down, up, mk, mk_up) = wm_mouse_info(button, mods);
    let mk_move = mk_up & 0xFFFF;
    post_synthetic_focus(top, target);
    unsafe {
        PostMessageW(Some(target), WM_MOUSEMOVE, WPARAM(mk_move), lp).map_err(|e| e.to_string())?;
        for i in 0..count.max(1) {
            let d = if i == 1 && button == Button::Left { WM_LBUTTONDBLCLK } else { down };
            PostMessageW(Some(target), d, WPARAM(mk), lp).map_err(|e| e.to_string())?;
            PostMessageW(Some(target), up, WPARAM(mk_up), lp).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn post_mouse_state(top: HWND, x: i32, y: i32, button: Button, mods: Mods, down_state: bool) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
    if mods.alt || mods.meta {
        return Err("Alt/Win modifier mouse actions need a real keyboard state; use target isolate (child session)".into());
    }
    let (target, lp) = deepest_child_at(top, x, y);
    let (down, up, mk, mk_up) = wm_mouse_info(button, mods);
    unsafe {
        PostMessageW(Some(target), WM_MOUSEMOVE, WPARAM(if down_state { mk_up & 0xFFFF } else { mk & 0xFFFF }), lp).map_err(|e| e.to_string())?;
        let (msg, wp) = if down_state { (down, mk) } else { (up, mk_up) };
        PostMessageW(Some(target), msg, WPARAM(wp), lp).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn post_drag(top: HWND, from: (i32, i32), to: (i32, i32), button: Button, mods: Mods, duration_ms: Option<u64>) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
    if mods.alt || mods.meta {
        return Err("Alt/Win modifier drag needs a real keyboard state; use target isolate (child session)".into());
    }
    let (x1, y1) = from;
    let (x2, y2) = to;
    let (target, lp1) = deepest_child_at(top, x1, y1);
    let (down, up, mk, mk_up) = wm_mouse_info(button, mods);
    let mk_move = mk & 0xFFFF;
    unsafe {
        PostMessageW(Some(target), WM_MOUSEMOVE, WPARAM(mk_up & 0xFFFF), lp1).map_err(|e| e.to_string())?;
        PostMessageW(Some(target), down, WPARAM(mk), lp1).map_err(|e| e.to_string())?;
        let (steps, pause_ms) = match duration_ms {
            Some(ms) => {
                let s = (ms / 12).clamp(8, 120) as i32;
                (s, (ms / s as u64).max(4))
            }
            None => (8, 6),
        };
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let ix = x1 + ((x2 - x1) as f64 * t).round() as i32;
            let iy = y1 + ((y2 - y1) as f64 * t).round() as i32;
            let lp = lparam_for(target, top, ix, iy);
            std::thread::sleep(Duration::from_millis(pause_ms));
            PostMessageW(Some(target), WM_MOUSEMOVE, WPARAM(mk_move), lp).map_err(|e| e.to_string())?;
        }
        let lp2 = lparam_for(target, top, x2, y2);
        PostMessageW(Some(target), up, WPARAM(mk_up), lp2).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn wheel_delta_from_px(d: f64, invert: bool) -> i32 {
    if d == 0.0 {
        return 0;
    }
    let notches = ((d / 100.0).round() as i32).clamp(-50, 50);
    let n = if notches == 0 { d.signum() as i32 } else { notches };
    (if invert { -n } else { n }) * 120
}

fn post_wheel(top: HWND, x: i32, y: i32, dx: f64, dy: f64, mods: Mods) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{WM_MOUSEHWHEEL, WM_MOUSEWHEEL};
    let (target, _) = deepest_child_at(top, x, y);
    let (cx, cy, _, _) = win::client_rect_screen(top).ok_or("window is gone")?;
    let (sx, sy) = (cx + x, cy + y);
    let lp = LPARAM(((sy as u32 as isize & 0xFFFF) << 16) | (sx as u32 as isize & 0xFFFF));
    let mk_mod = (if mods.shift { 0x0004usize } else { 0 }) | (if mods.ctrl { 0x0008usize } else { 0 });
    let v_delta = wheel_delta_from_px(dy, true);
    let h_delta = wheel_delta_from_px(dx, false);
    unsafe {
        if v_delta != 0 {
            let wp = (((v_delta as i16 as u16) as usize) << 16) | mk_mod;
            PostMessageW(Some(target), WM_MOUSEWHEEL, WPARAM(wp), lp).map_err(|e| e.to_string())?;
        }
        if h_delta != 0 {
            let wp = (((h_delta as i16 as u16) as usize) << 16) | mk_mod;
            PostMessageW(Some(target), WM_MOUSEHWHEEL, WPARAM(wp), lp).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn resolve_exe(app: &str) -> Option<String> {
    let p = std::path::Path::new(app);
    if p.is_absolute() && p.exists() {
        return Some(app.to_string());
    }
    let name = if app.to_lowercase().ends_with(".exe") { app.to_string() } else { format!("{app}.exe") };
    let mut dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    dirs.push(std::path::PathBuf::from(r"C:\Windows\System32"));
    dirs.push(std::path::PathBuf::from(r"C:\Windows"));
    if let Ok(me) = std::env::current_exe()
        && let Some(d) = me.parent() {
            dirs.push(d.to_path_buf());
        }
    dirs.into_iter().map(|d| d.join(&name)).find(|p| p.exists()).map(|p| p.to_string_lossy().into_owned())
}

impl Driver for DesktopDriver {
    fn alive(&self, handle: &str) -> bool {
        win::hwnd_from(handle).is_some()
    }

    fn take_note(&self, handle: &str) -> Option<String> {
        let uipi = win::hwnd_from(handle).and_then(|h| self.refusal(handle, h)).filter(|(_, told)| !told).map(|(why, _)| why);
        let guard = self.guarded.lock().unwrap().get(handle).copied().and_then(events::guard_note);
        let launch = self.launch_notes.lock().unwrap().remove(handle);
        let notes: Vec<String> = uipi.into_iter().chain(guard).chain(launch).collect();
        (!notes.is_empty()).then(|| notes.join("; "))
    }

    fn forget(&self, handle: &str) {
        self.reach.lock().unwrap().remove(handle);
        self.guarded.lock().unwrap().remove(handle);
        self.launched_packages.lock().unwrap().remove(handle);
        self.launch_notes.lock().unwrap().remove(handle);
        if let Some(vf) = self.vfocus.lock().unwrap().remove(handle) {
            let _ = vf.detach();
        }
        self.elements.lock().unwrap().remove(handle);
        self.cache.lock().unwrap().remove(handle);
        self.texts.lock().unwrap().remove(handle);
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
        self.launched.lock().unwrap().remove(handle);
        self.launched_packages.lock().unwrap().remove(handle);
        self.elements.lock().unwrap().remove(handle);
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
        let h = hwnd(handle)?;
        let pid = win::content_pid(h);
        // Read the version before looking, so a change during the walk invalidates the result.
        let trusted = watch_window(h);
        let v = version(h);
        if trusted
            && let Some(c) = self.cache.lock().unwrap().get(handle)
                && c.version == v && c.all == all && c.at.elapsed() < CACHE_MAX_AGE {
                    return Ok(c.snap.clone());
                }
        let t0 = Instant::now();
        let els = self.elements_of(handle, all)?;
        let t1 = t0.elapsed();
        let mut raw = Vec::with_capacity(els.len());
        let mut store = HashMap::with_capacity(els.len());
        for (k, el) in els.into_iter().take(if all { 1500 } else { 400 }) {
            raw.push(self.raw_element(h, &k, &el));
            store.insert(k, Agile(el));
        }
        if std::env::var_os("CUA_TRACE_UIA").is_some() {
            crate::log!("uia snapshot elements {}us convert {}us", t1.as_micros(), (t0.elapsed() - t1).as_micros());
        }
        raw.extend(self.menu_elements(h, handle));
        self.elements.lock().unwrap().insert(handle.to_string(), store);
        let snap = RawSnapshot {
            title: win::title(h),
            location: win::exe_name(&win::process_path(pid)),
            elements: raw,
            offscreen: 0,
            scale: 1.0,
        };
        if trusted {
            self.cache.lock().unwrap().insert(handle.to_string(), Cached { version: v, at: Instant::now(), all, snap: snap.clone() });
        }
        Ok(snap)
    }

    fn text(&self, handle: &str) -> Result<String, String> {
        self.text_of(handle)
    }

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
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
            | DAction::Hover { at }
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
        for (k, el) in self.elements_of(handle, true)? {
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
        let client = Arc::new(vfocus::VFocusClient::attach(h, games)?);
        self.vfocus.lock().unwrap().insert(handle.to_string(), client);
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
    fn perform_vfocus(&self, handle: &str, vf: &vfocus::VFocusClient, action: &DAction) -> Result<(), String> {
        match action {
            DAction::Click { at, button, count, mods } => {
                let (_, x, y) = self.client_point(handle, at)?;
                vf.click(x, y, *button, *count, *mods)
            }
            DAction::Hover { at } => {
                let (_, x, y) = self.client_point(handle, at)?;
                vf.move_to(x, y)
            }
            DAction::Drag { from, to, button, mods, duration_ms } => {
                let (_, x1, y1) = self.client_point(handle, from)?;
                let (_, x2, y2) = self.client_point(handle, to)?;
                vf.drag((x1, y1), (x2, y2), *button, *mods, *duration_ms)
            }
            DAction::MouseDown { at, button, mods } => {
                let (_, x, y) = self.client_point(handle, at)?;
                vf.mouse_state(x, y, *button, *mods, true)
            }
            DAction::MouseUp { at, button, mods } => {
                let (_, x, y) = self.client_point(handle, at)?;
                vf.mouse_state(x, y, *button, *mods, false)
            }
            DAction::Type { into: Some(k), text, .. } => {
                let (_, x, y) = self.client_point(handle, &Pointer::Key(k.clone()))?;
                vf.click(x, y, Button::Left, 1, Mods::default())?;
                vf.type_text(text)
            }
            DAction::Type { into: None, text, .. } => vf.type_text(text),
            DAction::Key { chord } => vf.key(chord),
            DAction::KeyDown { chord } => vf.key_state(chord, true),
            DAction::KeyUp { chord } => vf.key_state(chord, false),
            DAction::Wheel { at, dx, dy, mods } => {
                let (x, y) = match at {
                    Some(p) => {
                        let (_, cx, cy) = self.client_point(handle, p)?;
                        (cx, cy)
                    }
                    None => {
                        let (_, _, cw, ch) = win::client_rect_screen(hwnd(handle)?).ok_or("window is gone")?;
                        (cw / 2, ch / 2)
                    }
                };
                vf.wheel(x, y, wheel_delta_from_px(*dx, false), wheel_delta_from_px(*dy, true), *mods)
            }
            other => self.perform_inner(handle, other),
        }
    }

    fn client_point(&self, handle: &str, at: &Pointer) -> Result<(HWND, i32, i32), String> {
        let h = hwnd(handle)?;
        match at {
            Pointer::Pixel(x, y) => Ok((h, x.round() as i32, y.round() as i32)),
            Pointer::Key(k) => {
                let (sx, sy) = self.screen_point(handle, &Pointer::Key(k.clone()))?;
                let (cx, cy, _, _) = win::client_rect_screen(h).ok_or("window is gone")?;
                Ok((h, sx - cx, sy - cy))
            }
        }
    }

    fn perform_inner(&self, handle: &str, action: &DAction) -> Result<(), String> {
        match action {
            DAction::Click { at: Pointer::Key(k), button: Button::Left, count: 1, mods } if mods.is_empty() => self.press(handle, k),
            DAction::Click { at: Pointer::Key(k), button: Button::Left, count, mods } => {
                ensure_mta();
                let el = self.element(handle, k)?;
                if mods.is_empty() && *count > 1 {
                    let legacy = unsafe { el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId) };
                    if let Ok(p) = legacy
                        && unsafe { p.DoDefaultAction() }.is_ok()
                    {
                        return Ok(());
                    }
                }
                self.post_click(&el, Button::Left, *count, *mods)
            }
            DAction::Click { at: Pointer::Key(k), button: Button::Right, mods, .. } if mods.is_empty() => {
                ensure_mta();
                let el = self.element(handle, k)?;
                let e3: IUIAutomationElement3 = el.cast().map_err(|_| "context menus need Windows 10+".to_string())?;
                unsafe { e3.ShowContextMenu() }.map_err(|e| format!("context menu: {e}"))
            }
            DAction::Click { at: Pointer::Key(k), button, count, mods } => {
                ensure_mta();
                let el = self.element(handle, k)?;
                self.post_click(&el, *button, *count, *mods)
            }
            DAction::Click { at: Pointer::Pixel(x, y), button, count, mods } => {
                post_mouse(hwnd(handle)?, x.round() as i32, y.round() as i32, *button, *count, *mods)
            }
            DAction::Hover { .. } => Err("hover needs the real pointer; use target isolate (child session) for this app".into()),
            DAction::Drag { from, to, button, mods, duration_ms } => {
                let (h, x1, y1) = self.client_point(handle, from)?;
                let (_, x2, y2) = self.client_point(handle, to)?;
                post_drag(h, (x1, y1), (x2, y2), *button, *mods, *duration_ms)
            }
            DAction::MouseDown { at, button, mods } => {
                let (h, x, y) = self.client_point(handle, at)?;
                post_mouse_state(h, x, y, *button, *mods, true)
            }
            DAction::MouseUp { at, button, mods } => {
                let (h, x, y) = self.client_point(handle, at)?;
                post_mouse_state(h, x, y, *button, *mods, false)
            }
            DAction::Type { into: Some(k), text, .. } => self.set_text(handle, k, text),
            DAction::Type { into: None, text, .. } => self.post_chars(handle, text),
            DAction::InjectFile { .. } => Err("paste_file/drop_file works on browser tabs only".into()),
            DAction::Key { chord } => self.post_key(handle, chord),
            DAction::KeyDown { chord } => self.post_key_state(handle, chord, true),
            DAction::KeyUp { chord } => self.post_key_state(handle, chord, false),
            DAction::ScrollTo { key } => self.scroll_into_view(handle, key),
            DAction::Wheel { at, dx, dy, mods } => {
                if let Some(p) = at {
                    let (h, x, y) = self.client_point(handle, p)?;
                    post_wheel(h, x, y, *dx, *dy, *mods)
                } else if !mods.is_empty() {
                    let h = hwnd(handle)?;
                    let (_, _, cw, ch) = win::client_rect_screen(h).ok_or("window is gone")?;
                    post_wheel(h, cw / 2, ch / 2, *dx, *dy, *mods)
                } else {
                    self.wheel(handle, *dx, *dy)
                }
            }
            DAction::Select { key, option } => self.select_option(handle, key, option),
            DAction::Navigate { .. } => Err("navigate works on browser tabs".into()),
        }
    }

    /// Re-check the condition on each change event of the window, and every POLL for changes
    /// without one; unchanged looks come from the cache, so this is cheap.
    fn wait_inner(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        let h = win::hwnd_from(handle);
        loop {
            // Read before the check, so a change during it ends the next wait at once.
            let seen = h.map(|h| (h, events::generation(h)));
            if self.check(handle, cond)? {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let next = deadline.min(now + POLL) - now;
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
                let start = events::acted_at(h).filter(|t| t.elapsed() < Duration::from_secs(5)).unwrap_or_else(Instant::now);
                let mut fp = self.before.lock().unwrap().get(handle).copied().unwrap_or_else(|| win::child_fingerprint(h));
                let mut changed: Option<Instant> = None;
                let mut looked: Option<Version> = None;
                loop {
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
                    let until = events::quiet_until(last, start, SETTLE_FIRST, SETTLE_QUIET);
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

    #[test]
    fn packaged_app_ids_are_told_from_paths_and_exe_names() {
        assert!(is_app_id("Microsoft.WinUI3ControlsGallery_8wekyb3d8bbwe!App"));
        assert!(!is_app_id("notepad"));
        assert!(!is_app_id("fx-win32.exe"));
        assert!(!is_app_id(r"C:\Program Files\App!\app.exe"));
    }

    #[test]
    fn web_content_is_ready_once_there_is_something_to_act_on_and_the_tree_stops_growing() {
        use Page::*;
        let frame = (3, NoDocument);
        assert!(!web_content_ready(&[frame, frame, frame, frame]), "the bare window frame");
        // VS Code: an empty document while its script loads, then the workbench.
        let mut vscode = vec![frame, (4, Empty), (4, Empty), (4, Empty), (4, Empty), (4, Empty)];
        assert!(!web_content_ready(&vscode), "an empty document that has not changed for a moment");
        vscode.extend([(33, Content), (34, Content), (38, Content)]);
        assert!(!web_content_ready(&vscode), "still growing");
        vscode.extend([(38, Content), (38, Content)]);
        assert!(web_content_ready(&vscode));
        assert!(web_content_ready(&[(41, Content), (41, Content), (41, Content)]), "already accessible when first asked");
        assert!(!web_content_ready(&[(41, Content), (41, Content)]), "too soon to tell");
        // A page with nothing to act on is taken as it is once it has not changed for a while.
        let still = std::iter::once(frame).chain(std::iter::repeat_n((10, Empty), QUIET_LOOKS)).collect::<Vec<_>>();
        assert!(web_content_ready(&still));
        assert!(!web_content_ready(&still[..QUIET_LOOKS]));
    }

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
    fn a_packaged_app_starts_only_from_the_users_desktop() {
        assert_eq!(packaged_refusal("Default"), None);
        let why = packaged_refusal("cua-iso").expect("refused on a hidden desktop");
        assert!(why.contains("target launch"), "{why}");
    }

    #[test]
    fn descendant_pids_walks_multi_process_launch_trees_even_after_root_exits() {
        let links = [(47348, 14428), (50000, 47348), (9999, 100), (14428, 30704)];
        let desc = descendant_pids(14428, &links);
        assert!(desc.contains(&47348));
        assert!(desc.contains(&50000));
        assert!(!desc.contains(&14428));
        assert!(!desc.contains(&30704));
        assert!(!desc.contains(&9999));

        // Root PID already exited (absent from links as a child) — orphaned child still matches.
        let exited_links = [(47348, 14428), (50000, 47348)];
        let exited_desc = descendant_pids(14428, &exited_links);
        assert!(exited_desc.contains(&47348));
        assert!(exited_desc.contains(&50000));
    }

    #[test]
    fn exe_matching_handles_windows_aliases_and_packaged_ids() {
        assert!(exe_matches_launch("Notepad.exe", r"C:\WINDOWS\system32\notepad.exe"));
        assert!(exe_matches_launch("CalculatorApp.exe", r"C:\WINDOWS\system32\calc.exe"));
        assert!(exe_matches_launch("ApplicationFrameHost.exe", r"C:\WINDOWS\system32\calc.exe"));
        assert!(exe_matches_launch("WindowsTerminal.exe", "wt.exe"));
        assert!(exe_matches_launch("WindowsTerminal.exe", "cmd.exe"));
        assert!(exe_matches_launch("WindowsTerminal.exe", "powershell.exe"));
        assert!(exe_matches_launch("mspaint.exe", "pbrush.exe"));
        assert!(exe_matches_launch("ApplicationFrameHost.exe", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"));
        assert!(exe_matches_launch("Notepad.exe", "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"));
        assert!(exe_matches_launch("mspaint.exe", "Microsoft.Paint_8wekyb3d8bbwe!App"));
        assert!(!exe_matches_launch("explorer.exe", r"C:\WINDOWS\system32\notepad.exe"));
        assert!(!exe_matches_launch("ApplicationFrameHost.exe", r"C:\WINDOWS\system32\notepad.exe"));
        assert!(is_shell_background_exe("WidgetBoard.exe", "Widgets"));
        assert!(is_shell_background_exe("explorer.exe", "Program Manager"));
        assert!(is_shell_background_exe("WindowsTerminal.exe", r"D:\cua-mcp\target\release\cua-mcp.exe"));
        assert!(!is_shell_background_exe("Notepad.exe", "Untitled - Notepad"));
    }

    #[test]
    fn uwp_readiness_and_own_console_filter_behave_accurately() {
        assert!(!uwp_content_ready(0));
        assert!(!uwp_content_ready(3), "only Minimize/Maximize/Close titlebar buttons");
        assert!(uwp_content_ready(4));
        assert!(is_own_console_window_meta("WindowsTerminal.exe", r"C:\Users\alice\AppData\Local\cua-mcp\bin\cua-mcp.exe"));
        assert!(is_own_console_window_meta("conhost.exe", "cua-mcp session-agent"));
        assert!(!is_own_console_window_meta("WindowsTerminal.exe", "PowerShell 7"));
        assert!(!is_own_console_window_meta("Notepad.exe", "cua-mcp.md - Notepad"));
        assert!(!is_own_console_window_meta("explorer.exe", "cua-mcp — проводник"));
        assert!(!is_shell_background_exe("Code.exe", "cua-mcp - Visual Studio Code"));
        assert!(is_agent_browser_cmdline(
            r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --user-data-dir=C:\Users\alice\AppData\Local\cua-mcp\chrome-profile"#
        ));
        assert!(!is_agent_browser_cmdline(
            r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory=Default"#
        ));
        assert_eq!(normalize_crlf("a\nb\r\nc\rd"), "a\r\nb\r\nc\r\nd");
    }
}

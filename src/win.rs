//! Win32 helpers shared by drivers: window enumeration, parking without activation, processes.

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, MAX_PATH, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoIncrementMTAUsage, CoInitializeEx};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{ITaskbarList, TaskbarList};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOTOWNER, GW_OWNER, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetClientRect, GetWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HWND_BOTTOM,
    IsIconic, IsWindow, IsWindowVisible, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SetWindowPos, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PWSTR};

pub fn hwnd_from(handle: &str) -> Option<HWND> {
    let v = u64::from_str_radix(handle.trim_start_matches("0x"), 16).ok()?;
    let h = HWND(v as usize as *mut core::ffi::c_void);
    if unsafe { IsWindow(Some(h)) }.as_bool() { Some(h) } else { None }
}

pub fn handle_of(h: HWND) -> String {
    format!("{:x}", h.0 as usize)
}

pub fn title(h: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(h);
        if n <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; n as usize + 1];
        let got = GetWindowTextW(h, &mut buf);
        String::from_utf16_lossy(&buf[..got.max(0) as usize])
    }
}

pub fn class(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

pub fn process_path(pid: u32) -> String {
    unsafe {
        let Ok(hp) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = vec![0u16; MAX_PATH as usize * 4];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(hp, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(hp);
        if ok { String::from_utf16_lossy(&buf[..len as usize]) } else { String::new() }
    }
}

/// True when this process runs with an elevated (administrator) token.
pub fn is_elevated() -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
            return false;
        }
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            Some((&mut e as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(tok);
        ok && e.TokenIsElevated != 0
    }
}

/// A primary token of this session's desktop shell: the same user without elevation. The caller
/// closes it.
pub fn shell_token() -> Option<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
        TOKEN_QUERY, TokenPrimary,
    };
    use windows::Win32::System::Threading::OpenProcessToken;
    use windows::Win32::UI::WindowsAndMessaging::GetShellWindow;
    unsafe {
        let shell = GetShellWindow();
        if shell.is_invalid() {
            return None;
        }
        let hp = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid_of(shell)).ok()?;
        let mut tok = HANDLE::default();
        let opened = OpenProcessToken(hp, TOKEN_DUPLICATE | TOKEN_QUERY, &mut tok);
        let _ = CloseHandle(hp);
        opened.ok()?;
        let mut prim = HANDLE::default();
        let dup = DuplicateTokenEx(
            tok,
            TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut prim,
        );
        let _ = CloseHandle(tok);
        dup.ok()?;
        Some(prim)
    }
}

pub fn exe_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

pub fn is_cloaked(h: HWND) -> bool {
    let mut v: u32 = 0;
    unsafe { DwmGetWindowAttribute(h, DWMWA_CLOAKED, (&mut v as *mut u32).cast(), 4) }.is_ok() && v != 0
}

pub fn is_uwp_core_window(h: HWND) -> bool {
    class(h) == "Windows.UI.Core.CoreWindow"
}

pub fn is_uwp_frame(h: HWND) -> bool {
    class(h) == "ApplicationFrameWindow"
}

/// Inner `Windows.UI.Core.CoreWindow` hosted inside an `ApplicationFrameWindow`, if any.
pub fn uwp_content_window(frame: HWND) -> Option<HWND> {
    if !is_uwp_frame(frame) {
        return None;
    }
    let host_pid = pid_of(frame);
    children_of(frame)
        .into_iter()
        .find(|&c| is_uwp_core_window(c) && pid_of(c) != host_pid)
}

/// The `ApplicationFrameWindow` currently hosting a `CoreWindow` owned by any PID in `pids`.
pub fn uwp_frame_for_pids(pids: &std::collections::HashSet<u32>) -> Option<HWND> {
    if pids.is_empty() {
        return None;
    }
    app_windows()
        .into_iter()
        .find(|&h| uwp_content_window(h).is_some_and(|c| pids.contains(&pid_of(c))))
}

/// Real app PID behind `h`: for an `ApplicationFrameWindow`, the hosted UWP content process's PID;
/// otherwise `pid_of(h)`.
pub fn content_pid(h: HWND) -> u32 {
    uwp_content_window(h).map(pid_of).filter(|&p| p != 0).unwrap_or_else(|| pid_of(h))
}

/// Normalized `<prefix>\windowsapps\<package_full_name>\` root for a packaged MSIX/UWP executable,
/// shared by the app and its companion helpers (e.g. tray stubs) in the same package.
pub fn uwp_package_root(exe_path: &str) -> Option<String> {
    let norm = exe_path.replace('/', "\\").to_ascii_lowercase();
    let marker = "\\windowsapps\\";
    let start = norm.find(marker)? + marker.len();
    let rest = &norm[start..];
    let sep = rest.find('\\')?;
    if sep == 0 {
        return None;
    }
    Some(norm[..start + sep + 1].to_string())
}

/// Window classes that are never user-facing top-level app frames (shell chrome and transient UWP
/// CoreWindows meant to be hosted inside `ApplicationFrameWindow`).
pub fn is_non_app_window_class(cls: &str) -> bool {
    matches!(
        cls,
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Windows.UI.Core.CoreWindow"
    )
}

/// True when an owned top-level window is a genuine titled secondary application frame (e.g.
/// Blender `Window -> New Window`, detached IDE/DAW/graphics windows) rather than a transient
/// popup, tooltip, or `#32770` modal dialog (which UIA already folds into its owner).
pub fn is_secondary_app_window(class: &str, style: u32, ex_style: u32, w: i32, h: i32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::WS_CAPTION;
    class != "#32770"
        && (style & WS_CAPTION.0 == WS_CAPTION.0)
        && (ex_style & WS_EX_TOOLWINDOW.0 == 0)
        && w >= 200
        && h >= 150
}

/// Top-level windows a person would call "an app window".
pub fn app_windows() -> Vec<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::GWL_STYLE;
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
        let v = unsafe { &mut *(l.0 as *mut Vec<HWND>) };
        v.push(h);
        true.into()
    }
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut all as *mut _ as isize));
    }
    all.into_iter()
        .filter(|&h| unsafe {
            if !IsWindowVisible(h).as_bool() || is_cloaked(h) {
                return false;
            }
            let cls = class(h);
            if is_non_app_window_class(&cls) {
                return false;
            }
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            if ex & WS_EX_TOOLWINDOW.0 != 0 && ex & WS_EX_NOACTIVATE.0 != 0 {
                return false;
            }
            let mut r = RECT::default();
            let _ = GetWindowRect(h, &mut r);
            let (w, hh) = (r.right - r.left, r.bottom - r.top);
            if GetWindow(h, GW_OWNER).is_ok_and(|o| !o.is_invalid()) && GetAncestor(h, GA_ROOTOWNER) != h {
                let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
                if !is_secondary_app_window(&cls, style, ex, w, hh) {
                    return false;
                }
            }
            w >= 50 && hh >= 30 && !title(h).is_empty()
        })
        .collect()
}

/// Child windows of a window, all levels.
pub fn children_of(h: HWND) -> Vec<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::EnumChildWindows;
    unsafe extern "system" fn cb(c: HWND, l: LPARAM) -> BOOL {
        let v = unsafe { &mut *(l.0 as *mut Vec<HWND>) };
        v.push(c);
        true.into()
    }
    let mut v: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumChildWindows(Some(h), Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

/// Top-level windows of one process (visible or not).
pub fn windows_of(pid: u32) -> Vec<HWND> {
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
        let v = unsafe { &mut *(l.0 as *mut (u32, Vec<HWND>)) };
        if pid_of(h) == v.0 {
            v.1.push(h);
        }
        true.into()
    }
    let mut acc: (u32, Vec<HWND>) = (pid, Vec::new());
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut acc as *mut _ as isize));
    }
    acc.1
}

/// Top-level windows owned by any process in `pids` (visible or not).
pub fn windows_of_any(pids: &std::collections::HashSet<u32>) -> Vec<HWND> {
    if pids.is_empty() {
        return Vec::new();
    }
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
        let v = unsafe { &mut *(l.0 as *mut (&std::collections::HashSet<u32>, Vec<HWND>)) };
        if v.0.contains(&pid_of(h)) {
            v.1.push(h);
        }
        true.into()
    }
    let mut acc: (&std::collections::HashSet<u32>, Vec<HWND>) = (pids, Vec::new());
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut acc as *mut _ as isize));
    }
    acc.1
}

/// A popup a window shows over itself: a menu, or a shown popup window without a title bar (Qt
/// menus, drop-down lists). Dialogs, which have a title bar, are windows of their own.
pub fn is_popup(class: &str, style: u32, visible: bool) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{WS_CAPTION, WS_POPUP};
    visible && (class == "#32768" || (style & WS_POPUP.0 != 0 && style & WS_CAPTION.0 != WS_CAPTION.0))
}

/// The popups shown over `h`: separate top-level windows of its UI thread (and for a UWP
/// `ApplicationFrameWindow`, of its hosted `CoreWindow`'s UI thread), where apps open menus
/// and drop-downs.
pub fn popups_over(h: HWND) -> Vec<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{EnumThreadWindows, GWL_STYLE, GetWindowLongW, IsWindowVisible};
    unsafe extern "system" fn cb(w: HWND, l: LPARAM) -> BOOL {
        unsafe { (*(l.0 as *mut Vec<HWND>)).push(w) };
        true.into()
    }
    let tid = unsafe { GetWindowThreadProcessId(h, None) };
    let content = uwp_content_window(h);
    let content_tid = content.map(|c| unsafe { GetWindowThreadProcessId(c, None) }).filter(|&t| t != 0 && t != tid);
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumThreadWindows(tid, Some(cb), LPARAM(&mut all as *mut _ as isize));
        if let Some(ctid) = content_tid {
            let _ = EnumThreadWindows(ctid, Some(cb), LPARAM(&mut all as *mut _ as isize));
        }
    }
    let mut seen = std::collections::HashSet::new();
    all.into_iter()
        .filter(|w| {
            *w != h
                && content != Some(*w)
                && seen.insert(w.0 as isize)
                && is_popup(&class(*w), unsafe { GetWindowLongW(*w, GWL_STYLE) } as u32, unsafe { IsWindowVisible(*w).as_bool() })
        })
        .collect()
}

/// Screen rectangle of a window's classic (Win32) menu bar, if it has one.
pub fn menu_bar(h: HWND) -> Option<RECT> {
    use windows::Win32::UI::WindowsAndMessaging::{GetMenu, GetMenuBarInfo, MENUBARINFO, OBJID_MENU};
    unsafe {
        if GetMenu(h).is_invalid() {
            return None;
        }
        let mut mbi = MENUBARINFO { cbSize: std::mem::size_of::<MENUBARINFO>() as u32, ..Default::default() };
        GetMenuBarInfo(h, OBJID_MENU, 0, &mut mbi).ok()?;
        Some(mbi.rcBar)
    }
}

pub const PARK_X: i32 = -12000;
pub const PARK_Y: i32 = -12000;

/// Cheap change detector for HWND-based UI: class, text, visibility, enabled state and position of
/// the window and every descendant. Classic controls such as static labels change their text
/// without any WinEvent, so the event generation alone misses them.
pub fn child_fingerprint(h: HWND) -> u64 {
    use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GWL_STYLE, InternalGetWindowText, WS_DISABLED, WS_VISIBLE};
    struct Acc {
        hash: u64,
        n: u32,
    }
    fn feed(acc: &mut u64, bytes: &[u8]) {
        for b in bytes {
            *acc ^= *b as u64;
            *acc = acc.wrapping_mul(0x100_0000_01b3);
        }
    }
    fn add(acc: &mut Acc, c: HWND) {
        let mut buf = [0u16; 512];
        let n = unsafe { InternalGetWindowText(c, &mut buf) }.max(0) as usize;
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(c, &mut r);
        }
        let style = unsafe { GetWindowLongPtrW(c, GWL_STYLE) } as u32 & (WS_VISIBLE.0 | WS_DISABLED.0);
        feed(&mut acc.hash, &(c.0 as usize).to_le_bytes());
        for u in &buf[..n] {
            feed(&mut acc.hash, &u.to_le_bytes());
        }
        for v in [r.left, r.top, r.right, r.bottom, style as i32] {
            feed(&mut acc.hash, &v.to_le_bytes());
        }
    }
    unsafe extern "system" fn cb(c: HWND, l: LPARAM) -> BOOL {
        let acc = unsafe { &mut *(l.0 as *mut Acc) };
        acc.n += 1;
        if acc.n > 3000 {
            return false.into();
        }
        add(acc, c);
        true.into()
    }
    let mut acc = Acc { hash: 0xcbf2_9ce4_8422_2325, n: 0 };
    add(&mut acc, h);
    unsafe {
        let _ = EnumChildWindows(Some(h), Some(cb), LPARAM(&mut acc as *mut _ as isize));
    }
    acc.hash
}

/// Move a window off every monitor and behind all others, never activating or minimizing it.
pub fn park_offscreen(h: HWND) {
    unsafe {
        let _ = SetWindowPos(h, Some(HWND_BOTTOM), PARK_X, PARK_Y, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOOWNERZORDER);
    }
    hide_from_taskbar(h);
}

/// Send a window behind all others without moving it or activating it.
pub fn park_bottom(h: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE;
    unsafe {
        let _ = SetWindowPos(h, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER);
    }
}

/// Keep this process's MTA up until the process ends. When the last thread leaves an MTA, COM
/// tears it down and unloads the DLLs loaded there (UI Automation, OCR, Windows ML) under the
/// threads that still run their code.
pub fn hold_mta() {
    static HELD: std::sync::Once = std::sync::Once::new();
    HELD.call_once(|| {
        let _ = unsafe { CoIncrementMTAUsage() };
    });
}

pub fn hide_from_taskbar(h: HWND) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Ok(tb) = CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            && tb.HrInit().is_ok() {
                let _ = tb.DeleteTab(h);
            }
    }
}

pub fn is_minimized(h: HWND) -> bool {
    unsafe { IsIconic(h).as_bool() }
}

/// Client area in screen physical pixels: (left, top, width, height).
pub fn client_rect_screen(h: HWND) -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let mut r = RECT::default();
        GetClientRect(h, &mut r).ok()?;
        let mut p = windows::Win32::Foundation::POINT { x: 0, y: 0 };
        if !ClientToScreen(h, &mut p).as_bool() {
            return None;
        }
        Some((p.x, p.y, r.right - r.left, r.bottom - r.top))
    }
}

/// Visible window bounds without the invisible resize border.
pub fn frame_bounds(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe { DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut r as *mut RECT).cast(), std::mem::size_of::<RECT>() as u32) }
        .ok()?;
    Some(r)
}

pub fn dpi_of(h: HWND) -> u32 {
    let d = unsafe { GetDpiForWindow(h) };
    if d == 0 { 96 } else { d }
}

/// Physical pixels per unit of the window's own client coordinates: 1.0 unless Windows
/// bitmap-scales the window (a DPI-unaware or system-aware app on a scaled monitor).
pub fn logical_scale(h: HWND) -> f64 {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let m = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        let (mut dx, mut dy) = (0u32, 0u32);
        if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_err() || dx == 0 {
            return 1.0;
        }
        let w = GetDpiForWindow(h);
        if w == 0 { 1.0 } else { dx as f64 / w as f64 }
    }
}

/// Resource use of a process.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub working_set: u64,
    pub private_bytes: u64,
    pub handles: u32,
    pub gdi_objects: u32,
    pub user_objects: u32,
    pub cpu_ms: u64,
}

/// Resource use of this process or another one of the same user; None if it cannot be opened.
pub fn process_usage(pid: u32) -> Option<Usage> {
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ};
    if pid == std::process::id() {
        return Some(usage_of(unsafe { GetCurrentProcess() }));
    }
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, false, pid) }.ok()?;
    let u = usage_of(h);
    unsafe {
        let _ = CloseHandle(h);
    }
    Some(u)
}

fn usage_of(p: windows::Win32::Foundation::HANDLE) -> Usage {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::{GR_GDIOBJECTS, GR_USEROBJECTS, GetGuiResources, GetProcessHandleCount, GetProcessTimes};
    unsafe {
        let mut mc = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
        let _ = GetProcessMemoryInfo(p, &mut mc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS, mc.cb);
        let mut handles = 0u32;
        let _ = GetProcessHandleCount(p, &mut handles);
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let _ = GetProcessTimes(p, &mut c, &mut e, &mut k, &mut u);
        let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) / 10_000;
        Usage {
            working_set: mc.WorkingSetSize as u64,
            private_bytes: mc.PrivateUsage as u64,
            handles,
            gdi_objects: GetGuiResources(p, GR_GDIOBJECTS),
            user_objects: GetGuiResources(p, GR_USEROBJECTS),
            cpu_ms: t(k) + t(u),
        }
    }
}

/// Remote Desktop session of this process (the console or the user's session is usually 1).
pub fn current_session() -> u32 {
    session_of(std::process::id()).unwrap_or(0)
}

/// Remote Desktop session of a process.
pub fn session_of(pid: u32) -> Option<u32> {
    let mut s = 0u32;
    unsafe { windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(pid, &mut s) }.ok().map(|_| s)
}

/// System time as FILETIME ticks (100 ns since 1601).
pub fn now_filetime() -> u64 {
    let f = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64
}

/// A process's command line, if this process may query it (PROCESS_QUERY_LIMITED_INFORMATION).
pub fn command_line(pid: u32) -> Option<String> {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(process: windows::Win32::Foundation::HANDLE, class: u32, info: *mut core::ffi::c_void, len: u32, ret: *mut u32) -> i32;
    }
    /// ProcessCommandLineInformation: a UNICODE_STRING followed by its characters.
    const COMMAND_LINE: u32 = 60;
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum: u16,
        buffer: *const u16,
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut len = 0u32;
        let _ = NtQueryInformationProcess(h, COMMAND_LINE, std::ptr::null_mut(), 0, &mut len);
        // u64 words keep the string's pointer aligned.
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(2)];
        let st = NtQueryInformationProcess(h, COMMAND_LINE, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len);
        let _ = CloseHandle(h);
        if st < 0 {
            return None;
        }
        let us = &*(buf.as_ptr() as *const UnicodeString);
        if us.buffer.is_null() {
            return Some(String::new());
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(us.buffer, us.length as usize / 2)))
    }
}

/// The command line passes `--instance <name>`.
pub fn names_instance(cmd: &str, name: &str) -> bool {
    let mut words = cmd.split_whitespace();
    while let Some(w) = words.next() {
        if w == "--instance" && words.next() == Some(name) {
            return true;
        }
    }
    false
}

/// When a process started, in FILETIME ticks.
pub fn process_started(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).is_ok();
        let _ = CloseHandle(h);
        ok.then_some((c.dwHighDateTime as u64) << 32 | c.dwLowDateTime as u64)
    }
}

/// Threads of the current process.
pub fn thread_count() -> u32 {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    let me = std::process::id();
    let mut n = 0;
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) else { return 0 };
        let mut e = THREADENTRY32 { dwSize: std::mem::size_of::<THREADENTRY32>() as u32, ..Default::default() };
        if Thread32First(snap, &mut e).is_ok() {
            loop {
                if e.th32OwnerProcessID == me {
                    n += 1;
                }
                if Thread32Next(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    n
}

/// Names of running processes (lowercase exe names).
pub fn running_processes() -> Vec<(u32, String)> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                out.push((e.th32ProcessID, String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase()));
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Every process with its parent's id.
pub fn processes_with_parents() -> Vec<(u32, u32)> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                out.push((e.th32ProcessID, e.th32ParentProcessID));
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// A job object whose processes are all killed when its last handle closes.
pub fn kill_on_close_job() -> Result<windows::Win32::Foundation::HANDLE, String> {
    use windows::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    let job = unsafe { CreateJobObjectW(None, None) }.map_err(|e| format!("job: {e}"))?;
    unsafe {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let _ = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
    }
    Ok(job)
}

/// Name of the desktop this thread is on ("Default" is the one the user sees).
pub fn thread_desktop() -> String {
    use windows::Win32::System::StationsAndDesktops::{GetThreadDesktop, GetUserObjectInformationW, UOI_NAME};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    let mut buf = [0u16; 256];
    unsafe {
        let Ok(d) = GetThreadDesktop(GetCurrentThreadId()) else { return String::new() };
        let mut need = 0u32;
        let h = windows::Win32::Foundation::HANDLE(d.0);
        if GetUserObjectInformationW(h, UOI_NAME, Some(buf.as_mut_ptr().cast()), (buf.len() * 2) as u32, Some(&mut need)).is_err() {
            return String::new();
        }
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Create a desktop of this window station that is never switched to: windows on it never reach
/// the screen, the foreground or the user's input. Its handle stays open for the life of this
/// process, so the desktop outlives the processes started on it in between.
pub fn hidden_desktop(name: &str) -> Result<(), String> {
    use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_WINDOW_OBJECT};
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, LABEL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::StationsAndDesktops::{CreateDesktopW, DESKTOP_CONTROL_FLAGS, GetThreadDesktop};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    static MADE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    const GENERIC_ALL: u32 = 0x1000_0000;
    let mut made = MADE.lock().unwrap();
    if made.iter().any(|n| n == name) {
        return Ok(());
    }
    // The security of the user's own desktop: whatever runs there (an app started without
    // elevation, a browser's sandboxed GPU process, a packaged app) can run here too.
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        let ours = GetThreadDesktop(GetCurrentThreadId()).map_err(|e| format!("own desktop: {e}"))?;
        GetSecurityInfo(HANDLE(ours.0), SE_WINDOW_OBJECT, DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION, None, None, None, None, Some(&mut sd))
            .ok()
            .map_err(|e| format!("own desktop security: {e}"))?;
    }
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: false.into() };
    let r = unsafe {
        CreateDesktopW(&windows::core::HSTRING::from(name), windows::core::PCWSTR::null(), None, DESKTOP_CONTROL_FLAGS(0), GENERIC_ALL, Some(&sa))
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    r.map_err(|e| format!("create desktop {name}: {e}"))?;
    made.push(name.to_string());
    Ok(())
}

/// Run `f` on a thread of its own on desktop `name` of this window station: a window's class,
/// title and place read empty from a thread on another desktop.
pub fn on_desktop<T: Send + 'static>(name: &str, f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_ENUMERATE, DESKTOP_READOBJECTS, HDESK, OpenDesktopW, SetThreadDesktop,
    };
    let access = DESKTOP_READOBJECTS.0 | DESKTOP_ENUMERATE.0;
    let d = unsafe { OpenDesktopW(&windows::core::HSTRING::from(name), DESKTOP_CONTROL_FLAGS(0), false, access) }
        .map_err(|e| format!("open desktop {name}: {e}"))?;
    let raw = d.0 as usize;
    let out = std::thread::spawn(move || {
        unsafe { SetThreadDesktop(HDESK(raw as *mut core::ffi::c_void)) }.map_err(|e| format!("attach to the desktop: {e}"))?;
        Ok(f())
    })
    .join()
    .unwrap_or_else(|_| Err("desktop thread panicked".into()));
    // Closed once no thread of ours is on it.
    unsafe {
        let _ = CloseDesktop(d);
    }
    out
}

/// Start a command line on a desktop of the user's window station, with no console window.
pub fn spawn_on_desktop(cmdline: &str, desktop: &str) -> Result<u32, String> {
    use windows::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
    };
    let mut cmd: Vec<u16> = cmdline.encode_utf16().chain(Some(0)).collect();
    let mut desk: Vec<u16> = format!(r"WinSta0\{desktop}").encode_utf16().chain(Some(0)).collect();
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: windows::core::PWSTR(desk.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            None,
            Some(windows::core::PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS,
            None,
            None,
            &si,
            &mut pi,
        )
        .map_err(|e| format!("start on desktop {desktop}: {e}"))?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(pi.dwProcessId)
}

/// Put this process into a job: every process it starts from then on is born in it, and so is
/// everything those start.
pub fn join_job(job: windows::Win32::Foundation::HANDLE) -> Result<(), String> {
    use windows::Win32::System::JobObjects::AssignProcessToJobObject;
    use windows::Win32::System::Threading::GetCurrentProcess;
    unsafe { AssignProcessToJobObject(job, GetCurrentProcess()) }.map_err(|e| format!("job: {e}"))
}


#[cfg(test)]
mod tests {
    use super::{command_line, is_popup, names_instance};

    #[test]
    fn a_process_command_line_is_read() {
        let me = command_line(std::process::id()).expect("own command line");
        let exe = std::env::current_exe().unwrap();
        assert!(me.contains(exe.file_name().unwrap().to_str().unwrap()), "{me}");
    }

    #[test]
    fn an_agent_is_told_by_its_instance_name() {
        let cmd = r#""D:\cua-mcp\target\release\cua-mcp.exe" session-agent --instance cua-bench-child --data-dir "C:\x""#;
        assert!(names_instance(cmd, "cua-bench-child"));
        assert!(!names_instance(cmd, "cua-bench"), "a prefix of the name");
        assert!(!names_instance(cmd, "cua-bench-child2"));
        assert!(names_instance("cua-mcp.exe session-agent --instance a", "a"), "the name at the end");
    }
    use windows::Win32::UI::WindowsAndMessaging::{WS_BORDER, WS_CAPTION, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_POPUP};

    /// DACL and integrity label of a desktop, as SDDL.
    fn sddl_of(d: windows::Win32::System::StationsAndDesktops::HDESK) -> String {
        use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
        use windows::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_WINDOW_OBJECT,
        };
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, LABEL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        let info = DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION;
        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            GetSecurityInfo(HANDLE(d.0), SE_WINDOW_OBJECT, info, None, None, None, None, Some(&mut sd)).ok().unwrap();
            let mut s = windows::core::PWSTR::null();
            ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, info, &mut s, None).unwrap();
            let out = s.to_string().unwrap();
            let _ = LocalFree(Some(HLOCAL(s.0.cast())));
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            // The ACEs only: control flags such as AI (auto-inherited) admit nobody.
            ["D:", "S:"].iter().fold(out, |acc, part| match acc.find(part) {
                Some(i) => {
                    let flags = acc[i + 2..].find('(').unwrap_or(0);
                    format!("{}{}", &acc[..i + 2], &acc[i + 2 + flags..])
                }
                None => acc,
            })
        }
    }

    #[test]
    fn a_hidden_desktop_admits_whom_the_users_desktop_admits() {
        use windows::Win32::System::StationsAndDesktops::{CloseDesktop, DESKTOP_CONTROL_FLAGS, GetThreadDesktop, OpenDesktopW};
        use windows::Win32::System::Threading::GetCurrentThreadId;
        const READ_CONTROL: u32 = 0x0002_0000;
        let name = format!("cua-test-{}", std::process::id());
        super::hidden_desktop(&name).unwrap();
        let ours = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.unwrap();
        let made = unsafe { OpenDesktopW(&windows::core::HSTRING::from(name.as_str()), DESKTOP_CONTROL_FLAGS(0), false, READ_CONTROL) }.unwrap();
        let (want, got) = (sddl_of(ours), sddl_of(made));
        unsafe {
            let _ = CloseDesktop(made);
        }
        assert_eq!(got, want);
    }

    #[test]
    fn menus_and_drop_downs_are_popups_dialogs_and_main_windows_are_not() {
        assert!(is_popup("#32768", 0, true), "a Win32 menu");
        assert!(is_popup("Qt6QWindowPopupDropShadowSaveBits", (WS_POPUP | WS_BORDER).0, true), "a Qt menu");
        assert!(!is_popup("#32768", 0, false), "a hidden menu");
        assert!(!is_popup("#32770", (WS_POPUP | WS_CAPTION).0, true), "a dialog");
        assert!(!is_popup("FxWin32", WS_OVERLAPPEDWINDOW.0, true), "a main window");
        assert!(!is_popup("Button", WS_CHILD.0, true), "a control");
    }

    #[test]
    fn owned_titled_secondary_app_windows_are_admitted_while_dialogs_and_popups_stay_hidden() {
        assert!(super::is_secondary_app_window("GHOST_WindowClass", WS_OVERLAPPEDWINDOW.0, 0, 1280, 720));
        assert!(!super::is_secondary_app_window("#32770", (WS_POPUP | WS_CAPTION).0, 0, 800, 600));
        assert!(!super::is_secondary_app_window("GHOST_WindowClass", WS_POPUP.0, 0, 400, 300));
        assert!(!super::is_secondary_app_window("GHOST_WindowClass", WS_OVERLAPPEDWINDOW.0, super::WS_EX_TOOLWINDOW.0, 400, 300));
        assert!(!super::is_secondary_app_window("GHOST_WindowClass", WS_OVERLAPPEDWINDOW.0, 0, 120, 80));
    }

    #[test]
    fn uwp_package_root_groups_main_app_and_companion_stubs() {
        let main = r"C:\Program Files\WindowsApps\38833FF26BA1D.UnigramPreview_13.3.0.0_x64__g9c9v27vpyspw\Telegram.exe";
        let stub = r"C:\Program Files\WindowsApps\38833FF26BA1D.UnigramPreview_13.3.0.0_x64__g9c9v27vpyspw\Telegram.Stub\Telegram.Stub.exe";
        let other = r"C:\Program Files\WindowsApps\Microsoft.WindowsCalculator_11.0_x64__8wekyb3d8bbwe\CalculatorApp.exe";
        let classic = r"C:\Users\alice\AppData\Roaming\Telegram Desktop\Telegram.exe";
        let expected = r"c:\program files\windowsapps\38833ff26ba1d.unigrampreview_13.3.0.0_x64__g9c9v27vpyspw\";
        assert_eq!(super::uwp_package_root(main).as_deref(), Some(expected));
        assert_eq!(super::uwp_package_root(stub).as_deref(), Some(expected));
        assert_ne!(super::uwp_package_root(other), super::uwp_package_root(main));
        assert_eq!(super::uwp_package_root(classic), None);
    }

    #[test]
    fn bare_uwp_core_windows_and_shell_chrome_are_excluded_from_app_windows() {
        assert!(super::is_non_app_window_class("Windows.UI.Core.CoreWindow"));
        assert!(super::is_non_app_window_class("Shell_TrayWnd"));
        assert!(!super::is_non_app_window_class("ApplicationFrameWindow"));
        assert!(!super::is_non_app_window_class("Notepad"));
    }
}

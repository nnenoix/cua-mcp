//! Opt-in virtual-focus DLL (`cua_vfocus.dll`) for driving already-running unprotected Session 1
//! windows without stealing OS foreground focus or moving the physical mouse cursor.
//!
//! Pure-Rust x64 PE IAT hooking (zero code-page disassembly, atomic pointer restore on detach)
//! controlled over a per-PID, current-user-SID-only named pipe (`\\.\pipe\cua-vfocus-<pid>`).

#![cfg(target_os = "windows")]

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::ffi::CStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use serde::Deserialize;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, FARPROC, FreeLibrary, HANDLE, HLOCAL, HMODULE, HWND, LPARAM, LRESULT, LocalFree, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile};
use windows::Win32::System::Diagnostics::Debug::{IMAGE_DIRECTORY_ENTRY_IMPORT, IMAGE_NT_HEADERS64, IMAGE_NT_OPTIONAL_HDR64_MAGIC};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE};
use windows::Win32::System::LibraryLoader::{
    DisableThreadLibraryCalls, FreeLibraryAndExitThread, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GetModuleHandleExW, GetModuleHandleW, GetProcAddress,
};
use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT};
use windows::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, IMAGE_DOS_HEADER, IMAGE_DOS_SIGNATURE, IMAGE_IMPORT_DESCRIPTOR, IMAGE_NT_SIGNATURE};
use windows::Win32::System::Threading::{CreateThread, GetCurrentProcess, GetCurrentProcessId, OpenProcessToken, THREAD_CREATION_FLAGS};
use windows::Win32::UI::Input::{HRAWINPUT, RAW_INPUT_DATA_COMMAND_FLAGS, RAWINPUT, RAWINPUTHEADER, RID_HEADER, RID_INPUT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_CONTROL, VK_LBUTTON, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_SHIFT, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCSTR, PCWSTR, PWSTR};

// ---------- Global virtual input state ----------

static SELF_MODULE: AtomicIsize = AtomicIsize::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);
static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static CURSOR_X: AtomicI32 = AtomicI32::new(0);
static CURSOR_Y: AtomicI32 = AtomicI32::new(0);
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static KEY_STATE: [AtomicU8; 256] = [const { AtomicU8::new(0) }; 256];
/// Window holding the virtual mouse capture while enabled; the real capture is never taken.
static VIRTUAL_CAPTURE: AtomicIsize = AtomicIsize::new(0);

static ORIG_GET_FOREGROUND_WINDOW: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_ACTIVE_WINDOW: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_FOCUS: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_CURSOR_POS: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_KEY_STATE: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_ASYNC_KEY_STATE: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_RAW_INPUT_DATA: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_MESSAGE_POS: AtomicUsize = AtomicUsize::new(0);
static ORIG_SET_CAPTURE: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_CAPTURE: AtomicUsize = AtomicUsize::new(0);
static ORIG_RELEASE_CAPTURE: AtomicUsize = AtomicUsize::new(0);
static ORIG_ENABLE_WINDOW: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_PROC_ADDRESS: AtomicUsize = AtomicUsize::new(0);

/// Every hooked user32 export with the slot holding its real address.
static USER32_HOOKED: [(&str, &AtomicUsize); 12] = [
    ("GetForegroundWindow", &ORIG_GET_FOREGROUND_WINDOW),
    ("GetActiveWindow", &ORIG_GET_ACTIVE_WINDOW),
    ("GetFocus", &ORIG_GET_FOCUS),
    ("GetCursorPos", &ORIG_GET_CURSOR_POS),
    ("GetKeyState", &ORIG_GET_KEY_STATE),
    ("GetAsyncKeyState", &ORIG_GET_ASYNC_KEY_STATE),
    ("GetRawInputData", &ORIG_GET_RAW_INPUT_DATA),
    ("GetMessagePos", &ORIG_GET_MESSAGE_POS),
    ("SetCapture", &ORIG_SET_CAPTURE),
    ("GetCapture", &ORIG_GET_CAPTURE),
    ("ReleaseCapture", &ORIG_RELEASE_CAPTURE),
    ("EnableWindow", &ORIG_ENABLE_WINDOW),
];

struct SendRaw(RAWINPUT);
unsafe impl Send for SendRaw {}

#[derive(Clone, Copy)]
struct PatchedSlot {
    hmod: usize,
    slot: usize,
    expected_hook: usize,
    orig: usize,
}

static PATCHED_SLOTS: Mutex<Vec<PatchedSlot>> = Mutex::new(Vec::new());
static RAW_QUEUE: Mutex<VecDeque<SendRaw>> = Mutex::new(VecDeque::new());
/// Once any IAT hook or window subclass has been installed, keep the DLL resident so
/// `FreeLibraryAndExitThread` can never race with pre-entry/post-drop `InFlightGuard` epilogues.
static EVER_PATCHED: AtomicBool = AtomicBool::new(false);

const SYNTH_RAW_HANDLE: isize = 0x4355_4101;

struct InFlightGuard;
impl InFlightGuard {
    #[inline]
    fn enter() -> Self {
        IN_FLIGHT.fetch_add(1, Ordering::Acquire);
        Self
    }
}
impl Drop for InFlightGuard {
    #[inline]
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::Release);
    }
}

// ---------- Hooked Win32 APIs ----------

type FnGetHwnd = unsafe extern "system" fn() -> HWND;
type FnGetCursorPos = unsafe extern "system" fn(*mut POINT) -> BOOL;
type FnGetKeyState = unsafe extern "system" fn(i32) -> i16;
type FnGetRawInputData = unsafe extern "system" fn(HRAWINPUT, RAW_INPUT_DATA_COMMAND_FLAGS, *mut core::ffi::c_void, *mut u32, u32) -> u32;
type FnGetProcAddress = unsafe extern "system" fn(HMODULE, PCSTR) -> FARPROC;
type FnGetMessagePos = unsafe extern "system" fn() -> u32;
type FnSetCapture = unsafe extern "system" fn(HWND) -> HWND;
type FnReleaseCapture = unsafe extern "system" fn() -> BOOL;
type FnEnableWindow = unsafe extern "system" fn(HWND, BOOL) -> BOOL;

/// The real API resolved into `slot`, typed as `F`.
unsafe fn original<F: Copy>(slot: &AtomicUsize) -> Option<F> {
    const { assert!(core::mem::size_of::<F>() == core::mem::size_of::<usize>()) };
    let p = slot.load(Ordering::Acquire);
    (p != 0).then(|| unsafe { core::mem::transmute_copy::<usize, F>(&p) })
}

unsafe extern "system" fn hook_get_foreground_window() -> HWND {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) {
        let h = TARGET_HWND.load(Ordering::Acquire);
        if h != 0 {
            return HWND(h as *mut core::ffi::c_void);
        }
    }
    let orig = ORIG_GET_FOREGROUND_WINDOW.load(Ordering::Acquire);
    if orig != 0 {
        unsafe { core::mem::transmute::<usize, FnGetHwnd>(orig)() }
    } else {
        HWND::default()
    }
}

unsafe extern "system" fn hook_get_active_window() -> HWND {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) {
        let h = TARGET_HWND.load(Ordering::Acquire);
        if h != 0 {
            return HWND(h as *mut core::ffi::c_void);
        }
    }
    let orig = ORIG_GET_ACTIVE_WINDOW.load(Ordering::Acquire);
    if orig != 0 {
        unsafe { core::mem::transmute::<usize, FnGetHwnd>(orig)() }
    } else {
        HWND::default()
    }
}

unsafe extern "system" fn hook_get_focus() -> HWND {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) {
        let h = TARGET_HWND.load(Ordering::Acquire);
        if h != 0 {
            return HWND(h as *mut core::ffi::c_void);
        }
    }
    let orig = ORIG_GET_FOCUS.load(Ordering::Acquire);
    if orig != 0 {
        unsafe { core::mem::transmute::<usize, FnGetHwnd>(orig)() }
    } else {
        HWND::default()
    }
}

unsafe extern "system" fn hook_get_cursor_pos(pt: *mut POINT) -> BOOL {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) && !pt.is_null() {
        unsafe {
            (*pt).x = CURSOR_X.load(Ordering::Acquire);
            (*pt).y = CURSOR_Y.load(Ordering::Acquire);
        }
        return BOOL(1);
    }
    let orig = ORIG_GET_CURSOR_POS.load(Ordering::Acquire);
    if orig != 0 {
        unsafe { core::mem::transmute::<usize, FnGetCursorPos>(orig)(pt) }
    } else {
        BOOL(0)
    }
}

unsafe extern "system" fn hook_get_key_state(vk: i32) -> i16 {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) && (0..256).contains(&vk) {
        let v = KEY_STATE[vk as usize].load(Ordering::Acquire);
        return if v & 0x80 != 0 { i16::MIN | (v as i16 & 1) } else { v as i16 & 1 };
    }
    let orig = ORIG_GET_KEY_STATE.load(Ordering::Acquire);
    if orig != 0 {
        unsafe { core::mem::transmute::<usize, FnGetKeyState>(orig)(vk) }
    } else {
        0
    }
}

unsafe extern "system" fn hook_get_async_key_state(vk: i32) -> i16 {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) && (0..256).contains(&vk) {
        let v = KEY_STATE[vk as usize].load(Ordering::Acquire);
        return if v & 0x80 != 0 { i16::MIN | 1 } else { 0 };
    }
    let orig = ORIG_GET_ASYNC_KEY_STATE.load(Ordering::Acquire);
    if orig != 0 {
        unsafe { core::mem::transmute::<usize, FnGetKeyState>(orig)(vk) }
    } else {
        0
    }
}

fn raw_input_copy_len(cmd: RAW_INPUT_DATA_COMMAND_FLAGS) -> Option<u32> {
    if cmd == RID_INPUT {
        Some(core::mem::size_of::<RAWINPUT>() as u32)
    } else if cmd == RID_HEADER {
        Some(core::mem::size_of::<RAWINPUTHEADER>() as u32)
    } else {
        None
    }
}

unsafe fn read_raw_from_queue(
    q: &mut VecDeque<SendRaw>,
    cmd: RAW_INPUT_DATA_COMMAND_FLAGS,
    data: *mut core::ffi::c_void,
    size: *mut u32,
) -> u32 {
    let Some(copy_len) = raw_input_copy_len(cmd) else {
        return u32::MAX;
    };
    if data.is_null() {
        unsafe { *size = copy_len };
        return 0;
    }
    if q.is_empty() {
        return u32::MAX;
    }
    let avail = unsafe { *size };
    if avail < copy_len {
        unsafe { *size = copy_len };
        return u32::MAX;
    }
    if let Some(SendRaw(pkt)) = q.pop_front() {
        unsafe {
            core::ptr::copy_nonoverlapping((&pkt as *const RAWINPUT).cast::<u8>(), data.cast::<u8>(), copy_len as usize);
            *size = copy_len;
        }
        return copy_len;
    }
    u32::MAX
}

unsafe extern "system" fn hook_get_raw_input_data(
    hraw: HRAWINPUT,
    cmd: RAW_INPUT_DATA_COMMAND_FLAGS,
    data: *mut core::ffi::c_void,
    size: *mut u32,
    header_size: u32,
) -> u32 {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) && hraw.0 as isize == SYNTH_RAW_HANDLE && !size.is_null() {
        if let Ok(mut q) = RAW_QUEUE.lock() {
            return unsafe { read_raw_from_queue(&mut q, cmd, data, size) };
        }
        return u32::MAX;
    }
    let orig = ORIG_GET_RAW_INPUT_DATA.load(Ordering::Acquire);
    if orig != 0 {
        unsafe { core::mem::transmute::<usize, FnGetRawInputData>(orig)(hraw, cmd, data, size, header_size) }
    } else {
        u32::MAX
    }
}

unsafe extern "system" fn hook_get_message_pos() -> u32 {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) {
        return pack_point(CURSOR_X.load(Ordering::Acquire), CURSOR_Y.load(Ordering::Acquire));
    }
    unsafe { original::<FnGetMessagePos>(&ORIG_GET_MESSAGE_POS) }.map_or(0, |f| unsafe { f() })
}

unsafe extern "system" fn hook_set_capture(hwnd: HWND) -> HWND {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) {
        let new = hwnd.0 as isize;
        let prev = VIRTUAL_CAPTURE.swap(new, Ordering::AcqRel);
        if let Some(lost) = capture_loser(prev, new) {
            notify_capture_lost(lost, new);
        }
        return as_hwnd(prev);
    }
    unsafe { original::<FnSetCapture>(&ORIG_SET_CAPTURE) }.map_or(HWND::default(), |f| unsafe { f(hwnd) })
}

unsafe extern "system" fn hook_get_capture() -> HWND {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) {
        let c = live_capture();
        if c != 0 {
            return as_hwnd(c);
        }
    }
    unsafe { original::<FnGetHwnd>(&ORIG_GET_CAPTURE) }.map_or(HWND::default(), |f| unsafe { f() })
}

/// Without a virtual capture the real one is released: giving capture back never hurts the user.
unsafe extern "system" fn hook_release_capture() -> BOOL {
    let _g = InFlightGuard::enter();
    if ENABLED.load(Ordering::Acquire) && release_virtual_capture() {
        return BOOL(1);
    }
    own_call(|| unsafe { original::<FnReleaseCapture>(&ORIG_RELEASE_CAPTURE) }.map_or(BOOL(0), |f| unsafe { f() }))
}

/// EnableWindow(FALSE) sends WM_CANCELMODE, WM_CAPTURECHANGED and WM_KILLFOCUS naming nobody,
/// while the window still reads as enabled: only the call itself tells it apart.
unsafe extern "system" fn hook_enable_window(hwnd: HWND, enable: BOOL) -> BOOL {
    let _g = InFlightGuard::enter();
    own_call(|| unsafe { original::<FnEnableWindow>(&ORIG_ENABLE_WINDOW) }.map_or(BOOL(0), |f| unsafe { f(hwnd, enable) }))
}

unsafe extern "system" fn hook_get_proc_address(hmod: HMODULE, name: PCSTR) -> FARPROC {
    let _g = InFlightGuard::enter();
    let orig = ORIG_GET_PROC_ADDRESS.load(Ordering::Acquire);
    let real = if orig != 0 {
        unsafe { core::mem::transmute::<usize, FnGetProcAddress>(orig)(hmod, name) }
    } else {
        None
    };
    if ENABLED.load(Ordering::Acquire)
        && !name.is_null()
        && (name.0 as usize) > 0xFFFF
        && let Ok(s) = unsafe { CStr::from_ptr(name.0.cast()) }.to_str()
        && let Some(addr) = hook_addr_for(s)
        && let Some(real_fn) = real
    {
        let real_addr = real_fn as usize;
        if USER32_HOOKED.iter().any(|(_, orig)| orig.load(Ordering::Relaxed) == real_addr) {
            HANDED_OUT_HOOK_PTR.store(true, Ordering::Release);
            return unsafe { core::mem::transmute::<usize, FARPROC>(addr) };
        }
    }
    real
}

static HANDED_OUT_HOOK_PTR: AtomicBool = AtomicBool::new(false);

fn hook_addr_for(name: &str) -> Option<usize> {
    Some(match name {
        "GetForegroundWindow" => hook_get_foreground_window as *const () as usize,
        "GetActiveWindow" => hook_get_active_window as *const () as usize,
        "GetFocus" => hook_get_focus as *const () as usize,
        "GetCursorPos" => hook_get_cursor_pos as *const () as usize,
        "GetKeyState" => hook_get_key_state as *const () as usize,
        "GetAsyncKeyState" => hook_get_async_key_state as *const () as usize,
        "GetRawInputData" => hook_get_raw_input_data as *const () as usize,
        "GetMessagePos" => hook_get_message_pos as *const () as usize,
        "SetCapture" => hook_set_capture as *const () as usize,
        "GetCapture" => hook_get_capture as *const () as usize,
        "ReleaseCapture" => hook_release_capture as *const () as usize,
        "EnableWindow" => hook_enable_window as *const () as usize,
        _ => return None,
    })
}

// ---------- Virtual capture ----------

/// Marks a WM_CAPTURECHANGED the DLL sends itself, so the target subclass lets it through.
const VIRTUAL_CC_MARK: usize = 0x4355_4343;

fn as_hwnd(v: isize) -> HWND {
    HWND(v as *mut core::ffi::c_void)
}

/// MAKELONG(x, y) as GetMessagePos and mouse lParams carry it: two signed 16-bit words.
fn pack_point(x: i32, y: i32) -> u32 {
    ((y as u16 as u32) << 16) | (x as u16 as u32)
}

/// The window that loses capture when it moves from `prev` to `new` (0 = none).
fn capture_loser(prev: isize, new: isize) -> Option<isize> {
    (prev != 0 && prev != new).then_some(prev)
}

/// Tells the old holder it lost capture, synchronously, as real SetCapture/ReleaseCapture do.
fn notify_capture_lost(old: isize, new: isize) {
    let wp = if subclass_installed(old) { VIRTUAL_CC_MARK } else { 0 };
    send_sync(as_hwnd(old), WM_CAPTURECHANGED, wp, LPARAM(new));
}

/// The virtual capture holder; a destroyed holder counts as none.
fn live_capture() -> isize {
    let c = VIRTUAL_CAPTURE.load(Ordering::Acquire);
    if c != 0 && !unsafe { IsWindow(Some(as_hwnd(c))) }.as_bool() {
        let _ = VIRTUAL_CAPTURE.compare_exchange(c, 0, Ordering::AcqRel, Ordering::Acquire);
        return 0;
    }
    c
}

/// Clears the virtual capture; false when there was none.
fn release_virtual_capture() -> bool {
    let prev = VIRTUAL_CAPTURE.swap(0, Ordering::AcqRel);
    match capture_loser(prev, 0) {
        Some(lost) => {
            notify_capture_lost(lost, 0);
            true
        }
        None => false,
    }
}

// ---------- Target window subclass ----------

/// Win32 facts the swallow decision needs; asked only about loss messages.
trait Surroundings {
    /// `hwnd` is a window of this process (NULL is nobody's).
    fn is_ours(&self, hwnd: isize) -> bool;
    /// The real foreground window is one of this process's.
    fn foreground_is_ours(&self) -> bool;
    /// The app is inside its own EnableWindow or ReleaseCapture call.
    fn in_own_call(&self) -> bool;
}

/// The live process, asked through this DLL's own user32 imports, which are never hooked.
struct Live;

impl Surroundings for Live {
    fn is_ours(&self, hwnd: isize) -> bool {
        hwnd != 0 && is_own_window(as_hwnd(hwnd))
    }

    fn foreground_is_ours(&self) -> bool {
        self.is_ours(unsafe { GetForegroundWindow() }.0 as isize)
    }

    fn in_own_call(&self) -> bool {
        OWN_CALLS.with(|c| c.get() != 0)
    }
}

/// For a message telling the target it lost focus, activation, capture or a mode: the window
/// taking over (0 when none is named). None for every other message.
fn loss_taker(msg: u32, wparam: usize, lparam: isize) -> Option<isize> {
    match msg {
        WM_KILLFOCUS => Some(wparam as isize),
        WM_ACTIVATE if (wparam & 0xFFFF) as u32 == WA_INACTIVE => Some(lparam),
        // Documented as unused under visual styles, yet Windows passes the window being activated.
        WM_NCACTIVATE if wparam == 0 => Some(lparam),
        WM_CAPTURECHANGED if wparam != VIRTUAL_CC_MARK => Some(lparam),
        WM_CANCELMODE => Some(0),
        _ => None,
    }
}

/// Swallows a loss only when the user's activity in another process caused it: the app still
/// hears of its own dialogs, focus moves, modals and capture releases.
fn swallows(msg: u32, wparam: usize, lparam: isize, around: &impl Surroundings) -> bool {
    loss_taker(msg, wparam, lparam)
        .is_some_and(|taker| !around.in_own_call() && !around.is_ours(taker) && !around.foreground_is_ours())
}

thread_local! {
    /// Calls of the app now running on this thread that end focus or capture without naming who takes over.
    static OWN_CALLS: Cell<usize> = const { Cell::new(0) };
}

struct OwnCallGuard;

impl OwnCallGuard {
    fn enter() -> Self {
        OWN_CALLS.with(|c| c.set(c.get() + 1));
        Self
    }
}

impl Drop for OwnCallGuard {
    fn drop(&mut self) {
        OWN_CALLS.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

/// Runs one of the app's own calls with the target told apart from user activity elsewhere.
fn own_call<R>(call: impl FnOnce() -> R) -> R {
    let _g = OwnCallGuard::enter();
    call()
}

#[derive(Clone, Copy)]
struct Subclass {
    hwnd: isize,
    orig: isize,
    unicode: bool,
    installed: bool,
}

impl Subclass {
    fn window(&self) -> HWND {
        as_hwnd(self.hwnd)
    }

    unsafe fn current_proc(&self) -> isize {
        unsafe {
            if self.unicode {
                GetWindowLongPtrW(self.window(), GWLP_WNDPROC)
            } else {
                GetWindowLongPtrA(self.window(), GWLP_WNDPROC)
            }
        }
    }

    unsafe fn set_proc(&self, proc_addr: isize) -> isize {
        unsafe {
            if self.unicode {
                SetWindowLongPtrW(self.window(), GWLP_WNDPROC, proc_addr)
            } else {
                SetWindowLongPtrA(self.window(), GWLP_WNDPROC, proc_addr)
            }
        }
    }

    unsafe fn forward(&self, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let orig = unsafe { core::mem::transmute::<isize, WNDPROC>(self.orig) };
        unsafe {
            if self.unicode {
                CallWindowProcW(orig, self.window(), msg, wp, lp)
            } else {
                CallWindowProcA(orig, self.window(), msg, wp, lp)
            }
        }
    }

    unsafe fn default_proc(&self, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe {
            if self.unicode {
                DefWindowProcW(self.window(), msg, wp, lp)
            } else {
                DefWindowProcA(self.window(), msg, wp, lp)
            }
        }
    }
}

/// Every window subclassed so far; restored entries stay so frames still running can forward.
static SUBCLASSES: Mutex<Vec<Subclass>> = Mutex::new(Vec::new());
/// The window that should carry the subclass now; written only by the pipe worker.
static SUBCLASS_TARGET: AtomicIsize = AtomicIsize::new(0);

fn subclasses() -> std::sync::MutexGuard<'static, Vec<Subclass>> {
    SUBCLASSES.lock().unwrap_or_else(|e| e.into_inner())
}

fn subclass_of(hwnd: isize) -> Option<Subclass> {
    subclasses().iter().find(|s| s.hwnd == hwnd).copied()
}

fn subclass_installed(hwnd: isize) -> bool {
    subclass_of(hwnd).is_some_and(|s| s.installed)
}

fn record_subclass(sc: Subclass) {
    let mut g = subclasses();
    match g.iter_mut().find(|s| s.hwnd == sc.hwnd) {
        Some(s) => *s = sc,
        None => g.push(sc),
    }
}

fn forget_subclass(hwnd: isize) {
    subclasses().retain(|s| s.hwnd != hwnd);
}

fn subclass_proc_addr() -> isize {
    subclass_proc as *const () as isize
}

fn is_own_window(h: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid == unsafe { GetCurrentProcessId() }
}

fn is_live_target(h: HWND) -> bool {
    ENABLED.load(Ordering::Acquire) && TARGET_HWND.load(Ordering::Acquire) == h.0 as isize
}

unsafe extern "system" fn subclass_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let _g = InFlightGuard::enter();
    let Some(sc) = subclass_of(h.0 as isize) else {
        return unsafe { DefWindowProcW(h, msg, wp, lp) };
    };
    if is_live_target(h) && swallows(msg, wp.0, lp.0, &Live) {
        // The system still finishes a deactivation (frame repaint, TRUE result); only the app never hears of it.
        return if msg == WM_NCACTIVATE { unsafe { sc.default_proc(msg, wp, lp) } } else { LRESULT(0) };
    }
    let wp = if msg == WM_CAPTURECHANGED && wp.0 == VIRTUAL_CC_MARK { WPARAM(0) } else { wp };
    let res = unsafe { sc.forward(msg, wp, lp) };
    if msg == WM_NCDESTROY {
        forget_subclass(sc.hwnd);
    }
    res
}

/// Puts `subclass_proc` in front of the window's own procedure (same process, any thread).
unsafe fn subclass(hwnd: isize) {
    let h = as_hwnd(hwnd);
    if hwnd == 0 || subclass_installed(hwnd) || !is_own_window(h) {
        return;
    }
    let mut sc = Subclass { hwnd, orig: 0, unicode: unsafe { IsWindowUnicode(h) }.as_bool(), installed: true };
    sc.orig = unsafe { sc.current_proc() };
    if sc.orig == 0 || sc.orig == subclass_proc_addr() {
        return;
    }
    // Recorded before the swap so the very first message already finds `orig`.
    record_subclass(sc);
    let prev = unsafe { sc.set_proc(subclass_proc_addr()) };
    if prev == 0 {
        sc.installed = false;
        record_subclass(sc);
    } else if prev == subclass_proc_addr() {
        // Never store our own proc into `sc.orig` (would recurse infinitely on forward).
        EVER_PATCHED.store(true, Ordering::Release);
    } else {
        EVER_PATCHED.store(true, Ordering::Release);
        if prev != sc.orig {
            sc.orig = prev;
            record_subclass(sc);
        }
    }
}

/// Takes `subclass_proc` out again; false while another subclass sits on top of it.
unsafe fn unsubclass(hwnd: isize) -> bool {
    let Some(mut sc) = subclass_of(hwnd).filter(|s| s.installed) else {
        return true;
    };
    if !unsafe { IsWindow(Some(sc.window())) }.as_bool() {
        forget_subclass(hwnd);
        return true;
    }
    if unsafe { sc.current_proc() } != subclass_proc_addr() {
        return false;
    }
    let prev = unsafe { sc.set_proc(sc.orig) };
    if prev != subclass_proc_addr() {
        if prev != 0 {
            unsafe { sc.set_proc(prev) };
        }
        return false;
    }
    sc.installed = false;
    record_subclass(sc);
    true
}

unsafe fn retarget_subclass(hwnd: isize) {
    let old = SUBCLASS_TARGET.swap(hwnd, Ordering::AcqRel);
    if old != hwnd {
        unsafe { unsubclass(old) };
    }
    unsafe { subclass(hwnd) };
}

/// Restores every subclass it can; the ones left stranded pin the DLL (see `may_unload`).
unsafe fn release_subclasses() {
    SUBCLASS_TARGET.store(0, Ordering::Release);
    let installed: Vec<isize> = subclasses().iter().filter(|s| s.installed).map(|s| s.hwnd).collect();
    for hwnd in installed {
        unsafe { unsubclass(hwnd) };
    }
}

// ---------- x64 PE IAT hooking ----------

unsafe fn resolve_originals() {
    let load = |dll: &str, func: &str, slot: &AtomicUsize| {
        let name = format!("{func}\0");
        if let Ok(h) = unsafe { GetModuleHandleW(&HSTRING::from(dll)) }
            && let Some(p) = unsafe { GetProcAddress(h, PCSTR(name.as_ptr())) }
        {
            slot.store(p as usize, Ordering::Release);
        }
    };
    for (name, slot) in &USER32_HOOKED {
        load("user32.dll", name, slot);
    }
    load("kernel32.dll", "GetProcAddress", &ORIG_GET_PROC_ADDRESS);
}

fn hook_addr_for_orig(orig: usize, is_user32: bool, is_kernel32: bool) -> Option<usize> {
    if orig == 0 {
        return None;
    }
    if is_user32 {
        for (name, slot) in &USER32_HOOKED {
            if slot.load(Ordering::Acquire) == orig {
                return hook_addr_for(name);
            }
        }
    }
    if is_kernel32 && ORIG_GET_PROC_ADDRESS.load(Ordering::Acquire) == orig {
        return Some(hook_get_proc_address as *const () as usize);
    }
    None
}

unsafe fn patch_iat_slot(slot: *mut usize, replacement: usize) -> Option<usize> {
    let mut old_prot = PAGE_PROTECTION_FLAGS(0);
    if unsafe { VirtualProtect(slot.cast(), core::mem::size_of::<usize>(), PAGE_READWRITE, &mut old_prot) }.is_err() {
        return None;
    }
    let cell = unsafe { &*(slot as *const AtomicUsize) };
    let prev = cell.load(Ordering::Acquire);
    let changed = prev != replacement && cell.compare_exchange(prev, replacement, Ordering::AcqRel, Ordering::Acquire).is_ok();
    let mut dummy = PAGE_PROTECTION_FLAGS(0);
    let _ = unsafe { VirtualProtect(slot.cast(), core::mem::size_of::<usize>(), old_prot, &mut dummy) };
    changed.then_some(prev)
}

unsafe fn restore_iat_slot(slot: *mut usize, expected_hook: usize, orig: usize) -> bool {
    let mut old_prot = PAGE_PROTECTION_FLAGS(0);
    if unsafe { VirtualProtect(slot.cast(), core::mem::size_of::<usize>(), PAGE_READWRITE, &mut old_prot) }.is_err() {
        return false;
    }
    let cell = unsafe { &*(slot as *const AtomicUsize) };
    let restored = cell.compare_exchange(expected_hook, orig, Ordering::AcqRel, Ordering::Acquire).is_ok();
    let mut dummy = PAGE_PROTECTION_FLAGS(0);
    let _ = unsafe { VirtualProtect(slot.cast(), core::mem::size_of::<usize>(), old_prot, &mut dummy) };
    restored
}

unsafe fn patch_module_iat(base: usize, patched: &mut Vec<PatchedSlot>, already_pinned: &mut HashSet<usize>) {
    if base == 0 {
        return;
    }
    let mut hmod = HMODULE::default();
    if unsafe { GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, PCWSTR(base as *const u16), &mut hmod) }.is_err()
        || hmod.is_invalid()
    {
        return;
    }
    let hmod_raw = hmod.0 as usize;
    let before = patched.len();

    let dos = unsafe { &*(base as *const IMAGE_DOS_HEADER) };
    if dos.e_magic == IMAGE_DOS_SIGNATURE && dos.e_lfanew > 0 {
        let nt = unsafe { &*((base + dos.e_lfanew as usize) as *const IMAGE_NT_HEADERS64) };
        if nt.Signature == IMAGE_NT_SIGNATURE
            && nt.OptionalHeader.Magic == IMAGE_NT_OPTIONAL_HDR64_MAGIC
            && nt.OptionalHeader.NumberOfRvaAndSizes > IMAGE_DIRECTORY_ENTRY_IMPORT.0 as u32
        {
            let dir = nt.OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT.0 as usize];
            if dir.VirtualAddress != 0 && dir.Size != 0 {
                let mut desc = (base + dir.VirtualAddress as usize) as *const IMAGE_IMPORT_DESCRIPTOR;
                unsafe {
                    while (*desc).Name != 0 {
                        let dll_name = CStr::from_ptr((base + (*desc).Name as usize) as *const i8)
                            .to_string_lossy()
                            .to_ascii_lowercase();
                        let is_user32 = dll_name == "user32.dll";
                        let is_kernel32 = dll_name == "kernel32.dll" || dll_name.starts_with("api-ms-win-core-libraryloader-");
                        if is_user32 || is_kernel32 {
                            let ilt_rva = (*desc).Anonymous.OriginalFirstThunk;
                            let iat_rva = (*desc).FirstThunk;
                            if iat_rva != 0 {
                                let mut iat = (base + iat_rva as usize) as *mut usize;
                                if ilt_rva != 0 {
                                    let mut ilt = (base + ilt_rva as usize) as *const usize;
                                    while *ilt != 0 && *iat != 0 {
                                        if (*ilt & (1usize << 63)) == 0 {
                                            let name_ptr = (base + *ilt + 2) as *const i8;
                                            if let Ok(fn_name) = CStr::from_ptr(name_ptr).to_str() {
                                                let repl = if is_user32 {
                                                    hook_addr_for(fn_name)
                                                } else if is_kernel32 && fn_name == "GetProcAddress" {
                                                    Some(hook_get_proc_address as *const () as usize)
                                                } else {
                                                    None
                                                };
                                                if let Some(addr) = repl
                                                    && let Some(prev) = patch_iat_slot(iat, addr)
                                                {
                                                    EVER_PATCHED.store(true, Ordering::Release);
                                                    patched.push(PatchedSlot { hmod: hmod_raw, slot: iat as usize, expected_hook: addr, orig: prev });
                                                }
                                            }
                                        }
                                        ilt = ilt.add(1);
                                        iat = iat.add(1);
                                    }
                                } else {
                                    // Without an ILT, IAT entries hold live function addresses, never RVAs.
                                    while *iat != 0 {
                                        if let Some(addr) = hook_addr_for_orig(*iat, is_user32, is_kernel32)
                                            && let Some(prev) = patch_iat_slot(iat, addr)
                                        {
                                            EVER_PATCHED.store(true, Ordering::Release);
                                            patched.push(PatchedSlot { hmod: hmod_raw, slot: iat as usize, expected_hook: addr, orig: prev });
                                        }
                                        iat = iat.add(1);
                                    }
                                }
                            }
                        }
                        desc = desc.add(1);
                    }
                }
            }
        }
    }

    // Keep exactly one pin per distinct module present in PATCHED_SLOTS.
    if patched.len() == before || !already_pinned.insert(hmod_raw) {
        unsafe { let _ = FreeLibrary(hmod); }
    }
}

unsafe fn install_hooks() {
    unsafe { resolve_originals() };
    let self_mod = SELF_MODULE.load(Ordering::Acquire) as usize;
    let mut already_pinned: HashSet<usize> = PATCHED_SLOTS
        .lock()
        .map(|g| g.iter().map(|s| s.hmod).collect())
        .unwrap_or_default();
    let mut patched = Vec::new();
    let pid = unsafe { GetCurrentProcessId() };
    if let Ok(snap) = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid) } {
        let mut me = MODULEENTRY32W { dwSize: core::mem::size_of::<MODULEENTRY32W>() as u32, ..Default::default() };
        if unsafe { Module32FirstW(snap, &mut me) }.is_ok() {
            loop {
                let base = me.modBaseAddr as usize;
                let path_len = me.szExePath.iter().position(|&c| c == 0).unwrap_or(me.szExePath.len());
                let path = String::from_utf16_lossy(&me.szExePath[..path_len]).to_ascii_lowercase();
                let is_sys = path.contains(r"\windows\system32\") || path.contains(r"\windows\winsxs\");
                if base != 0 && base != self_mod && !is_sys {
                    unsafe { patch_module_iat(base, &mut patched, &mut already_pinned) };
                }
                if unsafe { Module32NextW(snap, &mut me) }.is_err() {
                    break;
                }
            }
        }
        unsafe { let _ = CloseHandle(snap); }
    } else if let Ok(main_mod) = unsafe { GetModuleHandleW(None) } {
        unsafe { patch_module_iat(main_mod.0 as usize, &mut patched, &mut already_pinned) };
    }
    if let Ok(mut g) = PATCHED_SLOTS.lock() {
        g.extend(patched);
    }
}

/// Partitions `slots` into un-restored leftovers and distinct module handles whose slots were all restored.
fn partition_restored(slots: Vec<PatchedSlot>, mut restore: impl FnMut(PatchedSlot) -> bool) -> (Vec<PatchedSlot>, Vec<usize>) {
    let mut touched_mods = HashSet::new();
    let mut remaining = Vec::new();
    for s in slots {
        touched_mods.insert(s.hmod);
        if !restore(s) {
            remaining.push(s);
        }
    }
    let still_pinned: HashSet<usize> = remaining.iter().map(|s| s.hmod).collect();
    let release_mods = touched_mods.into_iter().filter(|m| !still_pinned.contains(m)).collect();
    (remaining, release_mods)
}

unsafe fn uninstall_hooks() {
    ENABLED.store(false, Ordering::Release);
    TARGET_HWND.store(0, Ordering::Release);
    clear_keys();
    // A resident DLL serves the next client: no stale synthetic packet may reach it.
    if let Ok(mut q) = RAW_QUEUE.lock() {
        q.clear();
    }
    let release_mods = if let Ok(mut g) = PATCHED_SLOTS.lock() {
        let taken = core::mem::take(&mut *g);
        let (remaining, release_mods) = partition_restored(taken, |s| unsafe {
            restore_iat_slot(s.slot as *mut usize, s.expected_hook, s.orig)
        });
        *g = remaining;
        release_mods
    } else {
        Vec::new()
    };
    drain_in_flight();
    // Only after the drain: no hook can set the capture again, and the holder ends its drag.
    release_virtual_capture();
    unsafe { release_subclasses() };
    drain_in_flight();
    for hmod in release_mods {
        unsafe {
            let _ = FreeLibrary(HMODULE(hmod as *mut core::ffi::c_void));
        }
    }
    std::thread::sleep(Duration::from_millis(10));
}

fn drain_in_flight() {
    for _ in 0..100 {
        if IN_FLIGHT.load(Ordering::Acquire) == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn can_unload(ever_patched: bool, handed_out: bool, in_flight: usize, slots_empty: bool, any_subclass: bool) -> bool {
    !ever_patched && !handed_out && in_flight == 0 && slots_empty && !any_subclass
}

/// Unloading is safe only while nothing can still jump into this DLL's code.
fn may_unload() -> bool {
    can_unload(
        EVER_PATCHED.load(Ordering::Acquire),
        HANDED_OUT_HOOK_PTR.load(Ordering::Acquire),
        IN_FLIGHT.load(Ordering::Acquire),
        PATCHED_SLOTS.lock().is_ok_and(|g| g.is_empty()),
        subclasses().iter().any(|s| s.installed),
    )
}

// ---------- Virtual input dispatch ----------

fn clear_keys() {
    for k in &KEY_STATE {
        k.store(0, Ordering::Release);
    }
}

fn set_mods(mods: u8, pressed: bool) {
    let val = if pressed { 0x80 } else { 0 };
    if mods & 1 != 0 {
        KEY_STATE[VK_CONTROL.0 as usize].store(val, Ordering::Release);
        KEY_STATE[VK_LCONTROL.0 as usize].store(val, Ordering::Release);
    }
    if mods & 2 != 0 {
        KEY_STATE[VK_SHIFT.0 as usize].store(val, Ordering::Release);
        KEY_STATE[VK_LSHIFT.0 as usize].store(val, Ordering::Release);
    }
    if mods & 4 != 0 {
        KEY_STATE[VK_MENU.0 as usize].store(val, Ordering::Release);
        KEY_STATE[VK_LMENU.0 as usize].store(val, Ordering::Release);
    }
    if mods & 8 != 0 {
        KEY_STATE[VK_LWIN.0 as usize].store(val, Ordering::Release);
    }
}

fn button_vk(button: &str) -> usize {
    match button {
        "right" => VK_RBUTTON.0 as usize,
        "middle" => VK_MBUTTON.0 as usize,
        "back" => VK_XBUTTON1.0 as usize,
        "forward" => VK_XBUTTON2.0 as usize,
        _ => VK_LBUTTON.0 as usize,
    }
}

fn set_button_state(button: &str, pressed: bool) {
    KEY_STATE[button_vk(button)].store(if pressed { 0x80 } else { 0 }, Ordering::Release);
}

fn text_utf16_chars(text: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(text.len());
    let mut units = text.encode_utf16().peekable();
    while let Some(u) = units.next() {
        if u == b'\r' as u16 && units.peek() == Some(&(b'\n' as u16)) {
            continue;
        }
        out.push(if u == b'\n' as u16 { b'\r' as u16 } else { u });
    }
    out
}

fn drag_coord(from: i32, to: i32, t: f64) -> i32 {
    // The displacement can exceed i32 even though both endpoints fit.
    let start = f64::from(from);
    (start + ((f64::from(to) - start) * t).round()) as i32
}

fn client_to_screen(hwnd: HWND, x: i32, y: i32) -> (i32, i32) {
    let mut pt = POINT { x, y };
    unsafe { let _ = ClientToScreen(hwnd, &mut pt); }
    (pt.x, pt.y)
}

fn make_lparam(x: i32, y: i32) -> LPARAM {
    LPARAM(pack_point(x, y) as isize)
}

fn set_cursor(x: i32, y: i32) {
    CURSOR_X.store(x, Ordering::Release);
    CURSOR_Y.store(y, Ordering::Release);
}

/// Points virtual input at `hwnd` and detaches that window from the user's mouse and activation.
fn engage(hwnd: isize) {
    TARGET_HWND.store(hwnd, Ordering::Release);
    ENABLED.store(true, Ordering::Release);
    unsafe { retarget_subclass(hwnd) };
}

fn fake_activate(h: HWND) {
    send_sync(h, WM_NCACTIVATE, 1, LPARAM(0));
    send_sync(h, WM_ACTIVATE, 1, LPARAM(0));
    send_sync(h, WM_SETFOCUS, 0, LPARAM(0));
}

/// Mouse messages go to the virtual capture holder when there is one, as real capture routes them.
fn send_mouse(h: HWND, msg: u32, wp: usize, x: i32, y: i32) {
    let cap = live_capture();
    if cap == 0 || cap == h.0 as isize {
        send_sync(h, msg, wp, make_lparam(x, y));
        return;
    }
    let (sx, sy) = client_to_screen(h, x, y);
    let mut pt = POINT { x: sx, y: sy };
    unsafe { let _ = ScreenToClient(as_hwnd(cap), &mut pt); }
    send_sync(as_hwnd(cap), msg, wp, make_lparam(pt.x, pt.y));
}

fn button_msgs(button: &str, mods: u8) -> (u32, u32, usize, usize) {
    let mk_mod = (if mods & 2 != 0 { 0x0004usize } else { 0 }) | (if mods & 1 != 0 { 0x0008usize } else { 0 });
    let (down, up, bmk, xhi) = match button {
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP, 0x0002usize, 0usize),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONUP, 0x0010usize, 0usize),
        "back" => (WM_XBUTTONDOWN, WM_XBUTTONUP, 0x0020usize, 1usize << 16),
        "forward" => (WM_XBUTTONDOWN, WM_XBUTTONUP, 0x0040usize, 2usize << 16),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, 0x0001usize, 0usize),
    };
    (down, up, xhi | bmk | mk_mod, xhi | mk_mod)
}

fn key_lparam(extended: bool, up: bool) -> LPARAM {
    let mut lp = 1u32;
    if extended {
        lp |= 1 << 24;
    }
    if up {
        lp |= 0xC000_0000;
    }
    LPARAM(lp as isize)
}

fn send_sync(hwnd: HWND, msg: u32, wp: usize, lp: LPARAM) {
    let mut res = 0usize;
    unsafe {
        let _ = SendMessageTimeoutW(hwnd, msg, WPARAM(wp), lp, SMTO_ABORTIFHUNG, 2000, Some(&mut res));
    }
}

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum Cmd {
    Ping,
    Detach,
    Move { hwnd: isize, x: i32, y: i32 },
    Click { hwnd: isize, x: i32, y: i32, button: String, count: u8, mods: u8 },
    MouseState { hwnd: isize, x: i32, y: i32, button: String, mods: u8, down: bool },
    Drag {
        hwnd: isize,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        button: String,
        mods: u8,
        #[serde(default)]
        duration_ms: Option<u64>,
    },
    Wheel { hwnd: isize, x: i32, y: i32, dx: i32, dy: i32, mods: u8 },
    Text { hwnd: isize, text: String },
    Key {
        hwnd: isize,
        vk: u16,
        mods: u8,
        text: Option<String>,
        #[serde(default)]
        extended: bool,
    },
    KeyState {
        hwnd: isize,
        vk: u16,
        mods: u8,
        down: bool,
        text: Option<String>,
        #[serde(default)]
        extended: bool,
    },
}

fn handle_cmd(cmd: Cmd) -> (bool, Result<(), String>) {
    match cmd {
        Cmd::Ping => (false, Ok(())),
        Cmd::Detach => (true, Ok(())),
        Cmd::Move { hwnd, x, y } => {
            let h = as_hwnd(hwnd);
            let (sx, sy) = client_to_screen(h, x, y);
            set_cursor(sx, sy);
            engage(hwnd);
            send_mouse(h, WM_MOUSEMOVE, 0, x, y);
            (false, Ok(()))
        }
        Cmd::Click { hwnd, x, y, button, count, mods } => {
            let h = as_hwnd(hwnd);
            let (sx, sy) = client_to_screen(h, x, y);
            set_cursor(sx, sy);
            engage(hwnd);
            set_mods(mods, true);
            let (down, up, mk, mk_up) = button_msgs(&button, mods);
            let mk_move = mk_up & 0xFFFF;
            fake_activate(h);
            send_mouse(h, WM_MOUSEMOVE, mk_move, x, y);
            for i in 0..count.max(1) {
                let d = if i == 1 && button == "left" { WM_LBUTTONDBLCLK } else { down };
                set_button_state(&button, true);
                send_mouse(h, d, mk, x, y);
                set_button_state(&button, false);
                send_mouse(h, up, mk_up, x, y);
            }
            set_mods(mods, false);
            (false, Ok(()))
        }
        Cmd::MouseState { hwnd, x, y, button, mods, down } => {
            let h = as_hwnd(hwnd);
            let (sx, sy) = client_to_screen(h, x, y);
            set_cursor(sx, sy);
            engage(hwnd);
            set_mods(mods, down);
            let (dm, um, mk, mk_up) = button_msgs(&button, mods);
            send_mouse(h, WM_MOUSEMOVE, if down { mk_up & 0xFFFF } else { mk & 0xFFFF }, x, y);
            set_button_state(&button, down);
            if down {
                send_mouse(h, dm, mk, x, y);
            } else {
                send_mouse(h, um, mk_up, x, y);
            }
            (false, Ok(()))
        }
        Cmd::Drag { hwnd, x1, y1, x2, y2, button, mods, duration_ms } => {
            let h = as_hwnd(hwnd);
            let (sx1, sy1) = client_to_screen(h, x1, y1);
            set_cursor(sx1, sy1);
            engage(hwnd);
            set_mods(mods, true);
            let (down, up, mk, mk_up) = button_msgs(&button, mods);
            send_mouse(h, WM_MOUSEMOVE, mk_up & 0xFFFF, x1, y1);
            set_button_state(&button, true);
            send_mouse(h, down, mk, x1, y1);
            let (steps, pause_ms) = match duration_ms {
                Some(ms) => {
                    let s = (ms / 12).clamp(8, 120) as i32;
                    (s, (ms / s as u64).max(4))
                }
                None => (8, 5),
            };
            for i in 1..=steps {
                let t = i as f64 / steps as f64;
                let ix = drag_coord(x1, x2, t);
                let iy = drag_coord(y1, y2, t);
                let (sx, sy) = client_to_screen(h, ix, iy);
                set_cursor(sx, sy);
                std::thread::sleep(Duration::from_millis(pause_ms));
                send_mouse(h, WM_MOUSEMOVE, mk & 0xFFFF, ix, iy);
            }
            set_button_state(&button, false);
            send_mouse(h, up, mk_up, x2, y2);
            set_mods(mods, false);
            (false, Ok(()))
        }
        Cmd::Wheel { hwnd, x, y, dx, dy, mods } => {
            let h = as_hwnd(hwnd);
            let (sx, sy) = client_to_screen(h, x, y);
            set_cursor(sx, sy);
            engage(hwnd);
            set_mods(mods, true);
            let mk_mod = (if mods & 2 != 0 { 0x0004usize } else { 0 }) | (if mods & 1 != 0 { 0x0008usize } else { 0 });
            let lp = make_lparam(sx, sy);
            if dy != 0 {
                let wp = (((dy as i16 as u16) as usize) << 16) | mk_mod;
                send_sync(h, WM_MOUSEWHEEL, wp, lp);
            }
            if dx != 0 {
                let wp = (((dx as i16 as u16) as usize) << 16) | mk_mod;
                send_sync(h, WM_MOUSEHWHEEL, wp, lp);
            }
            set_mods(mods, false);
            (false, Ok(()))
        }
        Cmd::Text { hwnd, text } => {
            let h = as_hwnd(hwnd);
            engage(hwnd);
            fake_activate(h);
            for ch in text_utf16_chars(&text) {
                send_sync(h, WM_CHAR, ch as usize, LPARAM(1));
            }
            (false, Ok(()))
        }
        Cmd::Key { hwnd, vk, mods, text, extended } => {
            let h = as_hwnd(hwnd);
            engage(hwnd);
            set_mods(mods, true);
            if (vk as usize) < 256 {
                KEY_STATE[vk as usize].store(0x80, Ordering::Release);
            }
            fake_activate(h);
            send_sync(h, WM_KEYDOWN, vk as usize, key_lparam(extended, false));
            if let Some(t) = text {
                for u in t.encode_utf16() {
                    send_sync(h, WM_CHAR, u as usize, LPARAM(1));
                }
            }
            send_sync(h, WM_KEYUP, vk as usize, key_lparam(extended, true));
            if (vk as usize) < 256 {
                KEY_STATE[vk as usize].store(0, Ordering::Release);
            }
            set_mods(mods, false);
            (false, Ok(()))
        }
        Cmd::KeyState { hwnd, vk, mods, down, text, extended } => {
            let h = as_hwnd(hwnd);
            engage(hwnd);
            if down {
                set_mods(mods, true);
                if (vk as usize) < 256 {
                    KEY_STATE[vk as usize].store(0x80, Ordering::Release);
                }
                fake_activate(h);
                send_sync(h, WM_KEYDOWN, vk as usize, key_lparam(extended, false));
                if let Some(t) = text {
                    for u in t.encode_utf16() {
                        send_sync(h, WM_CHAR, u as usize, LPARAM(1));
                    }
                }
            } else {
                send_sync(h, WM_KEYUP, vk as usize, key_lparam(extended, true));
                if (vk as usize) < 256 {
                    KEY_STATE[vk as usize].store(0, Ordering::Release);
                }
                set_mods(mods, false);
            }
            (false, Ok(()))
        }
    }
}

// ---------- User-SID-only Named Pipe server ----------

fn current_user_sid() -> Option<String> {
    unsafe {
        let mut tok = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).ok()?;
        let mut len = 0u32;
        let _ = GetTokenInformation(tok, TokenUser, None, 0, &mut len);
        let mut buf = vec![0u8; len as usize];
        let ok = GetTokenInformation(tok, TokenUser, Some(buf.as_mut_ptr().cast()), len, &mut len).is_ok();
        let _ = CloseHandle(tok);
        if !ok {
            return None;
        }
        let tu = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s = PWSTR::null();
        ConvertSidToStringSidW(tu.User.Sid, &mut s).ok()?;
        let out = s.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(s.0.cast())));
        out
    }
}

fn create_user_pipe(name: &str) -> Option<HANDLE> {
    let sid = current_user_sid()?;
    let sddl = format!("D:P(A;;GA;;;{sid})");
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(sddl), SDDL_REVISION_1, &mut sd, None).ok()?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: core::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let h = CreateNamedPipeW(
            &HSTRING::from(name),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            16 * 1024,
            16 * 1024,
            0,
            Some(&sa),
        );
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        (!h.is_invalid()).then_some(h)
    }
}

fn write_line(pipe: HANDLE, line: &str) -> bool {
    let mut data = Vec::with_capacity(line.len() + 1);
    data.extend_from_slice(line.as_bytes());
    data.push(b'\n');
    let mut offset = 0usize;
    while offset < data.len() {
        let mut written = 0u32;
        if unsafe { WriteFile(pipe, Some(&data[offset..]), Some(&mut written), None) }.is_err() || written == 0 {
            return false;
        }
        offset += written as usize;
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ServeStep {
    Continue,
    Detach,
    Abort,
}

/// Runs one command line and writes its reply.
fn answer(pipe: HANDLE, line: &str) -> ServeStep {
    let (detach, res) = match serde_json::from_str::<Cmd>(line) {
        Ok(cmd) => handle_cmd(cmd),
        Err(e) => (false, Err(e.to_string())),
    };
    let reply = match res {
        Ok(()) => r#"{"ok":true}"#.to_string(),
        Err(e) => serde_json::json!({"ok": false, "error": e}).to_string(),
    };
    if !write_line(pipe, &reply) {
        return ServeStep::Abort;
    }
    if detach { ServeStep::Detach } else { ServeStep::Continue }
}

/// Answers the client's commands until it detaches, goes away, or a reply write fails.
fn serve(pipe: HANDLE) {
    let mut acc = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut n = 0u32;
        if unsafe { ReadFile(pipe, Some(&mut chunk), Some(&mut n), None) }.is_err() || n == 0 {
            return;
        }
        // Scan only new bytes. A long command may span many reads, including inside a UTF-8 character.
        for part in chunk[..n as usize].split_inclusive(|&b| b == b'\n') {
            acc.extend_from_slice(part);
            if !part.ends_with(b"\n") {
                continue;
            }
            let line = String::from_utf8_lossy(&acc);
            let line = line.trim();
            if !line.is_empty() {
                match answer(pipe, line) {
                    ServeStep::Continue => {}
                    ServeStep::Detach => {
                        // DisconnectNamedPipe drops unread bytes: let the client read the reply first.
                        unsafe { let _ = FlushFileBuffers(pipe); }
                        return;
                    }
                    ServeStep::Abort => return,
                }
            }
            acc.clear();
        }
    }
}

fn pipe_name(pid: u32) -> String {
    format!(r"\\.\pipe\cua-vfocus-{pid}")
}

/// The server end of one pipe instance; dropping it, even in a panic, frees the name for the next.
struct ServerPipe(HANDLE);

impl ServerPipe {
    fn create(name: &str) -> Option<Self> {
        create_user_pipe(name).map(Self)
    }

    /// Blocks without CPU until a client opens the pipe.
    fn accept(&self) -> bool {
        let connected = unsafe { ConnectNamedPipe(self.0, None) };
        connected.is_ok() || connected.err().is_some_and(|e| e.code() == ERROR_PIPE_CONNECTED.to_hresult())
    }
}

impl Drop for ServerPipe {
    fn drop(&mut self) {
        unsafe {
            let _ = DisconnectNamedPipe(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// How one round of the worker ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Round {
    /// A client connected and left, detached or gone.
    Served,
    /// The pipe could not be created or connected, or the round panicked.
    Failed,
}

/// What the worker does after a round.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Next {
    Unload,
    /// Serve the next client after this pause.
    Wait(Duration),
}

const RETRY_FIRST: Duration = Duration::from_millis(50);
const RETRY_MAX: Duration = Duration::from_secs(5);

/// Unloads once nothing can jump into the DLL; otherwise stays resident for the next client,
/// backing off while the pipe keeps failing.
fn next_round(round: Round, failures: u32, may_unload: bool) -> (Next, u32) {
    if may_unload {
        return (Next::Unload, 0);
    }
    match round {
        Round::Served => (Next::Wait(Duration::ZERO), 0),
        Round::Failed => {
            let failures = failures.saturating_add(1);
            let pause = RETRY_FIRST.saturating_mul(1 << (failures - 1).min(16)).min(RETRY_MAX);
            (Next::Wait(pause), failures)
        }
    }
}

/// One client on a fresh pipe instance, from connect to disconnect.
fn serve_round(name: &str, session: impl FnOnce(HANDLE)) -> Round {
    let Some(pipe) = ServerPipe::create(name) else {
        return Round::Failed;
    };
    if !pipe.accept() {
        return Round::Failed;
    }
    session(pipe.0);
    Round::Served
}

/// Hooks live only while a client is connected, so a resident DLL leaves the app unpatched.
fn session(pipe: HANDLE) {
    unsafe { install_hooks() };
    serve(pipe);
}

/// Serves clients one after another; returns once the DLL may unload.
fn serve_until_unloadable(name: &str) {
    let mut failures = 0;
    loop {
        let round = std::panic::catch_unwind(|| serve_round(name, session)).unwrap_or(Round::Failed);
        // Every round ends as a detach does, so the next client finds a clean process.
        let _ = std::panic::catch_unwind(|| unsafe { uninstall_hooks() });
        let (next, f) = next_round(round, failures, may_unload());
        failures = f;
        match next {
            Next::Unload => return,
            Next::Wait(pause) => std::thread::sleep(pause),
        }
    }
}

/// The DLL's single thread: LoadLibraryW of a resident DLL runs no DllMain, so it never exits while pinned.
unsafe extern "system" fn worker(_: *mut core::ffi::c_void) -> u32 {
    serve_until_unloadable(&pipe_name(unsafe { GetCurrentProcessId() }));
    let hmod = HMODULE(SELF_MODULE.load(Ordering::Acquire) as *mut core::ffi::c_void);
    unsafe { FreeLibraryAndExitThread(hmod, 0) }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllMain(hmod: HMODULE, reason: u32, _reserved: *mut core::ffi::c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        SELF_MODULE.store(hmod.0 as isize, Ordering::Release);
        unsafe {
            let _ = DisableThreadLibraryCalls(hmod);
            if let Ok(th) = CreateThread(None, 0, Some(worker), None, THREAD_CREATION_FLAGS(0), None) {
                let _ = CloseHandle(th);
            }
        }
    }
    BOOL(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unpack(v: u32) -> (i16, i16) {
        ((v & 0xFFFF) as u16 as i16, (v >> 16) as u16 as i16)
    }

    #[test]
    fn pack_point_matches_makelong_with_signed_words() {
        assert_eq!(pack_point(10, 20), 0x0014_000A);
        assert_eq!(unpack(pack_point(-5, 10)), (-5, 10));
        assert_eq!(unpack(pack_point(100, -1)), (100, -1));
        assert_eq!(unpack(pack_point(-32768, 32767)), (-32768, 32767));
        assert_eq!(make_lparam(-5, 10).0, pack_point(-5, 10) as isize);
    }

    /// A window of the target's own process (its dialog, popup or child control).
    const OURS: isize = 0x0D1A;
    /// A window of another process.
    const THEIRS: isize = 0x0F0E;

    struct Fake {
        foreground: isize,
        own_call: bool,
    }

    impl Surroundings for Fake {
        fn is_ours(&self, hwnd: isize) -> bool {
            hwnd == OURS
        }
        fn foreground_is_ours(&self) -> bool {
            self.is_ours(self.foreground)
        }
        fn in_own_call(&self) -> bool {
            self.own_call
        }
    }

    /// The vfocus case: the user works in another app while the target sits behind it.
    const BACKGROUND: Fake = Fake { foreground: THEIRS, own_call: false };

    /// Every loss message, naming `taker` as the window that takes over where the message can.
    fn losses(taker: isize) -> [(&'static str, u32, usize, isize); 5] {
        [
            ("WM_ACTIVATE(WA_INACTIVE)", WM_ACTIVATE, WA_INACTIVE as usize, taker),
            ("WM_NCACTIVATE(FALSE)", WM_NCACTIVATE, 0, taker),
            ("WM_KILLFOCUS", WM_KILLFOCUS, taker as usize, 0),
            ("WM_CAPTURECHANGED", WM_CAPTURECHANGED, 0, taker),
            ("WM_CANCELMODE", WM_CANCELMODE, 0, 0),
        ]
    }

    #[test]
    fn losses_to_another_process_or_to_nobody_are_swallowed() {
        for taker in [THEIRS, 0] {
            for (name, msg, wp, lp) in losses(taker) {
                assert!(swallows(msg, wp, lp, &BACKGROUND), "{name} to {taker:#x}");
            }
        }
        assert!(swallows(WM_ACTIVATE, 0x0001_0000, THEIRS, &BACKGROUND), "WA_INACTIVE while minimized");
    }

    #[test]
    fn own_dialog_activation_focus_moves_and_capture_moves_reach_the_app() {
        for (name, msg, wp, lp) in losses(OURS) {
            assert_eq!(swallows(msg, wp, lp, &BACKGROUND), msg == WM_CANCELMODE, "{name} to our own window");
        }
    }

    #[test]
    fn nothing_is_swallowed_while_this_process_is_in_front() {
        let front = Fake { foreground: OURS, own_call: false };
        for taker in [THEIRS, 0] {
            for (name, msg, wp, lp) in losses(taker) {
                assert!(!swallows(msg, wp, lp, &front), "{name} to {taker:#x}");
            }
        }
    }

    #[test]
    fn the_apps_own_enable_window_and_release_capture_reach_the_app() {
        // EnableWindow(FALSE) sends these three naming nobody; ReleaseCapture the second.
        let own = Fake { foreground: THEIRS, own_call: true };
        assert!(!swallows(WM_CANCELMODE, 0, 0, &own));
        assert!(!swallows(WM_CAPTURECHANGED, 0, 0, &own));
        assert!(!swallows(WM_KILLFOCUS, 0, 0, &own));
    }

    #[test]
    fn own_call_marks_the_process_only_while_the_call_runs() {
        assert!(!Live.in_own_call());
        assert!(own_call(|| Live.in_own_call()));
        assert!(!Live.in_own_call());
    }

    #[test]
    fn gains_and_the_dlls_own_capture_loss_pass() {
        let passing = [
            (WM_ACTIVATE, WA_ACTIVE as usize, THEIRS),
            (WM_ACTIVATE, WA_CLICKACTIVE as usize, THEIRS),
            (WM_NCACTIVATE, 1, THEIRS),
            (WM_CAPTURECHANGED, VIRTUAL_CC_MARK, THEIRS),
            (WM_SETFOCUS, THEIRS as usize, 0),
            (WM_LBUTTONUP, 0, 0),
            (WM_NCDESTROY, 0, 0),
        ];
        for (msg, wp, lp) in passing {
            assert!(!swallows(msg, wp, lp, &BACKGROUND), "{msg:#x}");
        }
    }

    /// Answers nothing: ordinary traffic to the target must not cost a Win32 lookup.
    struct Mute;

    impl Surroundings for Mute {
        fn is_ours(&self, _: isize) -> bool {
            panic!("asked whose window it is")
        }
        fn foreground_is_ours(&self) -> bool {
            panic!("asked for the foreground")
        }
        fn in_own_call(&self) -> bool {
            panic!("asked for an own call")
        }
    }

    #[test]
    fn ordinary_messages_ask_nothing() {
        for msg in [WM_MOUSEMOVE, WM_PAINT, WM_SETFOCUS, WM_KEYDOWN, WM_TIMER] {
            assert!(!swallows(msg, 0, 0, &Mute));
        }
    }

    #[test]
    fn a_resident_worker_waits_for_the_next_client_and_unloads_once_it_may() {
        assert_eq!(next_round(Round::Served, 0, true), (Next::Unload, 0));
        assert_eq!(next_round(Round::Failed, 3, true), (Next::Unload, 0), "a pipe that never came up unloads as before");
        assert_eq!(next_round(Round::Served, 4, false), (Next::Wait(Duration::ZERO), 0), "straight back to ConnectNamedPipe");
    }

    #[test]
    fn a_failing_pipe_backs_off_so_the_worker_never_spins() {
        let mut failures = 0;
        let mut pauses = Vec::new();
        for _ in 0..12 {
            let (next, f) = next_round(Round::Failed, failures, false);
            failures = f;
            let Next::Wait(pause) = next else { panic!("unloaded while pinned") };
            pauses.push(pause.as_millis());
        }
        assert_eq!(pauses[..4], [50, 100, 200, 400]);
        assert!(pauses.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(*pauses.last().unwrap(), 5_000);
        assert_eq!(next_round(Round::Served, failures, false).1, 0, "a served client resets the backoff");
    }

    fn open_client(name: &str) -> std::fs::File {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match std::fs::OpenOptions::new().read(true).write(true).open(name) {
                Ok(f) => return f,
                Err(_) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => panic!("open {name}: {e}"),
            }
        }
    }

    fn ask(pipe: &mut std::fs::File, line: &str) -> String {
        use std::io::{Read, Write};
        pipe.write_all(format!("{line}\n").as_bytes()).unwrap();
        let mut reply = Vec::new();
        let mut byte = [0u8; 1];
        while reply.last() != Some(&b'\n') {
            pipe.read_exact(&mut byte).unwrap();
            reply.push(byte[0]);
        }
        String::from_utf8(reply).unwrap().trim().to_string()
    }

    #[test]
    fn pipe_handles_fragmented_utf8_and_multiple_commands_per_read() {
        use std::io::{BufRead, BufReader, Write};
        let name = format!(r"\\.\pipe\cua-vfocus-lines-{}", std::process::id());
        let server = {
            let name = name.clone();
            std::thread::spawn(move || serve_round(&name, serve))
        };
        let mut client = open_client(&name);
        // U+3000 is trimmed only if the multibyte sequence survives the split.
        let batch = format!("{}\u{3000}{{\"cmd\":\"ping\"}}\r\n \ninvalid\n{{\"cmd\":\"detach\"}}\n", " ".repeat(8191));
        client.write_all(&batch.as_bytes()[..8192]).unwrap();
        client.write_all(&batch.as_bytes()[8192..]).unwrap();
        let mut replies = BufReader::new(client).lines();
        for ok in [true, false, true] {
            let reply: serde_json::Value = serde_json::from_str(&replies.next().unwrap().unwrap()).unwrap();
            assert_eq!(reply["ok"], ok);
        }
        assert_eq!(server.join().unwrap(), Round::Served);
    }

    #[test]
    fn the_worker_serves_a_new_client_after_the_last_one_detached() {
        const OK: &str = r#"{"ok":true}"#;
        let name = format!(r"\\.\pipe\cua-vfocus-test-{}", std::process::id());
        let server = {
            let name = name.clone();
            std::thread::spawn(move || [serve_round(&name, serve), serve_round(&name, serve)])
        };
        let mut first = open_client(&name);
        assert_eq!(ask(&mut first, r#"{"cmd":"ping"}"#), OK);
        let bad: serde_json::Value = serde_json::from_str(&ask(&mut first, "nonsense")).unwrap();
        assert_eq!(bad["ok"], false, "bad lines get an error reply");
        assert_eq!(ask(&mut first, r#"{"cmd":"detach"}"#), OK);
        // The old client still holds its end, as a slow cua-mcp would.
        let t = std::time::Instant::now();
        let mut second = open_client(&name);
        assert!(t.elapsed() < Duration::from_secs(1), "re-attach took {:?}", t.elapsed());
        assert_eq!(ask(&mut second, r#"{"cmd":"ping"}"#), OK);
        assert_eq!(ask(&mut second, r#"{"cmd":"detach"}"#), OK);
        assert_eq!(server.join().unwrap(), [Round::Served, Round::Served]);
        drop(first);
    }

    #[test]
    fn capture_loser_follows_set_and_release_capture() {
        assert_eq!(capture_loser(0, 0xA), None, "first capture");
        assert_eq!(capture_loser(0xA, 0xA), None, "same window again");
        assert_eq!(capture_loser(0xA, 0xB), Some(0xA), "another window takes it");
        assert_eq!(capture_loser(0xA, 0), Some(0xA), "release");
        assert_eq!(capture_loser(0, 0), None, "release without capture");
    }

    #[test]
    fn every_hooked_user32_api_has_a_hook() {
        for (name, _) in &USER32_HOOKED {
            assert!(hook_addr_for(name).is_some(), "{name} has no hook");
        }
        for name in ["GetMessagePos", "SetCapture", "GetCapture", "ReleaseCapture", "GetCursorPos", "EnableWindow"] {
            assert!(USER32_HOOKED.iter().any(|(n, _)| *n == name), "{name} is not hooked");
        }
        assert_eq!(hook_addr_for("GetProcAddress"), None);
    }

    #[test]
    fn ever_patched_keeps_dll_resident() {
        assert!(can_unload(false, false, 0, true, false));
        assert!(!can_unload(true, false, 0, true, false));
        assert!(!can_unload(false, true, 0, true, false));
        assert!(!can_unload(false, false, 1, true, false));
        assert!(!can_unload(false, false, 0, false, false));
        assert!(!can_unload(false, false, 0, true, true));
    }

    #[test]
    fn partition_restored_retains_overwritten_slots_and_pins_their_modules() {
        let s1 = PatchedSlot { hmod: 0x1000, slot: 1, expected_hook: 10, orig: 100 };
        let s2 = PatchedSlot { hmod: 0x1000, slot: 2, expected_hook: 20, orig: 200 };
        let s3 = PatchedSlot { hmod: 0x2000, slot: 3, expected_hook: 30, orig: 300 };
        let (rem, mut released) = partition_restored(vec![s1, s2, s3], |s| s.slot != 2);
        released.sort_unstable();
        assert_eq!(rem.len(), 1);
        assert_eq!(rem[0].slot, 2);
        assert_eq!(released, vec![0x2000], "0x1000 still has un-restored slot 2");
    }

    #[test]
    fn raw_input_size_query_and_small_buffer_are_non_destructive() {
        let mut q = VecDeque::new();
        let mut raw = RAWINPUT::default();
        raw.header.dwSize = core::mem::size_of::<RAWINPUT>() as u32;
        q.push_back(SendRaw(raw));

        let mut sz = 0u32;
        assert_eq!(unsafe { read_raw_from_queue(&mut q, RID_HEADER, core::ptr::null_mut(), &mut sz) }, 0);
        assert_eq!(sz, core::mem::size_of::<RAWINPUTHEADER>() as u32);

        assert_eq!(unsafe { read_raw_from_queue(&mut q, RID_INPUT, core::ptr::null_mut(), &mut sz) }, 0);
        assert_eq!(sz, core::mem::size_of::<RAWINPUT>() as u32);

        let mut small = [0u8; 4];
        let mut avail = small.len() as u32;
        assert_eq!(unsafe { read_raw_from_queue(&mut q, RID_INPUT, small.as_mut_ptr().cast(), &mut avail) }, u32::MAX);
        assert_eq!(avail, core::mem::size_of::<RAWINPUT>() as u32);
        assert_eq!(q.len(), 1, "buffer too small must not pop");

        let mut hdr = RAWINPUTHEADER::default();
        let mut hdr_sz = core::mem::size_of::<RAWINPUTHEADER>() as u32;
        let got = unsafe { read_raw_from_queue(&mut q, RID_HEADER, (&mut hdr as *mut RAWINPUTHEADER).cast(), &mut hdr_sz) };
        assert_eq!(got, core::mem::size_of::<RAWINPUTHEADER>() as u32);
        assert!(q.is_empty());
    }

    #[test]
    fn own_call_is_thread_local_and_recovers_on_unwind() {
        let other = own_call(|| std::thread::spawn(|| Live.in_own_call()).join().unwrap());
        assert!(!other, "other threads must not observe this thread's own_call");
        let _ = std::panic::catch_unwind(|| own_call::<()>(|| panic!("boom")));
        assert!(!Live.in_own_call(), "Drop guard must reset OWN_CALLS on unwind");
    }

    #[test]
    fn drag_displacements_span_signed_coordinates_without_overflow() {
        for (from, to) in [(i32::MIN, i32::MAX), (i32::MAX, i32::MIN), (-1920, 1920)] {
            assert_eq!(drag_coord(from, to, 0.0), from);
            assert_eq!(drag_coord(from, to, 1.0), to);
        }
        assert_eq!(drag_coord(i32::MIN, i32::MAX, 0.5), 0);
        assert_eq!(drag_coord(i32::MAX, i32::MIN, 0.5), -1);
        assert_eq!(drag_coord(-2, -1, 0.5), -1);
    }

    #[test]
    fn text_utf16_chars_collapses_crlf_to_single_cr() {
        let cr = b'\r' as u16;
        assert_eq!(text_utf16_chars("a\r\nb"), vec![b'a' as u16, cr, b'b' as u16]);
        assert_eq!(text_utf16_chars("a\nb"), vec![b'a' as u16, cr, b'b' as u16]);
        assert_eq!(text_utf16_chars("a\rb"), vec![b'a' as u16, cr, b'b' as u16]);
        assert_eq!(text_utf16_chars("\r\n\r\n"), vec![cr, cr]);
    }

    #[test]
    fn button_vk_covers_all_mouse_buttons() {
        assert_eq!(button_vk("left"), VK_LBUTTON.0 as usize);
        assert_eq!(button_vk("right"), VK_RBUTTON.0 as usize);
        assert_eq!(button_vk("middle"), VK_MBUTTON.0 as usize);
        assert_eq!(button_vk("back"), VK_XBUTTON1.0 as usize);
        assert_eq!(button_vk("forward"), VK_XBUTTON2.0 as usize);
    }
}

//! Opt-in virtual-focus DLL (`cua_vfocus.dll`) for driving already-running unprotected Session 1
//! windows without stealing OS foreground focus or moving the physical mouse cursor.
//!
//! Pure-Rust x64 PE IAT hooking (zero code-page disassembly, atomic pointer restore on detach)
//! controlled over a per-PID, current-user-SID-only named pipe (`\\.\pipe\cua-vfocus-<pid>`).

#![cfg(target_os = "windows")]

use std::collections::VecDeque;
use std::ffi::CStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use serde::Deserialize;
use windows::Win32::Foundation::{CloseHandle, FARPROC, HANDLE, HLOCAL, HMODULE, HWND, LPARAM, LocalFree, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile};
use windows::Win32::System::Diagnostics::Debug::{IMAGE_DIRECTORY_ENTRY_IMPORT, IMAGE_NT_HEADERS64};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE};
use windows::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, FreeLibraryAndExitThread, GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT};
use windows::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, IMAGE_DOS_HEADER, IMAGE_DOS_SIGNATURE, IMAGE_IMPORT_DESCRIPTOR, IMAGE_NT_SIGNATURE};
use windows::Win32::System::Threading::{CreateThread, GetCurrentProcess, GetCurrentProcessId, OpenProcessToken, THREAD_CREATION_FLAGS};
use windows::Win32::UI::Input::{HRAWINPUT, RAW_INPUT_DATA_COMMAND_FLAGS, RAWINPUT, RAWINPUTHEADER, RID_INPUT, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_LWIN, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCSTR, PWSTR};

// ---------- Global virtual input state ----------

static SELF_MODULE: AtomicIsize = AtomicIsize::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);
static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static CURSOR_X: AtomicI32 = AtomicI32::new(0);
static CURSOR_Y: AtomicI32 = AtomicI32::new(0);
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static KEY_STATE: [AtomicU8; 256] = [const { AtomicU8::new(0) }; 256];

static ORIG_GET_FOREGROUND_WINDOW: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_ACTIVE_WINDOW: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_FOCUS: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_CURSOR_POS: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_KEY_STATE: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_ASYNC_KEY_STATE: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_RAW_INPUT_DATA: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_PROC_ADDRESS: AtomicUsize = AtomicUsize::new(0);

struct SendRaw(RAWINPUT);
unsafe impl Send for SendRaw {}

static PATCHED_SLOTS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
static RAW_QUEUE: Mutex<VecDeque<SendRaw>> = Mutex::new(VecDeque::new());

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
        if v != 0 {
            return if v & 0x80 != 0 { i16::MIN | (v as i16 & 1) } else { v as i16 & 1 };
        }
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
        if v != 0 {
            return if v & 0x80 != 0 { i16::MIN | 1 } else { 0 };
        }
    }
    let orig = ORIG_GET_ASYNC_KEY_STATE.load(Ordering::Acquire);
    if orig != 0 {
        unsafe { core::mem::transmute::<usize, FnGetKeyState>(orig)(vk) }
    } else {
        0
    }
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
        let raw_size = core::mem::size_of::<RAWINPUT>() as u32;
        if data.is_null() {
            unsafe { *size = raw_size };
            return 0;
        }
        if let Ok(mut q) = RAW_QUEUE.lock()
            && let Some(SendRaw(pkt)) = q.pop_front()
        {
            let avail = unsafe { *size };
            let copy_len = if cmd == RID_INPUT { raw_size } else { core::mem::size_of::<RAWINPUTHEADER>() as u32 };
            if avail >= copy_len {
                unsafe {
                    core::ptr::copy_nonoverlapping((&pkt as *const RAWINPUT).cast::<u8>(), data.cast::<u8>(), copy_len as usize);
                    *size = copy_len;
                }
                return copy_len;
            }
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

unsafe extern "system" fn hook_get_proc_address(hmod: HMODULE, name: PCSTR) -> FARPROC {
    let _g = InFlightGuard::enter();
    let orig = ORIG_GET_PROC_ADDRESS.load(Ordering::Acquire);
    let real = if orig != 0 {
        unsafe { core::mem::transmute::<usize, FnGetProcAddress>(orig)(hmod, name) }
    } else {
        None
    };
    if !name.is_null()
        && (name.0 as usize) > 0xFFFF
        && let Ok(s) = unsafe { CStr::from_ptr(name.0.cast()) }.to_str()
        && let Some(addr) = hook_addr_for(s)
        && let Some(real_fn) = real
    {
        let real_addr = real_fn as usize;
        if real_addr == ORIG_GET_FOREGROUND_WINDOW.load(Ordering::Relaxed)
            || real_addr == ORIG_GET_ACTIVE_WINDOW.load(Ordering::Relaxed)
            || real_addr == ORIG_GET_FOCUS.load(Ordering::Relaxed)
            || real_addr == ORIG_GET_CURSOR_POS.load(Ordering::Relaxed)
            || real_addr == ORIG_GET_KEY_STATE.load(Ordering::Relaxed)
            || real_addr == ORIG_GET_ASYNC_KEY_STATE.load(Ordering::Relaxed)
            || real_addr == ORIG_GET_RAW_INPUT_DATA.load(Ordering::Relaxed)
        {
            return unsafe { core::mem::transmute::<usize, FARPROC>(addr) };
        }
    }
    real
}

fn hook_addr_for(name: &str) -> Option<usize> {
    Some(match name {
        "GetForegroundWindow" => hook_get_foreground_window as *const () as usize,
        "GetActiveWindow" => hook_get_active_window as *const () as usize,
        "GetFocus" => hook_get_focus as *const () as usize,
        "GetCursorPos" => hook_get_cursor_pos as *const () as usize,
        "GetKeyState" => hook_get_key_state as *const () as usize,
        "GetAsyncKeyState" => hook_get_async_key_state as *const () as usize,
        "GetRawInputData" => hook_get_raw_input_data as *const () as usize,
        _ => return None,
    })
}

// ---------- x64 PE IAT hooking ----------

unsafe fn resolve_originals() {
    let load = |dll: &str, func: &str, slot: &AtomicUsize| {
        if let Ok(h) = unsafe { GetModuleHandleW(&HSTRING::from(dll)) }
            && let Some(p) = unsafe { GetProcAddress(h, PCSTR(func.as_ptr())) }
        {
            slot.store(p as usize, Ordering::Release);
        }
    };
    load("user32.dll", "GetForegroundWindow\0", &ORIG_GET_FOREGROUND_WINDOW);
    load("user32.dll", "GetActiveWindow\0", &ORIG_GET_ACTIVE_WINDOW);
    load("user32.dll", "GetFocus\0", &ORIG_GET_FOCUS);
    load("user32.dll", "GetCursorPos\0", &ORIG_GET_CURSOR_POS);
    load("user32.dll", "GetKeyState\0", &ORIG_GET_KEY_STATE);
    load("user32.dll", "GetAsyncKeyState\0", &ORIG_GET_ASYNC_KEY_STATE);
    load("user32.dll", "GetRawInputData\0", &ORIG_GET_RAW_INPUT_DATA);
    load("kernel32.dll", "GetProcAddress\0", &ORIG_GET_PROC_ADDRESS);
}

unsafe fn patch_iat_slot(slot: *mut usize, replacement: usize) -> Option<usize> {
    let mut old_prot = PAGE_PROTECTION_FLAGS(0);
    if unsafe { VirtualProtect(slot.cast(), core::mem::size_of::<usize>(), PAGE_READWRITE, &mut old_prot) }.is_err() {
        return None;
    }
    let prev = unsafe { core::ptr::read_volatile(slot) };
    if prev != replacement {
        unsafe { core::ptr::write_volatile(slot, replacement) };
    }
    let mut dummy = PAGE_PROTECTION_FLAGS(0);
    let _ = unsafe { VirtualProtect(slot.cast(), core::mem::size_of::<usize>(), old_prot, &mut dummy) };
    (prev != replacement).then_some(prev)
}

unsafe fn patch_module_iat(base: usize, patched: &mut Vec<(usize, usize)>) {
    if base == 0 {
        return;
    }
    let dos = unsafe { &*(base as *const IMAGE_DOS_HEADER) };
    if dos.e_magic != IMAGE_DOS_SIGNATURE {
        return;
    }
    let nt = unsafe { &*((base + dos.e_lfanew as usize) as *const IMAGE_NT_HEADERS64) };
    if nt.Signature != IMAGE_NT_SIGNATURE {
        return;
    }
    let dir = nt.OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT.0 as usize];
    if dir.VirtualAddress == 0 || dir.Size == 0 {
        return;
    }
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
                    let mut ilt = (base + if ilt_rva != 0 { ilt_rva } else { iat_rva } as usize) as *const usize;
                    let mut iat = (base + iat_rva as usize) as *mut usize;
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
                                    patched.push((iat as usize, prev));
                                }
                            }
                        }
                        ilt = ilt.add(1);
                        iat = iat.add(1);
                    }
                }
            }
            desc = desc.add(1);
        }
    }
}

unsafe fn install_hooks() {
    unsafe { resolve_originals() };
    let self_mod = SELF_MODULE.load(Ordering::Acquire) as usize;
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
                    unsafe { patch_module_iat(base, &mut patched) };
                }
                if unsafe { Module32NextW(snap, &mut me) }.is_err() {
                    break;
                }
            }
        }
        unsafe { let _ = CloseHandle(snap); }
    } else if let Ok(main_mod) = unsafe { GetModuleHandleW(None) } {
        unsafe { patch_module_iat(main_mod.0 as usize, &mut patched) };
    }
    if let Ok(mut g) = PATCHED_SLOTS.lock() {
        *g = patched;
    }
}

unsafe fn uninstall_hooks() {
    ENABLED.store(false, Ordering::Release);
    TARGET_HWND.store(0, Ordering::Release);
    clear_keys();
    if let Ok(mut g) = PATCHED_SLOTS.lock() {
        for (slot, orig) in g.drain(..) {
            unsafe { let _ = patch_iat_slot(slot as *mut usize, orig); }
        }
    }
    for _ in 0..100 {
        if IN_FLIGHT.load(Ordering::Acquire) == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(10));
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
    }
    if mods & 2 != 0 {
        KEY_STATE[VK_SHIFT.0 as usize].store(val, Ordering::Release);
    }
    if mods & 4 != 0 {
        KEY_STATE[VK_MENU.0 as usize].store(val, Ordering::Release);
    }
    if mods & 8 != 0 {
        KEY_STATE[VK_LWIN.0 as usize].store(val, Ordering::Release);
    }
}

fn client_to_screen(hwnd: HWND, x: i32, y: i32) -> (i32, i32) {
    let mut pt = POINT { x, y };
    unsafe { let _ = ClientToScreen(hwnd, &mut pt); }
    (pt.x, pt.y)
}

fn make_lparam(x: i32, y: i32) -> LPARAM {
    LPARAM(((y as u32 as isize & 0xFFFF) << 16) | (x as u32 as isize & 0xFFFF))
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

fn push_raw_mouse(dx: i32, dy: i32, flags: u16) {
    let mut raw = RAWINPUT::default();
    raw.header.dwType = RIM_TYPEMOUSE.0;
    raw.header.dwSize = core::mem::size_of::<RAWINPUT>() as u32;
    raw.data.mouse.lLastX = dx;
    raw.data.mouse.lLastY = dy;
    raw.data.mouse.Anonymous.Anonymous.usButtonFlags = flags;
    if let Ok(mut q) = RAW_QUEUE.lock() {
        q.push_back(SendRaw(raw));
    }
}

fn push_raw_key(vk: u16, up: bool) {
    let mut raw = RAWINPUT::default();
    raw.header.dwType = RIM_TYPEKEYBOARD.0;
    raw.header.dwSize = core::mem::size_of::<RAWINPUT>() as u32;
    raw.data.keyboard.VKey = vk;
    raw.data.keyboard.Message = if up { WM_KEYUP } else { WM_KEYDOWN };
    if let Ok(mut q) = RAW_QUEUE.lock() {
        q.push_back(SendRaw(raw));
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
            let h = HWND(hwnd as *mut core::ffi::c_void);
            let (sx, sy) = client_to_screen(h, x, y);
            TARGET_HWND.store(hwnd, Ordering::Release);
            CURSOR_X.store(sx, Ordering::Release);
            CURSOR_Y.store(sy, Ordering::Release);
            ENABLED.store(true, Ordering::Release);
            send_sync(h, WM_MOUSEMOVE, 0, make_lparam(x, y));
            (false, Ok(()))
        }
        Cmd::Click { hwnd, x, y, button, count, mods } => {
            let h = HWND(hwnd as *mut core::ffi::c_void);
            let (sx, sy) = client_to_screen(h, x, y);
            TARGET_HWND.store(hwnd, Ordering::Release);
            CURSOR_X.store(sx, Ordering::Release);
            CURSOR_Y.store(sy, Ordering::Release);
            ENABLED.store(true, Ordering::Release);
            set_mods(mods, true);
            let (down, up, mk, mk_up) = button_msgs(&button, mods);
            let mk_move = mk_up & 0xFFFF;
            let lp = make_lparam(x, y);
            send_sync(h, WM_NCACTIVATE, 1, LPARAM(0));
            send_sync(h, WM_ACTIVATE, 1, LPARAM(0));
            send_sync(h, WM_SETFOCUS, 0, LPARAM(0));
            send_sync(h, WM_MOUSEMOVE, mk_move, lp);
            for i in 0..count.max(1) {
                let d = if i == 1 && button == "left" { WM_LBUTTONDBLCLK } else { down };
                push_raw_mouse(0, 0, 1);
                send_sync(h, d, mk, lp);
                push_raw_mouse(0, 0, 2);
                send_sync(h, up, mk_up, lp);
            }
            set_mods(mods, false);
            (false, Ok(()))
        }
        Cmd::MouseState { hwnd, x, y, button, mods, down } => {
            let h = HWND(hwnd as *mut core::ffi::c_void);
            let (sx, sy) = client_to_screen(h, x, y);
            TARGET_HWND.store(hwnd, Ordering::Release);
            CURSOR_X.store(sx, Ordering::Release);
            CURSOR_Y.store(sy, Ordering::Release);
            ENABLED.store(true, Ordering::Release);
            set_mods(mods, down);
            let (dm, um, mk, mk_up) = button_msgs(&button, mods);
            let lp = make_lparam(x, y);
            send_sync(h, WM_MOUSEMOVE, if down { mk_up & 0xFFFF } else { mk & 0xFFFF }, lp);
            if down {
                send_sync(h, dm, mk, lp);
            } else {
                send_sync(h, um, mk_up, lp);
            }
            (false, Ok(()))
        }
        Cmd::Drag { hwnd, x1, y1, x2, y2, button, mods, duration_ms } => {
            let h = HWND(hwnd as *mut core::ffi::c_void);
            let (sx1, sy1) = client_to_screen(h, x1, y1);
            TARGET_HWND.store(hwnd, Ordering::Release);
            CURSOR_X.store(sx1, Ordering::Release);
            CURSOR_Y.store(sy1, Ordering::Release);
            ENABLED.store(true, Ordering::Release);
            set_mods(mods, true);
            let (down, up, mk, mk_up) = button_msgs(&button, mods);
            send_sync(h, WM_MOUSEMOVE, mk_up & 0xFFFF, make_lparam(x1, y1));
            send_sync(h, down, mk, make_lparam(x1, y1));
            let (steps, pause_ms) = match duration_ms {
                Some(ms) => {
                    let s = (ms / 12).clamp(8, 120) as i32;
                    (s, (ms / s as u64).max(4))
                }
                None => (8, 5),
            };
            for i in 1..=steps {
                let t = i as f64 / steps as f64;
                let ix = x1 + ((x2 - x1) as f64 * t).round() as i32;
                let iy = y1 + ((y2 - y1) as f64 * t).round() as i32;
                let (sx, sy) = client_to_screen(h, ix, iy);
                CURSOR_X.store(sx, Ordering::Release);
                CURSOR_Y.store(sy, Ordering::Release);
                std::thread::sleep(Duration::from_millis(pause_ms));
                send_sync(h, WM_MOUSEMOVE, mk & 0xFFFF, make_lparam(ix, iy));
            }
            send_sync(h, up, mk_up, make_lparam(x2, y2));
            set_mods(mods, false);
            (false, Ok(()))
        }
        Cmd::Wheel { hwnd, x, y, dx, dy, mods } => {
            let h = HWND(hwnd as *mut core::ffi::c_void);
            let (sx, sy) = client_to_screen(h, x, y);
            TARGET_HWND.store(hwnd, Ordering::Release);
            CURSOR_X.store(sx, Ordering::Release);
            CURSOR_Y.store(sy, Ordering::Release);
            ENABLED.store(true, Ordering::Release);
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
            let h = HWND(hwnd as *mut core::ffi::c_void);
            TARGET_HWND.store(hwnd, Ordering::Release);
            ENABLED.store(true, Ordering::Release);
            send_sync(h, WM_NCACTIVATE, 1, LPARAM(0));
            send_sync(h, WM_ACTIVATE, 1, LPARAM(0));
            send_sync(h, WM_SETFOCUS, 0, LPARAM(0));
            for u in text.encode_utf16() {
                let ch = if u == b'\n' as u16 { b'\r' as u16 } else { u };
                send_sync(h, WM_CHAR, ch as usize, LPARAM(1));
            }
            (false, Ok(()))
        }
        Cmd::Key { hwnd, vk, mods, text, extended } => {
            let h = HWND(hwnd as *mut core::ffi::c_void);
            TARGET_HWND.store(hwnd, Ordering::Release);
            ENABLED.store(true, Ordering::Release);
            set_mods(mods, true);
            if (vk as usize) < 256 {
                KEY_STATE[vk as usize].store(0x80, Ordering::Release);
            }
            send_sync(h, WM_NCACTIVATE, 1, LPARAM(0));
            send_sync(h, WM_ACTIVATE, 1, LPARAM(0));
            send_sync(h, WM_SETFOCUS, 0, LPARAM(0));
            push_raw_key(vk, false);
            send_sync(h, WM_KEYDOWN, vk as usize, key_lparam(extended, false));
            if let Some(t) = text {
                for u in t.encode_utf16() {
                    send_sync(h, WM_CHAR, u as usize, LPARAM(1));
                }
            }
            push_raw_key(vk, true);
            send_sync(h, WM_KEYUP, vk as usize, key_lparam(extended, true));
            if (vk as usize) < 256 {
                KEY_STATE[vk as usize].store(0, Ordering::Release);
            }
            set_mods(mods, false);
            (false, Ok(()))
        }
        Cmd::KeyState { hwnd, vk, mods, down, text, extended } => {
            let h = HWND(hwnd as *mut core::ffi::c_void);
            TARGET_HWND.store(hwnd, Ordering::Release);
            ENABLED.store(true, Ordering::Release);
            if down {
                set_mods(mods, true);
                if (vk as usize) < 256 {
                    KEY_STATE[vk as usize].store(0x80, Ordering::Release);
                }
                send_sync(h, WM_NCACTIVATE, 1, LPARAM(0));
                send_sync(h, WM_ACTIVATE, 1, LPARAM(0));
                send_sync(h, WM_SETFOCUS, 0, LPARAM(0));
                push_raw_key(vk, false);
                send_sync(h, WM_KEYDOWN, vk as usize, key_lparam(extended, false));
                if let Some(t) = text {
                    for u in t.encode_utf16() {
                        send_sync(h, WM_CHAR, u as usize, LPARAM(1));
                    }
                }
            } else {
                push_raw_key(vk, true);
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
    let mut written = 0u32;
    unsafe { WriteFile(pipe, Some(&data), Some(&mut written), None).is_ok() }
}

unsafe extern "system" fn worker(_: *mut core::ffi::c_void) -> u32 {
    let _ = std::panic::catch_unwind(|| {
        unsafe { install_hooks() };
        let pid = unsafe { GetCurrentProcessId() };
        let pipe_name = format!(r"\\.\pipe\cua-vfocus-{pid}");
        if let Some(pipe) = create_user_pipe(&pipe_name) {
            let connected = unsafe { ConnectNamedPipe(pipe, None) };
            let ok_conn = connected.is_ok()
                || connected.err().is_some_and(|e| e.code() == windows::Win32::Foundation::ERROR_PIPE_CONNECTED.to_hresult());
            if ok_conn {
                let mut acc = Vec::new();
                let mut chunk = [0u8; 4096];
                'outer: loop {
                    let mut n = 0u32;
                    if unsafe { ReadFile(pipe, Some(&mut chunk), Some(&mut n), None) }.is_err() || n == 0 {
                        break;
                    }
                    acc.extend_from_slice(&chunk[..n as usize]);
                    while let Some(pos) = acc.iter().position(|&b| b == b'\n') {
                        let line = String::from_utf8_lossy(&acc[..pos]).trim().to_string();
                        acc.drain(..=pos);
                        if line.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<Cmd>(&line) {
                            Ok(cmd) => {
                                let (should_detach, res) = handle_cmd(cmd);
                                let resp = match res {
                                    Ok(()) => r#"{"ok":true}"#.to_string(),
                                    Err(e) => serde_json::json!({"ok": false, "error": e}).to_string(),
                                };
                                let _ = write_line(pipe, &resp);
                                if should_detach {
                                    break 'outer;
                                }
                            }
                            Err(e) => {
                                let _ = write_line(pipe, &serde_json::json!({"ok": false, "error": e.to_string()}).to_string());
                            }
                        }
                    }
                }
                unsafe { let _ = DisconnectNamedPipe(pipe); }
            }
            unsafe { let _ = CloseHandle(pipe); }
        }
        unsafe { uninstall_hooks() };
    });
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

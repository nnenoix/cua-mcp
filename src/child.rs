//! The child session: a loopback Remote Desktop session of the same user that the user never sees.
//! The master hosts the Remote Desktop ActiveX control (MsRdpClient10, through AtlAxWin from the
//! system atl.dll) in a parked window that is never activated, and connects it with
//! ConnectToChildSession. Once child sessions are enabled (one UAC prompt, `cua-mcp child enable`)
//! it signs in with Windows' cached sign-in, or, after a Windows Hello or smart card sign-in, with the
//! password the user saved once (`cua-mcp child login`, kept by Windows Credential Manager). The
//! user's startup apps are kept out of it and its session agent is started through Task Scheduler
//! (see child_logon). The clipboard, printers, drives and sound stay apart from the user's session.

use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, DISPATCH_FLAGS, DISPATCH_METHOD, DISPATCH_PROPERTYGET, DISPATCH_PROPERTYPUT, DISPPARAMS,
    IDispatch,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Ole::DISPID_PROPERTYPUT;
use windows::Win32::System::RemoteDesktop::{WTSEnableChildSessions, WTSGetChildSessionId, WTSIsChildSessionsEnabled};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, s, w};

use crate::master::Instance;

/// Serializes child session bring-up against idle/explicit logoff so a launch never grabs a
/// dying child session link.
pub static LIFECYCLE: Mutex<()> = Mutex::new(());

/// MsRdpClient10NotSafeForScripting.
const CLSID_RDP: &str = "{A0C63C30-F08D-4AB4-907C-34905D770C7D}";

#[windows::core::interface("302D8188-0052-4807-806A-362B628F9AC5")]
unsafe trait IMsRdpExtendedSettings: IUnknown {
    fn put_property(&self, name: *const u16, value: *const VARIANT) -> HRESULT;
    fn get_property(&self, name: *const u16, value: *mut VARIANT) -> HRESULT;
}

/// Only its first method is used: the vtable order is the SDK's.
#[windows::core::interface("C1E6743A-41C1-4A74-832A-0DD06C1C7A0E")]
unsafe trait IMsTscNonScriptable: IUnknown {
    fn put_clear_text_password(&self, password: *const u16) -> HRESULT;
}

pub fn enabled() -> bool {
    let mut on = BOOL(0);
    unsafe { WTSIsChildSessionsEnabled(&mut on) }.as_bool() && on.as_bool()
}

/// Id of the user's child session while one exists.
pub fn session_id() -> Option<u32> {
    let mut id = 0u32;
    (unsafe { WTSGetChildSessionId(&mut id) }.as_bool() && id != 0 && id != u32::MAX).then_some(id)
}

/// The account signed in to a session; None while it shows the sign-in screen.
pub fn signed_in_user(session: u32) -> Option<String> {
    use windows::Win32::System::RemoteDesktop::{WTS_CURRENT_SERVER_HANDLE, WTSFreeMemory, WTSQuerySessionInformationW, WTSUserName};
    let mut buf = windows::core::PWSTR::null();
    let mut len = 0u32;
    unsafe { WTSQuerySessionInformationW(Some(WTS_CURRENT_SERVER_HANDLE), session, WTSUserName, &mut buf, &mut len) }.ok()?;
    let name = unsafe { buf.to_string() }.unwrap_or_default();
    unsafe { WTSFreeMemory(buf.0 as *mut core::ffi::c_void) };
    (!name.is_empty()).then_some(name)
}

/// The session is connected and unlocked: what is sent there reaches its desktop, not the lock screen.
pub fn session_ready(session: u32) -> bool {
    use windows::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_SESSIONSTATE_UNLOCK, WTSActive, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
    };
    let mut buf = windows::core::PWSTR::null();
    let mut len = 0u32;
    if unsafe { WTSQuerySessionInformationW(Some(WTS_CURRENT_SERVER_HANDLE), session, WTSSessionInfoEx, &mut buf, &mut len) }.is_err() {
        return false;
    }
    let ready = (len as usize) >= std::mem::size_of::<WTSINFOEXW>() && {
        let info = unsafe { &*(buf.0 as *const WTSINFOEXW) };
        let l1 = unsafe { info.Data.WTSInfoExLevel1 };
        info.Level == 1 && l1.SessionState == WTSActive && l1.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32
    };
    unsafe { WTSFreeMemory(buf.0 as *mut core::ffi::c_void) };
    ready
}

/// Move the connection's window off the screen; the connection stays as it is.
pub fn park_host() {
    if let Some(h) = HOST.lock().unwrap().as_ref() {
        let hwnd = HWND(h.hwnd.load(Ordering::SeqCst) as *mut core::ffi::c_void);
        unsafe {
            let _ = SetWindowPos(hwnd, None, crate::win::PARK_X, crate::win::PARK_Y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

/// Processes of this executable running in a session.
pub fn agents_in(session: u32) -> Vec<u32> {
    let me = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
    crate::win::running_processes()
        .into_iter()
        .filter(|(pid, name)| name.eq_ignore_ascii_case(&me) && crate::win::session_of(*pid) == Some(session))
        .map(|(pid, _)| pid)
        .collect()
}

/// Must run elevated: `cua-mcp child enable-elevated`.
pub fn enable_here() -> Result<(), String> {
    if unsafe { WTSEnableChildSessions(true) }.as_bool() {
        Ok(())
    } else {
        Err(format!("WTSEnableChildSessions: {}", windows::core::Error::from_thread()))
    }
}

/// Enable child sessions through one UAC prompt.
pub fn enable_with_uac() -> Result<(), String> {
    use windows::Win32::System::Threading::WaitForSingleObject;
    use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    if enabled() {
        return Ok(());
    }
    let exe = HSTRING::from(std::env::current_exe().map_err(|e| e.to_string())?.as_os_str());
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: w!("child enable-elevated"),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut sei) }.map_err(|e| format!("administrator rights were not granted: {e}"))?;
    if !sei.hProcess.is_invalid() {
        unsafe {
            WaitForSingleObject(sei.hProcess, 120_000);
            let _ = CloseHandle(sei.hProcess);
        }
    }
    if enabled() { Ok(()) } else { Err("child sessions are still disabled".into()) }
}

const TS_POLICY_KEY: &str = r"SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuPolicy {
    pub enumerate_hw_before_sw: Option<u32>,
    pub enable_wddm_driver: Option<u32>,
}

impl GpuPolicy {
    pub fn hardware_enabled(self) -> bool {
        self.enumerate_hw_before_sw == Some(1) && self.enable_wddm_driver.unwrap_or(1) == 1
    }
}

fn reg_read_dword(key_path: &str, name: &str) -> Option<u32> {
    use windows::Win32::System::Registry::{HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, RRF_RT_REG_DWORD, RegCloseKey, RegGetValueW, RegOpenKeyExW};
    unsafe {
        let mut h = HKEY::default();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(key_path), Some(0), KEY_READ, &mut h).is_err() {
            return None;
        }
        let mut val = 0u32;
        let mut sz = std::mem::size_of::<u32>() as u32;
        let mut ty = REG_DWORD;
        let ok = RegGetValueW(
            h,
            PCWSTR::null(),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            Some(&mut ty),
            Some((&mut val as *mut u32).cast()),
            Some(&mut sz),
        )
        .is_ok();
        let _ = RegCloseKey(h);
        ok.then_some(val)
    }
}

/// Read-only inspection of Windows RDP hardware graphics policy for child sessions.
pub fn gpu_policy() -> GpuPolicy {
    GpuPolicy {
        enumerate_hw_before_sw: reg_read_dword(TS_POLICY_KEY, "bEnumerateHWBeforeSW"),
        enable_wddm_driver: reg_read_dword(TS_POLICY_KEY, "fEnableWddmDriver"),
    }
}

/// Must run elevated: `cua-mcp child gpu-enable-elevated`.
pub fn enable_gpu_here() -> Result<(), String> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, RegCloseKey, RegCreateKeyExW, RegSetValueExW,
    };
    unsafe {
        let mut h = HKEY::default();
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(TS_POLICY_KEY),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut h,
            None,
        )
        .ok()
        .map_err(|e| format!("open Terminal Services policy key: {e}"))?;
        let one = 1u32.to_le_bytes();
        let r1 = RegSetValueExW(h, w!("bEnumerateHWBeforeSW"), Some(0), REG_DWORD, Some(&one)).ok();
        let r2 = RegSetValueExW(h, w!("fEnableWddmDriver"), Some(0), REG_DWORD, Some(&one)).ok();
        let _ = RegCloseKey(h);
        r1.map_err(|e| format!("set bEnumerateHWBeforeSW: {e}"))?;
        r2.map_err(|e| format!("set fEnableWddmDriver: {e}"))?;
    }
    Ok(())
}

/// Enable hardware GPU acceleration policy for child sessions via one UAC prompt.
pub fn enable_gpu_with_uac() -> Result<(), String> {
    use windows::Win32::System::Threading::WaitForSingleObject;
    use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    if gpu_policy().hardware_enabled() {
        return Ok(());
    }
    let exe = HSTRING::from(std::env::current_exe().map_err(|e| e.to_string())?.as_os_str());
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: w!("child gpu-enable-elevated"),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut sei) }.map_err(|e| format!("administrator rights were not granted: {e}"))?;
    if !sei.hProcess.is_invalid() {
        unsafe {
            WaitForSingleObject(sei.hProcess, 120_000);
            let _ = CloseHandle(sei.hProcess);
        }
    }
    if gpu_policy().hardware_enabled() {
        Ok(())
    } else {
        Err("RDP hardware graphics policy was not applied".into())
    }
}

/// Until someone has signed in to the child session and it is unlocked (it first shows the sign-in
/// or the lock screen): its id and the account.
pub fn wait_signed_in(timeout: Duration) -> Result<(u32, String), String> {
    let t = Instant::now();
    loop {
        if let Some(s) = session_id()
            && let Some(user) = signed_in_user(s)
            && session_ready(s)
        {
            return Ok((s, user));
        }
        if !connected() {
            return Err("the child session connection closed before anyone signed in".into());
        }
        if t.elapsed() >= timeout {
            return Err(format!("nobody signed in to the child session in {} s", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Agents of this executable serving `inst` in a session (another instance's agent may run there too).
pub fn agents_of(inst: &Instance, session: u32) -> Vec<u32> {
    agents_in(session)
        .into_iter()
        .filter(|p| crate::win::command_line(*p).is_some_and(|c| crate::win::names_instance(&c, &inst.name)))
        .collect()
}

/// Start this instance's agent in `session` unless one runs there.
pub fn ensure_agent_in(session: u32, inst: &Instance) -> Result<(), String> {
    if !agents_of(inst, session).is_empty() {
        return Ok(());
    }
    // Task Scheduler starts nothing in a session whose sign-in is still under way: wait for its
    // shell, then for Explorer's `DesktopSwitchCompleted` so UWP / WinUI 3 / MSIX apps launched
    // immediately after sign-in have a live shell host.
    let t = Instant::now();
    while !shell_in(session) && t.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let ready = Instant::now();
    while !crate::child_logon::desktop_ready(session) && ready.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(100));
    }
    for _ in 0..2 {
        crate::child_logon::start_agent(session, inst)?;
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(15) {
            if !agents_of(inst, session).is_empty() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Err(format!("the session agent did not start in child session {session}"))
}

/// Explorer runs in the session: its sign-in is through.
fn shell_in(session: u32) -> bool {
    crate::win::running_processes().into_iter().any(|(pid, name)| name.eq_ignore_ascii_case("explorer.exe") && crate::win::session_of(pid) == Some(session))
}

/// Log the child session off (via its agent when connected, falling back to `WTSLogoffSession` and
/// a one-shot `session-logoff` Task Scheduler helper when orphaned) and wait until Windows has
/// removed it: a session still logging off would pass for a ready one. Whether it is gone.
pub fn log_off(timeout: Duration) -> bool {
    use windows::Win32::System::RemoteDesktop::{WTS_CURRENT_SERVER_HANDLE, WTSLogoffSession};
    let Some(s) = session_id() else { return true };
    if s == crate::win::current_session() {
        return false;
    }
    let t = Instant::now();
    let wait_gone = |cap: Duration| -> bool {
        let step_t = Instant::now();
        while session_id() == Some(s) {
            if step_t.elapsed() >= cap || t.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    };
    if crate::agent::shutdown() && wait_gone(Duration::from_secs(4)) {
        crate::log!("child session {s}: logged off via agent in {} ms", t.elapsed().as_millis());
        return true;
    }
    if session_id() == Some(s) {
        let wts_ok = unsafe { WTSLogoffSession(Some(WTS_CURRENT_SERVER_HANDLE), s, false) }.is_ok();
        if wts_ok && wait_gone(Duration::from_millis(500)) {
            crate::log!("child session {s}: logged off via WTS in {} ms", t.elapsed().as_millis());
            return true;
        }
    }
    if session_id() == Some(s)
        && let Err(e) = crate::child_logon::start_logoff(s)
    {
        crate::log!("child session {s}: fallback logoff task failed: {e}");
    }
    if wait_gone(timeout) {
        crate::log!("child session {s}: logged off in {} ms", t.elapsed().as_millis());
        true
    } else {
        crate::log!("child session {s}: still present after {} ms logoff wait", t.elapsed().as_millis());
        false
    }
}

/// Connect, sign in and start the agent. The session id and account.
pub fn sign_in(opts: Options, login: Option<crate::saved_login::Login>, inst: &Instance, timeout: Duration) -> Result<(u32, String), String> {
    connect(opts, login, timeout).and_then(|()| wait_signed_in(timeout)).and_then(|(s, user)| ensure_agent_in(s, inst).map(|()| (s, user)))
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub width: u32,
    pub height: u32,
    /// Desktop scale of the child session in percent (100, 125, 150 ...).
    pub scale: u32,
    /// Load the control and apply the settings, but do not connect (a check of this PC).
    pub dry: bool,
    /// `cua-mcp child login`: a normal window on screen, and the password prompt is the user's.
    pub visible: bool,
}

impl Options {
    pub fn from_env() -> Options {
        let (width, height) = std::env::var("CUA_CHILD_SIZE")
            .ok()
            .and_then(|v| v.split_once('x').and_then(|(w, h)| Some((w.trim().parse().ok()?, h.trim().parse().ok()?))))
            .unwrap_or((1600, 900));
        let scale = std::env::var("CUA_CHILD_SCALE").ok().and_then(|v| v.parse().ok()).unwrap_or(100);
        Options { width, height, scale, dry: false, visible: false }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum State {
    Connecting,
    Connected,
    Failed(String),
}

struct Host {
    state: Mutex<State>,
    changed: Condvar,
    hwnd: AtomicIsize,
}

impl Host {
    fn set(&self, s: State) {
        *self.state.lock().unwrap() = s;
        self.changed.notify_all();
    }
}

static HOST: Mutex<Option<Arc<Host>>> = Mutex::new(None);

/// Connect and sign in the child session and start its agent there.
pub fn bring_up(inst: &Instance, timeout: Duration) -> Result<(), String> {
    if !enabled() {
        return Err(
            "child sessions are off on this PC; run `cua-mcp child enable` once (it asks for administrator rights), then try again"
                .into(),
        );
    }
    // Kept connected and unlocked by someone else (`cua-mcp child login --hold`): use it as it is.
    // A connection of ours would take it over, and without the user's cached sign-in Windows would
    // show it the lock screen.
    if let Some(s) = session_id().filter(|s| session_ready(*s)) {
        crate::log!("child session {s}: already connected and unlocked, used as it is");
        return ensure_agent_in(s, inst);
    }
    sign_in(Options::from_env(), crate::saved_login::load(), inst, timeout).map(|_| ())
}

/// Connect the control, with `login` if given. A child session this creates skips the user's
/// startup apps.
pub fn connect(opts: Options, login: Option<crate::saved_login::Login>, timeout: Duration) -> Result<(), String> {
    let host = {
        let mut g = HOST.lock().unwrap();
        match g.as_ref().filter(|h| !matches!(*h.state.lock().unwrap(), State::Failed(_))) {
            Some(h) => h.clone(),
            None => {
                if session_id().is_none() && !opts.dry {
                    let since = crate::win::now_filetime();
                    let _ = crate::child_logon::skip_startup(since, timeout);
                    crate::logon_tasks::guard(since, timeout);
                }
                let h = Arc::new(Host { state: Mutex::new(State::Connecting), changed: Condvar::new(), hwnd: AtomicIsize::new(0) });
                let t = h.clone();
                std::thread::Builder::new()
                    .name("child-host".into())
                    .spawn(move || {
                        if let Err(e) = run_host(&t, opts, login) {
                            crate::log!("child session host: {e}");
                            t.set(State::Failed(e));
                        }
                    })
                    .map_err(|e| e.to_string())?;
                *g = Some(h.clone());
                h
            }
        }
    };
    let deadline = Instant::now() + timeout;
    let mut st = host.state.lock().unwrap();
    while *st == State::Connecting {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(format!("the child session did not connect in {} s", timeout.as_secs()));
        }
        st = host.changed.wait_timeout(st, left).unwrap().0;
    }
    match &*st {
        State::Connected => Ok(()),
        State::Failed(e) => Err(e.clone()),
        State::Connecting => unreachable!(),
    }
}

/// Close the Remote Desktop connection; the child session stays logged on, disconnected.
pub fn disconnect() {
    if let Some(h) = HOST.lock().unwrap().take() {
        let hwnd = h.hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub fn connected() -> bool {
    HOST.lock().unwrap().as_ref().is_some_and(|h| *h.state.lock().unwrap() == State::Connected)
}

// ---------- late-bound calls on the control ----------

fn dispid(d: &IDispatch, name: &str) -> Result<i32, String> {
    let n = HSTRING::from(name);
    let names = [PCWSTR(n.as_ptr())];
    let mut id = 0i32;
    unsafe { d.GetIDsOfNames(&GUID::zeroed(), names.as_ptr(), 1, 0, &mut id) }.map_err(|e| format!("{name}: {e}"))?;
    Ok(id)
}

fn invoke(d: &IDispatch, name: &str, flags: DISPATCH_FLAGS, arg: Option<VARIANT>) -> Result<VARIANT, String> {
    let id = dispid(d, name)?;
    let mut args: Vec<VARIANT> = arg.into_iter().collect();
    let mut named = DISPID_PROPERTYPUT;
    let put = flags == DISPATCH_PROPERTYPUT;
    let params = DISPPARAMS {
        rgvarg: if args.is_empty() { std::ptr::null_mut() } else { args.as_mut_ptr() },
        rgdispidNamedArgs: if put { &mut named } else { std::ptr::null_mut() },
        cArgs: args.len() as u32,
        cNamedArgs: u32::from(put),
    };
    let mut out = VARIANT::default();
    unsafe { d.Invoke(id, &GUID::zeroed(), 0, flags, &params, Some(&mut out), None, None) }.map_err(|e| format!("{name}: {e}"))?;
    Ok(out)
}

fn put(d: &IDispatch, name: &str, v: impl Into<VARIANT>) -> Result<(), String> {
    invoke(d, name, DISPATCH_PROPERTYPUT, Some(v.into())).map(|_| ())
}

fn get(d: &IDispatch, name: &str) -> Result<VARIANT, String> {
    invoke(d, name, DISPATCH_PROPERTYGET, None)
}

fn call(d: &IDispatch, name: &str) -> Result<VARIANT, String> {
    invoke(d, name, DISPATCH_METHOD, None)
}

/// The newest settings object the control offers among `names`.
fn settings(d: &IDispatch, names: &[&str]) -> Option<IDispatch> {
    names.iter().find_map(|n| get(d, n).ok().and_then(|v| IDispatch::try_from(&v).ok()))
}

fn ext_put(ext: &IMsRdpExtendedSettings, name: &str, v: VARIANT) -> Result<(), String> {
    let b = windows::core::BSTR::from(name);
    unsafe { ext.put_property(b.as_ptr(), &v) }.ok().map_err(|e| format!("{name}: {e}"))
}

// ---------- the host window ----------

struct Live {
    rdp: IDispatch,
    host: Arc<Host>,
    started: Instant,
    /// FILETIME of Connect, to tell our credential prompt from older ones.
    started_ft: u64,
    visible: bool,
    /// The connection carried the saved password.
    with_login: bool,
    was_connected: bool,
}

/// A Windows credential prompt (CredentialUIBroker) that appeared after `since`: the child
/// session wants the account password instead of logging on by itself.
fn credential_prompt_since(since: u64) -> bool {
    crate::win::running_processes()
        .into_iter()
        .filter(|(_, n)| n == "credentialuibroker.exe")
        .any(|(pid, _)| crate::win::process_started(pid).is_some_and(|t| t >= since))
}

/// Diagnostics: what the credential prompt says (UI Automation text, on an MTA thread).
fn log_prompt_text() {
    let t = std::thread::spawn(|| {
        let Ok(d) = crate::desktop::DesktopDriver::new() else { return };
        for (pid, _) in crate::win::running_processes().into_iter().filter(|(_, n)| n == "credentialuibroker.exe") {
            for h in crate::win::windows_of(pid) {
                use crate::engine::Driver;
                let text = d.text(&crate::win::handle_of(h)).unwrap_or_default();
                crate::log!("child session: prompt window '{}': {}", crate::win::title(h), text.replace('\n', " | "));
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !t.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

const NO_SSO: &str = concat!(
    "Windows asked for the account password to sign in to the child session, so cua-mcp cancelled the prompt. ",
    "Run `cua-mcp child login` once and type your Windows password into the Windows window: Windows keeps it ",
    "for cua-mcp, and the child session signs in by itself from then on"
);

const BAD_LOGIN: &str = concat!(
    "Windows did not take the saved password for the child session (was the Windows password changed?), so cua-mcp ",
    "cancelled its prompt. Run `cua-mcp child login` again and type the current password once"
);

thread_local! {
    static LIVE: RefCell<Option<Live>> = const { RefCell::new(None) };
}

fn run_host(host: &Arc<Host>, o: Options, login: Option<crate::saved_login::Login>) -> Result<(), String> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok().map_err(|e| format!("COM: {e}"))?;
    let atl = unsafe { LoadLibraryW(w!("atl.dll")) }.map_err(|e| format!("atl.dll: {e}"))?;
    let init = unsafe { GetProcAddress(atl, s!("AtlAxWinInit")) }.ok_or("atl.dll has no AtlAxWinInit")?;
    let get_control = unsafe { GetProcAddress(atl, s!("AtlAxGetControl")) }.ok_or("atl.dll has no AtlAxGetControl")?;
    let init: extern "system" fn() -> BOOL = unsafe { std::mem::transmute(init) };
    let get_control: extern "system" fn(HWND, *mut *mut core::ffi::c_void) -> HRESULT = unsafe { std::mem::transmute(get_control) };
    if !init().as_bool() {
        return Err("AtlAxWinInit failed".into());
    }
    let inst = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
    let class = w!("CuaChildSessionHost");
    let wc = WNDCLASSW { lpfnWndProc: Some(host_proc), hInstance: inst.into(), lpszClassName: class, ..Default::default() };
    unsafe { RegisterClassW(&wc) };
    let (w, h) = (o.width as i32, o.height as i32);
    let parent = unsafe {
        if o.visible {
            let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            let (ww, wh) = (w.min(sw * 3 / 4), h.min(sh * 3 / 4));
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("cua-mcp: sign in to the child session"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                (sw - ww) / 2,
                (sh - wh) / 2,
                ww,
                wh,
                None,
                None,
                Some(inst.into()),
                None,
            )
        } else {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!("cua-mcp child session"),
                WS_POPUP | WS_CLIPCHILDREN,
                crate::win::PARK_X,
                crate::win::PARK_Y,
                w,
                h,
                None,
                None,
                Some(inst.into()),
                None,
            )
        }
    }
    .map_err(|e| format!("host window: {e}"))?;
    host.hwnd.store(parent.0 as isize, Ordering::SeqCst);
    unsafe {
        let _ = ShowWindow(parent, if o.visible { SW_SHOWNORMAL } else { SW_SHOWNOACTIVATE });
    }
    let ax = unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), w!("AtlAxWin"), &HSTRING::from(CLSID_RDP), WS_CHILD | WS_VISIBLE, 0, 0, w, h, Some(parent), None, Some(inst.into()), None) }
        .map_err(|e| format!("Remote Desktop control: {e}"))?;
    let mut raw = std::ptr::null_mut();
    get_control(ax, &mut raw).ok().map_err(|e| format!("Remote Desktop control: {e}"))?;
    if raw.is_null() {
        return Err("the Remote Desktop control did not load".into());
    }
    let unk = unsafe { IUnknown::from_raw(raw) };
    let rdp: IDispatch = unk.cast().map_err(|e| format!("control dispatch: {e}"))?;
    put(&rdp, "Server", "localhost")?;
    put(&rdp, "DesktopWidth", w)?;
    put(&rdp, "DesktopHeight", h)?;
    let _ = put(&rdp, "ColorDepth", 32i32);
    let adv = settings(&rdp, &["AdvancedSettings9", "AdvancedSettings8", "AdvancedSettings7", "AdvancedSettings6"]).ok_or("no advanced settings on the control")?;
    let mut refused: Vec<String> = Vec::new();
    for (name, v) in [
        // Required: without CredSSP the control refuses ConnectToChildSession (DISP_E_EXCEPTION).
        ("EnableCredSspSupport", VARIANT::from(true)),
        ("RedirectClipboard", VARIANT::from(false)),
        ("RedirectPrinters", VARIANT::from(false)),
        ("RedirectDrives", VARIANT::from(false)),
        ("RedirectSmartCards", VARIANT::from(false)),
        ("RedirectPorts", VARIANT::from(false)),
        ("RedirectDevices", VARIANT::from(false)),
        ("RedirectPOSDevices", VARIANT::from(false)),
        ("AuthenticationLevel", VARIANT::from(0i32)),
        ("EnableAutoReconnect", VARIANT::from(false)),
        ("GrabFocusOnConnect", VARIANT::from(false)),
    ] {
        if let Err(e) = put(&adv, name, v) {
            crate::log!("child session: advanced setting {e}");
            refused.push(e);
        }
    }
    match settings(&rdp, &["SecuredSettings3", "SecuredSettings2"]) {
        Some(sec) => {
            for (name, v) in [("KeyboardHookMode", 0i32), ("AudioRedirectionMode", 2i32)] {
                if let Err(e) = put(&sec, name, v) {
                    crate::log!("child session: secured setting {e}");
                    refused.push(e);
                }
            }
        }
        None => refused.push("no secured settings".into()),
    }
    if let Some(login) = &login {
        put(&rdp, "UserName", login.user.as_str())?;
        if !login.domain.is_empty() {
            put(&rdp, "Domain", login.domain.as_str())?;
        }
        let pw: IMsTscNonScriptable = unk.cast().map_err(|e| format!("password settings: {e}"))?;
        let b = windows::core::BSTR::from_wide(login.password.wide());
        let r = unsafe { pw.put_clear_text_password(b.as_ptr()) };
        unsafe { std::ptr::write_bytes(b.as_ptr() as *mut u16, 0, b.len()) };
        r.ok().map_err(|e| format!("password: {e}"))?;
    }
    let ext: IMsRdpExtendedSettings = unk.cast().map_err(|e| format!("extended settings: {e}"))?;
    ext_put(&ext, "ConnectToChildSession", VARIANT::from(true))?;
    if o.scale != 100 {
        ext_put(&ext, "DesktopScaleFactor", VARIANT::from(o.scale))?;
        ext_put(&ext, "DeviceScaleFactor", VARIANT::from(100u32))?;
    }
    if o.dry {
        unsafe {
            let _ = DestroyWindow(parent);
        }
        return Err(format!(
            "dry run: the Remote Desktop control loaded and took its settings{}",
            if refused.is_empty() { String::new() } else { format!(" except: {}", refused.join("; ")) }
        ));
    }
    let started_ft = crate::win::now_filetime();
    call(&rdp, "Connect")?;
    crate::log!("child session: connecting ({}x{} at {}%)", o.width, o.height, o.scale);
    let with_login = login.is_some();
    drop(login);
    LIVE.with(|l| *l.borrow_mut() = Some(Live { rdp, host: host.clone(), started: Instant::now(), started_ft, visible: o.visible, with_login, was_connected: false }));
    unsafe {
        SetTimer(Some(parent), 1, 250, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    LIVE.with(|l| l.borrow_mut().take());
    Ok(())
}

/// Follow the control's connection state (0 disconnected, 1 connected, 2 connecting).
fn poll(hwnd: HWND) {
    let failed = LIVE.with(|l| {
        let mut g = l.borrow_mut();
        let live = g.as_mut()?;
        let state = get(&live.rdp, "Connected").ok().and_then(|v| i16::try_from(&v).ok()).unwrap_or(0);
        if std::env::var_os("CUA_CHILD_TRACE").is_some() && live.started.elapsed().as_millis() % 5000 < 250 {
            let windows: Vec<String> = crate::win::windows_of(std::process::id())
                .into_iter()
                .map(|w| format!("{:?} '{}' {:?}", crate::win::class(w), crate::win::title(w), crate::win::frame_bounds(w).map(|r| (r.left, r.top, r.right, r.bottom))))
                .collect();
            crate::log!("child session: state {state} after {} ms; windows: {}", live.started.elapsed().as_millis(), windows.join(" | "));
        }
        // Unattended: never leave a password prompt waiting on the user's screen.
        if state == 2 && !live.visible && live.started.elapsed() > Duration::from_millis(1500) && live.started.elapsed().as_millis() % 1000 < 250 && credential_prompt_since(live.started_ft) {
            if std::env::var_os("CUA_CHILD_TRACE").is_some() {
                log_prompt_text();
            }
            let why = if live.with_login { BAD_LOGIN } else { NO_SSO };
            crate::log!("child session: {why}");
            let _ = call(&live.rdp, "Disconnect");
            live.host.set(State::Failed(why.into()));
            return Some(why.to_string());
        }
        match state {
            1 if !live.was_connected => {
                live.was_connected = true;
                crate::log!("child session: connected as session {:?}", session_id());
                live.host.set(State::Connected);
                None
            }
            0 if live.was_connected || live.started.elapsed() > Duration::from_secs(3) => {
                let reason = get(&live.rdp, "ExtendedDisconnectReason").ok().and_then(|v| i32::try_from(&v).ok()).unwrap_or(-1);
                let disc = get(&live.rdp, "DisconnectReason").ok().and_then(|v| i32::try_from(&v).ok()).unwrap_or(0);
                let msg = if live.was_connected {
                    format!("the child session disconnected (reason {disc}, extended {reason})")
                } else if disc == 3335 {
                    "the child session refused the connection (RDP reason 3335: account locked out or TLS/CredSSP handshake failed)".into()
                } else {
                    format!("the child session refused the connection (reason {disc}, extended {reason})")
                };
                crate::log!("child session: {msg}");
                live.host.set(State::Failed(msg.clone()));
                Some(msg)
            }
            _ => None,
        }
    });
    if failed.is_some() {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            poll(hwnd);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE if LIVE.with(|l| l.borrow().as_ref().is_none_or(|v| !v.visible)) => LRESULT(MA_NOACTIVATE as isize),
        WM_CLOSE => {
            LIVE.with(|l| {
                if let Some(live) = l.borrow().as_ref() {
                    let _ = call(&live.rdp, "Disconnect");
                }
            });
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

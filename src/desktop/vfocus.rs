//! Opt-in virtual-focus controller (`cua_vfocus.dll`) for driving already-running, unprotected
//! Session 1 windows without restarting them or stealing OS foreground focus.
//!
//! Strictly opt-in (`target action="vfocus"`) and guarded by an immutable safety denylist blocking
//! all games, Steam, anti-cheat services/modules, Windows system/shell processes, PPL, AppContainer,
//! elevated processes, and cross-session targets.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenIsAppContainer};
use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx};
use windows::Win32::System::Threading::{
    CreateRemoteThread, GetProcessInformation, IsWow64Process2, OpenProcess, OpenProcessToken, PROCESS_CREATE_THREAD,
    PROCESS_PROTECTION_LEVEL_INFORMATION, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
    PROCESS_VM_WRITE, PROTECTION_LEVEL_NONE, ProcessProtectionLevelInfo, WaitForSingleObject,
};
use windows::core::{PCSTR, w};

use crate::security;
use crate::steps::{Button, Chord, Mods};
use crate::transport::pipe::Pipe;
use crate::win;

/// Protected games and anti-cheat services/clients: blocked both as targets and as concurrent
/// running processes (any active entry refuses vfocus DLL injection into any process).
const DENIED_GAME_ANTICHEAT_EXES: &[&str] = &[
    // Games
    "cs2.exe",
    "dota2.exe",
    "valorant.exe",
    "valorant-win64-shipping.exe",
    "robloxplayerbeta.exe",
    "genshinimpact.exe",
    "starrail.exe",
    "r5apex.exe",
    "fortniteclient-win64-shipping.exe",
    "tslgame.exe",
    "rainbowsix.exe",
    "escapefromtarkov.exe",
    "league of legends.exe",
    // Anti-cheat services & clients
    "vgc.exe",
    "vgtray.exe",
    "easyanticheat.exe",
    "easyanticheat_eos.exe",
    "beservice.exe",
    "battleye.exe",
    "faceitclient.exe",
    "faceitservice.exe",
    "eaanticheat.gameservice.exe",
    "eaanticheat.gameservicelauncher.exe",
    "sguard64.exe",
    "sguardsvc64.exe",
];

/// Launchers and core Windows/shell processes: permanently refused as vfocus targets, without
/// blocking vfocus on unrelated desktop apps merely because Steam or Explorer is running.
const DENIED_TARGET_ONLY_EXES: &[&str] = &[
    // Game launchers
    "steam.exe",
    "steamwebhelper.exe",
    "steamservice.exe",
    "riotclientservices.exe",
    // Core Windows & shell processes
    "system",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
    "dwm.exe",
    "svchost.exe",
    "explorer.exe",
    "searchhost.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "taskmgr.exe",
    "cua-mcp.exe",
];

/// Module name substrings indicating an anti-cheat or protected game runtime inside a process.
const DENIED_MODULE_SUBSTRS: &[&str] = &[
    "easyanticheat",
    "battleye",
    "bedaisy",
    "vgk",
    "faceit",
    "eaanticheat",
    "sguard",
    "ricochet",
    "mhyprot",
    "ace-base",
    "anticheat",
    "vstdlib_s64",
    "gameoverlayrenderer",
];

fn normalize_exe(exe: &str) -> String {
    exe.rsplit(['\\', '/']).next().unwrap_or(exe).trim().to_ascii_lowercase()
}

fn matches_game_list(base: &str, games: &[String]) -> bool {
    games.iter().any(|g| {
        let gl = normalize_exe(g);
        !gl.is_empty() && (gl == base || format!("{gl}.exe") == base)
    })
}

/// True when `exe` is a game or anti-cheat process whose presence blocks any vfocus DLL injection.
pub fn is_blocking_game_or_anticheat(exe: &str, games: &[String]) -> bool {
    let base = normalize_exe(exe);
    !base.is_empty() && (DENIED_GAME_ANTICHEAT_EXES.contains(&base.as_str()) || matches_game_list(&base, games))
}

/// Pure name-level check (unit-testable without opening a live process).
pub fn is_denied_exe(exe: &str, games: &[String]) -> bool {
    let base = normalize_exe(exe);
    if base.is_empty() {
        return true;
    }
    DENIED_GAME_ANTICHEAT_EXES.contains(&base.as_str())
        || DENIED_TARGET_ONLY_EXES.contains(&base.as_str())
        || matches_game_list(&base, games)
}

pub fn has_denied_module(modules: &[String]) -> Option<String> {
    for m in modules {
        let ml = m.to_ascii_lowercase();
        if let Some(bad) = DENIED_MODULE_SUBSTRS.iter().find(|s| ml.contains(**s)) {
            return Some(format!("{m} (matched {bad})"));
        }
    }
    None
}

fn process_is_appcontainer(pid: u32) -> bool {
    unsafe {
        let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return true };
        let mut tok = HANDLE::default();
        let opened = OpenProcessToken(proc, TOKEN_QUERY, &mut tok);
        let _ = CloseHandle(proc);
        if opened.is_err() {
            return true;
        }
        let mut val = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let ok = GetTokenInformation(tok, TokenIsAppContainer, Some((&mut val as *mut u32).cast()), len, &mut len).is_ok();
        let _ = CloseHandle(tok);
        !ok || val != 0
    }
}

fn process_is_protected(pid: u32) -> bool {
    unsafe {
        let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return true };
        let mut info = PROCESS_PROTECTION_LEVEL_INFORMATION::default();
        let ok = GetProcessInformation(
            proc,
            ProcessProtectionLevelInfo,
            (&mut info as *mut PROCESS_PROTECTION_LEVEL_INFORMATION).cast(),
            std::mem::size_of::<PROCESS_PROTECTION_LEVEL_INFORMATION>() as u32,
        )
        .is_ok();
        let _ = CloseHandle(proc);
        ok && info.ProtectionLevel != PROTECTION_LEVEL_NONE && info.ProtectionLevel.0 != u32::MAX
    }
}

fn process_is_non_native(pid: u32) -> bool {
    use windows::Win32::System::SystemInformation::{IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_UNKNOWN};
    unsafe {
        let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return true };
        let mut proc_machine = IMAGE_FILE_MACHINE::default();
        let mut native_machine = IMAGE_FILE_MACHINE::default();
        let ok = IsWow64Process2(proc, &mut proc_machine, Some(&mut native_machine)).is_ok();
        let _ = CloseHandle(proc);
        if !ok {
            return true;
        }
        #[cfg(target_arch = "x86_64")]
        let arch_mismatch = native_machine != windows::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_AMD64;
        #[cfg(not(target_arch = "x86_64"))]
        let arch_mismatch = true;
        proc_machine != IMAGE_FILE_MACHINE_UNKNOWN || arch_mismatch
    }
}

fn loaded_module_names(pid: u32) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid)
            .map_err(|e| format!("inspect modules of pid {pid}: {e}"))?;
        let mut me = MODULEENTRY32W { dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32, ..Default::default() };
        if Module32FirstW(snap, &mut me).is_ok() {
            loop {
                let len = me.szModule.iter().position(|&c| c == 0).unwrap_or(me.szModule.len());
                out.push(String::from_utf16_lossy(&me.szModule[..len]));
                if Module32NextW(snap, &mut me).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    Ok(out)
}

/// Full safety gate before attaching `cua_vfocus.dll` to `pid`.
pub fn check_target_allowed(pid: u32, games: &[String]) -> Result<String, String> {
    if pid == 0 || pid == std::process::id() {
        return Err("refused vfocus on self or invalid pid".into());
    }
    let path = win::process_path(pid);
    let exe = win::exe_name(&path);
    if is_denied_exe(&exe, games) {
        return Err(format!("vfocus is permanently blocked for '{exe}' (protected game/Steam/anti-cheat/system process)"));
    }
    if win::session_of(pid) != Some(win::current_session()) {
        return Err(format!("vfocus refused on '{exe}': target is in another Windows session"));
    }
    if let Some(ours) = security::own_integrity()
        && let Some(why) = security::uipi_refusal(&exe, ours, security::integrity_of(pid))
    {
        return Err(why);
    }
    if process_is_non_native(pid) {
        return Err(format!("vfocus refused on '{exe}': 32-bit/WOW64 or non-native process is not supported"));
    }
    if process_is_protected(pid) {
        return Err(format!("vfocus refused on '{exe}': Protected Process (PPL)"));
    }
    if process_is_appcontainer(pid) {
        return Err(format!("vfocus refused on '{exe}': AppContainer/UWP process; use isolate: \"child\" instead"));
    }
    // Fail-closed: if we cannot inspect loaded modules (anti-cheat hook / restricted process), refuse.
    let mods = loaded_module_names(pid).map_err(|e| format!("vfocus refused on '{exe}': cannot inspect loaded modules ({e})"))?;
    if let Some(hit) = has_denied_module(&mods) {
        return Err(format!("vfocus refused on '{exe}': detected protected/anti-cheat module {hit}"));
    }
    Ok(exe)
}

/// Locate `cua_vfocus.dll` strictly in the same directory as `cua-mcp.exe` (non-UNC regular file).
pub fn find_dll() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let dir = exe.parent().ok_or("current_exe has no parent directory")?;
    for name in ["cua_vfocus.dll", "cua-vfocus.dll"] {
        let p = dir.join(name);
        if p.is_file() {
            let abs = std::fs::canonicalize(&p).map_err(|e| format!("vfocus dll: {e}"))?;
            let s = abs.to_string_lossy();
            if s.starts_with(r"\\?\UNC\") || s.starts_with(r"\\?\unc\") {
                return Err("refused to load vfocus dll from UNC path".into());
            }
            return Ok(PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s)));
        }
    }
    Err(format!("cua_vfocus.dll not found next to {} (build workspace with `cargo build --release --workspace`)", exe.display()))
}

struct ProcHandle(HANDLE);
impl Drop for ProcHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct RemoteMem {
    proc: HANDLE,
    ptr: *mut core::ffi::c_void,
}

impl RemoteMem {
    fn disarm(&mut self) {
        self.ptr = std::ptr::null_mut();
    }
}

impl Drop for RemoteMem {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                let _ = VirtualFreeEx(self.proc, self.ptr, 0, MEM_RELEASE);
            }
        }
    }
}

fn inject_dll(pid: u32, dll_path: &Path) -> Result<(), String> {
    let wide: Vec<u16> = dll_path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let byte_len = wide.len() * 2;
    unsafe {
        let k32 = GetModuleHandleW(w!("kernel32.dll")).map_err(|e| format!("kernel32: {e}"))?;
        let load_lib = GetProcAddress(k32, PCSTR(c"LoadLibraryW".as_ptr().cast())).ok_or("LoadLibraryW not found")?;
        let start: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32 = core::mem::transmute(load_lib);

        let proc = ProcHandle(
            OpenProcess(
                PROCESS_CREATE_THREAD | PROCESS_QUERY_INFORMATION | PROCESS_VM_OPERATION | PROCESS_VM_WRITE | PROCESS_VM_READ,
                false,
                pid,
            )
            .map_err(|e| format!("OpenProcess({pid}): {e}"))?,
        );
        let ptr = VirtualAllocEx(proc.0, None, byte_len, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if ptr.is_null() {
            return Err("VirtualAllocEx failed".into());
        }
        let mut mem = RemoteMem { proc: proc.0, ptr };
        let mut written = 0usize;
        WriteProcessMemory(proc.0, mem.ptr, wide.as_ptr().cast(), byte_len, Some(&mut written))
            .map_err(|e| format!("WriteProcessMemory: {e}"))?;
        let th = CreateRemoteThread(proc.0, None, 0, Some(start), Some(mem.ptr), 0, None)
            .map_err(|e| format!("CreateRemoteThread: {e}"))?;
        let waited = WaitForSingleObject(th, 5_000);
        let _ = CloseHandle(th);
        // Only free the remote path buffer if LoadLibraryW actually finished; otherwise leak the
        // tiny allocation rather than pulling memory out from under a slow remote loader thread.
        if waited != windows::Win32::Foundation::WAIT_OBJECT_0 {
            mem.disarm();
        }
    }
    Ok(())
}

/// Whether a process's loaded `modules` include the DLL file `file`.
fn lists_module(modules: &[String], file: &str) -> bool {
    modules.iter().any(|m| m.eq_ignore_ascii_case(file))
}

fn dll_resident(pid: u32, dll: &Path) -> Result<bool, String> {
    let file = dll.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(lists_module(&loaded_module_names(pid)?, &file))
}

/// Connects to the DLL's worker, injecting only a DLL that is not loaded yet: a second
/// LoadLibraryW runs no DllMain and leaves a refcount the worker's one FreeLibrary cannot undo.
fn open_pipe(pid: u32, dll: &Path) -> Result<Arc<Pipe>, String> {
    if let Ok(pipe) = connect_pipe(pid, Duration::from_millis(80)) {
        return Ok(pipe);
    }
    // A second pass covers a worker that unloaded between the residency check and the connect.
    for _ in 0..2 {
        if !dll_resident(pid, dll)? {
            inject_dll(pid, dll)?;
        }
        match connect_pipe(pid, Duration::from_secs(3)) {
            Ok(pipe) => return Ok(pipe),
            Err(e) if dll_resident(pid, dll)? => {
                return Err(format!("{e}: cua_vfocus.dll is loaded in pid {pid} but its pipe is busy or not answering"));
            }
            Err(_) => {}
        }
    }
    Err(format!("vfocus pipe for pid {pid} never came up"))
}

fn connect_pipe(pid: u32, timeout: Duration) -> Result<Arc<Pipe>, String> {
    let name = format!(r"\\.\pipe\cua-vfocus-{pid}");
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match Pipe::connect(&name, left) {
            Ok(pipe) => {
                let srv_pid = pipe.server_pid().map_err(|e| format!("vfocus pipe server pid: {e}"))?;
                if srv_pid != pid {
                    pipe.close_now();
                    return Err(format!("vfocus pipe server pid mismatch (got {srv_pid}, expected {pid})"));
                }
                return Ok(Arc::new(pipe));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("vfocus pipe connect ({name}): {e}")),
        }
    }
}

struct WatchdogEntry {
    id: u64,
    deadline: Instant,
    pipe: Arc<Pipe>,
}

struct Watchdog {
    entries: Mutex<Vec<WatchdogEntry>>,
    wake: Condvar,
    next_id: AtomicU64,
}

static WATCHDOG: Watchdog = Watchdog {
    entries: Mutex::new(Vec::new()),
    wake: Condvar::new(),
    next_id: AtomicU64::new(1),
};
static WATCHDOG_STARTED: AtomicBool = AtomicBool::new(false);

fn watchdog_loop() {
    let mut g = WATCHDOG.entries.lock().unwrap();
    loop {
        let now = Instant::now();
        let mut expired = Vec::new();
        let mut i = 0;
        while i < g.len() {
            if g[i].deadline <= now {
                expired.push(g.swap_remove(i));
            } else {
                i += 1;
            }
        }
        if !expired.is_empty() {
            drop(g);
            for e in expired {
                e.pipe.close_now();
            }
            g = WATCHDOG.entries.lock().unwrap();
            continue;
        }
        if let Some(next_deadline) = g.iter().map(|e| e.deadline).min() {
            let wait = next_deadline.saturating_duration_since(now);
            g = WATCHDOG.wake.wait_timeout(g, wait).unwrap().0;
        } else {
            g = WATCHDOG.wake.wait(g).unwrap();
        }
    }
}

struct PipeDeadline {
    id: Option<u64>,
}

impl PipeDeadline {
    fn arm(pipe: &Arc<Pipe>, timeout: Duration) -> Result<Self, String> {
        Self::arm_with(pipe, timeout, &WATCHDOG_STARTED, || {
            std::thread::Builder::new().name("vfocus-watchdog".into()).spawn(watchdog_loop).map(drop)
        })
    }

    fn arm_with(pipe: &Arc<Pipe>, timeout: Duration, started: &AtomicBool, spawn: impl FnOnce() -> std::io::Result<()>) -> Result<Self, String> {
        let deadline = Instant::now().checked_add(timeout).ok_or("vfocus timeout out of range")?;
        let id = WATCHDOG.next_id.fetch_add(1, Ordering::Relaxed);
        {
            // Serialize startup with registration. A failed spawn leaves the next call free to retry.
            let mut g = WATCHDOG.entries.lock().unwrap();
            if !started.load(Ordering::Relaxed) {
                spawn().map_err(|e| format!("vfocus watchdog: {e}"))?;
                started.store(true, Ordering::Relaxed);
            }
            g.push(WatchdogEntry { id, deadline, pipe: pipe.clone() });
        }
        WATCHDOG.wake.notify_one();
        Ok(Self { id: Some(id) })
    }

    // Once the watchdog claims an entry it will close the pipe, even if a reply just arrived.
    fn disarm(&mut self) -> bool {
        let Some(id) = self.id.take() else { return false };
        let mut g = WATCHDOG.entries.lock().unwrap();
        let Some(pos) = g.iter().position(|e| e.id == id) else { return false };
        g.swap_remove(pos);
        true
    }
}

impl Drop for PipeDeadline {
    fn drop(&mut self) {
        self.disarm();
    }
}

const CMD_TIMEOUT: Duration = Duration::from_secs(10);
const CTRL_TIMEOUT: Duration = Duration::from_secs(3);

fn exchange_line(pipe: &Arc<Pipe>, payload: &Value, timeout: Duration) -> Result<Value, String> {
    let line = format!("{payload}\n");
    let mut guard = PipeDeadline::arm(pipe, timeout)?;
    let mut resp = String::new();
    let result = pipe.write_all(line.as_bytes()).map_err(|e| format!("vfocus write: {e}")).and_then(|_| {
        BufReader::new(&**pipe).read_line(&mut resp).map_err(|e| format!("vfocus read: {e}"))
    });
    if !guard.disarm() {
        return Err(format!("vfocus timed out after {} ms", timeout.as_millis()));
    }
    if result? == 0 {
        return Err("vfocus pipe closed".into());
    }
    serde_json::from_str(resp.trim()).map_err(|e| format!("vfocus response: {e}"))
}

pub struct VFocusClient {
    pid: u32,
    hwnd: isize,
    pipe: Mutex<Option<Arc<Pipe>>>,
}

impl VFocusClient {
    pub fn attach(hwnd: HWND, games: &[String]) -> Result<Self, String> {
        // Refuse any DLL injection while a protected game or kernel anti-cheat service is running.
        for (_, running_exe) in win::running_processes() {
            if is_blocking_game_or_anticheat(&running_exe, games) {
                return Err(format!("vfocus refused while game/anti-cheat '{running_exe}' is running"));
            }
        }
        let pid = win::content_pid(hwnd);
        let _exe = check_target_allowed(pid, games)?;
        let pipe = open_pipe(pid, &find_dll()?)?;
        let client = Self { pid, hwnd: hwnd.0 as isize, pipe: Mutex::new(Some(pipe)) };
        client.send_with_timeout(json!({"cmd": "ping"}), CTRL_TIMEOUT)?;
        Ok(client)
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    fn send(&self, payload: Value) -> Result<(), String> {
        self.send_with_timeout(payload, CMD_TIMEOUT)
    }

    fn send_with_timeout(&self, payload: Value, timeout: Duration) -> Result<(), String> {
        let mut g = self.pipe.lock().unwrap();
        let pipe = g.as_ref().ok_or("vfocus is detached")?;
        let v = match exchange_line(pipe, &payload, timeout) {
            Ok(v) => v,
            Err(e) => {
                if let Some(dead) = g.take() {
                    dead.close_now();
                }
                return Err(e);
            }
        };
        if v["ok"].as_bool() == Some(true) {
            Ok(())
        } else {
            Err(v["error"].as_str().unwrap_or("vfocus command failed").to_string())
        }
    }

    fn mods_bits(m: Mods) -> u8 {
        (u8::from(m.ctrl)) | (u8::from(m.shift) << 1) | (u8::from(m.alt) << 2) | (u8::from(m.meta) << 3)
    }

    fn btn_str(b: Button) -> &'static str {
        match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
            Button::Back => "back",
            Button::Forward => "forward",
        }
    }

    pub fn click(&self, x: i32, y: i32, button: Button, count: u8, mods: Mods) -> Result<(), String> {
        self.send(json!({
            "cmd": "click",
            "hwnd": self.hwnd,
            "x": x,
            "y": y,
            "button": Self::btn_str(button),
            "count": count.max(1),
            "mods": Self::mods_bits(mods),
        }))
    }

    pub fn move_to(&self, x: i32, y: i32) -> Result<(), String> {
        self.send(json!({"cmd": "move", "hwnd": self.hwnd, "x": x, "y": y}))
    }

    pub fn mouse_state(&self, x: i32, y: i32, button: Button, mods: Mods, down: bool) -> Result<(), String> {
        self.send(json!({
            "cmd": "mouse_state",
            "hwnd": self.hwnd,
            "x": x,
            "y": y,
            "button": Self::btn_str(button),
            "mods": Self::mods_bits(mods),
            "down": down,
        }))
    }

    pub fn drag(&self, from: (i32, i32), to: (i32, i32), button: Button, mods: Mods, duration_ms: Option<u64>) -> Result<(), String> {
        let timeout = CMD_TIMEOUT + Duration::from_millis(duration_ms.unwrap_or(0));
        self.send_with_timeout(
            json!({
                "cmd": "drag",
                "hwnd": self.hwnd,
                "x1": from.0,
                "y1": from.1,
                "x2": to.0,
                "y2": to.1,
                "button": Self::btn_str(button),
                "mods": Self::mods_bits(mods),
                "duration_ms": duration_ms,
            }),
            timeout,
        )
    }

    pub fn wheel(&self, x: i32, y: i32, dx: i32, dy: i32, mods: Mods) -> Result<(), String> {
        self.send(json!({
            "cmd": "wheel",
            "hwnd": self.hwnd,
            "x": x,
            "y": y,
            "dx": dx,
            "dy": dy,
            "mods": Self::mods_bits(mods),
        }))
    }

    pub fn type_text(&self, text: &str) -> Result<(), String> {
        let extra = Duration::from_millis((text.len() as u64).saturating_mul(20)).min(Duration::from_secs(30));
        self.send_with_timeout(json!({"cmd": "text", "hwnd": self.hwnd, "text": text}), CMD_TIMEOUT + extra)
    }

    pub fn key(&self, chord: &Chord) -> Result<(), String> {
        let def = crate::web::keys::key_def(chord);
        if def.vk == 0 {
            return self.type_text(&chord.key);
        }
        let text = if chord.mods.ctrl || chord.mods.alt || chord.mods.meta {
            None
        } else {
            def.text.clone()
        };
        self.send(json!({
            "cmd": "key",
            "hwnd": self.hwnd,
            "vk": def.vk as u16,
            "mods": Self::mods_bits(chord.mods),
            "text": text,
            "extended": def.extended,
        }))
    }

    pub fn key_state(&self, chord: &Chord, down: bool) -> Result<(), String> {
        let def = crate::web::keys::key_def(chord);
        if def.vk == 0 {
            return if down { self.type_text(&chord.key) } else { Ok(()) };
        }
        let text = if down && !(chord.mods.ctrl || chord.mods.alt || chord.mods.meta) {
            def.text.clone()
        } else {
            None
        };
        self.send(json!({
            "cmd": "key_state",
            "hwnd": self.hwnd,
            "vk": def.vk as u16,
            "mods": Self::mods_bits(chord.mods),
            "down": down,
            "text": text,
            "extended": def.extended,
        }))
    }

    pub fn detach(&self) -> Result<(), String> {
        let res = self.send_with_timeout(json!({"cmd": "detach"}), CTRL_TIMEOUT);
        if let Some(pipe) = self.pipe.lock().unwrap().take() {
            pipe.close_now();
        }
        res
    }
}

impl Drop for VFocusClient {
    fn drop(&mut self) {
        if self.pipe.lock().unwrap().is_some() {
            let _ = self.detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immutable_denylist_blocks_games_steam_anticheat_and_system() {
        let games = vec!["mygame.exe".into()];
        for blocked in [
            "cs2.exe",
            "CS2.EXE",
            "dota2.exe",
            "steam.exe",
            "steamwebhelper.exe",
            "vgc.exe",
            "EasyAntiCheat_EOS.exe",
            "BEService.exe",
            "FACEITClient.exe",
            "explorer.exe",
            "lsass.exe",
            "cua-mcp.exe",
            "mygame.exe",
            r"C:\Games\mygame.exe",
        ] {
            assert!(is_denied_exe(blocked, &games), "{blocked} must be denied");
        }
        assert!(!is_denied_exe("fx-fgonly.exe", &games));
        assert!(!is_denied_exe("notepad++.exe", &games));
    }

    #[test]
    fn running_game_and_anticheat_check_normalizes_configured_games_and_shares_list() {
        let games = vec!["customgame".into(), r"D:\Games\OtherGame.EXE".into()];
        for blocking in [
            "cs2.exe",
            "DOTA2.EXE",
            "RobloxPlayerBeta.exe",
            "GenshinImpact.exe",
            "SGuardSvc64.exe",
            "EAAntiCheat.GameServiceLauncher.exe",
            "customgame.exe",
            "othergame.exe",
        ] {
            assert!(is_blocking_game_or_anticheat(blocking, &games), "{blocking} must block attach");
            assert!(is_denied_exe(blocking, &games), "{blocking} must also be denied as target");
        }
        for non_blocking in ["explorer.exe", "svchost.exe", "steam.exe", "notepad.exe"] {
            assert!(!is_blocking_game_or_anticheat(non_blocking, &games), "{non_blocking} must not block unrelated targets");
        }
    }

    #[test]
    fn vfocus_watchdog_start_failure_does_not_arm_or_prevent_retry() {
        let name = format!(r"\\.\pipe\cua-vfocus-start-test-{}", std::process::id());
        let sec = security::UserOnly::new().unwrap();
        let server = Arc::new(Pipe::server(&name, &sec, false).unwrap());
        let started = AtomicBool::new(false);
        let failure = PipeDeadline::arm_with(&server, CMD_TIMEOUT, &started, || Err(std::io::Error::other("no thread")));
        assert!(failure.err().unwrap().contains("no thread"));
        assert!(!started.load(Ordering::Relaxed));
        assert_eq!(Arc::strong_count(&server), 1);
        assert!(PipeDeadline::arm(&server, Duration::MAX).is_err());
        let mut retry = PipeDeadline::arm_with(&server, CMD_TIMEOUT, &started, || Ok(())).unwrap();
        assert!(started.load(Ordering::Relaxed));
        assert!(retry.disarm());
    }

    #[test]
    fn vfocus_reply_cannot_reuse_a_pipe_claimed_by_the_watchdog() {
        let name = format!(r"\\.\pipe\cua-vfocus-claim-test-{}", std::process::id());
        let sec = security::UserOnly::new().unwrap();
        let server = Arc::new(Pipe::server(&name, &sec, false).unwrap());
        let mut completed = PipeDeadline::arm(&server, CMD_TIMEOUT).unwrap();
        assert!(completed.disarm());
        let mut late = PipeDeadline::arm(&server, CMD_TIMEOUT).unwrap();
        // Pause between the watchdog removing just this entry and closing its pipe.
        let claimed = {
            let mut entries = WATCHDOG.entries.lock().unwrap();
            let pos = entries.iter().position(|e| Some(e.id) == late.id).unwrap();
            entries.swap_remove(pos)
        };
        assert!(!late.disarm());
        claimed.pipe.close_now();
    }

    #[test]
    fn hung_vfocus_pipe_times_out_promptly() {
        let name = format!(r"\\.\pipe\cua-vfocus-timeout-test-{}", std::process::id());
        let sec = security::UserOnly::new().unwrap();
        let server = Pipe::server(&name, &sec, false).unwrap();
        let client = Arc::new(Pipe::connect(&name, Duration::from_secs(2)).unwrap());
        server.accept().unwrap();

        let t0 = Instant::now();
        let err = exchange_line(&client, &json!({"cmd": "ping"}), Duration::from_millis(80)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(2), "took {:?}", t0.elapsed());
        server.close_now();
    }

    #[test]
    fn own_native_process_is_not_rejected_as_wow64() {
        #[cfg(target_arch = "x86_64")]
        assert!(!process_is_non_native(std::process::id()));
    }

    #[test]
    fn a_resident_dll_is_found_by_file_name_in_any_case() {
        let mods: Vec<String> = vec!["ntdll.dll".into(), "CUA_VFOCUS.DLL".into()];
        assert!(lists_module(&mods, "cua_vfocus.dll"));
        assert!(!lists_module(&mods, "cua-vfocus.dll"));
        assert!(!lists_module(&["cua_vfocus.dll.bak".into()], "cua_vfocus.dll"));
        assert!(!lists_module(&[], "cua_vfocus.dll"));
    }

    #[test]
    fn anti_cheat_module_scanner_flags_protected_runtimes() {
        let clean = vec!["ntdll.dll".into(), "user32.dll".into(), "fx-fgonly.exe".into()];
        assert!(has_denied_module(&clean).is_none());
        let bad = vec!["ntdll.dll".into(), "EasyAntiCheat_x64.dll".into()];
        assert!(has_denied_module(&bad).is_some());
        let overlay = vec!["user32.dll".into(), "GameOverlayRenderer64.dll".into()];
        assert!(has_denied_module(&overlay).is_some());
    }
}

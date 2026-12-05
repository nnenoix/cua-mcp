//! Opt-in virtual-focus controller (`cua_vfocus.dll`) for driving already-running, unprotected
//! Session 1 windows without restarting them or stealing OS foreground focus.
//!
//! Strictly opt-in (`target action="vfocus"`) and guarded by an immutable safety denylist blocking
//! all games, Steam, anti-cheat services/modules, Windows system/shell processes, PPL, AppContainer,
//! elevated processes, and cross-session targets.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenIsAppContainer};
use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx};
use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows::Win32::System::Threading::{
    CreateRemoteThread, GetProcessInformation, OpenProcess, OpenProcessToken, PROCESS_CREATE_THREAD,
    PROCESS_PROTECTION_LEVEL_INFORMATION, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
    PROCESS_VM_WRITE, PROTECTION_LEVEL_NONE, ProcessProtectionLevelInfo, WaitForSingleObject,
};
use windows::core::{PCSTR, w};

use crate::security;
use crate::steps::{Button, Chord, Mods};
use crate::win;

/// Immutable denylist: games, Steam, anti-cheat, core Windows/shell processes, and cua-mcp itself.
const DENIED_EXES: &[&str] = &[
    // Games & Steam
    "cs2.exe",
    "dota2.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "steamservice.exe",
    "valorant.exe",
    "valorant-win64-shipping.exe",
    "riotclientservices.exe",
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

/// Pure name-level check (unit-testable without opening a live process).
pub fn is_denied_exe(exe: &str, games: &[String]) -> bool {
    let base = exe.rsplit(['\\', '/']).next().unwrap_or(exe).trim().to_ascii_lowercase();
    if base.is_empty() {
        return true;
    }
    if DENIED_EXES.contains(&base.as_str()) {
        return true;
    }
    games.iter().any(|g| {
        let gl = g.rsplit(['\\', '/']).next().unwrap_or(g).trim().to_ascii_lowercase();
        !gl.is_empty() && (gl == base || format!("{gl}.exe") == base)
    })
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

fn loaded_module_names(pid: u32) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid).map_err(|e| format!("inspect modules of pid {pid}: {e}"))?;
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

fn inject_dll(pid: u32, dll_path: &Path) -> Result<(), String> {
    let wide: Vec<u16> = dll_path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let byte_len = wide.len() * 2;
    unsafe {
        let proc = OpenProcess(
            PROCESS_CREATE_THREAD | PROCESS_QUERY_INFORMATION | PROCESS_VM_OPERATION | PROCESS_VM_WRITE | PROCESS_VM_READ,
            false,
            pid,
        )
        .map_err(|e| format!("OpenProcess({pid}): {e}"))?;
        let mem = VirtualAllocEx(proc, None, byte_len, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if mem.is_null() {
            let _ = CloseHandle(proc);
            return Err("VirtualAllocEx failed".into());
        }
        let mut written = 0usize;
        if let Err(e) = WriteProcessMemory(proc, mem, wide.as_ptr().cast(), byte_len, Some(&mut written)) {
            let _ = VirtualFreeEx(proc, mem, 0, MEM_RELEASE);
            let _ = CloseHandle(proc);
            return Err(format!("WriteProcessMemory: {e}"));
        }
        let k32 = GetModuleHandleW(w!("kernel32.dll")).map_err(|e| format!("kernel32: {e}"))?;
        let load_lib = GetProcAddress(k32, PCSTR(c"LoadLibraryW".as_ptr().cast())).ok_or("LoadLibraryW not found")?;
        let start: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32 = core::mem::transmute(load_lib);
        let th = match CreateRemoteThread(proc, None, 0, Some(start), Some(mem), 0, None) {
            Ok(t) => t,
            Err(e) => {
                let _ = VirtualFreeEx(proc, mem, 0, MEM_RELEASE);
                let _ = CloseHandle(proc);
                return Err(format!("CreateRemoteThread: {e}"));
            }
        };
        let waited = WaitForSingleObject(th, 5_000);
        let _ = CloseHandle(th);
        // Only free the remote path buffer if LoadLibraryW actually finished; otherwise leak the
        // tiny allocation rather than pulling memory out from under a slow remote loader thread.
        if waited == windows::Win32::Foundation::WAIT_OBJECT_0 {
            let _ = VirtualFreeEx(proc, mem, 0, MEM_RELEASE);
        }
        let _ = CloseHandle(proc);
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
fn open_pipe(pid: u32, dll: &Path) -> Result<File, String> {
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

fn connect_pipe(pid: u32, timeout: Duration) -> Result<File, String> {
    use std::os::windows::io::AsRawHandle;
    let name = format!(r"\\.\pipe\cua-vfocus-{pid}");
    let deadline = Instant::now() + timeout;
    loop {
        match OpenOptions::new().read(true).write(true).open(&name) {
            Ok(f) => {
                let mut srv_pid = 0u32;
                let ok = unsafe { GetNamedPipeServerProcessId(HANDLE(f.as_raw_handle()), &mut srv_pid) }.is_ok();
                if !ok || srv_pid != pid {
                    return Err(format!("vfocus pipe server pid mismatch (got {srv_pid}, expected {pid})"));
                }
                return Ok(f);
            }
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => return Err(format!("vfocus pipe connect ({name}): {e}")),
        }
    }
}

pub struct VFocusClient {
    pid: u32,
    hwnd: isize,
    pipe: Mutex<Option<File>>,
}

impl VFocusClient {
    pub fn attach(hwnd: HWND, games: &[String]) -> Result<Self, String> {
        // Refuse any DLL injection while a protected game or kernel anti-cheat service is running.
        for (_, running_exe) in win::running_processes() {
            let low = running_exe.to_ascii_lowercase();
            if games.iter().any(|g| g.eq_ignore_ascii_case(&low))
                || matches!(
                    low.as_str(),
                    "cs2.exe"
                        | "dota2.exe"
                        | "valorant.exe"
                        | "valorant-win64-shipping.exe"
                        | "vgc.exe"
                        | "easyanticheat.exe"
                        | "easyanticheat_eos.exe"
                        | "beservice.exe"
                        | "battleye.exe"
                        | "faceitclient.exe"
                        | "faceitservice.exe"
                        | "eaanticheat.gameservice.exe"
                        | "sguard64.exe"
                        | "r5apex.exe"
                        | "fortniteclient-win64-shipping.exe"
                        | "tslgame.exe"
                        | "rainbowsix.exe"
                        | "escapefromtarkov.exe"
                        | "league of legends.exe"
                )
            {
                return Err(format!("vfocus refused while game/anti-cheat '{running_exe}' is running"));
            }
        }
        let pid = win::content_pid(hwnd);
        let _exe = check_target_allowed(pid, games)?;
        let pipe = open_pipe(pid, &find_dll()?)?;
        let client = Self { pid, hwnd: hwnd.0 as isize, pipe: Mutex::new(Some(pipe)) };
        client.send(json!({"cmd": "ping"}))?;
        Ok(client)
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    fn send(&self, payload: Value) -> Result<(), String> {
        let mut g = self.pipe.lock().unwrap();
        let f = g.as_mut().ok_or("vfocus is detached")?;
        let line = format!("{payload}\n");
        f.write_all(line.as_bytes()).map_err(|e| format!("vfocus write: {e}"))?;
        let _ = f.flush();
        let mut reader = BufReader::new(f.try_clone().map_err(|e| format!("vfocus clone: {e}"))?);
        let mut resp = String::new();
        reader.read_line(&mut resp).map_err(|e| format!("vfocus read: {e}"))?;
        let v: Value = serde_json::from_str(resp.trim()).map_err(|e| format!("vfocus response: {e}"))?;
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
        self.send(json!({
            "cmd": "drag",
            "hwnd": self.hwnd,
            "x1": from.0,
            "y1": from.1,
            "x2": to.0,
            "y2": to.1,
            "button": Self::btn_str(button),
            "mods": Self::mods_bits(mods),
            "duration_ms": duration_ms,
        }))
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
        self.send(json!({"cmd": "text", "hwnd": self.hwnd, "text": text}))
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
        let res = self.send(json!({"cmd": "detach"}));
        self.pipe.lock().unwrap().take();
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

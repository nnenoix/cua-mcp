//! The agent's own Chrome: dedicated profile, DevTools on a random local port, tied to the master
//! by a kill-on-close job so it never outlives it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::AssignProcessToJobObject;
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_PROCESS_LOGON_FLAGS, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    CreateProcessWithTokenW, PROCESS_INFORMATION, ResumeThread, STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE;
use windows::core::{HSTRING, PWSTR};

use crate::config::{ChromeMode, Config};

pub struct Chrome {
    pub pid: u32,
    pub port: u16,
    pub ws_path: String,
    pub mode: ChromeMode,
    job: HANDLE,
}

unsafe impl Send for Chrome {}
unsafe impl Sync for Chrome {}

impl Drop for Chrome {
    fn drop(&mut self) {
        // Closing the job kills the whole browser tree.
        unsafe {
            let _ = CloseHandle(self.job);
        }
    }
}

pub fn find_chrome(cfg: &Config) -> Option<PathBuf> {
    if let Some(p) = &cfg.chrome_path {
        let p = PathBuf::from(p);
        return p.exists().then_some(p);
    }
    let mut cands: Vec<PathBuf> = vec![
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
    ];
    if let Some(l) = std::env::var_os("LOCALAPPDATA") {
        cands.push(PathBuf::from(l).join(r"Google\Chrome\Application\chrome.exe"));
    }
    cands.push(PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"));
    cands.push(PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"));
    cands.into_iter().find(|p| p.exists())
}

pub fn profile_dir() -> PathBuf {
    crate::config::data_dir().join("chrome-profile")
}

/// The desktop where the agent browser of master `pid` shows its windows. It is never on screen:
/// the browser's bubbles and dialogs (which it moves onto a monitor even when its window is parked
/// off-screen) never reach the user's screen or foreground.
pub fn web_desktop(pid: u32) -> String {
    format!("cua-web-{pid}")
}

/// 9999-01-01 in the browser's time format: microseconds since 1601.
const FAR_FUTURE_US: &str = "265015238400000000";

/// Fill the browser's cache of "is the user's Windows password blank" before it starts. Without it
/// the browser finds out by signing in to Windows with an empty password: a failed sign-in for every
/// new profile, and ten in ten minutes lock the user's account.
pub fn prepare_profile(profile: &Path) -> Result<(), String> {
    use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};
    std::fs::create_dir_all(profile).map_err(|e| format!("profile folder: {e}"))?;
    let path = profile.join("Local State");
    let mut s = match std::fs::read_to_string(&path) {
        Ok(text) => {
            let v: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| format!("profile Local State parse error (refusing to overwrite encrypted keys): {e}"))?;
            if !v.is_object() {
                return Err("profile Local State is not a JSON object".into());
            }
            v
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(format!("profile Local State read failed (profile may be in use): {e}")),
    };
    if s["password_manager"]["os_password_last_changed"].as_str() == Some(FAR_FUTURE_US)
        && s["password_manager"]["os_password_blank"].as_bool() == Some(false)
    {
        return Ok(());
    }
    if !s["password_manager"].is_object() {
        s["password_manager"] = serde_json::json!({});
    }
    // It checks again only when the password changed after the saved time: never, with this one.
    s["password_manager"]["os_password_last_changed"] = FAR_FUTURE_US.into();
    s["password_manager"]["os_password_blank"] = false.into();
    let tmp = profile.join(format!("Local State.cua-{}.tmp", std::process::id()));
    std::fs::write(&tmp, s.to_string()).map_err(|e| format!("profile Local State tmp: {e}"))?;
    let r = unsafe { MoveFileExW(&HSTRING::from(tmp.as_os_str()), &HSTRING::from(path.as_os_str()), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) };
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("profile Local State replace: {e}"));
    }
    Ok(())
}

/// The desktop a browser started in `mode` goes to, as STARTUPINFO names it.
fn desktop_for(mode: ChromeMode) -> String {
    if mode == ChromeMode::Parked {
        let name = web_desktop(std::process::id());
        match crate::win::hidden_desktop(&name) {
            Ok(()) => return format!("winsta0\\{name}"),
            Err(e) => crate::log!("chrome: {e}; its windows go to your desktop, parked off-screen"),
        }
    }
    "winsta0\\default".into()
}

fn quote(a: &str) -> String {
    if a.contains(' ') || a.contains('"') { format!("\"{}\"", a.replace('"', "\\\"")) } else { a.to_string() }
}

pub fn launch(cfg: &Config) -> Result<Chrome, String> {
    let exe = find_chrome(cfg).ok_or("Chrome or Edge not found; set chrome_path in config.json")?;
    let profile = profile_dir();
    let _ = std::fs::create_dir_all(&profile);
    if let Err(e) = prepare_profile(&profile) {
        crate::log!("chrome: {e}; it may sign in to Windows with an empty password once to check it");
    }
    let port_file = profile.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&port_file);
    let mut args: Vec<String> = vec![
        "--remote-debugging-port=0".into(),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-backgrounding-occluded-windows".into(),
        "--disable-renderer-backgrounding".into(),
        "--disable-background-timer-throttling".into(),
        "--disable-blink-features=AutomationControlled".into(),
        "--disable-features=CalculateNativeWinOcclusion,Translate,MediaRouter,OptimizationHints".into(),
        "--disable-session-crashed-bubble".into(),
        "--hide-crash-restore-bubble".into(),
        "--disable-hang-monitor".into(),
        "--window-size=1280,900".into(),
    ];
    match cfg.chrome_mode {
        ChromeMode::Headless => {
            args.push("--headless=new".into());
            args.push("about:blank".into());
        }
        // No startup window: a new process's first window may take the foreground. Windows come
        // from CDP with background: true, which never activates them.
        ChromeMode::Parked => {
            args.push("--no-startup-window".into());
            args.push(format!("--window-position={},{}", crate::win::PARK_X, crate::win::PARK_Y));
        }
    }
    // Started elevated, Chrome relaunches itself through the shell without elevation: that copy
    // leaves our job and activates its window. We start it without elevation ourselves, and the
    // flag stops the relaunch if that fails.
    let elevated = crate::win::is_elevated();
    if elevated {
        args.push("--do-not-de-elevate".into());
    }
    let cmd = std::iter::once(quote(&exe.to_string_lossy())).chain(args.iter().map(|a| quote(a))).collect::<Vec<_>>().join(" ");
    let job = crate::win::kill_on_close_job()?;
    let mut cmdw: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
    let desktop_name = desktop_for(cfg.chrome_mode);
    let mut desktop: Vec<u16> = desktop_name.encode_utf16().chain(Some(0)).collect();
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_SHOWNOACTIVATE.0 as u16,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // Suspended until it is in the job, so no child process can escape it.
    let flags = BELOW_NORMAL_PRIORITY_CLASS | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED;
    let (app, dir) = (HSTRING::from(exe.as_os_str()), HSTRING::from(profile.as_os_str()));
    let unelevated = elevated
        && match crate::win::shell_token() {
            Some(tok) => {
                let r = unsafe {
                    CreateProcessWithTokenW(tok, CREATE_PROCESS_LOGON_FLAGS(0), &app, Some(PWSTR(cmdw.as_mut_ptr())), flags, None, &dir, &si, &mut pi)
                };
                unsafe {
                    let _ = CloseHandle(tok);
                }
                r.map_err(|e| crate::log!("chrome: start without elevation failed ({e}); starting it elevated")).is_ok()
            }
            None => false,
        };
    unsafe {
        if !unelevated {
            let mut cmdw: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
            CreateProcessW(&app, Some(PWSTR(cmdw.as_mut_ptr())), None, None, false, flags, None, &dir, &si, &mut pi)
                .map_err(|e| format!("start {}: {e}", exe.display()))?;
        }
        let _ = AssignProcessToJobObject(job, pi.hProcess);
        let _ = ResumeThread(pi.hThread);
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    crate::log!(
        "chrome pid {} mode {:?} on {desktop_name} (elevated master: {elevated}, unelevated chrome: {unelevated}): {}",
        pi.dwProcessId,
        cfg.chrome_mode,
        exe.display()
    );
    let (port, ws_path) = match wait_port_file(&port_file, Duration::from_secs(20)) {
        Ok(v) => v,
        Err(e) => {
            unsafe {
                let _ = CloseHandle(job);
            }
            return Err(e);
        }
    };
    Ok(Chrome { pid: pi.dwProcessId, port, ws_path, mode: cfg.chrome_mode, job })
}

/// Chrome writes "port\n/devtools/browser/<id>" once DevTools listens.
pub fn parse_port_file(s: &str) -> Option<(u16, String)> {
    let mut lines = s.lines();
    let port = lines.next()?.trim().parse::<u16>().ok()?;
    let ws = lines.next()?.trim();
    (port != 0 && ws.starts_with('/')).then(|| (port, ws.to_string()))
}

fn wait_port_file(path: &Path, timeout: Duration) -> Result<(u16, String), String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = std::fs::read_to_string(path).ok().as_deref().and_then(parse_port_file) {
            return Ok(v);
        }
        if Instant::now() >= deadline {
            return Err("Chrome did not open DevTools in 20s (is another Chrome using the agent profile?)".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Profile folders of browsers the user runs: Chrome, then Edge (or `user_chrome_dir`).
pub fn user_profiles(cfg: &Config) -> Vec<PathBuf> {
    if let Some(d) = &cfg.user_chrome_dir {
        return vec![PathBuf::from(d)];
    }
    let Some(l) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else { return Vec::new() };
    vec![l.join(r"Google\Chrome\User Data"), l.join(r"Microsoft\Edge\User Data")]
}

pub const USER_HOWTO: &str = "your Chrome does not allow remote debugging: open chrome://inspect/#remote-debugging in it and turn \
remote debugging on (Chrome 144+), then try again; Chrome asks you to allow cua-mcp once";

/// True when a running browser process already owns `profile` (e.g. hidden agent Chrome).
fn profile_in_use(profile: &Path) -> bool {
    let needle = profile.to_string_lossy().to_ascii_lowercase();
    for (pid, name) in crate::win::running_processes() {
        if !matches!(name.as_str(), "chrome.exe" | "msedge.exe" | "brave.exe") {
            continue;
        }
        if crate::win::command_line(pid).is_some_and(|cl| cl.to_ascii_lowercase().contains(&needle)) {
            return true;
        }
    }
    false
}

/// Open the persistent agent browser profile visibly on the user's desktop so the user can sign in
/// once (including 2FA, passkeys, or IndexedDB apps) and close it; later hidden sessions reuse it.
pub fn launch_login(cfg: &Config, url: Option<&str>) -> Result<(), String> {
    let exe = find_chrome(cfg).ok_or("Chrome or Edge not found; set chrome_path in config.json")?;
    let profile = profile_dir();
    if profile_in_use(&profile) {
        return Err(format!(
            "the hidden agent browser is currently running with {} — close active agent tabs (or wait for the master to exit) before running `cua-mcp browser login`, otherwise Chrome would forward the window onto the hidden desktop",
            profile.display()
        ));
    }
    prepare_profile(&profile)?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.args([
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
    ]);
    if let Some(u) = url.filter(|u| !u.trim().is_empty()) {
        cmd.arg(u);
    }
    let mut child = cmd.spawn().map_err(|e| format!("start {}: {e}", exe.display()))?;
    println!("Opened the persistent cua-mcp browser profile ({}).", profile.display());
    println!("Sign in to your sites, then close that browser window; future hidden agent tabs will stay signed in.");
    let _ = child.wait();
    Ok(())
}

/// DevTools endpoint of the browser the user runs, from the file Chrome writes when remote debugging is on.
pub fn user_endpoint(cfg: &Config) -> Result<(u16, String), String> {
    user_profiles(cfg)
        .into_iter()
        .find_map(|d| std::fs::read_to_string(d.join("DevToolsActivePort")).ok().as_deref().and_then(parse_port_file))
        .ok_or_else(|| USER_HOWTO.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_file_gives_port_and_browser_path() {
        assert_eq!(parse_port_file("9222\n/devtools/browser/abc-1\n"), Some((9222, "/devtools/browser/abc-1".into())));
        assert_eq!(parse_port_file("9222\r\n/devtools/browser/x"), Some((9222, "/devtools/browser/x".into())));
        assert_eq!(parse_port_file("9222"), None);
        assert_eq!(parse_port_file("0\n/devtools/browser/x"), None);
        assert_eq!(parse_port_file("port\n/devtools/browser/x"), None);
    }

    /// What the browser's check reads before it would sign in with an empty password: it signs in
    /// unless the saved change time (µs since 1601, as a string) is at or after the real one.
    fn would_try_the_password(local_state: &serde_json::Value, changed_us: i64) -> bool {
        let pm = &local_state["password_manager"];
        let saved = pm["os_password_last_changed"].as_str().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        !(saved > 0 && changed_us <= saved) || pm["os_password_blank"] != false
    }

    #[test]
    fn the_agent_browser_never_tries_the_windows_password() {
        let dir = std::env::temp_dir().join(format!("cua-prefs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let read = |d: &Path| serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(d.join("Local State")).unwrap()).unwrap();
        // The password was changed a moment ago: later than any time the browser saved itself.
        let now_us = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() as i64) + 11_644_473_600_000_000;
        std::fs::write(
            dir.join("Local State"),
            r#"{"browser":{"x":1},"password_manager":{"os_password_blank":false,"os_password_last_changed":"13400000000000000"}}"#,
        )
        .unwrap();
        prepare_profile(&dir).unwrap();
        let s = read(&dir);
        assert!(!would_try_the_password(&s, now_us), "{s}");
        assert_eq!(s["browser"]["x"], 1, "the rest of Local State is kept");
        let fresh = dir.join("fresh");
        prepare_profile(&fresh).unwrap();
        assert!(!would_try_the_password(&read(&fresh), now_us), "a new profile");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_configured_profile_is_the_only_one_looked_at() {
        let cfg = Config { user_chrome_dir: Some(r"D:\p".into()), ..Config::default() };
        assert_eq!(user_profiles(&cfg), vec![PathBuf::from(r"D:\p")]);
    }
}

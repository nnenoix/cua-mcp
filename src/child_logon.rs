//! A child session's sign-in without the user's startup apps. Windows starts Explorer there (an
//! RDP start program is not honored on client Windows), and Explorer would run the user's Run keys
//! and Startup folder a second time: single-instance apps such as Docker Desktop then show their
//! window on the user's screen. Explorer runs that phase once per session, keeping the marks
//! `RunStuffHasBeenRun` (Run keys) and `StartupHasBeenRun` (the rest of the phase) under
//! `HKCU\...\Explorer\SessionInfo\<session>`: it creates `RunStuffHasBeenRun` and runs the Run keys
//! only if that key did not exist yet, and skips the whole phase when both exist (explorer.exe,
//! the routine around RegCreateKeyExW "RunStuffHasBeenRun"). userinit marks that session key
//! `UserInitHasBeenRun` about 1.2 s before Explorer checks it, and early in the sign-in Windows
//! may delete the key with all its keys and make it again (userinitext!CreateExplorerSessionKey).
//! So cua-mcp puts both marks in as soon as userinit has marked the key, and puts them back after
//! every reset, until Explorer is past its check (it marks `DesktopSwitchCompleted` right after).
//! No setting of the user changes, and the volatile keys end with the session. The session agent,
//! which Explorer would have started from RunOnce, is started through Task Scheduler.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{FILETIME, VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_CREATE_SUB_KEY, KEY_READ, KEY_WRITE, REG_CREATE_KEY_DISPOSITION, REG_CREATED_NEW_KEY,
    REG_OPTION_VOLATILE, RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegQueryInfoKeyW,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ITaskService, TASK_ACTION_EXEC, TASK_CREATE_OR_UPDATE, TASK_INSTANCES_PARALLEL, TASK_LOGON_INTERACTIVE_TOKEN,
    TASK_RUN_USE_SESSION_ID, TASK_RUNLEVEL_LUA, TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, HSTRING, Interface};

use crate::master::Instance;

const SESSION_INFO: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\SessionInfo";

/// Explorer's marks that its startup phase has run in a session.
const MARKS: [&str; 2] = ["RunStuffHasBeenRun", "StartupHasBeenRun"];

/// How long the marks are kept after Explorer is past its check, and at most.
const KEEP_AFTER_CHECK: Duration = Duration::from_secs(3);
const KEEP_AT_MOST: Duration = Duration::from_secs(30);

/// An open registry key, closed on drop.
struct Key(HKEY);

impl Key {
    fn open(parent: HKEY, path: &str) -> Option<Key> {
        let mut h = HKEY::default();
        unsafe { RegOpenKeyExW(parent, &HSTRING::from(path), Some(0), KEY_READ | KEY_CREATE_SUB_KEY, &mut h) }.ok().ok()?;
        Some(Key(h))
    }

    /// Last-write time (FILETIME) of the subkey `name`, if it exists.
    fn written(&self, name: &str) -> Option<u64> {
        let key = Key::open(self.0, name)?;
        let mut ft = FILETIME::default();
        unsafe { RegQueryInfoKeyW(key.0, None, None, None, None, None, None, None, None, None, None, Some(&mut ft)) }.ok().ok()?;
        Some((u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime))
    }

    /// Make the volatile subkey `name` unless it exists: whether it was made now; None once this
    /// key is deleted (a subkey of a deleted key is never made).
    fn put_volatile(&self, name: &str) -> Option<bool> {
        let mut h = HKEY::default();
        let mut disp = REG_CREATE_KEY_DISPOSITION::default();
        unsafe { RegCreateKeyExW(self.0, &HSTRING::from(name), None, None, REG_OPTION_VOLATILE, KEY_WRITE, None, &mut h, Some(&mut disp)) }.ok().ok()?;
        drop(Key(h));
        Some(disp == REG_CREATED_NEW_KEY)
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

/// What one look at a session key found.
#[derive(Debug, PartialEq)]
enum Look {
    /// userinit has not marked the key for the sign-in after `since` yet.
    Early,
    /// Both marks are there: `put` when this look made one, `past` once Explorer is past its check.
    Marked { put: bool, past: bool },
}

/// Put the startup marks into the session key `base` once userinit has marked it after `since`
/// (a FILETIME): a fresh sign-in.
fn look(base: &str, since: u64) -> Look {
    let Some(key) = Key::open(HKEY_CURRENT_USER, base) else { return Look::Early };
    if key.written("UserInitHasBeenRun").is_none_or(|t| t < since) {
        return Look::Early;
    }
    let mut put = false;
    for m in MARKS {
        match key.put_volatile(m) {
            Some(new) => put |= new,
            None => return Look::Early,
        }
    }
    let past = key.written("DesktopSwitchCompleted").is_some_and(|t| t >= since);
    Look::Marked { put, past }
}

/// True once Explorer in `session` has finished its desktop switch (`DesktopSwitchCompleted`),
/// so the shell and AppModel / UWP host are ready for packaged and WinUI 3 apps.
pub fn desktop_ready(session: u32) -> bool {
    Key::open(HKEY_CURRENT_USER, &format!(r"{SESSION_INFO}\{session}"))
        .is_some_and(|k| k.written("DesktopSwitchCompleted").is_some())
}

/// Watch, until `deadline`, for the child session that signs in after `since` (a FILETIME) and
/// keep the user's startup apps out of it; the session id once its Explorer is past its check.
pub fn skip_startup(since: u64, deadline: Duration) -> std::thread::JoinHandle<Option<u32>> {
    std::thread::spawn(move || {
        let t = Instant::now();
        let mut held: Option<(u32, Instant)> = None;
        let mut past: Option<Instant> = None;
        let mut resets = 0;
        while t.elapsed() < deadline {
            if let Some(s) = held.map(|(s, _)| s).or_else(crate::child::session_id)
                && let Look::Marked { put, past: p } = look(&format!(r"{SESSION_INFO}\{s}"), since)
            {
                if held.is_none() {
                    held = Some((s, Instant::now()));
                    crate::log!("child session {s}: startup marks put in");
                } else if put {
                    resets += 1;
                    crate::log!("child session {s}: Windows reset the session key; startup marks put back");
                }
                if p {
                    past.get_or_insert_with(Instant::now);
                }
            }
            if past.is_some_and(|p| p.elapsed() >= KEEP_AFTER_CHECK) || held.is_some_and(|(_, at)| at.elapsed() >= KEEP_AT_MOST) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let Some((s, _)) = held else {
            crate::log!("child session: no fresh sign-in seen in {} s", deadline.as_secs());
            return None;
        };
        match past {
            Some(_) => crate::log!("child session {s}: its Explorer passed its startup check with the marks in ({resets} resets)"),
            None => crate::log!("child session {s}: marks kept {} s; Explorer gave no sign of its check ({resets} resets)", t.elapsed().as_secs()),
        }
        past.map(|_| s)
    })
}

/// The program a Run key command starts, as a lowercase file name.
pub fn command_exe(cmd: &str) -> Option<String> {
    let cmd = cmd.trim();
    let path = if let Some(rest) = cmd.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else if let Some(i) = cmd.to_ascii_lowercase().find(".exe") {
        &cmd[..i + 4]
    } else {
        cmd.split_whitespace().next().unwrap_or("")
    };
    let name = path.rsplit(['\\', '/']).next().unwrap_or("").trim().to_lowercase();
    (!name.is_empty()).then_some(name)
}

/// Programs of the user's and the machine's Run keys.
fn run_key_exes() -> Vec<String> {
    let mut out = Vec::new();
    for (root, path) in [
        (HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Run"),
        (HKEY_LOCAL_MACHINE, r"Software\Microsoft\Windows\CurrentVersion\Run"),
        (HKEY_LOCAL_MACHINE, r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Run"),
    ] {
        let mut h = HKEY::default();
        if unsafe { RegOpenKeyExW(root, &HSTRING::from(path), Some(0), KEY_READ, &mut h) }.is_err() {
            continue;
        }
        for i in 0.. {
            let mut name = [0u16; 512];
            let mut name_len = name.len() as u32;
            let mut data = vec![0u8; 4096];
            let mut data_len = data.len() as u32;
            let r = unsafe {
                windows::Win32::System::Registry::RegEnumValueW(
                    h,
                    i,
                    Some(windows::core::PWSTR(name.as_mut_ptr())),
                    &mut name_len,
                    None,
                    None,
                    Some(data.as_mut_ptr()),
                    Some(&mut data_len),
                )
            };
            if r.is_err() {
                break;
            }
            let wide: Vec<u16> = data[..data_len as usize].chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).take_while(|c| *c != 0).collect();
            if let Some(exe) = command_exe(&String::from_utf16_lossy(&wide)) {
                out.push(exe);
            }
        }
        unsafe {
            let _ = RegCloseKey(h);
        }
    }
    out
}

/// Run-key programs of the user running in `session`.
pub fn startup_apps_in(session: u32) -> Vec<String> {
    let exes = run_key_exes();
    let mut found: Vec<String> = crate::win::running_processes()
        .into_iter()
        .filter(|(pid, name)| exes.contains(&name.to_lowercase()) && crate::win::session_of(*pid) == Some(session))
        .map(|(_, name)| name)
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The name of cua-mcp's agent task, before the instance name.
pub const AGENT_TASK_PREFIX: &str = "cua-mcp child agent ";

fn task_name(inst: &Instance) -> String {
    format!("{AGENT_TASK_PREFIX}{}", inst.name)
}

/// Start the session agent of `inst` in `session` through a Task Scheduler task of this user.
pub fn start_agent(session: u32, inst: &Instance) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let args = format!("session-agent --instance {} --data-dir \"{}\"", inst.name, crate::config::data_dir().display());
    let name = task_name(inst);
    // COM on a thread of its own: the caller's apartment is not ours to choose.
    std::thread::spawn(move || run_task(&name, &exe, &args, session)).join().map_err(|_| "the task thread failed".to_string())?
}

fn run_task(name: &str, exe: &std::path::Path, args: &str, session: u32) -> Result<(), String> {
    fn e(what: &'static str) -> impl Fn(windows::core::Error) -> String {
        move |err| format!("Task Scheduler ({what}): {err}")
    }
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().map_err(e("COM"))?;
    let svc: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }.map_err(e("service"))?;
    let none = VARIANT::default();
    unsafe { svc.Connect(&none, &none, &none, &none) }.map_err(e("connect"))?;
    let folder = unsafe { svc.GetFolder(&BSTR::from("\\")) }.map_err(e("folder"))?;
    let def = unsafe { svc.NewTask(0) }.map_err(e("new task"))?;
    unsafe {
        let s = def.Settings().map_err(e("settings"))?;
        s.SetDisallowStartIfOnBatteries(VARIANT_FALSE).map_err(e("settings"))?;
        s.SetStopIfGoingOnBatteries(VARIANT_FALSE).map_err(e("settings"))?;
        s.SetExecutionTimeLimit(&BSTR::from("PT0S")).map_err(e("settings"))?;
        s.SetMultipleInstances(TASK_INSTANCES_PARALLEL).map_err(e("settings"))?;
        s.SetHidden(VARIANT_TRUE).map_err(e("settings"))?;
        let p = def.Principal().map_err(e("principal"))?;
        p.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN).map_err(e("principal"))?;
        p.SetRunLevel(TASK_RUNLEVEL_LUA).map_err(e("principal"))?;
        let action: IExecAction = def.Actions().and_then(|a| a.Create(TASK_ACTION_EXEC)).and_then(|a| a.cast()).map_err(e("action"))?;
        action.SetPath(&BSTR::from(exe.as_os_str().to_string_lossy().as_ref())).map_err(e("action"))?;
        action.SetArguments(&BSTR::from(args)).map_err(e("action"))?;
        if let Some(dir) = exe.parent() {
            action.SetWorkingDirectory(&BSTR::from(dir.as_os_str().to_string_lossy().as_ref())).map_err(e("action"))?;
        }
    }
    let task = unsafe { folder.RegisterTaskDefinition(&BSTR::from(name), &def, TASK_CREATE_OR_UPDATE.0, &none, &none, TASK_LOGON_INTERACTIVE_TOKEN, &none) }
        .map_err(e("register"))?;
    let run = unsafe { task.RunEx(&none, TASK_RUN_USE_SESSION_ID.0, session as i32, &BSTR::new()) };
    crate::log!("child session {session}: agent task started: {:?}", run.as_ref().map(|_| ()));
    run.map(|_| ()).map_err(e("run"))
}

const LOGOFF_TASK_NAME: &str = "cua-mcp child logoff";

fn delete_task(name: &str) {
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return;
        }
        let none = VARIANT::default();
        if let Ok(svc) = CoCreateInstance::<_, ITaskService>(&TaskScheduler, None, CLSCTX_INPROC_SERVER)
            && svc.Connect(&none, &none, &none, &none).is_ok()
            && let Ok(folder) = svc.GetFolder(&BSTR::from("\\"))
        {
            let _ = folder.DeleteTask(&BSTR::from(name), 0);
        }
    }
}

/// Remove the agent's task once the agent runs.
pub fn forget_agent_task(inst: &Instance) {
    let name = task_name(inst);
    let _ = std::thread::spawn(move || delete_task(&name)).join();
}

/// Run a one-shot `session-logoff` helper inside `session` through Task Scheduler so an orphaned
/// child session (whose agent already exited) still logs off cleanly without elevation.
pub fn start_logoff(session: u32) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let args = format!("session-logoff --session {session}");
    let res = std::thread::spawn(move || run_task(LOGOFF_TASK_NAME, &exe, &args, session))
        .join()
        .map_err(|_| "the logoff task thread failed".to_string())?;
    let _ = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(3));
        delete_task(LOGOFF_TASK_NAME);
    });
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_startup_marks_come_back_after_windows_resets_the_session_key() {
        let root = format!(r"Software\cua-mcp-test-{}", std::process::id());
        let base = format!(r"{root}\SessionInfo\7");
        let exists = |name: &str| Key::open(HKEY_CURRENT_USER, &base).is_some_and(|k| k.written(name).is_some());
        let create = |path: &str| unsafe {
            let mut h = HKEY::default();
            RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(path), None, None, REG_OPTION_VOLATILE, KEY_WRITE, None, &mut h, None).ok().unwrap();
            let _ = RegCloseKey(h);
        };
        let reset = || unsafe { windows::Win32::System::Registry::RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(base.as_str())).ok().unwrap() };
        let since = crate::win::now_filetime();
        assert_eq!(look(&base, since), Look::Early, "no session key yet");
        create(&base);
        create(&format!(r"{base}\UserInitHasBeenRun"));
        assert_eq!(look(&base, since + 600_000_000), Look::Early, "userinit ran before the sign-in we wait for");
        assert!(!exists(MARKS[0]) && !exists(MARKS[1]));
        assert_eq!(look(&base, since), Look::Marked { put: true, past: false });
        assert!(exists(MARKS[0]) && exists(MARKS[1]));
        assert_eq!(look(&base, since), Look::Marked { put: false, past: false });
        // Early in a sign-in Windows deletes the session key with all its keys and makes it again.
        reset();
        assert_eq!(look(&base, since), Look::Early, "the key is gone");
        assert!(Key::open(HKEY_CURRENT_USER, &base).is_none(), "a look never makes the session key itself");
        create(&base);
        assert_eq!(look(&base, since), Look::Early, "userinit has not marked the new key yet");
        create(&format!(r"{base}\UserInitHasBeenRun"));
        assert_eq!(look(&base, since), Look::Marked { put: true, past: false });
        assert!(exists(MARKS[0]) && exists(MARKS[1]));
        create(&format!(r"{base}\DesktopSwitchCompleted"));
        assert_eq!(look(&base, since), Look::Marked { put: false, past: true });
        unsafe {
            let _ = windows::Win32::System::Registry::RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(root.as_str()));
        }
    }

    #[test]
    fn a_run_key_command_names_the_program_it_starts() {
        for (cmd, exe) in [
            (r#""C:\Program Files\Docker\Docker\Docker Desktop.exe" -Autostart"#, Some("docker desktop.exe")),
            (r"C:\WINDOWS\system32\SecurityHealthSystray.exe", Some("securityhealthsystray.exe")),
            (r"C:\Program Files\Everything\Everything.exe -startup", Some("everything.exe")),
            (r#""C:\Users\u\AppData\Local\Discord\Update.exe" --processStart Discord.exe"#, Some("update.exe")),
            ("rundll32.exe shell32.dll,Control_RunDLL", Some("rundll32.exe")),
            ("  ", None),
        ] {
            assert_eq!(command_exe(cmd).as_deref(), exe, "{cmd}");
        }
    }
}

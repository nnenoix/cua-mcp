//! Starting apps (parked, shown, unseen, packaged) and waiting for the window a start opens.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    ResumeThread, STARTF_USEPOSITION, STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_DocumentControlTypeId};
use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use super::{DesktopDriver, ensure_mta, events, input, isolate_env, users_desktop};
use crate::engine::{Kind, TargetInfo, is_app_id};
use crate::win;

/// How long a launched app's windows are held off the screen and kept from the foreground.
const LAUNCH_GUARD: Duration = Duration::from_secs(10);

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

impl DesktopDriver {
    /// Start an app normally, in front: the child session desktop is never on the user's screen.
    pub(super) fn launch_shown(&self, app: &str, args: &str) -> Result<TargetInfo, String> {
        let exe = resolve_exe(app).ok_or_else(|| format!("cannot find '{app}'"))?;
        let conflict = isolate_env::another_instance_running(&exe, &mut self.launched_pids.lock().unwrap());
        let plan = isolate_env::plan(&exe, args, conflict, &crate::config::data_dir());
        isolate_env::prepare(&plan);
        let env = plan.env.as_deref().map(isolate_env::env_block);
        let si = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
        let before_wins = snapshot_app_windows();
        let start = || {
            let pid = spawn_with_env(&exe, &plan.args, &si, PROCESS_CREATION_FLAGS(0), env.as_deref())?;
            self.launched_pids.lock().unwrap().insert(pid);
            Ok(pid)
        };
        let h = wait_window_restarting(start()?, &exe, &before_wins, true, start)?;
        let real_pid = win::content_pid(h);
        let app_name = resolved_app_name(real_pid, &exe);
        if real_pid != 0 && !app_name.eq_ignore_ascii_case("applicationframehost.exe") {
            self.launched_pids.lock().unwrap().insert(real_pid);
        }
        let _ = input::bring_to_front(h);
        let handle = win::handle_of(h);
        self.launched.lock().unwrap().insert(handle.clone());
        if let Some(note) = launch_note(&plan, &app_name) {
            self.launch_notes.lock().unwrap().insert(handle.clone(), note);
        }
        Ok(TargetInfo { kind: Kind::Window, handle, title: win::title(h), app: app_name })
    }

    /// Chromium (Electron apps, VS Code, Teams) builds its accessibility tree only once a UI
    /// Automation client asks, and builds it in the background: hold a launch until its web
    /// content is in the tree, so the first element list shows the app rather than a bare frame.
    pub(super) fn wait_web_content(&self, h: HWND) {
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
            let n = self.elements_of(&handle, false).map(|(v, _)| v.len()).unwrap_or(0);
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
            let n = self.elements_of(&handle, false).map(|(v, _)| v.len()).unwrap_or(0);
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
    pub(super) fn launch_packaged(&self, app_id: &str, args: &str) -> Result<TargetInfo, String> {
        use windows::Win32::System::Com::CLSCTX_LOCAL_SERVER;
        use windows::Win32::UI::Shell::{ACTIVATEOPTIONS, AO_NOERRORUI, AO_NOSPLASHSCREEN, ApplicationActivationManager, IApplicationActivationManager};
        let before = events::before_launch();
        let before_wins = snapshot_app_windows();
        let activate = || -> Result<u32, String> {
            let pid = unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let m: IApplicationActivationManager =
                    CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER).map_err(|e| format!("activation manager: {e}"))?;
                m.ActivateApplication(&HSTRING::from(app_id), &HSTRING::from(args), ACTIVATEOPTIONS(AO_NOERRORUI.0 | AO_NOSPLASHSCREEN.0))
                    .map_err(|e| format!("start {app_id}: {e}"))?
            };
            self.launched_pids.lock().unwrap().insert(pid);
            Ok(pid)
        };
        let pid = activate()?;
        let pid_path = win::process_path(pid);
        let pkg_root = win::uwp_package_root(&pid_path);
        if self.real_input {
            let h = wait_window_restarting(pid, app_id, &before_wins, true, activate)?;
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

    pub(super) fn launch_parked(&self, app: &str, args: &str) -> Result<TargetInfo, String> {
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
        let pi = spawn_process(&exe, args, &si, BELOW_NORMAL_PRIORITY_CLASS | CREATE_SUSPENDED, None)?;
        let pid = pi.dwProcessId;
        events::guard(pid, before, LAUNCH_GUARD);
        // Ensure the winevents thread has installed the per-PID and foreground hooks before the process runs.
        let _ = events::flush(Duration::from_millis(500));
        unsafe {
            let _ = ResumeThread(pi.hThread);
            let _ = CloseHandle(pi.hThread);
            let _ = CloseHandle(pi.hProcess);
        }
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
    pub(super) fn launch_unseen(&self, app: &str, args: &str) -> Result<TargetInfo, String> {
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
        if let Some(note) = launch_note(&plan, &app_name) {
            self.launch_notes.lock().unwrap().insert(handle.clone(), note);
        }
        Ok(TargetInfo { kind: Kind::Window, handle, title: win::title(h), app: app_name })
    }
}

/// The launch note plus the app's loopback CDP port: Chromium opens DevTools before its first window.
fn launch_note(plan: &isolate_env::IsolatedPlan, app: &str) -> Option<String> {
    let port = plan.devtools_port_file.as_deref().and_then(|f| crate::web::app_cdp::endpoint_from_port_file(f, app)).map(|ep| ep.port);
    plan.launch_note(port)
}

/// Start `exe` with `args` in its own folder, as Explorer does (some apps, Qt ones among them,
/// find their parts only from there); returns raw `PROCESS_INFORMATION` (caller closes handles).
fn spawn_process(exe: &str, args: &str, si: &STARTUPINFOW, flags: PROCESS_CREATION_FLAGS, env: Option<&[u16]>) -> Result<PROCESS_INFORMATION, String> {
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
    }
    Ok(pi)
}

fn spawn_with_env(exe: &str, args: &str, si: &STARTUPINFOW, flags: PROCESS_CREATION_FLAGS, env: Option<&[u16]>) -> Result<u32, String> {
    let pi = spawn_process(exe, args, si, flags, env)?;
    unsafe {
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(pi.dwProcessId)
}

/// Windows starts a packaged app on the user's own desktop whoever asks: asked from any other
/// desktop (the hidden one of `target isolate`), it would show up in front of the user.
pub(super) fn packaged_refusal(desktop: &str) -> Option<String> {
    (!users_desktop(desktop)).then(|| {
        "a packaged app (app id) is started by Windows on the user's own desktop, so the hidden desktop cannot hold it; use isolate: \"child\" (the child session) or target launch, which parks it".to_string()
    })
}

fn snapshot_app_windows() -> HashSet<isize> {
    win::app_windows().into_iter().map(|h| h.0 as isize).collect()
}

pub(super) fn resolved_app_name(real_pid: u32, fallback_exe: &str) -> String {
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

pub(super) fn is_own_console_window(h: HWND) -> bool {
    let exe = win::exe_name(&win::process_path(win::pid_of(h)));
    is_own_console_window_meta(&exe, &win::title(h))
}

/// True when a Chromium command line belongs to cua-mcp's own parked agent browser profile.
fn is_agent_browser_cmdline(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("chrome-profile") && lower.contains("cua-mcp")
}

pub(super) fn is_parked_agent_browser(h: HWND) -> bool {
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
pub(super) fn cleanup_isolated_package_in_session(pkg_root: &str) {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    let still_open = win::app_windows()
        .into_iter()
        .any(|w| win::uwp_package_root(&win::process_path(win::content_pid(w))).as_deref() == Some(pkg_root));
    if still_open {
        return;
    }
    let mine = win::current_session();
    let me = std::process::id();
    let mut pkg_pids = Vec::new();
    let mut frame_host_pids = Vec::new();
    for (p, name) in win::running_processes() {
        if p == me || win::session_of(p) != Some(mine) {
            continue;
        }
        if name == "applicationframehost.exe" {
            frame_host_pids.push(p);
            continue;
        }
        let path = win::process_path(p);
        if win::uwp_package_root(&path).as_deref() == Some(pkg_root) {
            pkg_pids.push(p);
        }
    }
    if pkg_pids.is_empty() {
        return;
    }
    // Minimized windows are omitted from `app_windows()`; do not reap a package that is still minimized.
    let has_minimized = pkg_pids.iter().any(|&p| win::windows_of(p).into_iter().any(win::is_minimized))
        || frame_host_pids.iter().any(|&fp| {
            win::windows_of(fp)
                .into_iter()
                .any(|w| win::is_minimized(w) && pkg_pids.contains(&win::content_pid(w)))
        });
    if has_minimized {
        return;
    }
    for p in pkg_pids {
        unsafe {
            if let Ok(hp) = OpenProcess(PROCESS_TERMINATE, false, p) {
                let _ = TerminateProcess(hp, 0);
                let _ = CloseHandle(hp);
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

/// A top-level window of a launched process tree: what tells a stub from an app window.
#[derive(Clone, Debug)]
struct TreeWindow {
    class: String,
    visible: bool,
    /// Its process runs from a Store package (WindowsApps).
    packaged: bool,
}

/// Hidden helper windows a process makes by itself, before or without any window of the app.
const STUB_CLASSES: [&str; 3] = ["GDI+ Hook Window Class", "IME", "MSCTFIME UI"];

/// Whether a launch whose wait for a window ran out is started once more. The first start of Store
/// Notepad in a fresh child session leaves only its hidden packaged `/SESSION` process; a second
/// start opens the window. A visible window, a classic app, no window or a second try: no.
fn restart_after_stub(restarts: u32, tree: &[TreeWindow]) -> bool {
    restarts == 0
        && tree.iter().any(|w| w.packaged && w.class == "GDI+ Hook Window Class")
        && tree.iter().all(|w| !w.visible && STUB_CLASSES.contains(&w.class.as_str()))
}

fn tree_windows(pid: u32) -> Vec<TreeWindow> {
    let mut pids = descendant_pids(pid, &win::processes_with_parents());
    pids.insert(pid);
    win::windows_of_any(&pids)
        .into_iter()
        .map(|h| TreeWindow {
            class: win::class(h),
            visible: unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h).as_bool() },
            packaged: win::uwp_package_root(&win::process_path(win::pid_of(h))).is_some(),
        })
        .collect()
}

/// `wait_window`, starting the app once more (`restart` gives the new pid) when the first start
/// left only a stub by the deadline.
fn wait_window_restarting(
    pid: u32,
    exe: &str,
    before_wins: &HashSet<isize>,
    isolated: bool,
    mut restart: impl FnMut() -> Result<u32, String>,
) -> Result<HWND, String> {
    let (mut pid, mut restarts) = (pid, 0);
    loop {
        match wait_window(pid, exe, before_wins, isolated) {
            Err(_) if restart_after_stub(restarts, &tree_windows(pid)) => {
                crate::log!("launch: {exe} (pid {pid}) left only a hidden stub; starting it once more");
                pid = restart()?;
                restarts += 1;
            }
            done => return done,
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::actions::normalize_crlf;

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

    #[test]
    fn a_launch_that_left_only_a_packaged_stub_is_started_once_more_and_nothing_else_is() {
        let w = |class: &str, visible: bool, packaged: bool| TreeWindow { class: class.into(), visible, packaged };
        // Cold Store Notepad in a fresh child session: the packaged /SESSION process and its helpers only.
        let stub = [w("GDI+ Hook Window Class", false, true), w("IME", false, true), w("MSCTFIME UI", false, false)];
        assert!(restart_after_stub(0, &stub));
        assert!(!restart_after_stub(1, &stub), "started once more at most");
        let mut opened = stub.to_vec();
        opened.push(w("Notepad", true, true));
        assert!(!restart_after_stub(0, &opened), "the app window is there");
        assert!(!restart_after_stub(0, &[w("GDI+ Hook Window Class", false, false), w("IME", false, false)]), "a classic app that is slow to show");
        assert!(!restart_after_stub(0, &[w("GDI+ Hook Window Class", false, true), w("ApplicationFrameWindow", false, true)]), "a hidden app frame");
        assert!(!restart_after_stub(0, &[w("IME", false, true)]), "no stub of a packaged app");
        assert!(!restart_after_stub(0, &[]), "no window at all");
    }
}

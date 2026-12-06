//! Linux Chrome / Chromium launcher: supports both `--headless=new` and `ChromeMode::Parked`
//! running a full real Chrome window inside a dedicated private `Xvfb :N` display (zero windows
//! on the user's desktop, zero focus steal, automatic process-group + Xvfb teardown on Drop).

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::{ChromeMode, Config};

pub struct Chrome {
    pub pid: u32,
    pub port: u16,
    pub ws_path: String,
    pub mode: ChromeMode,
    child: Option<Child>,
    xvfb: Option<XvfbGuard>,
}

struct XvfbGuard {
    display: String,
    child: Child,
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Chrome {
    fn drop(&mut self) {
        crate::win::kill_process_group(self.pid);
        if let Some(mut c) = self.child.take() {
            let deadline = Instant::now() + Duration::from_millis(600);
            while Instant::now() < deadline {
                if c.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            crate::win::kill_process_group_hard(self.pid);
            let _ = c.kill();
            let _ = c.wait();
        }
        drop(self.xvfb.take());
    }
}

pub(crate) fn spawn_private_xvfb(width: u32, height: u32) -> Result<(String, Child), String> {
    let base = 90 + (std::process::id() % 90);
    for off in 0..80 {
        let num = base + off;
        let disp = format!(":{num}");
        let sock = PathBuf::from(format!("/tmp/.X11-unix/X{num}"));
        let lock = PathBuf::from(format!("/tmp/.X{num}-lock"));
        // Probe x11rb::connect too: when /tmp/.X11-unix is read-only (e.g. WSLg or sandboxed containers),
        // Xvfb listens on the Linux abstract socket `@/tmp/.X11-unix/X{num}` with no filesystem entry.
        if sock.exists() || lock.exists() || x11rb::connect(Some(&disp)).is_ok() {
            continue;
        }
        let mut child = Command::new("Xvfb")
            .args([&disp, "-screen", "0", &format!("{width}x{height}x24"), "-nolisten", "tcp", "-ac"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("start Xvfb: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if x11rb::connect(Some(&disp)).is_ok() {
                return Ok((disp, child));
            }
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    Err("could not start private Xvfb display (is Xvfb installed?)".into())
}

fn find_on_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn find_chrome(cfg: &Config) -> Option<PathBuf> {
    if let Some(p) = &cfg.chrome_path {
        let p = PathBuf::from(p);
        return p.exists().then_some(p);
    }
    for name in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "brave-browser",
    ] {
        if let Some(p) = find_on_path(name) {
            return Some(p);
        }
    }
    for abs in [
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/snap/bin/chromium",
        "/usr/bin/microsoft-edge",
    ] {
        let p = PathBuf::from(abs);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

pub fn profile_dir() -> PathBuf {
    crate::config::data_dir().join("chrome-profile")
}

pub fn web_desktop(pid: u32) -> String {
    format!("cua-web-{pid}")
}

pub fn prepare_profile(profile: &Path) -> Result<(), String> {
    std::fs::create_dir_all(profile).map_err(|e| format!("profile folder: {e}"))
}

pub fn launch(cfg: &Config) -> Result<Chrome, String> {
    let exe = find_chrome(cfg).ok_or("Chrome or Chromium not found; install google-chrome/chromium or set chrome_path in config.json")?;
    let profile = profile_dir();
    prepare_profile(&profile)?;
    let port_file = profile.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&port_file);

    let mut effective_mode = cfg.chrome_mode;
    let xvfb = if effective_mode == ChromeMode::Parked {
        match spawn_private_xvfb(1280, 900) {
            Ok((display, child)) => Some(XvfbGuard { display, child }),
            Err(e) => {
                crate::log!("chrome: {e}; falling back to headless=new");
                effective_mode = ChromeMode::Headless;
                None
            }
        }
    } else {
        None
    };

    let mut args: Vec<String> = vec![
        "--remote-debugging-port=0".into(),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-backgrounding-occluded-windows".into(),
        "--disable-renderer-backgrounding".into(),
        "--disable-background-timer-throttling".into(),
        "--disable-blink-features=AutomationControlled".into(),
        "--disable-features=Translate,MediaRouter,OptimizationHints".into(),
        "--disable-session-crashed-bubble".into(),
        "--hide-crash-restore-bubble".into(),
        "--disable-hang-monitor".into(),
        "--disable-dev-shm-usage".into(),
        "--disable-crash-reporter".into(),
        "--password-store=basic".into(),
        "--use-mock-keychain".into(),
        "--window-size=1280,900".into(),
    ];
    if crate::win::is_elevated() {
        args.push("--no-sandbox".into());
    }
    match effective_mode {
        ChromeMode::Headless => {
            args.push("--headless=new".into());
            args.push("about:blank".into());
        }
        ChromeMode::Parked => {
            args.push("--window-position=0,0".into());
            args.push("about:blank".into());
        }
    }

    let mut cmd = Command::new(&exe);
    cmd.args(&args)
        .current_dir(&profile)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(ref x) = xvfb {
        cmd.env("DISPLAY", &x.display);
        cmd.env_remove("WAYLAND_DISPLAY");
    }
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 5);
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|e| format!("start {}: {e}", exe.display()))?;
    let pid = child.id();
    crate::log!(
        "chrome pid {pid} mode {:?} (xvfb={:?}): {}",
        effective_mode,
        xvfb.as_ref().map(|x| x.display.as_str()),
        exe.display()
    );
    let (port, ws_path) = match wait_port_file(&port_file, Duration::from_secs(20)) {
        Ok(v) => v,
        Err(e) => {
            let mut tmp = Chrome { pid, port: 0, ws_path: String::new(), mode: effective_mode, child: Some(child), xvfb };
            drop(tmp.child.take());
            drop(tmp);
            return Err(e);
        }
    };
    Ok(Chrome { pid, port, ws_path, mode: effective_mode, child: Some(child), xvfb })
}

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

pub fn user_profiles(cfg: &Config) -> Vec<PathBuf> {
    if let Some(d) = &cfg.user_chrome_dir {
        return vec![PathBuf::from(d)];
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return Vec::new() };
    let cfg_dir = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    vec![
        cfg_dir.join("google-chrome"),
        cfg_dir.join("chromium"),
        cfg_dir.join("microsoft-edge"),
        cfg_dir.join("BraveSoftware").join("Brave-Browser"),
    ]
}

pub const USER_HOWTO: &str = "your Chrome does not allow remote debugging: open chrome://inspect/#remote-debugging in it and turn \
remote debugging on (Chrome 144+), or install the MV3 bridge (`cua-mcp extension install`)";

fn profile_in_use(profile: &Path) -> bool {
    let needle = profile.to_string_lossy().into_owned();
    for (pid, name) in crate::win::running_processes() {
        if !name.contains("chrome") && !name.contains("chromium") && !name.contains("edge") && !name.contains("brave") {
            continue;
        }
        if crate::win::command_line(pid).is_some_and(|cl| cl.contains(&needle)) {
            return true;
        }
    }
    false
}

pub fn launch_login(cfg: &Config, url: Option<&str>) -> Result<(), String> {
    let exe = find_chrome(cfg).ok_or("Chrome or Chromium not found; set chrome_path in config.json")?;
    let profile = profile_dir();
    if profile_in_use(&profile) {
        return Err(format!(
            "the hidden agent browser is currently running with {} — close active agent tabs before running `cua-mcp browser login`",
            profile.display()
        ));
    }
    prepare_profile(&profile)?;
    let mut cmd = Command::new(&exe);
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
    }

    #[test]
    fn a_configured_profile_is_the_only_one_looked_at() {
        let cfg = Config { user_chrome_dir: Some("/tmp/my-chrome".into()), ..Config::default() };
        assert_eq!(user_profiles(&cfg), vec![PathBuf::from("/tmp/my-chrome")]);
    }
}

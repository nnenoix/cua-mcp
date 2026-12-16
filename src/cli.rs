//! Command line: which role this process plays.

use std::sync::Arc;

use crate::config::Config;
use crate::engine::{Drivers, Engine};
use crate::master::Instance;

pub const USAGE: &str = "usage: cua-mcp [stdio | serve-stdio | master | restart | doctor | logs | trace | child ... | extension install | browser login [url] | session-agent | token | --version]
  (no args) / stdio   MCP over stdio, proxied to the shared detached master (started on demand)
  serve-stdio         MCP over stdio served in this process (no master, no child session)
  master              the shared master: named pipe + Streamable HTTP on 127.0.0.1
  restart             gracefully restart the detached master via WMI/breakaway (live proxies reconnect)
  doctor              diagnose Windows 11 environment, Chrome/Edge, MV3 bridge, master, child session and logs
  logs [--tail N] [--errors] [--slow MS]
                      inspect recent tool call traces from logs/tools.jsonl with latency stats
  trace [--last N] [--out trace.html]
                      render a self-contained HTML Flight Recorder timeline from logs/tools.jsonl
  extension install   write the silent MV3 Chrome/Edge bridge (no debugger banner) and register
                      its Native Messaging host (--id <ext_id> adds an extra extension id)
  browser login [url] open the persistent agent Chrome profile visibly once so you can sign in to
                      your sites; close it when done and hidden agent tabs keep the session
  child status        is the child session (for target isolate) enabled, and its session id
  child enable        enable child sessions on this PC (one UAC prompt)
  child probe [secs]  connect the child session from this process, report, disconnect
  child probe --dry   load the Remote Desktop control and apply its settings, no connection
  child login         type your Windows password once into Windows' own window; Windows keeps it and
                      the child session signs in by itself from then on (--window: sign in inside the
                      session's own sign-in screen instead; --hold <min>: keep the connection that long)
  child forget        remove the saved password
  child logoff        log off an active/orphaned background child session immediately
  child gpu-status    check Windows RDP hardware GPU policy for child sessions
  child gpu-enable    enable hardware GPU policy for child sessions (one UAC prompt)
  cdp                 list local Electron/CEF loopback CDP endpoints (e.g. Steam, VS Code)
  auth allow <host>   allow password entry/generation on <host> without elicitation (config.json)
  auth remove <host>  remove <host> from auth_allowlist
  auth list           show auth_allowlist and saved hosts in passwords.json
  upload allow <dir>  allow uploading files from <dir> without elicitation (config.json)
  upload remove <dir> remove <dir> from upload_allowlist
  upload list         show upload_allowlist
  net allow <host>    allow non-GET net fetch on <host> without elicitation (config.json)
  net remove <host>   remove <host> from net_write_allowlist
  net list            show net_write_allowlist
  eval allow|deny <host>  manage page JavaScript permissions
  eval list           show eval_allowlist
  captcha allow [id]  allow CAPTCHA interaction for the whole lifetime of live session(s)
  captcha revoke [id] revoke CAPTCHA permission from live session(s)
  captcha list        show live sessions and their CAPTCHA permission state
  workers [1..12]     show or set concurrent workers_limit in config.json (hot-reloaded within 2s; auto-capped to 2 during games)
  uiaccess            print current process integrity level and UIAccess status
  session-agent       helper where target isolate runs apps (hidden desktop or child session)
  native-host         Chrome Native Messaging host (also started automatically by Chrome)
  token               print the Streamable HTTP url and bearer token
env (read by the client, passed on to the master it starts): CUA_INSTANCE (pipe name, default cua-mcp),
     CUA_DATA_DIR, CUA_HTTP_PORT, CUA_CHROME_MODE=parked|headless, CUA_CHROME_PATH, CUA_USER_CHROME_DIR,
     CUA_NET_ALLOW=a.com,b.org, CUA_SESSION_SYNC_ALLOW=localhost,myadmin.com, CUA_HUD=0|1,
     CUA_HUD_STYLE=blue|violet|amber, CUA_GAMES=x.exe,y.exe, CUA_CAPTURE=print|gdi|wgc,
     CUA_ISOLATE=desktop|child, CUA_LAUNCH_ISOLATED=0|1, CUA_CHILD_APPS=a.exe,b.exe, CUA_CHILD_IDLE_SECS=300,
     CUA_CHILD_SIZE=1600x900, CUA_CHILD_SCALE=100, CUA_STEALTH=0|1, CUA_BRIDGE_DETACH_SECS=60, CUA_AUTH_GRANT_SECS=600, CUA_WORKERS_LIMIT=2";

/// `session`: the master instance whose agent pipe serves `target isolate` (both modes); None without a master.
pub fn build_engine(cfg: Config, session: Option<Instance>) -> Arc<Engine> {
    crate::hud::init(cfg.hud, &cfg.games, &cfg.hud_style, cfg.hud_offscreen);
    let web_cfg = cfg.clone();
    let web: crate::engine::DriverFactory = Box::new(move || {
        crate::web::WebDriver::start(web_cfg.clone()).map(|d| d as Arc<dyn crate::engine::Driver>)
    });
    let user_cfg = cfg.clone();
    let user: crate::engine::DriverFactory = Box::new(move || crate::web::WebDriver::user_or_bridge(user_cfg.clone()));
    let desktop = match crate::desktop::DesktopDriver::new() {
        Ok(d) => Some(Arc::new(d) as Arc<dyn crate::engine::Driver>),
        Err(e) => {
            crate::log!("desktop driver unavailable: {e}");
            None
        }
    };
    let isolate = session.map(|i| crate::engine::Isolation { start: crate::agent::session_factory(i), child_enabled: crate::child::enabled });
    Engine::new_live(cfg, Drivers { web: Some(web), desktop, isolate, user: Some(user) })
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn flags(args: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == name
            && let Some(v) = args.get(i + 1)
        {
            out.push(v.clone());
            i += 2;
            continue;
        }
        i += 1;
    }
    out
}

/// First positional argument after optional subcommand `sub`, skipping `--flag <value>` pairs.
fn first_positional<'a>(args: &'a [String], sub: &str) -> Option<&'a str> {
    let mut i = usize::from(args.first().map(String::as_str) == Some(sub));
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--instance" || a == "--data-dir" {
            i += 2;
            continue;
        }
        if a.starts_with("--") {
            i += 1;
            continue;
        }
        return Some(a);
    }
    None
}

/// After `child login` signed in: start the agent there, report what runs, hold the connection if asked.
#[cfg(windows)]
fn signed_in_child(session: u32, inst: &Instance, hold: Option<std::time::Duration>, before: windows::Win32::Foundation::HWND) -> i32 {
    use std::time::{Duration, Instant};
    crate::child_logon::forget_agent_task(inst);
    std::thread::sleep(Duration::from_secs(2));
    let Some(pid) = crate::child::agents_in(session).first().copied() else {
        eprintln!("signed in, but the session agent did not start there in 60 s");
        return 1;
    };
    println!("the session agent runs there (pid {pid}) and waits for the master of instance {}", inst.name);
    match crate::child_logon::startup_apps_in(session).as_slice() {
        [] => println!("your startup apps stayed out of the child session"),
        apps => println!("these startup apps started in the child session: {}", apps.join(", ")),
    }
    if let Some(hold) = hold {
        crate::child::park_host();
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(before);
        }
        println!("holding the connection for {} min; the session stays unlocked", hold.as_secs() / 60);
        let t = Instant::now();
        while t.elapsed() < hold && crate::child::connected() {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    0
}

#[cfg(windows)]
fn child(args: &[String], inst: &Instance) -> i32 {
    match args.first().map(String::as_str) {
        Some("status") | None => {
            println!("child sessions enabled: {}", crate::child::enabled());
            println!("child session id: {}", crate::child::session_id().map_or("none".into(), |s| s.to_string()));
            println!("this session: {}", crate::win::current_session());
            0
        }
        Some("enable") => match crate::child::enable_with_uac() {
            Ok(()) => {
                println!("child sessions are enabled");
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        Some("enable-elevated") => match crate::child::enable_here() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        Some("gpu-status") => {
            let p = crate::child::gpu_policy();
            println!("child GPU hardware policy enabled: {}", p.hardware_enabled());
            println!("bEnumerateHWBeforeSW: {:?}", p.enumerate_hw_before_sw);
            println!("fEnableWddmDriver:    {:?}", p.enable_wddm_driver);
            0
        }
        Some("gpu-enable") => match crate::child::enable_gpu_with_uac() {
            Ok(()) => {
                println!("child session hardware GPU policy enabled (applies to new child sessions)");
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        Some("gpu-enable-elevated") => match crate::child::enable_gpu_here() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        Some("login") => {
            crate::log::init("child-login");
            if !crate::child::enabled() {
                eprintln!("child sessions are off; run `cua-mcp child enable` first");
                return 1;
            }
            // `--window`: the user signs in inside the session's own sign-in screen (nothing is saved).
            let window = args.iter().any(|a| a == "--window");
            let login = if window {
                println!("A window opens with the child session's sign-in screen (instance {}).", inst.name);
                println!("Sign in there with your Windows password; cua-mcp never sees it. The window closes after sign-in.");
                None
            } else {
                println!("Windows asks for your Windows password in its own window, once. Windows Credential Manager keeps it");
                println!("for cua-mcp and the child session signs in by itself from then on; cua-mcp never shows or logs it.");
                match crate::saved_login::prompt("Your Windows password, once: Windows keeps it so that cua-mcp's background session (the child session) signs in by itself.") {
                    Ok(l) => Some(l),
                    Err(e) => {
                        eprintln!("{e}");
                        return 1;
                    }
                }
            };
            // `--hold <minutes>`: keep the connection after the sign-in, so the session stays
            // unlocked for masters of this instance (Windows locks it when it disconnects).
            let hold = flag(args, "--hold").and_then(|m| m.parse::<u64>().ok()).map(|m| std::time::Duration::from_secs(m * 60));
            let before = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
            let opts = crate::child::Options { visible: window, ..crate::child::Options::from_env() };
            let wait = std::time::Duration::from_secs(if window { 300 } else { 120 });
            let r = crate::child::sign_in(opts, login.clone(), inst, wait);
            let code = match r {
                Ok((session, user)) => {
                    if let Some(l) = &login {
                        match crate::saved_login::save(l) {
                            Ok(()) => println!("the password is saved: the child session signs in by itself from now on (`cua-mcp child forget` removes it)"),
                            Err(e) => eprintln!("{e}"),
                        }
                    }
                    println!("signed in as {user} in child session {session}");
                    signed_in_child(session, inst, hold, before)
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            };
            crate::child::disconnect();
            std::thread::sleep(std::time::Duration::from_millis(500));
            code
        }
        Some("probe") => {
            crate::log::init("child-probe");
            let dry = args.iter().any(|a| a == "--dry");
            if !dry && !crate::child::enabled() {
                eprintln!("child sessions are off; run `cua-mcp child enable` first (or `child probe --dry`)");
                return 1;
            }
            let secs = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5u64);
            let t = std::time::Instant::now();
            let opts = crate::child::Options { dry, ..crate::child::Options::from_env() };
            match crate::child::connect(opts, crate::saved_login::load(), std::time::Duration::from_secs(60)) {
                Ok(()) => {
                    println!("connected in {} ms; child session id {:?}", t.elapsed().as_millis(), crate::child::session_id());
                    std::thread::sleep(std::time::Duration::from_secs(secs));
                    crate::child::disconnect();
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        Some("forget") => {
            if crate::saved_login::forget() {
                println!("the saved password is removed");
            } else {
                println!("no password was saved");
            }
            0
        }
        Some("logoff") => {
            crate::log::init("child-logoff");
            match crate::child::session_id() {
                None => {
                    println!("no active child session");
                    0
                }
                Some(s) => {
                    if crate::child::log_off(std::time::Duration::from_secs(20)) {
                        println!("child session {s} logged off");
                        0
                    } else {
                        eprintln!("child session {s} could not be logged off within 20 s");
                        1
                    }
                }
            }
        }
        Some(other) => {
            eprintln!("unknown child command '{other}'\n{USAGE}");
            2
        }
    }
}

fn instance_from(args: &[String]) -> Instance {
    let mut inst = Instance::from_env();
    if let Some(i) = args.iter().position(|a| a == "--instance")
        && let Some(n) = args.get(i + 1) {
            inst.name = n.clone();
        }
    inst
}

/// `wgc-capture <hwnd>`: one Windows.Graphics.Capture frame of the window to stdout, then exit,
/// which gives back the GPU memory the capture leaves behind.
#[cfg(windows)]
fn wgc_capture(hwnd: &str) -> i32 {
    use std::io::Write;
    let Ok(h) = hwnd.parse::<isize>() else {
        eprintln!("wgc-capture needs a window handle");
        return 2;
    };
    match crate::vision::capture::wgc_here(windows::Win32::Foundation::HWND(h as *mut core::ffi::c_void)) {
        Ok(f) => {
            let mut out = std::io::stdout().lock();
            if out.write_all(&crate::vision::capture::encode_frame(&f)).and_then(|_| out.flush()).is_err() {
                return 1;
            }
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

pub fn run(args: Vec<String>) -> i32 {
    #[cfg(windows)]
    crate::win::hold_mta();
    let inst = instance_from(&args);
    // Chrome launches Native Messaging hosts with `chrome-extension://<id>/` as argv[1].
    if args.first().is_some_and(|a| a.starts_with("chrome-extension://")) {
        return crate::web::bridge::run_native_host(&inst);
    }
    match args.first().map(String::as_str) {
        None | Some("stdio") => crate::master::run_proxy(&inst),
        Some("native-host") => crate::web::bridge::run_native_host(&inst),
        Some("extension") => {
            let sub = args.get(1).map(String::as_str);
            if matches!(sub, Some("install") | None) || sub.is_some_and(|s| s.starts_with("--")) {
                let extra = flags(&args[1..], "--id");
                match crate::web::bridge::install_extension(&extra) {
                    Ok(r) => {
                        println!("MV3 extension written to: {}", r.extension_dir.display());
                        println!("Extension ID:             {}", r.extension_id);
                        println!("Native host manifest:     {}", r.manifest_path.display());
                        println!("Registered for:           {}", r.registered_browsers.join(", "));
                        let mut auto_reloaded = false;
                        if let Ok(pipe) = crate::transport::pipe::Pipe::connect(&inst.pipe(), std::time::Duration::from_millis(500)) {
                            let req = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "cua/reload_extension", "params": {}});
                            if pipe.write_all(format!("{req}\n").as_bytes()).is_ok() {
                                let mut reader = std::io::BufReader::new(&pipe);
                                let mut line = String::new();
                                if std::io::BufRead::read_line(&mut reader, &mut line).is_ok()
                                    && let Ok(rep) = serde_json::from_str::<serde_json::Value>(&line)
                                    && rep["result"]["reloaded"].as_bool() == Some(true)
                                {
                                    auto_reloaded = true;
                                }
                            }
                        }
                        if auto_reloaded {
                            println!("Live Chrome extension reloaded automatically to v{}.", crate::web::bridge::EXTENSION_VERSION);
                        } else {
                            println!("Next step in Chrome/Edge: open chrome://extensions, enable Developer mode, click 'Load unpacked' (or Reload ↻ if already installed), and select {}", r.extension_dir.display());
                        }
                        println!("Zero Allow dialogs forever (no chrome://inspect/#remote-debugging needed). Optional: add --silent-debugger-extension-api to Chrome's shortcut to also hide the slim debugging bar while an agent tab is attached.");
                        0
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        1
                    }
                }
            } else {
                eprintln!("unknown extension command '{}'\n{USAGE}", sub.unwrap_or(""));
                2
            }
        }
        Some("browser") => match args.get(1).map(String::as_str) {
            Some("login") | None => {
                let url = first_positional(&args[1..], "login");
                match crate::web::chrome::launch_login(&Config::load(), url) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("{e}");
                        1
                    }
                }
            }
            Some(other) => {
                eprintln!("unknown browser command '{other}'\n{USAGE}");
                2
            }
        },
        Some("--version") | Some("-V") => {
            println!("cua-mcp {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("serve-stdio") => {
            crate::log::init("stdio");
            crate::transport::stdio::serve(build_engine(Config::load(), None));
            0
        }
        Some("master") => {
            if let Some(e) = flag(&args, "--env") {
                for (k, v) in crate::master::decode_env(e) {
                    // Single-threaded here: no other thread reads the environment yet.
                    unsafe { std::env::set_var(k, v) };
                }
            }
            let session = inst.clone();
            crate::master::run_master(&inst, move |cfg| build_engine(cfg, Some(session)))
        }
        Some("restart") => match crate::master::restart_master(&inst) {
            Ok(pid) => {
                println!("cua-mcp master '{}' restarted cleanly (pid {pid})", inst.name);
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        Some("session-agent") => {
            if let Some(v) = flag(&args, "--data-dir") {
                unsafe { std::env::set_var("CUA_DATA_DIR", v) };
            }
            let mode = if args.iter().any(|a| a == "--test") {
                crate::agent::AgentMode::Test
            } else if args.iter().any(|a| a == "--hidden") {
                crate::agent::AgentMode::Hidden
            } else {
                crate::agent::AgentMode::Child
            };
            crate::agent::run_agent(&inst, mode)
        }
        Some("session-logoff") => {
            #[cfg(windows)]
            {
                crate::log::init("agent");
                let expected = flag(&args, "--session").and_then(|s| s.parse::<u32>().ok());
                crate::agent::logoff_child_session_here(expected)
            }
            #[cfg(not(windows))]
            {
                0
            }
        }
        Some("child") => {
            #[cfg(windows)]
            {
                child(&args[1..], &inst)
            }
            #[cfg(not(windows))]
            {
                println!("Linux uses private Xvfb displays directly for `target isolate` — Windows Child Session setup is not needed.");
                0
            }
        }
        Some("auth") => {
            let dir = crate::config::data_dir();
            match args.get(1).map(String::as_str) {
                Some("allow") => match args.get(2) {
                    Some(host) => match crate::config::update_auth_allowlist(&dir, host, true) {
                        Ok(list) => {
                            println!("auth_allowlist: {}", list.join(", "));
                            println!("config: {}", dir.join("config.json").display());
                            0
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            1
                        }
                    },
                    None => {
                        eprintln!("usage: cua-mcp auth allow <domain>");
                        2
                    }
                },
                Some("remove") => match args.get(2) {
                    Some(host) => match crate::config::update_auth_allowlist(&dir, host, false) {
                        Ok(list) => {
                            println!("auth_allowlist: {}", if list.is_empty() { "(empty)".into() } else { list.join(", ") });
                            0
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            1
                        }
                    },
                    None => {
                        eprintln!("usage: cua-mcp auth remove <domain>");
                        2
                    }
                },
                Some("list") | None => {
                    let list = crate::config::read_auth_allowlist(&dir);
                    println!("auth_allowlist: {}", if list.is_empty() { "(empty)".into() } else { list.join(", ") });
                    let entries = crate::passwords::list_entries(&dir);
                    println!("passwords file: {}", crate::passwords::file_path(&dir).display());
                    if entries.is_empty() {
                        println!("saved hosts:    (none)");
                    } else {
                        for (host, entry) in entries {
                            let login = entry.login.as_deref().unwrap_or("-");
                            println!("  {host}  login={login}");
                        }
                    }
                    0
                }
                Some(other) => {
                    eprintln!("unknown auth command '{other}' (use allow, remove, list)");
                    2
                }
            }
        }
        Some("upload") => {
            let dir = crate::config::data_dir();
            match args.get(1).map(String::as_str) {
                Some("allow") => match args.get(2) {
                    Some(folder) => match crate::config::update_upload_allowlist(&dir, folder, true) {
                        Ok(list) => {
                            println!("upload_allowlist: {}", list.join("; "));
                            println!("config: {}", dir.join("config.json").display());
                            0
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            1
                        }
                    },
                    None => {
                        eprintln!("usage: cua-mcp upload allow <dir>");
                        2
                    }
                },
                Some("remove") => match args.get(2) {
                    Some(folder) => match crate::config::update_upload_allowlist(&dir, folder, false) {
                        Ok(list) => {
                            println!("upload_allowlist: {}", if list.is_empty() { "(empty)".into() } else { list.join("; ") });
                            0
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            1
                        }
                    },
                    None => {
                        eprintln!("usage: cua-mcp upload remove <dir>");
                        2
                    }
                },
                Some("list") | None => {
                    let list = crate::config::read_string_list(&dir, "upload_allowlist");
                    println!("upload_allowlist: {}", if list.is_empty() { "(empty)".into() } else { list.join("; ") });
                    0
                }
                Some(other) => {
                    eprintln!("unknown upload command '{other}' (use allow, remove, list)");
                    2
                }
            }
        }
        Some(cmd @ ("net" | "eval")) => {
            let dir = crate::config::data_dir();
            let key = if cmd == "eval" { "eval_allowlist" } else { "net_write_allowlist" };
            let result = match args.get(1).map(String::as_str) {
                Some(op @ ("allow" | "deny" | "remove")) => {
                    let Some(host) = args.get(2) else {
                        eprintln!("usage: cua-mcp {cmd} {op} <domain>");
                        return 2;
                    };
                    crate::config::update_host_allowlist(&dir, key, host, op == "allow")
                }
                Some("list") | None => Ok(crate::config::read_string_list(&dir, key)),
                Some(other) => {
                    eprintln!("unknown {cmd} command '{other}' (use allow, deny, list)");
                    return 2;
                }
            };
            match result {
                Ok(list) => {
                    println!("{key}: {}", if list.is_empty() { "(empty)".into() } else { list.join(", ") });
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        Some("captcha") => {
            use std::io::{BufRead, BufReader};
            use std::time::Duration;
            let action = match args.get(1).map(String::as_str) {
                Some("allow") => "allow",
                Some("revoke") => "revoke",
                Some("list") | Some("status") | None => "status",
                Some(other) => {
                    eprintln!("unknown captcha command '{other}' (use allow, revoke, list)");
                    return 2;
                }
            };
            let session_id = match args.get(2) {
                Some(raw) => match raw.parse::<u64>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        eprintln!("bad session id '{raw}' (pass a numeric session id or omit for all active sessions)");
                        return 2;
                    }
                },
                None => None,
            };
            let pipe = match crate::transport::pipe::Pipe::connect(&inst.pipe(), Duration::from_secs(3)) {
                Ok(p) => p,
                Err(_) => {
                    eprintln!("cua-mcp master '{}' is not running", inst.name);
                    return 1;
                }
            };
            let mut params = serde_json::json!({"action": action});
            if let Some(sid) = session_id {
                params["session_id"] = serde_json::json!(sid);
            }
            let req = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "cua/captcha", "params": params});
            if let Err(e) = pipe.write_all(format!("{req}\n").as_bytes()) {
                eprintln!("send to master: {e}");
                return 1;
            }
            let mut reader = BufReader::new(&pipe);
            let mut line = String::new();
            if let Err(e) = reader.read_line(&mut line) {
                eprintln!("read from master: {e}");
                return 1;
            }
            let rep: serde_json::Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("bad reply from master: {e}");
                    return 1;
                }
            };
            if let Some(err) = rep.get("error") {
                eprintln!("{}", err["message"].as_str().unwrap_or("unknown error"));
                return 1;
            }
            let res = &rep["result"];
            match action {
                "allow" => {
                    let ids: Vec<String> = res["granted"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_u64().map(|n| n.to_string()))
                        .collect();
                    if ids.is_empty() {
                        println!("no active agent sessions found (start a session first, then run cua-mcp captcha allow)");
                    } else {
                        println!("CAPTCHA allowed for the lifetime of session(s): {} (auto-revoked on session close)", ids.join(", "));
                    }
                }
                "revoke" => {
                    let ids: Vec<String> = res["revoked"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_u64().map(|n| n.to_string()))
                        .collect();
                    if ids.is_empty() {
                        println!("no sessions had CAPTCHA permission");
                    } else {
                        println!("CAPTCHA permission revoked for session(s): {}", ids.join(", "));
                    }
                }
                _ => {
                    let rows = res["sessions"].as_array().cloned().unwrap_or_default();
                    if rows.is_empty() {
                        println!("no active agent sessions");
                    } else {
                        for r in rows {
                            let sid = r["id"].as_u64().unwrap_or(0);
                            let client = r["client"].as_str().unwrap_or("");
                            let ok = r["captcha_allowed"].as_bool().unwrap_or(false);
                            println!("session {sid}  client={}  captcha={}", if client.is_empty() { "-" } else { client }, if ok { "allowed (session lifetime)" } else { "blocked" });
                        }
                    }
                }
            }
            0
        }
        Some("workers") => {
            use std::io::BufRead as _;
            let dir = crate::config::data_dir();
            if let Some(raw) = args.get(1) {
                let n: usize = match raw.parse() {
                    Ok(v) => v,
                    Err(_) => {
                        eprintln!("usage: cua-mcp workers [1..12]");
                        return 2;
                    }
                };
                match crate::config::update_workers_limit(&dir, n) {
                    Ok(v) => {
                        println!("workers_limit set to {v} in config.json (live master applies within 2s; auto-capped to 2 during games)");
                        0
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        2
                    }
                }
            } else {
                let cfg_lim = crate::config::effective_workers_limit_from_disk(&dir);
                println!("configured workers_limit: {cfg_lim} (auto-capped to 2 during active games/fullscreen)");
                if let Ok(pipe) = crate::transport::pipe::Pipe::connect(&inst.pipe(), std::time::Duration::from_secs(2))
                    && pipe
                        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"cua/status\",\"params\":{}}\n")
                        .is_ok()
                {
                    let mut reader = std::io::BufReader::new(&pipe);
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_ok()
                        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&line)
                    {
                        let w = &v["result"]["workers"];
                        let capped = v["result"]["workers_game_cap"].as_bool().unwrap_or(false);
                        let base = v["result"]["workers_base_limit"].as_u64();
                        let note = match (capped, base) {
                            (true, Some(b)) if b > 2 => format!(" (throttled from {b} while game/fullscreen active)"),
                            (true, _) => " (game/fullscreen cap active)".to_string(),
                            _ => String::new(),
                        };
                        println!(
                            "live master workers: active={} limit={} peak={} queued={}{note}",
                            w["active"], w["limit"], w["peak"], w["queued"]
                        );
                    }
                }
                0
            }
        }
        Some("uiaccess") => {
            let lvl = crate::security::own_integrity().map(crate::security::level_name).unwrap_or("unknown");
            let uia = crate::security::own_uiaccess().unwrap_or(false);
            println!("integrity: {lvl}");
            println!("uiAccess:  {uia}");
            0
        }
        Some("cdp") => {
            let eps = crate::web::app_cdp::discover_endpoints();
            if eps.is_empty() {
                println!("no local Electron/CEF loopback CDP endpoints found");
                println!("hint: launch Electron apps with --remote-debugging-port=9222 or Steam with -cef-enable-debugging");
            } else {
                for ep in eps {
                    println!("127.0.0.1:{} ({}) {} {}", ep.port, ep.source_exe, ep.browser, ep.ws_path);
                }
            }
            0
        }
        Some("wgc-capture") => {
            #[cfg(windows)]
            match args.get(1).map(String::as_str) {
                Some("--serve") => crate::vision::capture::wgc_serve(),
                hwnd => wgc_capture(hwnd.unwrap_or("")),
            }
            #[cfg(not(windows))]
            {
                eprintln!("wgc-capture is Windows-only");
                1
            }
        }
        Some("onnx-detect") => crate::vision::detect::serve(&args[1..]),
        Some("doctor") => run_doctor(&inst),
        Some("logs") => show_logs(&args[1..]),
        Some("trace") => export_trace(&args[1..]),
        Some("token") => match crate::transport::http::token() {
            Ok(t) => {
                let cfg = Config::load();
                println!("url:   http://127.0.0.1:{}/mcp", cfg.http_port);
                println!("token: {t}");
                println!("header: Authorization: Bearer {t}");
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        Some("--help") | Some("-h") | Some("help") => {
            println!("{USAGE}");
            0
        }
        Some(other) => {
            eprintln!("unknown command '{other}'\n{USAGE}");
            2
        }
    }
}

fn show_logs(args: &[String]) -> i32 {
    use serde_json::Value;

    let tail = flag(args, "--tail").and_then(|s| s.parse::<usize>().ok()).unwrap_or(30);
    let only_errors = args.iter().any(|a| a == "--errors");
    let min_ms = flag(args, "--slow").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let path = crate::log::trace_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("no tool trace yet at {}", path.display());
            return 0;
        }
        Err(e) => {
            eprintln!("read {}: {e}", path.display());
            return 1;
        }
    };
    let mut rows: Vec<Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| {
            let ok = v["ok"].as_bool().unwrap_or(true);
            let ms = v["ms"].as_u64().unwrap_or(0);
            (!only_errors || !ok) && ms >= min_ms
        })
        .collect();
    if rows.is_empty() {
        println!("no matching tool calls in {}", path.display());
        return 0;
    }
    let total = rows.len();
    let errs = rows.iter().filter(|v| !v["ok"].as_bool().unwrap_or(true)).count();
    let mut ms_vals: Vec<u64> = rows.iter().map(|v| v["ms"].as_u64().unwrap_or(0)).collect();
    ms_vals.sort_unstable();
    let p50 = ms_vals[ms_vals.len() / 2];
    let p95 = ms_vals[((ms_vals.len() * 95) / 100).min(ms_vals.len() - 1)];
    let max_ms = *ms_vals.last().unwrap_or(&0);
    let start = rows.len().saturating_sub(tail);
    let shown = rows.drain(start..);
    for v in shown {
        let ts_s = v["ts_ms"].as_u64().unwrap_or(0) / 1000;
        let h = (ts_s / 3600) % 24;
        let m = (ts_s / 60) % 60;
        let s = ts_s % 60;
        let sess = v["session"].as_u64().unwrap_or(0);
        let key = v["key"].as_str().unwrap_or("?");
        let target = v["args"]["target_id"].as_str().unwrap_or("-");
        let ms = v["ms"].as_u64().unwrap_or(0);
        let wait = v["app_wait_ms"].as_u64().unwrap_or(0);
        let ok = v["ok"].as_bool().unwrap_or(true);
        let status = if ok { "ok " } else { "ERR" };
        let detail = if !ok {
            v["error"].as_str().or_else(|| v["summary"].as_str()).unwrap_or("")
        } else if let Some(cap) = v["captcha"].as_str() {
            cap
        } else {
            v["summary"].as_str().unwrap_or("")
        };
        let imgs = v["images"].as_array().map(|a| a.len()).unwrap_or(0);
        let img_tag = if imgs > 0 { format!(" img={imgs}") } else { String::new() };
        println!(
            "{h:02}:{m:02}:{s:02}Z s{sess:<2} {key:<16} {target:<6} {ms:>5}ms(w={wait}ms) {status}{img_tag} {}",
            crate::model::clip(detail, 90)
        );
    }
    println!(
        "--- {total} calls ({errs} err) | p50={p50}ms p95={p95}ms max={max_ms}ms | {}",
        path.display()
    );
    0
}

fn export_trace(args: &[String]) -> i32 {
    use serde_json::Value;

    let last = flag(args, "--last").and_then(|s| s.parse::<usize>().ok()).unwrap_or(200);
    let out_path = flag(args, "--out")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("trace.html"));
    let src = crate::log::trace_path();
    let text = match std::fs::read_to_string(&src) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("no tool trace yet at {}", src.display());
            return 1;
        }
        Err(e) => {
            eprintln!("read {}: {e}", src.display());
            return 1;
        }
    };
    let mut rows: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect();
    if rows.is_empty() {
        eprintln!("no valid JSONL entries in {}", src.display());
        return 1;
    }
    let start = rows.len().saturating_sub(last.max(1));
    let slice = &rows.drain(start..).collect::<Vec<_>>();
    let html = render_trace_html(slice, &src.display().to_string());
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(&out_path, html) {
        Ok(()) => {
            println!("wrote {} trace events -> {}", slice.len(), out_path.display());
            0
        }
        Err(e) => {
            eprintln!("write {}: {e}", out_path.display());
            1
        }
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn render_trace_html(rows: &[serde_json::Value], source: &str) -> String {
    let total = rows.len();
    let errs = rows.iter().filter(|v| !v["ok"].as_bool().unwrap_or(true)).count();
    let mut ms_vals: Vec<u64> = rows.iter().map(|v| v["ms"].as_u64().unwrap_or(0)).collect();
    ms_vals.sort_unstable();
    let p50 = ms_vals.get(ms_vals.len() / 2).copied().unwrap_or(0);
    let p95 = if ms_vals.is_empty() { 0 } else { ms_vals[((ms_vals.len() * 95) / 100).min(ms_vals.len() - 1)] };
    let max_ms = ms_vals.last().copied().unwrap_or(1).max(1);
    let sum_ms: u64 = rows.iter().map(|v| v["ms"].as_u64().unwrap_or(0)).sum();
    let sum_wait: u64 = rows.iter().map(|v| v["app_wait_ms"].as_u64().unwrap_or(0)).sum();

    let mut items_html = String::new();
    for (idx, v) in rows.iter().enumerate() {
        let ts_ms = v["ts_ms"].as_u64().unwrap_or(0);
        let ts_s = ts_ms / 1000;
        let ts_str = format!("{:02}:{:02}:{:02}.{:03}Z", (ts_s / 3600) % 24, (ts_s / 60) % 60, ts_s % 60, ts_ms % 1000);
        let sess = v["session"].as_u64().unwrap_or(0);
        let key = v["key"].as_str().unwrap_or("?");
        let tool = key.split('.').next().unwrap_or(key);
        let target = v["args"]["target_id"].as_str().unwrap_or("-");
        let ms = v["ms"].as_u64().unwrap_or(0);
        let wait = v["app_wait_ms"].as_u64().unwrap_or(0).min(ms);
        let eng = ms.saturating_sub(wait);
        let ok = v["ok"].as_bool().unwrap_or(true);
        let detail = if !ok {
            v["error"].as_str().or_else(|| v["summary"].as_str()).unwrap_or("")
        } else if let Some(cap) = v["captcha"].as_str() {
            cap
        } else {
            v["summary"].as_str().unwrap_or("")
        };
        let imgs = v["images"].as_array().map(|a| a.len()).unwrap_or(0);
        let eng_pct = ((eng as f64 / max_ms as f64) * 100.0).min(100.0);
        let wait_pct = ((wait as f64 / max_ms as f64) * 100.0).min(100.0 - eng_pct);
        let args_pretty = serde_json::to_string_pretty(&v["args"]).unwrap_or_else(|_| "{}".into());
        let status_cls = if ok { "ok" } else { "err" };
        let status_lbl = if ok { "OK" } else { "ERR" };
        let img_badge = if imgs > 0 { format!("<span class=\"badge img\">{imgs} img</span>") } else { String::new() };
        items_html.push_str(&format!(
            "<details class=\"row {status_cls}\" data-tool=\"{tool_e}\" data-ok=\"{ok}\" data-search=\"{search_e}\">\
             <summary>\
               <span class=\"seq\">#{seq}</span>\
               <span class=\"ts\">{ts_str}</span>\
               <span class=\"st {status_cls}\">{status_lbl}</span>\
               <span class=\"key\">{key_e}</span>\
               <span class=\"tgt\">{tgt_e}</span>\
               <span class=\"bar\" title=\"engine {eng}ms + app wait {wait}ms = {ms}ms\">\
                 <span class=\"b-eng\" style=\"width:{eng_pct:.1}%\"></span>\
                 <span class=\"b-wait\" style=\"width:{wait_pct:.1}%\"></span>\
               </span>\
               <span class=\"ms\">{ms}ms</span>\
               {img_badge}\
               <span class=\"det\">{det_e}</span>\
             </summary>\
             <div class=\"body\">\
               <div class=\"meta\">session s{sess} · engine {eng}ms · app_wait {wait}ms · total {ms}ms</div>\
               <pre>{args_e}</pre>\
             </div>\
             </details>\n",
            seq = idx + 1,
            tool_e = escape_html(tool),
            key_e = escape_html(key),
            tgt_e = escape_html(target),
            det_e = escape_html(detail),
            args_e = escape_html(&args_pretty),
            search_e = escape_html(&format!("{key} {target} {detail}").to_ascii_lowercase()),
        ));
    }

    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>cua-mcp Flight Recorder ({total} calls)</title>
<style>
:root{{--bg:#0f1115;--s1:#161922;--s2:#1d222e;--bd:#2a3142;--fg:#e6ebf4;--muted:#9aa5b8;--ok:#34d399;--err:#f87171;--eng:#60a5fa;--wait:#a78bfa}}
*{{box-sizing:border-box}}
body{{margin:0;background:var(--bg);color:var(--fg);font:14px/1.45 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif}}
header{{padding:18px 24px;border-bottom:1px solid var(--bd);background:var(--s1);display:flex;flex-wrap:wrap;gap:14px;align-items:baseline;justify-content:space-between}}
h1{{margin:0;font-size:17px;font-weight:600}}
.src{{color:var(--muted);font:12px/1.2 ui-monospace,SFMono-Regular,Consolas,monospace}}
.kpis{{display:grid;grid-template-columns:repeat(auto-fit,minmax(130px,1fr));gap:10px;padding:14px 24px}}
.kpi{{background:var(--s1);border:1px solid var(--bd);border-radius:8px;padding:10px 12px}}
.kpi .l{{color:var(--muted);font-size:11px;text-transform:uppercase;letter-spacing:.04em}}
.kpi .v{{font-size:20px;font-weight:600;margin-top:2px;font-variant-numeric:tabular-nums}}
.kpi.err .v{{color:var(--err)}}
.bar-ctrl{{padding:0 24px 12px;display:flex;flex-wrap:wrap;gap:8px;align-items:center}}
input[type=search],select{{background:var(--s1);color:var(--fg);border:1px solid var(--bd);border-radius:6px;padding:6px 10px;font:13px inherit}}
input[type=search]{{min-width:240px;flex:1;max-width:420px}}
label.chk{{color:var(--muted);font-size:13px;display:flex;align-items:center;gap:6px;cursor:pointer}}
.legend{{margin-left:auto;font-size:12px;color:var(--muted);display:flex;gap:12px;align-items:center}}
.dot{{display:inline-block;width:9px;height:9px;border-radius:2px;margin-right:4px;vertical-align:middle}}
main{{padding:0 24px 32px;display:flex;flex-direction:column;gap:4px}}
details.row{{background:var(--s1);border:1px solid var(--bd);border-radius:6px;overflow:hidden}}
details.row.err{{border-color:rgba(248,113,113,.45)}}
details.row>summary{{list-style:none;cursor:pointer;display:grid;grid-template-columns:44px 96px 40px 150px 52px 120px 64px auto 1fr;gap:8px;align-items:center;padding:7px 12px;font:12.5px/1.3 ui-monospace,SFMono-Regular,Consolas,monospace}}
details.row>summary::-webkit-details-marker{{display:none}}
details.row:hover>summary{{background:var(--s2)}}
.seq,.ts,.tgt{{color:var(--muted)}}
.st{{font-weight:700;text-align:center;border-radius:4px;padding:1px 4px;font-size:11px}}
.st.ok{{color:var(--ok);background:rgba(52,211,153,.12)}}
.st.err{{color:var(--err);background:rgba(248,113,113,.15)}}
.key{{color:var(--fg);font-weight:600;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}}
.bar{{height:8px;background:var(--s2);border-radius:4px;overflow:hidden;display:flex}}
.b-eng{{background:var(--eng);height:100%}}
.b-wait{{background:var(--wait);height:100%}}
.ms{{text-align:right;font-variant-numeric:tabular-nums}}
.det{{color:var(--muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif}}
.badge.img{{background:rgba(96,165,250,.15);color:var(--eng);border-radius:4px;padding:1px 5px;font-size:11px}}
.body{{border-top:1px solid var(--bd);padding:10px 14px;background:#11141c}}
.meta{{color:var(--muted);font-size:12px;margin-bottom:6px}}
pre{{margin:0;white-space:pre-wrap;word-break:break-word;font:12px/1.45 ui-monospace,SFMono-Regular,Consolas,monospace;color:#cfd7e6}}
.hidden{{display:none!important}}
@media(max-width:900px){{details.row>summary{{grid-template-columns:38px 40px 1fr 60px}}.ts,.tgt,.bar,.det{{display:none}}}}
</style>
</head>
<body>
<header>
  <h1>cua-mcp Flight Recorder</h1>
  <div class="src">{src_e}</div>
</header>
<section class="kpis">
  <div class="kpi"><div class="l">Calls</div><div class="v">{total}</div></div>
  <div class="kpi {err_cls}"><div class="l">Errors</div><div class="v">{errs}</div></div>
  <div class="kpi"><div class="l">p50 Latency</div><div class="v">{p50} ms</div></div>
  <div class="kpi"><div class="l">p95 Latency</div><div class="v">{p95} ms</div></div>
  <div class="kpi"><div class="l">Engine Time</div><div class="v">{eng_total} ms</div></div>
  <div class="kpi"><div class="l">App Wait</div><div class="v">{sum_wait} ms</div></div>
</section>
<section class="bar-ctrl">
  <input id="q" type="search" placeholder="Filter by tool, target, summary or error...">
  <select id="tool"><option value="">All tools</option><option>target</option><option>observe</option><option>act</option><option>vision</option><option>net</option><option>skill</option></select>
  <label class="chk"><input id="eo" type="checkbox"> Errors only</label>
  <div class="legend"><span><span class="dot" style="background:var(--eng)"></span>Engine</span><span><span class="dot" style="background:var(--wait)"></span>App wait</span></div>
</section>
<main id="list">
{items_html}</main>
<script>
const q=document.getElementById('q'),t=document.getElementById('tool'),eo=document.getElementById('eo');
const rows=Array.from(document.querySelectorAll('details.row'));
function apply(){{
  const needle=q.value.trim().toLowerCase(),tv=t.value,onlyErr=eo.checked;
  for(const r of rows){{
    const show=(!onlyErr||r.dataset.ok==='false')&&(!tv||r.dataset.tool===tv)&&(!needle||r.dataset.search.includes(needle));
    r.classList.toggle('hidden',!show);
  }}
}}
q.addEventListener('input',apply);t.addEventListener('change',apply);eo.addEventListener('change',apply);
</script>
</body>
</html>
"##,
        src_e = escape_html(source),
        err_cls = if errs > 0 { "err" } else { "" },
        eng_total = sum_ms.saturating_sub(sum_wait),
    )
}

fn run_doctor(inst: &Instance) -> i32 {
    use std::io::{BufRead, BufReader};
    use std::time::Duration;

    let exe = std::env::current_exe().ok();
    let cfg = Config::load();
    let data = crate::config::data_dir_path();
    let lvl = crate::security::own_integrity().map(crate::security::level_name).unwrap_or("unknown");
    let uia = crate::security::own_uiaccess().unwrap_or(false);
    println!("cua-mcp {} (instance: {})", env!("CARGO_PKG_VERSION"), inst.name);
    if let Some(ref p) = exe {
        println!("binary:     {}", p.display());
    }
    println!("integrity:  {lvl} (uiAccess={uia})");

    match crate::web::chrome::find_chrome(&cfg) {
        Some(p) => println!("browser:    OK  {}", p.display()),
        None => println!("browser:    MISS Chrome/Edge not found (set chrome_path in config.json)"),
    }

    let ext_dir = data.join("extension");
    let ext_manifest = ext_dir.join("manifest.json");
    let expected_ver = crate::web::bridge::EXTENSION_VERSION;
    if let Ok(raw) = std::fs::read_to_string(&ext_manifest)
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        let ver = v["version"].as_str().unwrap_or("?");
        if ver == expected_ver {
            println!("extension:  OK  v{ver} at {}", ext_dir.display());
        } else {
            println!("extension:  OLD v{ver} (expected v{expected_ver}); run `cua-mcp extension install`");
        }
    } else {
        println!("extension:  MISS not installed; run `cua-mcp extension install` and load unpacked in chrome://extensions");
    }

    #[cfg(windows)]
    {
        let child_on = crate::child::enabled();
        let child_gpu = crate::child::gpu_policy().hardware_enabled();
        let child_sid = crate::child::session_id();
        println!(
            "child:      {} (gpu_policy={}, active_session={})",
            if child_on { "OK  enabled" } else { "OFF run `cua-mcp child enable` for real-input / UWP / OpenGL isolation" },
            child_gpu,
            child_sid.map_or_else(|| "none".into(), |s| s.to_string())
        );

        let vfocus_dll = exe.as_ref().and_then(|p| p.parent()).map(|d| d.join("cua_vfocus.dll"));
        match vfocus_dll {
            Some(p) if p.exists() => println!("vfocus:     OK  {}", p.display()),
            _ => println!("vfocus:     OPT cua_vfocus.dll not next to binary (only needed for opt-in target vfocus)"),
        }
    }
    #[cfg(unix)]
    {
        let has_bin = |b: &str| {
            std::env::var_os("PATH")
                .map(|p| std::env::split_paths(&p).any(|d| d.join(b).is_file()))
                .unwrap_or(false)
        };
        println!(
            "isolation:  {} (Xvfb={} dbus-daemon={} tesseract={})",
            if has_bin("Xvfb") { "OK  private Xvfb + x11rb" } else { "WARN install Xvfb for hidden GUI & parked Chrome" },
            if has_bin("Xvfb") { "ok" } else { "missing" },
            if has_bin("dbus-daemon") { "ok" } else { "missing" },
            if has_bin("tesseract") { "ok" } else { "optional" }
        );
    }
    {
        let ort = crate::vision::detect::ort::find_runtime_lib();
        let model = crate::vision::detect::model_path();
        let mb = std::fs::metadata(&model).map(|m| m.len() as f64 / 1_048_576.0).ok();
        let ready = crate::vision::detect::model_installed();
        let rt = ort.map_or_else(
            || if cfg!(windows) { "WinML".into() } else { "missing".into() },
            |p| p.display().to_string(),
        );
        let ms = mb.map_or_else(|| "missing".into(), |v| format!("{v:.1}MB"));
        println!(
            "onnx:       {} (runtime={} model={})",
            if ready { "OK  vision detect ready" } else { "OPT optional local vision detect" },
            rt,
            ms
        );
    }

    let pipe_name = inst.pipe();
    match crate::transport::pipe::Pipe::connect(&pipe_name, Duration::from_millis(600)) {
        Ok(pipe) => {
            let req = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "cua/status", "params": {}});
            let mut printed = false;
            if pipe.write_all(format!("{req}\n").as_bytes()).is_ok() {
                let mut reader = BufReader::new(&pipe);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok()
                    && let Ok(rep) = serde_json::from_str::<serde_json::Value>(&line)
                    && let Some(r) = rep.get("result")
                {
                    let pid = r["pid"].as_u64().unwrap_or(0);
                    let sessions = r["sessions"].as_u64().unwrap_or(0);
                    let targets = r["targets"].as_u64().unwrap_or(0);
                    let ws_mb = r["working_set"].as_u64().unwrap_or(0) / (1024 * 1024);
                    let bridge_ok = r["bridge"]["connected"].as_bool().unwrap_or(false);
                    let bridge_ver = r["bridge"]["extension_version"].as_str().unwrap_or("");
                    let outdated = r["bridge"]["extension_outdated"].as_bool().unwrap_or(false);
                    println!("master:     OK  pid={pid} sessions={sessions} targets={targets} ram={ws_mb}MB");
                    if bridge_ok {
                        let flag = if outdated { " (OUTDATED -> reload in chrome://extensions)" } else { "" };
                        println!("mv3 bridge: OK  connected ext=v{bridge_ver}{flag}");
                    } else {
                        println!("mv3 bridge: WAIT not connected (open Chrome with the unpacked extension loaded)");
                    }
                    printed = true;
                }
            }
            if !printed {
                println!("master:     WARN connected to {pipe_name} but cua/status did not reply");
            }
        }
        Err(_) => println!("master:     IDLE not running (starts automatically on first MCP client connection)"),
    }

    let cfg_path = data.join("config.json");
    println!(
        "config:     {} ({})",
        cfg_path.display(),
        if cfg_path.exists() { "present" } else { "defaults" }
    );
    let trace = crate::log::trace_path();
    println!(
        "logs:       {} (trace={})",
        data.join("logs").display(),
        if trace.exists() { "active" } else { "none yet" }
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn render_trace_html_escapes_untrusted_text_and_computes_kpis() {
        let rows = vec![
            json!({
                "ts_ms": 3_661_250,
                "session": 1,
                "key": "target.open_url",
                "args": {"target_id": "t1", "url": "https://example.com/<script>alert(1)</script>"},
                "ms": 120,
                "app_wait_ms": 80,
                "ok": true,
                "summary": "t1 rev 1 \"<b>Title</b>\""
            }),
            json!({
                "ts_ms": 3_662_000,
                "session": 1,
                "key": "act",
                "args": {"target_id": "t1"},
                "ms": 40,
                "app_wait_ms": 10,
                "ok": false,
                "error": "step 1 failed: </script><img onerror=x>"
            }),
        ];
        let html = render_trace_html(&rows, "C:\\logs\\tools.jsonl");
        assert!(html.contains("cua-mcp Flight Recorder (2 calls)"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&lt;/script&gt;&lt;img onerror=x&gt;"));
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("engine 40ms + app wait 80ms = 120ms"));
    }
}

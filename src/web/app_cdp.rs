//! Direct loopback CDP attachment for local Electron / CEF desktop apps (e.g. Steam with
//! `-cef-enable-debugging`, VS Code / Antigravity / Claude / Obsidian with
//! `--remote-debugging-port=<N>`, or any Chromium/Electron app `target launch` started in an
//! isolated profile with port 0). Strictly loopback (`127.0.0.1`), never closes user windows.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::config::Config;
use crate::engine::{DAction, DCond, Driver, Frame, Kind, ResizeSpec, TargetInfo};
use crate::model::RawSnapshot;

use super::WebDriver;

const PROBE_TIMEOUT: Duration = Duration::from_millis(300);

/// The file in a user-data dir where Chromium writes its DevTools port and browser path.
pub const DEVTOOLS_ACTIVE_PORT: &str = "DevToolsActivePort";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredEndpoint {
    pub port: u16,
    pub ws_path: String,
    pub browser: String,
    pub source_exe: String,
}

/// Parse a loopback-only CDP target specifier (`"8080"`, `"127.0.0.1:9222"`, `"localhost:9222"`,
/// `"http://127.0.0.1:9222"`, `"cdp://127.0.0.1:9222"`). Rejects non-loopback hosts.
pub fn parse_cdp_port(spec: &str) -> Result<u16, String> {
    let raw = spec.trim();
    if raw.is_empty() {
        return Err("empty CDP port specifier".into());
    }
    if let Ok(p) = raw.parse::<u16>() {
        return (p > 0).then_some(p).ok_or_else(|| "port must be > 0".into());
    }
    let stripped = match raw.find("://") {
        Some(i) if matches!(raw[..i].to_ascii_lowercase().as_str(), "http" | "https" | "ws" | "cdp") => {
            &raw[i + 3..]
        }
        Some(i) => {
            return Err(format!("unsupported CDP scheme '{}' in '{spec}'", &raw[..i]));
        }
        None => raw,
    };
    let authority = stripped.split(['/', '?', '#']).next().unwrap_or("");
    let (host, port_s) = authority
        .rsplit_once(':')
        .ok_or_else(|| format!("invalid CDP endpoint '{spec}'; use a port or 127.0.0.1:<port>"))?;
    let host_clean = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    let is_loopback = host_clean == "localhost" || host_clean.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !is_loopback {
        return Err(format!("refused non-loopback CDP host '{host}'; only 127.0.0.1/localhost is allowed"));
    }
    let p: u16 = port_s.parse().map_err(|_| format!("invalid port in '{spec}'"))?;
    if p == 0 {
        return Err("port must be > 0".into());
    }
    Ok(p)
}

/// Extract a loopback CDP port from a process command line (`--remote-debugging-port=N`,
/// `--remote-debugging-port N`, or Steam's `-cef-enable-debugging` -> 8080). Last occurrence wins.
pub fn extract_cmdline_port(exe: &str, cmdline: &str) -> Option<u16> {
    let lower = cmdline.to_ascii_lowercase();
    // Skip cua-mcp's own agent browser profile.
    if lower.contains("chrome-profile") && lower.contains("cua-mcp") {
        return None;
    }
    let tokens = cmdline_args(cmdline);
    if let Some(val) = switch_value(&tokens, "remote-debugging-port") {
        return val.parse::<u16>().ok().filter(|&p| p > 0);
    }
    let exe_l = exe.to_ascii_lowercase();
    if matches!(exe_l.as_str(), "steam.exe" | "steamwebhelper.exe" | "steam" | "steamwebhelper")
        && lower.contains("-cef-enable-debugging")
    {
        return Some(8080);
    }
    None
}

/// Arguments of a Windows command line: whitespace splits outside double quotes, quotes are dropped.
fn cmdline_args(cmdline: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut open) = (false, false);
    for c in cmdline.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                open = true;
            }
            c if c.is_whitespace() && !quoted => {
                if open {
                    out.push(std::mem::take(&mut cur));
                    open = false;
                }
            }
            c => {
                cur.push(c);
                open = true;
            }
        }
    }
    if open {
        out.push(cur);
    }
    out
}

/// Value of a `name=value` or `name value` switch as Chromium reads it: `--`, `-` or `/` prefix,
/// the last occurrence wins.
fn switch_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let mut found: Option<&'a str> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(bare) = a.strip_prefix("--").or_else(|| a.strip_prefix(['-', '/'])) {
            if let Some((k, v)) = bare.split_once('=') {
                if k.eq_ignore_ascii_case(name) {
                    found = Some(v);
                }
            } else if bare.eq_ignore_ascii_case(name)
                && let Some(next) = args.get(i + 1)
            {
                found = Some(next.as_str());
                i += 1;
            }
        }
        i += 1;
    }
    found
}

fn lexical_parts(p: &Path) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            Component::ParentDir => return None,
            Component::CurDir => {}
            Component::Prefix(pre) => {
                let s = pre.as_os_str().to_string_lossy().to_ascii_lowercase();
                parts.push(s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
            }
            Component::RootDir => parts.push("\\".into()),
            Component::Normal(s) => parts.push(s.to_string_lossy().to_ascii_lowercase()),
        }
    }
    Some(parts)
}

/// True when `dir` lies strictly below `root` (case-insensitive, no `..`, ignoring `.` segments).
fn is_inside(dir: &Path, root: &Path) -> bool {
    let (Some(d), Some(r)) = (lexical_parts(dir), lexical_parts(root)) else {
        return false;
    };
    d.len() > r.len() && d.starts_with(&r)
}

fn is_canonically_inside(path: &Path, root: &Path) -> bool {
    let (Ok(canon_root), Ok(canon_path)) = (std::fs::canonicalize(root), std::fs::canonicalize(path)) else {
        return false;
    };
    is_inside(&canon_path, &canon_root)
}

/// Where a process's loopback DevTools port is read from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PortSource {
    /// On the command line (or Steam's fixed 8080).
    Fixed(u16),
    /// A port-0 app in one of our isolated launch profiles: the port it wrote to this file.
    File(PathBuf),
}

fn port_source(exe: &str, cmdline: &str, iso_root: &Path) -> Option<PortSource> {
    if let Some(p) = extract_cmdline_port(exe, cmdline) {
        return Some(PortSource::Fixed(p));
    }
    let args = cmdline_args(cmdline);
    let dir = Path::new(switch_value(&args, "user-data-dir")?);
    (switch_value(&args, "remote-debugging-port") == Some("0") && is_inside(dir, iso_root)).then(|| PortSource::File(dir.join(DEVTOOLS_ACTIVE_PORT)))
}

/// Validate a `webSocketDebuggerUrl` returned by `/json/version` and extract its `(port, ws_path)`.
pub fn parse_ws_url(ws_url: &str, expected_port: u16) -> Result<String, String> {
    let rest = ws_url
        .trim()
        .strip_prefix("ws://")
        .ok_or_else(|| format!("unexpected debugger URL '{ws_url}'"))?;
    let (authority, path_rest) = rest.split_once('/').ok_or_else(|| format!("debugger URL missing path: '{ws_url}'"))?;
    let port = parse_cdp_port(authority)?;
    if port != expected_port {
        return Err(format!("debugger URL port {port} does not match probed port {expected_port}"));
    }
    Ok(format!("/{path_rest}"))
}

fn parse_content_length(headers: &str) -> Option<usize> {
    headers.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
    })
}

fn parse_http_ok_body(port: u16, buf: &[u8], header_end: Option<usize>, content_len: Option<usize>) -> Result<String, String> {
    let end = header_end.ok_or_else(|| format!("127.0.0.1:{port}: invalid HTTP response"))?;
    let head = String::from_utf8_lossy(&buf[..end - 4]);
    let status_line = head.lines().next().unwrap_or("");
    let status_ok = status_line.split_whitespace().nth(1) == Some("200");
    if !status_ok {
        return Err(format!("127.0.0.1:{port}: unexpected HTTP status '{status_line}'"));
    }
    let mut body = &buf[end..];
    if let Some(cl) = content_len {
        if body.len() < cl {
            return Err(format!("127.0.0.1:{port}: truncated HTTP body ({} of {cl} bytes)", body.len()));
        }
        body = &body[..cl];
    }
    Ok(String::from_utf8_lossy(body).into_owned())
}

fn http_get_loopback(port: u16, path: &str) -> Result<String, String> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let mut s = TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).map_err(|e| format!("127.0.0.1:{port}: {e}"))?;
    let _ = s.set_read_timeout(Some(PROBE_TIMEOUT));
    let _ = s.set_write_timeout(Some(PROBE_TIMEOUT));
    // Chromium 126+ (Steam CEF, Electron 31+) drops HTTP/1.0 DevTools requests with 0 bytes.
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).map_err(|e| format!("127.0.0.1:{port} write: {e}"))?;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_len: Option<usize> = None;
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let head = String::from_utf8_lossy(&buf[..pos]);
                    content_len = parse_content_length(&head);
                }
                if let (Some(end), Some(cl)) = (header_end, content_len)
                    && buf.len() >= end.saturating_add(cl)
                {
                    break;
                }
                if buf.len() > 512 * 1024 {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => break,
            Err(e) => return Err(format!("127.0.0.1:{port} read: {e}")),
        }
    }
    parse_http_ok_body(port, &buf, header_end, content_len)
}

/// Probe `http://127.0.0.1:<port>/json/version` (strictly loopback, 300ms timeout).
pub fn probe_loopback(port: u16, source_exe: &str) -> Result<DiscoveredEndpoint, String> {
    let body = http_get_loopback(port, "/json/version")?;
    let v: Value = serde_json::from_str(&body).map_err(|e| format!("127.0.0.1:{port}/json/version: {e}"))?;
    let ws = v["webSocketDebuggerUrl"]
        .as_str()
        .ok_or_else(|| format!("127.0.0.1:{port}/json/version has no webSocketDebuggerUrl"))?;
    let ws_path = parse_ws_url(ws, port)?;
    let browser = v["Browser"].as_str().unwrap_or("Electron/CEF").to_string();
    Ok(DiscoveredEndpoint { port, ws_path, browser, source_exe: source_exe.to_string() })
}

/// The endpoint a live browser wrote to its DevToolsActivePort; the browser path must match, so a stale file's reused port is refused.
pub fn endpoint_from_port_file(file: &Path, exe: &str) -> Option<DiscoveredEndpoint> {
    let canon = std::fs::canonicalize(file).ok()?;
    let (port, ws_path) = std::fs::read_to_string(&canon).ok().as_deref().and_then(super::chrome::parse_port_file)?;
    probe_loopback(port, exe).ok().filter(|ep| ep.ws_path == ws_path)
}

/// Endpoints of `(exe, command line)` processes: each source probed once, each port listed once.
fn endpoints_of(procs: impl IntoIterator<Item = (String, String)>, iso_root: &Path) -> Vec<DiscoveredEndpoint> {
    let mut sources = HashSet::new();
    let candidates: Vec<(PortSource, String)> = procs
        .into_iter()
        .filter_map(|(exe, cmd)| Some((port_source(&exe, &cmd, iso_root)?, exe)))
        .filter(|(src, _)| sources.insert(src.clone()))
        .collect();
    let mut ports = BTreeSet::new();
    candidates
        .into_iter()
        .filter_map(|(src, exe)| match src {
            PortSource::Fixed(p) => probe_loopback(p, &exe).ok(),
            PortSource::File(f) => {
                let dir_ok = f.parent().is_some_and(|dir| is_canonically_inside(dir, iso_root));
                let file_ok = is_canonically_inside(&f, iso_root);
                (dir_ok && file_ok).then(|| endpoint_from_port_file(&f, &exe)).flatten()
            }
        })
        .filter(|ep| ports.insert(ep.port))
        .collect()
}

/// Scan running local processes (every session) for loopback CDP debug flags and probe each source.
pub fn discover_endpoints() -> Vec<DiscoveredEndpoint> {
    let iso_root = crate::desktop::isolate_env::profiles_root(&crate::config::data_dir_path());
    let procs = crate::win::running_processes().into_iter().filter_map(|(pid, exe)| Some((exe, crate::win::command_line(pid)?)));
    endpoints_of(procs, &iso_root)
}

/// Multi-endpoint CDP driver for attached local Electron/CEF desktop applications.
pub struct AppCdpDriver {
    cfg: Config,
    endpoints: Mutex<HashMap<u16, Arc<WebDriver>>>,
}

impl AppCdpDriver {
    pub fn new(cfg: Config) -> Self {
        Self { cfg, endpoints: Mutex::new(HashMap::new()) }
    }

    pub fn has_attached(&self) -> bool {
        !self.endpoints.lock().unwrap().is_empty()
    }

    fn split(handle: &str) -> Result<(u16, &str), String> {
        let (p, tid) = handle.split_once(':').ok_or_else(|| format!("invalid app cdp handle '{handle}'"))?;
        let port: u16 = p.parse().map_err(|_| format!("invalid app cdp port in '{handle}'"))?;
        Ok((port, tid))
    }

    fn drv_for(&self, port: u16) -> Result<Arc<WebDriver>, String> {
        self.endpoints
            .lock()
            .unwrap()
            .get(&port)
            .cloned()
            .ok_or_else(|| format!("CDP app on 127.0.0.1:{port} is not attached; call target attach_cdp"))
    }

    fn attach_endpoint(&self, ep: &DiscoveredEndpoint) -> Result<Vec<TargetInfo>, String> {
        let existing = {
            let g = self.endpoints.lock().unwrap();
            g.get(&ep.port).filter(|d| d.is_connected()).cloned()
        };
        let drv = match existing {
            Some(d) => d,
            None => {
                let d = WebDriver::app_cdp(self.cfg.clone(), ep.port, ep.ws_path.clone())?;
                let mut g = self.endpoints.lock().unwrap();
                if let Some(prev) = g.get(&ep.port).filter(|p| p.is_connected()) {
                    prev.clone()
                } else {
                    g.insert(ep.port, d.clone());
                    d
                }
            }
        };
        let mut items = drv.list(None)?;
        for t in &mut items {
            t.kind = Kind::AppCdp;
            t.handle = format!("{}:{}", ep.port, t.handle);
        }
        Ok(items)
    }

    /// Attach a specific loopback port/spec, or auto-discover all running local CDP Electron/CEF apps.
    pub fn attach(&self, spec: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        let eps = match spec.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => {
                let port = parse_cdp_port(s)?;
                vec![probe_loopback(port, "app")?]
            }
            None => {
                let found = discover_endpoints();
                if found.is_empty() {
                    return Err(
                        "no local Electron/CEF CDP apps found; target launch opens loopback CDP for Chromium/Electron apps it isolates, or start the app with --remote-debugging-port=<port> (Steam: -cef-enable-debugging) and pass url=\"127.0.0.1:<port>\""
                            .into(),
                    );
                }
                found
            }
        };
        let mut out = Vec::new();
        let mut errs = Vec::new();
        for ep in eps {
            match self.attach_endpoint(&ep) {
                Ok(mut pages) => out.append(&mut pages),
                Err(e) => errs.push(format!("127.0.0.1:{}: {e}", ep.port)),
            }
        }
        if out.is_empty() && !errs.is_empty() {
            return Err(errs.join("; "));
        }
        Ok(out)
    }
}

impl Driver for AppCdpDriver {
    fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        let pairs: Vec<(u16, Arc<WebDriver>)> = self.endpoints.lock().unwrap().iter().map(|(&p, d)| (p, d.clone())).collect();
        let mut out = Vec::new();
        for (port, drv) in pairs {
            if let Ok(mut items) = drv.list(filter) {
                for t in &mut items {
                    t.kind = Kind::AppCdp;
                    t.handle = format!("{port}:{}", t.handle);
                }
                out.append(&mut items);
            }
        }
        Ok(out)
    }

    fn close(&self, handle: &str) -> Result<(), String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.forget(tid);
        Ok(())
    }

    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.snapshot(tid, all)
    }

    fn text(&self, handle: &str) -> Result<String, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.text(tid)
    }

    fn text_at(&self, handle: &str, at: &crate::engine::Pointer) -> Result<String, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.text_at(tid, at)
    }

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.perform(tid, action)
    }

    fn take_action_note(&self, handle: &str) -> Option<String> {
        let (port, tid) = Self::split(handle).ok()?;
        self.drv_for(port).ok()?.take_action_note(tid)
    }

    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.wait(tid, cond, timeout)
    }

    fn settle(&self, handle: &str, timeout: Duration) {
        if let Ok((port, tid)) = Self::split(handle)
            && let Ok(d) = self.drv_for(port)
        {
            d.settle(tid, timeout);
        }
    }

    fn fingerprint(&self, handle: &str) -> Result<String, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.fingerprint(tid)
    }

    fn capture(&self, handle: &str) -> Result<Frame, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.capture(tid)
    }

    fn capture_region(&self, handle: &str, region: crate::vision::Region) -> Result<(Frame, u32, u32), String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.capture_region(tid, region)
    }

    fn capture_crop_encoded(
        &self,
        handle: &str,
        region: Option<crate::vision::Region>,
        max_side: u32,
    ) -> Option<Result<crate::engine::EncodedCrop, String>> {
        let (port, tid) = Self::split(handle).ok()?;
        Some(self.drv_for(port).ok()?.capture_crop_encoded(tid, region, max_side))
    }

    fn net_list(&self, handle: &str, filter: Option<&str>) -> Result<String, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.net_list(tid, filter)
    }

    fn net_body(&self, handle: &str, n: u64) -> Result<(crate::web::cdp::NetEntry, String), String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.net_body(tid, n)
    }
    fn net_grep(&self, handle: &str, query: &str, tab: Option<&str>, cfg: &crate::config::Config) -> Result<String, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.net_grep(tid, query, tab, cfg)
    }

    fn net_fetch(&self, handle: &str, url: &str, method: &str, headers: &str, body: &str) -> Result<(String, String), String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.net_fetch(tid, url, method, headers, body)
    }

    fn page_host(&self, handle: &str) -> Option<String> {
        let (port, tid) = Self::split(handle).ok()?;
        self.drv_for(port).ok()?.page_host(tid)
    }

    fn locator(&self, handle: &str, key: &str) -> Option<String> {
        let (port, tid) = Self::split(handle).ok()?;
        self.drv_for(port).ok()?.locator(tid, key)
    }

    fn find(&self, handle: &str, locator: &str) -> Result<Option<String>, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.find(tid, locator)
    }

    fn alive(&self, handle: &str) -> bool {
        let Ok((port, tid)) = Self::split(handle) else { return false };
        self.drv_for(port).is_ok_and(|d| d.alive(tid))
    }

    fn forget(&self, handle: &str) {
        if let Ok((port, tid)) = Self::split(handle)
            && let Ok(d) = self.drv_for(port)
        {
            d.forget(tid);
        }
    }

    fn layout(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.layout(tid, id)
    }

    fn parse(&self, handle: &str, query: &str) -> Result<crate::engine::ParseView, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.parse(tid, query)
    }

    fn parse_scroll(&self, handle: &str, at: Option<&crate::engine::Pointer>, up: bool) -> Result<bool, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.parse_scroll(tid, at, up)
    }

    fn styles(&self, handle: &str, find: Option<&str>) -> Result<Option<String>, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.styles(tid, find)
    }

    fn eval_page(&self, handle: &str, code: &str, host: Option<&str>, timeout: Duration) -> Result<String, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.eval_page(tid, code, host, timeout)
    }

    fn errors_since(&self, handle: &str, since: u64) -> (u64, Vec<String>) {
        Self::split(handle)
            .ok()
            .and_then(|(port, tid)| self.drv_for(port).ok().map(|d| d.errors_since(tid, since)))
            .unwrap_or((since, Vec::new()))
    }

    fn console(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.console(tid, id)
    }

    fn input_kind(&self, handle: &str, key: Option<&str>) -> crate::engine::InputKind {
        Self::split(handle)
            .ok()
            .and_then(|(port, tid)| self.drv_for(port).ok().map(|d| d.input_kind(tid, key)))
            .unwrap_or(crate::engine::InputKind::Normal)
    }

    fn is_captcha_target(&self, handle: &str, at: &crate::engine::Pointer) -> bool {
        Self::split(handle)
            .ok()
            .and_then(|(port, tid)| self.drv_for(port).ok().map(|d| d.is_captcha_target(tid, at)))
            .unwrap_or(false)
    }

    fn has_file_chooser(&self, handle: &str) -> bool {
        Self::split(handle)
            .ok()
            .and_then(|(port, tid)| self.drv_for(port).ok().map(|d| d.has_file_chooser(tid)))
            .unwrap_or(false)
    }

    fn selection_text(&self, handle: &str) -> Result<String, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.selection_text(tid)
    }

    fn resize(&self, handle: &str, spec: &ResizeSpec) -> Result<(), String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.resize(tid, spec)
    }

    fn shutdown(&self) {
        let drvs: Vec<Arc<WebDriver>> = self.endpoints.lock().unwrap().drain().map(|(_, d)| d).collect();
        for d in drvs {
            d.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdp_port_parser_accepts_loopback_and_rejects_remote_hosts() {
        assert_eq!(parse_cdp_port("8080").unwrap(), 8080);
        assert_eq!(parse_cdp_port("127.0.0.1:9222").unwrap(), 9222);
        assert_eq!(parse_cdp_port("localhost:9223").unwrap(), 9223);
        assert_eq!(parse_cdp_port("http://127.0.0.1:9333/json").unwrap(), 9333);
        assert_eq!(parse_cdp_port("HTTP://127.0.0.1:9334?v=1").unwrap(), 9334);
        assert_eq!(parse_cdp_port("WS://localhost:9335#frag").unwrap(), 9335);
        assert_eq!(parse_cdp_port("cdp://[::1]:9444").unwrap(), 9444);
        assert!(parse_cdp_port("ftp://127.0.0.1:9222").is_err());
        assert!(parse_cdp_port("0").is_err());
        assert!(parse_cdp_port("192.168.1.5:9222").is_err());
        assert!(parse_cdp_port("example.com:9222").is_err());
    }

    #[test]
    fn cmdline_port_extraction_handles_electron_and_steam_and_skips_agent_chrome() {
        assert_eq!(extract_cmdline_port("Code.exe", r#""Code.exe" --remote-debugging-port=9222"#), Some(9222));
        assert_eq!(extract_cmdline_port("claude.exe", r#""claude.exe" --remote-debugging-port 9229"#), Some(9229));
        assert_eq!(extract_cmdline_port("Code.exe", r#""Code.exe" --remote-debugging-port=9222 --remote-debugging-port 9333"#), Some(9333));
        assert_eq!(extract_cmdline_port("Code.exe", r#""Code.exe" --remote-debugging-port=9222 --remote-debugging-port=0"#), None);
        assert_eq!(extract_cmdline_port("steam.exe", r#""steam.exe" -cef-enable-debugging"#), Some(8080));
        assert_eq!(extract_cmdline_port("chrome.exe", r#""chrome.exe" --remote-debugging-port=0 --user-data-dir=C:\cua-mcp\chrome-profile"#), None);
        assert_eq!(extract_cmdline_port("chrome.exe", r#""chrome.exe" --remote-debugging-port=9222 --user-data-dir=C:\Users\x\AppData\Local\cua-mcp\chrome-profile"#), None);
    }

    /// A loopback DevTools stand-in that answers `/json/version` for browser `guid`, `conns` times.
    fn fake_devtools(guid: &str, conns: usize) -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let body = format!(r#"{{"Browser":"Electron/30.0","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/{guid}"}}"#);
        std::thread::spawn(move || {
            for mut s in l.incoming().take(conns).flatten() {
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        port
    }

    fn closed_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cua cdp {name} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn devtools_port_file_is_read_defensively_and_must_name_the_live_browser() {
        let file = scratch("file").join("DevToolsActivePort");
        assert_eq!(endpoint_from_port_file(&file, "Code.exe"), None, "not written yet");
        let stale = closed_port();
        for bad in ["".to_string(), "garbage\n/devtools/browser/x".into(), "0\n/devtools/browser/x".into(), format!("{stale}"), format!("{stale}\n/devtools/browser/x")] {
            std::fs::write(&file, &bad).unwrap();
            assert_eq!(endpoint_from_port_file(&file, "Code.exe"), None, "{bad:?}");
        }
        std::fs::write(&file, [0xffu8, 0xfe, 0x00]).unwrap();
        assert_eq!(endpoint_from_port_file(&file, "Code.exe"), None, "not text");

        let port = fake_devtools("live-guid", 2);
        std::fs::write(&file, format!("{port}\r\n/devtools/browser/live-guid\r\n")).unwrap();
        let ep = endpoint_from_port_file(&file, "Code.exe").expect("the live browser");
        assert_eq!((ep.port, ep.ws_path.as_str(), ep.source_exe.as_str()), (port, "/devtools/browser/live-guid", "Code.exe"));
        std::fs::write(&file, format!("{port}\n/devtools/browser/old-guid\n")).unwrap();
        assert_eq!(endpoint_from_port_file(&file, "Code.exe"), None, "a stale file whose port another browser now holds");
    }

    #[test]
    fn port_zero_app_in_an_isolated_profile_is_found_through_its_devtools_port_file() {
        let data = scratch("discovery");
        let iso = crate::desktop::isolate_env::profiles_root(&data);
        let profile = iso.join("code").join("user-data");
        std::fs::create_dir_all(&profile).unwrap();
        let port = fake_devtools("g1", 1);
        std::fs::write(profile.join("DevToolsActivePort"), format!("{port}\n/devtools/browser/g1\n")).unwrap();
        let main = format!(r#""C:\Apps\Code.exe" --user-data-dir="{}" --remote-debugging-port=0 --new-window"#, profile.display());
        let renderer = format!(r#""C:\Apps\Code.exe" --type=renderer --user-data-dir="{}""#, profile.display());
        let agent = format!(r#""chrome.exe" --remote-debugging-port=0 --user-data-dir={}"#, data.join("chrome-profile").display());
        let procs = vec![
            ("code.exe".to_string(), renderer.clone()),
            ("code.exe".to_string(), main.clone()),
            ("code.exe".to_string(), main),
            ("chrome.exe".to_string(), agent),
            ("chrome.exe".to_string(), format!(r#""chrome.exe" --remote-debugging-port={}"#, closed_port())),
        ];
        let found = endpoints_of(procs, &iso);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].port, found[0].ws_path.as_str(), found[0].source_exe.as_str()), (port, "/devtools/browser/g1", "code.exe"));
        assert_eq!(port_source("code.exe", &renderer, &iso), None, "a child process has no debugging port");
    }

    #[test]
    fn only_our_isolated_profiles_are_read_for_a_port_zero_app() {
        let base = if cfg!(windows) { PathBuf::from(r"C:\Users\x\AppData\Local") } else { PathBuf::from("/home/x/.local/share") };
        let iso = base.join("cua-mcp").join("iso-profiles");
        let prof = iso.join("chrome").join("user-data");
        let other_agent = base.join("cua-mcp").join("chrome-profile");
        let chrome_real = base.join("Google").join("Chrome").join("User Data");
        let traversal = iso.join("..").join("..").join("Google").join("Chrome").join("User Data");
        let evil = base.join("cua-mcp").join("iso-profiles-evil").join("x");
        let dot = iso.join(".");
        let mine = if cfg!(windows) { r"D:\mine" } else { "/tmp/mine" };
        let (iso_s, prof_s) = (iso.display().to_string(), prof.display().to_string());
        let src = |cmd: &str| port_source("chrome.exe", cmd, &iso);
        assert_eq!(
            src(&format!(r#""chrome.exe" "--user-data-dir={prof_s}" --remote-debugging-port=0"#)),
            Some(PortSource::File(prof.join(DEVTOOLS_ACTIVE_PORT)))
        );
        assert_eq!(
            src(&format!(r#""chrome.exe" --user-data-dir "{prof_s}" --remote-debugging-port 0"#)),
            Some(PortSource::File(prof.join(DEVTOOLS_ACTIVE_PORT)))
        );
        assert_eq!(src(&format!(r#""chrome.exe" --remote-debugging-port=9333 --user-data-dir={prof_s}"#)), Some(PortSource::Fixed(9333)));
        for excluded in [
            format!(r#""chrome.exe" --remote-debugging-port=0 --user-data-dir={}"#, other_agent.display()),
            format!(r#""chrome.exe" --remote-debugging-port=0 --user-data-dir="{}""#, chrome_real.display()),
            r#""chrome.exe" --remote-debugging-port=0"#.to_string(),
            format!(r#""chrome.exe" --remote-debugging-port=0 --user-data-dir={}"#, traversal.display()),
            format!(r#""chrome.exe" --remote-debugging-port=0 --user-data-dir={}"#, evil.display()),
            format!(r#""chrome.exe" --remote-debugging-port=0 --user-data-dir={iso_s}"#),
            format!(r#""chrome.exe" --remote-debugging-port=0 --user-data-dir={}"#, dot.display()),
            format!(r#""chrome.exe" --user-data-dir={prof_s}"#),
            format!(r#""chrome.exe" --user-data-dir={prof_s} --remote-debugging-port=0 /user-data-dir={mine}"#),
        ] {
            assert_eq!(src(&excluded), None, "{excluded}");
        }
    }

    #[test]
    fn http_get_loopback_returns_immediately_on_content_length_and_rejects_non_200() {
        let l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port1 = l1.local_addr().unwrap().port();
        let body = r#"{"ok":true}"#;
        let s1 = std::thread::spawn(move || {
            // 200 OK with Content-Length, socket kept open for 500ms to prove no stall; require HTTP/1.1 like Chromium 126+.
            if let Ok((mut s, _)) = l1.accept() {
                let mut req = [0u8; 512];
                let n = s.read(&mut req).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req[..n]);
                assert!(req_str.starts_with("GET /json/version HTTP/1.1\r\n"), "got: {req_str}");
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length:{}\r\n\r\n{body}", body.len());
                let _ = s.flush();
                std::thread::sleep(Duration::from_millis(500));
            }
        });
        let t0 = std::time::Instant::now();
        assert_eq!(http_get_loopback(port1, "/json/version").unwrap(), body);
        assert!(t0.elapsed() < Duration::from_millis(200), "stalled {:?}", t0.elapsed());

        let l2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = l2.local_addr().unwrap().port();
        let s2 = std::thread::spawn(move || {
            if let Ok((mut s, _)) = l2.accept() {
                let mut req = [0u8; 512];
                let _ = s.read(&mut req);
                let _ = write!(s, "HTTP/1.0 404 Not Found\r\nContent-Length: 2\r\n\r\nno");
            }
        });
        let err = http_get_loopback(port2, "/json/version").unwrap_err();
        assert!(err.contains("404"), "{err}");
        let _ = s1.join();
        let _ = s2.join();
    }

    #[test]
    fn ws_url_validation_rejects_mismatched_port_or_remote_host() {
        assert_eq!(parse_ws_url("ws://127.0.0.1:9222/devtools/browser/abc", 9222).unwrap(), "/devtools/browser/abc");
        assert!(parse_ws_url("ws://127.0.0.1:9223/devtools/browser/abc", 9222).is_err());
        assert!(parse_ws_url("ws://10.0.0.2:9222/devtools/browser/abc", 9222).is_err());
    }
}

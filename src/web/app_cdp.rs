//! Direct loopback CDP attachment for local Electron / CEF desktop apps (e.g. Steam with
//! `-cef-enable-debugging`, VS Code / Antigravity / Claude / Obsidian with
//! `--remote-debugging-port=<N>`). Strictly loopback (`127.0.0.1`), never closes user windows.

use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::config::Config;
use crate::engine::{DAction, DCond, Driver, Frame, Kind, ResizeSpec, TargetInfo};
use crate::model::RawSnapshot;

use super::WebDriver;

const PROBE_TIMEOUT: Duration = Duration::from_millis(300);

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
    let stripped = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("https://"))
        .or_else(|| raw.strip_prefix("ws://"))
        .or_else(|| raw.strip_prefix("cdp://"))
        .unwrap_or(raw);
    let authority = stripped.split('/').next().unwrap_or("");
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
/// `--remote-debugging-port N`, or Steam's `-cef-enable-debugging` -> 8080).
pub fn extract_cmdline_port(exe: &str, cmdline: &str) -> Option<u16> {
    let lower = cmdline.to_ascii_lowercase();
    // Skip cua-mcp's own agent browser profile.
    if lower.contains("chrome-profile") && lower.contains("cua-mcp") {
        return None;
    }
    let tokens: Vec<&str> = cmdline.split_whitespace().collect();
    for (i, tok) in tokens.iter().enumerate() {
        let t = tok.trim_matches('"');
        let tl = t.to_ascii_lowercase();
        if let Some(rest) = tl.strip_prefix("--remote-debugging-port=") {
            if let Ok(p) = rest.parse::<u16>()
                && p > 0
            {
                return Some(p);
            }
        } else if tl == "--remote-debugging-port"
            && let Some(next) = tokens.get(i + 1)
            && let Ok(p) = next.trim_matches('"').parse::<u16>()
            && p > 0
        {
            return Some(p);
        }
    }
    let exe_l = exe.to_ascii_lowercase();
    if (exe_l == "steam.exe" || exe_l == "steamwebhelper.exe") && lower.contains("-cef-enable-debugging") {
        return Some(8080);
    }
    None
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

fn http_get_loopback(port: u16, path: &str) -> Result<String, String> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let mut s = TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).map_err(|e| format!("127.0.0.1:{port}: {e}"))?;
    let _ = s.set_read_timeout(Some(PROBE_TIMEOUT));
    let _ = s.set_write_timeout(Some(PROBE_TIMEOUT));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).map_err(|e| format!("127.0.0.1:{port} write: {e}"))?;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 512 * 1024 {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => break,
            Err(e) => return Err(format!("127.0.0.1:{port} read: {e}")),
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let (_, body) = text.split_once("\r\n\r\n").ok_or_else(|| format!("127.0.0.1:{port}: invalid HTTP response"))?;
    Ok(body.to_string())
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

/// Scan running local processes for loopback CDP debug flags and probe each unique port.
pub fn discover_endpoints() -> Vec<DiscoveredEndpoint> {
    let mut seen = BTreeSet::new();
    let mut candidates: Vec<(u16, String)> = Vec::new();
    for (pid, exe) in crate::win::running_processes() {
        let Some(cmd) = crate::win::command_line(pid) else { continue };
        if let Some(port) = extract_cmdline_port(&exe, &cmd)
            && seen.insert(port)
        {
            candidates.push((port, exe));
        }
    }
    let mut out = Vec::new();
    for (port, exe) in candidates {
        if let Ok(ep) = probe_loopback(port, &exe) {
            out.push(ep);
        }
    }
    out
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
        let drv = {
            let mut g = self.endpoints.lock().unwrap();
            if let Some(existing) = g.get(&ep.port)
                && existing.is_connected()
            {
                existing.clone()
            } else {
                let d = WebDriver::app_cdp(self.cfg.clone(), ep.port, ep.ws_path.clone())?;
                g.insert(ep.port, d.clone());
                d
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
                        "no local Electron/CEF CDP apps found; start the app with --remote-debugging-port=<port> (or Steam with -cef-enable-debugging) and pass url=\"127.0.0.1:<port>\""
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

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.perform(tid, action)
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

    fn net_list(&self, handle: &str, filter: Option<&str>) -> Result<String, String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.net_list(tid, filter)
    }

    fn net_body(&self, handle: &str, n: u64) -> Result<(String, String), String> {
        let (port, tid) = Self::split(handle)?;
        self.drv_for(port)?.net_body(tid, n)
    }

    fn net_fetch(&self, handle: &str, url: &str, method: &str, headers: &str, body: &str) -> Result<String, String> {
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

    fn is_file_input(&self, handle: &str, key: &str) -> bool {
        Self::split(handle)
            .ok()
            .and_then(|(port, tid)| self.drv_for(port).ok().map(|d| d.is_file_input(tid, key)))
            .unwrap_or(false)
    }

    fn is_password_input(&self, handle: &str, key: &str) -> bool {
        Self::split(handle)
            .ok()
            .and_then(|(port, tid)| self.drv_for(port).ok().map(|d| d.is_password_input(tid, key)))
            .unwrap_or(false)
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
        assert_eq!(parse_cdp_port("cdp://[::1]:9444").unwrap(), 9444);
        assert!(parse_cdp_port("0").is_err());
        assert!(parse_cdp_port("192.168.1.5:9222").is_err());
        assert!(parse_cdp_port("example.com:9222").is_err());
    }

    #[test]
    fn cmdline_port_extraction_handles_electron_and_steam_and_skips_agent_chrome() {
        assert_eq!(extract_cmdline_port("Code.exe", r#""Code.exe" --remote-debugging-port=9222"#), Some(9222));
        assert_eq!(extract_cmdline_port("claude.exe", r#""claude.exe" --remote-debugging-port 9229"#), Some(9229));
        assert_eq!(extract_cmdline_port("steam.exe", r#""steam.exe" -cef-enable-debugging"#), Some(8080));
        assert_eq!(extract_cmdline_port("chrome.exe", r#""chrome.exe" --remote-debugging-port=0 --user-data-dir=C:\cua-mcp\chrome-profile"#), None);
        assert_eq!(extract_cmdline_port("chrome.exe", r#""chrome.exe" --remote-debugging-port=9222 --user-data-dir=C:\Users\x\AppData\Local\cua-mcp\chrome-profile"#), None);
    }

    #[test]
    fn ws_url_validation_rejects_mismatched_port_or_remote_host() {
        assert_eq!(parse_ws_url("ws://127.0.0.1:9222/devtools/browser/abc", 9222).unwrap(), "/devtools/browser/abc");
        assert!(parse_ws_url("ws://127.0.0.1:9223/devtools/browser/abc", 9222).is_err());
        assert!(parse_ws_url("ws://10.0.0.2:9222/devtools/browser/abc", 9222).is_err());
    }
}

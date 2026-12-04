//! Settings: %LOCALAPPDATA%\cua-mcp\config.json, overridable by CUA_* environment variables.

use std::path::PathBuf;

use serde::Deserialize;

/// Path to the cua-mcp data directory without creating it (safe for read-only probes).
pub fn data_dir_path() -> PathBuf {
    std::env::var_os("CUA_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("cua-mcp")))
        .unwrap_or_else(|| std::env::temp_dir().join("cua-mcp"))
}

pub fn data_dir() -> PathBuf {
    let base = data_dir_path();
    let _ = std::fs::create_dir_all(&base);
    base
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChromeMode {
    /// Real windows, on a desktop of the user's session that is never shown, parked off-screen there.
    Parked,
    /// No window at all.
    Headless,
}

/// Where `target isolate` runs apps; a master serves both at once, each through its own agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Isolate {
    /// A desktop of the user's session that is never shown: no sign-in; input is sent as window
    /// messages, so apps that read only the real keyboard do not react.
    #[default]
    Desktop,
    /// The child session: real keyboard and mouse; Windows asks for a sign-in once.
    Child,
}

impl Isolate {
    pub const ALL: [Isolate; 2] = [Isolate::Desktop, Isolate::Child];

    /// As written in the `target` tool, config.json and `cua/status`.
    pub fn name(self) -> &'static str {
        match self {
            Isolate::Desktop => "desktop",
            Isolate::Child => "child",
        }
    }

    pub fn from_name(name: &str) -> Option<Isolate> {
        Isolate::ALL.into_iter().find(|m| m.name() == name)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Domains `net` may read bodies from and send requests to (suffix match: "example.com" covers "api.example.com").
    pub net_allowlist: Vec<String>,
    /// Also allow the tab's own current host.
    pub net_same_origin: bool,
    pub chrome_mode: ChromeMode,
    pub chrome_path: Option<String>,
    /// Profile folder of the user's own browser (holds DevToolsActivePort); default: Chrome, then Edge.
    pub user_chrome_dir: Option<String>,
    /// 0 disables the HTTP transport.
    pub http_port: u16,
    pub lease_secs: u64,
    /// Master exits after this long without clients or targets; 0 = never.
    pub idle_exit_secs: u64,
    pub hud: bool,
    /// HUD colors: blue, violet or amber.
    pub hud_style: String,
    /// Draw HUD marks over off-screen (parked) targets too; for tests.
    pub hud_offscreen: bool,
    /// Processes whose foreground window hides the HUD (any full-screen app hides it too).
    pub games: Vec<String>,
    pub isolate: Isolate,
    /// Route `target launch` into isolation by default so newly started apps never touch the user's screen.
    pub launch_isolated: bool,
    /// Log off an idle child session after this many seconds with no live child targets; 0 = never.
    pub child_idle_secs: u64,
    /// Domains allowed to mirror cookies/storage from the user's browser into the hidden agent Chrome for visual capture (`*` allows all).
    pub session_sync_allowlist: Vec<String>,
    /// Executables routed directly to the child session (when enabled) because they need real input, GPU/WGC or UWP framing.
    pub child_apps: Vec<String>,
    /// Stealth browser mode: omit unconditional CDP `Runtime.enable` and in-page `[data-cua-overlay]` HUD.
    pub stealth: bool,
    /// Auto-detach `chrome.debugger` on idle MV3 bridge tabs after this many seconds (0 = never).
    pub bridge_detach_secs: u64,
    /// TTL (seconds) for per-site, per-session user confirmation grants for password entry and CAPTCHA interaction.
    pub auth_grant_secs: u64,
    /// User-approved domains where password entry/generation is allowed without interactive elicitation.
    pub auth_allowlist: Vec<String>,
    /// Max idle agent-opened user Chrome tabs kept warm for reuse (excess idle tabs close automatically; 0 = close immediately).
    pub user_tab_pool: usize,
    /// Idle TTL (seconds) before unused agent-opened user Chrome tabs auto-close (0 = never).
    pub user_tab_ttl_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            net_allowlist: Vec::new(),
            net_same_origin: true,
            chrome_mode: ChromeMode::Parked,
            chrome_path: None,
            user_chrome_dir: None,
            http_port: 47821,
            lease_secs: 60,
            idle_exit_secs: 1800,
            hud: true,
            hud_style: crate::hud::paint::DEFAULT_STYLE.into(),
            hud_offscreen: false,
            games: vec!["dota2.exe".into(), "cs2.exe".into()],
            isolate: Isolate::Desktop,
            launch_isolated: true,
            child_idle_secs: 300,
            session_sync_allowlist: vec!["localhost".into(), "127.0.0.1".into(), "::1".into()],
            child_apps: vec![
                "mspaint.exe".into(),
                "pbrush.exe".into(),
                "calc.exe".into(),
                "wt.exe".into(),
                "windowsterminal.exe".into(),
                "notepad.exe".into(),
            ],
            stealth: false,
            bridge_detach_secs: 60,
            auth_grant_secs: 600,
            auth_allowlist: Vec::new(),
            user_tab_pool: 2,
            user_tab_ttl_secs: 180,
        }
    }
}

impl Config {
    pub fn load() -> Config {
        let path = data_dir().join("config.json");
        let mut cfg = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| match serde_json::from_str::<Config>(&s) {
                Ok(c) => Some(c),
                Err(e) => {
                    crate::log!("config.json ignored: {e}");
                    None
                }
            })
            .unwrap_or_default();
        if let Ok(m) = std::env::var("CUA_CHROME_MODE") {
            cfg.chrome_mode = if m.eq_ignore_ascii_case("headless") { ChromeMode::Headless } else { ChromeMode::Parked };
        }
        if let Ok(p) = std::env::var("CUA_CHROME_PATH") {
            cfg.chrome_path = Some(p);
        }
        if let Ok(p) = std::env::var("CUA_USER_CHROME_DIR") {
            cfg.user_chrome_dir = Some(p);
        }
        if let Ok(p) = std::env::var("CUA_HTTP_PORT")
            && let Ok(p) = p.parse() {
                cfg.http_port = p;
            }
        if let Ok(v) = std::env::var("CUA_HUD") {
            cfg.hud = v != "0";
        }
        if let Ok(v) = std::env::var("CUA_HUD_STYLE") {
            cfg.hud_style = v;
        }
        if let Ok(v) = std::env::var("CUA_HUD_OFFSCREEN") {
            cfg.hud_offscreen = v == "1";
        }
        if let Ok(v) = std::env::var("CUA_GAMES") {
            cfg.games = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        }
        if let Ok(v) = std::env::var("CUA_ISOLATE") {
            cfg.isolate = Isolate::from_name(&v.to_ascii_lowercase()).unwrap_or_default();
        }
        if let Ok(v) = std::env::var("CUA_NET_ALLOW") {
            cfg.net_allowlist.extend(v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
        }
        if let Ok(v) = std::env::var("CUA_LAUNCH_ISOLATED") {
            cfg.launch_isolated = v != "0" && !v.eq_ignore_ascii_case("false");
        }
        if let Ok(v) = std::env::var("CUA_CHILD_IDLE_SECS")
            && let Ok(s) = v.parse()
        {
            cfg.child_idle_secs = s;
        }
        if let Ok(v) = std::env::var("CUA_SESSION_SYNC_ALLOW") {
            cfg.session_sync_allowlist.extend(v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
        }
        if let Ok(v) = std::env::var("CUA_CHILD_APPS") {
            cfg.child_apps = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        }
        if let Ok(v) = std::env::var("CUA_STEALTH") {
            cfg.stealth = v == "1" || v.eq_ignore_ascii_case("true");
        }
        if let Ok(v) = std::env::var("CUA_BRIDGE_DETACH_SECS")
            && let Ok(s) = v.parse()
        {
            cfg.bridge_detach_secs = s;
        }
        if let Ok(v) = std::env::var("CUA_AUTH_GRANT_SECS")
            && let Ok(s) = v.parse()
        {
            cfg.auth_grant_secs = s;
        }
        if let Ok(v) = std::env::var("CUA_AUTH_ALLOW") {
            cfg.auth_allowlist.extend(v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
        }
        if let Ok(v) = std::env::var("CUA_USER_TAB_POOL")
            && let Ok(n) = v.parse()
        {
            cfg.user_tab_pool = n;
        }
        if let Ok(v) = std::env::var("CUA_USER_TAB_TTL_SECS")
            && let Ok(s) = v.parse()
        {
            cfg.user_tab_ttl_secs = s;
        }
        cfg
    }

    /// True when `app` (path, exe name, or bare stem) is in `child_apps`.
    pub fn prefers_child(&self, app: &str) -> bool {
        let base = app.rsplit(['\\', '/']).next().unwrap_or(app).trim().to_ascii_lowercase();
        let with_exe = if base.ends_with(".exe") { base.clone() } else { format!("{base}.exe") };
        self.child_apps.iter().any(|c| {
            let cl = c.trim().to_ascii_lowercase();
            cl == base || cl == with_exe
        })
    }

    pub fn host_allowed(&self, host: &str, tab_host: Option<&str>) -> bool {
        let host = normalize_host(host);
        if self.net_same_origin && tab_host.is_some_and(|t| normalize_host(t) == host) {
            return true;
        }
        host_matches_list(&host, &self.net_allowlist, false)
    }

    /// Strict opt-in allowlist for mirroring user cookies/storage into the hidden agent browser.
    /// Does not inherit `net_allowlist`, so explicit `session_sync_allowlist: []` disables mirroring.
    pub fn session_sync_allowed(&self, host: &str) -> bool {
        let host = normalize_host(host);
        host_matches_list(&host, &self.session_sync_allowlist, true)
    }

    /// Strict user-managed allowlist for password entry/generation without interactive elicitation.
    pub fn auth_allowed(&self, host: &str) -> bool {
        let host = normalize_host(host);
        host_matches_list(&host, &self.auth_allowlist, true)
    }
}

/// Check whether `host` matches any entry in `list` (`example.com`, `*.example.com`, or `*`).
pub fn host_in_allowlist(host: &str, list: &[String]) -> bool {
    let host = normalize_host(host);
    host_matches_list(&host, list, true)
}

/// Read only `auth_allowlist` from `<dir>/config.json` (used for live hot-reload without master restart).
pub fn read_auth_allowlist(dir: &std::path::Path) -> Vec<String> {
    let path = dir.join("config.json");
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("auth_allowlist")?.as_array().cloned())
        .map(|arr| arr.into_iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// Add or remove a domain from `auth_allowlist` in `<dir>/config.json`, preserving other keys.
pub fn update_auth_allowlist(dir: &std::path::Path, domain: &str, add: bool) -> Result<Vec<String>, String> {
    let clean = normalize_host(domain);
    if clean.is_empty() || clean.contains('/') || clean.contains(' ') {
        return Err(format!("invalid domain '{domain}' (pass a hostname like arena.ai)"));
    }
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join("config.json");
    let mut root: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut list: Vec<String> = root
        .get("auth_allowlist")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    if add {
        if !list.iter().any(|d| normalize_host(d) == clean) {
            list.push(clean);
        }
    } else {
        list.retain(|d| normalize_host(d) != clean);
    }
    root.insert("auth_allowlist".into(), serde_json::json!(list));
    let out = serde_json::to_string_pretty(&serde_json::Value::Object(root)).map_err(|e| format!("serialize config: {e}"))?;
    std::fs::write(&path, format!("{out}\n")).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(list)
}

fn normalize_host(h: &str) -> String {
    let h = h.trim().trim_start_matches('[').trim_end_matches(']');
    h.to_ascii_lowercase()
}

fn host_matches_list(host: &str, list: &[String], allow_wildcard: bool) -> bool {
    if host.is_empty() {
        return false;
    }
    let host_is_ip = host.parse::<std::net::IpAddr>().is_ok();
    list.iter().any(|d| {
        let d = normalize_host(d);
        if allow_wildcard && d == "*" {
            return true;
        }
        let d = d.trim_start_matches("*.").trim_start_matches('.');
        if d.is_empty() {
            return false;
        }
        if host == d {
            return true;
        }
        !host_is_ip && d.parse::<std::net::IpAddr>().is_err() && host.ends_with(&format!(".{d}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_matches_suffix_and_same_origin() {
        let cfg = Config { net_allowlist: vec!["example.com".into(), "*.test.dev".into()], ..Config::default() };
        assert!(cfg.host_allowed("example.com", None));
        assert!(cfg.host_allowed("api.example.com", None));
        assert!(!cfg.host_allowed("evilexample.com", None));
        assert!(cfg.host_allowed("a.test.dev", None));
        assert!(cfg.host_allowed("shop.local", Some("shop.local")));
        assert!(!cfg.host_allowed("other.local", Some("shop.local")));
        let strict = Config { net_same_origin: false, ..Config::default() };
        assert!(!strict.host_allowed("shop.local", Some("shop.local")));
    }

    #[test]
    fn session_sync_allowlist_defaults_to_localhost_and_honors_domains_and_wildcard() {
        let cfg = Config::default();
        assert!(cfg.session_sync_allowed("localhost"));
        assert!(cfg.session_sync_allowed("127.0.0.1"));
        assert!(cfg.session_sync_allowed("::1"));
        assert!(cfg.session_sync_allowed("[::1]"));
        assert!(!cfg.session_sync_allowed("bank.example.com"));
        let custom = Config {
            net_allowlist: vec!["only-net.example.com".into()],
            session_sync_allowlist: vec!["admin.mysite.ru".into()],
            ..Config::default()
        };
        assert!(custom.session_sync_allowed("admin.mysite.ru"));
        assert!(custom.session_sync_allowed("sub.admin.mysite.ru"));
        assert!(!custom.session_sync_allowed("mysite.ru"));
        assert!(!custom.session_sync_allowed("only-net.example.com"), "net_allowlist must not authorize cookie sync");
        let disabled = Config { net_allowlist: vec!["localhost".into()], session_sync_allowlist: vec![], ..Config::default() };
        assert!(!disabled.session_sync_allowed("localhost"));
        let any = Config { session_sync_allowlist: vec!["*".into()], ..Config::default() };
        assert!(any.session_sync_allowed("anything.example.org"));
    }

    #[test]
    fn auth_allowlist_updates_and_matches_domains_safely() {
        let dir = std::env::temp_dir().join(format!("cua-auth-cfg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("config.json"), r#"{"hud": false}"#).unwrap();

        let list = update_auth_allowlist(&dir, "Arena.AI", true).unwrap();
        assert_eq!(list, vec!["arena.ai".to_string()]);
        // Existing unrelated config keys stay intact.
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
        assert_eq!(raw["hud"], false);

        let loaded = read_auth_allowlist(&dir);
        assert!(host_in_allowlist("arena.ai", &loaded));
        assert!(host_in_allowlist("auth.arena.ai", &loaded));
        assert!(!host_in_allowlist("evilarena.ai", &loaded));

        let after = update_auth_allowlist(&dir, "arena.ai", false).unwrap();
        assert!(after.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

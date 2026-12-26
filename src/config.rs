//! Settings: %LOCALAPPDATA%\cua-mcp\config.json, overridable by CUA_* environment variables.

use std::path::PathBuf;

use serde::Deserialize;

/// Path to the cua-mcp data directory without creating it (safe for read-only probes).
pub fn data_dir_path() -> PathBuf {
    if let Some(p) = std::env::var_os("CUA_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|p| PathBuf::from(p).join("cua-mcp"))
            .unwrap_or_else(|| std::env::temp_dir().join("cua-mcp"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(|p| PathBuf::from(p).join("cua-mcp"))
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share").join("cua-mcp")))
            .unwrap_or_else(|| std::env::temp_dir().join("cua-mcp"))
    }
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
    /// Inject in-page `[data-cua-overlay]` DOM badge/cursor on live user tabs (off by default for stealth).
    pub page_overlay: bool,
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
    pub eval_allowlist: Vec<String>,
    /// User-approved local directories where file uploads are allowed without interactive elicitation.
    pub upload_allowlist: Vec<String>,
    /// User-approved domains where non-GET `net fetch` is allowed without interactive elicitation.
    pub net_write_allowlist: Vec<String>,
    /// Max idle agent-opened user Chrome tabs kept warm for reuse (excess idle tabs close automatically; 0 = close immediately).
    pub user_tab_pool: usize,
    /// Idle TTL (seconds) before unused agent-opened user Chrome tabs auto-close (0 = never).
    pub user_tab_ttl_secs: u64,
    /// Max concurrent worker slots when no game or full-screen app is active (1..=12, default 2;
    /// automatically capped to 2 whenever a configured game is running or any full-screen app is in front).
    pub workers_limit: usize,
    /// Aggregate external download budget in Mbit/s before delaying parallel page admissions (default 50, ~half of a 100 Mbit/s line; 0 = unlimited).
    pub net_max_mbps: u32,
    /// Max concurrent navigations/fetches to the same external host (1..=12, default 3 on hidden tabs, capped to <=2 on user Chrome).
    pub host_burst_limit: usize,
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
            page_overlay: false,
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
            eval_allowlist: Vec::new(),
            upload_allowlist: Vec::new(),
            net_write_allowlist: Vec::new(),
            user_tab_pool: 2,
            user_tab_ttl_secs: 180,
            workers_limit: crate::workers::LIMIT,
            net_max_mbps: 50,
            host_burst_limit: 3,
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
        if let Ok(v) = std::env::var("CUA_PAGE_OVERLAY") {
            cfg.page_overlay = v == "1" || v.eq_ignore_ascii_case("true");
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
        if let Some(list) = eval_env() {
            cfg.eval_allowlist = list;
        }
        if let Ok(v) = std::env::var("CUA_AUTH_ALLOW") {
            cfg.auth_allowlist.extend(v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
        }
        if let Ok(v) = std::env::var("CUA_UPLOAD_ALLOW") {
            cfg.upload_allowlist.extend(v.split(';').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
        }
        if let Ok(v) = std::env::var("CUA_NET_WRITE_ALLOW") {
            cfg.net_write_allowlist.extend(v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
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
        if let Ok(v) = std::env::var("CUA_WORKERS_LIMIT")
            && let Ok(n) = v.parse::<usize>()
        {
            cfg.workers_limit = n;
        }
        if let Ok(v) = std::env::var("CUA_NET_MAX_MBPS")
            && let Ok(n) = v.parse::<u32>()
        {
            cfg.net_max_mbps = n;
        }
        if let Ok(v) = std::env::var("CUA_HOST_BURST_LIMIT")
            && let Ok(n) = v.parse::<usize>()
        {
            cfg.host_burst_limit = n;
        }
        cfg.workers_limit = cfg.workers_limit.clamp(1, 12);
        cfg.host_burst_limit = cfg.host_burst_limit.clamp(1, 12);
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
        host_matches_list(&host, &self.net_allowlist, true)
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

    /// Strict user-managed allowlist for non-GET `net fetch` without interactive elicitation.
    pub fn net_write_allowed(&self, host: &str) -> bool {
        let host = normalize_host(host);
        host_matches_list(&host, &self.net_write_allowlist, true)
    }

    /// Strict user-managed directory allowlist for local file uploads without interactive elicitation.
    pub fn upload_path_allowed(&self, file_path: &str) -> bool {
        path_in_allowlist(file_path, &self.upload_allowlist)
    }
}

/// Check whether `host` matches any entry in `list` (`example.com`, `*.example.com`, or `*`).
pub fn host_in_allowlist(host: &str, list: &[String]) -> bool {
    let host = normalize_host(host);
    host_matches_list(&host, list, true)
}

/// Check whether canonicalized `file_path` lives inside any directory listed in `dirs`.
pub fn path_in_allowlist(file_path: &str, dirs: &[String]) -> bool {
    if dirs.is_empty() {
        return false;
    }
    let Ok(canon_file) = std::fs::canonicalize(file_path) else { return false };
    let file_norm = norm_canon_path(&canon_file);
    dirs.iter().any(|d| {
        let trimmed = d.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Ok(canon_dir) = std::fs::canonicalize(trimmed) else { return false };
        if !canon_dir.is_dir() {
            return false;
        }
        let mut dir_norm = norm_canon_path(&canon_dir);
        if !dir_norm.ends_with('/') {
            dir_norm.push('/');
        }
        file_norm.starts_with(&dir_norm)
    })
}

fn norm_canon_path(p: &std::path::Path) -> String {
    let s = p.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let slash = stripped.replace('\\', "/");
    if cfg!(windows) { slash.to_ascii_lowercase() } else { slash }
}

/// Read a string array key from `<dir>/config.json` (used for live hot-reload without master restart).
pub fn read_string_list(dir: &std::path::Path, key: &str) -> Vec<String> {
    let path = dir.join("config.json");
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get(key)?.as_array().cloned())
        .map(|arr| arr.into_iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// Read only `auth_allowlist` from `<dir>/config.json` (used for live hot-reload without master restart).
pub fn read_auth_allowlist(dir: &std::path::Path) -> Vec<String> {
    read_string_list(dir, "auth_allowlist")
}

/// Read `workers_limit` from `<dir>/config.json`, clamped to `1..=12` (None if unset/invalid).
pub fn read_workers_limit(dir: &std::path::Path) -> Option<usize> {
    let path = dir.join("config.json");
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("workers_limit")?.as_u64())
        .map(|n| (n as usize).clamp(1, 12))
}

/// Effective configured `workers_limit` (env `CUA_WORKERS_LIMIT` overrides `<dir>/config.json`, default 2).
pub fn effective_workers_limit_from_disk(dir: &std::path::Path) -> usize {
    if let Ok(v) = std::env::var("CUA_WORKERS_LIMIT")
        && let Ok(n) = v.parse::<usize>()
    {
        return n.clamp(1, 12);
    }
    read_workers_limit(dir).unwrap_or(crate::workers::LIMIT)
}

/// Effective configured `net_max_mbps` (env `CUA_NET_MAX_MBPS` overrides `<dir>/config.json`, default 50; 0 = unlimited).
pub fn effective_net_max_mbps_from_disk(dir: &std::path::Path) -> u32 {
    if let Ok(v) = std::env::var("CUA_NET_MAX_MBPS")
        && let Ok(n) = v.parse::<u32>()
    {
        return n;
    }
    let path = dir.join("config.json");
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("net_max_mbps")?.as_u64())
        .map(|n| n.min(10_000) as u32)
        .unwrap_or(50)
}

/// Effective configured `host_burst_limit` (env `CUA_HOST_BURST_LIMIT` overrides `<dir>/config.json`, default 3).
pub fn effective_host_burst_limit_from_disk(dir: &std::path::Path) -> usize {
    if let Ok(v) = std::env::var("CUA_HOST_BURST_LIMIT")
        && let Ok(n) = v.parse::<usize>()
    {
        return n.clamp(1, 12);
    }
    let path = dir.join("config.json");
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("host_burst_limit")?.as_u64())
        .map(|n| (n as usize).clamp(1, 12))
        .unwrap_or(3)
}

fn read_config_map(path: &std::path::Path) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(serde_json::Map::new()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    if raw.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    let val: serde_json::Value = serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
    val.as_object().cloned().ok_or_else(|| format!("parse {}: root must be a JSON object", path.display()))
}

fn write_config_map(path: &std::path::Path, root: serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
    let out = serde_json::to_string_pretty(&serde_json::Value::Object(root)).map_err(|e| format!("serialize config: {e}"))?;
    std::fs::write(path, format!("{out}\n")).map_err(|e| format!("write {}: {e}", path.display()))
}

fn valid_allowlist_entry(clean: &str) -> bool {
    if clean.is_empty() || clean.bytes().any(|b| b <= 0x20 || b == 0x7F || b"/\\?#@[]".contains(&b)) {
        return false;
    }
    if clean == "*" || clean.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    if let Some((scheme, rest)) = clean.split_once(':') {
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b));
        let is_port = !rest.is_empty() && rest.len() <= 5 && rest.bytes().all(|b| b.is_ascii_digit());
        if !valid_scheme || is_port || rest.contains(':') {
            return false;
        }
        return rest.is_empty() || valid_host_pattern(rest);
    }
    valid_host_pattern(clean)
}

fn valid_host_pattern(h: &str) -> bool {
    let bare = h.strip_prefix("*.").or_else(|| h.strip_prefix('.')).unwrap_or(h);
    !bare.is_empty()
        && !bare.starts_with('-')
        && !bare.ends_with('-')
        && bare.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

/// Persist `workers_limit` (`1..=12`) in `<dir>/config.json`, preserving all other keys.
pub fn update_workers_limit(dir: &std::path::Path, n: usize) -> Result<usize, String> {
    if !(1..=12).contains(&n) {
        return Err(format!("workers_limit must be between 1 and 12 (got {n})"));
    }
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join("config.json");
    let mut root = read_config_map(&path)?;
    root.insert("workers_limit".into(), serde_json::json!(n));
    write_config_map(&path, root)?;
    Ok(n)
}

/// Add or remove a domain from a domain allowlist key in `<dir>/config.json`, preserving other keys.
pub fn update_host_allowlist(dir: &std::path::Path, key: &str, domain: &str, add: bool) -> Result<Vec<String>, String> {
    let clean = normalize_host(domain);
    if !valid_allowlist_entry(&clean) {
        return Err(format!("invalid domain '{domain}' (pass a hostname like arena.ai)"));
    }
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join("config.json");
    let mut root = read_config_map(&path)?;
    let mut list: Vec<String> = root
        .get(key)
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
    root.insert(key.into(), serde_json::json!(list));
    write_config_map(&path, root)?;
    Ok(list)
}

/// Add or remove a domain from `auth_allowlist` in `<dir>/config.json`, preserving other keys.
pub fn update_auth_allowlist(dir: &std::path::Path, domain: &str, add: bool) -> Result<Vec<String>, String> {
    update_host_allowlist(dir, "auth_allowlist", domain, add)
}

/// Add or remove a local directory from `upload_allowlist` in `<dir>/config.json`.
pub fn update_upload_allowlist(dir: &std::path::Path, folder: &str, add: bool) -> Result<Vec<String>, String> {
    let trimmed = folder.trim();
    if trimmed.is_empty() || trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return Err(format!("invalid local directory '{folder}'"));
    }
    let clean = if add {
        let p = std::path::Path::new(trimmed);
        if !p.is_absolute() || !p.is_dir() {
            return Err(format!("upload allowlist path must be an existing absolute local directory: {folder}"));
        }
        let canon = std::fs::canonicalize(p).map_err(|e| format!("canonicalize '{folder}': {e}"))?;
        let s = canon.to_string_lossy();
        if s.starts_with(r"\\?\UNC\") || s.starts_with(r"\\?\unc\") {
            return Err(format!("UNC/network directories cannot be added: {folder}"));
        }
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
    } else {
        std::fs::canonicalize(trimmed)
            .ok()
            .map(|c| {
                let s = c.to_string_lossy();
                s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
            })
            .unwrap_or_else(|| trimmed.to_string())
    };
    let clean_low = clean.replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join("config.json");
    let mut root = read_config_map(&path)?;
    let mut list: Vec<String> = root
        .get("upload_allowlist")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    if add {
        if !list.iter().any(|d| d.replace('/', "\\").trim_end_matches('\\').eq_ignore_ascii_case(&clean_low)) {
            list.push(clean);
        }
    } else {
        list.retain(|d| !d.replace('/', "\\").trim_end_matches('\\').eq_ignore_ascii_case(&clean_low));
    }
    root.insert("upload_allowlist".into(), serde_json::json!(list));
    write_config_map(&path, root)?;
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

pub(crate) fn eval_env() -> Option<Vec<String>> {
    std::env::var("CUA_EVAL_ALLOW").ok().map(|v| {
        v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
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

    #[test]
    fn upload_and_net_write_allowlists_update_and_match_safely() {
        let dir = std::env::temp_dir().join(format!("cua-up-net-cfg-{}", std::process::id()));
        let allowed_dir = dir.join("uploads");
        let other_dir = dir.join("uploads-evil");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&allowed_dir);
        let _ = std::fs::create_dir_all(&other_dir);
        let ok_file = allowed_dir.join("pic.png");
        let bad_file = other_dir.join("pic.png");
        std::fs::write(&ok_file, b"png").unwrap();
        std::fs::write(&bad_file, b"png").unwrap();

        let ulist = update_upload_allowlist(&dir, &allowed_dir.to_string_lossy(), true).unwrap();
        assert_eq!(ulist.len(), 1);
        assert!(path_in_allowlist(&ok_file.to_string_lossy(), &ulist));
        assert!(!path_in_allowlist(&bad_file.to_string_lossy(), &ulist), "prefix collision must not match sibling dir");
        assert!(update_upload_allowlist(&dir, r"\\server\share", true).is_err());

        let nlist = update_host_allowlist(&dir, "net_write_allowlist", "api.example.com", true).unwrap();
        assert!(host_in_allowlist("api.example.com", &nlist));
        assert!(!host_in_allowlist("other.example.com", &nlist));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workers_limit_persists_clamped_without_clobbering_other_config() {
        let dir = std::env::temp_dir().join(format!("cua-workers-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("config.json"), r#"{"hud": false}"#).unwrap();

        assert_eq!(read_workers_limit(&dir), None);
        assert!(update_workers_limit(&dir, 0).is_err());
        assert!(update_workers_limit(&dir, 13).is_err());
        assert_eq!(update_workers_limit(&dir, 8).unwrap(), 8);
        assert_eq!(read_workers_limit(&dir), Some(8));
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
        assert_eq!(raw["hud"], false);
        assert_eq!(raw["workers_limit"], 8);

        for bad in ["foo.com:443?x=1", "foo.com:443", "foo.com?x=1", "foo.com#h", "user@foo.com", "https://foo.com"] {
            assert!(update_auth_allowlist(&dir, bad, true).is_err(), "{bad} must be rejected");
        }
        for good in ["*.arena.ai", "[::1]", "app:obsidian.md", "file:local", "data:"] {
            assert!(update_host_allowlist(&dir, "eval_allowlist", good, true).is_ok(), "{good} must be accepted");
        }

        std::fs::write(dir.join("config.json"), "{broken json").unwrap();
        assert!(update_workers_limit(&dir, 4).is_err());
        assert!(update_auth_allowlist(&dir, "arena.ai", true).is_err());
        assert_eq!(std::fs::read_to_string(dir.join("config.json")).unwrap(), "{broken json");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

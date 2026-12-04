//! Engine: targets, revisions, leases and the six tools, on top of interchangeable drivers.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::{Config, Isolate};
use crate::model::{self, Delta, RawSnapshot, Snapshot, TargetView};
use crate::session::Session;
use crate::steps::{self, Action, Button, Chord, ElemRef, Expect, Mods, Point, Step, TypeMode};

#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    Text(String),
    Image { data: String, mime: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    pub content: Vec<Content>,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn text(s: impl Into<String>) -> Self {
        ToolOutput { content: vec![Content::Text(s.into())], is_error: false }
    }

    pub fn error(s: impl Into<String>) -> Self {
        ToolOutput { content: vec![Content::Text(s.into())], is_error: true }
    }

    pub fn first_text(&self) -> &str {
        match self.content.first() {
            Some(Content::Text(t)) => t,
            _ => "",
        }
    }

    /// Add a line at the end of the first text block.
    pub fn push_line(&mut self, line: &str) {
        match self.content.first_mut() {
            Some(Content::Text(t)) => {
                if !t.is_empty() && !t.ends_with('\n') {
                    t.push('\n');
                }
                t.push_str(line);
                t.push('\n');
            }
            _ => self.content.insert(0, Content::Text(format!("{line}\n"))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    Tab,
    Window,
    /// A window of `target isolate`, served by the agent of that mode.
    Session(Isolate),
    /// A tab of the user's own browser.
    User,
    /// A page inside a local Electron/CEF desktop app attached via loopback CDP.
    AppCdp,
}

impl Kind {
    pub fn prefix(self) -> char {
        match self {
            Kind::Tab => 't',
            Kind::Window => 'w',
            Kind::Session(_) => 's',
            Kind::User => 'u',
            Kind::AppCdp => 'c',
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::Tab => "tab",
            Kind::Window => "win",
            Kind::Session(Isolate::Desktop) => "isolated",
            Kind::Session(Isolate::Child) => "isolated child",
            Kind::User => "your tab",
            Kind::AppCdp => "app cdp",
        }
    }
}

/// A packaged app's AppUserModelID ("Publisher.App_hash!App"), not a path or an exe name.
pub fn is_app_id(app: &str) -> bool {
    app.contains('!') && !app.contains(['\\', '/']) && !app.to_ascii_lowercase().ends_with(".exe")
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TargetInfo {
    pub kind: Kind,
    /// Driver handle: CDP target id, HWND in hex, or agent handle.
    pub handle: String,
    pub title: String,
    /// URL for tabs, process name for windows.
    pub app: String,
}

/// Pointer position for a driver: an element key or canonical client-area physical pixels.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Pointer {
    Key(String),
    Pixel(f64, f64),
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum DAction {
    Click {
        at: Pointer,
        button: Button,
        count: u8,
        #[serde(default)]
        mods: Mods,
    },
    Hover {
        at: Pointer,
    },
    Drag {
        from: Pointer,
        to: Pointer,
        button: Button,
        #[serde(default)]
        mods: Mods,
        #[serde(default)]
        duration_ms: Option<u64>,
    },
    MouseDown {
        at: Pointer,
        button: Button,
        #[serde(default)]
        mods: Mods,
    },
    MouseUp {
        at: Pointer,
        button: Button,
        #[serde(default)]
        mods: Mods,
    },
    Type {
        into: Option<String>,
        text: String,
        #[serde(default)]
        keystrokes: bool,
    },
    /// Inject validated local file(s) via JS DataTransfer ClipboardEvent('paste') or DragEvent('drop').
    InjectFile {
        into: Option<String>,
        files: Vec<String>,
        drop: bool,
    },
    Key {
        chord: Chord,
    },
    KeyDown {
        chord: Chord,
    },
    KeyUp {
        chord: Chord,
    },
    ScrollTo {
        key: String,
    },
    Wheel {
        #[serde(default)]
        at: Option<Pointer>,
        dx: f64,
        dy: f64,
        #[serde(default)]
        mods: Mods,
    },
    Select {
        key: String,
        option: String,
    },
    Navigate {
        url: String,
    },
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum DCond {
    Text(String),
    NoText(String),
    Url(String),
    Title(String),
    Exists(String),
    Gone(String),
    Value(String, String),
    /// UI differs from this fingerprint.
    Changed(String),
}

/// A captured frame in canonical coordinates: physical pixels of the client area, BGRA.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// One cookie exported from a user browser tab for authenticated rendering in the hidden agent browser.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: String,
    pub expires: Option<f64>,
}

/// Viewport or desktop window resize specification for `target action="resize"`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ResizeSpec {
    Reset,
    Size { width: u32, height: u32, dpr: f64, mobile: bool },
}

pub fn parse_resize_spec(raw: &str) -> Result<ResizeSpec, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("resize needs size (e.g. \"1280x800\", \"390x844 mobile\", \"390x844 mobile @2x\", or \"reset\")".into());
    }
    if matches!(s.to_ascii_lowercase().as_str(), "reset" | "clear" | "default") {
        return Ok(ResizeSpec::Reset);
    }
    let mut dims: Option<(u32, u32)> = None;
    let mut mobile = false;
    let mut dpr: Option<f64> = None;
    for tok in s.split(|c: char| c.is_ascii_whitespace() || c == ',').filter(|t| !t.is_empty()) {
        let lower = tok.to_ascii_lowercase();
        if lower == "mobile" {
            mobile = true;
        } else if let Some(rest) = lower.strip_prefix('@') {
            let num = rest.trim_end_matches('x');
            let v: f64 = num.parse().map_err(|_| format!("bad dpr '{tok}'"))?;
            if !v.is_finite() || !(0.5..=4.0).contains(&v) {
                return Err("dpr must be between 0.5 and 4.0".into());
            }
            dpr = Some(v);
        } else if let Some(rest) = lower.strip_prefix("dpr=") {
            let v: f64 = rest.parse().map_err(|_| format!("bad dpr '{tok}'"))?;
            if !v.is_finite() || !(0.5..=4.0).contains(&v) {
                return Err("dpr must be between 0.5 and 4.0".into());
            }
            dpr = Some(v);
        } else if let Some((ws, hs)) = lower.split_once('x') {
            let w: u32 = ws.parse().map_err(|_| format!("bad size '{tok}': use WxH"))?;
            let h: u32 = hs.parse().map_err(|_| format!("bad size '{tok}': use WxH"))?;
            if !(100..=7680).contains(&w) || !(100..=4320).contains(&h) {
                return Err(format!("size {w}x{h} out of bounds (100..=7680 x 100..=4320)"));
            }
            dims = Some((w, h));
        } else {
            return Err(format!("unknown resize token '{tok}'; use \"WxH [mobile] [@2x]\" or \"reset\""));
        }
    }
    let (width, height) = dims.ok_or("resize needs WxH (e.g. \"1280x800\" or \"390x844 mobile\")")?;
    let dpr = dpr.unwrap_or(if mobile { 2.0 } else { 1.0 });
    Ok(ResizeSpec::Size { width, height, dpr, mobile })
}

/// Auth state of a user browser tab (origin-scoped) handed off to the hidden agent browser for visual capture.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionSnapshot {
    pub url: String,
    pub origin: String,
    pub ua: String,
    pub vw: u32,
    pub vh: u32,
    pub dpr: f64,
    pub local: Vec<(String, String)>,
    pub session: Vec<(String, String)>,
    pub cookies: Vec<SessionCookie>,
}

pub trait Driver: Send + Sync {
    fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String>;
    fn open_url(&self, _url: &str) -> Result<TargetInfo, String> {
        Err("this driver cannot open urls".into())
    }
    /// Open `url` placed inside Chrome tab group `group` (e.g. `cua #<session>`).
    fn open_url_in_group(&self, url: &str, _group: Option<&str>) -> Result<TargetInfo, String> {
        self.open_url(url)
    }
    /// Associate `handle` with Chrome tab group `group`; when `move_tab` is true, move an
    /// agent-opened tab into that group (user-owned tabs are never moved, only tagged for child popups).
    fn assign_tab_group(&self, _handle: &str, _group: &str, _move_tab: bool) {}
    fn launch(&self, _app: &str, _args: &str) -> Result<TargetInfo, String> {
        Err("this driver cannot launch apps".into())
    }
    fn close(&self, handle: &str) -> Result<(), String>;
    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String>;
    fn text(&self, handle: &str) -> Result<String, String>;
    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String>;
    /// Wait until the condition holds; Ok(false) on timeout. A zero timeout checks once.
    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String>;
    /// Wait until the UI stops changing after an action (bounded by `timeout`).
    fn settle(&self, handle: &str, timeout: Duration);
    fn fingerprint(&self, handle: &str) -> Result<String, String>;
    fn capture(&self, _handle: &str) -> Result<Frame, String> {
        Err("this target cannot be captured".into())
    }
    /// Region-clipped capture returning `(frame, origin_x, origin_y)` in target physical pixels.
    fn capture_region(&self, handle: &str, _region: crate::vision::Region) -> Result<(Frame, u32, u32), String> {
        Ok((self.capture(handle)?, 0, 0))
    }
    fn net_list(&self, _handle: &str, _filter: Option<&str>) -> Result<String, String> {
        Err("net works on browser tabs only".into())
    }
    /// (request url, response body)
    fn net_body(&self, _handle: &str, _n: u64) -> Result<(String, String), String> {
        Err("net works on browser tabs only".into())
    }
    /// (final url after any redirect, formatted response)
    fn net_fetch(&self, _handle: &str, _url: &str, _method: &str, _headers: &str, _body: &str) -> Result<(String, String), String> {
        Err("net works on browser tabs only".into())
    }
    fn page_host(&self, _handle: &str) -> Option<String> {
        None
    }
    /// Stable locator of an element (for skills), computed on demand.
    fn locator(&self, _handle: &str, _key: &str) -> Option<String> {
        None
    }
    /// Find the element a stable locator names; returns its key.
    fn find(&self, _handle: &str, _locator: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// Where an action lands on this desktop's screen, for the HUD; None when it has no place there.
    fn mark(&self, _handle: &str, _action: &DAction) -> Option<crate::hud::Mark> {
        None
    }
    /// The target still exists (checked after a call on it failed).
    fn alive(&self, _handle: &str) -> bool {
        true
    }
    /// The engine dropped this target: let go of everything kept for it.
    fn forget(&self, _handle: &str) {}
    /// Something the agent should know about this target that happened on its own (once).
    fn take_note(&self, _handle: &str) -> Option<String> {
        None
    }
    /// Optional driver-native layout geometry audit (web checks text ranges, clipping, occlusion).
    fn layout(&self, _handle: &str, _id: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// Page/runtime errors (console.error, uncaught exceptions, HTTP 4xx/5xx) recorded after `since`,
    /// returning `(new_cursor, lines)`.
    fn errors_since(&self, _handle: &str, since: u64) -> (u64, Vec<String>) {
        (since, Vec::new())
    }
    /// Full recent console log (errors, warnings, failed requests) for `observe mode=console`.
    fn console(&self, _handle: &str, _id: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// Classify the target browser input (`key = None` inspects `document.activeElement`).
    fn input_kind(&self, _handle: &str, _key: Option<&str>) -> InputKind {
        InputKind::Normal
    }
    /// True when `at` targets a CAPTCHA widget or CAPTCHA iframe.
    fn is_captcha_target(&self, _handle: &str, _at: &Pointer) -> bool {
        false
    }
    /// Wait briefly after a CAPTCHA interaction for the widget to pass or open its challenge grid.
    fn settle_captcha(&self, _handle: &str, _timeout: Duration) {}
    /// Tight physical-pixel bounding box of an active CAPTCHA challenge iframe (e.g. reCAPTCHA `bframe`).
    fn captcha_challenge_region(&self, _handle: &str) -> Option<crate::vision::Region> {
        None
    }
    /// True when an intercepted browser file chooser dialog is open on `handle`.
    fn has_file_chooser(&self, _handle: &str) -> bool {
        false
    }
    /// True while a live user-approved `DevToolsActivePort` CDP WebSocket is connected so the
    /// master stays alive instead of forcing another Allow dialog after idle exit.
    fn has_live_user_cdp(&self) -> bool {
        false
    }
    /// Release driver resources (e.g. close agent-opened tabs/windows) before master exit.
    fn shutdown(&self) {}
    /// Export cookies and origin storage of a browser tab for hidden render handoff.
    fn export_session(&self, _handle: &str) -> Result<SessionSnapshot, String> {
        Err("session export is only supported on browser tabs".into())
    }
    /// Mirror `session` into a hidden agent browser tab and capture its rendered pixels.
    fn render_session(&self, _source_id: &str, _session: &SessionSnapshot) -> Result<Frame, String> {
        Err("hidden session rendering requires the agent browser".into())
    }
    /// Close any hidden mirror tab kept for `source_id`.
    fn drop_mirror(&self, _source_id: &str) {}
    /// Read text from an isolated session's clipboard (child session only, never WinSta0).
    fn clipboard_get(&self) -> Result<String, String> {
        Err("clipboard is only available in isolate: \"child\" (or page selection on browser tabs)".into())
    }
    /// Write text to an isolated session's clipboard (child session only, never WinSta0).
    fn clipboard_set(&self, _text: &str) -> Result<(), String> {
        Err("clipboard write is only available in isolate: \"child\" so your desktop clipboard stays untouched".into())
    }
    /// Read selected text of a browser tab without touching the OS clipboard.
    fn selection_text(&self, _handle: &str) -> Result<String, String> {
        self.clipboard_get()
    }
    /// Resize a browser viewport (with optional mobile emulation) or a desktop window.
    fn resize(&self, _handle: &str, _spec: &ResizeSpec) -> Result<(), String> {
        Err("resize is not supported on this target".into())
    }
    /// List recorded downloads of a browser driver.
    fn downloads_list(&self) -> Result<String, String> {
        Err("downloads works on browser tabs only".into())
    }
    /// Newly finished downloads after `since`, returning `(new_cursor, lines)`.
    fn downloads_since(&self, since: u64) -> (u64, Vec<String>) {
        (since, Vec::new())
    }
    /// Opt-in virtual-focus hook DLL for an already-running unprotected Session 1 desktop window.
    fn attach_vfocus(&self, _handle: &str, _games: &[String]) -> Result<(), String> {
        Err("vfocus is only supported on WinSta0 desktop windows".into())
    }
    fn detach_vfocus(&self, _handle: &str) -> Result<(), String> {
        Err("vfocus is only supported on WinSta0 desktop windows".into())
    }
    fn has_vfocus(&self, _handle: &str) -> bool {
        false
    }
}

pub type DriverFactory = Box<dyn Fn() -> Result<Arc<dyn Driver>, String> + Send + Sync>;

/// Starts the agent driver of an isolation mode.
pub type IsolateFactory = Box<dyn Fn(Isolate) -> Result<Arc<dyn Driver>, String> + Send + Sync>;

/// `target isolate`.
pub struct Isolation {
    pub start: IsolateFactory,
    /// Child sessions are enabled on this PC.
    pub child_enabled: fn() -> bool,
}

pub struct Drivers {
    pub web: Option<DriverFactory>,
    pub desktop: Option<Arc<dyn Driver>>,
    pub isolate: Option<Isolation>,
    /// The user's own browser.
    pub user: Option<DriverFactory>,
}

/// How many forgotten target ids are remembered, so a late call on one hears it was closed.
const GONE_KEEP: usize = 64;

#[derive(Default)]
struct Registry {
    next: u32,
    entries: HashMap<String, TargetInfo>,
    by_handle: HashMap<(Kind, String), String>,
    /// Targets the master opened for a client (not those it only listed): they keep it running.
    opened: HashSet<String>,
    /// Owning session of an agent-opened target (`None` once detached into the idle pool).
    opened_by: HashMap<String, u64>,
    /// Last activity timestamp of a target (used for LRU tab reuse and idle TTL reaping).
    last_used: HashMap<String, Instant>,
    /// Agent-opened user Chrome tabs eligible for immediate reuse (e.g. after `open_url read=true` or session close).
    reusable: HashSet<String>,
    /// Launch spec `(app, args)` for desktop/isolated targets we started, enabling clean promotion.
    launch_meta: HashMap<String, (String, String)>,
    /// Targets that have already succeeded on at least one mutating action (never auto-relaunched).
    mutated: HashSet<String>,
}

impl Registry {
    fn id_for(&mut self, info: TargetInfo) -> String {
        let key = (info.kind, info.handle.clone());
        if let Some(id) = self.by_handle.get(&key) {
            let id = id.clone();
            self.entries.insert(id.clone(), info);
            return id;
        }
        self.next += 1;
        let id = format!("{}{}", info.kind.prefix(), self.next);
        self.by_handle.insert(key, id.clone());
        self.entries.insert(id.clone(), info);
        id
    }

    fn replace(&mut self, id: &str, new_info: TargetInfo) {
        if let Some(old) = self.entries.insert(id.to_string(), new_info.clone()) {
            self.by_handle.remove(&(old.kind, old.handle));
        }
        self.by_handle.insert((new_info.kind, new_info.handle), id.to_string());
    }

    fn remove(&mut self, id: &str) -> Option<TargetInfo> {
        self.opened.remove(id);
        self.opened_by.remove(id);
        self.last_used.remove(id);
        self.reusable.remove(id);
        self.launch_meta.remove(id);
        self.mutated.remove(id);
        let info = self.entries.remove(id)?;
        self.by_handle.remove(&(info.kind, info.handle.clone()));
        Some(info)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputKind {
    Normal,
    File,
    Password,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuthScope {
    Password,
    Captcha,
}

impl AuthScope {
    fn label(self) -> &'static str {
        match self {
            AuthScope::Password => "entering a password",
            AuthScope::Captcha => "clicking/solving CAPTCHA",
        }
    }
}

fn is_local_host(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    h.is_empty() || h == "localhost" || h == "127.0.0.1" || h == "::1"
}

struct Lease {
    session: u64,
    until: Instant,
}

pub struct Engine {
    pub cfg: Config,
    drivers: Drivers,
    web: Mutex<Option<Arc<dyn Driver>>>,
    // One lock per mode: bringing the child session up takes a minute and must not hold the other.
    iso_desktop: Mutex<Option<Arc<dyn Driver>>>,
    iso_child: Mutex<Option<Arc<dyn Driver>>>,
    user_drv: Mutex<Option<Arc<dyn Driver>>>,
    app_cdp: Arc<crate::web::app_cdp::AppCdpDriver>,
    reg: Mutex<Registry>,
    views: Mutex<HashMap<String, TargetView>>,
    baselines: Mutex<HashMap<(u64, String), u64>>,
    err_cursors: Mutex<HashMap<(u64, String), u64>>,
    dl_cursors: Mutex<HashMap<(u64, Kind), u64>>,
    leases: Mutex<HashMap<String, Lease>>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Per-session, per-host, time-limited grants for password entry.
    auth_grants: Mutex<HashMap<(u64, String, AuthScope), Instant>>,
    /// Per-session, per-host, per-parent-directory TTL grants for local file uploads.
    upload_grants: Mutex<HashMap<(u64, String, String), Instant>>,
    /// Per-session, per-host, per-HTTP-method TTL grants for mutating `net fetch` calls.
    net_write_grants: Mutex<HashMap<(u64, String, String), Instant>>,
    /// Active sessions (`session_id -> client_name`), removed on `session_closed`.
    live_sessions: Mutex<HashMap<u64, String>>,
    /// Sessions granted CAPTCHA interaction for their entire lifetime (revoked automatically on `session_closed`).
    captcha_sessions: Mutex<std::collections::HashSet<u64>>,
    /// Data directory for `config.json` hot-reload and `passwords.json`.
    data_dir: std::path::PathBuf,
    /// When true, hot-reload `auth_allowlist` from `<data_dir>/config.json` on mtime change.
    watch_config: bool,
    live_auth_allow: Mutex<(Option<std::time::SystemTime>, Vec<String>)>,
    pub skills: crate::skill::Skills,
    /// Recently forgotten target ids (newest last).
    gone: Mutex<std::collections::VecDeque<String>>,
    /// Reports when a game or full-screen app owns the user's screen (overridable in tests).
    foreground_blocker: fn(&[String]) -> Option<String>,
    pub started: Instant,
}

pub const DEFAULT_EXPECT_MS: u64 = 5_000;
pub const DEFAULT_WAIT_MS: u64 = 10_000;
pub const SETTLE_MS: u64 = 1_500;
/// How long a page that emptied after an action ("Loading…") gets to show what comes next.
const TRANSITION_MS: u64 = 3_000;
/// Most characters of newly visible text an act result quotes.
pub const NEW_TEXT_MAX: usize = 240;

thread_local! {
    /// Time this thread spent waiting for apps (settle, wait_for, expect), so a skill replay can
    /// report the engine's own time apart from the app's.
    static APP_WAIT: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

/// Run a wait on the app and count its time as the app's.
/// How long a step waits for the element it names to appear, unless it gives `timeout_ms`.
pub const NAME_WAIT_MS: u64 = 2_000;
const NAME_POLL: Duration = Duration::from_millis(25);

/// The one element of `snap` named `name` (exactly, else as part of its name or as its value);
/// None when there is none, an error when several match. Prefers a unique semantic control over a
/// generic `click` wrapper sharing the same label (common in SPAs like Gmail).
fn named(snap: &Snapshot, name: &str) -> Result<Option<u32>, String> {
    let want = name.trim().to_lowercase();
    let pick = |v: Vec<&model::Element>| -> Result<Option<u32>, String> {
        match v.as_slice() {
            [one] => Ok(Some(one.id)),
            [] => Ok(None),
            many => {
                let semantic: Vec<&model::Element> = many.iter().copied().filter(|e| e.role != model::Role::Click).collect();
                if semantic.len() == 1 {
                    return Ok(Some(semantic[0].id));
                }
                Err(format!(
                    "name \"{name}\" matches {} elements: {}; use an id",
                    many.len(),
                    many.iter().take(6).map(|e| format!("[{}] {} \"{}\"", e.id, e.role.code(), e.name)).collect::<Vec<_>>().join(", ")
                ))
            }
        }
    };
    if let Some(found) = pick(snap.elements.iter().filter(|e| e.name.to_lowercase() == want).collect())? {
        return Ok(Some(found));
    }
    pick(
        snap.elements
            .iter()
            .filter(|e| e.name.to_lowercase().contains(&want) || e.value.as_deref().is_some_and(|v| v.to_lowercase() == want))
            .collect(),
    )
}

fn app_wait<T>(f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let out = f();
    APP_WAIT.with(|w| w.set(w.get() + t.elapsed()));
    out
}

/// Time the current thread has spent waiting for apps so far.
pub fn app_waited() -> Duration {
    APP_WAIT.with(|w| w.get())
}

/// Most of the page's elements went away and nothing took their place: a view is loading.
pub fn looks_like_transition(before: &Snapshot, after: &Snapshot) -> bool {
    let b = before.elements.len();
    if b < 3 {
        return false;
    }
    let old: HashSet<u32> = before.elements.iter().map(|e| e.id).collect();
    let added = after.elements.iter().filter(|e| !old.contains(&e.id)).count();
    let kept = after.elements.len() - added;
    added == 0 && kept * 2 <= b
}

/// Lines of visible text that appeared (confirmations, errors), minus element names already listed.
pub fn new_text(before: &str, after: &str, snap: &Snapshot) -> Option<String> {
    let old: HashSet<&str> = before.lines().map(str::trim).collect();
    let names: HashSet<&str> = snap.elements.iter().map(|e| e.name.as_str()).collect();
    let mut seen = HashSet::new();
    let lines: Vec<&str> = after
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !old.contains(l) && !names.contains(l) && seen.insert(*l))
        .collect();
    (!lines.is_empty()).then(|| model::clip(&lines.join(" | "), NEW_TEXT_MAX))
}
const TEXT_MAX: usize = 6_000;
const READ_STEP_MAX: usize = 1_600;

/// Compact visible text captured mid-batch by `act` `op: "read"`.
fn compact_read_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev = String::new();
    for line in raw.lines() {
        let cleaned = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if cleaned.is_empty() || cleaned == prev {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&cleaned);
        prev = cleaned;
        if out.chars().count() >= max_chars {
            break;
        }
    }
    model::clip(&out, max_chars)
}

fn arg_str<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

impl Engine {
    pub fn new(cfg: Config, drivers: Drivers) -> Arc<Engine> {
        Self::with_skills(cfg, drivers, crate::skill::Skills::new())
    }

    pub fn with_skills(cfg: Config, drivers: Drivers, skills: crate::skill::Skills) -> Arc<Engine> {
        let app_cdp = Arc::new(crate::web::app_cdp::AppCdpDriver::new(cfg.clone()));
        Arc::new(Engine {
            cfg,
            drivers,
            web: Mutex::new(None),
            iso_desktop: Mutex::new(None),
            iso_child: Mutex::new(None),
            user_drv: Mutex::new(None),
            app_cdp,
            reg: Mutex::new(Registry::default()),
            views: Mutex::new(HashMap::new()),
            baselines: Mutex::new(HashMap::new()),
            err_cursors: Mutex::new(HashMap::new()),
            dl_cursors: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            auth_grants: Mutex::new(HashMap::new()),
            upload_grants: Mutex::new(HashMap::new()),
            net_write_grants: Mutex::new(HashMap::new()),
            live_sessions: Mutex::new(HashMap::new()),
            captcha_sessions: Mutex::new(std::collections::HashSet::new()),
            data_dir: crate::config::data_dir(),
            watch_config: false,
            live_auth_allow: Mutex::new((None, Vec::new())),
            skills,
            gone: Mutex::new(std::collections::VecDeque::new()),
            foreground_blocker: crate::hud::foreground_blocker,
            started: Instant::now(),
        })
    }

    pub fn new_live(cfg: Config, drivers: Drivers) -> Arc<Engine> {
        let mut e = Arc::try_unwrap(Self::new(cfg, drivers)).ok().expect("unique engine");
        e.watch_config = true;
        Arc::new(e)
    }

    #[cfg(test)]
    pub fn with_data_dir(cfg: Config, drivers: Drivers, dir: std::path::PathBuf, watch_config: bool) -> Arc<Engine> {
        let mut e = Arc::try_unwrap(Self::new(cfg, drivers)).ok().expect("unique engine");
        e.data_dir = dir;
        e.watch_config = watch_config;
        Arc::new(e)
    }

    #[cfg(test)]
    pub fn with_foreground_blocker(cfg: Config, drivers: Drivers, blocker: fn(&[String]) -> Option<String>) -> Arc<Engine> {
        let app_cdp = Arc::new(crate::web::app_cdp::AppCdpDriver::new(cfg.clone()));
        Arc::new(Engine {
            cfg,
            drivers,
            web: Mutex::new(None),
            iso_desktop: Mutex::new(None),
            iso_child: Mutex::new(None),
            user_drv: Mutex::new(None),
            app_cdp,
            reg: Mutex::new(Registry::default()),
            views: Mutex::new(HashMap::new()),
            baselines: Mutex::new(HashMap::new()),
            err_cursors: Mutex::new(HashMap::new()),
            dl_cursors: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            auth_grants: Mutex::new(HashMap::new()),
            upload_grants: Mutex::new(HashMap::new()),
            net_write_grants: Mutex::new(HashMap::new()),
            live_sessions: Mutex::new(HashMap::new()),
            captcha_sessions: Mutex::new(std::collections::HashSet::new()),
            data_dir: crate::config::data_dir(),
            watch_config: false,
            live_auth_allow: Mutex::new((None, Vec::new())),
            skills: crate::skill::Skills::new(),
            gone: Mutex::new(std::collections::VecDeque::new()),
            foreground_blocker: blocker,
            started: Instant::now(),
        })
    }

    pub fn call(&self, sess: &Session, name: &str, args: &Value) -> ToolOutput {
        let r = match name {
            "target" => self.tool_target(sess, args),
            "observe" => self.tool_observe(sess.id, args),
            "act" => self.tool_act_sess(sess.id, Some(sess), args),
            "vision" => self.tool_vision(args),
            "net" => self.tool_net(sess, args),
            "skill" => crate::skill::tool(self, sess.id, Some(sess), args),
            _ => Err(format!("unknown tool '{name}'")),
        };
        let mut out = r.unwrap_or_else(ToolOutput::error);
        if out.is_error {
            self.forget_if_gone(args);
        }
        if let Some(n) = self.note_for(args) {
            out.push_line(&format!("note: {n}"));
        }
        out
    }

    /// A note the target's driver kept for the agent, if the call names a known target.
    fn note_for(&self, args: &Value) -> Option<String> {
        let id = arg_str(args, "target_id")?.trim();
        let info = self.reg.lock().unwrap().entries.get(id).cloned()?;
        self.running(info.kind)?.take_note(&info.handle)
    }

    /// A call on a target failed: if the target no longer exists, forget it now.
    fn forget_if_gone(&self, args: &Value) {
        let Some(id) = arg_str(args, "target_id").map(str::trim) else { return };
        let Some(info) = self.reg.lock().unwrap().entries.get(id).cloned() else { return };
        if self.running(info.kind).is_some_and(|d| !d.alive(&info.handle)) {
            self.forget(id);
        }
    }

    // ---------- drivers and targets ----------

    fn web(&self, start: bool) -> Result<Option<Arc<dyn Driver>>, String> {
        let mut g = self.web.lock().unwrap();
        if g.is_none() && start {
            let f = self.drivers.web.as_ref().ok_or("browser driver is not available")?;
            *g = Some(f()?);
        }
        Ok(g.clone())
    }

    fn iso_slot(&self, mode: Isolate) -> &Mutex<Option<Arc<dyn Driver>>> {
        match mode {
            Isolate::Desktop => &self.iso_desktop,
            Isolate::Child => &self.iso_child,
        }
    }

    fn isolated(&self, mode: Isolate, start: bool) -> Result<Option<Arc<dyn Driver>>, String> {
        let mut g = self.iso_slot(mode).lock().unwrap();
        if g.is_none() && start {
            let iso = self.drivers.isolate.as_ref().ok_or("isolation is not available here")?;
            *g = Some((iso.start)(mode)?);
        }
        Ok(g.clone())
    }

    /// Where `target isolate` runs `app`: the mode asked for; else packaged apps and known real-input
    /// apps (`cfg.child_apps`) go to the child session when child sessions are on; else the configured mode.
    fn isolate_mode(&self, args: &Value, app: &str) -> Result<Isolate, String> {
        if let Some(m) = arg_str(args, "isolate") {
            return Isolate::from_name(m).ok_or_else(|| format!("isolate is desktop or child, not '{m}'"));
        }
        let child_on = || self.drivers.isolate.as_ref().is_some_and(|i| (i.child_enabled)());
        Ok(if (is_app_id(app) || self.cfg.prefers_child(app)) && child_on() {
            Isolate::Child
        } else {
            self.cfg.isolate
        })
    }

    /// Target kind for `launch` or `isolate`. When `cfg.launch_isolated` is on and isolation is
    /// available, `launch` isolates by default so newly started apps never touch the user's screen
    /// or focus (unless `isolate: "none"` is asked for, which is still refused while a game or
    /// full-screen app owns the screen).
    fn launch_kind(&self, action: &str, args: &Value, app: &str) -> Result<Kind, String> {
        let kind = if action == "isolate" {
            Kind::Session(self.isolate_mode(args, app)?)
        } else {
            match arg_str(args, "isolate") {
                Some("none") => Kind::Window,
                Some(m) => Kind::Session(Isolate::from_name(m).ok_or_else(|| format!("isolate is desktop, child or none, not '{m}'"))?),
                None if self.cfg.launch_isolated && self.drivers.isolate.is_some() => {
                    let child_on = self.drivers.isolate.as_ref().is_some_and(|i| (i.child_enabled)());
                    if is_app_id(app) && !child_on {
                        Kind::Window
                    } else {
                        Kind::Session(self.isolate_mode(args, app)?)
                    }
                }
                None => Kind::Window,
            }
        };
        if kind == Kind::Window
            && let Some(why) = (self.foreground_blocker)(&self.cfg.games)
        {
            return Err(format!(
                "refused to launch on your desktop while {why}; use isolate: \"desktop\" or \"child\" so the full-screen window is untouched"
            ));
        }
        Ok(kind)
    }

    fn user_driver(&self, start: bool) -> Result<Option<Arc<dyn Driver>>, String> {
        let mut g = self.user_drv.lock().unwrap();
        if g.is_none() && start {
            let f = self.drivers.user.as_ref().ok_or("your browser cannot be used here")?;
            *g = Some(f()?);
        }
        Ok(g.clone())
    }

    /// The driver of a kind if it is already running (never starts one).
    fn running(&self, kind: Kind) -> Option<Arc<dyn Driver>> {
        match kind {
            Kind::Tab => self.web.lock().unwrap().clone(),
            Kind::Window => self.drivers.desktop.clone(),
            Kind::Session(mode) => self.iso_slot(mode).lock().unwrap().clone(),
            Kind::User => self.user_drv.lock().unwrap().clone(),
            Kind::AppCdp => self.app_cdp.has_attached().then(|| self.app_cdp.clone() as Arc<dyn Driver>),
        }
    }

    fn driver(&self, kind: Kind) -> Result<Arc<dyn Driver>, String> {
        match kind {
            Kind::Tab => self.web(true)?.ok_or_else(|| "browser driver is not available".into()),
            Kind::Window => self.drivers.desktop.clone().ok_or_else(|| "desktop driver is not available".into()),
            Kind::Session(mode) => self.isolated(mode, true)?.ok_or_else(|| "isolation is not available".into()),
            Kind::User => self.user_driver(true)?.ok_or_else(|| "your browser is not connected".into()),
            Kind::AppCdp => Ok(self.app_cdp.clone() as Arc<dyn Driver>),
        }
    }

    pub fn resolve(&self, id: &str) -> Result<(TargetInfo, Arc<dyn Driver>), String> {
        let id = id.trim();
        let info = self
            .reg
            .lock()
            .unwrap()
            .entries
            .get(id)
            .cloned()
            .ok_or_else(|| {
                if self.gone.lock().unwrap().iter().any(|g| g == id) {
                    format!("target '{id}' was closed; call target list for what is open")
                } else {
                    format!("unknown target '{id}'; call target list")
                }
            })?;
        let d = self.driver(info.kind)?;
        Ok((info, d))
    }

    pub fn register(&self, info: TargetInfo) -> String {
        self.reg.lock().unwrap().id_for(info)
    }

    /// Register a target the master itself opened, launched or isolated.
    fn register_opened(&self, info: TargetInfo) -> String {
        let mut reg = self.reg.lock().unwrap();
        let id = reg.id_for(info);
        reg.opened.insert(id.clone());
        reg.last_used.insert(id.clone(), Instant::now());
        id
    }

    fn register_opened_by(&self, info: TargetInfo, session: u64) -> String {
        let mut reg = self.reg.lock().unwrap();
        let id = reg.id_for(info);
        reg.opened.insert(id.clone());
        reg.opened_by.insert(id.clone(), session);
        reg.last_used.insert(id.clone(), Instant::now());
        reg.reusable.remove(&id);
        id
    }

    fn touch_target(&self, session: Option<u64>, id: &str, claim: bool) {
        let mut reg = self.reg.lock().unwrap();
        if reg.entries.contains_key(id) {
            reg.last_used.insert(id.to_string(), Instant::now());
            if claim && reg.opened.contains(id) {
                reg.reusable.remove(id);
                if let Some(s) = session {
                    reg.opened_by.insert(id.to_string(), s);
                }
            }
        }
    }

    /// Atomically claim an idle/reusable agent-opened user Chrome tab for `open_url browser=user`.
    /// Never claims tabs opened by the user themselves (only `reg.opened` entries).
    fn claim_reusable_user_tab(&self, session: u64, url: &str) -> Option<(String, TargetInfo)> {
        let want_host = crate::net::host_of(url);
        let now = Instant::now();
        let mut reg = self.reg.lock().unwrap();
        let mut leases = self.leases.lock().unwrap();
        let mut cands: Vec<(bool, Instant, String)> = Vec::new();
        for id in &reg.opened {
            let Some(info) = reg.entries.get(id) else { continue };
            if info.kind != Kind::User {
                continue;
            }
            let lease = leases.get(id);
            if lease.is_some_and(|l| l.session != session && l.until > now) {
                continue;
            }
            let free = reg.reusable.contains(id)
                || !reg.opened_by.contains_key(id)
                || lease.is_none_or(|l| l.until <= now);
            if !free {
                continue;
            }
            let same_host = want_host.is_some() && crate::net::host_of(&info.app) == want_host;
            let last = reg.last_used.get(id).copied().unwrap_or(self.started);
            cands.push((same_host, last, id.clone()));
        }
        // Prefer same-host reusable tab, then least-recently-used so the most recent read stays warm.
        cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let (_, _, chosen) = cands.into_iter().next()?;
        let info = reg.entries.get(&chosen)?.clone();
        reg.reusable.remove(&chosen);
        reg.opened_by.insert(chosen.clone(), session);
        reg.last_used.insert(chosen.clone(), now);
        leases.insert(chosen.clone(), Lease { session, until: now + Duration::from_secs(self.cfg.lease_secs) });
        Some((chosen, info))
    }

    fn close_pooled_targets(&self, ids: Vec<(String, TargetInfo)>) {
        if ids.is_empty() {
            return;
        }
        let Some(d) = self.running(Kind::User) else { return };
        for (id, info) in ids {
            let lock = self.op_lock(&id);
            let Ok(_g) = lock.try_lock() else { continue };
            let _ = d.close(&info.handle);
            drop(_g);
            self.forget(&id);
        }
    }

    /// Close excess idle/reusable agent-opened user Chrome tabs beyond `cfg.user_tab_pool`.
    pub fn trim_user_tab_pool(&self) {
        let now = Instant::now();
        let excess: Vec<(String, TargetInfo)> = {
            let reg = self.reg.lock().unwrap();
            let leases = self.leases.lock().unwrap();
            let mut idle: Vec<(Instant, String, TargetInfo)> = Vec::new();
            for id in &reg.opened {
                let Some(info) = reg.entries.get(id) else { continue };
                if info.kind != Kind::User {
                    continue;
                }
                let lease = leases.get(id);
                let is_idle = reg.reusable.contains(id)
                    || !reg.opened_by.contains_key(id)
                    || lease.is_none_or(|l| l.until <= now);
                if is_idle {
                    let last = reg.last_used.get(id).copied().unwrap_or(self.started);
                    idle.push((last, id.clone(), info.clone()));
                }
            }
            if idle.len() <= self.cfg.user_tab_pool {
                return;
            }
            idle.sort_by_key(|(t, _, _)| *t);
            let drop_n = idle.len() - self.cfg.user_tab_pool;
            idle.into_iter().take(drop_n).map(|(_, id, info)| (id, info)).collect()
        };
        self.close_pooled_targets(excess);
    }

    /// Reap idle agent-opened user Chrome tabs whose `last_used` exceeded `cfg.user_tab_ttl_secs`,
    /// and enforce `cfg.user_tab_pool`. Never touches user-owned tabs.
    pub fn reap_idle_user_tabs(&self) {
        self.trim_user_tab_pool();
        if self.cfg.user_tab_ttl_secs == 0 {
            return;
        }
        let ttl = Duration::from_secs(self.cfg.user_tab_ttl_secs);
        let now = Instant::now();
        let expired: Vec<(String, TargetInfo)> = {
            let reg = self.reg.lock().unwrap();
            let leases = self.leases.lock().unwrap();
            let mut out = Vec::new();
            for id in &reg.opened {
                let Some(info) = reg.entries.get(id) else { continue };
                if info.kind != Kind::User {
                    continue;
                }
                let lease = leases.get(id);
                let is_idle = reg.reusable.contains(id)
                    || !reg.opened_by.contains_key(id)
                    || lease.is_none_or(|l| l.until <= now);
                if is_idle
                    && let Some(last) = reg.last_used.get(id)
                    && now.saturating_duration_since(*last) >= ttl
                {
                    out.push((id.clone(), info.clone()));
                }
            }
            out
        };
        self.close_pooled_targets(expired);
    }

    /// Drop a target that is closed or gone, and what its driver kept for it.
    fn forget(&self, id: &str) {
        let info = self.reg.lock().unwrap().remove(id);
        self.views.lock().unwrap().remove(id);
        self.baselines.lock().unwrap().retain(|(_, t), _| t != id);
        self.err_cursors.lock().unwrap().retain(|(_, t), _| t != id);
        self.leases.lock().unwrap().remove(id);
        self.locks.lock().unwrap().remove(id);
        crate::vision::forget(id);
        if let Some(info) = info {
            if info.kind == Kind::User
                && let Some(w) = self.running(Kind::Tab)
            {
                w.drop_mirror(id);
            }
            if let Some(d) = self.running(info.kind) {
                d.forget(&info.handle);
            }
            let mut gone = self.gone.lock().unwrap();
            gone.push_back(id.to_string());
            if gone.len() > GONE_KEEP {
                gone.pop_front();
            }
        }
    }

    pub fn op_lock(&self, id: &str) -> Arc<Mutex<()>> {
        self.locks.lock().unwrap().entry(id.to_string()).or_default().clone()
    }

    pub fn lease(&self, session: u64, id: &str) -> Result<(), String> {
        {
            let mut g = self.leases.lock().unwrap();
            let now = Instant::now();
            if let Some(l) = g.get(id)
                && l.session != session && l.until > now {
                    return Err(format!(
                        "target {id} is leased by another client for {}s more; use another target",
                        (l.until - now).as_secs().max(1)
                    ));
                }
            g.insert(id.to_string(), Lease { session, until: now + Duration::from_secs(self.cfg.lease_secs) });
        }
        self.touch_target(Some(session), id, true);
        Ok(())
    }

    fn session_group(session: u64) -> String {
        format!("cua #{session}")
    }

    pub fn session_closed(&self, session: u64) {
        let detached_user: Vec<String> = {
            let mut reg = self.reg.lock().unwrap();
            let owned: Vec<String> = reg
                .opened_by
                .iter()
                .filter(|(_, s)| **s == session)
                .map(|(id, _)| id.clone())
                .collect();
            let mut user_ids = Vec::new();
            for id in owned {
                reg.opened_by.remove(&id);
                if reg.entries.get(&id).is_some_and(|i| i.kind == Kind::User) {
                    reg.reusable.insert(id.clone());
                    user_ids.push(id);
                }
            }
            user_ids
        };
        self.leases.lock().unwrap().retain(|_, l| l.session != session);
        self.baselines.lock().unwrap().retain(|(s, _), _| *s != session);
        self.err_cursors.lock().unwrap().retain(|(s, _), _| *s != session);
        self.dl_cursors.lock().unwrap().retain(|(s, _), _| *s != session);
        self.auth_grants.lock().unwrap().retain(|(s, _, _), _| *s != session);
        self.upload_grants.lock().unwrap().retain(|(s, _, _), _| *s != session);
        self.net_write_grants.lock().unwrap().retain(|(s, _, _), _| *s != session);
        self.live_sessions.lock().unwrap().remove(&session);
        self.captcha_sessions.lock().unwrap().remove(&session);
        self.skills.session_closed(session);
        self.trim_user_tab_pool();
        // Move any surviving warm-pool tabs out of the closed session's `cua #<id>` group into idle `cua`.
        if !detached_user.is_empty()
            && let Some(drv) = self.running(Kind::User)
        {
            let surviving: Vec<String> = {
                let reg = self.reg.lock().unwrap();
                detached_user
                    .into_iter()
                    .filter_map(|id| reg.entries.get(&id).map(|i| i.handle.clone()))
                    .collect()
            };
            for handle in surviving {
                drv.assign_tab_group(&handle, "cua", true);
            }
        }
    }

    pub fn session_opened(&self, session: u64, client: String) {
        self.live_sessions.lock().unwrap().insert(session, client);
    }

    /// Grant CAPTCHA interaction for the full lifetime of `target_id` (or every live session other than `caller_id`).
    pub fn grant_captcha_sessions(&self, target_id: Option<u64>, caller_id: u64) -> Result<Vec<u64>, String> {
        let live = self.live_sessions.lock().unwrap();
        let mut granted = Vec::new();
        match target_id {
            Some(sid) => {
                if !live.contains_key(&sid) {
                    return Err(format!("session {sid} is not active"));
                }
                self.captcha_sessions.lock().unwrap().insert(sid);
                granted.push(sid);
            }
            None => {
                let mut cap = self.captcha_sessions.lock().unwrap();
                for &sid in live.keys() {
                    if sid != caller_id {
                        cap.insert(sid);
                        granted.push(sid);
                    }
                }
                granted.sort_unstable();
            }
        }
        Ok(granted)
    }

    /// Revoke CAPTCHA permission from `target_id` (or all sessions if None).
    pub fn revoke_captcha_sessions(&self, target_id: Option<u64>) -> Vec<u64> {
        let mut cap = self.captcha_sessions.lock().unwrap();
        let mut revoked = Vec::new();
        match target_id {
            Some(sid) => {
                if cap.remove(&sid) {
                    revoked.push(sid);
                }
            }
            None => {
                revoked.extend(cap.drain());
                revoked.sort_unstable();
            }
        }
        revoked
    }

    pub fn captcha_status(&self, caller_id: u64) -> Value {
        let live = self.live_sessions.lock().unwrap();
        let cap = self.captcha_sessions.lock().unwrap();
        let mut rows: Vec<(u64, String, bool)> = live
            .iter()
            .filter(|&(&sid, _)| sid != caller_id)
            .map(|(&sid, name)| (sid, name.clone(), cap.contains(&sid)))
            .collect();
        rows.sort_by_key(|(sid, _, _)| *sid);
        serde_json::json!({
            "sessions": rows.into_iter().map(|(id, client, captcha_allowed)| serde_json::json!({
                "id": id,
                "client": client,
                "captcha_allowed": captcha_allowed,
            })).collect::<Vec<_>>()
        })
    }

    fn auth_host_allowed(&self, host: &str) -> bool {
        if self.cfg.auth_allowed(host) {
            return true;
        }
        if !self.watch_config {
            return false;
        }
        let cfg_path = self.data_dir.join("config.json");
        let mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
        let mut cache = self.live_auth_allow.lock().unwrap();
        if cache.0 != mtime {
            cache.1 = if mtime.is_some() { crate::config::read_auth_allowlist(&self.data_dir) } else { Vec::new() };
            cache.0 = mtime;
        }
        crate::config::host_in_allowlist(host, &cache.1)
    }

    fn password_already_allowed(&self, elicit: Option<&Session>, host: &str) -> bool {
        if is_local_host(host) || self.auth_host_allowed(host) {
            return true;
        }
        let Some(sess) = elicit else { return false };
        let key = (sess.id, host.trim().to_ascii_lowercase(), AuthScope::Password);
        let now = Instant::now();
        self.auth_grants.lock().unwrap().get(&key).is_some_and(|exp| *exp > now)
    }

    /// Enforce user confirmation for password entry (per-site, allowlist or TTL grant) and CAPTCHA
    /// interaction (session-lifetime grant via elicitation or `cua-mcp captcha allow`, revoked on session close).
    fn require_auth_grant(&self, elicit: Option<&Session>, host: &str, scope: AuthScope) -> Result<(), String> {
        if is_local_host(host) {
            return Ok(());
        }
        if scope == AuthScope::Captcha {
            let host_key = host.trim().to_ascii_lowercase();
            let Some(sess) = elicit else {
                return Err(format!("{} on {host} blocked: no active session to ask the user for confirmation", scope.label()));
            };
            if self.captcha_sessions.lock().unwrap().contains(&sess.id) {
                return Ok(());
            }
            let msg = format!(
                "Allow {} for the entire lifetime of this agent session (session {}, revoked automatically when the session ends)?",
                scope.label(),
                sess.id
            );
            return match sess.elicit_confirm(&msg, Duration::from_secs(120)) {
                Ok(true) => {
                    self.captcha_sessions.lock().unwrap().insert(sess.id);
                    Ok(())
                }
                Ok(false) => Err(format!(
                    "the user declined {} for session {} (if your client auto-declines MCP elicitation, ask the user in chat and once approved call target action=\"allow_captcha\", or run cua-mcp captcha allow {})",
                    scope.label(),
                    sess.id,
                    sess.id
                )),
                Err(e) => Err(format!(
                    "{} on {host_key} blocked: {e} (ask the user in chat and once approved call target action=\"allow_captcha\", or run cua-mcp captcha allow {})",
                    scope.label(),
                    sess.id
                )),
            };
        }
        if scope == AuthScope::Password && self.auth_host_allowed(host) {
            return Ok(());
        }
        let host_key = host.trim().to_ascii_lowercase();
        let allow_hint = if scope == AuthScope::Password && !host_key.is_empty() {
            format!(" (or allow this domain via: cua-mcp auth allow {host_key})")
        } else {
            String::new()
        };
        let Some(sess) = elicit else {
            return Err(format!("{} on {host} blocked: no active session to ask the user for confirmation{allow_hint}", scope.label()));
        };
        let key = (sess.id, host_key.clone(), scope);
        let now = Instant::now();
        {
            let mut g = self.auth_grants.lock().unwrap();
            g.retain(|_, exp| *exp > now);
            if g.get(&key).is_some_and(|exp| *exp > now) {
                return Ok(());
            }
        }
        let ttl_secs = self.cfg.auth_grant_secs;
        let ttl_desc = if ttl_secs >= 60 {
            format!("{} min", ttl_secs.div_ceil(60))
        } else {
            format!("{ttl_secs}s")
        };
        let msg = format!(
            "Allow {} on {host_key} for this agent session (valid for {ttl_desc}, this site only)?",
            scope.label()
        );
        match sess.elicit_confirm(&msg, Duration::from_secs(120)) {
            Ok(true) => {
                if ttl_secs > 0 {
                    self.auth_grants.lock().unwrap().insert(key, Instant::now() + Duration::from_secs(ttl_secs));
                }
                Ok(())
            }
            Ok(false) => Err(format!("the user declined {} on {host_key}", scope.label())),
            Err(e) => Err(format!("{} on {host_key} blocked: {e}{allow_hint}", scope.label())),
        }
    }

    /// True while the user's browser has an active `DevToolsActivePort` CDP connection that would
    /// require another Allow click if dropped on idle exit.
    pub fn has_live_user_cdp(&self) -> bool {
        self.running(Kind::User).is_some_and(|d| d.has_live_user_cdp())
    }

    /// Cleanly shut down running drivers before the master process exits.
    pub fn shutdown(&self) {
        for d in [
            self.running(Kind::User),
            self.running(Kind::AppCdp),
            self.running(Kind::Window),
            self.running(Kind::Tab),
            self.running(Kind::Session(Isolate::Desktop)),
            self.running(Kind::Session(Isolate::Child)),
        ]
        .into_iter()
        .flatten()
        {
            d.shutdown();
        }
    }

    fn take_errors_for(&self, session: u64, id: &str, d: &dyn Driver, handle: &str) -> Vec<String> {
        let key = (session, id.to_string());
        let since = self.err_cursors.lock().unwrap().get(&key).copied().unwrap_or(0);
        let (next, lines) = d.errors_since(handle, since);
        if next != since {
            self.err_cursors.lock().unwrap().insert(key, next);
        }
        lines
    }

    fn take_downloads_for(&self, session: u64, kind: Kind, d: &dyn Driver) -> Vec<String> {
        if !matches!(kind, Kind::Tab | Kind::User | Kind::AppCdp) {
            return Vec::new();
        }
        let key = (session, kind);
        let since = self.dl_cursors.lock().unwrap().get(&key).copied().unwrap_or(0);
        let (next, lines) = d.downloads_since(since);
        if next != since {
            self.dl_cursors.lock().unwrap().insert(key, next);
        }
        lines
    }

    pub fn active_targets(&self) -> usize {
        self.reg.lock().unwrap().entries.len()
    }

    /// Targets the master opened that still exist; the ones that went away are forgotten here.
    pub fn held_targets(&self) -> usize {
        let held: Vec<(String, TargetInfo)> = {
            let reg = self.reg.lock().unwrap();
            reg.opened.iter().filter_map(|id| reg.entries.get(id).map(|i| (id.clone(), i.clone()))).collect()
        };
        let mut live = 0;
        for (id, info) in held {
            if self.running(info.kind).is_some_and(|d| d.alive(&info.handle)) {
                live += 1;
            } else {
                self.forget(&id);
            }
        }
        live
    }

    /// Live child-session targets currently tracked by the master (both launched and listed).
    pub fn held_child_targets(&self) -> usize {
        let child_entries: Vec<(String, TargetInfo)> = {
            let reg = self.reg.lock().unwrap();
            reg.entries
                .iter()
                .filter(|(_, i)| i.kind == Kind::Session(Isolate::Child))
                .map(|(id, i)| (id.clone(), i.clone()))
                .collect()
        };
        let mut live = 0;
        for (id, info) in child_entries {
            if self.running(info.kind).is_some_and(|d| d.alive(&info.handle)) {
                live += 1;
            } else {
                self.forget(&id);
            }
        }
        live
    }

    // ---------- snapshots ----------

    /// Take a snapshot and store it under the target's next rev.
    pub fn snap(&self, id: &str, info: &TargetInfo, d: &dyn Driver, all: bool) -> Result<(u64, Arc<Snapshot>), String> {
        let raw = d.snapshot(&info.handle, all)?;
        let title = raw.title.clone();
        let loc = raw.location.clone();
        let r = self.views.lock().unwrap().entry(id.to_string()).or_default().ingest(raw);
        let mut reg = self.reg.lock().unwrap();
        if let Some(e) = reg.entries.get_mut(id) {
            if !title.is_empty() {
                e.title = title;
            }
            if !loc.is_empty() && matches!(e.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
                e.app = loc;
            }
        }
        reg.last_used.insert(id.to_string(), Instant::now());
        Ok(r)
    }

    /// Render the snapshot for this session: full the first time, a delta afterwards.
    pub fn render_for(&self, session: u64, id: &str, rev: u64, snap: &Snapshot, force_full: bool) -> String {
        let base = self.baselines.lock().unwrap().get(&(session, id.to_string())).copied();
        let prev = if force_full { None } else { base.and_then(|b| self.views.lock().unwrap().get(id).and_then(|v| v.get(b)).map(|s| (b, s))) };
        self.baselines.lock().unwrap().insert((session, id.to_string()), rev);
        match prev {
            Some((b, p)) => model::format_delta(id, b, rev, &model::diff(&p, snap), snap),
            None => model::format_full(id, rev, snap),
        }
    }

    pub fn key_of(&self, id: &str, element: u32) -> Result<String, String> {
        self.views
            .lock()
            .unwrap()
            .get(id)
            .and_then(|v| v.ids.key_of(element).map(str::to_string))
            .ok_or_else(|| format!("element [{element}] is unknown on {id}; observe again"))
    }

    pub fn locator_of(&self, id: &str, element: u32) -> Option<String> {
        if let Some(l) = self.views.lock().unwrap().get(id).and_then(|v| v.locators.get(&element).cloned()) {
            return Some(l);
        }
        let key = self.key_of(id, element).ok()?;
        let (info, d) = self.resolve(id).ok()?;
        d.locator(&info.handle, &key)
    }

    /// Element id for a stable locator on a target, if the element is there now.
    pub fn id_by_locator(&self, id: &str, locator: &str) -> Result<Option<u32>, String> {
        let (info, d) = self.resolve(id)?;
        let Some(key) = d.find(&info.handle, locator)? else { return Ok(None) };
        Ok(Some(self.views.lock().unwrap().entry(id.to_string()).or_default().ids.id_for(&key)))
    }

    /// Replace `{{key:...}}` element references from drivers with the ids the model knows.
    fn map_keys(&self, id: &str, msg: String) -> String {
        if !msg.contains("{{key:") {
            return msg;
        }
        let views = self.views.lock().unwrap();
        let mut out = String::with_capacity(msg.len());
        let mut rest = msg.as_str();
        while let Some(i) = rest.find("{{key:") {
            out.push_str(&rest[..i]);
            let after = &rest[i + 6..];
            let Some(j) = after.find("}}") else {
                out.push_str(&rest[i..]);
                rest = "";
                break;
            };
            let key = &after[..j];
            let known = views.get(id).and_then(|v| v.ids.ids_for_key(key));
            match known {
                Some(n) => out.push_str(&format!("[{n}]")),
                None => out.push_str("an element"),
            }
            rest = &after[j + 2..];
        }
        out.push_str(rest);
        out
    }

    pub fn view_get(&self, id: &str, rev: u64) -> Option<Arc<Snapshot>> {
        self.views.lock().unwrap().get(id).and_then(|v| v.get(rev))
    }

    // ---------- target ----------

    fn tool_target(&self, sess: &Session, args: &Value) -> Result<ToolOutput, String> {
        let action = arg_str(args, "action").ok_or("target needs action")?;
        match action {
            "list" => self.target_list(arg_str(args, "filter")),
            "allow_captcha" => {
                self.captcha_sessions.lock().unwrap().insert(sess.id);
                crate::log!("session {} enabled CAPTCHA for session lifetime via target allow_captcha", sess.id);
                Ok(ToolOutput::text(format!(
                    "CAPTCHA interaction allowed for the lifetime of session {} (auto-revoked when this session closes; passwords remain gated)",
                    sess.id
                )))
            }
            "user" => {
                self.user_driver(true)?;
                self.target_list(arg_str(args, "filter"))
            }
            "attach_cdp" => {
                let items = self.app_cdp.attach(arg_str(args, "url"))?;
                let mut out = String::new();
                let mut reg = self.reg.lock().unwrap();
                for info in items {
                    let id = reg.id_for(info.clone());
                    let _ = writeln!(
                        out,
                        "{id} {} \"{}\" {}",
                        info.kind.label(),
                        model::clip(&info.title, 70).replace('"', "'"),
                        model::clip(&info.app, 80)
                    );
                }
                if out.is_empty() {
                    out.push_str("(attached, no page targets)\n");
                }
                Ok(ToolOutput::text(out))
            }
            "open_url" => {
                let urls = arg_str_list(args, "urls", "url", "open_url")?;
                if urls.len() > 12 {
                    return Err("open_url accepts at most 12 urls in one batch".into());
                }
                let read = args.get("read").and_then(Value::as_bool).unwrap_or(false);
                let kind = if arg_str(args, "browser") == Some("user") { Kind::User } else { Kind::Tab };
                let d = self.driver(kind)?;
                if urls.len() == 1 {
                    return self.open_or_reuse_url(sess.id, kind, &urls[0], read, d, true);
                }
                let results: Vec<Result<String, String>> = std::thread::scope(|s| {
                    let handles: Vec<_> = urls
                        .iter()
                        .map(|url| {
                            let d = d.clone();
                            s.spawn(move || {
                                self.open_or_reuse_url(sess.id, kind, url, read, d, false)
                                    .map(|o| o.first_text().to_string())
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().unwrap_or_else(|_| Err("open_url worker panicked".into())))
                        .collect()
                });
                if kind == Kind::User && read {
                    self.trim_user_tab_pool();
                }
                let mut out = String::new();
                let mut ok_count = 0usize;
                for (i, r) in results.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str("\n---\n");
                    }
                    match r {
                        Ok(txt) => {
                            ok_count += 1;
                            out.push_str(txt.trim_end());
                        }
                        Err(e) => {
                            let _ = write!(out, "error opening {}: {e}", urls[i]);
                        }
                    }
                }
                if ok_count == 0 {
                    return Err(out);
                }
                Ok(ToolOutput::text(out))
            }
            "launch" | "isolate" => {
                if action == "isolate"
                    && arg_str(args, "app").is_none()
                    && let Some(tid) = arg_str(args, "target_id")
                {
                    let mode = match arg_str(args, "isolate") {
                        Some(m) => Isolate::from_name(m).ok_or_else(|| format!("isolate is desktop or child, not '{m}'"))?,
                        None => Isolate::Child,
                    };
                    return self.promote_target_tool(sess.id, tid, mode);
                }
                let app = arg_str(args, "app").ok_or_else(|| format!("{action} needs app"))?;
                let launch_args = arg_str(args, "args").unwrap_or("");
                let kind = self.launch_kind(action, args, app)?;
                let d = self.driver(kind)?;
                let info = d.launch(app, launch_args)?;
                let out = self.opened_launched(sess.id, info, d, Some((app.to_string(), launch_args.to_string())))?;
                Ok(out)
            }
            "close" => {
                let ids = arg_str_list(args, "target_ids", "target_id", "close")?;
                if ids.len() == 1 {
                    let id = &ids[0];
                    let (info, d) = self.resolve(id)?;
                    self.lease(sess.id, id)?;
                    let lock = self.op_lock(id);
                    let _g = lock.lock().unwrap();
                    d.close(&info.handle)?;
                    self.forget(id);
                    return Ok(ToolOutput::text(format!("closed {id}")));
                }
                let results: Vec<(String, Result<(), String>)> = std::thread::scope(|s| {
                    let handles: Vec<_> = ids
                        .iter()
                        .map(|id| {
                            s.spawn(move || {
                                let res = (|| -> Result<(), String> {
                                    let (info, d) = self.resolve(id)?;
                                    self.lease(sess.id, id)?;
                                    let lock = self.op_lock(id);
                                    let _g = lock.lock().unwrap();
                                    d.close(&info.handle)?;
                                    self.forget(id);
                                    Ok(())
                                })();
                                (id.clone(), res)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().unwrap_or_else(|_| ("?".into(), Err("close worker panicked".into()))))
                        .collect()
                });
                let mut closed = Vec::new();
                let mut errs = Vec::new();
                for (id, r) in results {
                    match r {
                        Ok(()) => closed.push(id),
                        Err(e) => errs.push(format!("{id}: {e}")),
                    }
                }
                if closed.is_empty() {
                    return Err(errs.join("; "));
                }
                let mut text = format!("closed {}", closed.join(", "));
                if !errs.is_empty() {
                    let _ = write!(text, "\nerrors: {}", errs.join("; "));
                }
                Ok(ToolOutput::text(text))
            }
            "resize" => {
                let id = arg_str(args, "target_id").ok_or("resize needs target_id")?;
                let raw = arg_str(args, "size").ok_or("resize needs size (e.g. \"1280x800\", \"390x844 mobile\", or \"reset\")")?;
                let spec = parse_resize_spec(raw)?;
                let (info, d) = self.resolve(id)?;
                self.lease(sess.id, id)?;
                let lock = self.op_lock(id);
                let _g = lock.lock().unwrap();
                d.resize(&info.handle, &spec)?;
                crate::vision::forget(id);
                let desc = match spec {
                    ResizeSpec::Reset => format!("reset viewport of {id}"),
                    ResizeSpec::Size { width, height, dpr, mobile } => {
                        format!("resized {id} to {width}x{height}{}{}", if mobile { " mobile" } else { "" }, if (dpr - 1.0).abs() > 0.01 { format!(" @{dpr}x") } else { String::new() })
                    }
                };
                Ok(ToolOutput::text(desc))
            }
            "vfocus" => {
                let id = arg_str(args, "target_id").ok_or("vfocus needs target_id")?;
                let (info, d) = self.resolve(id)?;
                if info.kind != Kind::Window {
                    return Err(format!("vfocus applies only to Session 1 desktop windows (w*), not {id}"));
                }
                self.lease(sess.id, id)?;
                let lock = self.op_lock(id);
                let _g = lock.lock().unwrap();
                d.attach_vfocus(&info.handle, &self.cfg.games)?;
                Ok(ToolOutput::text(format!("vfocus attached to {id} ({})", info.app)))
            }
            "vfocus_detach" => {
                let id = arg_str(args, "target_id").ok_or("vfocus_detach needs target_id")?;
                let (info, d) = self.resolve(id)?;
                self.lease(sess.id, id)?;
                let lock = self.op_lock(id);
                let _g = lock.lock().unwrap();
                d.detach_vfocus(&info.handle)?;
                Ok(ToolOutput::text(format!("vfocus detached from {id}")))
            }
            other => Err(format!("unknown target action '{other}'")),
        }
    }

    /// Open the start target of a skill and return its id.
    pub fn open_for_skill(&self, session: u64, start: &crate::skill::Start) -> Result<String, String> {
        let kind = start.target_kind()?;
        if kind == Kind::Window
            && let Some(why) = (self.foreground_blocker)(&self.cfg.games)
        {
            return Err(format!("refused to launch on your desktop while {why}; re-record the skill on an isolated target"));
        }
        let d = self.driver(kind)?;
        let info = match kind {
            Kind::Tab | Kind::User => d.open_url(&start.open)?,
            Kind::Window | Kind::Session(_) => d.launch(&start.open, "")?,
            Kind::AppCdp => return Err("skills cannot reopen an external CDP app; attach it first with target attach_cdp".into()),
        };
        app_wait(|| d.settle(&info.handle, Duration::from_millis(SETTLE_MS)));
        let id = self.register_opened(info);
        self.lease(session, &id)?;
        Ok(id)
    }

    /// A new target is ready: register it and return its first element list right away.
    fn opened_launched(
        &self,
        session: u64,
        info: TargetInfo,
        d: Arc<dyn Driver>,
        launch: Option<(String, String)>,
    ) -> Result<ToolOutput, String> {
        let out = self.opened_with_read(session, info.clone(), d, false)?;
        if let Some((app, args)) = launch {
            let mut reg = self.reg.lock().unwrap();
            if let Some(id) = reg.by_handle.get(&(info.kind, info.handle)).cloned() {
                reg.launch_meta.insert(id, (app, args));
            }
        }
        Ok(out)
    }

    /// Re-launch an existing target in `mode` (e.g. promoting `desktop` -> `child` for real input),
    /// keeping the same `target_id`. Closes the previous instance only if cua-mcp opened it.
    fn promote_in_place(&self, id: &str, mode: Isolate) -> Result<(TargetInfo, Arc<dyn Driver>), String> {
        let (old_info, old_drv) = self.resolve(id)?;
        if old_info.kind == Kind::Session(mode) {
            return Ok((old_info, old_drv));
        }
        let (app, launch_args, was_opened) = {
            let reg = self.reg.lock().unwrap();
            let opened = reg.opened.contains(id);
            let meta = reg
                .launch_meta
                .get(id)
                .cloned()
                .unwrap_or_else(|| (old_info.app.clone(), String::new()));
            (meta.0, meta.1, opened)
        };
        if app.is_empty() || matches!(old_info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
            return Err(format!("cannot promote {id} to isolate: {}", mode.name()));
        }
        let new_drv = self.driver(Kind::Session(mode))?;
        let new_info = new_drv.launch(&app, &launch_args)?;
        app_wait(|| new_drv.settle(&new_info.handle, Duration::from_millis(SETTLE_MS)));
        if was_opened {
            let _ = old_drv.close(&old_info.handle);
        }
        old_drv.forget(&old_info.handle);
        {
            let mut reg = self.reg.lock().unwrap();
            reg.replace(id, new_info.clone());
            reg.opened.insert(id.to_string());
            reg.launch_meta.insert(id.to_string(), (app, launch_args));
            reg.mutated.remove(id);
        }
        self.views.lock().unwrap().remove(id);
        crate::vision::forget(id);
        Ok((new_info, new_drv))
    }

    fn promote_target_tool(&self, session: u64, id: &str, mode: Isolate) -> Result<ToolOutput, String> {
        self.lease(session, id)?;
        let lock = self.op_lock(id);
        let _g = lock.lock().unwrap();
        let (info, d) = self.promote_in_place(id, mode)?;
        let (rev, snap) = self.snap(id, &info, d.as_ref(), false)?;
        let mut out = ToolOutput::text(self.render_for(session, id, rev, &snap, true));
        out.push_line(&format!("note: promoted {id} to isolate: {}", mode.name()));
        Ok(out)
    }

    /// True when an error from a hidden-desktop (`Isolate::Desktop`) target means the action needs
    /// real keyboard/mouse/clipboard in the child session.
    fn is_desktop_capability_refusal(err: &str) -> bool {
        err.contains("needs a real keyboard state")
            || err.contains("needs the real pointer")
            || err.contains("has no background action")
            || err.contains("takes no background input")
            || err.contains("clipboard is blocked on WinSta0")
    }

    fn can_auto_promote_to_child(&self, id: &str, kind: Kind) -> bool {
        if kind != Kind::Session(Isolate::Desktop) {
            return false;
        }
        if !self.drivers.isolate.as_ref().is_some_and(|i| (i.child_enabled)()) {
            return false;
        }
        let reg = self.reg.lock().unwrap();
        reg.opened.contains(id) && reg.launch_meta.contains_key(id) && !reg.mutated.contains(id)
    }

    fn render_opened_locked(&self, session: u64, id: &str, info: &TargetInfo, d: &dyn Driver, read: bool) -> Result<ToolOutput, String> {
        app_wait(|| d.settle(&info.handle, Duration::from_millis(SETTLE_MS)));
        let (rev, snap) = self.snap(id, info, d, false)?;
        let mut out = if read {
            let raw = d.text(&info.handle).unwrap_or_default();
            let body = compact_read_text(&raw, 2_200);
            let mut s = format!(
                "{id} rev {rev} \"{}\" {} ({} elements)\n{body}",
                model::clip(&snap.title, 80).replace('"', "'"),
                snap.location,
                snap.elements.len()
            );
            if body.is_empty() {
                s.push_str("(no visible text)");
            }
            ToolOutput::text(s)
        } else {
            ToolOutput::text(self.render_for(session, id, rev, &snap, true))
        };
        if let Some(n) = d.take_note(&info.handle) {
            out.push_line(&format!("note: {n}"));
        }
        Ok(out)
    }

    fn opened_with_read(&self, session: u64, info: TargetInfo, d: Arc<dyn Driver>, read: bool) -> Result<ToolOutput, String> {
        let id = self.register_opened_by(info.clone(), session);
        let lock = self.op_lock(&id);
        let _g = lock.lock().unwrap();
        self.render_opened_locked(session, &id, &info, d.as_ref(), read)
    }

    /// Open `url`, or on `Kind::User` reuse an idle/reusable agent-opened tab via `Navigate` to avoid
    /// tab pile-up in the user's Chrome. Never touches tabs opened by the user themselves.
    fn open_or_reuse_url(
        &self,
        session: u64,
        kind: Kind,
        url: &str,
        read: bool,
        d: Arc<dyn Driver>,
        trim_now: bool,
    ) -> Result<ToolOutput, String> {
        let group = (kind == Kind::User).then(|| Self::session_group(session));
        if kind == Kind::User {
            self.reap_idle_user_tabs();
            while let Some((id, info)) = self.claim_reusable_user_tab(session, url) {
                let lock = self.op_lock(&id);
                let g = lock.lock().unwrap();
                if !d.alive(&info.handle) {
                    drop(g);
                    self.forget(&id);
                    continue;
                }
                if let Some(ref grp) = group {
                    d.assign_tab_group(&info.handle, grp, true);
                }
                if let Err(e) = d.perform(&info.handle, &DAction::Navigate { url: url.to_string() }) {
                    if !d.alive(&info.handle) {
                        drop(g);
                        self.forget(&id);
                        continue;
                    }
                    drop(g);
                    if read {
                        self.reg.lock().unwrap().reusable.insert(id.clone());
                    }
                    return Err(e);
                }
                let out = self.render_opened_locked(session, &id, &info, d.as_ref(), read);
                drop(g);
                if read {
                    self.reg.lock().unwrap().reusable.insert(id);
                    if trim_now {
                        self.trim_user_tab_pool();
                    }
                }
                return out;
            }
        }
        let info = d.open_url_in_group(url, group.as_deref())?;
        let id = self.register_opened_by(info.clone(), session);
        let _ = self.lease(session, &id);
        let lock = self.op_lock(&id);
        let g = lock.lock().unwrap();
        let out = self.render_opened_locked(session, &id, &info, d.as_ref(), read);
        drop(g);
        if kind == Kind::User && read {
            self.reg.lock().unwrap().reusable.insert(id);
            if trim_now {
                self.trim_user_tab_pool();
            }
        }
        out
    }

    fn target_list(&self, filter: Option<&str>) -> Result<ToolOutput, String> {
        self.reap_idle_user_tabs();
        let mut found: Vec<TargetInfo> = Vec::new();
        let mut notes = Vec::new();
        if let Some(w) = self.web(false)? {
            match w.list(filter) {
                Ok(v) => found.extend(v),
                Err(e) => notes.push(format!("browser: {e}")),
            }
        } else {
            notes.push("no agent browser yet (target open_url starts it)".to_string());
        }
        if let Some(d) = &self.drivers.desktop {
            match d.list(filter) {
                Ok(v) => found.extend(v),
                Err(e) => notes.push(format!("desktop: {e}")),
            }
        }
        for mode in Isolate::ALL {
            if let Some(s) = self.running(Kind::Session(mode)) {
                match s.list(filter) {
                    Ok(v) => found.extend(v),
                    Err(e) => notes.push(format!("isolated ({}): {e}", mode.name())),
                }
            }
        }
        match self.user_driver(false)? {
            Some(u) => match u.list(filter) {
                Ok(v) => found.extend(v),
                Err(e) => notes.push(format!("your browser: {e}")),
            },
            None if self.drivers.user.is_some() && self.cfg.user_chrome_dir.is_none() && crate::web::bridge::connected() => {
                notes.push("your browser MV3 bridge is connected (zero Allow dialogs): target action=user lists its tabs".to_string())
            }
            None if self.drivers.user.is_some() && crate::web::chrome::user_endpoint(&self.cfg).is_ok() => {
                notes.push("your browser allows remote debugging: target action=user connects to its tabs".to_string())
            }
            None => {}
        }
        if self.app_cdp.has_attached() {
            match self.app_cdp.list(filter) {
                Ok(v) => found.extend(v),
                Err(e) => notes.push(format!("app cdp: {e}")),
            }
        }
        let mut out = String::new();
        let stale: Vec<String> = {
            let mut reg = self.reg.lock().unwrap();
            let live: Vec<(Kind, String)> = found.iter().map(|i| (i.kind, i.handle.clone())).collect();
            let stale = if filter.is_none() {
                reg.entries
                    .iter()
                    .filter(|(_, i)| !live.contains(&(i.kind, i.handle.clone())) && self.running(i.kind).is_some())
                    .map(|(id, _)| id.clone())
                    .collect()
            } else {
                Vec::new()
            };
            for info in found {
                let id = reg.id_for(info.clone());
                let _ = writeln!(
                    out,
                    "{id} {} \"{}\" {}",
                    info.kind.label(),
                    model::clip(&info.title, 70).replace('"', "'"),
                    model::clip(&info.app, 80)
                );
            }
            stale
        };
        for id in stale {
            self.forget(&id);
        }
        if out.is_empty() {
            out.push_str("(no targets)\n");
        }
        for n in notes {
            let _ = writeln!(out, "({n})");
        }
        Ok(ToolOutput::text(out))
    }

    // ---------- observe ----------

    fn tool_observe(&self, session: u64, args: &Value) -> Result<ToolOutput, String> {
        let id = arg_str(args, "target_id").ok_or("observe needs target_id")?;
        let (info, d) = self.resolve(id)?;
        self.touch_target(Some(session), id, true);
        let lock = self.op_lock(id);
        let _g = lock.lock().unwrap();
        let mode = arg_str(args, "mode").unwrap_or("auto");
        if mode == "text" {
            let t = d.text(&info.handle)?;
            let clipped = model::clip(&t, TEXT_MAX);
            let more = if t.chars().count() > TEXT_MAX { "\n(text clipped)" } else { "" };
            return Ok(ToolOutput::text(format!("{id} text:\n{clipped}{more}")));
        }
        if mode == "console" {
            return match d.console(&info.handle, id)? {
                Some(log) => Ok(ToolOutput::text(log)),
                None => Ok(ToolOutput::text(format!("{id} console: (only supported on browser tabs)"))),
            };
        }
        if mode == "layout" {
            if let Some(report) = d.layout(&info.handle, id)? {
                return Ok(ToolOutput::text(report));
            }
            let (rev, snap) = self.snap(id, &info, d.as_ref(), false)?;
            return Ok(ToolOutput::text(model::layout_audit(id, rev, &snap)));
        }
        let (rev, snap) = self.snap(id, &info, d.as_ref(), mode == "all")?;
        if let Some(find) = arg_str(args, "find") {
            let needle = find.to_lowercase();
            let mut out = format!("{id} rev {rev} find \"{find}\":\n");
            let mut n = 0;
            for e in &snap.elements {
                let hit = e.name.to_lowercase().contains(&needle)
                    || e.value.as_deref().is_some_and(|v| v.to_lowercase().contains(&needle));
                if hit {
                    model::format_element(e, &mut out);
                    out.push('\n');
                    n += 1;
                }
            }
            if n == 0 {
                out.push_str("(no match among visible elements; try mode=all)\n");
            }
            return Ok(ToolOutput::text(out));
        }
        let mut rendered = self.render_for(session, id, rev, &snap, mode == "full" || mode == "all");
        let errs = self.take_errors_for(session, id, d.as_ref(), &info.handle);
        if !errs.is_empty() {
            let _ = writeln!(rendered, "errors: {}", errs.join(" | "));
        }
        let dls = self.take_downloads_for(session, info.kind, d.as_ref());
        if !dls.is_empty() {
            let _ = writeln!(rendered, "downloads: {}", dls.join(" | "));
        }
        let mut content = Vec::new();
        if matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp)
            && let Some((summary, data, mime)) = self.captcha_crop(&info, d.as_ref(), &snap)
        {
            let _ = writeln!(rendered, "{summary}");
            content.push(Content::Text(rendered));
            content.push(Content::Image { data, mime });
            return Ok(ToolOutput { content, is_error: false });
        }
        Ok(ToolOutput::text(rendered))
    }

    /// When a CAPTCHA image challenge is visible (either DOM tile grid `tile ...` or canvas-based
    /// challenge iframe such as modern hCaptcha), capture a tight JPEG crop (with Set-of-Mark `[id]`
    /// badges on tiles when present) so the model solves it in one turn without calling `vision`.
    fn captcha_crop(&self, info: &TargetInfo, d: &dyn Driver, snap: &Snapshot) -> Option<(String, String, String)> {
        let tiles: Vec<&model::Element> = snap
            .elements
            .iter()
            .filter(|e| e.role == model::Role::Button && e.name.starts_with("tile "))
            .collect();
        let iframe_region = d.captcha_challenge_region(&info.handle);
        if tiles.len() < 4 && iframe_region.is_none() {
            return None;
        }
        let region = iframe_region.unwrap_or_else(|| {
            let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::INFINITY, f64::INFINITY, 0.0f64, 0.0f64);
            for t in &tiles {
                min_x = min_x.min(t.rect.x);
                min_y = min_y.min(t.rect.y);
                max_x = max_x.max(t.rect.x + t.rect.w);
                max_y = max_y.max(t.rect.y + t.rect.h);
            }
            let x = (min_x - 20.0).max(0.0) as u32;
            let y = (min_y - 160.0).max(0.0) as u32;
            let x2 = (max_x + 20.0).ceil().max(1.0) as u32;
            let y2 = (max_y + 90.0).ceil().max(1.0) as u32;
            crate::vision::Region { x, y, w: x2.saturating_sub(x).max(1), h: y2.saturating_sub(y).max(1) }
        });
        let cap_t0 = Instant::now();
        let (frame, ox, oy) = d.capture_region(&info.handle, region).ok()?;
        let cap_ms = cap_t0.elapsed().as_millis();
        let local_region = crate::vision::Region {
            x: region.x.saturating_sub(ox),
            y: region.y.saturating_sub(oy),
            w: region.w.min(frame.width.saturating_sub(region.x.saturating_sub(ox))).max(1),
            h: region.h.min(frame.height.saturating_sub(region.y.saturating_sub(oy))).max(1),
        };
        let boxes: Vec<(u32, model::Rect, bool)> = tiles
            .iter()
            .map(|t| {
                (
                    t.id,
                    model::Rect { x: t.rect.x - ox as f64, y: t.rect.y - oy as f64, w: t.rect.w, h: t.rect.h },
                    t.flags.has(model::Flags::SELECTED),
                )
            })
            .collect();
        let (b64, mime, w, h) = crate::vision::captcha_crop_b64(&frame, local_region, &boxes).ok()?;
        crate::log!(
            "captcha crop {}: {}x{} {} ~{}B tiles={} cap={}ms",
            info.handle,
            w,
            h,
            mime,
            (b64.len() / 4) * 3,
            tiles.len(),
            cap_ms
        );
        let verify = snap.elements.iter().find(|e| {
            e.role == model::Role::Button && {
                let n = e.name.to_lowercase();
                n.contains("verify")
                    || n.contains("подтверд")
                    || n.contains("провер")
                    || n.contains("skip")
                    || n.contains("пропуст")
                    || n == "next"
                    || n == "далее"
            }
        });
        let verify_part = verify.map_or_else(String::new, |v| format!(" | submit: [{}] \"{}\"", v.id, v.name));
        let summary = if tiles.len() >= 4 {
            let tile_list: String = tiles
                .iter()
                .map(|t| format!("[{}] {}", t.id, t.name))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "captcha grid ({w}x{h}, ids stamped on tiles — click matching tile ids + submit in ONE act call, no vision/observe needed): {tile_list}{verify_part}"
            )
        } else {
            let tx = ox + local_region.x;
            let ty = oy + local_region.y;
            let map_note = if w == local_region.w && h == local_region.h {
                format!("Image pixel (px,py) = target ({tx} + px, {ty} + py)")
            } else {
                format!(
                    "Image pixel (px,py) = target ({tx} + px*{}/{w}, {ty} + py*{}/{h})",
                    local_region.w, local_region.h
                )
            };
            format!("captcha challenge ({w}x{h} — click target pixels + submit in ONE act call, no vision needed; {map_note}){verify_part}")
        };
        Some((summary, b64, mime.to_string()))
    }

    // ---------- act ----------

    #[cfg(test)]
    fn tool_act(&self, session: u64, args: &Value) -> Result<ToolOutput, String> {
        self.tool_act_sess(session, None, args)
    }

    fn tool_act_sess(&self, session: u64, elicit: Option<&Session>, args: &Value) -> Result<ToolOutput, String> {
        let id = arg_str(args, "target_id").ok_or("act needs target_id")?;
        let steps = steps::parse_steps(args.get("steps").unwrap_or(&Value::Null))?;
        let rev = args.get("rev").and_then(Value::as_u64);
        let out = self.run_steps(session, elicit, id, rev, &steps, true)?;
        let mut content = vec![Content::Text(out.text)];
        for (data, mime) in out.images {
            content.push(Content::Image { data, mime });
        }
        Ok(ToolOutput { content, is_error: out.failed.is_some() })
    }

    /// Execute steps on a target. Shared by `act` and skill replay.
    pub fn run_steps(&self, session: u64, elicit: Option<&Session>, id: &str, rev: Option<u64>, steps: &[Step], record: bool) -> Result<RunOutcome, String> {
        let (mut info, mut d) = self.resolve(id)?;
        let lock = self.op_lock(id);
        let _g = lock.lock().unwrap();
        self.lease(session, id)?;
        let (now_rev, now) = self.snap(id, &info, d.as_ref(), false)?;
        if let Some(r) = rev.filter(|r| *r != now_rev) {
            self.check_stale(id, r, now_rev, &now, steps)?;
        }
        let mut done = 0usize;
        let mut failed: Option<String> = None;
        let mut notes: Vec<String> = Vec::new();
        let mut captured: Vec<(String, String)> = Vec::new();
        let mut images: Vec<(String, String)> = Vec::new();
        let mut held_keys: Vec<Chord> = Vec::new();
        let mut had_captcha_action = false;
        let recording = record && self.skills.is_recording(session);
        // Tag active user Chrome tab with this session's group so target="_blank" child popups
        // spawned by this act batch land directly in `cua #<session>` (never moving user-owned tabs).
        if info.kind == Kind::User {
            d.assign_tab_group(&info.handle, &Self::session_group(session), false);
        }
        // Pages report what text appeared (a confirmation, an error) along with the element changes.
        let web = matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp);
        let text_before = if web { d.text(&info.handle).ok() } else { None };
        for (i, step) in steps.iter().enumerate() {
            let attempt = |cur_info: &TargetInfo, cur_d: &dyn Driver| {
                let resolved = match step.name_ref() {
                    Some(name) => self
                        .resolve_name(id, cur_info, cur_d, name, Duration::from_millis(step.timeout_ms.unwrap_or(NAME_WAIT_MS)))
                        .map(|e| step.with_id(e)),
                    None => Ok(step.clone()),
                }
                .and_then(|s| match s.to_name_ref() {
                    Some(name) => self
                        .resolve_name(id, cur_info, cur_d, name, Duration::from_millis(s.timeout_ms.unwrap_or(NAME_WAIT_MS)))
                        .map(|e| s.with_to_id(e)),
                    None => Ok(s),
                });
                resolved.and_then(|s| {
                    let locs: HashMap<u32, String> = if recording {
                        s.all_ids().into_iter().filter_map(|e| self.locator_of(id, e).map(|l| (e, l))).collect()
                    } else {
                        HashMap::new()
                    };
                    self.run_step(elicit, id, cur_info, cur_d, &s).map(|res| (res, s, locs))
                })
            };
            let mut outcome = attempt(&info, d.as_ref());
            // Auto-promote a freshly launched hidden-desktop target (0 prior mutations) to child
            // session if the very first mutating action needs real keyboard/pointer/clipboard.
            if let Err(ref e) = outcome
                && Self::is_desktop_capability_refusal(e)
                && self.can_auto_promote_to_child(id, info.kind)
                && let Ok((new_info, new_drv)) = self.promote_in_place(id, Isolate::Child)
            {
                info = new_info;
                d = new_drv;
                let _ = self.snap(id, &info, d.as_ref(), false);
                notes.push(format!("auto-promoted {id} to child session for real input"));
                outcome = attempt(&info, d.as_ref());
            }
            // The page rendered the element again between finding it and acting (nothing was done):
            // a fresh look finds it again, by name, or for an id as the same role and name.
            if matches!(&outcome, Err(e) if e.contains("element is gone")) && self.snap(id, &info, d.as_ref(), false).is_ok() {
                outcome = attempt(&info, d.as_ref());
            }
            match outcome {
                Ok((res, step, locs)) => {
                    done += 1;
                    match &step.action {
                        Action::KeyDown { chord } if !held_keys.iter().any(|k| k.key.eq_ignore_ascii_case(&chord.key)) => {
                            held_keys.push(chord.clone());
                        }
                        Action::KeyUp { chord } => {
                            held_keys.retain(|k| !k.key.eq_ignore_ascii_case(&chord.key));
                        }
                        _ => {}
                    }
                    if !matches!(step.action, Action::WaitFor { .. } | Action::Assert { .. } | Action::Read { .. }) {
                        self.reg.lock().unwrap().mutated.insert(id.to_string());
                    }
                    if res.captcha_action {
                        had_captcha_action = true;
                    }
                    if let Some(c) = res.captured {
                        captured.push(c);
                    }
                    if let Some(n) = res.note {
                        notes.push(format!("step {}: {n}", i + 1));
                    }
                    if recording {
                        self.skills.record_step(session, id, &info, &step, &|e| locs.get(&e).cloned());
                    }
                }
                Err(e) => {
                    let e = self.map_keys(id, e);
                    failed = Some(format!("step {}/{} {} failed: {e}", i + 1, steps.len(), step.op.name()));
                    break;
                }
            }
        }
        // Release any keys left held by `key_down` so neither error nor batch exit leaves sticky keys.
        for chord in held_keys.iter().rev() {
            let _ = d.perform(&info.handle, &DAction::KeyUp { chord: chord.clone() });
        }
        // An expect can be met while the page is still loading; let it finish before the final look.
        if failed.is_none() && steps.last().is_some_and(|s| s.expect.is_some() || matches!(s.action, Action::WaitFor { .. })) {
            app_wait(|| d.settle(&info.handle, Duration::from_millis(SETTLE_MS)));
        }
        if failed.is_none() {
            if web && had_captcha_action {
                app_wait(|| d.settle_captcha(&info.handle, Duration::from_millis(3500)));
            }
            self.await_transition(id, &info, d.as_ref(), &now);
            if web && d.has_file_chooser(&info.handle) {
                notes.push("note: file chooser opened (intercepted, no OS dialog) — send op=\"type\" without id/name with the absolute local file path to upload".into());
            }
        }
        let (rev2, snap2) = self.snap(id, &info, d.as_ref(), false)?;
        let mut text = String::new();
        match &failed {
            None => {
                let _ = writeln!(text, "done {done}/{}", steps.len());
            }
            Some(f) => {
                let _ = writeln!(text, "{f}");
            }
        }
        for n in &notes {
            let _ = writeln!(text, "{n}");
        }
        let has_reads = steps.iter().any(|s| matches!(s.action, Action::Read { .. }));
        if has_reads && failed.is_none() {
            self.baselines.lock().unwrap().insert((session, id.to_string()), rev2);
            let _ = writeln!(
                text,
                "{id} rev {rev2} \"{}\" {} ({} elements)",
                model::clip(&snap2.title, 80).replace('"', "'"),
                model::clip(&snap2.location, 100),
                snap2.elements.len()
            );
        } else {
            text.push_str(&self.render_for(session, id, rev2, &snap2, false));
            if let (Some(b), Ok(a)) = (text_before, if web { d.text(&info.handle) } else { Err(String::new()) })
                && let Some(t) = new_text(&b, &a, &snap2)
            {
                let _ = writeln!(text, "new text: {t}");
            }
        }
        let errs = self.take_errors_for(session, id, d.as_ref(), &info.handle);
        if !errs.is_empty() {
            let _ = writeln!(text, "errors: {}", errs.join(" | "));
        }
        let dls = self.take_downloads_for(session, info.kind, d.as_ref());
        if !dls.is_empty() {
            let _ = writeln!(text, "downloads: {}", dls.join(" | "));
        }
        if web {
            if let Some((summary, b64, mime)) = self.captcha_crop(&info, d.as_ref(), &snap2) {
                let _ = writeln!(text, "{summary}");
                images.push((b64, mime));
            } else if had_captcha_action && failed.is_none() {
                let passed = snap2.elements.iter().any(|e| {
                    e.flags.has(model::Flags::CHECKED)
                        && (e.name.to_lowercase().contains("robot")
                            || e.name.to_lowercase().contains("робот")
                            || e.name.to_lowercase().contains("human")
                            || e.name.to_lowercase().contains("человек"))
                });
                if passed {
                    let _ = writeln!(text, "captcha: passed");
                }
            }
        }
        Ok(RunOutcome { text, failed, done, rev: rev2, captured, images })
    }

    /// After a click that emptied the page, wait (bounded) for the next view instead of returning
    /// the "Loading…" state.
    fn await_transition(&self, id: &str, info: &TargetInfo, d: &dyn Driver, before: &Snapshot) {
        let Ok((_, after)) = self.snap(id, info, d, false) else { return };
        if !looks_like_transition(before, &after) {
            return;
        }
        let Ok(fp) = d.fingerprint(&info.handle) else { return };
        if app_wait(|| d.wait(&info.handle, &DCond::Changed(fp), Duration::from_millis(TRANSITION_MS))).unwrap_or(false) {
            app_wait(|| d.settle(&info.handle, Duration::from_millis(SETTLE_MS)));
        }
    }

    fn check_stale(&self, id: &str, rev: u64, now_rev: u64, now: &Snapshot, steps: &[Step]) -> Result<(), String> {
        let old = self
            .view_get(id, rev)
            .ok_or_else(|| format!("rev {rev} of {id} is too old; observe again"))?;
        let same_url = old.location == now.location;
        for s in steps {
            for eid in s.ids() {
                let same = match (old.get(eid), now.get(eid)) {
                    (Some(o), Some(n)) => {
                        let role_ok = o.role == n.role;
                        let not_newly_disabled = o.flags.has(model::Flags::DISABLED) || !n.flags.has(model::Flags::DISABLED);
                        let (ocx, ocy) = o.rect.center();
                        let (ncx, ncy) = n.rect.center();
                        let near_same_slot = (ocx - ncx).abs() <= 160.0 && (ocy - ncy).abs() <= 80.0;
                        let name_ok = o.name == n.name || (same_url && near_same_slot);
                        if role_ok && not_newly_disabled && name_ok && o.name != n.name {
                            crate::log!(
                                "stale-tolerate {id} [{eid}] rev {rev}->{now_rev}: \"{}\" -> \"{}\"",
                                model::clip(&o.name, 40),
                                model::clip(&n.name, 40)
                            );
                        }
                        role_ok && not_newly_disabled && name_ok
                    }
                    _ => false,
                };
                if !same {
                    crate::log!("stale-reject {id} [{eid}] rev {rev}->{now_rev} same_url={same_url}");
                    let d = model::diff(&old, now);
                    return Err(stale_msg(id, rev, now_rev, eid, &d, now));
                }
            }
            if s.uses_pixels() && !old.layout_same(now) {
                return Err(format!("layout of {id} changed since rev {rev}; take vision or observe again before clicking pixels"));
            }
        }
        Ok(())
    }

    /// Find the one element whose name (or value) matches, on a fresh snapshot; an element not
    /// there yet (the app is still rendering) is waited for until `timeout`.
    fn resolve_name(&self, id: &str, info: &TargetInfo, d: &dyn Driver, name: &str, timeout: Duration) -> Result<u32, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let (_, snap) = self.snap(id, info, d, false)?;
            if let Some(found) = named(&snap, name)? {
                return Ok(found);
            }
            if Instant::now() >= deadline {
                return Err(format!("no visible element named \"{name}\"; observe to see the current ones"));
            }
            app_wait(|| std::thread::sleep(NAME_POLL));
        }
    }

    fn resolve_point(&self, id: &str, p: &Point) -> Result<Pointer, String> {
        Ok(match p {
            Point::Element(e) => Pointer::Key(self.key_of(id, *e)?),
            Point::Named(n) => return Err(format!("element \"{n}\" was not resolved")),
            Point::Pixel(x, y) => Pointer::Pixel(*x, *y),
        })
    }

    fn resolve_ref(&self, id: &str, r: &ElemRef) -> Result<String, String> {
        match r {
            ElemRef::Id(e) => self.key_of(id, *e),
            ElemRef::Name(n) => Err(format!("element \"{n}\" was not resolved")),
        }
    }

    fn resolve_cond(&self, id: &str, e: &Expect, d: &dyn Driver, handle: &str) -> Result<DCond, String> {
        Ok(match e {
            Expect::Text(t) => DCond::Text(t.clone()),
            Expect::NoText(t) => DCond::NoText(t.clone()),
            Expect::Url(t) => DCond::Url(t.clone()),
            Expect::Title(t) => DCond::Title(t.clone()),
            Expect::Exists(n) => DCond::Exists(self.key_of(id, *n)?),
            Expect::Gone(n) => DCond::Gone(self.key_of(id, *n)?),
            Expect::Value(n, v) => DCond::Value(self.key_of(id, *n)?, v.clone()),
            Expect::Changed => DCond::Changed(d.fingerprint(handle)?),
            Expect::PixelChanged(_) => return Err("pixel_changed is handled at the frame level".into()),
        })
    }

    fn wait_pixel_changed(d: &dyn Driver, handle: &str, region: Option<crate::vision::Region>, base: u64, timeout: Duration) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let f = d.capture(handle)?;
            if crate::vision::region_hash(&f, region) != base {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(60).min(deadline - now));
        }
    }

    fn run_step(
        &self,
        elicit: Option<&Session>,
        id: &str,
        info: &TargetInfo,
        d: &dyn Driver,
        step: &Step,
    ) -> Result<StepResult, String> {
        let h = info.handle.as_str();
        let mut step_note: Option<String> = None;
        let action = match &step.action {
            Action::WaitFor { cond: Expect::PixelChanged(region) } => {
                let base = crate::vision::region_hash(&d.capture(h)?, *region);
                let t = step.timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
                return if app_wait(|| Self::wait_pixel_changed(d, h, *region, base, Duration::from_millis(t)))? {
                    Ok(StepResult::default())
                } else {
                    Err(format!("pixels did not change within {t}ms"))
                };
            }
            Action::WaitFor { cond } => {
                let c = self.resolve_cond(id, cond, d, h)?;
                let t = step.timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
                return if app_wait(|| d.wait(h, &c, Duration::from_millis(t)))? {
                    Ok(StepResult::default())
                } else {
                    Err(format!("not met within {t}ms"))
                };
            }
            Action::Assert { cond: Expect::PixelChanged(_) } => {
                return Err("assert does not support pixel_changed; use wait_for or step expect".into());
            }
            Action::Assert { cond } => {
                let c = self.resolve_cond(id, cond, d, h)?;
                let t = step.timeout_ms.unwrap_or(0);
                return if app_wait(|| d.wait(h, &c, Duration::from_millis(t)))? {
                    Ok(StepResult::default())
                } else {
                    Err("assertion is false".into())
                };
            }
            Action::Read { label } => {
                if let Some(e) = &step.expect {
                    let t = step.timeout_ms.unwrap_or(DEFAULT_EXPECT_MS);
                    match e {
                        Expect::PixelChanged(region) => {
                            let base = crate::vision::region_hash(&d.capture(h)?, *region);
                            if !app_wait(|| Self::wait_pixel_changed(d, h, *region, base, Duration::from_millis(t)))? {
                                return Err(format!("pixels did not change within {t}ms"));
                            }
                        }
                        other => {
                            let c = self.resolve_cond(id, other, d, h)?;
                            if !app_wait(|| d.wait(h, &c, Duration::from_millis(t)))? {
                                return Err(format!("expect not met within {t}ms"));
                            }
                        }
                    }
                }
                let raw = d.text(h)?;
                let body = compact_read_text(&raw, READ_STEP_MAX);
                let tag = label.as_deref().unwrap_or(info.title.as_str());
                let var = label.clone().unwrap_or_else(|| "last_read".into());
                return Ok(StepResult { note: Some(format!("read [{tag}]\n{body}")), captured: Some((var, body)), ..StepResult::default() });
            }
            Action::Clipboard { text: None, .. } => {
                let val = if matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
                    d.selection_text(h)?
                } else {
                    d.clipboard_get()?
                };
                let clipped = model::clip(&val, READ_STEP_MAX);
                return Ok(StepResult { note: Some(format!("clipboard: {clipped}")), captured: Some(("clipboard".into(), val)), ..StepResult::default() });
            }
            Action::Clipboard { text: Some(t), paste } => {
                if matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
                    if *paste {
                        DAction::Type { into: None, text: t.clone(), keystrokes: false }
                    } else {
                        return Err("browser tabs insert text directly with op=\"type\" (or clipboard with key=\"paste\") without touching your desktop clipboard".into());
                    }
                } else {
                    d.clipboard_set(t)?;
                    if *paste {
                        DAction::Key { chord: Chord::parse("Ctrl+v")? }
                    } else {
                        return Ok(StepResult { note: Some(format!("clipboard set ({} chars)", t.chars().count())), ..StepResult::default() });
                    }
                }
            }
            Action::Click { at, button, count, mods } => {
                DAction::Click { at: self.resolve_point(id, at)?, button: *button, count: *count, mods: *mods }
            }
            Action::Hover { at } => DAction::Hover { at: self.resolve_point(id, at)? },
            Action::Drag { from, to, button, mods, duration_ms } => DAction::Drag {
                from: self.resolve_point(id, from)?,
                to: self.resolve_point(id, to)?,
                button: *button,
                mods: *mods,
                duration_ms: *duration_ms,
            },
            Action::MouseDown { at, button, mods } => {
                DAction::MouseDown { at: self.resolve_point(id, at)?, button: *button, mods: *mods }
            }
            Action::MouseUp { at, button, mods } => {
                DAction::MouseUp { at: self.resolve_point(id, at)?, button: *button, mods: *mods }
            }
            Action::Type { into, text, mode: TypeMode::PasteFile | TypeMode::DropFile, .. } => {
                if !matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
                    return Err("paste_file/drop_file works on browser tabs only".into());
                }
                let files = crate::web::parse_upload_paths(text)?;
                let into_key = into.as_ref().map(|r| self.resolve_ref(id, r)).transpose()?;
                DAction::InjectFile {
                    into: into_key,
                    files,
                    drop: matches!(&step.action, Action::Type { mode: TypeMode::DropFile, .. }),
                }
            }
            Action::Type { into, text, mode: TypeMode::GenPassword | TypeMode::SavedPassword, .. } => {
                if !matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
                    return Err("gen_password/saved_password works on browser tabs only".into());
                }
                let host = d.page_host(h).unwrap_or_default();
                if host.trim().is_empty() {
                    return Err("gen_password/saved_password requires a page with a host".into());
                }
                self.require_auth_grant(elicit, &host, AuthScope::Password)?;
                let into_key = into.as_ref().map(|r| self.resolve_ref(id, r)).transpose()?;
                let pw = if matches!(&step.action, Action::Type { mode: TypeMode::GenPassword, .. }) {
                    let login = (!text.trim().is_empty()).then_some(text.as_str());
                    let url = (!info.app.trim().is_empty()).then_some(info.app.as_str());
                    let (pw, path) = crate::passwords::generate_and_save(&self.data_dir, &host, url, login)?;
                    step_note = Some(format!("password generated and saved to {} for {host}", path.display()));
                    pw
                } else {
                    let pw = crate::passwords::load_saved(&self.data_dir, &host)?;
                    step_note = Some(format!("saved password filled for {host}"));
                    pw
                };
                DAction::Type { into: into_key, text: pw, keystrokes: false }
            }
            Action::Type { into, text, mode, .. } => DAction::Type {
                into: into.as_ref().map(|r| self.resolve_ref(id, r)).transpose()?,
                text: text.clone(),
                keystrokes: matches!(mode, TypeMode::Keys),
            },
            Action::Key { chords } => DAction::Key {
                chord: chords.first().cloned().ok_or("key op has no chords")?,
            },
            Action::KeyDown { chord } => DAction::KeyDown { chord: chord.clone() },
            Action::KeyUp { chord } => DAction::KeyUp { chord: chord.clone() },
            Action::ScrollTo { at } => DAction::ScrollTo { key: self.resolve_ref(id, at)? },
            Action::Wheel { at, dx, dy, mods } => DAction::Wheel {
                at: at.as_ref().map(|p| self.resolve_point(id, p)).transpose()?,
                dx: *dx,
                dy: *dy,
                mods: *mods,
            },
            Action::Select { at, option } => DAction::Select { key: self.resolve_ref(id, at)?, option: option.clone() },
            Action::Navigate { url } => DAction::Navigate { url: url.clone() },
        };
        // On the user's visible desktop, refuse actions that pop a native menu or risk focus while
        // a game or full-screen app is in front (unless vfocus handles input virtually).
        if info.kind == Kind::Window
            && !d.has_vfocus(h)
            && action_risks_focus(&action)
            && let Some(why) = (self.foreground_blocker)(&self.cfg.games)
        {
            return Err(format!("refused focus-risking action on your desktop while {why}; use an isolated target or vfocus instead"));
        }
        // Single-roundtrip classification for file uploads and password inputs (including `into: None`
        // activeElement), plus CAPTCHA confirmation.
        let mut captcha_action = false;
        if matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
            let host = d.page_host(h).unwrap_or_default();
            let mut upload_files: Option<Vec<String>> = None;
            let mut is_pw = false;
            match &action {
                DAction::InjectFile { files, .. } => upload_files = Some(files.clone()),
                DAction::Type { into, text, .. } => {
                    if d.has_file_chooser(h) {
                        upload_files = Some(crate::web::parse_upload_paths(text)?);
                    } else if into.is_some() || !self.password_already_allowed(elicit, &host) {
                        match d.input_kind(h, into.as_deref()) {
                            InputKind::File => upload_files = Some(crate::web::parse_upload_paths(text)?),
                            InputKind::Password => is_pw = true,
                            InputKind::Normal => {}
                        }
                    }
                }
                _ => {}
            }
            if let Some(files) = upload_files {
                let host_label = if host.trim().is_empty() { info.app.clone() } else { host.clone() };
                let host_key = host_label.trim().to_ascii_lowercase();
                let Some(sess) = elicit else {
                    return Err(format!("file upload blocked: no active session to confirm upload to {host_label}"));
                };
                let dirs: Vec<String> = files
                    .iter()
                    .map(|f| {
                        std::path::Path::new(f)
                            .parent()
                            .map(|p| p.to_string_lossy().to_ascii_lowercase())
                            .unwrap_or_default()
                    })
                    .collect();
                let now = Instant::now();
                let all_granted = {
                    let mut g = self.upload_grants.lock().unwrap();
                    g.retain(|_, exp| *exp > now);
                    !dirs.is_empty() && dirs.iter().all(|dir| g.get(&(sess.id, host_key.clone(), dir.clone())).is_some_and(|exp| *exp > now))
                };
                if !all_granted {
                    let msg = format!("Allow uploading {} to {host_label}?", files.join(", "));
                    match sess.elicit_confirm(&msg, Duration::from_secs(120)) {
                        Ok(true) => {
                            let ttl = self.cfg.auth_grant_secs;
                            if ttl > 0 {
                                let exp = Instant::now() + Duration::from_secs(ttl);
                                let mut g = self.upload_grants.lock().unwrap();
                                for dir in dirs {
                                    g.insert((sess.id, host_key.clone(), dir), exp);
                                }
                            }
                        }
                        Ok(false) => return Err(format!("the user declined uploading to {host_label}")),
                        Err(e) => return Err(format!("file upload blocked: {e}")),
                    }
                }
            }
            if is_pw {
                self.require_auth_grant(elicit, &host, AuthScope::Password)?;
            }
            let captcha_at = match &action {
                DAction::Click { at, .. } | DAction::MouseDown { at, .. } | DAction::Drag { from: at, .. } => Some(at),
                _ => None,
            };
            if let Some(at) = captcha_at
                && d.is_captcha_target(h, at)
            {
                self.require_auth_grant(elicit, &host, AuthScope::Captcha)?;
                captcha_action = true;
            }
        }
        // Resolve `changed` or `pixel_changed` before acting so the baseline is the pre-action UI.
        let mut pixel_wait: Option<(Option<crate::vision::Region>, u64)> = None;
        let cond = match &step.expect {
            Some(Expect::PixelChanged(region)) => {
                let base = crate::vision::region_hash(&d.capture(h)?, *region);
                pixel_wait = Some((*region, base));
                None
            }
            Some(e) => Some(self.resolve_cond(id, e, d, h)?),
            None => None,
        };
        if crate::hud::enabled()
            && let Some(m) = d.mark(h, &action) {
                crate::hud::show(m);
            }
        match &step.action {
            Action::Key { chords } => {
                for chord in chords {
                    d.perform(h, &DAction::Key { chord: chord.clone() })?;
                }
            }
            Action::Type {
                clear,
                submit,
                mode: TypeMode::Insert | TypeMode::Keys | TypeMode::GenPassword | TypeMode::SavedPassword,
                ..
            } => {
                if *clear {
                    if let DAction::Type { into: Some(k), .. } = &action {
                        let _ = d.perform(h, &DAction::Click { at: Pointer::Key(k.clone()), button: Button::Left, count: 1, mods: Mods::default() });
                    }
                    let _ = d.perform(h, &DAction::Key { chord: Chord::parse("Ctrl+a")? });
                    let _ = d.perform(h, &DAction::Key { chord: Chord::parse("Backspace")? });
                }
                d.perform(h, &action)?;
                if let Some(chord) = submit {
                    d.perform(h, &DAction::Key { chord: chord.clone() })?;
                }
            }
            _ => d.perform(h, &action)?,
        }
        if let Some((region, base)) = pixel_wait {
            let t = step.timeout_ms.unwrap_or(DEFAULT_EXPECT_MS);
            if !app_wait(|| Self::wait_pixel_changed(d, h, region, base, Duration::from_millis(t)))? {
                return Err(format!("pixels did not change within {t}ms"));
            }
            return Ok(StepResult { note: step_note, captured: None, captcha_action });
        }
        match cond {
            Some(c) => {
                let t = step.timeout_ms.unwrap_or(DEFAULT_EXPECT_MS);
                if !app_wait(|| d.wait(h, &c, Duration::from_millis(t)))? {
                    return Err(format!("expect not met within {t}ms"));
                }
            }
            None => app_wait(|| d.settle(h, Duration::from_millis(step.timeout_ms.unwrap_or(SETTLE_MS).min(SETTLE_MS * 4)))),
        }
        Ok(StepResult { note: step_note, captured: None, captcha_action })
    }

    // ---------- vision ----------

    fn tool_vision(&self, args: &Value) -> Result<ToolOutput, String> {
        let id = arg_str(args, "target_id").ok_or("vision needs target_id")?;
        let mode = arg_str(args, "mode").ok_or("vision needs mode")?;
        let region = arg_str(args, "region").map(crate::vision::parse_region).transpose()?;
        let (info, d) = self.resolve(id)?;
        let lock = self.op_lock(id);
        let _g = lock.lock().unwrap();
        let (rev, snap) = self.snap(id, &info, d.as_ref(), false)?;
        let mut rendered_via_mirror: Option<String> = None;
        let (frame, cap_ox, cap_oy) = match if mode == "crop"
            && let Some(r) = region
        {
            d.capture_region(&info.handle, r)
        } else {
            d.capture(&info.handle).map(|f| (f, 0, 0))
        } {
            Ok(f) => f,
            Err(e) if info.kind == Kind::User && (e.contains("BACKGROUND_TAB") || e.contains("background tabs")) => {
                let host = d.page_host(&info.handle).unwrap_or_default();
                if !host.is_empty() && self.cfg.session_sync_allowed(&host) {
                    let sess = d.export_session(&info.handle)?;
                    // Re-verify actual exported URL and origin to prevent cross-origin redirect TOCTOU.
                    let url_host = crate::net::host_of(&sess.url);
                    let origin_host = crate::net::host_of(&sess.origin);
                    let verified_host = match (url_host, origin_host) {
                        (Some(uh), Some(oh)) if uh == oh && self.cfg.session_sync_allowed(&uh) => uh,
                        (Some(uh), None) if sess.origin.is_empty() && self.cfg.session_sync_allowed(&uh) => uh,
                        (uh, _) => {
                            let label = uh.unwrap_or_else(|| "unknown".into());
                            return Err(format!(
                                "refused to mirror background tab after navigation to non-allowlisted host ({label}); add \"{label}\" to session_sync_allowlist in config.json if intended"
                            ));
                        }
                    };
                    let web = self.driver(Kind::Tab)?;
                    let f = web.render_session(id, &sess)?;
                    rendered_via_mirror = Some(verified_host);
                    (f, 0, 0)
                } else {
                    let hint = if host.is_empty() {
                        "this tab of your browser is in the background; bring it to front or use observe mode=layout".to_string()
                    } else {
                        format!(
                            "this tab of your browser ({host}) is in the background and not drawn; add \"{host}\" to session_sync_allowlist in config.json to render it automatically in the hidden agent browser, bring the tab to front, use observe mode=layout, or sign in once with `cua-mcp browser login`"
                        )
                    };
                    return Err(hint);
                }
            }
            Err(e) => return Err(e),
        };
        let mut hint = info.title.clone();
        for e in snap.elements.iter().take(60) {
            hint.push(' ');
            hint.push_str(&e.name);
        }
        let mut out = if cap_ox != 0 || cap_oy != 0 {
            let req = region.unwrap();
            let local = crate::vision::Region {
                x: req.x.saturating_sub(cap_ox),
                y: req.y.saturating_sub(cap_oy),
                w: req.w.min(frame.width.saturating_sub(req.x.saturating_sub(cap_ox))).max(1),
                h: req.h.min(frame.height.saturating_sub(req.y.saturating_sub(cap_oy))).max(1),
            };
            crate::vision::run_crop_offset(id, rev, local, (cap_ox, cap_oy), &frame)?
        } else {
            crate::vision::run(id, rev, mode, region, &frame, &hint, &self.cfg.games)?
        };
        if let Some(host) = rendered_via_mirror {
            out.push_line(&format!("note: rendered via hidden agent browser (synced session for {host})"));
        }
        Ok(out)
    }

    // ---------- net ----------

    fn tool_net(&self, sess: &Session, args: &Value) -> Result<ToolOutput, String> {
        let id = arg_str(args, "target_id").ok_or("net needs target_id")?;
        let action = arg_str(args, "action").ok_or("net needs action")?;
        let (info, d) = self.resolve(id)?;
        if !matches!(info.kind, Kind::Tab | Kind::User) {
            return Err("net works on browser tabs only".into());
        }
        let tab_host = d.page_host(&info.handle);
        match action {
            "list" => Ok(ToolOutput::text(d.net_list(&info.handle, arg_str(args, "filter"))?)),
            "downloads" => Ok(ToolOutput::text(d.downloads_list()?)),
            "get" => {
                let n = args.get("n").and_then(Value::as_u64).ok_or("get needs n from net list")?;
                let (url, body) = d.net_body(&info.handle, n)?;
                let host = crate::net::host_of(&url).ok_or("request has no host")?;
                if !self.cfg.host_allowed(&host, tab_host.as_deref()) {
                    return Err(format!("{host} is not in net_allowlist (config.json)"));
                }
                Ok(ToolOutput::text(body))
            }
            "fetch" => {
                self.lease(sess.id, id)?;
                let url = arg_str(args, "url").ok_or("fetch needs url")?;
                let method = arg_str(args, "method").unwrap_or("GET").to_ascii_uppercase();
                let host = crate::net::host_of(url).ok_or("fetch needs an absolute http(s) url")?;
                if !self.cfg.host_allowed(&host, tab_host.as_deref()) {
                    return Err(format!("{host} is not in net_allowlist (config.json)"));
                }
                let body = arg_str(args, "body").unwrap_or("");
                let headers = arg_str(args, "headers").unwrap_or("");
                if !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS") {
                    let gkey = (sess.id, host.clone(), method.clone());
                    let now = Instant::now();
                    let granted = {
                        let mut g = self.net_write_grants.lock().unwrap();
                        g.retain(|_, exp| *exp > now);
                        g.get(&gkey).is_some_and(|exp| *exp > now)
                    };
                    if !granted {
                        let msg = format!(
                            "Allow the agent to send {method} {url}{}?",
                            if body.is_empty() { String::new() } else { format!(" with a {}-byte body", body.len()) }
                        );
                        match sess.elicit_confirm(&msg, Duration::from_secs(120)) {
                            Ok(true) => {
                                let ttl = self.cfg.auth_grant_secs;
                                if ttl > 0 {
                                    self.net_write_grants.lock().unwrap().insert(gkey, Instant::now() + Duration::from_secs(ttl));
                                }
                            }
                            Ok(false) => return Err(format!("the user declined {method} {url}")),
                            Err(e) => return Err(format!("{method} not sent: {e}")),
                        }
                    }
                }
                let (final_url, resp) = d.net_fetch(&info.handle, url, &method, headers, body)?;
                let final_host = crate::net::host_of(&final_url).ok_or("fetch redirected to an invalid URL")?;
                if !self.cfg.host_allowed(&final_host, tab_host.as_deref()) {
                    return Err(format!("fetch redirected to disallowed host {final_host} (not in net_allowlist)"));
                }
                Ok(ToolOutput::text(resp))
            }
            other => Err(format!("unknown net action '{other}'")),
        }
    }
}

#[derive(Default)]
struct StepResult {
    note: Option<String>,
    captured: Option<(String, String)>,
    captcha_action: bool,
}

pub struct RunOutcome {
    pub text: String,
    pub failed: Option<String>,
    pub done: usize,
    pub rev: u64,
    pub captured: Vec<(String, String)>,
    pub images: Vec<(String, String)>,
}

/// Actions on the user's visible desktop that can show a popup menu or steal focus from a game.
fn action_risks_focus(action: &DAction) -> bool {
    matches!(
        action,
        DAction::Click { button: Button::Right, .. }
            | DAction::Hover { .. }
            | DAction::Drag { .. }
            | DAction::MouseDown { .. }
            | DAction::MouseUp { .. }
    )
}

/// Extract a non-empty string list from `array_key` (falling back to single `single_key`).
fn arg_str_list(args: &Value, array_key: &str, single_key: &str, action: &str) -> Result<Vec<String>, String> {
    if let Some(arr) = args.get(array_key) {
        let items = arr.as_array().ok_or_else(|| format!("{action} {array_key} must be an array of strings"))?;
        let mut out = Vec::with_capacity(items.len());
        for v in items {
            let s = v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| format!("{action} {array_key} entries must be non-empty strings"))?;
            out.push(s.to_string());
        }
        if out.is_empty() {
            return Err(format!("{action} {array_key} must not be empty"));
        }
        return Ok(out);
    }
    let one = arg_str(args, single_key).ok_or_else(|| format!("{action} needs {single_key} or {array_key}"))?;
    Ok(vec![one.to_string()])
}

fn stale_msg(id: &str, rev: u64, now_rev: u64, eid: u32, d: &Delta, now: &Snapshot) -> String {
    format!(
        "element [{eid}] changed or is gone since rev {rev}; nothing was done. Current changes:\n{}",
        model::format_delta(id, rev, now_rev, d, now)
    )
}

#[cfg(test)]
pub mod tests;

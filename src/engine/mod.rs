//! Engine: targets, revisions, leases and the six tools, on top of interchangeable drivers.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::{Config, Isolate};
use crate::model::{self, RawSnapshot, Snapshot, TargetView};
use crate::session::Session;
use crate::steps::{Button, Chord, Mods};

mod auth;
mod exec;
mod inspect;
mod menu_chain;
mod names;
mod parsing;
mod target_ops;

pub use auth::AuthScope;
pub use exec::{RunOutcome, looks_like_transition, new_text};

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

#[derive(Default, Debug, serde::Deserialize)]
pub struct ParseView {
    pub data: Value,
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub scroller: Option<String>,
    #[serde(default)]
    pub score: f64,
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
        #[serde(default)]
        warp: bool,
    },
    Hover {
        at: Pointer,
        #[serde(default)]
        warp: bool,
    },
    Drag {
        from: Pointer,
        to: Pointer,
        button: Button,
        #[serde(default)]
        mods: Mods,
        #[serde(default)]
        duration_ms: Option<u64>,
        #[serde(default)]
        human: bool,
        #[serde(default)]
        relative: bool,
        #[serde(default)]
        path: Vec<(f64, f64)>,
        #[serde(default)]
        warp: bool,
    },
    MouseDown {
        at: Pointer,
        button: Button,
        #[serde(default)]
        mods: Mods,
        #[serde(default)]
        warp: bool,
    },
    MouseUp {
        at: Pointer,
        button: Button,
        #[serde(default)]
        mods: Mods,
        #[serde(default)]
        warp: bool,
    },
    Type {
        into: Option<String>,
        text: String,
        #[serde(default)]
        keystrokes: bool,
        #[serde(default)]
        clear: bool,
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

/// One action of a batch and the settle after it (None: the next action follows at once).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BatchItem {
    pub action: DAction,
    pub settle_ms: Option<u64>,
}

/// What a batch did: the actions done before the first failure, that failure, where it stopped,
/// and a snapshot taken after it when one was asked for.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BatchDone {
    pub done: usize,
    pub failed: Option<String>,
    pub note: Option<String>,
    pub snapshot: Option<RawSnapshot>,
}

/// Run a batch one action at a time up to the first failure, then look once if asked to.
pub fn run_batch_items(
    items: &[BatchItem],
    snapshot: bool,
    mut perform_and_settle: impl FnMut(&DAction, Option<Duration>) -> Result<(), String>,
    look: impl FnOnce() -> Option<RawSnapshot>,
) -> BatchDone {
    let mut out = BatchDone::default();
    for it in items {
        if let Err(e) = perform_and_settle(&it.action, it.settle_ms.map(Duration::from_millis)) {
            let left = items.len() - out.done - 1;
            out.note = Some(format!("action {} of {} failed; {left} later did not run", out.done + 1, items.len()));
            out.failed = Some(e);
            break;
        }
        out.done += 1;
    }
    if snapshot {
        out.snapshot = look();
    }
    out
}

/// A captured frame in canonical coordinates: physical pixels of the client area, BGRA.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Pre-encoded image crop returned directly by drivers that support native scaling/encoding (e.g. CDP JPEG).
#[derive(Clone, Debug, PartialEq)]
pub struct EncodedCrop {
    pub data_b64: String,
    pub byte_len: usize,
    pub mime: &'static str,
    /// Target physical rectangle covered by this image.
    pub tx: u32,
    pub ty: u32,
    pub tw: u32,
    pub th: u32,
    /// Encoded image pixel dimensions.
    pub out_w: u32,
    pub out_h: u32,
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
    pub sx: f64,
    pub sy: f64,
    pub local: Vec<(String, String)>,
    pub session: Vec<(String, String)>,
    pub cookies: Vec<SessionCookie>,
}

/// Factual OS focus and physical input snapshot for a live desktop window, used to report
/// exact delivery context and detect user keyboard/mouse activity during or after `act`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopState {
    pub target_is_fg: bool,
    pub fg_hwnd: isize,
    pub fg_app: String,
    pub target_hwnd: isize,
    pub target_minimized: bool,
    pub target_visible: bool,
    /// Win32 `GetLastInputInfo().dwTime` (ms tick of last physical keyboard/mouse event;
    /// `PostMessageW` and `SetCursorPos` do not bump it, so any change proves real user input).
    pub last_input_tick: u32,
    pub now_tick: u32,
    pub cursor: Option<(i32, i32)>,
}

impl DesktopState {
    pub fn last_input_age_ms(&self) -> u32 {
        self.now_tick.wrapping_sub(self.last_input_tick)
    }
}

#[derive(Clone, Debug)]
pub(super) struct LastActOs {
    pub at: Instant,
    pub last_input_tick: u32,
    pub fg_hwnd: isize,
    pub fg_app: String,
    pub target_is_fg: bool,
}

fn format_age_ms(ms: u32) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m", ms / 60_000)
    }
}

fn fg_label(app: &str) -> &str {
    if app.is_empty() { "unknown" } else { app }
}

pub(super) fn format_act_os_summary(before: &DesktopState, after: &DesktopState, delivered: &[String]) -> String {
    let win_part = if before.target_is_fg && after.target_is_fg {
        "win=fg".to_string()
    } else if !before.target_is_fg && !after.target_is_fg && before.fg_hwnd == after.fg_hwnd {
        format!("win=bg(fg={})", fg_label(&after.fg_app))
    } else {
        let b_side = if before.target_is_fg { "fg" } else { "bg" };
        let a_side = if after.target_is_fg { "fg" } else { "bg" };
        format!("win={b_side}->{a_side}(fg:{}->{})", fg_label(&before.fg_app), fg_label(&after.fg_app))
    };
    let mut flags = String::new();
    if after.target_minimized {
        flags.push_str(",minimized");
    }
    if !after.target_visible {
        flags.push_str(",hidden");
    }
    let mut out = format!("os: {win_part}{flags}");
    if !delivered.is_empty() {
        out.push_str(" | delivered: ");
        out.push_str(&delivered.join("; "));
    }
    let hw_changed = after.last_input_tick != before.last_input_tick;
    let cursor_moved = match (before.cursor, after.cursor) {
        (Some((x0, y0)), Some((x1, y1))) if (x1 - x0).abs().max((y1 - y0).abs()) > 8 => Some((x0, y0, x1, y1)),
        _ => None,
    };
    if hw_changed {
        let target_involved = before.target_is_fg || after.target_is_fg || before.fg_hwnd != after.fg_hwnd;
        let mut details = vec![format!("hw input {} ago", format_age_ms(after.last_input_age_ms()))];
        if let Some((x0, y0, x1, y1)) = cursor_moved {
            details.push(format!("cursor {x0},{y0}->{x1},{y1}"));
        }
        if before.fg_hwnd != after.fg_hwnd {
            details.push("fg changed".into());
        }
        if target_involved {
            out.push_str(&format!(
                " | USER_INPUT during act ({}) — screen state may reflect user input, not app ignoring action",
                details.join(", ")
            ));
        } else {
            out.push_str(&format!(
                " | user active in {} ({})",
                fg_label(&after.fg_app),
                details.join(", ")
            ));
        }
    } else if let Some((x0, y0, x1, y1)) = cursor_moved {
        out.push_str(&format!(" | cursor moved {x0},{y0}->{x1},{y1} (no hw input)"));
    }
    out
}

pub(super) fn format_vision_os_summary(now: &DesktopState, last_act: Option<&LastActOs>) -> String {
    let win_part = if now.target_is_fg {
        "win=fg".to_string()
    } else {
        format!("win=bg(fg={})", fg_label(&now.fg_app))
    };
    let mut flags = String::new();
    if now.target_minimized {
        flags.push_str(",minimized");
    }
    if !now.target_visible {
        flags.push_str(",hidden");
    }
    let mut out = format!("os: {win_part}{flags}");
    if let Some(la) = last_act
        && la.at.elapsed() < Duration::from_secs(120)
    {
        let act_age = format_age_ms(la.at.elapsed().as_millis().min(u32::MAX as u128) as u32);
        if now.last_input_tick != la.last_input_tick {
            let target_involved = now.target_is_fg || la.target_is_fg || now.fg_hwnd != la.fg_hwnd;
            if target_involved {
                let fg_part = if now.fg_hwnd != la.fg_hwnd {
                    format!("; fg:{}->{}", fg_label(&la.fg_app), fg_label(&now.fg_app))
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    " | USER_INPUT since last act ({act_age} ago; hw input {} ago{fg_part}) — current frame may reflect user action",
                    format_age_ms(now.last_input_age_ms())
                ));
            } else {
                out.push_str(&format!(
                    " | user active in {} since last act ({act_age} ago; hw input {} ago)",
                    fg_label(&now.fg_app),
                    format_age_ms(now.last_input_age_ms())
                ));
            }
        } else {
            out.push_str(&format!(" | no hw input since last act ({act_age} ago)"));
        }
    } else if now.last_input_age_ms() < 5_000 {
        out.push_str(&format!(" | user active (hw input {} ago)", format_age_ms(now.last_input_age_ms())));
    }
    out
}

pub struct MirrorPermit<'a>(&'a str);

impl MirrorPermit<'_> {
    pub fn allows(&self, url: &str, origin: &str) -> bool {
        crate::net::host_of(url).as_deref() == Some(self.0)
            && crate::net::host_of(origin).as_deref() == Some(self.0)
            && crate::web::origin_of(url).is_some_and(|expected| crate::web::origin_of(origin).as_ref() == Some(&expected))
    }
}

pub struct NetMockSpec<'a> {
    pub url: Option<&'a str>,
    pub method: Option<&'a str>,
    pub status: Option<u16>,
    pub headers: Option<&'a str>,
    pub body: Option<&'a str>,
    pub filter: Option<&'a str>,
}

pub trait Driver: Send + Sync {
    fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String>;
    fn prepare_user(&self) -> Result<(), String> { Ok(()) }
    fn open_url_profile(&self, url: &str, group: Option<&str>, _profile: Option<u32>) -> Result<TargetInfo, String> {
        self.open_url_in_group(url, group)
    }
    fn open_url(&self, _url: &str) -> Result<TargetInfo, String> {
        Err("this driver cannot open urls".into())
    }
    /// Open `url` placed inside Chrome tab group `group`.
    fn open_url_in_group(&self, url: &str, _group: Option<&str>) -> Result<TargetInfo, String> {
        self.open_url(url)
    }
    /// Associate `handle` with Chrome tab group `group`; when `move_tab` is true, move an
    /// agent-opened tab into that group (user-owned tabs are never moved, only tagged for child popups).
    fn assign_tab_group(&self, _handle: &str, _group: &str, _move_tab: bool) {}
    /// Close/ungroup any remaining agent-opened tabs (such as untracked popups) in Chrome tab group `group`.
    fn close_tab_group(&self, _group: &str) {}
    fn launch(&self, _app: &str, _args: &str) -> Result<TargetInfo, String> {
        Err("this driver cannot launch apps".into())
    }
    fn close(&self, handle: &str) -> Result<(), String>;
    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String>;
    fn text(&self, handle: &str) -> Result<String, String>;
    /// Visible text scoped to the scroll/semantic container around `at` (falls back to full `text`).
    fn text_at(&self, handle: &str, _at: &Pointer) -> Result<String, String> {
        self.text(handle)
    }
    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String>;
    /// Concise per-action feedback (e.g. scroll position telemetry) consumed right after `perform`.
    fn take_action_note(&self, _handle: &str) -> Option<String> {
        None
    }
    /// Live OS focus/input snapshot for a user-desktop window (None for web/isolated drivers).
    fn desktop_state(&self, _handle: &str) -> Option<DesktopState> {
        None
    }
    /// Perform, then settle unless `settle` is None (an agent does both in one round trip).
    fn perform_and_settle(&self, handle: &str, action: &DAction, settle: Option<Duration>) -> Result<(), String> {
        self.perform(handle, action)?;
        if let Some(t) = settle {
            app_wait(|| self.settle(handle, t));
        }
        Ok(())
    }
    /// Perform and settle each item up to the first failure, then snapshot if asked (an agent runs
    /// the whole batch in one round trip).
    fn perform_batch(&self, handle: &str, items: &[BatchItem], snapshot: bool) -> BatchDone {
        run_batch_items(items, snapshot, |a, s| self.perform_and_settle(handle, a, s), || self.snapshot(handle, false).ok())
    }
    /// Wait until the condition holds; Ok(false) on timeout. A zero timeout checks once.
    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String>;
    /// Wait until the UI stops changing after an action (bounded by `timeout`).
    fn settle(&self, handle: &str, timeout: Duration);
    fn fingerprint(&self, handle: &str) -> Result<String, String>;
    fn capture(&self, _handle: &str) -> Result<Frame, String> {
        Err("this target cannot be captured".into())
    }
    /// Hash of the frame (or a region of it) for pixel-change waits (an agent sends only the hash).
    fn region_hash(&self, handle: &str, region: Option<crate::vision::Region>) -> Result<u64, String> {
        Ok(crate::vision::region_hash(&self.capture(handle)?, region))
    }
    /// Region-clipped capture returning `(frame, origin_x, origin_y)` in target physical pixels.
    fn capture_region(&self, handle: &str, _region: crate::vision::Region) -> Result<(Frame, u32, u32), String> {
        Ok((self.capture(handle)?, 0, 0))
    }
    /// Direct encoded crop (e.g. CDP `Page.captureScreenshot` JPEG with clip+scale), bypassing PNG decode/re-encode.
    fn capture_crop_encoded(
        &self,
        _handle: &str,
        _region: Option<crate::vision::Region>,
        _max_side: u32,
    ) -> Option<Result<EncodedCrop, String>> {
        None
    }
    fn net_list(&self, _handle: &str, _filter: Option<&str>) -> Result<String, String> {
        Err("net works on browser tabs only".into())
    }
    fn net_grep(&self, _handle: &str, _query: &str, _tab: Option<&str>, _cfg: &Config) -> Result<String, String> {
        Err("response search requires CDP".into())
    }
    fn net_body(&self, _handle: &str, _n: u64) -> Result<(crate::web::cdp::NetEntry, String), String> {
        Err("net works on browser tabs only".into())
    }
    /// (final url after any redirect, formatted response)
    fn net_fetch(&self, _handle: &str, _url: &str, _method: &str, _headers: &str, _body: &str) -> Result<(String, String), String> {
        Err("net works on browser tabs only".into())
    }
    fn net_block(&self, _handle: &str, _url: Option<&str>, _filter: Option<&str>) -> Result<String, String> {
        Err("net block requires CDP".into())
    }
    fn net_mock(&self, _handle: &str, _spec: &NetMockSpec<'_>) -> Result<String, String> {
        Err("net mock requires CDP".into())
    }
    fn net_cookies(
        &self,
        _handle: &str,
        _url: Option<&str>,
        _filter: Option<&str>,
        _headers: Option<&str>,
        _body: Option<&str>,
        _allow_browser_clear: bool,
    ) -> Result<String, String> {
        Err("net cookies requires CDP".into())
    }
    fn page_host(&self, _handle: &str) -> Option<String> {
        None
    }
    /// What a permission on the page is bound to: its host, or `net::page_scope` of a live non-HTTP page.
    fn page_scope(&self, handle: &str) -> Option<String> {
        self.page_host(handle)
    }
    /// The process that shows the window's content.
    fn window_pid(&self, _handle: &str) -> Result<u32, String> {
        Err("this target cannot name its window's process".into())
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
    /// Isolated DOM read. Internal row keys and scroll hints stay out of MCP output.
    fn parse(&self, _handle: &str, _query: &str) -> Result<ParseView, String> {
        Err("parse requires a browser/CDP target (t*, u*, c*)".into())
    }
    fn parse_scroll(&self, _handle: &str, _at: Option<&Pointer>, _up: bool) -> Result<bool, String> {
        Err("parse scroll requires a browser/CDP target".into())
    }
    fn styles(&self, _handle: &str, _find: Option<&str>) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn eval_page(&self, _handle: &str, _code: &str, _host: Option<&str>, _timeout: Duration) -> Result<String, String> {
        Err("eval requires a CDP browser target".into())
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
    /// Tight physical-pixel bounding box of an active CAPTCHA challenge iframe or DOM modal/slider.
    fn captcha_challenge_region(&self, _handle: &str, _had_captcha_action: bool) -> Option<crate::vision::Region> {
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
    fn render_session(&self, _permit: MirrorPermit<'_>, _session: &SessionSnapshot) -> Result<Frame, String> {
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
    fn downloads_list(&self, _handle: &str) -> Result<String, String> {
        Err("downloads works on browser tabs only".into())
    }
    /// Newly finished downloads after `since`, returning `(new_cursor, lines)`.
    fn downloads_since(&self, _handle: &str, since: u64) -> (u64, Vec<String>) {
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
    /// Chrome tab group title last assigned to an agent-opened `Kind::User` target.
    tab_groups: HashMap<String, String>,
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
        self.tab_groups.remove(id);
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

struct Lease {
    session: u64,
    until: Instant,
}

#[derive(Clone, Debug)]
struct SessionGroup {
    title: String,
    explicit: bool,
    touched_at: Instant,
    retired: HashMap<String, Instant>,
}

type DownloadScope = (u64, Kind, Option<u32>);
type HostGrants = Mutex<HashMap<(u64, String), Instant>>;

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
    pub(super) pixel_baselines: Mutex<HashMap<(u64, String), u64>>,
    err_cursors: Mutex<HashMap<(u64, String), u64>>,
    dl_cursors: Mutex<HashMap<DownloadScope, u64>>,
    leases: Mutex<HashMap<String, Lease>>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Foreground lane lock for Child Session (`isolate: child`) so parallel tool calls on distinct
    /// child windows (e.g. Notepad + Calc) never fight over Session 2 focus or `SendInput`.
    /// Strict lock order: `child_lane` MUST always be acquired before any per-target `op_lock`.
    child_lane: Arc<Mutex<()>>,
    /// Per-session, per-host, time-limited grants for password entry.
    auth_grants: Mutex<HashMap<(u64, String, AuthScope), Instant>>,
    /// Per-session, per-host, per-parent-directory TTL grants for local file uploads.
    upload_grants: Mutex<HashMap<(u64, String, String), Instant>>,
    /// Per-session, per-host, per-HTTP-method TTL grants for mutating `net fetch` calls.
    net_write_grants: Mutex<HashMap<(u64, String, String), Instant>>,
    session_sync_grants: HostGrants,
    eval_grants: HostGrants,
    session_user_profile: Mutex<HashMap<u64, u32>>,
    local_dirs: Mutex<HashSet<(u64, std::path::PathBuf)>>,
    /// Active sessions (`session_id -> client_name`), removed on `session_closed`.
    live_sessions: Mutex<HashMap<u64, String>>,
    /// Per-session Chrome tab group name for `Kind::User` tabs, removed on `session_closed`.
    session_groups: Mutex<HashMap<u64, SessionGroup>>,
    /// Sessions granted CAPTCHA interaction for their entire lifetime (revoked automatically on `session_closed`).
    captcha_sessions: Mutex<std::collections::HashSet<u64>>,
    /// Data directory for `config.json` hot-reload and `passwords.json`.
    data_dir: std::path::PathBuf,
    /// When true, hot-reload allowlists from `<data_dir>/config.json` on mtime change.
    watch_config: bool,
    live_auth_allow: Mutex<(Option<std::time::SystemTime>, Vec<String>)>,
    live_upload_allow: Mutex<(Option<std::time::SystemTime>, Vec<String>)>,
    live_net_write_allow: Mutex<(Option<std::time::SystemTime>, Vec<String>)>,
    pub skills: crate::skill::Skills,
    pub graph: crate::graph::UiGraph,
    pub profiles: crate::profile::Profiles,
    /// Recently forgotten target ids (newest last).
    gone: Mutex<std::collections::VecDeque<String>>,
    /// Reports when a game or full-screen app owns the user's screen (overridable in tests).
    foreground_blocker: fn(&[String]) -> Option<String>,
    /// Reports when background workers/network bursts should throttle down (foreground fullscreen or running game process).
    resource_blocker: fn(&[String]) -> Option<String>,
    /// External navigation bulkhead, wire-bandwidth limiter, and per-host HTTP-429 / anti-bot pacer.
    pub net_guard: Arc<crate::net::NetGuard>,
    /// Last OS focus/input snapshot recorded at the end of `act` per desktop target id.
    last_act_os: Mutex<HashMap<String, LastActOs>>,
    pub started: Instant,
}

pub const DEFAULT_EXPECT_MS: u64 = 5_000;
pub const DEFAULT_WAIT_MS: u64 = 10_000;
pub const SETTLE_MS: u64 = 1_500;
/// How long a page that emptied after an action ("Loading…") gets to show what comes next.
const TRANSITION_MS: u64 = 3_000;
/// Most characters of newly visible text an act result quotes.
pub const NEW_TEXT_MAX: usize = 400;

thread_local! {
    /// Time this thread spent waiting for apps (settle, wait_for, expect), so a skill replay can
    /// report the engine's own time apart from the app's.
    static APP_WAIT: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

/// Run a wait on the app and count its time as the app's.
/// How long a step waits for the element it names to appear, unless it gives `timeout_ms`.
pub const NAME_WAIT_MS: u64 = 2_000;
const NAME_POLL: Duration = Duration::from_millis(25);

fn app_wait<T>(f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let out = f();
    count_app_wait(t.elapsed());
    out
}

/// Count `d` as time this thread waited for an app (e.g. a settle an agent ran for it).
pub(crate) fn count_app_wait(d: Duration) {
    APP_WAIT.with(|w| w.set(w.get() + d));
}

/// Time the current thread has spent waiting for apps so far.
pub fn app_waited() -> Duration {
    APP_WAIT.with(|w| w.get())
}

const TEXT_MAX: usize = 10_000;
const READ_STEP_MAX: usize = 4_000;

/// Compact visible text captured mid-batch by `act` `op: "read"`, preserving line boundaries.
fn compact_read_text(raw: &str, max_chars: usize) -> String {
    model::clip_lines(raw, max_chars)
}

/// Remove contiguous boundary overlap between consecutive `op: "read"` snapshots inside one `act`
/// batch (handles both downward scroll suffix->prefix overlap and upward scroll prefix->suffix
/// overlap without deleting repeated short lines like timestamps or replies).
fn dedup_consecutive_read(prev: &str, cur: &str) -> String {
    if prev.is_empty() || cur.is_empty() {
        return cur.to_string();
    }
    if prev == cur {
        return "(unchanged)".to_string();
    }
    let pl: Vec<&str> = prev.lines().collect();
    let cl: Vec<&str> = cur.lines().collect();
    let max_k = pl.len().min(cl.len());
    // Scroll down: suffix of `prev` matches prefix of `cur`.
    for k in (2..=max_k).rev() {
        if pl[pl.len() - k..] == cl[..k] {
            let rest = &cl[k..];
            return if rest.is_empty() {
                "(unchanged)".to_string()
            } else {
                format!("(...{k} overlapping lines omitted)\n{}", rest.join("\n"))
            };
        }
    }
    // Scroll up: prefix of `prev` matches suffix of `cur` (allow 1 sticky header line at index 0).
    for skip in 0..=1usize {
        if pl.len() <= skip || cl.len() <= skip {
            continue;
        }
        let pm = &pl[skip..];
        let cm = &cl[skip..];
        let mk = pm.len().min(cm.len());
        for k in (2..=mk).rev() {
            if pm[..k] == cm[cm.len() - k..] {
                let head = &cm[..cm.len() - k];
                if head.is_empty() {
                    return "(unchanged)".to_string();
                }
                let mut out = String::new();
                if skip == 1 && cl[0] == pl[0] {
                    out.push_str(cl[0]);
                    out.push('\n');
                }
                out.push_str(&head.join("\n"));
                out.push_str(&format!("\n(...{k} overlapping lines omitted)"));
                return out;
            }
        }
    }
    cur.to_string()
}

fn arg_str<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

pub(super) fn lock_or_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Engine {
    pub fn new(cfg: Config, drivers: Drivers) -> Arc<Engine> {
        Self::with_skills(cfg, drivers, crate::skill::Skills::new())
    }

    pub fn with_skills(cfg: Config, drivers: Drivers, skills: crate::skill::Skills) -> Arc<Engine> {
        let app_cdp = Arc::new(crate::web::app_cdp::AppCdpDriver::new(cfg.clone()));
        let net_guard = Arc::new(crate::net::NetGuard::from_config(&cfg));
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
            pixel_baselines: Mutex::new(HashMap::new()),
            err_cursors: Mutex::new(HashMap::new()),
            dl_cursors: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            child_lane: Arc::new(Mutex::new(())),
            auth_grants: Mutex::new(HashMap::new()),
            upload_grants: Mutex::new(HashMap::new()),
            session_sync_grants: Mutex::default(),
            eval_grants: Mutex::default(),
            session_user_profile: Mutex::default(),
            local_dirs: Mutex::default(),
            net_write_grants: Mutex::new(HashMap::new()),
            live_sessions: Mutex::new(HashMap::new()),
            session_groups: Mutex::new(HashMap::new()),
            captcha_sessions: Mutex::new(std::collections::HashSet::new()),
            data_dir: crate::config::data_dir(),
            watch_config: false,
            live_auth_allow: Mutex::new((None, Vec::new())),
            live_upload_allow: Mutex::new((None, Vec::new())),
            live_net_write_allow: Mutex::new((None, Vec::new())),
            skills,
            graph: crate::graph::UiGraph::in_memory(),
            profiles: crate::profile::Profiles::new(),
            gone: Mutex::new(std::collections::VecDeque::new()),
            foreground_blocker: crate::hud::foreground_blocker,
            resource_blocker: crate::hud::resource_cap_reason,
            net_guard,
            last_act_os: Mutex::new(HashMap::new()),
            started: Instant::now(),
        })
    }

    pub fn new_live(cfg: Config, drivers: Drivers) -> Arc<Engine> {
        let mut e = Arc::try_unwrap(Self::new(cfg, drivers)).ok().expect("unique engine");
        e.watch_config = true;
        e.net_guard = crate::net::global_guard(&e.cfg);
        e.graph = crate::graph::UiGraph::load(&e.data_dir);
        Arc::new(e)
    }

    #[cfg(test)]
    pub fn with_data_dir(cfg: Config, drivers: Drivers, dir: std::path::PathBuf, watch_config: bool) -> Arc<Engine> {
        let mut e = Arc::try_unwrap(Self::new(cfg, drivers)).ok().expect("unique engine");
        e.skills = crate::skill::Skills::with_dir(dir.join("skills"));
        e.data_dir = dir;
        e.watch_config = watch_config;
        Arc::new(e)
    }

    #[cfg(test)]
    pub fn with_foreground_blocker(cfg: Config, drivers: Drivers, blocker: fn(&[String]) -> Option<String>) -> Arc<Engine> {
        let app_cdp = Arc::new(crate::web::app_cdp::AppCdpDriver::new(cfg.clone()));
        let net_guard = Arc::new(crate::net::NetGuard::from_config(&cfg));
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
            pixel_baselines: Mutex::new(HashMap::new()),
            err_cursors: Mutex::new(HashMap::new()),
            dl_cursors: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            child_lane: Arc::new(Mutex::new(())),
            auth_grants: Mutex::new(HashMap::new()),
            upload_grants: Mutex::new(HashMap::new()),
            session_sync_grants: Mutex::default(),
            eval_grants: Mutex::default(),
            session_user_profile: Mutex::default(),
            local_dirs: Mutex::default(),
            net_write_grants: Mutex::new(HashMap::new()),
            live_sessions: Mutex::new(HashMap::new()),
            session_groups: Mutex::new(HashMap::new()),
            captcha_sessions: Mutex::new(std::collections::HashSet::new()),
            data_dir: crate::config::data_dir(),
            watch_config: false,
            live_auth_allow: Mutex::new((None, Vec::new())),
            live_upload_allow: Mutex::new((None, Vec::new())),
            live_net_write_allow: Mutex::new((None, Vec::new())),
            skills: crate::skill::Skills::new(),
            graph: crate::graph::UiGraph::in_memory(),
            profiles: crate::profile::Profiles::new(),
            gone: Mutex::new(std::collections::VecDeque::new()),
            foreground_blocker: blocker,
            resource_blocker: blocker,
            net_guard,
            last_act_os: Mutex::new(HashMap::new()),
            started: Instant::now(),
        })
    }

    pub fn call(&self, sess: &Session, name: &str, args: &Value) -> ToolOutput {
        let r = match name {
            "target" => self.tool_target(sess, args),
            "observe" => self.tool_observe(sess.id, args),
            "act" => self.tool_act_sess(sess.id, Some(sess), args),
            "vision" => self.tool_vision(sess, args),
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
        let info = lock_or_recover(&self.reg).entries.get(id).cloned()?;
        self.running(info.kind)?.take_note(&info.handle)
    }

    /// A call on a target failed: if the target no longer exists, forget it now.
    fn forget_if_gone(&self, args: &Value) {
        let Some(id) = arg_str(args, "target_id").map(str::trim) else { return };
        let Some(info) = lock_or_recover(&self.reg).entries.get(id).cloned() else { return };
        if self.running(info.kind).is_some_and(|d| !d.alive(&info.handle)) {
            self.forget(id);
        }
    }

    // ---------- drivers and targets ----------

    fn web(&self, start: bool) -> Result<Option<Arc<dyn Driver>>, String> {
        let mut g = lock_or_recover(&self.web);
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
        let mut g = lock_or_recover(self.iso_slot(mode));
        if g.is_none() && start {
            let iso = self.drivers.isolate.as_ref().ok_or("isolation is not available here")?;
            *g = Some((iso.start)(mode)?);
        }
        Ok(g.clone())
    }

    fn user_driver(&self, start: bool) -> Result<Option<Arc<dyn Driver>>, String> {
        let mut g = lock_or_recover(&self.user_drv);
        if g.is_none() && start {
            let f = self.drivers.user.as_ref().ok_or("your browser cannot be used here")?;
            *g = Some(f()?);
        }
        Ok(g.clone())
    }

    /// The driver of a kind if it is already running (never starts one).
    fn running(&self, kind: Kind) -> Option<Arc<dyn Driver>> {
        match kind {
            Kind::Tab => lock_or_recover(&self.web).clone(),
            Kind::Window => self.drivers.desktop.clone(),
            Kind::Session(mode) => lock_or_recover(self.iso_slot(mode)).clone(),
            Kind::User => lock_or_recover(&self.user_drv).clone(),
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

    /// Register a target the master itself opened, launched or isolated for `session`.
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

    /// Drop a target that is closed or gone, and what its driver kept for it.
    fn forget(&self, id: &str) {
        let info = self.reg.lock().unwrap().remove(id);
        self.views.lock().unwrap().remove(id);
        self.baselines.lock().unwrap().retain(|(_, t), _| t != id);
        lock_or_recover(&self.pixel_baselines).retain(|(_, t), _| t != id);
        self.err_cursors.lock().unwrap().retain(|(_, t), _| t != id);
        self.leases.lock().unwrap().remove(id);
        lock_or_recover(&self.locks).remove(id);
        self.profiles.forget_target(id);
        self.last_act_os.lock().unwrap().remove(id);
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
        lock_or_recover(&self.locks).entry(id.to_string()).or_default().clone()
    }

    pub fn lease(&self, session: u64, id: &str) -> Result<(), String> {
        let mut reg = lock_or_recover(&self.reg);
        let mut g = lock_or_recover(&self.leases);
        let now = Instant::now();
        if let Some(l) = g.get(id)
            && l.session != session && l.until > now {
                return Err(format!(
                    "target {id} is leased by another client for {}s more; use another target",
                    (l.until - now).as_secs().max(1)
                ));
            }
        g.insert(id.to_string(), Lease { session, until: now + Duration::from_secs(self.cfg.lease_secs) });
        if reg.entries.contains_key(id) {
            reg.last_used.insert(id.to_string(), now);
            if reg.opened.contains(id) {
                reg.reusable.remove(id);
                reg.opened_by.insert(id.to_string(), session);
            }
        }
        Ok(())
    }

    pub(super) fn set_session_group(&self, session: u64, raw: &str, move_existing: bool) -> Option<String> {
        let title = sanitize_group_name(raw)?;
        let now = Instant::now();
        let should_move = {
            let mut groups = lock_or_recover(&self.session_groups);
            let prev = groups.remove(&session);
            let mut retired = prev.as_ref().map(|p| p.retired.clone()).unwrap_or_default();
            retired.retain(|k, _| !k.eq_ignore_ascii_case(&title));
            let should_move = move_existing || prev.as_ref().is_some_and(|p| !p.explicit && !p.title.eq_ignore_ascii_case(&title));
            if let Some(p) = &prev
                && !p.title.eq_ignore_ascii_case(&title)
            {
                retired.insert(p.title.clone(), p.touched_at);
            }
            groups.insert(session, SessionGroup { title: title.clone(), explicit: true, touched_at: now, retired });
            should_move
        };
        if should_move {
            self.move_session_user_tabs_to_group(session, &title);
        }
        Some(title)
    }

    pub(super) fn resolve_session_group(
        &self,
        session: u64,
        explicit_arg: Option<&str>,
        url_hint: Option<&str>,
        fallback_hint: Option<&str>,
    ) -> String {
        if let Some(raw) = explicit_arg
            && let Some(title) = self.set_session_group(session, raw, false)
        {
            return title;
        }
        let has_live_user_tab = {
            let reg = lock_or_recover(&self.reg);
            reg.opened_by.iter().any(|(id, s)| {
                *s == session
                    && reg.opened.contains(id)
                    && reg.entries.get(id).is_some_and(|i| i.kind == Kind::User)
            })
        };
        let now = Instant::now();
        let live = lock_or_recover(&self.live_sessions);
        let mut groups = lock_or_recover(&self.session_groups);
        let mut retired = HashMap::new();
        if let Some(existing) = groups.get_mut(&session) {
            if existing.explicit || has_live_user_tab {
                existing.touched_at = now;
                return existing.title.clone();
            }
            // Refresh auto-named groups once all agent-opened user tabs of a long-lived session have closed.
            let prev = groups.remove(&session).unwrap();
            retired = prev.retired;
            retired.insert(prev.title, prev.touched_at);
        }
        let client = live.get(&session).and_then(|c| humanize_client_name(c));
        let topic = fallback_hint
            .and_then(sanitize_group_name)
            .or_else(|| url_hint.and_then(host_label_from_url));
        let base = match (client, topic) {
            (Some(c), Some(t)) => clip_group_title(&format!("{c} · {t}"), GROUP_NAME_MAX_CHARS),
            (None, Some(t)) => clip_group_title(&t, GROUP_NAME_MAX_CHARS),
            (Some(c), None) => c,
            (None, None) => format!("Agent #{session}"),
        };
        let mut title = base.clone();
        let mut n = 2usize;
        while groups.iter().any(|(s, g)| *s != session && g.title.eq_ignore_ascii_case(&title)) {
            let suffix = format!(" ({n})");
            let max_base = GROUP_NAME_MAX_CHARS.saturating_sub(suffix.chars().count());
            title = format!("{}{suffix}", clip_group_title(&base, max_base));
            n += 1;
        }
        retired.retain(|k, _| !k.eq_ignore_ascii_case(&title));
        groups.insert(session, SessionGroup { title: title.clone(), explicit: false, touched_at: now, retired });
        title
    }

    fn move_session_user_tabs_to_group(&self, session: u64, group: &str) {
        let Some(drv) = self.running(Kind::User) else { return };
        let handles: Vec<String> = {
            let mut reg = lock_or_recover(&self.reg);
            let ids: Vec<String> = reg
                .opened_by
                .iter()
                .filter(|(_, s)| **s == session)
                .filter(|(id, _)| reg.opened.contains(*id))
                .filter(|(id, _)| reg.entries.get(*id).is_some_and(|i| i.kind == Kind::User))
                .map(|(id, _)| id.clone())
                .collect();
            let mut handles = Vec::with_capacity(ids.len());
            for id in ids {
                reg.tab_groups.insert(id.clone(), group.to_string());
                if let Some(info) = reg.entries.get(&id) {
                    handles.push(info.handle.clone());
                }
            }
            handles
        };
        for handle in handles {
            drv.assign_tab_group(&handle, group, true);
        }
    }

    pub(super) fn close_unused_tab_groups(&self, candidates: Vec<String>) {
        if candidates.is_empty() {
            return;
        }
        let Some(drv) = self.running(Kind::User) else { return };
        let live_tab_groups: Vec<String> = {
            let reg = lock_or_recover(&self.reg);
            reg.tab_groups.values().cloned().collect()
        };
        let live_session_groups: Vec<String> = {
            let groups = lock_or_recover(&self.session_groups);
            groups.values().map(|g| g.title.clone()).collect()
        };
        let mut seen: Vec<String> = Vec::new();
        for title in candidates {
            if seen.iter().any(|s| s.eq_ignore_ascii_case(&title)) {
                continue;
            }
            if live_tab_groups.iter().any(|g| g.eq_ignore_ascii_case(&title))
                || live_session_groups.iter().any(|g| g.eq_ignore_ascii_case(&title))
            {
                continue;
            }
            seen.push(title.clone());
            drv.close_tab_group(&title);
        }
    }

    pub(super) fn reap_idle_session_groups(&self, ttl: Duration) {
        let now = Instant::now();
        let (active_user_sessions, live_tab_groups): (HashSet<u64>, Vec<String>) = {
            let reg = lock_or_recover(&self.reg);
            let sessions = reg
                .opened_by
                .iter()
                .filter(|(id, _)| reg.opened.contains(*id) && reg.entries.get(*id).is_some_and(|i| i.kind == Kind::User))
                .map(|(_, s)| *s)
                .collect();
            let tgs = reg.tab_groups.values().cloned().collect();
            (sessions, tgs)
        };
        let mut to_close: Vec<String> = Vec::new();
        {
            let mut groups = lock_or_recover(&self.session_groups);
            let stale_sessions: Vec<u64> = groups
                .iter()
                .filter(|(s, sg)| {
                    !active_user_sessions.contains(s) && now.saturating_duration_since(sg.touched_at) >= ttl
                })
                .map(|(s, _)| *s)
                .collect();
            for s in stale_sessions {
                if let Some(sg) = groups.remove(&s) {
                    to_close.push(sg.title);
                    to_close.extend(sg.retired.into_keys());
                }
            }
            for sg in groups.values_mut() {
                sg.retired.retain(|title, since| {
                    let keep = live_tab_groups.iter().any(|g| g.eq_ignore_ascii_case(title))
                        || now.saturating_duration_since(*since) < ttl;
                    if !keep {
                        to_close.push(title.clone());
                    }
                    keep
                });
            }
        }
        self.close_unused_tab_groups(to_close);
    }

    pub fn session_closed(&self, session: u64) {
        let owned_user: Vec<(String, TargetInfo)> = {
            let mut reg = lock_or_recover(&self.reg);
            let owned: Vec<String> = reg
                .opened_by
                .iter()
                .filter(|(_, s)| **s == session)
                .map(|(id, _)| id.clone())
                .collect();
            let mut user_tabs = Vec::new();
            for id in owned {
                reg.opened_by.remove(&id);
                if reg.opened.contains(&id)
                    && let Some(info) = reg.entries.get(&id).filter(|i| i.kind == Kind::User).cloned()
                {
                    reg.reusable.remove(&id);
                    user_tabs.push((id, info));
                }
            }
            user_tabs
        };
        lock_or_recover(&self.leases).retain(|_, l| l.session != session);
        lock_or_recover(&self.baselines).retain(|(s, _), _| *s != session);
        lock_or_recover(&self.pixel_baselines).retain(|(s, _), _| *s != session);
        lock_or_recover(&self.err_cursors).retain(|(s, _), _| *s != session);
        lock_or_recover(&self.dl_cursors).retain(|(s, _, _), _| *s != session);
        lock_or_recover(&self.auth_grants).retain(|(s, _, _), _| *s != session);
        lock_or_recover(&self.upload_grants).retain(|(s, _, _), _| *s != session);
        lock_or_recover(&self.session_user_profile).remove(&session);
        lock_or_recover(&self.local_dirs).retain(|(s, _)| *s != session);
        for grants in [&self.session_sync_grants, &self.eval_grants] {
            lock_or_recover(grants).retain(|(s, _), _| *s != session);
        }
        lock_or_recover(&self.net_write_grants).retain(|(s, _, _), _| *s != session);
        lock_or_recover(&self.live_sessions).remove(&session);
        let closed_group = lock_or_recover(&self.session_groups).remove(&session);
        lock_or_recover(&self.captcha_sessions).remove(&session);
        self.skills.session_closed(session);
        self.close_session_user_tabs(owned_user);
        if let Some(sg) = closed_group {
            let mut candidates = vec![sg.title];
            candidates.extend(sg.retired.into_keys());
            self.close_unused_tab_groups(candidates);
        }
        self.trim_user_tab_pool();
    }

    pub fn session_opened(&self, session: u64, client: String) {
        lock_or_recover(&self.live_sessions).insert(session, client);
    }

    /// True while the user's browser has an active `DevToolsActivePort` CDP connection that would
    /// require another Allow click if dropped on idle exit.
    pub fn has_live_user_cdp(&self) -> bool {
        self.running(Kind::User).is_some_and(|d| d.has_live_user_cdp())
    }

    /// Cleanly shut down running drivers and flush persisted state before the master process exits.
    pub fn shutdown(&self) {
        self.graph.flush();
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
        let since = lock_or_recover(&self.err_cursors).get(&key).copied().unwrap_or(0);
        let (next, lines) = d.errors_since(handle, since);
        if next != since {
            lock_or_recover(&self.err_cursors).insert(key, next);
        }
        lines
    }

    fn take_downloads_for(&self, session: u64, info: &TargetInfo, d: &dyn Driver) -> Vec<String> {
        let kind = info.kind;
        if !matches!(kind, Kind::Tab | Kind::User | Kind::AppCdp) {
            return Vec::new();
        }
        let key = (session, kind, crate::web::bridge_profile(&info.handle));
        let since = lock_or_recover(&self.dl_cursors).get(&key).copied().unwrap_or(0);
        let (next, lines) = d.downloads_since(&info.handle, since);
        if next != since {
            lock_or_recover(&self.dl_cursors).insert(key, next);
        }
        lines
    }

    pub fn active_targets(&self) -> usize {
        lock_or_recover(&self.reg).entries.len()
    }

    /// Targets the master opened that still exist; the ones that went away are forgotten here.
    pub fn is_game_foreground(&self) -> bool {
        (self.foreground_blocker)(&self.cfg.games).is_some()
    }

    pub fn resource_cap_active(&self) -> bool {
        (self.resource_blocker)(&self.cfg.games).is_some()
    }

    pub fn held_targets(&self) -> usize {
        let held: Vec<(String, TargetInfo)> = {
            let reg = lock_or_recover(&self.reg);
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
            let reg = lock_or_recover(&self.reg);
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
        let primed = if all { None } else { lock_or_recover(&self.views).get_mut(id).and_then(|v| v.primed.take()) };
        let raw = match primed {
            Some(raw) => raw,
            None => d.snapshot(&info.handle, all)?,
        };
        let title = raw.title.clone();
        let loc = raw.location.clone();
        let r = lock_or_recover(&self.views).entry(id.to_string()).or_default().ingest(raw);
        if matches!(info.kind, Kind::Window | Kind::Session(_)) {
            let content_els = if crate::profile::is_pixel_only_tree(&r.1.elements) { 0 } else { r.1.elements.len() };
            self.profiles.record_uia(&info.app, content_els, false);
        }
        let mut reg = lock_or_recover(&self.reg);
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
        self.render_for_budget(session, id, rev, snap, force_full, Some(model::FULL_BUDGET_CHARS))
    }

    pub fn render_for_budget(
        &self,
        session: u64,
        id: &str,
        rev: u64,
        snap: &Snapshot,
        force_full: bool,
        max_chars: Option<usize>,
    ) -> String {
        let base = lock_or_recover(&self.baselines).get(&(session, id.to_string())).copied();
        let prev = if force_full {
            None
        } else {
            base.and_then(|b| lock_or_recover(&self.views).get(id).and_then(|v| v.get(b)).map(|s| (b, s)))
        };
        lock_or_recover(&self.baselines).insert((session, id.to_string()), rev);
        match prev {
            Some((b, p)) => model::format_delta(id, b, rev, &model::diff(&p, snap), snap),
            None => model::format_full_budget(id, rev, snap, max_chars),
        }
    }

    pub fn key_of(&self, id: &str, element: u32) -> Result<String, String> {
        lock_or_recover(&self.views)
            .get(id)
            .and_then(|v| v.ids.key_of(element).map(str::to_string))
            .ok_or_else(|| format!("element [{element}] is unknown on {id}; observe again"))
    }

    pub fn locator_of(&self, id: &str, element: u32) -> Option<String> {
        if let Some(l) = lock_or_recover(&self.views).get(id).and_then(|v| v.locators.get(&element).cloned()) {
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
        Ok(Some(lock_or_recover(&self.views).entry(id.to_string()).or_default().ids.id_for(&key)))
    }

    /// Replace `{{key:...}}` element references from drivers with the ids the model knows.
    fn map_keys(&self, id: &str, msg: String) -> String {
        if !msg.contains("{{key:") {
            return msg;
        }
        let views = lock_or_recover(&self.views);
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
        lock_or_recover(&self.views).get(id).and_then(|v| v.get(rev))
    }
}

const GROUP_NAME_MAX_CHARS: usize = 36;

fn clip_group_title(title: &str, limit: usize) -> String {
    if title.chars().nth(limit).is_none() {
        return title.to_string();
    }
    let prefix: String = title.chars().take(limit.saturating_sub(1)).collect();
    format!("{}…", prefix.trim_end())
}

fn sanitize_group_name(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(clip_group_title(trimmed, GROUP_NAME_MAX_CHARS))
}

fn humanize_client_name(raw: &str) -> Option<String> {
    let cleaned = sanitize_group_name(raw)?;
    let low = cleaned.to_ascii_lowercase();
    for (needle, label) in [
        ("antigravity", "Antigravity"),
        ("claude", "Claude"),
        ("codex", "Codex"),
        ("cursor", "Cursor"),
        ("windsurf", "Windsurf"),
        ("cline", "Cline"),
        ("copilot", "Copilot"),
    ] {
        if low.contains(needle) {
            return Some(label.to_string());
        }
    }
    let mut base = cleaned.as_str();
    for suffix in ["-client", "_client", "-mcp", "_mcp"] {
        if base.len() > suffix.len() && low.ends_with(suffix) {
            base = &base[..base.len() - suffix.len()];
            break;
        }
    }
    let base = base.trim_matches(|c: char| c.is_whitespace() || c == '-' || c == '_');
    if base.is_empty() {
        return None;
    }
    let mut s = model::clip(base, 20);
    if s.chars().all(|c| !c.is_ascii_uppercase())
        && let Some(first) = s.chars().next()
        && first.is_ascii_lowercase()
    {
        s = format!("{}{}", first.to_ascii_uppercase(), &s[first.len_utf8()..]);
    }
    Some(s)
}

fn host_label_from_url(url: &str) -> Option<String> {
    let host = crate::net::host_of(url)?;
    if matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1") {
        return Some("localhost".to_string());
    }
    let mut label = host.as_str();
    for prefix in ["www.", "m.", "mobile.", "web."] {
        if let Some(rest) = label.strip_prefix(prefix)
            && rest.contains('.')
        {
            label = rest;
            break;
        }
    }
    Some(model::clip(label, 28))
}

#[cfg(test)]
pub mod tests;

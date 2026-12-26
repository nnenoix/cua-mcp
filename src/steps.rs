//! `act` steps: parsed once at the boundary from the flat JSON object the model sends.

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Click,
    DblClick,
    RClick,
    MClick,
    Hover,
    Drag,
    MouseDown,
    MouseUp,
    Type,
    Key,
    KeyDown,
    KeyUp,
    Scroll,
    Select,
    Navigate,
    WaitFor,
    Assert,
    Read,
    Clipboard,
    Eval,
    Parse,
}

impl Op {
    pub const ALL: [&'static str; 21] = [
        "click", "dblclick", "rclick", "mclick", "hover", "drag", "mouse_down", "mouse_up", "type", "key", "key_down",
        "key_up", "scroll", "select", "navigate", "wait_for", "assert", "read", "clipboard", "eval", "parse",
    ];

    fn parse(s: &str) -> Option<Op> {
        Some(match s {
            "click" => Op::Click,
            "dblclick" => Op::DblClick,
            "rclick" => Op::RClick,
            "mclick" => Op::MClick,
            "hover" => Op::Hover,
            "drag" => Op::Drag,
            "mouse_down" => Op::MouseDown,
            "mouse_up" => Op::MouseUp,
            "type" => Op::Type,
            "key" => Op::Key,
            "key_down" => Op::KeyDown,
            "key_up" => Op::KeyUp,
            "scroll" => Op::Scroll,
            "select" => Op::Select,
            "navigate" => Op::Navigate,
            "wait_for" => Op::WaitFor,
            "assert" => Op::Assert,
            "read" => Op::Read,
            "clipboard" => Op::Clipboard,
            "eval" => Op::Eval,
            "parse" => Op::Parse,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        Self::ALL[self as usize]
    }
}

/// Where a pointer step lands.
#[derive(Clone, Debug, PartialEq)]
pub enum Point {
    Element(u32),
    /// An element found by its visible name when the step runs (survives re-renders).
    Named(String),
    /// Canonical client-area physical pixels (as reported by `vision`).
    Pixel(f64, f64),
}

/// An element a step works on: by id from observe, or by name resolved at run time.
#[derive(Clone, Debug, PartialEq)]
pub enum ElemRef {
    Id(u32),
    Name(String),
}

impl ElemRef {
    pub fn point(&self) -> Point {
        match self {
            ElemRef::Id(i) => Point::Element(*i),
            ElemRef::Name(n) => Point::Named(n.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expect {
    Text(String),
    NoText(String),
    Url(String),
    Title(String),
    Exists(u32),
    Gone(u32),
    Value(u32, String),
    Changed,
    PixelChanged(Option<crate::vision::Region>),
}

impl Expect {
    pub fn parse(s: &str) -> Result<Expect, String> {
        let s = s.trim();
        if s == "changed" {
            return Ok(Expect::Changed);
        }
        if s == "pixel_changed" {
            return Ok(Expect::PixelChanged(None));
        }
        let (kind, arg) = s.split_once(':').ok_or_else(|| {
            format!("expect '{s}': use text:, notext:, url:, title:, exists:, gone:, value:<id>=, changed, pixel_changed, pixel:x,y,w,h")
        })?;
        let id = |a: &str| -> Result<u32, String> {
            a.trim().trim_start_matches('[').trim_end_matches(']').parse::<u32>().map_err(|_| format!("expect '{s}': bad id"))
        };
        Ok(match kind {
            "text" => Expect::Text(arg.to_string()),
            "notext" => Expect::NoText(arg.to_string()),
            "url" => Expect::Url(arg.to_string()),
            "title" => Expect::Title(arg.to_string()),
            "exists" => Expect::Exists(id(arg)?),
            "gone" => Expect::Gone(id(arg)?),
            "value" => {
                let (i, v) = arg.split_once('=').ok_or_else(|| format!("expect '{s}': value:<id>=<text>"))?;
                Expect::Value(id(i)?, v.to_string())
            }
            "pixel" => Expect::PixelChanged(Some(crate::vision::parse_region(arg)?)),
            _ => return Err(format!("expect '{s}': unknown kind '{kind}'")),
        })
    }
}

/// The condition in a `wait_for` text: a predicate of the `expect` grammar, else the literal page text.
/// A space after the colon ("value: 5") marks page text.
fn wait_text_cond(text: &str) -> Result<Expect, String> {
    let s = text.trim();
    let literal = || Expect::Text(text.to_string());
    if matches!(s, "changed" | "pixel_changed") {
        return Expect::parse(s);
    }
    let Some((kind, arg)) = s.split_once(':').filter(|(_, a)| !a.is_empty() && !a.starts_with(char::is_whitespace)) else {
        return Ok(literal());
    };
    Ok(match kind {
        "exists" | "gone" if arg.starts_with("css=") => {
            return Err(format!("wait_for '{s}': {kind}: takes an element id from observe or a visible label, not CSS"));
        }
        "exists" => Expect::parse(s).unwrap_or_else(|_| Expect::Text(arg.to_string())),
        "gone" => Expect::parse(s).unwrap_or_else(|_| Expect::NoText(arg.to_string())),
        "text" | "notext" | "url" | "title" | "value" | "pixel" => Expect::parse(s).unwrap_or_else(|_| literal()),
        _ => literal(),
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

impl Mods {
    pub fn is_empty(self) -> bool {
        !self.ctrl && !self.alt && !self.shift && !self.meta
    }

    /// Parse modifier-only strings such as "Ctrl", "Shift", "Ctrl+Shift", "Alt+Win".
    pub fn parse(s: &str) -> Result<Mods, String> {
        let mut mods = Mods::default();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(mods);
        }
        for part in trimmed.split('+').map(str::trim).filter(|p| !p.is_empty()) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mods.ctrl = true,
                "alt" => mods.alt = true,
                "shift" => mods.shift = true,
                "win" | "meta" | "cmd" | "super" => mods.meta = true,
                other => return Err(format!("modifier '{s}': unknown modifier '{other}' (use Ctrl, Shift, Alt, Win)")),
            }
        }
        Ok(mods)
    }

    pub fn format(self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.meta {
            parts.push("Win");
        }
        parts.join("+")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Chord {
    pub mods: Mods,
    /// Normalized key name: single character ("a", "1", "/") or a named key ("Enter", "F5", "ArrowDown").
    pub key: String,
}

const NAMED_KEYS: &[&str] = &[
    // Core & navigation
    "Enter", "Tab", "Escape", "Backspace", "Delete", "Insert", "Space", "Home", "End", "PageUp", "PageDown",
    "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "ContextMenu", "CapsLock", "PrintScreen", "Pause",
    "NumLock", "ScrollLock",
    // Function keys F1..F24
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
    "F13", "F14", "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
    // Standalone & Left/Right modifiers
    "Control", "ControlLeft", "ControlRight", "Shift", "ShiftLeft", "ShiftRight",
    "Alt", "AltLeft", "AltRight", "Meta", "MetaLeft", "MetaRight",
    // Numpad
    "Numpad0", "Numpad1", "Numpad2", "Numpad3", "Numpad4", "Numpad5", "Numpad6", "Numpad7", "Numpad8", "Numpad9",
    "NumpadMultiply", "NumpadAdd", "NumpadSubtract", "NumpadDecimal", "NumpadDivide", "NumpadEnter",
    // Media, Volume, Browser
    "AudioVolumeMute", "AudioVolumeDown", "AudioVolumeUp",
    "MediaTrackNext", "MediaTrackPrevious", "MediaStop", "MediaPlayPause",
    "BrowserBack", "BrowserForward", "BrowserRefresh", "BrowserStop", "BrowserSearch", "BrowserHome",
];

pub const MAX_KEY_REPEAT: usize = 200;

impl Chord {
    pub fn parse(s: &str) -> Result<Chord, String> {
        let s = if s == " " { "Space" } else { s.trim() };
        if s.is_empty() {
            return Err("key is empty".into());
        }
        // "+" alone, "Ctrl++", "Num+", or "Ctrl+Num+" end with a literal '+'.
        let mut parts: Vec<&str> = if s == "+" || s.eq_ignore_ascii_case("num+") {
            vec![s]
        } else if s.len() >= 5 && s.as_bytes()[s.len() - 5..].eq_ignore_ascii_case(b"+num+") {
            let mut p: Vec<&str> = s[..s.len() - 5].split('+').collect();
            p.push(&s[s.len() - 4..]);
            p
        } else {
            let mut p: Vec<&str> = s.split('+').collect();
            if s.ends_with("++") {
                p.pop();
                p.pop();
                p.push("+");
            }
            p
        };
        let key_part = parts.pop().unwrap_or_default();
        let mut mods = Mods::default();
        for m in parts {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mods.ctrl = true,
                "alt" => mods.alt = true,
                "shift" => mods.shift = true,
                "win" | "meta" | "cmd" | "super" => mods.meta = true,
                other => return Err(format!("key '{s}': unknown modifier '{other}'")),
            }
        }
        let key = normalize_key(key_part).ok_or_else(|| format!("key '{s}': unknown key '{key_part}'"))?;
        Ok(Chord { mods, key })
    }

    /// Parse a whitespace-separated sequence of chords with optional `*N` repeat counts (e.g.
    /// `"Ctrl+a Backspace"`, `"ArrowDown*5 Enter"`). Total expanded presses are capped at 200.
    pub fn parse_sequence(s: &str) -> Result<Vec<Chord>, String> {
        if s == " " {
            return Ok(vec![Chord::parse("Space")?]);
        }
        let tokens: Vec<&str> = s.split_ascii_whitespace().collect();
        if tokens.is_empty() {
            return Err("key is empty".into());
        }
        let mut out = Vec::new();
        for tok in tokens {
            let (chord_part, count) = if let Some((lhs, rhs)) = tok.rsplit_once('*')
                && !lhs.is_empty()
                && !rhs.is_empty()
                && rhs.chars().all(|c| c.is_ascii_digit())
            {
                let n: usize = rhs.parse().map_err(|_| format!("key '{tok}': bad repeat count"))?;
                if !(1..=MAX_KEY_REPEAT).contains(&n) {
                    return Err(format!("key '{tok}': repeat count must be 1..={MAX_KEY_REPEAT}"));
                }
                (lhs, n)
            } else {
                (tok, 1)
            };
            if out.len() + count > MAX_KEY_REPEAT {
                return Err(format!("key sequence exceeds {MAX_KEY_REPEAT} key presses"));
            }
            let chord = Chord::parse(chord_part)?;
            for _ in 0..count {
                out.push(chord.clone());
            }
        }
        Ok(out)
    }

    pub fn format(&self) -> String {
        let m = self.mods.format();
        if m.is_empty() { self.key.clone() } else { format!("{m}+{}", self.key) }
    }

    pub fn is_char(&self) -> bool {
        self.key.chars().count() == 1
    }
}

fn normalize_key(k: &str) -> Option<String> {
    if k.chars().count() == 1 {
        return Some(k.to_string());
    }
    let lower = k.to_ascii_lowercase();
    let alias = match lower.as_str() {
        "return" => "Enter",
        "esc" => "Escape",
        "del" => "Delete",
        "ins" => "Insert",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "pgup" => "PageUp",
        "pgdn" | "pagedn" => "PageDown",
        "bksp" => "Backspace",
        "menu" | "apps" => "ContextMenu",
        "spacebar" => "Space",
        "prtsc" | "prtscn" => "PrintScreen",
        // Standalone & Left/Right modifiers
        "ctrl" | "lctrl" => "ControlLeft",
        "rctrl" => "ControlRight",
        "lshift" => "ShiftLeft",
        "rshift" => "ShiftRight",
        "lalt" => "AltLeft",
        "ralt" | "altgr" => "AltRight",
        "win" | "lwin" | "super" | "cmd" => "MetaLeft",
        "rwin" => "MetaRight",
        // Numpad shorthand
        "num0" => "Numpad0",
        "num1" => "Numpad1",
        "num2" => "Numpad2",
        "num3" => "Numpad3",
        "num4" => "Numpad4",
        "num5" => "Numpad5",
        "num6" => "Numpad6",
        "num7" => "Numpad7",
        "num8" => "Numpad8",
        "num9" => "Numpad9",
        "nummul" | "num*" => "NumpadMultiply",
        "numadd" | "num+" => "NumpadAdd",
        "numsub" | "num-" => "NumpadSubtract",
        "numdec" | "num." => "NumpadDecimal",
        "numdiv" | "num/" => "NumpadDivide",
        "numenter" => "NumpadEnter",
        // Media / Volume / Browser shorthand
        "mute" | "volmute" | "volumemute" => "AudioVolumeMute",
        "voldown" | "volumedown" => "AudioVolumeDown",
        "volup" | "volumeup" => "AudioVolumeUp",
        "nexttrack" | "medianext" => "MediaTrackNext",
        "prevtrack" | "mediaprev" => "MediaTrackPrevious",
        "playpause" | "play" => "MediaPlayPause",
        _ => "",
    };
    if !alias.is_empty() {
        return Some(alias.to_string());
    }
    NAMED_KEYS.iter().find(|n| n.eq_ignore_ascii_case(k)).map(|n| n.to_string())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TypeMode {
    #[default]
    Insert,
    /// Per-character real keyDown/keyUp keystrokes (for terminals, games, JS key listeners).
    Keys,
    /// Read validated local file(s) and dispatch ClipboardEvent('paste') with DataTransfer.
    PasteFile,
    /// Read validated local file(s) and dispatch DragEvent('dragenter'/'dragover'/'drop') with DataTransfer.
    DropFile,
    /// Generate a strong password, save it to `%LOCALAPPDATA%\cua-mcp\passwords.json` for this host, and type it.
    GenPassword,
    /// Load the previously saved password for this host from `passwords.json` and type it.
    SavedPassword,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Click { at: Point, button: Button, count: u8, mods: Mods, warp: bool },
    Hover { at: Point, warp: bool },
    Drag {
        from: Point,
        to: Point,
        button: Button,
        mods: Mods,
        duration_ms: Option<u64>,
        relative: bool,
        path: Vec<(f64, f64)>,
        warp: bool,
    },
    MouseDown { at: Point, button: Button, mods: Mods, warp: bool },
    MouseUp { at: Point, button: Button, mods: Mods, warp: bool },
    /// `into: None` types at the current focus.
    Type { into: Option<ElemRef>, text: String, mode: TypeMode, clear: bool, submit: Option<Chord> },
    /// One or more chords pressed in sequence (supports `Ctrl+a Backspace` and `Backspace*10`).
    Key { chords: Vec<Chord> },
    KeyDown { chord: Chord },
    KeyUp { chord: Chord },
    /// Scroll an element into view, or wheel by pixels (optionally at a target element/point with mods).
    ScrollTo { at: ElemRef },
    Wheel { at: Option<Point>, dx: f64, dy: f64, mods: Mods },
    Select { at: ElemRef, option: String },
    Navigate { url: String },
    WaitFor { cond: Expect },
    /// Bounded settle / pause when `wait_for` is called with only `timeout_ms`.
    WaitSettle { ms: u64 },
    Assert { cond: Expect },
    Eval { code: String, key: Option<String> },
    /// Capture compact visible text of the current view (or a scoped container) mid-batch.
    Read { label: Option<String>, at: Option<Point> },
    /// Capture structured data before each optional page scroll.
    Parse { query: String, at: Option<Point>, up: bool },
    /// Read (`text: None`) or write (`text: Some(...)`) the isolated session clipboard (with optional `paste`).
    Clipboard { text: Option<String>, paste: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

pub const MAX_REPEAT: u32 = 25;

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub op: Op,
    pub action: Action,
    pub timeout_ms: Option<u64>,
    pub expect: Option<Expect>,
    /// Optional per-step target override for multi-target `act` batches.
    pub target_id: Option<String>,
    /// Run step only when current visible text / labels contain this substring.
    pub if_text: Option<String>,
    /// Run step only when current visible text / labels do NOT contain this substring.
    pub if_not_text: Option<String>,
    /// Continue batch instead of failing when this step fails (except security/cancel refusals).
    pub optional: bool,
    /// Bounded repeat count (`1..=MAX_REPEAT`), optionally paired with `until`.
    pub repeat: Option<u32>,
    /// Stop repeating once this condition holds (checked before state loops, after transition loops).
    pub until: Option<Expect>,
}

impl Step {
    /// Element ids the step depends on (checked against stale revs).
    pub fn ids(&self) -> Vec<u32> {
        let mut v = Vec::new();
        match &self.action {
            Action::Click { at: Point::Element(id), .. }
            | Action::Hover { at: Point::Element(id), .. }
            | Action::MouseDown { at: Point::Element(id), .. }
            | Action::MouseUp { at: Point::Element(id), .. }
            | Action::Wheel { at: Some(Point::Element(id)), .. }
            | Action::Parse { at: Some(Point::Element(id)), .. }
            | Action::Read { at: Some(Point::Element(id)), .. } => v.push(*id),
            Action::Drag { from, to, .. } => {
                if let Point::Element(id) = from {
                    v.push(*id);
                }
                if let Point::Element(id) = to {
                    v.push(*id);
                }
            }
            Action::Type { into: Some(ElemRef::Id(id)), .. }
            | Action::ScrollTo { at: ElemRef::Id(id) }
            | Action::Select { at: ElemRef::Id(id), .. } => v.push(*id),
            _ => {}
        }
        v
    }

    /// Every element id the step mentions, including inside expectations.
    pub fn all_ids(&self) -> Vec<u32> {
        let mut v = self.ids();
        let cond_id = |e: &Expect| match e {
            Expect::Exists(i) | Expect::Gone(i) | Expect::Value(i, _) => Some(*i),
            _ => None,
        };
        if let Action::WaitFor { cond } | Action::Assert { cond } = &self.action {
            v.extend(cond_id(cond));
        }
        if let Some(e) = &self.expect {
            v.extend(cond_id(e));
        }
        if let Some(u) = &self.until {
            v.extend(cond_id(u));
        }
        v
    }

    /// Element name the step resolves when it runs, if any.
    pub fn name_ref(&self) -> Option<&str> {
        match &self.action {
            Action::Click { at: Point::Named(n), .. }
            | Action::Hover { at: Point::Named(n), .. }
            | Action::Drag { from: Point::Named(n), .. }
            | Action::MouseDown { at: Point::Named(n), .. }
            | Action::MouseUp { at: Point::Named(n), .. }
            | Action::Wheel { at: Some(Point::Named(n)), .. }
            | Action::Parse { at: Some(Point::Named(n)), .. }
            | Action::Read { at: Some(Point::Named(n)), .. } => Some(n),
            Action::Type { into: Some(ElemRef::Name(n)), .. }
            | Action::ScrollTo { at: ElemRef::Name(n) }
            | Action::Select { at: ElemRef::Name(n), .. } => Some(n),
            _ => None,
        }
    }

    /// Destination element name for `drag`, if any.
    pub fn to_name_ref(&self) -> Option<&str> {
        match &self.action {
            Action::Drag { to: Point::Named(n), .. } => Some(n),
            _ => None,
        }
    }

    /// The option label a `select` step picks, if it is one.
    pub fn select_option(&self) -> Option<&str> {
        match &self.action {
            Action::Select { option, .. } => Some(option),
            _ => None,
        }
    }

    /// The same step with its primary name reference replaced by a resolved id.
    pub fn with_id(&self, id: u32) -> Step {
        let mut s = self.clone();
        match &mut s.action {
            Action::Click { at, .. } | Action::Hover { at, .. } | Action::MouseDown { at, .. } | Action::MouseUp { at, .. } => {
                if matches!(at, Point::Named(_)) {
                    *at = Point::Element(id);
                }
            }
            Action::Wheel { at: Some(at), .. } | Action::Parse { at: Some(at), .. } | Action::Read { at: Some(at), .. } => {
                if matches!(at, Point::Named(_)) {
                    *at = Point::Element(id);
                }
            }
            Action::Drag { from, .. } => {
                if matches!(from, Point::Named(_)) {
                    *from = Point::Element(id);
                }
            }
            Action::Type { into: Some(r), .. } | Action::ScrollTo { at: r } | Action::Select { at: r, .. } => {
                if matches!(r, ElemRef::Name(_)) {
                    *r = ElemRef::Id(id);
                }
            }
            _ => {}
        }
        s
    }

    /// The same step with its primary name reference replaced by a pixel coordinate (pull-based OCR grounding).
    pub fn with_pixel(&self, x: f64, y: f64) -> Step {
        let mut s = self.clone();
        match &mut s.action {
            Action::Click { at, .. } | Action::Hover { at, .. } | Action::MouseDown { at, .. } | Action::MouseUp { at, .. } => {
                if matches!(at, Point::Named(_)) {
                    *at = Point::Pixel(x, y);
                }
            }
            Action::Wheel { at: Some(at), .. } | Action::Parse { at: Some(at), .. } | Action::Read { at: Some(at), .. } => {
                if matches!(at, Point::Named(_)) {
                    *at = Point::Pixel(x, y);
                }
            }
            Action::Drag { from, .. } => {
                if matches!(from, Point::Named(_)) {
                    *from = Point::Pixel(x, y);
                }
            }
            _ => {}
        }
        s
    }

    /// The same step with its drag destination name reference replaced by a pixel coordinate.
    pub fn with_to_pixel(&self, x: f64, y: f64) -> Step {
        let mut s = self.clone();
        if let Action::Drag { to, .. } = &mut s.action
            && matches!(to, Point::Named(_))
        {
            *to = Point::Pixel(x, y);
        }
        s
    }

    /// The same step with its drag destination name reference replaced by a resolved id.
    pub fn with_to_id(&self, id: u32) -> Step {
        let mut s = self.clone();
        if let Action::Drag { to, .. } = &mut s.action
            && matches!(to, Point::Named(_))
        {
            *to = Point::Element(id);
        }
        s
    }

    pub fn uses_pixels(&self) -> bool {
        matches!(
            &self.action,
            Action::Click { at: Point::Pixel(..), .. }
                | Action::Hover { at: Point::Pixel(..), .. }
                | Action::MouseDown { at: Point::Pixel(..), .. }
                | Action::MouseUp { at: Point::Pixel(..), .. }
                | Action::Wheel { at: Some(Point::Pixel(..)), .. }
                | Action::Drag { from: Point::Pixel(..), .. }
                | Action::Drag { to: Point::Pixel(..), .. }
        )
    }
}

pub const MAX_STEPS: usize = 64;
pub const MAX_WAIT_FOR_TIMEOUT_MS: u64 = 600_000;
pub const MAX_TIMEOUT_MS: u64 = 120_000;

fn get_str(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

fn get_num(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64)
}

fn get_id_field(v: &Value, field: &str) -> Result<Option<u32>, String> {
    match v.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => {
            if let Some(n) = x.as_u64() {
                return u32::try_from(n).map(Some).map_err(|_| format!("{field} too large"));
            }
            if let Some(s) = x.as_str() {
                return s.trim().trim_start_matches('[').trim_end_matches(']').parse().map(Some).map_err(|_| format!("bad {field} '{s}'"));
            }
            Err(format!("{field} must be an integer"))
        }
    }
}

fn get_id(v: &Value) -> Result<Option<u32>, String> {
    get_id_field(v, "id")
}

fn elem(v: &Value) -> Result<Option<ElemRef>, String> {
    if let Some(id) = get_id(v)? {
        return Ok(Some(ElemRef::Id(id)));
    }
    Ok(get_str(v, "name").filter(|n| !n.trim().is_empty()).map(ElemRef::Name))
}

fn point(v: &Value, op: &str) -> Result<Point, String> {
    if let Some(r) = elem(v)? {
        return Ok(r.point());
    }
    match (get_num(v, "x"), get_num(v, "y")) {
        (Some(x), Some(y)) if x >= 0.0 && y >= 0.0 => Ok(Point::Pixel(x, y)),
        (Some(_), Some(_)) => Err(format!("{op}: x,y must be >= 0")),
        _ => Err(format!("{op} needs id, name or x,y")),
    }
}

fn to_point(v: &Value, op: &str) -> Result<Point, String> {
    if let Some(id) = get_id_field(v, "to_id")? {
        return Ok(Point::Element(id));
    }
    if let Some(name) = get_str(v, "to_name").filter(|n| !n.trim().is_empty()) {
        return Ok(Point::Named(name));
    }
    match (get_num(v, "to_x"), get_num(v, "to_y")) {
        (Some(x), Some(y)) if x >= 0.0 && y >= 0.0 => Ok(Point::Pixel(x, y)),
        (Some(_), Some(_)) => Err(format!("{op}: to_x,to_y must be >= 0")),
        _ => Err(format!("{op} needs destination to_id, to_name or to_x,to_y")),
    }
}

fn parse_button(text: Option<&str>) -> Result<Button, String> {
    match text.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("left") => Ok(Button::Left),
        Some("right") => Ok(Button::Right),
        Some("middle") => Ok(Button::Middle),
        Some("back" | "x1" | "xbutton1") => Ok(Button::Back),
        Some("forward" | "x2" | "xbutton2") => Ok(Button::Forward),
        Some(other) => Err(format!("unknown mouse button '{other}' (left, right, middle, back, forward)")),
    }
}

fn parse_drag_key(key: Option<&str>) -> Result<(Mods, bool, bool), String> {
    let mut mods = Mods::default();
    let mut relative = false;
    let mut warp = false;
    let Some(raw) = key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((mods, false, false));
    };
    for part in raw.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods.ctrl = true,
            "alt" => mods.alt = true,
            "shift" => mods.shift = true,
            "win" | "meta" | "cmd" | "super" => mods.meta = true,
            "rel" | "relative" => relative = true,
            "warp" => warp = true,
            other => return Err(format!("drag key '{raw}': unknown option '{other}' (use Ctrl, Shift, Alt, Win, rel, warp)")),
        }
    }
    Ok((mods, relative, warp))
}

fn parse_drag_path(v: &Value) -> Result<Vec<(f64, f64)>, String> {
    let Some(raw) = v.get("path") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let arr = raw.as_array().ok_or("drag path must be an array of [x, y] points")?;
    if arr.len() < 2 || arr.len() > 256 {
        return Err("drag path must have 2..=256 points".into());
    }
    let mut out = Vec::with_capacity(arr.len());
    for (idx, pt) in arr.iter().enumerate() {
        let pair = pt.as_array().ok_or_else(|| format!("drag path[{}]: expected [x, y]", idx))?;
        if pair.len() != 2 {
            return Err(format!("drag path[{}]: expected [x, y]", idx));
        }
        let (Some(x), Some(y)) = (pair[0].as_f64(), pair[1].as_f64()) else {
            return Err(format!("drag path[{}]: coordinates must be numbers", idx));
        };
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return Err(format!("drag path[{}]: coordinates must be >= 0", idx));
        }
        out.push((x, y));
    }
    Ok(out)
}

/// Parse `click`'s `key` (and optional `text` button): modifiers plus optional `triple`, `back`, `forward`, `warp`.
fn parse_click_opts(
    base_button: Button,
    base_count: u8,
    text: Option<&str>,
    key: Option<&str>,
) -> Result<(Button, u8, Mods, bool), String> {
    let mut button = match text.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) if base_button == Button::Left => parse_button(Some(t))?,
        _ => base_button,
    };
    let mut count = base_count;
    let mut mods = Mods::default();
    let mut warp = false;
    let Some(raw) = key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((button, count, mods, false));
    };
    for part in raw.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods.ctrl = true,
            "alt" => mods.alt = true,
            "shift" => mods.shift = true,
            "win" | "meta" | "cmd" | "super" => mods.meta = true,
            "triple" | "3" => count = 3,
            "double" | "2" => count = 2,
            "back" | "x1" | "xbutton1" => button = Button::Back,
            "forward" | "x2" | "xbutton2" => button = Button::Forward,
            "middle" => button = Button::Middle,
            "right" => button = Button::Right,
            "warp" => warp = true,
            other => return Err(format!("click key '{raw}': unknown option '{other}' (use Ctrl, Shift, Alt, Win, triple, back, forward, warp)")),
        }
    }
    Ok((button, count, mods, warp))
}

fn parse_mouse_key(op: &str, key: Option<&str>) -> Result<(Mods, bool), String> {
    let mut mods = Mods::default();
    let mut warp = false;
    let Some(raw) = key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((mods, false));
    };
    for part in raw.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods.ctrl = true,
            "alt" => mods.alt = true,
            "shift" => mods.shift = true,
            "win" | "meta" | "cmd" | "super" => mods.meta = true,
            "warp" => warp = true,
            other => return Err(format!("{op} key '{raw}': unknown option '{other}' (use Ctrl, Shift, Alt, Win, warp)")),
        }
    }
    Ok((mods, warp))
}

fn parse_hover_key(key: Option<&str>) -> Result<bool, String> {
    let Some(raw) = key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    if raw.eq_ignore_ascii_case("warp") {
        Ok(true)
    } else {
        Err(format!("hover key '{raw}': unknown option (only 'warp' is supported)"))
    }
}

/// Parse `type`'s optional `key`: supports `keys` (per-char keystrokes), `clear` (select-all+delete),
/// `gen_password` / `saved_password` (host password generator/store), `paste_file` / `drop_file`
/// (DataTransfer upload), and/or a trailing chord (`Enter`, `Tab`, `clear+Enter`).
fn parse_type_key(key: Option<&str>) -> Result<(TypeMode, bool, Option<Chord>), String> {
    let Some(raw) = key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((TypeMode::Insert, false, None));
    };
    let mut mode = TypeMode::Insert;
    let mut clear = false;
    let mut submit: Option<Chord> = None;
    for tok in raw.split_ascii_whitespace() {
        let mut rest = tok;
        loop {
            let lower = rest.to_ascii_lowercase();
            if lower == "clear" {
                clear = true;
                rest = "";
                break;
            } else if lower == "keys" {
                if !matches!(mode, TypeMode::Insert | TypeMode::Keys) {
                    return Err(format!("type key '{raw}': cannot combine keys with {mode:?}"));
                }
                mode = TypeMode::Keys;
                rest = "";
                break;
            } else if lower == "gen_password" {
                mode = TypeMode::GenPassword;
                rest = "";
                break;
            } else if lower == "saved_password" {
                mode = TypeMode::SavedPassword;
                rest = "";
                break;
            } else if lower == "paste_file" {
                mode = TypeMode::PasteFile;
                rest = "";
                break;
            } else if lower == "drop_file" {
                mode = TypeMode::DropFile;
                rest = "";
                break;
            } else if let Some(after) = lower.strip_prefix("clear+") {
                clear = true;
                rest = &rest[rest.len() - after.len()..];
            } else if let Some(after) = lower.strip_prefix("keys+") {
                mode = TypeMode::Keys;
                rest = &rest[rest.len() - after.len()..];
            } else if let Some(after) = lower.strip_prefix("gen_password+") {
                mode = TypeMode::GenPassword;
                rest = &rest[rest.len() - after.len()..];
            } else if let Some(after) = lower.strip_prefix("saved_password+") {
                mode = TypeMode::SavedPassword;
                rest = &rest[rest.len() - after.len()..];
            } else {
                break;
            }
        }
        if !rest.is_empty() {
            if submit.is_some() {
                return Err(format!("type key '{raw}': only one trailing submit key is allowed"));
            }
            submit = Some(Chord::parse(rest)?);
        }
    }
    if matches!(mode, TypeMode::PasteFile | TypeMode::DropFile) && (clear || submit.is_some()) {
        return Err(format!("type key '{raw}': paste_file/drop_file cannot be combined with clear or submit key"));
    }
    Ok((mode, clear, submit))
}

pub fn parse_step(v: &Value) -> Result<Step, String> {
    let op_s = get_str(v, "op").ok_or("step needs op")?;
    let op = Op::parse(&op_s).ok_or_else(|| format!("unknown op '{op_s}' (ops: {})", Op::ALL.join(", ")))?;
    let text = get_str(v, "text");
    let key = get_str(v, "key");
    let target_id = get_str(v, "target_id").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let timeout_ms = v.get("timeout_ms").and_then(Value::as_u64).map(|t| t.min(if op == Op::WaitFor { MAX_WAIT_FOR_TIMEOUT_MS } else { MAX_TIMEOUT_MS }));
    let expect = match get_str(v, "expect") {
        Some(e) if !e.trim().is_empty() => Some(Expect::parse(&e)?),
        _ => None,
    };
    let if_text = get_str(v, "if_text").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let if_not_text = get_str(v, "if_not_text").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let optional = v.get("optional").and_then(Value::as_bool).unwrap_or(false);
    let until = match get_str(v, "until") {
        Some(u) if !u.trim().is_empty() => Some(Expect::parse(&u)?),
        _ => None,
    };
    let repeat = match v.get("repeat") {
        None | Some(Value::Null) => None,
        Some(n) => {
            let r = n.as_u64().ok_or_else(|| format!("repeat must be an integer in 1..={MAX_REPEAT}"))?;
            if r == 0 || r > MAX_REPEAT as u64 {
                return Err(format!("repeat must be in 1..={MAX_REPEAT}"));
            }
            Some(r as u32)
        }
    };
    let mk_step = |action: Action, expect_override: Option<Expect>| Step {
        op,
        action,
        timeout_ms,
        expect: expect_override,
        target_id: target_id.clone(),
        if_text: if_text.clone(),
        if_not_text: if_not_text.clone(),
        optional,
        repeat,
        until: until.clone(),
    };
    let mods = || match key.as_deref() {
        Some(k) if !k.trim().is_empty() => Mods::parse(k),
        _ => Ok(Mods::default()),
    };
    let need_text = |what: &str| text.clone().ok_or_else(|| format!("{op_s} needs text ({what})"));
    let action = match op {
        Op::Click => {
            let (button, count, mods, warp) = parse_click_opts(Button::Left, 1, text.as_deref(), key.as_deref())?;
            Action::Click { at: point(v, &op_s)?, button, count, mods, warp }
        }
        Op::DblClick => {
            let (button, count, mods, warp) = parse_click_opts(Button::Left, 2, text.as_deref(), key.as_deref())?;
            Action::Click { at: point(v, &op_s)?, button, count, mods, warp }
        }
        Op::RClick => {
            let (mods, warp) = parse_mouse_key(&op_s, key.as_deref())?;
            Action::Click { at: point(v, &op_s)?, button: Button::Right, count: 1, mods, warp }
        }
        Op::MClick => {
            let (mods, warp) = parse_mouse_key(&op_s, key.as_deref())?;
            Action::Click { at: point(v, &op_s)?, button: Button::Middle, count: 1, mods, warp }
        }
        Op::Hover => Action::Hover { at: point(v, &op_s)?, warp: parse_hover_key(key.as_deref())? },
        Op::Drag => {
            let (mods, relative, warp) = parse_drag_key(key.as_deref())?;
            let path = parse_drag_path(v)?;
            let (from, to) = if !path.is_empty() {
                let first = path[0];
                let last = *path.last().unwrap();
                (Point::Pixel(first.0, first.1), Point::Pixel(last.0, last.1))
            } else if relative {
                let from = point(v, &op_s)?;
                let dx = get_num(v, "to_x").unwrap_or(0.0);
                let dy = get_num(v, "to_y").unwrap_or(0.0);
                if dx == 0.0 && dy == 0.0 {
                    return Err("relative drag needs nonzero to_x or to_y delta".into());
                }
                (from, Point::Pixel(dx, dy))
            } else {
                (point(v, &op_s)?, to_point(v, &op_s)?)
            };
            Action::Drag {
                from,
                to,
                button: parse_button(text.as_deref())?,
                mods,
                duration_ms: timeout_ms.filter(|_| expect.is_none()).map(|t| t.clamp(40, 3_000)),
                relative,
                path,
                warp,
            }
        }
        Op::MouseDown => {
            let (mods, warp) = parse_mouse_key(&op_s, key.as_deref())?;
            Action::MouseDown { at: point(v, &op_s)?, button: parse_button(text.as_deref())?, mods, warp }
        }
        Op::MouseUp => {
            let (mods, warp) = parse_mouse_key(&op_s, key.as_deref())?;
            Action::MouseUp { at: point(v, &op_s)?, button: parse_button(text.as_deref())?, mods, warp }
        }
        Op::Type => {
            let (mode, clear, submit) = parse_type_key(key.as_deref())?;
            let value = match mode {
                TypeMode::GenPassword | TypeMode::SavedPassword => text.unwrap_or_default(),
                _ => need_text("what to type")?,
            };
            Action::Type { into: elem(v)?, text: value, mode, clear, submit }
        }
        Op::Key => Action::Key {
            chords: Chord::parse_sequence(&key.ok_or("key op needs key, e.g. Enter, Ctrl+S, or Backspace*5")?)?,
        },
        Op::KeyDown => Action::KeyDown {
            chord: Chord::parse(&key.ok_or("key_down op needs key, e.g. Shift, w, or ControlLeft")?)?,
        },
        Op::KeyUp => Action::KeyUp {
            chord: Chord::parse(&key.ok_or("key_up op needs key, e.g. Shift, w, or ControlLeft")?)?,
        },
        Op::Scroll => {
            let m = mods()?;
            let (ox, oy) = (get_num(v, "x"), get_num(v, "y"));
            let (tx, ty) = (get_num(v, "to_x"), get_num(v, "to_y"));
            match elem(v)? {
                Some(at) => {
                    let dx = tx.or(ox).unwrap_or(0.0);
                    let dy = ty.or(oy).unwrap_or(0.0);
                    if dx != 0.0 || dy != 0.0 {
                        Action::Wheel { at: Some(at.point()), dx, dy, mods: m }
                    } else {
                        Action::ScrollTo { at }
                    }
                }
                None if tx.is_some() || ty.is_some() => {
                    let px = ox.ok_or("targeted pixel scroll needs x,y position and to_x/to_y wheel deltas")?;
                    let py = oy.ok_or("targeted pixel scroll needs x,y position and to_x/to_y wheel deltas")?;
                    if px < 0.0 || py < 0.0 {
                        return Err("scroll: x,y position must be >= 0".into());
                    }
                    let dx = tx.unwrap_or(0.0);
                    let dy = ty.unwrap_or(0.0);
                    if dx == 0.0 && dy == 0.0 {
                        return Err("scroll needs nonzero to_x or to_y wheel delta".into());
                    }
                    Action::Wheel { at: Some(Point::Pixel(px, py)), dx, dy, mods: m }
                }
                None => {
                    let dx = ox.unwrap_or(0.0);
                    let dy = oy.unwrap_or(0.0);
                    if dx == 0.0 && dy == 0.0 {
                        return Err("scroll needs id, or y/x wheel pixels (y>0 scrolls down)".into());
                    }
                    Action::Wheel { at: None, dx, dy, mods: m }
                }
            }
        }
        Op::Select => Action::Select {
            at: elem(v)?.ok_or("select needs id or name")?,
            option: need_text("option label")?,
        },
        Op::Navigate => Action::Navigate {
            url: text
                .or_else(|| get_str(v, "url"))
                .ok_or_else(|| "navigate needs text (url, back, forward or reload)".to_string())?,
        },
        Op::WaitFor => {
            let cond = if let Some(e) = &expect {
                e.clone()
            } else if let Some(id) = get_id(v)? {
                Expect::Exists(id)
            } else if let Some(t) = text.as_ref().filter(|s| !s.trim().is_empty()) {
                wait_text_cond(t)?
            } else if let Some(n) = get_str(v, "name").filter(|s| !s.trim().is_empty()) {
                Expect::Text(n)
            } else if let Some(ms) = timeout_ms {
                return Ok(mk_step(Action::WaitSettle { ms }, None));
            } else {
                return Err("wait_for needs text, name, id, expect or timeout_ms".into());
            };
            return Ok(mk_step(Action::WaitFor { cond }, None));
        }
        Op::Assert => {
            let cond = expect.clone().ok_or("assert needs expect")?;
            return Ok(mk_step(Action::Assert { cond }, None));
        }
        Op::Eval => Action::Eval {
            code: text.filter(|v| !v.trim().is_empty()).ok_or("eval needs JavaScript in text")?,
            key: key.filter(|v| !v.trim().is_empty()),
        },
        Op::Parse => {
            let at = if ["id", "name", "x", "y"].iter().any(|k| !v[k].is_null()) {
                Some(point(v, &op_s)?)
            } else { None };
            let up = match key.as_deref().unwrap_or("").trim().to_ascii_lowercase().as_str() {
                "" | "down" | "pagedown" | "pgdn" | "arrowdown" => false,
                "up" | "pageup" | "pgup" | "arrowup" => true,
                _ => return Err("parse key must be down, up, PageDown or PageUp".into()),
            };
            let query = text.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "items".into());
            Action::Parse { query, at, up }
        }
        Op::Read => {
            let at = if let Some(r) = elem(v)? {
                Some(r.point())
            } else {
                match (get_num(v, "x"), get_num(v, "y")) {
                    (Some(x), Some(y)) if x >= 0.0 && y >= 0.0 => Some(Point::Pixel(x, y)),
                    (Some(_), Some(_)) => return Err("read: x,y must be >= 0".into()),
                    _ => None,
                }
            };
            Action::Read { label: text.filter(|s| !s.trim().is_empty()), at }
        }
        Op::Clipboard => Action::Clipboard {
            text,
            paste: key.as_deref().is_some_and(|k| k.trim().eq_ignore_ascii_case("paste")),
        },
    };
    Ok(mk_step(action, expect))
}

pub fn parse_steps(v: &Value) -> Result<Vec<Step>, String> {
    let arr = v.as_array().ok_or("steps must be an array")?;
    if arr.is_empty() {
        return Err("steps is empty".into());
    }
    if arr.len() > MAX_STEPS {
        return Err(format!("too many steps ({} > {MAX_STEPS})", arr.len()));
    }
    arr.iter()
        .enumerate()
        .map(|(i, s)| parse_step(s).map_err(|e| format!("step {}: {e}", i + 1)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn click_by_id_or_pixels() {
        let s = parse_step(&json!({"op":"click","id":12})).unwrap();
        assert_eq!(s.action, Action::Click { at: Point::Element(12), button: Button::Left, count: 1, mods: Mods::default(), warp: false });
        let s = parse_step(&json!({"op":"click","x":10.5,"y":20})).unwrap();
        assert_eq!(s.action, Action::Click { at: Point::Pixel(10.5, 20.0), button: Button::Left, count: 1, mods: Mods::default(), warp: false });
        assert!(s.uses_pixels());
        let s = parse_step(&json!({"op":"click","id":4,"key":"Ctrl+Shift"})).unwrap();
        assert_eq!(
            s.action,
            Action::Click {
                at: Point::Element(4),
                button: Button::Left,
                count: 1,
                mods: Mods { ctrl: true, shift: true, ..Mods::default() },
                warp: false,
            }
        );
        let s = parse_step(&json!({"op":"click","id":4,"key":"triple"})).unwrap();
        assert_eq!(s.action, Action::Click { at: Point::Element(4), button: Button::Left, count: 3, mods: Mods::default(), warp: false });
        let s = parse_step(&json!({"op":"click","id":4,"key":"back"})).unwrap();
        assert_eq!(s.action, Action::Click { at: Point::Element(4), button: Button::Back, count: 1, mods: Mods::default(), warp: false });
        let s = parse_step(&json!({"op":"click","id":4,"text":"forward"})).unwrap();
        assert_eq!(s.action, Action::Click { at: Point::Element(4), button: Button::Forward, count: 1, mods: Mods::default(), warp: false });
        let s = parse_step(&json!({"op":"mclick","id":7})).unwrap();
        assert_eq!(s.action, Action::Click { at: Point::Element(7), button: Button::Middle, count: 1, mods: Mods::default(), warp: false });
        assert!(parse_step(&json!({"op":"click"})).is_err());
    }

    #[test]
    fn warp_flag_parses_across_mouse_ops() {
        let s = parse_step(&json!({"op":"click","x":100,"y":200,"key":"Ctrl+warp"})).unwrap();
        assert_eq!(
            s.action,
            Action::Click {
                at: Point::Pixel(100.0, 200.0),
                button: Button::Left,
                count: 1,
                mods: Mods { ctrl: true, ..Mods::default() },
                warp: true,
            }
        );
        let r = parse_step(&json!({"op":"rclick","x":50,"y":60,"key":"warp"})).unwrap();
        assert_eq!(r.action, Action::Click { at: Point::Pixel(50.0, 60.0), button: Button::Right, count: 1, mods: Mods::default(), warp: true });
        let h = parse_step(&json!({"op":"hover","x":50,"y":60,"key":"warp"})).unwrap();
        assert_eq!(h.action, Action::Hover { at: Point::Pixel(50.0, 60.0), warp: true });
        assert!(parse_step(&json!({"op":"hover","x":50,"y":60,"key":"bogus"})).is_err());
        let d = parse_step(&json!({"op":"mouse_down","x":10,"y":20,"key":"Shift+warp"})).unwrap();
        assert_eq!(
            d.action,
            Action::MouseDown { at: Point::Pixel(10.0, 20.0), button: Button::Left, mods: Mods { shift: true, ..Mods::default() }, warp: true }
        );
        let u = parse_step(&json!({"op":"mouse_up","x":10,"y":20,"key":"warp"})).unwrap();
        assert_eq!(u.action, Action::MouseUp { at: Point::Pixel(10.0, 20.0), button: Button::Left, mods: Mods::default(), warp: true });
        let dg = parse_step(&json!({"op":"drag","x":10,"y":20,"to_x":80,"to_y":90,"key":"Shift+warp"})).unwrap();
        assert_eq!(
            dg.action,
            Action::Drag {
                from: Point::Pixel(10.0, 20.0),
                to: Point::Pixel(80.0, 90.0),
                button: Button::Left,
                mods: Mods { shift: true, ..Mods::default() },
                duration_ms: None,
                relative: false,
                path: Vec::new(),
                warp: true,
            }
        );
    }

    #[test]
    fn drag_and_mouse_hold_parse_elements_names_and_pixels() {
        let s = parse_step(&json!({"op":"drag","id":2,"to_id":5,"key":"Shift"})).unwrap();
        assert_eq!(
            s.action,
            Action::Drag {
                from: Point::Element(2),
                to: Point::Element(5),
                button: Button::Left,
                mods: Mods { shift: true, ..Mods::default() },
                duration_ms: None,
                relative: false,
                path: Vec::new(),
                warp: false,
            }
        );
        assert_eq!(s.ids(), vec![2, 5]);
        assert!(!s.uses_pixels());

        let s = parse_step(&json!({"op":"drag","name":"Card A","to_name":"Done","timeout_ms":500})).unwrap();
        assert_eq!(s.name_ref(), Some("Card A"));
        assert_eq!(s.to_name_ref(), Some("Done"));
        assert!(matches!(s.action, Action::Drag { duration_ms: Some(500), .. }));
        let r = s.with_id(10).with_to_id(11);
        assert_eq!(r.ids(), vec![10, 11]);

        let s = parse_step(&json!({"op":"drag","x":10,"y":20,"to_x":110,"to_y":220,"text":"right"})).unwrap();
        assert!(s.uses_pixels());
        assert_eq!(
            s.action,
            Action::Drag {
                from: Point::Pixel(10.0, 20.0),
                to: Point::Pixel(110.0, 220.0),
                button: Button::Right,
                mods: Mods::default(),
                duration_ms: None,
                relative: false,
                path: Vec::new(),
                warp: false,
            }
        );

        let rel = parse_step(&json!({"op":"drag","x":500,"y":300,"to_x":-120,"to_y":40,"text":"middle","key":"Shift+rel"})).unwrap();
        assert_eq!(
            rel.action,
            Action::Drag {
                from: Point::Pixel(500.0, 300.0),
                to: Point::Pixel(-120.0, 40.0),
                button: Button::Middle,
                mods: Mods { shift: true, ..Mods::default() },
                duration_ms: None,
                relative: true,
                path: Vec::new(),
                warp: false,
            }
        );

        let poly = parse_step(&json!({"op":"drag","path":[[10,20],[50,20],[50,60]]})).unwrap();
        assert_eq!(
            poly.action,
            Action::Drag {
                from: Point::Pixel(10.0, 20.0),
                to: Point::Pixel(50.0, 60.0),
                button: Button::Left,
                mods: Mods::default(),
                duration_ms: None,
                relative: false,
                path: vec![(10.0, 20.0), (50.0, 20.0), (50.0, 60.0)],
                warp: false,
            }
        );
        assert!(parse_step(&json!({"op":"drag","path":[[10,20]]})).is_err());

        let d = parse_step(&json!({"op":"mouse_down","x":5,"y":6,"text":"x1"})).unwrap();
        let u = parse_step(&json!({"op":"mouse_up","x":50,"y":60,"text":"x2"})).unwrap();
        assert!(matches!(d.action, Action::MouseDown { button: Button::Back, .. }));
        assert!(matches!(u.action, Action::MouseUp { button: Button::Forward, .. }));
        assert!(d.uses_pixels() && u.uses_pixels());
        assert!(parse_step(&json!({"op":"drag","id":1})).is_err());
    }

    #[test]
    fn id_may_arrive_as_bracketed_string() {
        let s = parse_step(&json!({"op":"type","id":"[7]","text":"hi"})).unwrap();
        assert_eq!(
            s.action,
            Action::Type { into: Some(ElemRef::Id(7)), text: "hi".into(), mode: TypeMode::Insert, clear: false, submit: None }
        );
    }

    #[test]
    fn type_options_parse_keys_clear_submit_and_file_inject() {
        let s = parse_step(&json!({"op":"type","id":3,"text":"abc","key":"clear+keys+Enter"})).unwrap();
        assert_eq!(
            s.action,
            Action::Type {
                into: Some(ElemRef::Id(3)),
                text: "abc".into(),
                mode: TypeMode::Keys,
                clear: true,
                submit: Some(Chord::parse("Enter").unwrap()),
            }
        );
        let p = parse_step(&json!({"op":"type","id":3,"text":"C:\\a.png","key":"paste_file"})).unwrap();
        assert!(matches!(p.action, Action::Type { mode: TypeMode::PasteFile, .. }));
        let d = parse_step(&json!({"op":"type","text":"C:\\a.png","key":"drop_file"})).unwrap();
        assert!(matches!(d.action, Action::Type { mode: TypeMode::DropFile, .. }));
        let gp = parse_step(&json!({"op":"type","name":"Password","key":"clear+gen_password+Enter"})).unwrap();
        assert!(matches!(gp.action, Action::Type { mode: TypeMode::GenPassword, clear: true, submit: Some(_), .. }));
        let sp = parse_step(&json!({"op":"type","name":"Confirm","key":"saved_password"})).unwrap();
        assert!(matches!(sp.action, Action::Type { mode: TypeMode::SavedPassword, clear: false, submit: None, .. }));
        assert!(parse_step(&json!({"op":"type","text":"C:\\a.png","key":"drop_file Enter"})).is_err());
    }

    #[test]
    fn chords_parse_with_aliases_sequences_and_repeats() {
        assert_eq!(
            Chord::parse("Ctrl+Shift+t").unwrap(),
            Chord { mods: Mods { ctrl: true, shift: true, ..Mods::default() }, key: "t".into() }
        );
        assert_eq!(Chord::parse("esc").unwrap().key, "Escape");
        assert_eq!(Chord::parse("Num5").unwrap().key, "Numpad5");
        assert_eq!(Chord::parse("NumEnter").unwrap().key, "NumpadEnter");
        assert_eq!(Chord::parse("F24").unwrap().key, "F24");
        assert_eq!(Chord::parse("RCtrl").unwrap().key, "ControlRight");
        assert_eq!(Chord::parse("VolUp").unwrap().key, "AudioVolumeUp");
        assert_eq!(Chord::parse("Ctrl++").unwrap(), Chord { mods: Mods { ctrl: true, ..Mods::default() }, key: "+".into() });
        assert_eq!(Chord::parse("Num+").unwrap(), Chord { mods: Mods::default(), key: "NumpadAdd".into() });
        assert_eq!(Chord::parse("num+").unwrap(), Chord { mods: Mods::default(), key: "NumpadAdd".into() });
        assert_eq!(
            Chord::parse("Ctrl+Num+").unwrap(),
            Chord { mods: Mods { ctrl: true, ..Mods::default() }, key: "NumpadAdd".into() }
        );
        assert_eq!(
            Chord::parse("Ctrl+Shift+NUM+").unwrap(),
            Chord { mods: Mods { ctrl: true, shift: true, ..Mods::default() }, key: "NumpadAdd".into() }
        );
        assert!(Chord::parse("+Num+").is_err());
        assert_eq!(Chord::parse_sequence("Ctrl+Num+*2").unwrap().len(), 2);
        assert_eq!(Chord::parse("*").unwrap().key, "*");
        let seq = Chord::parse_sequence("Ctrl+a Backspace*3 Enter").unwrap();
        assert_eq!(seq.len(), 5);
        assert_eq!(seq[0].key, "a");
        assert_eq!(seq[1].key, "Backspace");
        assert_eq!(seq[3].key, "Backspace");
        assert_eq!(seq[4].key, "Enter");
        assert!(Chord::parse_sequence("Backspace*201").is_err());
        assert!(Chord::parse("Hyper+x").is_err());
        assert!(Chord::parse("Ctrl+Foo").is_err());
    }

    #[test]
    fn expect_grammar() {
        assert_eq!(Expect::parse("text:Welcome").unwrap(), Expect::Text("Welcome".into()));
        assert_eq!(Expect::parse("value:[3]=a=b").unwrap(), Expect::Value(3, "a=b".into()));
        assert_eq!(Expect::parse("gone:5").unwrap(), Expect::Gone(5));
        assert_eq!(Expect::parse("changed").unwrap(), Expect::Changed);
        assert!(Expect::parse("bogus").is_err());
    }

    #[test]
    fn wait_for_picks_condition() {
        let s = parse_step(&json!({"op":"wait_for","text":"Done","timeout_ms":999999})).unwrap();
        assert_eq!(s.action, Action::WaitFor { cond: Expect::Text("Done".into()) });
        assert_eq!(s.timeout_ms, Some(MAX_WAIT_FOR_TIMEOUT_MS));
        for (op, ms) in [("wait_for", 240_000), ("read", 120_000)] {
            let step = parse_step(&json!({"op":op,"text":"done","timeout_ms":240000})).unwrap();
            assert_eq!(step.timeout_ms, Some(ms));
        }
        let s = parse_step(&json!({"op":"wait_for","id":4})).unwrap();
        assert_eq!(s.action, Action::WaitFor { cond: Expect::Exists(4) });
        let s = parse_step(&json!({"op":"wait_for","name":"Get cookies"})).unwrap();
        assert_eq!(s.action, Action::WaitFor { cond: Expect::Text("Get cookies".into()) });
    }

    fn wait_cond(step: Value) -> Result<Expect, String> {
        match parse_step(&step)?.action {
            Action::WaitFor { cond } => Ok(cond),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn wait_for_text_takes_expect_predicates() {
        let region = crate::vision::parse_region("1,2,30,40").unwrap();
        for (text, want) in [
            ("changed", Expect::Changed),
            (" changed ", Expect::Changed),
            ("pixel_changed", Expect::PixelChanged(None)),
            ("pixel:1,2,30,40", Expect::PixelChanged(Some(region))),
            ("title:RDONE", Expect::Title("RDONE".into())),
            ("url:/checkout?step=2", Expect::Url("/checkout?step=2".into())),
            ("url:https://shop.test/a", Expect::Url("https://shop.test/a".into())),
            ("text:Order #42", Expect::Text("Order #42".into())),
            ("text:Error: invalid token", Expect::Text("Error: invalid token".into())),
            ("notext:Loading", Expect::NoText("Loading".into())),
            ("value:[3]=a=b", Expect::Value(3, "a=b".into())),
            ("exists:12", Expect::Exists(12)),
            ("exists:[12]", Expect::Exists(12)),
            ("gone:5", Expect::Gone(5)),
            ("exists:Message", Expect::Text("Message".into())),
            ("exists:Написать в общий чат", Expect::Text("Написать в общий чат".into())),
            ("gone:Loading more", Expect::NoText("Loading more".into())),
            ("exists:4294967296", Expect::Text("4294967296".into())),
        ] {
            assert_eq!(wait_cond(json!({"op":"wait_for","text":text})), Ok(want), "{text}");
        }
        assert_eq!(parse_step(&json!({"op":"wait_for","text":"gone:5"})).unwrap().all_ids(), vec![5]);
    }

    #[test]
    fn wait_for_text_keeps_page_text_literal() {
        for text in [
            "Done", "Error: invalid token", "12:45", "value: 5", "title: Report", "text: hello", "exists: yes", "gone: fishing", "url:\u{a0}none",
            "pixel:not-coords", "pixel:1,2", "value:abc=1", "value:7", "text:", "exists:", "Title:RDONE", "Changed", "changed files", "https://shop.test",
            " padded ",
        ] {
            assert_eq!(wait_cond(json!({"op":"wait_for","text":text})), Ok(Expect::Text(text.into())), "{text}");
        }
        for name in ["title:RDONE", "changed", "exists:css=.x"] {
            assert_eq!(wait_cond(json!({"op":"wait_for","name":name})), Ok(Expect::Text(name.into())), "a name is always literal");
        }
    }

    #[test]
    fn wait_for_text_refuses_css_at_once_and_yields_to_expect_and_id() {
        for text in ["exists:css=.ProseMirror", "gone:css=#spinner"] {
            let e = wait_cond(json!({"op":"wait_for","text":text})).unwrap_err();
            assert!(e.contains(text) && e.contains("not CSS"), "{e}");
        }
        let with_expect = json!({"op":"wait_for","text":"exists:css=.x","expect":"url:/done"});
        assert_eq!(wait_cond(with_expect), Ok(Expect::Url("/done".into())));
        assert_eq!(wait_cond(json!({"op":"wait_for","text":"title:X","id":4})), Ok(Expect::Exists(4)));
        assert!(wait_cond(json!({"op":"wait_for","expect":"exists:Message"})).is_err(), "expect itself stays strict");
    }

    #[test]
    fn steps_errors_name_the_step() {
        let e = parse_steps(&json!([{"op":"click","id":1},{"op":"fly"}])).unwrap_err();
        assert!(e.starts_with("step 2: unknown op 'fly'"), "{e}");
    }

    #[test]
    fn scroll_by_wheel_targeted_or_into_view() {
        assert_eq!(
            parse_step(&json!({"op":"scroll","y":400})).unwrap().action,
            Action::Wheel { at: None, dx: 0.0, dy: 400.0, mods: Mods::default() }
        );
        assert_eq!(parse_step(&json!({"op":"scroll","id":9})).unwrap().action, Action::ScrollTo { at: ElemRef::Id(9) });
        let elem_wheel = parse_step(&json!({"op":"scroll","id":9,"y":-240,"key":"Ctrl"})).unwrap();
        assert_eq!(
            elem_wheel.action,
            Action::Wheel { at: Some(Point::Element(9)), dx: 0.0, dy: -240.0, mods: Mods { ctrl: true, ..Mods::default() } }
        );
        assert_eq!(elem_wheel.ids(), vec![9]);
        let px_wheel = parse_step(&json!({"op":"scroll","x":400,"y":300,"to_y":-300,"key":"Ctrl"})).unwrap();
        assert_eq!(
            px_wheel.action,
            Action::Wheel { at: Some(Point::Pixel(400.0, 300.0)), dx: 0.0, dy: -300.0, mods: Mods { ctrl: true, ..Mods::default() } }
        );
        assert!(px_wheel.uses_pixels());
        assert!(parse_step(&json!({"op":"scroll"})).is_err());
    }

    #[test]
    fn names_resolve_later_and_become_ids() {
        let s = parse_step(&json!({"op":"click","name":"Sign in"})).unwrap();
        assert_eq!(s.name_ref(), Some("Sign in"));
        assert!(s.ids().is_empty());
        let r = s.with_id(5);
        assert_eq!(r.action, Action::Click { at: Point::Element(5), button: Button::Left, count: 1, mods: Mods::default(), warp: false });
        let t = parse_step(&json!({"op":"type","name":"Email","text":"a@b"})).unwrap().with_id(3);
        assert_eq!(
            t.action,
            Action::Type { into: Some(ElemRef::Id(3)), text: "a@b".into(), mode: TypeMode::Insert, clear: false, submit: None }
        );
        let sel = parse_step(&json!({"op":"select","name":"City","text":"Paris"})).unwrap();
        assert_eq!(sel.name_ref(), Some("City"));
    }

    #[test]
    fn navigate_accepts_text_or_url_alias() {
        let a = parse_step(&json!({"op":"navigate","text":"https://example.com"})).unwrap();
        let b = parse_step(&json!({"op":"navigate","url":"https://example.com"})).unwrap();
        assert_eq!(a.action, Action::Navigate { url: "https://example.com".into() });
        assert_eq!(b.action, a.action);
        assert!(parse_step(&json!({"op":"navigate"})).is_err());
    }

    #[test]
    fn op_names_match_table() {
        for (i, name) in Op::ALL.iter().enumerate() {
            let op = Op::parse(name).unwrap();
            assert_eq!(op as usize, i);
            assert_eq!(op.name(), *name);
        }
    }
}

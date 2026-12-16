//! Skills: routes recorded from successful `act` steps with stable locators, replayed without the model.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Isolate;
use crate::engine::{Engine, Kind, TargetInfo, ToolOutput};
use crate::model::Snapshot;
use crate::steps::{self, Action, ElemRef, Expect, Point, Step};

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SkillStep {
    pub op: String,
    /// Optional target alias (e.g. "t1") for multi-target skills; omitted means the primary target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Stable locator of the element the step works on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    /// Destination locator/pixels for `drag`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_y: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_at: Option<String>,
    /// Expectation; an element inside it is written as `@` and located by `expect_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_at: Option<String>,
    /// Run this step only if the current target's visible text contains this substring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_text: Option<String>,
    /// Run this step only if the current target's visible text does NOT contain this substring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_not_text: Option<String>,
    /// If true, failure of this step is skipped instead of aborting the skill (e.g. optional cookie banner).
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
    /// Optional parallel group name: contiguous steps sharing this name across distinct target aliases
    /// run concurrently in per-target lanes (respecting Engine's `child_lane` and `op_lock`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Start {
    /// One of START_KINDS.
    pub kind: String,
    /// URL for tabs, executable for windows.
    pub open: String,
}

/// How the kind of a skill's start target is written in its file.
const START_KINDS: [(&str, Kind); 5] = [
    ("tab", Kind::Tab),
    ("user", Kind::User),
    ("win", Kind::Window),
    ("iso_desktop", Kind::Session(Isolate::Desktop)),
    ("iso_child", Kind::Session(Isolate::Child)),
];

impl Start {
    /// What reopens a target for a replay; None when nothing can.
    fn of(info: &TargetInfo) -> Option<Start> {
        let web = matches!(info.kind, Kind::Tab | Kind::User);
        let reopens = if web { info.app.starts_with("http") } else { !info.app.is_empty() };
        let kind = START_KINDS.iter().find(|(_, k)| *k == info.kind)?.0;
        reopens.then(|| Start { kind: kind.into(), open: info.app.clone() })
    }

    pub fn target_kind(&self) -> Result<Kind, String> {
        START_KINDS.iter().find(|(n, _)| *n == self.kind).map(|(_, k)| *k).ok_or_else(|| format!("skill start kind '{}' is unknown", self.kind))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SkillFile {
    pub name: String,
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<Start>,
    /// Secondary targets for multi-target skills, keyed by alias ("t1", "t2", ...).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub targets: HashMap<String, Start>,
    #[serde(default)]
    pub params: Vec<String>,
    pub steps: Vec<SkillStep>,
}

struct Recording {
    primary: Option<String>,
    start: Option<Start>,
    /// Maps live target id -> skill alias ("t0" for primary, "t1", "t2"... for additional targets).
    aliases: HashMap<String, String>,
    targets: HashMap<String, Start>,
    steps: Vec<SkillStep>,
}

pub struct Skills {
    rec: Mutex<HashMap<u64, Recording>>,
    dir: PathBuf,
}

impl Default for Skills {
    fn default() -> Self {
        Self::new()
    }
}

impl Skills {
    pub fn new() -> Skills {
        Skills { rec: Mutex::new(HashMap::new()), dir: crate::config::data_dir().join("skills") }
    }

    pub fn with_dir(dir: PathBuf) -> Skills {
        Skills { rec: Mutex::new(HashMap::new()), dir }
    }

    pub fn session_closed(&self, session: u64) {
        self.rec.lock().unwrap().remove(&session);
    }

    pub fn is_recording(&self, session: u64) -> bool {
        self.rec.lock().unwrap().contains_key(&session)
    }

    /// Called by the engine after each successful step, with locators taken before the step ran
    /// (the step may remove its own element). Automatically tracks additional targets for
    /// cross-application skills.
    pub fn record_step(&self, session: u64, target: &str, info: &TargetInfo, step: &Step, locate: &dyn Fn(u32) -> Option<String>) {
        let mut g = self.rec.lock().unwrap();
        let Some(r) = g.get_mut(&session) else { return };
        let alias = if let Some(a) = r.aliases.get(target) {
            a.clone()
        } else if r.primary.is_none() {
            r.primary = Some(target.to_string());
            if r.start.is_none() {
                r.start = Start::of(info);
            }
            r.aliases.insert(target.to_string(), "t0".into());
            "t0".into()
        } else {
            let idx = r.aliases.len();
            let a = format!("t{idx}");
            r.aliases.insert(target.to_string(), a.clone());
            if let Some(st) = Start::of(info) {
                r.targets.insert(a.clone(), st);
            }
            a
        };
        let mut ss = to_skill_step(step, locate);
        if alias != "t0" {
            ss.target = Some(alias);
        }
        r.steps.push(ss);
    }

    fn path(&self, name: &str) -> Result<PathBuf, String> {
        let ok = !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !ok {
            return Err("skill name: 1-64 chars of A-Z a-z 0-9 - _".into());
        }
        Ok(self.dir.join(format!("{name}.json")))
    }

    pub fn load(&self, name: &str) -> Result<SkillFile, String> {
        let p = self.path(name)?;
        let s = std::fs::read_to_string(&p).map_err(|_| format!("no skill '{name}'; skill list shows saved ones"))?;
        serde_json::from_str(&s).map_err(|e| format!("skill '{name}' is damaged: {e}"))
    }

    pub fn save(&self, f: &SkillFile) -> Result<PathBuf, String> {
        let p = self.path(&f.name)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(f).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
        Ok(p)
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".json")).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }
}

fn to_skill_step(step: &Step, locate: &dyn Fn(u32) -> Option<String>) -> SkillStep {
    let mut s = SkillStep {
        op: step.op.name().to_string(),
        timeout_ms: step.timeout_ms,
        if_text: step.if_text.clone(),
        if_not_text: step.if_not_text.clone(),
        optional: step.optional,
        ..SkillStep::default()
    };
    let at = |id: u32| locate(id).or_else(|| Some(format!("#id={id}")));
    let by_ref = |r: &ElemRef| match r {
        ElemRef::Id(id) => at(*id),
        ElemRef::Name(n) => Some(format!("name=\"{}\"", n.replace('"', "'"))),
    };
    let btn_text = |b: crate::steps::Button| match b {
        crate::steps::Button::Left => None,
        crate::steps::Button::Right => Some("right".to_string()),
        crate::steps::Button::Middle => Some("middle".to_string()),
        crate::steps::Button::Back => Some("back".to_string()),
        crate::steps::Button::Forward => Some("forward".to_string()),
    };
    match &step.action {
        Action::Click { at: p, button, count, mods, warp } => {
            match p {
                Point::Element(id) => s.at = at(*id),
                Point::Named(n) => s.at = by_ref(&ElemRef::Name(n.clone())),
                Point::Pixel(x, y) => {
                    s.x = Some(*x);
                    s.y = Some(*y);
                }
            }
            let default_button = match step.op {
                crate::steps::Op::RClick => crate::steps::Button::Right,
                crate::steps::Op::MClick => crate::steps::Button::Middle,
                _ => crate::steps::Button::Left,
            };
            let default_count = if step.op == crate::steps::Op::DblClick { 2 } else { 1 };
            if *button != default_button {
                if matches!(step.op, crate::steps::Op::RClick | crate::steps::Op::MClick) {
                    s.op = "click".into();
                }
                s.text = btn_text(*button);
            }
            let mut kparts = Vec::new();
            if !mods.is_empty() {
                kparts.push(mods.format());
            }
            if *count != default_count {
                if matches!(step.op, crate::steps::Op::RClick | crate::steps::Op::MClick) {
                    s.op = "click".into();
                    s.text = btn_text(*button);
                }
                match *count {
                    2 => kparts.push("double".to_string()),
                    3 => kparts.push("triple".to_string()),
                    _ => {}
                }
            }
            if *warp {
                kparts.push("warp".to_string());
            }
            if !kparts.is_empty() {
                s.key = Some(kparts.join("+"));
            }
        }
        Action::Hover { at: p, warp } => {
            match p {
                Point::Element(id) => s.at = at(*id),
                Point::Named(n) => s.at = by_ref(&ElemRef::Name(n.clone())),
                Point::Pixel(x, y) => {
                    s.x = Some(*x);
                    s.y = Some(*y);
                }
            }
            if *warp {
                s.key = Some("warp".to_string());
            }
        }
        Action::Drag { from, to, button, mods, relative, warp, .. } => {
            match from {
                Point::Element(id) => s.at = at(*id),
                Point::Named(n) => s.at = by_ref(&ElemRef::Name(n.clone())),
                Point::Pixel(x, y) => {
                    s.x = Some(*x);
                    s.y = Some(*y);
                }
            }
            match to {
                Point::Element(id) => s.to_at = at(*id),
                Point::Named(n) => s.to_at = by_ref(&ElemRef::Name(n.clone())),
                Point::Pixel(x, y) => {
                    s.to_x = Some(*x);
                    s.to_y = Some(*y);
                }
            }
            s.text = btn_text(*button);
            let mut kparts = Vec::new();
            if !mods.is_empty() {
                kparts.push(mods.format());
            }
            if *relative {
                kparts.push("rel".to_string());
            }
            if *warp {
                kparts.push("warp".to_string());
            }
            if !kparts.is_empty() {
                s.key = Some(kparts.join("+"));
            }
        }
        Action::MouseDown { at: p, button, mods, warp } | Action::MouseUp { at: p, button, mods, warp } => {
            match p {
                Point::Element(id) => s.at = at(*id),
                Point::Named(n) => s.at = by_ref(&ElemRef::Name(n.clone())),
                Point::Pixel(x, y) => {
                    s.x = Some(*x);
                    s.y = Some(*y);
                }
            }
            s.text = btn_text(*button);
            let mut kparts = Vec::new();
            if !mods.is_empty() {
                kparts.push(mods.format());
            }
            if *warp {
                kparts.push("warp".to_string());
            }
            if !kparts.is_empty() {
                s.key = Some(kparts.join("+"));
            }
        }
        Action::Type { into, text, mode, clear, submit } => {
            s.at = into.as_ref().and_then(by_ref);
            s.text = Some(text.clone());
            let mut kparts = Vec::new();
            if *clear {
                kparts.push("clear".to_string());
            }
            match mode {
                crate::steps::TypeMode::Insert => {}
                crate::steps::TypeMode::Keys => kparts.push("keys".to_string()),
                crate::steps::TypeMode::PasteFile => kparts.push("paste_file".to_string()),
                crate::steps::TypeMode::DropFile => kparts.push("drop_file".to_string()),
                crate::steps::TypeMode::GenPassword => kparts.push("gen_password".to_string()),
                crate::steps::TypeMode::SavedPassword => kparts.push("saved_password".to_string()),
            }
            if let Some(ch) = submit {
                kparts.push(ch.format());
            }
            if !kparts.is_empty() {
                s.key = Some(kparts.join(" "));
            }
        }
        Action::Key { chords } => {
            s.key = Some(chords.iter().map(crate::steps::Chord::format).collect::<Vec<_>>().join(" "));
        }
        Action::KeyDown { chord } | Action::KeyUp { chord } => {
            s.key = Some(chord.format());
        }
        Action::ScrollTo { at: r } => s.at = by_ref(r),
        Action::Wheel { at: target, dx, dy, mods } => {
            match target {
                Some(Point::Element(id)) => {
                    s.at = at(*id);
                    s.x = Some(*dx);
                    s.y = Some(*dy);
                }
                Some(Point::Named(n)) => {
                    s.at = by_ref(&ElemRef::Name(n.clone()));
                    s.x = Some(*dx);
                    s.y = Some(*dy);
                }
                Some(Point::Pixel(px, py)) => {
                    s.x = Some(*px);
                    s.y = Some(*py);
                    s.to_x = Some(*dx);
                    s.to_y = Some(*dy);
                }
                None => {
                    s.x = Some(*dx);
                    s.y = Some(*dy);
                }
            }
            if !mods.is_empty() {
                s.key = Some(mods.format());
            }
        }
        Action::Select { at: r, option } => {
            s.at = by_ref(r);
            s.text = Some(option.clone());
        }
        Action::Navigate { url } => s.text = Some(url.clone()),
        Action::WaitFor { cond } | Action::Assert { cond } => {
            let (e, ea) = expect_to_skill(cond, &locate);
            s.expect = Some(e);
            s.expect_at = ea;
        }
        Action::WaitSettle { ms } => s.timeout_ms = Some(*ms),
        Action::Eval { code, key } => {
            s.text = Some(code.clone());
            s.key = key.clone();
        }
        Action::Read { at: target, .. } | Action::Parse { at: target, .. } => {
            if let Action::Parse { query, up, .. } = &step.action {
                s.text = Some(query.clone());
                s.repeat = step.repeat;
                if let Some(until) = &step.until {
                    let (cond, loc) = expect_to_skill(until, &locate);
                    s.until = Some(cond);
                    s.until_at = loc;
                }
                if *up { s.key = Some("up".into()); }
            } else if let Action::Read { label, .. } = &step.action {
                s.text = label.clone();
            }
            match target {
                Some(Point::Element(id)) => s.at = at(*id),
                Some(Point::Named(n)) => s.at = by_ref(&ElemRef::Name(n.clone())),
                Some(Point::Pixel(px, py)) => {
                    s.x = Some(*px);
                    s.y = Some(*py);
                }
                None => {}
            }
        }
        Action::Clipboard { text, paste } => {
            s.text = text.clone();
            if *paste {
                s.key = Some("paste".into());
            }
        }
    }
    if let Some(e) = &step.expect {
        let (e, ea) = expect_to_skill(e, &locate);
        s.expect = Some(e);
        s.expect_at = ea;
    }
    s
}

fn expect_to_skill(e: &Expect, locate: &dyn Fn(u32) -> Option<String>) -> (String, Option<String>) {
    let loc = |id: u32| locate(id).or_else(|| Some(format!("#id={id}")));
    match e {
        Expect::Text(t) => (format!("text:{t}"), None),
        Expect::NoText(t) => (format!("notext:{t}"), None),
        Expect::Url(t) => (format!("url:{t}"), None),
        Expect::Title(t) => (format!("title:{t}"), None),
        Expect::Changed => ("changed".into(), None),
        Expect::PixelChanged(None) => ("pixel_changed".into(), None),
        Expect::PixelChanged(Some(r)) => (format!("pixel:{},{},{},{}", r.x, r.y, r.w, r.h), None),
        Expect::Exists(id) => ("exists:@".into(), loc(*id)),
        Expect::Gone(id) => ("gone:@".into(), loc(*id)),
        Expect::Value(id, v) => (format!("value:@={v}"), loc(*id)),
    }
}

/// Replace literal values with `{{name}}` placeholders in value fields (never key chords or expect prefixes)
/// in a single non-overlapping left-to-right pass so an earlier placeholder is never rewritten by a later param.
fn parametrize(steps: &mut [SkillStep], params: &HashMap<String, String>) -> Vec<String> {
    let mut used = Vec::new();
    let mut pairs: Vec<(&String, &String)> = params.iter().filter(|(_, v)| !v.is_empty()).collect();
    pairs.sort_by(|(na, va), (nb, vb)| vb.len().cmp(&va.len()).then_with(|| na.cmp(nb)));
    if pairs.is_empty() {
        return used;
    }
    let replace_in = |s: &mut String, used: &mut Vec<String>| {
        let mut out = String::with_capacity(s.len());
        let mut pos = 0;
        while pos < s.len() {
            let rest = &s[pos..];
            if let Some((name, val)) = pairs.iter().find(|(_, v)| rest.starts_with(v.as_str())) {
                out.push_str("{{");
                out.push_str(name);
                out.push_str("}}");
                if !used.contains(*name) {
                    used.push((*name).clone());
                }
                pos += val.len();
            } else {
                let ch = rest.chars().next().unwrap();
                out.push(ch);
                pos += ch.len_utf8();
            }
        }
        *s = out;
    };
    for s in steps.iter_mut() {
        if let Some(t) = s.text.as_mut() {
            replace_in(t, &mut used);
        }
        if let Some(ex) = s.expect.as_mut()
            && let Some((prefix, val)) = split_expect_value(ex)
        {
            let mut v = val.to_string();
            replace_in(&mut v, &mut used);
            *ex = format!("{prefix}{v}");
        }
    }
    used.sort();
    used
}

fn split_expect_value(ex: &str) -> Option<(&str, &str)> {
    for prefix in ["text:", "notext:", "url:", "title:", "value:@="] {
        if let Some(rest) = ex.strip_prefix(prefix) {
            return Some((prefix, rest));
        }
    }
    None
}

fn substitute(t: &str, params: &HashMap<String, String>) -> Result<String, String> {
    let mut out = String::with_capacity(t.len());
    let mut rest = t;
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let j = after.find("}}").ok_or("unclosed {{ in skill step")?;
        let name = after[..j].trim();
        let v = params.get(name).ok_or_else(|| format!("skill needs param '{name}'"))?;
        out.push_str(v);
        rest = &after[j + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn parse_params(args: &Value) -> Result<HashMap<String, String>, String> {
    match args.get("params") {
        None | Some(Value::Null) => Ok(HashMap::new()),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(HashMap::new()),
        Some(Value::String(s)) => {
            let v: Value = serde_json::from_str(s).map_err(|e| format!("params must be a JSON object string: {e}"))?;
            obj_to_map(&v)
        }
        Some(v @ Value::Object(_)) => obj_to_map(v),
        _ => Err("params must be a JSON object string".into()),
    }
}

fn obj_to_map(v: &Value) -> Result<HashMap<String, String>, String> {
    let m = v.as_object().ok_or("params must be a JSON object")?;
    Ok(m.iter()
        .map(|(k, v)| (k.clone(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))
        .collect())
}

/// The element a recorded locator names: an exact match in the snapshot, else the driver's exact
/// lookup (it walks the whole UI, so only for what the snapshot lacks), else role and name.
pub fn find_element(snap: &Snapshot, loc: &str, driver_find: impl Fn(&str) -> Option<u32>) -> Option<u32> {
    locate_exact(snap, loc).or_else(|| driver_find(loc)).or_else(|| locate(snap, loc))
}

fn locate_exact(snap: &Snapshot, loc: &str) -> Option<u32> {
    snap.elements.iter().find(|e| e.locator.as_deref() == Some(loc)).map(|e| e.id)
}

/// Find the element a locator names in a snapshot.
pub fn locate(snap: &Snapshot, loc: &str) -> Option<u32> {
    if let Some(id) = locate_exact(snap, loc) {
        return Some(id);
    }
    // Fallback: role + name written as `role=btn name="Save"` inside richer locators, or a bare name.
    // Extract from the right so CSS `[name="..."]` attributes never shadow the trailing `name="..."`.
    let trimmed = loc.trim_end();
    let (before_name, raw_name) = if let Some((before, after)) = trimmed.rsplit_once(" name=\"") {
        (before, after)
    } else if let Some(after) = trimmed.strip_prefix("name=\"") {
        ("", after)
    } else {
        return None;
    };
    let name = raw_name.strip_suffix('"')?;
    let role = before_name.split_whitespace().rev().find_map(|p| p.strip_prefix("role="));
    snap.elements.iter().find(|e| role.is_none_or(|r| e.role.code() == r) && e.name == name).map(|e| e.id)
}

fn skill_step_to_json(s: &SkillStep, find: &dyn Fn(&str) -> Option<u32>, params: &HashMap<String, String>) -> Result<Value, String> {
    let mut m = serde_json::Map::new();
    m.insert("op".into(), Value::from(s.op.clone()));
    if let Some(loc) = &s.at {
        let id = find(loc).ok_or_else(|| format!("element not found: {loc}"))?;
        m.insert("id".into(), Value::from(id));
    }
    if let Some(x) = s.x {
        m.insert("x".into(), Value::from(x));
    }
    if let Some(y) = s.y {
        m.insert("y".into(), Value::from(y));
    }
    if let Some(loc) = &s.to_at {
        let id = find(loc).ok_or_else(|| format!("destination element not found: {loc}"))?;
        m.insert("to_id".into(), Value::from(id));
    }
    if let Some(x) = s.to_x {
        m.insert("to_x".into(), Value::from(x));
    }
    if let Some(y) = s.to_y {
        m.insert("to_y".into(), Value::from(y));
    }
    if let Some(t) = &s.text {
        m.insert("text".into(), Value::from(substitute(t, params)?));
    }
    if let Some(k) = &s.key {
        m.insert("key".into(), Value::from(substitute(k, params)?));
    }
    if let Some(t) = s.timeout_ms {
        m.insert("timeout_ms".into(), Value::from(t));
    }
    if let Some(until) = &s.until {
        let mut cond = substitute(until, params)?;
        if let Some(loc) = &s.until_at {
            if let Some(id) = find(loc) {
                cond = cond.replacen('@', &id.to_string(), 1);
            } else if cond == "gone:@" {
                // Capture the current view even when the stop condition is already met.
                m.insert("repeat".into(), Value::from(1));
            } else {
                return Err(format!("element not found: {loc}"));
            }
        }
        if !m.contains_key("repeat") { m.insert("until".into(), Value::from(cond)); }
    }
    if let Some(n) = s.repeat { m.entry("repeat").or_insert_with(|| Value::from(n)); }
    if let Some(e) = &s.expect {
        let mut e = substitute(e, params)?;
        let mut keep_expect = true;
        if e.contains('@')
            && let Some(loc) = &s.expect_at
        {
            let id = find(loc);
            match (e.split(':').next(), id) {
                (Some("gone"), None) if matches!(s.op.as_str(), "wait_for" | "assert") => return Ok(Value::Null),
                (Some("gone"), None) => keep_expect = false,
                (_, Some(id)) => e = e.replacen('@', &id.to_string(), 1),
                (_, None) => return Err(format!("element not found: {loc}")),
            }
        }
        if keep_expect {
            m.insert("expect".into(), Value::from(e));
        }
    }
    Ok(Value::Object(m))
}

pub fn tool(engine: &Engine, session: u64, elicit: Option<&crate::session::Session>, args: &Value) -> Result<ToolOutput, String> {
    let action = args.get("action").and_then(Value::as_str).ok_or("skill needs action")?;
    let name = args.get("name").and_then(Value::as_str).unwrap_or("");
    let skills = &engine.skills;
    match action {
        "record" => {
            let mut aliases = HashMap::new();
            let (primary, start, label) = match args.get("target_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                Some(target) => {
                    let (info, _) = engine.resolve(target)?;
                    aliases.insert(target.to_string(), "t0".into());
                    (Some(target.to_string()), Start::of(&info), format!("on {target} (and any other targets you act on)"))
                }
                None => (None, None, "across all targets you act on".to_string()),
            };
            skills.rec.lock().unwrap().insert(
                session,
                Recording { primary, start, aliases, targets: HashMap::new(), steps: Vec::new() },
            );
            Ok(ToolOutput::text(format!("recording act steps {label}; skill save name=... when done")))
        }
        "cancel" => {
            skills.rec.lock().unwrap().remove(&session);
            Ok(ToolOutput::text("recording dropped"))
        }
        "save" => {
            let _ = skills.path(name)?;
            let params = parse_params(args)?;
            let (mut steps, start, targets) = {
                let g = skills.rec.lock().unwrap();
                let rec = g.get(&session).ok_or("not recording; skill record first")?;
                if rec.steps.is_empty() {
                    return Err("nothing recorded yet".into());
                }
                (rec.steps.clone(), rec.start.clone(), rec.targets.clone())
            };
            let used = parametrize(&mut steps, &params);
            let version = if !targets.is_empty()
                || steps.iter().any(|s| s.if_text.is_some() || s.if_not_text.is_some() || s.optional || s.parallel.is_some())
            {
                2
            } else {
                1
            };
            let target_count = 1 + targets.len();
            let f = SkillFile {
                name: name.to_string(),
                version,
                start,
                targets,
                params: used,
                steps,
            };
            let p = skills.save(&f)?;
            skills.rec.lock().unwrap().remove(&session);
            let targets_note = if target_count > 1 { format!(", {target_count} targets") } else { String::new() };
            Ok(ToolOutput::text(format!(
                "saved skill {name}: {} steps{targets_note}, params [{}] -> {}",
                f.steps.len(),
                f.params.join(", "),
                p.display()
            )))
        }
        "list" => {
            let names = skills.names();
            if names.is_empty() {
                return Ok(ToolOutput::text("(no skills yet)"));
            }
            let mut out = String::new();
            for n in names {
                match skills.load(&n) {
                    Ok(f) => {
                        let _ = writeln!(
                            out,
                            "{n}: {} steps{}{}",
                            f.steps.len(),
                            if f.params.is_empty() { String::new() } else { format!(", params {}", f.params.join(",")) },
                            f.start.map(|s| format!(", starts {}", s.open)).unwrap_or_default()
                        );
                    }
                    Err(e) => {
                        let _ = writeln!(out, "{n}: {e}");
                    }
                }
            }
            Ok(ToolOutput::text(out))
        }
        "show" => {
            let f = skills.load(name)?;
            Ok(ToolOutput::text(serde_json::to_string_pretty(&f).unwrap_or_default()))
        }
        "delete" => {
            let p = skills.path(name)?;
            std::fs::remove_file(&p).map_err(|_| format!("no skill '{name}'"))?;
            Ok(ToolOutput::text(format!("deleted skill {name}")))
        }
        "run" => run(engine, session, elicit, name, args),
        "goto" => {
            let target = args.get("target_id").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("goto needs target_id")?;
            engine.goto_screen(session, elicit, target, name)
        }
        other => Err(format!("unknown skill action '{other}'")),
    }
}

fn run(engine: &Engine, session: u64, elicit: Option<&crate::session::Session>, name: &str, args: &Value) -> Result<ToolOutput, String> {
    let f = engine.skills.load(name)?;
    let mut vars = parse_params(args)?;
    for p in &f.params {
        if !vars.contains_key(p) {
            return Err(format!("skill {name} needs params {}", f.params.join(", ")));
        }
    }
    let primary = match args.get("target_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(t) => t.to_string(),
        None => {
            let start = f.start.as_ref().ok_or("this skill has no start target; pass target_id")?;
            engine.open_for_skill(session, name, start)?
        }
    };
    let mut live_targets: HashMap<String, String> = HashMap::new();
    live_targets.insert("t0".into(), primary.clone());

    let started = Instant::now();
    let waited = crate::engine::app_waited();
    let total = f.steps.len();
    let mut skipped = 0usize;
    let mut last_target = primary.clone();

    let resolve_alias = |alias: &str, live: &mut HashMap<String, String>, vars: &HashMap<String, String>| -> Result<String, String> {
        if let Some(existing) = live.get(alias) {
            return Ok(existing.clone());
        }
        if let Some(bound) = vars.get(&format!("target_{alias}")).filter(|v| !v.is_empty()) {
            live.insert(alias.to_string(), bound.clone());
            return Ok(bound.clone());
        }
        if let Some(st) = f.targets.get(alias) {
            let opened = engine.open_for_skill(session, name, st)?;
            live.insert(alias.to_string(), opened.clone());
            return Ok(opened);
        }
        Err(format!("no target definition for alias '{alias}'; pass params {{\"target_{alias}\":\"...\"}}"))
    };

    let mut i = 0usize;
    while i < total {
        // Fan out a contiguous parallel group across distinct target lanes concurrently.
        if let Some(grp) = f.steps[i].parallel.as_deref().filter(|g| !g.is_empty()) {
            let mut j = i + 1;
            while j < total && f.steps[j].parallel.as_deref() == Some(grp) {
                j += 1;
            }
            let mut lanes: Vec<(String, Vec<usize>)> = Vec::new();
            for idx in i..j {
                let alias = f.steps[idx].target.as_deref().unwrap_or("t0");
                let target = match resolve_alias(alias, &mut live_targets, &vars) {
                    Ok(t) => t,
                    Err(e) => return Ok(stopped(engine, session, name, &last_target, idx, total, &f.steps[idx], &e)),
                };
                last_target = target.clone();
                if let Some((_, list)) = lanes.iter_mut().find(|(t, _)| *t == target) {
                    list.push(idx);
                } else {
                    lanes.push((target, vec![idx]));
                }
            }
            if lanes.len() >= 2 {
                let base_vars = vars.clone();
                let next_lane = std::sync::atomic::AtomicUsize::new(0);
                let lane_workers = lanes.len().min(crate::workers::POOL.effective_limit().max(2));
                let results: std::sync::Mutex<Vec<Option<LaneOutcome>>> = std::sync::Mutex::new((0..lanes.len()).map(|_| None).collect());
                crate::workers::without_slot(|| {
                    std::thread::scope(|sc| {
                        for _ in 0..lane_workers {
                            let step_slice = &f.steps;
                            let bv = &base_vars;
                            let lanes_ref = &lanes;
                            let next_ref = &next_lane;
                            let res_ref = &results;
                            sc.spawn(move || loop {
                                let li = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if li >= lanes_ref.len() {
                                    break;
                                }
                                let (target, indices) = &lanes_ref[li];
                                let mut local_vars = bv.clone();
                                let mut lane_skipped = 0usize;
                                let mut lane_captured: Vec<(usize, Vec<(String, String)>)> = Vec::new();
                                let mut lane_err = None;
                                for &idx in indices {
                                    match run_single_skill_step(engine, session, elicit, name, target, idx, &step_slice[idx], &local_vars) {
                                        StepOutcome::Ok(caps) => {
                                            if !caps.is_empty() {
                                                for (k, v) in &caps {
                                                    local_vars.insert("last_read".into(), v.clone());
                                                    local_vars.insert(k.clone(), v.clone());
                                                }
                                                lane_captured.push((idx, caps));
                                            }
                                        }
                                        StepOutcome::Skipped => lane_skipped += 1,
                                        StepOutcome::Failed(why) => {
                                            lane_err = Some((idx, target.clone(), why));
                                            break;
                                        }
                                    }
                                }
                                let out = LaneOutcome { skipped: lane_skipped, captured: lane_captured, err: lane_err };
                                res_ref.lock().unwrap_or_else(|e| e.into_inner())[li] = Some(out);
                            });
                        }
                    });
                });
                let lane_results: Vec<LaneOutcome> = results
                    .into_inner()
                    .unwrap_or_else(|e| e.into_inner())
                    .into_iter()
                    .map(|o| {
                        o.unwrap_or_else(|| LaneOutcome {
                            skipped: 0,
                            captured: Vec::new(),
                            err: Some((i, last_target.clone(), "parallel skill lane panicked".into())),
                        })
                    })
                    .collect();
                let mut first_err: Option<(usize, String, String)> = None;
                let mut all_caps: Vec<(usize, Vec<(String, String)>)> = Vec::new();
                for lr in lane_results {
                    skipped += lr.skipped;
                    all_caps.extend(lr.captured);
                    if let Some(e) = lr.err
                        && first_err.as_ref().is_none_or(|cur| e.0 < cur.0)
                    {
                        first_err = Some(e);
                    }
                }
                all_caps.sort_by_key(|(idx, _)| *idx);
                for (_, caps) in all_caps {
                    for (k, v) in caps {
                        vars.insert("last_read".into(), v.clone());
                        vars.insert(k, v);
                    }
                }
                if let Some((idx, target, why)) = first_err {
                    return Ok(stopped(engine, session, name, &target, idx, total, &f.steps[idx], &why));
                }
                i = j;
                continue;
            }
        }

        let s = &f.steps[i];
        let alias = s.target.as_deref().unwrap_or("t0");
        let target = match resolve_alias(alias, &mut live_targets, &vars) {
            Ok(t) => t,
            Err(e) => return Ok(stopped(engine, session, name, &last_target, i, total, s, &e)),
        };
        last_target = target.clone();
        match run_single_skill_step(engine, session, elicit, name, &target, i, s, &vars) {
            StepOutcome::Ok(caps) => {
                for (k, v) in caps {
                    vars.insert("last_read".into(), v.clone());
                    vars.insert(k, v);
                }
            }
            StepOutcome::Skipped => skipped += 1,
            StepOutcome::Failed(why) => return Ok(stopped(engine, session, name, &target, i, total, s, &why)),
        }
        i += 1;
    }
    let (info, d) = engine.resolve(&last_target)?;
    let (rev, snap) = engine.snap(&last_target, &info, d.as_ref(), false)?;
    let took = started.elapsed();
    let own = took.saturating_sub(crate::engine::app_waited() - waited);
    let ran = total.saturating_sub(skipped);
    let skip_note = if skipped > 0 { format!(" ({skipped} skipped)") } else { String::new() };
    let mut out = format!(
        "skill {name}: {ran}/{total} steps ok{skip_note} on {last_target} in {}ms (engine {}ms)\n",
        took.as_millis(),
        own.as_millis()
    );
    out.push_str(&engine.render_for(session, &last_target, rev, &snap, false));
    Ok(ToolOutput::text(out))
}

struct LaneOutcome {
    skipped: usize,
    captured: Vec<(usize, Vec<(String, String)>)>,
    err: Option<(usize, String, String)>,
}

enum StepOutcome {
    Ok(Vec<(String, String)>),
    Skipped,
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
fn run_single_skill_step(
    engine: &Engine,
    session: u64,
    elicit: Option<&crate::session::Session>,
    name: &str,
    target: &str,
    i: usize,
    s: &SkillStep,
    vars: &HashMap<String, String>,
) -> StepOutcome {
    let (info, d) = match engine.resolve(target) {
        Ok(v) => v,
        Err(e) => return if s.optional { StepOutcome::Skipped } else { StepOutcome::Failed(e) },
    };
    if s.if_text.is_some() || s.if_not_text.is_some() {
        let vis = d.text(&info.handle).unwrap_or_default().to_lowercase();
        if let Some(need) = &s.if_text {
            let need = match substitute(need, vars) {
                Ok(v) => v.to_lowercase(),
                Err(e) => return StepOutcome::Failed(e),
            };
            if !vis.contains(&need) {
                return StepOutcome::Skipped;
            }
        }
        if let Some(forbid) = &s.if_not_text {
            let forbid = match substitute(forbid, vars) {
                Ok(v) => v.to_lowercase(),
                Err(e) => return StepOutcome::Failed(e),
            };
            if vis.contains(&forbid) {
                return StepOutcome::Skipped;
            }
        }
    }
    let (_, snap) = match engine.snap(target, &info, d.as_ref(), false) {
        Ok(v) => v,
        Err(e) => return if s.optional { StepOutcome::Skipped } else { StepOutcome::Failed(e) },
    };
    let find = |loc: &str| find_element(&snap, loc, |l| engine.id_by_locator(target, l).ok().flatten());
    let step_json = match skill_step_to_json(s, &find, vars) {
        Ok(Value::Null) => return StepOutcome::Ok(Vec::new()),
        Ok(v) => v,
        Err(_) if s.optional => return StepOutcome::Skipped,
        Err(e) => return StepOutcome::Failed(e),
    };
    let step = match steps::parse_step(&step_json) {
        Ok(st) => st,
        Err(e) => return StepOutcome::Failed(format!("skill {name} step {}: {e}", i + 1)),
    };
    match engine.run_steps(session, elicit, target, None, std::slice::from_ref(&step), false) {
        Ok(o) if o.failed.is_none() => StepOutcome::Ok(o.captured),
        Ok(_) if s.optional => StepOutcome::Skipped,
        Err(_) if s.optional => StepOutcome::Skipped,
        Ok(o) => StepOutcome::Failed(o.failed.unwrap_or_default()),
        Err(e) => StepOutcome::Failed(e),
    }
}

#[allow(clippy::too_many_arguments)]
fn stopped(engine: &Engine, session: u64, name: &str, target: &str, i: usize, total: usize, s: &SkillStep, why: &str) -> ToolOutput {
    let mut out = format!(
        "skill {name} stopped at step {}/{total} ({} {}): {why}\nContinue by hand from here.\n",
        i + 1,
        s.op,
        s.at.as_deref().or(s.text.as_deref()).unwrap_or("")
    );
    if let Ok((info, d)) = engine.resolve(target)
        && let Ok((rev, snap)) = engine.snap(target, &info, d.as_ref(), false) {
            out.push_str(&engine.render_for(session, target, rev, &snap, true));
        }
    ToolOutput::error(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Element, Flags, Rect, Role};
    use serde_json::json;

    fn el(id: u32, role: Role, name: &str, loc: &str) -> Element {
        Element {
            id,
            role,
            name: name.into(),
            value: None,
            flags: Flags::default(),
            rect: Rect::default(),
            locator: Some(loc.into()),
        }
    }

    #[test]
    fn a_replay_trusts_the_driver_over_a_same_named_element_of_the_snapshot() {
        // A web snapshot carries no locators: two links share role and name.
        let mut first = el(5, Role::Link, "Read more", "");
        let mut second = el(6, Role::Link, "Read more", "");
        (first.locator, second.locator) = (None, None);
        let snap = Snapshot { elements: vec![first, second], ..Snapshot::default() };
        let loc = r#"css=a[href="/post/2"] role=link name="Read more""#;
        assert_eq!(find_element(&snap, loc, |_| Some(6)), Some(6), "the driver matched the recorded link exactly");
        assert_eq!(find_element(&snap, loc, |_| None), Some(5), "role and name only when the driver finds nothing");
        let exact = Snapshot { elements: vec![el(7, Role::Button, "Save", "aid=save")], ..Snapshot::default() };
        assert_eq!(find_element(&exact, "aid=save", |l| panic!("no driver walk for {l}")), Some(7));
    }

    #[test]
    fn parametrize_then_substitute_round_trip() {
        let mut steps = vec![SkillStep { op: "type".into(), text: Some("me@x.io".into()), ..Default::default() }];
        let mut p = HashMap::new();
        p.insert("email".to_string(), "me@x.io".to_string());
        assert_eq!(parametrize(&mut steps, &p), vec!["email".to_string()]);
        assert_eq!(steps[0].text.as_deref(), Some("{{email}}"));
        let mut run = HashMap::new();
        run.insert("email".to_string(), "you@y.io".to_string());
        assert_eq!(substitute(steps[0].text.as_ref().unwrap(), &run).unwrap(), "you@y.io");
        assert!(substitute("{{nope}}", &run).is_err());
    }

    #[test]
    fn locate_by_exact_locator_then_role_name() {
        let snap = Snapshot {
            elements: vec![el(3, Role::Button, "Save", "css=#save"), el(4, Role::Link, "Help", "aid=help")],
            ..Snapshot::default()
        };
        assert_eq!(locate(&snap, "css=#save"), Some(3));
        assert_eq!(locate(&snap, "css=#old role=link name=\"Help\""), Some(4));
        assert_eq!(locate(&snap, "css=#missing"), None);
    }

    #[test]
    fn parse_recording_keeps_the_projection_and_stop_condition() {
        let input = json!({"op":"parse","text":".row | id=@id","key":"up","repeat":5,"until":"exists:7"});
        let step = steps::parse_step(&input).unwrap();
        let recorded = to_skill_step(&step, &|_| Some("css=#end".into()));
        let mut expected = input;
        expected["until"] = json!("exists:12");
        assert_eq!(skill_step_to_json(&recorded, &|_| Some(12), &HashMap::new()).unwrap(), expected);
    }

    #[test]
    fn recorded_steps_use_locators_not_ids() {
        let step = steps::parse_step(&json!({"op":"click","id":7,"expect":"gone:7"})).unwrap();
        let s = to_skill_step(&step, &|id| if id == 7 { Some("css=#ok".into()) } else { None });
        assert_eq!(s.at.as_deref(), Some("css=#ok"));
        assert_eq!(s.expect.as_deref(), Some("gone:@"));
        assert_eq!(s.expect_at.as_deref(), Some("css=#ok"));
        let snap = Snapshot { elements: vec![el(12, Role::Button, "OK", "css=#ok")], ..Snapshot::default() };
        let v = skill_step_to_json(&s, &|l| locate(&snap, l), &HashMap::new()).unwrap();
        assert_eq!(v, json!({"op":"click","id":12,"expect":"gone:12"}));
    }

    #[test]
    fn a_start_reopens_its_target_in_the_same_kind_and_old_files_still_load() {
        let info = |kind, app: &str| TargetInfo { kind, handle: "h".into(), title: String::new(), app: app.into() };
        for kind in [Kind::Tab, Kind::User, Kind::Window, Kind::Session(Isolate::Desktop), Kind::Session(Isolate::Child)] {
            let app = if matches!(kind, Kind::Tab | Kind::User) { "https://x.io/" } else { "fx.exe" };
            let start = Start::of(&info(kind, app)).unwrap();
            let back: Start = serde_json::from_str(&serde_json::to_string(&start).unwrap()).unwrap();
            assert_eq!((back.target_kind(), back.open.as_str()), (Ok(kind), app));
        }
        assert_eq!(Start::of(&info(Kind::Session(Isolate::Child), "fx.exe")).unwrap().kind, "iso_child");
        assert_eq!(Start::of(&info(Kind::Tab, "about:blank")), None, "a page with no url to open");
        let old: Start = serde_json::from_value(json!({"kind": "win", "open": "notepad.exe"})).unwrap();
        assert_eq!(old.target_kind(), Ok(Kind::Window));
        assert!(Start { kind: "ftp".into(), open: String::new() }.target_kind().unwrap_err().contains("'ftp' is unknown"));
    }

    #[test]
    fn skill_files_round_trip_on_disk() {
        let dir = std::env::temp_dir().join(format!("cua-skill-test-{}", std::process::id()));
        let skills = Skills::with_dir(dir.clone());
        let f = SkillFile {
            name: "login".into(),
            version: 1,
            start: Some(Start { kind: "tab".into(), open: "http://x".into() }),
            targets: HashMap::new(),
            params: vec!["email".into()],
            steps: vec![SkillStep { op: "click".into(), at: Some("css=#go".into()), ..Default::default() }],
        };
        skills.save(&f).unwrap();
        assert_eq!(skills.load("login").unwrap(), f);
        assert_eq!(skills.names(), vec!["login".to_string()]);
        assert!(skills.save(&SkillFile { name: "../evil".into(), ..f.clone() }).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parametrize_leaves_key_chords_and_expect_prefixes_intact() {
        let mut steps = vec![
            SkillStep { op: "key".into(), key: Some("Ctrl+a Backspace".into()), ..Default::default() },
            SkillStep { op: "type".into(), text: Some("a".into()), expect: Some("text:a".into()), ..Default::default() },
        ];
        let mut params = HashMap::new();
        params.insert("letter".into(), "a".into());
        let used = parametrize(&mut steps, &params);
        assert_eq!(used, vec!["letter".to_string()]);
        assert_eq!(steps[0].key.as_deref(), Some("Ctrl+a Backspace"));
        assert_eq!(steps[1].text.as_deref(), Some("{{letter}}"));
        assert_eq!(steps[1].expect.as_deref(), Some("text:{{letter}}"));
    }

    #[test]
    fn parametrize_is_single_pass_and_never_rewrites_earlier_placeholders() {
        let mut steps = vec![SkillStep {
            op: "type".into(),
            text: Some("Hello Alice and name".into()),
            ..Default::default()
        }];
        let mut params = HashMap::new();
        params.insert("name".into(), "Alice".into());
        params.insert("sub".into(), "name".into());
        let used = parametrize(&mut steps, &params);
        assert_eq!(used, vec!["name".to_string(), "sub".to_string()]);
        assert_eq!(steps[0].text.as_deref(), Some("Hello {{name}} and {{sub}}"));
    }

    #[test]
    fn locate_handles_css_name_attribute_and_bare_name() {
        let snap = Snapshot {
            elements: vec![
                el(10, Role::Input, "Email", "other"),
                el(11, Role::Button, "Save", "other2"),
            ],
            ..Snapshot::default()
        };
        assert_eq!(locate(&snap, r#"css=input[name="email"] role=input name="Email""#), Some(10));
        assert_eq!(locate(&snap, r#"name="Save""#), Some(11));
    }

    #[test]
    fn gone_expect_skips_only_wait_or_assert_and_keeps_action_steps() {
        let snap = Snapshot { elements: vec![el(1, Role::Button, "Submit", "css=#go")], ..Snapshot::default() };
        let find = |l: &str| locate(&snap, l);

        let wait_step = SkillStep {
            op: "wait_for".into(),
            expect: Some("gone:@".into()),
            expect_at: Some("css=#spinner".into()),
            ..Default::default()
        };
        assert_eq!(skill_step_to_json(&wait_step, &find, &HashMap::new()).unwrap(), Value::Null);

        let assert_step = SkillStep {
            op: "assert".into(),
            expect: Some("gone:@".into()),
            expect_at: Some("css=#spinner".into()),
            ..Default::default()
        };
        assert_eq!(skill_step_to_json(&assert_step, &find, &HashMap::new()).unwrap(), Value::Null);

        let click_step = SkillStep {
            op: "click".into(),
            at: Some("css=#go".into()),
            expect: Some("gone:@".into()),
            expect_at: Some("css=#spinner".into()),
            ..Default::default()
        };
        let v = skill_step_to_json(&click_step, &find, &HashMap::new()).unwrap();
        assert_eq!(v, json!({"op": "click", "id": 1}));
    }

    #[test]
    fn to_skill_step_preserves_right_middle_and_double_click() {
        for raw in [
            json!({"op": "click", "id": 1, "text": "right"}),
            json!({"op": "click", "id": 1, "text": "middle"}),
            json!({"op": "click", "id": 1, "key": "Ctrl+double"}),
            json!({"op": "dblclick", "id": 1}),
            json!({"op": "rclick", "id": 1}),
            json!({"op": "mclick", "id": 1}),
        ] {
            let orig = steps::parse_step(&raw).unwrap();
            let ss = to_skill_step(&orig, &|_| Some("css=#b".into()));
            let snap = Snapshot { elements: vec![el(1, Role::Button, "B", "css=#b")], ..Snapshot::default() };
            let replayed_json = skill_step_to_json(&ss, &|l| locate(&snap, l), &HashMap::new()).unwrap();
            let replayed = steps::parse_step(&replayed_json).unwrap();
            assert_eq!(replayed.action, orig.action, "round-trip failed for {raw}");
        }
    }

    #[test]
    fn save_validates_before_dropping_recording() {
        let dir = std::env::temp_dir().join(format!("cua-skill-save-val-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Engine::with_skills(
            crate::config::Config::default(),
            crate::engine::Drivers { web: None, desktop: None, isolate: None, user: None },
            Skills::with_dir(dir.clone()),
        );
        tool(&engine, 1, None, &json!({"action": "record"})).unwrap();
        // Empty save error must not drop recording state.
        assert!(tool(&engine, 1, None, &json!({"action": "save", "name": "ok"})).is_err());
        assert!(engine.skills.is_recording(1));

        let step = steps::parse_step(&json!({"op": "click", "id": 1})).unwrap();
        let info = TargetInfo { kind: Kind::Window, handle: "h".into(), title: "T".into(), app: "app.exe".into() };
        engine.skills.record_step(1, "w1", &info, &step, &|_| Some("aid=btn".into()));

        // Invalid name and invalid params must not lose the recorded steps.
        assert!(tool(&engine, 1, None, &json!({"action": "save", "name": "../bad"})).is_err());
        assert!(engine.skills.is_recording(1));
        assert!(tool(&engine, 1, None, &json!({"action": "save", "name": "ok", "params": "not-json"})).is_err());
        assert!(engine.skills.is_recording(1));

        // Now a valid save succeeds and clears recording.
        assert!(tool(&engine, 1, None, &json!({"action": "save", "name": "ok"})).is_ok());
        assert!(!engine.skills.is_recording(1));
        assert_eq!(engine.skills.load("ok").unwrap().steps.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Domain model shared by every driver: elements, snapshots, revisions, deltas.
//!
//! Glossary:
//! - target: one thing an agent drives (browser tab `t1`, desktop window `w2`, child-session window `s3`).
//! - key: a driver-specific stable identity of a UI element (DOM handle, UIA RuntimeId).
//! - id: the short number the model sees (`[12]`); stable for a key within a target.
//! - snapshot: the interactive elements of a target at one moment.
//! - rev: monotonic version of a target's snapshot; bumps whenever content or layout changes.
//! - delta: what changed between two revs, as the model sees it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Role {
    Link,
    Button,
    Input,
    Check,
    Radio,
    Combo,
    Option,
    Item,
    Tab,
    Menu,
    Slider,
    Switch,
    Text,
    Click,
    Dialog,
    Other,
}

impl Role {
    pub fn code(self) -> &'static str {
        match self {
            Role::Link => "link",
            Role::Button => "btn",
            Role::Input => "input",
            Role::Check => "check",
            Role::Radio => "radio",
            Role::Combo => "combo",
            Role::Option => "opt",
            Role::Item => "item",
            Role::Tab => "tab",
            Role::Menu => "menu",
            Role::Slider => "slider",
            Role::Switch => "switch",
            Role::Text => "text",
            Role::Click => "click",
            Role::Dialog => "dialog",
            Role::Other => "el",
        }
    }

    pub fn from_code(s: &str) -> Role {
        match s {
            "link" => Role::Link,
            "btn" => Role::Button,
            "input" => Role::Input,
            "check" => Role::Check,
            "radio" => Role::Radio,
            "combo" => Role::Combo,
            "opt" => Role::Option,
            "item" => Role::Item,
            "tab" => Role::Tab,
            "menu" => Role::Menu,
            "slider" => Role::Slider,
            "switch" => Role::Switch,
            "text" => Role::Text,
            "click" => Role::Click,
            "dialog" => Role::Dialog,
            _ => Role::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Flags(pub u16);

impl Flags {
    pub const DISABLED: u16 = 1;
    pub const CHECKED: u16 = 2;
    pub const SELECTED: u16 = 4;
    pub const EXPANDED: u16 = 8;
    pub const FOCUSED: u16 = 16;
    pub const READONLY: u16 = 32;
    pub const REQUIRED: u16 = 64;
    pub const COLLAPSED: u16 = 128;
    pub const MIXED: u16 = 256;

    const NAMES: [(u16, &'static str); 9] = [
        (Self::DISABLED, "disabled"),
        (Self::CHECKED, "checked"),
        (Self::MIXED, "mixed"),
        (Self::SELECTED, "selected"),
        (Self::EXPANDED, "expanded"),
        (Self::COLLAPSED, "collapsed"),
        (Self::FOCUSED, "focused"),
        (Self::READONLY, "readonly"),
        (Self::REQUIRED, "required"),
    ];

    pub fn has(self, f: u16) -> bool {
        self.0 & f != 0
    }

    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Flags {
        let mut v = 0;
        for n in names {
            if let Some((bit, _)) = Self::NAMES.iter().find(|(_, name)| *name == n) {
                v |= bit;
            }
        }
        Flags(v)
    }

    fn write(self, out: &mut String) {
        for (bit, name) in Self::NAMES {
            if self.0 & bit != 0 {
                out.push(' ');
                out.push_str(name);
            }
        }
    }
}

/// Rectangle in canonical coordinates: physical pixels of the target's client area
/// (window client area for desktop targets, viewport for browser tabs).
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    /// Layout equality tolerant to sub-pixel jitter.
    pub fn same_layout(&self, o: &Rect) -> bool {
        (self.x - o.x).abs() < 1.0
            && (self.y - o.y).abs() < 1.0
            && (self.w - o.w).abs() < 1.0
            && (self.h - o.h).abs() < 1.0
    }
}

/// What a driver reports for one element; `key` is the driver's stable identity.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RawElement {
    pub key: String,
    pub role: Role,
    pub name: String,
    pub value: Option<String>,
    pub flags: Flags,
    pub rect: Rect,
    /// Stable locator for skills (AutomationId, role+name, CSS selector). Never the short id.
    pub locator: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RawSnapshot {
    pub title: String,
    pub location: String,
    pub elements: Vec<RawElement>,
    pub offscreen: u32,
    /// Device pixels per canonical unit reported by the driver (1.0 for desktop).
    pub scale: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Element {
    pub id: u32,
    pub role: Role,
    pub name: String,
    pub value: Option<String>,
    pub flags: Flags,
    pub rect: Rect,
    pub locator: Option<String>,
}

impl Element {
    fn same_content(&self, o: &Element) -> bool {
        self.role == o.role && self.name == o.name && self.value == o.value && self.flags == o.flags
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub title: String,
    pub location: String,
    pub elements: Vec<Element>,
    pub offscreen: u32,
}

impl Snapshot {
    pub fn get(&self, id: u32) -> Option<&Element> {
        self.elements.iter().find(|e| e.id == id)
    }

    fn same_as(&self, o: &Snapshot) -> bool {
        self.title == o.title
            && self.location == o.location
            && self.offscreen == o.offscreen
            && self.elements.len() == o.elements.len()
            && self
                .elements
                .iter()
                .zip(&o.elements)
                .all(|(a, b)| a.id == b.id && a.same_content(b) && a.rect.same_layout(&b.rect))
    }

    pub fn layout_same(&self, o: &Snapshot) -> bool {
        self.elements.len() == o.elements.len()
            && self
                .elements
                .iter()
                .zip(&o.elements)
                .all(|(a, b)| a.id == b.id && a.rect.same_layout(&b.rect))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Delta {
    pub added: Vec<Element>,
    pub removed: Vec<u32>,
    pub changed: Vec<Element>,
    pub layout_changed: bool,
    pub title_changed: bool,
    pub location_changed: bool,
}

impl Delta {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
            && !self.title_changed
            && !self.location_changed
    }
}

pub fn diff(prev: &Snapshot, cur: &Snapshot) -> Delta {
    let prev_by_id: HashMap<u32, &Element> = prev.elements.iter().map(|e| (e.id, e)).collect();
    let cur_ids: HashSet<u32> = cur.elements.iter().map(|e| e.id).collect();
    let mut d = Delta {
        title_changed: prev.title != cur.title,
        location_changed: prev.location != cur.location,
        ..Delta::default()
    };
    for e in &cur.elements {
        match prev_by_id.get(&e.id) {
            None => d.added.push(e.clone()),
            Some(p) => {
                if !p.same_content(e) {
                    d.changed.push(e.clone());
                }
                if !p.rect.same_layout(&e.rect) {
                    d.layout_changed = true;
                }
            }
        }
    }
    for e in &prev.elements {
        if !cur_ids.contains(&e.id) {
            d.removed.push(e.id);
        }
    }
    d
}

pub const NAME_MAX: usize = 60;
pub const VALUE_MAX: usize = 40;

/// Collapse whitespace and cut to `max` chars with an ellipsis.
pub fn clip(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4));
    let mut count = 0;
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            pending_space = count > 0;
            continue;
        }
        if pending_space {
            if count + 1 >= max {
                out.push('…');
                return out;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max {
            out.push('…');
            return out;
        }
        out.push(ch);
        count += 1;
    }
    out
}

/// Multi-line counterpart to [`clip`]: collapses horizontal whitespace inside each line and drops
/// blank lines, while preserving `\n` boundaries so chats, feeds and tables stay readable.
pub fn clip_lines(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4));
    let mut count = 0usize;
    let mut prev = String::new();
    for raw_line in s.lines() {
        // Strip Private Use Area icon-font glyphs (Material/FontAwesome/Telegram icons) and collapse runs.
        let filtered: String = raw_line.chars().filter(|c| !('\u{E000}'..='\u{F8FF}').contains(c)).collect();
        let cleaned = filtered.split_whitespace().collect::<Vec<_>>().join(" ");
        if cleaned.is_empty() || cleaned == prev {
            continue;
        }
        if !out.is_empty() {
            if count + 1 >= max {
                out.push('…');
                return out;
            }
            out.push('\n');
            count += 1;
        }
        for ch in cleaned.chars() {
            if count >= max {
                out.push('…');
                return out;
            }
            out.push(ch);
            count += 1;
        }
        prev = cleaned;
    }
    out
}

fn quote(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        if ch == '"' {
            out.push('\'');
        } else {
            out.push(ch);
        }
    }
    out.push('"');
}

pub fn format_element(e: &Element, out: &mut String) {
    let _ = write!(out, "[{}] {}", e.id, e.role.code());
    if !e.name.is_empty() {
        out.push(' ');
        quote(&e.name, out);
    }
    if let Some(v) = &e.value {
        out.push_str(" =");
        quote(v, out);
    }
    e.flags.write(out);
}

pub const FULL_BUDGET_CHARS: usize = 4_000;

pub fn format_full(target: &str, rev: u64, s: &Snapshot) -> String {
    format_full_budget(target, rev, s, Some(FULL_BUDGET_CHARS))
}

pub fn format_full_budget(target: &str, rev: u64, s: &Snapshot, max_chars: Option<usize>) -> String {
    let mut out = String::with_capacity(64 + s.elements.len().min(120) * 32);
    let _ = write!(out, "{target} rev {rev} ");
    quote(&clip(&s.title, 80), &mut out);
    if !s.location.is_empty() {
        out.push(' ');
        out.push_str(&clip(&s.location, 120));
    }
    out.push('\n');
    let mut shown = 0usize;
    for e in &s.elements {
        let before = out.len();
        format_element(e, &mut out);
        out.push('\n');
        if let Some(limit) = max_chars
            && shown > 0
            && out.len() > limit
        {
            out.truncate(before);
            break;
        }
        shown += 1;
    }
    let clipped = s.elements.len().saturating_sub(shown);
    if clipped > 0 {
        let _ = writeln!(out, "(+{clipped} more elements clipped; use observe find=\"...\" or mode=all)");
    }
    if s.elements.is_empty() {
        out.push_str("(no interactive elements visible)\n");
    }
    if s.offscreen > 0 {
        let _ = writeln!(out, "(+{} offscreen; scroll or mode=all)", s.offscreen);
    }
    out
}

pub fn format_delta(target: &str, from: u64, rev: u64, d: &Delta, s: &Snapshot) -> String {
    let mut out = String::with_capacity(64 + (d.added.len() + d.changed.len()) * 32);
    if d.is_empty() {
        let _ = write!(out, "{target} rev {rev} unchanged since rev {from}");
        if d.layout_changed {
            out.push_str(" (layout moved)");
        }
        out.push('\n');
        return out;
    }
    let _ = write!(
        out,
        "{target} rev {rev} (since {from}: +{} -{} ~{})",
        d.added.len(),
        d.removed.len(),
        d.changed.len()
    );
    if d.title_changed {
        out.push_str(" title ");
        quote(&clip(&s.title, 80), &mut out);
    }
    if d.location_changed {
        out.push(' ');
        out.push_str(&clip(&s.location, 120));
    }
    out.push('\n');
    for e in &d.added {
        out.push('+');
        format_element(e, &mut out);
        out.push('\n');
    }
    for e in &d.changed {
        out.push('~');
        format_element(e, &mut out);
        out.push('\n');
    }
    if !d.removed.is_empty() {
        out.push('-');
        let mut i = 0usize;
        let mut first = true;
        while i < d.removed.len() {
            let start = d.removed[i];
            let mut end = start;
            while i + 1 < d.removed.len() && d.removed[i + 1] == end + 1 {
                i += 1;
                end = d.removed[i];
            }
            if !first {
                out.push(',');
            }
            first = false;
            if end >= start + 2 {
                let _ = write!(out, "[{start}-{end}]");
            } else if end == start + 1 {
                let _ = write!(out, "[{start}],[{end}]");
            } else {
                let _ = write!(out, "[{start}]");
            }
            i += 1;
        }
        out.push('\n');
    }
    if s.offscreen > 0 {
        let _ = writeln!(out, "(+{} offscreen)", s.offscreen);
    }
    out
}

/// Short ids for driver keys, stable for the life of a target.
#[derive(Debug, Default)]
pub struct IdMap {
    next: u32,
    by_key: HashMap<String, u32>,
    by_id: HashMap<u32, String>,
}

impl IdMap {
    pub fn id_for(&mut self, key: &str) -> u32 {
        if let Some(id) = self.by_key.get(key) {
            return *id;
        }
        self.next += 1;
        let id = self.next;
        self.by_key.insert(key.to_string(), id);
        self.by_id.insert(id, key.to_string());
        id
    }

    pub fn key_of(&self, id: u32) -> Option<&str> {
        self.by_id.get(&id).map(String::as_str)
    }

    pub fn ids_for_key(&self, key: &str) -> Option<u32> {
        self.by_key.get(key).copied()
    }

    /// The element `id` now lives under a new key (it was rendered again).
    fn rebind(&mut self, id: u32, key: &str) {
        if let Some(old) = self.by_id.insert(id, key.to_string()) {
            self.by_key.remove(&old);
        }
        self.by_key.insert(key.to_string(), id);
    }

    /// Forget ids whose keys are not in `keep`.
    pub fn retain(&mut self, keep: &HashSet<u32>) {
        self.by_id.retain(|id, _| keep.contains(id));
        self.by_key.retain(|_, id| keep.contains(id));
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

pub const HISTORY: usize = 8;

/// Revision history of one target.
#[derive(Debug, Default)]
pub struct TargetView {
    pub rev: u64,
    history: VecDeque<(u64, Arc<Snapshot>)>,
    pub ids: IdMap,
    pub locators: HashMap<u32, String>,
    /// A look an agent batch took after its last step, used once by the next snapshot.
    pub primed: Option<RawSnapshot>,
}

impl TargetView {
    /// An element that vanished and a new one with the same role and name, each the only one of
    /// its kind, are one element rendered again (a list re-render, an SPA view swap): it keeps its id.
    fn carry_ids(&mut self, raw: &[RawElement]) {
        let Some((_, prev)) = self.history.back() else { return };
        let now: HashSet<&str> = raw.iter().map(|r| r.key.as_str()).collect();
        let mut gone: HashMap<(Role, String), Vec<u32>> = HashMap::new();
        for e in prev.elements.iter().filter(|e| !e.name.is_empty()) {
            if self.ids.key_of(e.id).is_some_and(|k| !now.contains(k)) {
                gone.entry((e.role, e.name.clone())).or_default().push(e.id);
            }
        }
        if gone.is_empty() {
            return;
        }
        let mut fresh: HashMap<(Role, String), Vec<&str>> = HashMap::new();
        for r in raw.iter().filter(|r| !r.name.is_empty() && self.ids.ids_for_key(&r.key).is_none()) {
            fresh.entry((r.role, clip(&r.name, NAME_MAX))).or_default().push(&r.key);
        }
        for (kind, keys) in fresh {
            if let ([key], Some([id])) = (keys.as_slice(), gone.get(&kind).map(Vec::as_slice)) {
                self.ids.rebind(*id, key);
            }
        }
    }

    /// Map a raw driver snapshot to ids and record it; returns the rev it is stored under.
    pub fn ingest(&mut self, raw: RawSnapshot) -> (u64, Arc<Snapshot>) {
        self.carry_ids(&raw.elements);
        let mut elements = Vec::with_capacity(raw.elements.len());
        for r in raw.elements {
            let id = self.ids.id_for(&r.key);
            if let Some(loc) = &r.locator {
                self.locators.insert(id, loc.clone());
            }
            elements.push(Element {
                id,
                role: r.role,
                name: clip(&r.name, NAME_MAX),
                value: r.value.map(|v| clip(&v, VALUE_MAX)),
                flags: r.flags,
                rect: r.rect,
                locator: r.locator,
            });
        }
        let snap = Snapshot {
            title: raw.title,
            location: raw.location,
            elements,
            offscreen: raw.offscreen,
        };
        if let Some((rev, last)) = self.history.back()
            && last.same_as(&snap) {
                return (*rev, last.clone());
            }
        self.rev += 1;
        let snap = Arc::new(snap);
        self.history.push_back((self.rev, snap.clone()));
        while self.history.len() > HISTORY {
            self.history.pop_front();
        }
        self.prune_ids();
        (self.rev, snap)
    }

    fn prune_ids(&mut self) {
        if self.ids.len() < 4096 {
            return;
        }
        let keep: HashSet<u32> = self
            .history
            .iter()
            .flat_map(|(_, s)| s.elements.iter().map(|e| e.id))
            .collect();
        self.ids.retain(&keep);
        self.locators.retain(|id, _| keep.contains(id));
    }

    pub fn get(&self, rev: u64) -> Option<Arc<Snapshot>> {
        self.history.iter().find(|(r, _)| *r == rev).map(|(_, s)| s.clone())
    }

    pub fn latest(&self) -> Option<(u64, Arc<Snapshot>)> {
        self.history.back().map(|(r, s)| (*r, s.clone()))
    }
}

/// Format web layout audit JSON returned by `__cua.layout()`.
pub fn format_web_layout(id: &str, v: &serde_json::Value) -> String {
    let vw = v["vw"].as_u64().unwrap_or(0);
    let vh = v["vh"].as_u64().unwrap_or(0);
    let dpr = v["dpr"].as_f64().unwrap_or(1.0);
    let els = v["elements"].as_u64().unwrap_or(0);
    let texts = v["texts"].as_u64().unwrap_or(0);
    let issues = v["issues"].as_array().cloned().unwrap_or_default();
    let mut out = format!("{id} layout {vw}x{vh} dpr={dpr:.2} ({els} controls, {texts} texts, {} issues)\n", issues.len());
    if issues.is_empty() {
        out.push_str("(no layout overlaps, clipping, or occlusion found)\n");
    } else {
        for item in issues {
            if let Some(s) = item.as_str() {
                out.push_str("- ");
                out.push_str(s);
                out.push('\n');
            }
        }
    }
    out
}

/// Pure pairwise rect overlap audit over a snapshot's elements (for desktop UIA windows).
pub fn layout_audit(id: &str, rev: u64, snap: &Snapshot) -> String {
    let mut issues = Vec::new();
    let els: Vec<&Element> = snap.elements.iter().filter(|e| e.rect.w >= 4.0 && e.rect.h >= 4.0).collect();
    for i in 0..els.len() {
        for j in (i + 1)..els.len() {
            if issues.len() >= 25 {
                break;
            }
            let (a, b) = (els[i], els[j]);
            let contains = |outer: &Rect, inner: &Rect| {
                inner.x >= outer.x - 1.0
                    && inner.y >= outer.y - 1.0
                    && inner.x + inner.w <= outer.x + outer.w + 1.0
                    && inner.y + inner.h <= outer.y + outer.h + 1.0
            };
            if contains(&a.rect, &b.rect) || contains(&b.rect, &a.rect) {
                continue;
            }
            let ix = (a.rect.x + a.rect.w).min(b.rect.x + b.rect.w) - a.rect.x.max(b.rect.x);
            let iy = (a.rect.y + a.rect.h).min(b.rect.y + b.rect.h) - a.rect.y.max(b.rect.y);
            if ix < 4.0 || iy < 4.0 {
                continue;
            }
            let min_area = (a.rect.w * a.rect.h).min(b.rect.w * b.rect.h);
            if min_area <= 0.0 || (ix * iy) / min_area < 0.15 {
                continue;
            }
            issues.push(format!(
                "overlap: [{}] {} \"{}\" and [{}] {} \"{}\" ({:.0}x{:.0}px)",
                a.id,
                a.role.code(),
                clip(&a.name, 30),
                b.id,
                b.role.code(),
                clip(&b.name, 30),
                ix,
                iy
            ));
        }
    }
    let mut out = format!("{id} rev {rev} layout ({} elements, {} issues)\n", els.len(), issues.len());
    if issues.is_empty() {
        out.push_str("(no overlapping controls found)\n");
    } else {
        for issue in issues {
            out.push_str("- ");
            out.push_str(&issue);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(key: &str, role: Role, name: &str) -> RawElement {
        RawElement {
            key: key.into(),
            role,
            name: name.into(),
            value: None,
            flags: Flags::default(),
            rect: Rect { x: 0.0, y: 0.0, w: 10.0, h: 10.0 },
            locator: None,
        }
    }

    fn snap(elements: Vec<RawElement>) -> RawSnapshot {
        RawSnapshot { title: "T".into(), location: "u".into(), elements, offscreen: 0, scale: 1.0 }
    }

    #[test]
    fn a_re_rendered_element_keeps_its_id() {
        let mut v = TargetView::default();
        let (_, a) = v.ingest(snap(vec![raw("k1", Role::Combo, "Sort by"), raw("k2", Role::Input, "Search")]));
        let sort = a.elements[0].id;
        // The list re-renders: same combo, new DOM node (new key).
        let (_, b) = v.ingest(snap(vec![raw("k9", Role::Combo, "Sort by"), raw("k2", Role::Input, "Search")]));
        assert_eq!(b.elements[0].id, sort);
        assert_eq!(v.ids.key_of(sort), Some("k9"));
    }

    #[test]
    fn look_alikes_and_other_roles_get_new_ids() {
        let mut v = TargetView::default();
        let (_, a) = v.ingest(snap(vec![raw("k1", Role::Button, "Add"), raw("k2", Role::Button, "Add"), raw("k3", Role::Button, "Save")]));
        let old: Vec<u32> = a.elements.iter().map(|e| e.id).collect();
        let (_, b) = v.ingest(snap(vec![raw("k4", Role::Button, "Add"), raw("k5", Role::Button, "Add"), raw("k6", Role::Link, "Save")]));
        assert!(b.elements.iter().all(|e| !old.contains(&e.id)), "{:?} vs {old:?}", b.elements.iter().map(|e| e.id).collect::<Vec<_>>());
    }

    #[test]
    fn full_listing_is_compact() {
        let mut v = TargetView::default();
        let mut save = raw("a", Role::Button, "Save");
        save.flags = Flags(Flags::DISABLED);
        let mut email = raw("b", Role::Input, "Email");
        email.value = Some("".into());
        let (rev, s) = v.ingest(snap(vec![save, email]));
        let text = format_full("t1", rev, &s);
        assert_eq!(text, "t1 rev 1 \"T\" u\n[1] btn \"Save\" disabled\n[2] input \"Email\" =\"\"\n");
    }

    #[test]
    fn same_content_keeps_rev_and_ids_are_stable() {
        let mut v = TargetView::default();
        let (r1, _) = v.ingest(snap(vec![raw("a", Role::Button, "Ok"), raw("b", Role::Link, "Home")]));
        let (r2, s2) = v.ingest(snap(vec![raw("b", Role::Link, "Home"), raw("a", Role::Button, "Ok")]));
        assert_eq!(r1, 1);
        assert_eq!(r2, 2, "order change is a change");
        assert_eq!(s2.elements[0].id, 2);
        let (r3, _) = v.ingest(snap(vec![raw("b", Role::Link, "Home"), raw("a", Role::Button, "Ok")]));
        assert_eq!(r3, 2);
    }

    #[test]
    fn delta_shows_added_removed_changed() {
        let mut v = TargetView::default();
        let (r1, s1) = v.ingest(snap(vec![raw("a", Role::Button, "Next"), raw("b", Role::Check, "Remember")]));
        let mut chk = raw("b", Role::Check, "Remember");
        chk.flags = Flags(Flags::CHECKED);
        let (r2, s2) = v.ingest(snap(vec![chk, raw("c", Role::Link, "Help")]));
        let d = diff(&s1, &s2);
        let text = format_delta("t1", r1, r2, &d, &s2);
        assert_eq!(text, "t1 rev 2 (since 1: +1 -1 ~1)\n+[3] link \"Help\"\n~[2] check \"Remember\" checked\n-[1]\n");
    }

    #[test]
    fn unchanged_delta_is_one_line() {
        let mut v = TargetView::default();
        let (r1, s1) = v.ingest(snap(vec![raw("a", Role::Button, "Next")]));
        let d = diff(&s1, &s1);
        assert_eq!(format_delta("w2", r1, r1, &d, &s1), "w2 rev 1 unchanged since rev 1\n");
    }

    #[test]
    fn layout_only_change_bumps_rev_but_reads_unchanged() {
        let mut v = TargetView::default();
        let (r1, s1) = v.ingest(snap(vec![raw("a", Role::Button, "Next")]));
        let mut moved = raw("a", Role::Button, "Next");
        moved.rect.y = 300.0;
        let (r2, s2) = v.ingest(snap(vec![moved]));
        assert_eq!(r2, r1 + 1);
        let d = diff(&s1, &s2);
        assert!(d.layout_changed);
        assert_eq!(format_delta("t1", r1, r2, &d, &s2), "t1 rev 2 unchanged since rev 1 (layout moved)\n");
    }

    #[test]
    fn clip_collapses_whitespace_and_cuts() {
        assert_eq!(clip("  Sign \n\t in  ", 60), "Sign in");
        assert_eq!(clip("abcdefghij", 5), "abcde…");
        assert_eq!(clip("ab cd ef", 5), "ab cd…");
    }

    #[test]
    fn quotes_inside_names_do_not_break_the_line() {
        let mut out = String::new();
        format_element(
            &Element {
                id: 4,
                role: Role::Link,
                name: "Say \"hi\"".into(),
                value: None,
                flags: Flags::default(),
                rect: Rect::default(),
                locator: None,
            },
            &mut out,
        );
        assert_eq!(out, "[4] link \"Say 'hi'\"");
    }

    #[test]
    fn history_is_bounded() {
        let mut v = TargetView::default();
        for i in 0..20 {
            v.ingest(snap(vec![raw(&format!("k{i}"), Role::Button, &format!("x{i}"))]));
        }
        assert!(v.get(1).is_none());
        assert!(v.get(20).is_some());
        assert_eq!(v.latest().unwrap().0, 20);
    }

    #[test]
    fn layout_audit_flags_overlapping_siblings_and_ignores_nested_containers() {
        let mut a = raw("a", Role::Button, "Save");
        a.rect = Rect { x: 10.0, y: 10.0, w: 80.0, h: 30.0 };
        let mut b = raw("b", Role::Button, "Cancel");
        b.rect = Rect { x: 60.0, y: 15.0, w: 80.0, h: 30.0 };
        let mut outer = raw("o", Role::Item, "Row");
        outer.rect = Rect { x: 200.0, y: 10.0, w: 200.0, h: 40.0 };
        let mut inner = raw("i", Role::Button, "Edit");
        inner.rect = Rect { x: 210.0, y: 15.0, w: 50.0, h: 25.0 };
        let mut v = TargetView::default();
        let (rev, s) = v.ingest(snap(vec![a, b, outer, inner]));
        let report = layout_audit("w1", rev, &s);
        assert!(report.contains("1 issues"), "{report}");
        assert!(report.contains("Save") && report.contains("Cancel"), "{report}");
        assert!(!report.contains("Row"), "nested elements are not flagged as overlap: {report}");
    }

    #[test]
    fn format_full_budget_clips_dense_pages_with_hint() {
        let mut v = TargetView::default();
        let els: Vec<RawElement> = (0..250)
            .map(|i| raw(&format!("k{i}"), Role::Button, &format!("Interactive button number {i} with label")))
            .collect();
        let (rev, s) = v.ingest(snap(els));
        let compact = format_full("u1", rev, &s);
        assert!(compact.len() <= FULL_BUDGET_CHARS + 120, "len={}", compact.len());
        assert!(compact.contains("more elements clipped; use observe find="), "{compact}");
        let wide = format_full_budget("u1", rev, &s, None);
        assert!(wide.len() > FULL_BUDGET_CHARS * 2);
    }
}

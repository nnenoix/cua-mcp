//! UI Automation reading: the UIA wrapper, element walks, snapshots and their refresh in parts.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, SAFEARRAY};
use windows::Win32::System::Ole::{SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::core::{BSTR, Interface};

use super::{Agile, DesktopDriver, MENU_KEY, Version, ensure_mta, events, focus_of, hwnd, version, version_with_gen, watch_window};
use crate::model::{Flags, RawElement, RawSnapshot, Rect, Role};
use crate::win;

const INTERACTIVE: [UIA_CONTROLTYPE_ID; 15] = [
    UIA_ButtonControlTypeId,
    UIA_SplitButtonControlTypeId,
    UIA_CheckBoxControlTypeId,
    UIA_RadioButtonControlTypeId,
    UIA_ComboBoxControlTypeId,
    UIA_EditControlTypeId,
    UIA_DocumentControlTypeId,
    UIA_HyperlinkControlTypeId,
    UIA_ListItemControlTypeId,
    UIA_TreeItemControlTypeId,
    UIA_DataItemControlTypeId,
    UIA_MenuItemControlTypeId,
    UIA_TabItemControlTypeId,
    UIA_SliderControlTypeId,
    UIA_SpinnerControlTypeId,
];

fn role_of(ct: UIA_CONTROLTYPE_ID, class: &str) -> Role {
    match ct {
        UIA_ButtonControlTypeId | UIA_SplitButtonControlTypeId => Role::Button,
        UIA_CheckBoxControlTypeId => {
            if class.contains("ToggleSwitch") {
                Role::Switch
            } else {
                Role::Check
            }
        }
        UIA_RadioButtonControlTypeId => Role::Radio,
        UIA_ComboBoxControlTypeId => Role::Combo,
        UIA_EditControlTypeId => Role::Input,
        UIA_DocumentControlTypeId => Role::Text,
        UIA_HyperlinkControlTypeId => Role::Link,
        UIA_ListItemControlTypeId | UIA_TreeItemControlTypeId | UIA_DataItemControlTypeId => Role::Item,
        UIA_MenuItemControlTypeId => Role::Menu,
        UIA_TabItemControlTypeId => Role::Tab,
        UIA_SliderControlTypeId | UIA_SpinnerControlTypeId => Role::Slider,
        _ => Role::Other,
    }
}

struct SafeArrayGuard(*mut SAFEARRAY);

impl Drop for SafeArrayGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = SafeArrayDestroy(self.0);
            }
        }
    }
}

fn runtime_key(el: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let sa: *mut SAFEARRAY = el.GetRuntimeId().ok()?;
        if sa.is_null() {
            return None;
        }
        let _guard = SafeArrayGuard(sa);
        let lo = SafeArrayGetLBound(sa, 1).ok()?;
        let hi = SafeArrayGetUBound(sa, 1).ok()?;
        let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
        SafeArrayAccessData(sa, &mut data).ok()?;
        let n = hi.saturating_sub(lo).saturating_add(1).max(0) as usize;
        let mut key = String::from("r");
        if n > 0 && !data.is_null() {
            let s = std::slice::from_raw_parts(data as *const i32, n);
            for v in s {
                key.push('.');
                key.push_str(&format!("{v:x}"));
            }
        }
        let _ = SafeArrayUnaccessData(sa);
        Some(key)
    }
}

fn var_str(v: &VARIANT) -> Option<String> {
    BSTR::try_from(v).ok().map(|b| b.to_string())
}

fn cached_bool(el: &IUIAutomationElement, p: UIA_PROPERTY_ID) -> bool {
    unsafe { el.GetCachedPropertyValue(p) }.ok().and_then(|v| bool::try_from(&v).ok()).unwrap_or(false)
}

fn cached_i32(el: &IUIAutomationElement, p: UIA_PROPERTY_ID) -> Option<i32> {
    unsafe { el.GetCachedPropertyValue(p) }.ok().and_then(|v| i32::try_from(&v).ok())
}

pub(super) struct Uia {
    pub(super) auto: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    pub(super) interactive: IUIAutomationCondition,
    text_cond: IUIAutomationCondition,
}

impl Uia {
    pub(super) fn new() -> Result<Uia, String> {
        ensure_mta();
        // UIAutomationCore's first setup in a process fails (E_FAIL) when threads create it at once.
        static CREATE: Mutex<()> = Mutex::new(());
        let _one = CREATE.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let auto: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).map_err(|e| format!("UIA: {e}"))?;
            if let Ok(a2) = auto.cast::<IUIAutomation2>() {
                // Pattern calls must never move keyboard focus.
                let _ = a2.SetAutoSetFocus(false);
                let _ = a2.SetConnectionTimeout(2000);
                let _ = a2.SetTransactionTimeout(5000);
            }
            let cache = auto.CreateCacheRequest().map_err(|e| e.to_string())?;
            for p in [
                UIA_ControlTypePropertyId,
                UIA_NamePropertyId,
                UIA_AutomationIdPropertyId,
                UIA_ClassNamePropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_IsEnabledPropertyId,
                UIA_HasKeyboardFocusPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_NativeWindowHandlePropertyId,
                UIA_ValueValuePropertyId,
                UIA_ValueIsReadOnlyPropertyId,
                UIA_ToggleToggleStatePropertyId,
                UIA_SelectionItemIsSelectedPropertyId,
                UIA_ExpandCollapseExpandCollapseStatePropertyId,
                UIA_IsValuePatternAvailablePropertyId,
                UIA_IsTogglePatternAvailablePropertyId,
                UIA_IsSelectionItemPatternAvailablePropertyId,
                UIA_IsExpandCollapsePatternAvailablePropertyId,
            ] {
                cache.AddProperty(p).map_err(|e| e.to_string())?;
            }
            let mut cond: Option<IUIAutomationCondition> = None;
            for ct in INTERACTIVE {
                let c = auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(ct.0)).map_err(|e| e.to_string())?;
                cond = Some(match cond {
                    None => c,
                    Some(prev) => auto.CreateOrCondition(&prev, &c).map_err(|e| e.to_string())?,
                });
            }
            let interactive = cond.ok_or("no condition")?;
            let mut tc: Option<IUIAutomationCondition> = None;
            for ct in [UIA_TextControlTypeId, UIA_EditControlTypeId, UIA_DocumentControlTypeId, UIA_ButtonControlTypeId, UIA_ListItemControlTypeId, UIA_HeaderItemControlTypeId, UIA_GroupControlTypeId] {
                let c = auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(ct.0)).map_err(|e| e.to_string())?;
                tc = Some(match tc {
                    None => c,
                    Some(prev) => auto.CreateOrCondition(&prev, &c).map_err(|e| e.to_string())?,
                });
            }
            Ok(Uia { auto, cache, interactive, text_cond: tc.ok_or("no condition")? })
        }
    }
}

/// Where a look takes elements from: the client area and a classic menu bar above it (it lies
/// outside the client area).
fn look_area(h: HWND) -> RECT {
    let (cx, cy, cw, ch) = win::client_rect_screen(h).unwrap_or((0, 0, 0, 0));
    let area = RECT { left: cx, top: cy, right: cx + cw, bottom: cy + ch };
    match win::menu_bar(h) {
        Some(bar) => RECT { left: area.left.min(bar.left), top: area.top.min(bar.top), right: area.right.max(bar.right), bottom: area.bottom.max(bar.bottom) },
        None => area,
    }
}

/// Add the elements of `arr` with some area inside `area` (all of them for None), each key once.
fn take_elements(arr: &IUIAutomationElementArray, area: Option<RECT>, seen: &mut HashSet<String>, out: &mut Vec<(String, IUIAutomationElement)>) {
    for i in 0..unsafe { arr.Length() }.unwrap_or(0) {
        let Ok(el) = (unsafe { arr.GetElement(i) }) else { continue };
        if let Some(area) = area {
            let r = unsafe { el.CachedBoundingRectangle() }.unwrap_or_default();
            let visible = r.right > r.left && r.bottom > r.top && r.right > area.left && r.bottom > area.top && r.left < area.right && r.top < area.bottom;
            if !visible {
                continue;
            }
        }
        // Some toolkits (Qt) also list an open popup's items under the window itself.
        if let Some(k) = runtime_key(&el)
            && seen.insert(k.clone())
        {
            out.push((k, el));
        }
    }
}

/// The window an element belongs to: its own, or the one its runtime id names.
fn element_owner(key: &str, el: &IUIAutomationElement) -> Option<isize> {
    let own = unsafe { el.CachedNativeWindowHandle() }.ok().filter(|w| !w.is_invalid());
    own.map(|w| w.0 as isize).or_else(|| owner_of_key(key))
}

/// Hash of what a window shows by itself: text, rectangle, visible and enabled state.
fn window_look(c: HWND) -> u64 {
    use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, GetWindowLongW, GetWindowRect, InternalGetWindowText, WS_DISABLED, WS_VISIBLE};
    let mut buf = [0u16; 512];
    let n = unsafe { InternalGetWindowText(c, &mut buf) }.max(0) as usize;
    let mut r = RECT::default();
    let style = unsafe {
        let _ = GetWindowRect(c, &mut r);
        GetWindowLongW(c, GWL_STYLE) as u32 & (WS_VISIBLE.0 | WS_DISABLED.0)
    };
    let text = buf[..n].iter().flat_map(|u| u.to_le_bytes());
    fnv(0xcbf2_9ce4_8422_2325, text.chain([r.left, r.top, r.right, r.bottom, style as i32].into_iter().flat_map(i32::to_le_bytes)))
}

/// The look of the window a look is taken of: its own look and the area elements are taken from
/// (a menu bar coming or going moves the client area without moving the window).
fn frame_look(h: HWND) -> u64 {
    let a = look_area(h);
    fnv(window_look(h), [a.left, a.top, a.right, a.bottom].into_iter().flat_map(i32::to_le_bytes))
}

fn fnv(mut acc: u64, bytes: impl IntoIterator<Item = u8>) -> u64 {
    for b in bytes {
        acc ^= b as u64;
        acc = acc.wrapping_mul(0x100_0000_01b3);
    }
    acc
}

/// Child windows past which a window is always read whole.
const CHILDREN_MAX: usize = 3000;

/// The child windows of `h`, all levels, in window order (none past `CHILDREN_MAX`).
fn children(h: HWND) -> Vec<Child> {
    use windows::Win32::UI::WindowsAndMessaging::{GA_PARENT, GWL_STYLE, GetAncestor, GetWindowLongW, WS_VISIBLE};
    let all = win::children_of(h);
    if all.len() > CHILDREN_MAX {
        return Vec::new();
    }
    all.into_iter()
        .map(|c| Child {
            hwnd: c.0 as isize,
            parent: unsafe { GetAncestor(c, GA_PARENT) }.0 as isize,
            look: window_look(c),
            label: win::class(c).to_ascii_lowercase().contains("static"),
            visible: unsafe { GetWindowLongW(c, GWL_STYLE) } as u32 & WS_VISIBLE.0 != 0,
        })
        .collect()
}

pub(super) struct Cached {
    version: Version,
    at: Instant,
    /// When the window was last read whole: refreshed parts keep the rest no longer than CACHE_MAX_AGE.
    full_at: Instant,
    all: bool,
    snap: RawSnapshot,
    /// What refreshing the look in parts needs; None when it cannot be done exactly.
    parts: Option<Parts>,
}

/// A look's child windows and the window each of its elements belongs to.
struct Parts {
    /// Every child window, all levels, before the look was taken.
    children: Vec<Child>,
    /// The window's frame look: when it moves, every element moves.
    root: u64,
    /// Owner window of each UI Automation element of the look, in order (classic menu items follow).
    owners: Vec<isize>,
}

/// A child window as a look saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Child {
    hwnd: isize,
    parent: isize,
    /// Hash of its text, rectangle, visible and enabled state.
    look: u64,
    /// A static label: UIA names the control after it from its text.
    label: bool,
    visible: bool,
}

/// Top-level children read again at most; past this the whole window is read.
const MAX_PARTS: usize = 8;

/// Where an element of a refreshed look comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    /// The element at this index of the cached look.
    Kept(usize),
    /// Element `.1` read from re-read part `.0`.
    Read(usize, usize),
}

/// The window a Win32 UIA runtime id belongs to: `[0x2a, hwnd, ...]`.
fn owner_of_key(key: &str) -> Option<isize> {
    let mut parts = key.strip_prefix("r.2a.")?.split('.');
    u32::from_str_radix(parts.next()?, 16).ok().map(|h| h as i32 as isize)
}

/// Each window (and the root itself) mapped to the direct child of `root` that holds it.
fn tops_of(root: isize, children: &[Child]) -> HashMap<isize, isize> {
    let parent: HashMap<isize, isize> = children.iter().map(|c| (c.hwnd, c.parent)).collect();
    let mut tops = HashMap::with_capacity(children.len() + 1);
    tops.insert(root, root);
    for c in children {
        let mut at = c.hwnd;
        for _ in 0..children.len() {
            match parent.get(&at) {
                Some(&p) if p == root => {
                    tops.insert(c.hwnd, at);
                    break;
                }
                Some(&p) => at = p,
                None => break,
            }
        }
    }
    tops
}

/// The top-level children to read again, in window order; None when the window must be read whole:
/// its child windows changed, it has none, it or a window outside it changed, or too much did.
/// `changed` must be read again; `focus` is where the keyboard focus is now, if it is in the window.
fn dirty_tops(root: isize, was: &[Child], now: &[Child], changed: &[isize], focus: Option<isize>) -> Option<Vec<isize>> {
    let same_layout = was.len() == now.len() && was.iter().zip(now).all(|(a, b)| a.hwnd == b.hwnd && a.parent == b.parent);
    if was.is_empty() || !same_layout {
        return None;
    }
    let tops = tops_of(root, now);
    let index: HashMap<isize, usize> = now.iter().enumerate().map(|(i, c)| (c.hwnd, i)).collect();
    let mut dirty = std::collections::BTreeSet::new();
    let silent = was.iter().zip(now).filter(|(a, b)| a.look != b.look).map(|(_, b)| b.hwnd);
    for h in changed.iter().copied().chain(silent) {
        let top = *tops.get(&h).filter(|&&t| t != root)?;
        dirty.insert(index[&top]);
    }
    if let Some(top) = focus.and_then(|f| tops.get(&f)).filter(|&&t| t != root) {
        dirty.insert(index[top]);
    }
    // UIA names a control after the label before it, past hidden windows and other labels.
    for i in dirty.clone() {
        if !now[i].label {
            continue;
        }
        for (j, c) in now.iter().enumerate().skip(i + 1).filter(|(_, c)| c.parent == root) {
            dirty.insert(j);
            if c.visible && !c.label {
                break;
            }
        }
    }
    (dirty.len() <= MAX_PARTS).then(|| dirty.into_iter().map(|i| now[i].hwnd).collect())
}

/// How a look with `old` elements (key, owner window) becomes the look with each re-read part
/// (its top-level child and the elements read under it) in place of what it held; None when that
/// cannot be told exactly and the window must be read whole.
fn splice(old: &[(&str, isize)], parts: &[(isize, Vec<(&str, isize)>)], tops: &HashMap<isize, isize>) -> Option<Vec<Pick>> {
    let old_tops = old.iter().map(|(_, o)| tops.get(o).copied()).collect::<Option<Vec<isize>>>()?;
    // Where each part's run of elements starts in the old look.
    let mut starts = HashMap::new();
    for (p, (top, read)) in parts.iter().enumerate() {
        if read.iter().any(|(_, o)| tops.get(o) != Some(top)) {
            return None;
        }
        let run: Vec<usize> = (0..old.len()).filter(|&i| old_tops[i] == *top).collect();
        match (run.first(), run.last()) {
            (Some(&a), Some(&b)) if b - a + 1 == run.len() => {
                starts.insert(a, p);
            }
            (Some(_), _) => return None,
            (None, _) if !read.is_empty() => return None,
            (None, _) => {}
        }
    }
    let reread: HashSet<isize> = parts.iter().map(|(t, _)| *t).collect();
    let mut picks = Vec::with_capacity(old.len());
    for (i, top) in old_tops.iter().enumerate() {
        if let Some(&p) = starts.get(&i) {
            picks.extend((0..parts[p].1.len()).map(|j| Pick::Read(p, j)));
        } else if !reread.contains(top) {
            picks.push(Pick::Kept(i));
        }
    }
    let key = |p: &Pick| match *p {
        Pick::Kept(i) => old[i].0,
        Pick::Read(p, j) => parts[p].1[j].0,
    };
    let mut seen = HashSet::with_capacity(picks.len());
    picks.iter().all(|p| seen.insert(key(p))).then_some(picks)
}

/// A cached snapshot is trusted this long even without change events.
const CACHE_MAX_AGE: Duration = Duration::from_secs(10);

/// Elements a look of the visible part of a window keeps at most.
const ELEMENTS_MAX: usize = 400;

/// How long a refresh waits at most for the hook thread to handle the events queued to it.
const FLUSH_MAX: Duration = Duration::from_millis(50);

fn is_uia_transient(err: &str) -> bool {
    let lo = err.to_ascii_lowercase();
    lo.contains("0x80131505")
        || lo.contains("0x800705b4")
        || lo.contains("0x8001010a")
        || lo.contains("0x8001010d")
        || lo.contains("0x80040201")
        || lo.contains("timeout")
        || lo.contains("timed out")
        || lo.contains("превышения времени")
}

impl DesktopDriver {
    pub(super) fn elements_of(&self, handle: &str, all: bool) -> Result<(Vec<(String, IUIAutomationElement)>, bool), String> {
        ensure_mta();
        let h = hwnd(handle)?;
        let u = &self.uia.0;
        let t0 = Instant::now();
        let root = match unsafe { u.auto.ElementFromHandle(h) } {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("UIA window: {e}");
                if is_uia_transient(&msg) && win::hwnd_from(handle).is_some() {
                    crate::log!("uia busy on {handle} ({msg}); degrading to empty snapshot");
                    return Ok((Vec::new(), true));
                }
                return Err(msg);
            }
        };
        let t1 = t0.elapsed();
        let arr = match unsafe { root.FindAllBuildCache(TreeScope_Descendants, &u.interactive, &u.cache) } {
            Ok(a) => a,
            Err(e) => {
                let msg = format!("UIA find: {e}");
                if is_uia_transient(&msg) && win::hwnd_from(handle).is_some() {
                    crate::log!("uia find busy on {handle} ({msg}); degrading to empty snapshot");
                    return Ok((Vec::new(), true));
                }
                return Err(msg);
            }
        };
        let t2 = t0.elapsed();
        let n = unsafe { arr.Length() }.unwrap_or(0);
        if std::env::var_os("CUA_TRACE_UIA").is_some() {
            crate::log!("uia root {}us find {}us n={n}", t1.as_micros(), (t2 - t1).as_micros());
        }
        let mut out = Vec::with_capacity(n as usize);
        let mut seen = HashSet::new();
        take_elements(&arr, (!all).then(|| look_area(h)), &mut seen, &mut out);
        // Menus and drop-downs open as windows of their own: their items belong to this window's list.
        for p in win::popups_over(h) {
            let mut area = RECT::default();
            let found = unsafe { u.auto.ElementFromHandle(p) }.and_then(|r| unsafe { r.FindAllBuildCache(TreeScope_Descendants, &u.interactive, &u.cache) });
            if let Ok(parr) = found
                && unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(p, &mut area) }.is_ok()
            {
                take_elements(&parr, (!all).then_some(area), &mut seen, &mut out);
            }
        }
        Ok((out, false))
    }

    /// A look at a window, and whether it was refreshed in parts rather than read whole.
    pub(super) fn snapshot_parts(&self, handle: &str, all: bool) -> Result<(RawSnapshot, bool), String> {
        let h = hwnd(handle)?;
        let pid = win::content_pid(h);
        // Read the version before looking, so a change during the walk invalidates the result.
        let trusted = watch_window(h);
        let mut v = version(h);
        if trusted
            && let Some(c) = self.cache.lock().unwrap().get(handle)
                && c.version == v && c.all == all && c.at.elapsed() < CACHE_MAX_AGE {
                    return Ok((c.snap.clone(), false));
                }
        // Changes are taken on every read, so what a full read covered never reaches a later refresh.
        let refreshable = trusted && !all && self.cache.lock().unwrap().get(handle).is_some_and(|c| c.parts.is_some());
        if refreshable && events::flush(FLUSH_MAX) {
            // Events queued before the look now count in both the version and the changes atomically.
            let (generation, dirty) = events::take_dirty_with_generation(h);
            v = version_with_gen(h, generation);
            if let events::Dirty::Partial(reported) = dirty
                && let Some(snap) = self.refresh(handle, h, v, &reported)
            {
                return Ok((snap, true));
            }
        } else {
            let (generation, _) = events::take_dirty_with_generation(h);
            v = version_with_gen(h, generation);
        }
        // Read before the walk like the version: a child window added during it fails the next layout check.
        let layout = (trusted && !all).then(|| (children(h), frame_look(h), win::popups_over(h).is_empty()));
        let t0 = Instant::now();
        let (els, uia_busy) = self.elements_of(handle, all)?;
        let t1 = t0.elapsed();
        let parts = if uia_busy {
            None
        } else {
            layout.and_then(|(children, root, no_popup)| {
                let known: HashSet<isize> = children.iter().map(|c| c.hwnd).chain([h.0 as isize]).collect();
                let owners = els.iter().map(|(k, el)| element_owner(k, el).filter(|o| known.contains(o))).collect::<Option<Vec<_>>>()?;
                (no_popup && !children.is_empty() && els.len() <= ELEMENTS_MAX).then_some(Parts { children, root, owners })
            })
        };
        let mut raw = Vec::with_capacity(els.len());
        let mut store = HashMap::with_capacity(els.len());
        for (k, el) in els.into_iter().take(if all { 1500 } else { ELEMENTS_MAX }) {
            raw.push(self.raw_element(h, &k, &el));
            store.insert(k, Agile(el));
        }
        if std::env::var_os("CUA_TRACE_UIA").is_some() {
            crate::log!("uia snapshot elements {}us convert {}us", t1.as_micros(), (t0.elapsed() - t1).as_micros());
        }
        raw.extend(self.menu_elements(h, handle));
        self.elements.lock().unwrap().insert(handle.to_string(), store);
        let snap = RawSnapshot {
            title: win::title(h),
            location: win::exe_name(&win::process_path(pid)),
            elements: raw,
            offscreen: 0,
            scale: 1.0,
        };
        if trusted && !uia_busy {
            let now = Instant::now();
            self.cache.lock().unwrap().insert(handle.to_string(), Cached { version: v, at: now, full_at: now, all, snap: snap.clone(), parts });
        }
        Ok((snap, false))
    }

    /// The elements under one child window (itself included), as a full walk would take them.
    fn elements_under(&self, h: HWND, child: isize) -> Option<Vec<(String, IUIAutomationElement)>> {
        let u = &self.uia.0;
        let el = unsafe { u.auto.ElementFromHandle(HWND(child as *mut core::ffi::c_void)) }.ok()?;
        let arr = unsafe { el.FindAllBuildCache(TreeScope_Subtree, &u.interactive, &u.cache) }.ok()?;
        let mut out = Vec::new();
        take_elements(&arr, Some(look_area(h)), &mut HashSet::new(), &mut out);
        Some(out)
    }

    /// The look of `handle` with only the child windows that changed read again; None when that
    /// cannot give exactly what a full read would (the caller then reads the window whole).
    fn refresh(&self, handle: &str, h: HWND, v: Version, reported: &[HWND]) -> Option<RawSnapshot> {
        let t0 = Instant::now();
        let c = self.cache.lock().unwrap().remove(handle)?;
        let parts = c.parts.as_ref()?;
        if c.all || c.full_at.elapsed() >= CACHE_MAX_AGE || !win::popups_over(h).is_empty() || frame_look(h) != parts.root {
            return None;
        }
        let root = h.0 as isize;
        let now = children(h);
        // Losing the focus raises no event for the element that had it: it is read again too.
        let had_focus = c.snap.elements.iter().zip(&parts.owners).filter(|(e, _)| e.flags.0 & Flags::FOCUSED != 0).map(|(_, o)| *o);
        let changed: Vec<isize> = reported.iter().map(|w| w.0 as isize).chain(had_focus).collect();
        let dirty = dirty_tops(root, &parts.children, &now, &changed, focus_of(h).map(|f| f.0 as isize))?;
        ensure_mta();
        let mut read = Vec::with_capacity(dirty.len());
        for &top in &dirty {
            let owned = self.elements_under(h, top)?.into_iter().map(|(k, el)| Some((element_owner(&k, &el)?, k, el))).collect::<Option<Vec<_>>>()?;
            read.push((top, owned));
        }
        let tops = tops_of(root, &now);
        let old: Vec<(&str, isize)> = c.snap.elements.iter().zip(&parts.owners).map(|(e, o)| (e.key.as_str(), *o)).collect();
        let fresh: Vec<(isize, Vec<(&str, isize)>)> = read.iter().map(|(t, els)| (*t, els.iter().map(|(o, k, _)| (k.as_str(), *o)).collect())).collect();
        let picks = splice(&old, &fresh, &tops).filter(|p| p.len() <= ELEMENTS_MAX)?;
        let mut elements = Vec::with_capacity(picks.len());
        let mut owners = Vec::with_capacity(picks.len());
        for p in picks {
            match p {
                Pick::Kept(i) => {
                    elements.push(c.snap.elements[i].clone());
                    owners.push(parts.owners[i]);
                }
                Pick::Read(p, j) => {
                    let (o, k, el) = &read[p].1[j];
                    elements.push(self.raw_element(h, k, el));
                    owners.push(*o);
                }
            }
        }
        {
            let mut store = self.elements.lock().unwrap();
            let store = store.entry(handle.to_string()).or_default();
            for (k, _) in old.iter().filter(|(_, o)| dirty.contains(&tops[o])) {
                store.remove(*k);
            }
            for (_, els) in &read {
                store.extend(els.iter().map(|(_, k, el)| (k.clone(), Agile(el.clone()))));
            }
        }
        elements.extend(self.menu_elements(h, handle));
        let snap = RawSnapshot {
            title: win::title(h),
            location: win::exe_name(&win::process_path(win::content_pid(h))),
            elements,
            offscreen: 0,
            scale: 1.0,
        };
        if std::env::var_os("CUA_TRACE_UIA").is_some() {
            crate::log!("uia refresh parts={} {}us", dirty.len(), t0.elapsed().as_micros());
        }
        let parts = Parts { children: now, root: parts.root, owners };
        self.cache.lock().unwrap().insert(handle.to_string(), Cached { version: v, at: Instant::now(), full_at: c.full_at, all: false, snap: snap.clone(), parts: Some(parts) });
        Some(snap)
    }

    pub(super) fn raw_element(&self, h: HWND, key: &str, el: &IUIAutomationElement) -> RawElement {
        let (cx, cy, _, _) = win::client_rect_screen(h).unwrap_or((0, 0, 0, 0));
        unsafe {
            let ct = el.CachedControlType().unwrap_or(UIA_CustomControlTypeId);
            let class = el.CachedClassName().map(|b| b.to_string()).unwrap_or_default();
            let role = role_of(ct, &class);
            let mut name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
            let aid = el.CachedAutomationId().map(|b| b.to_string()).unwrap_or_default();
            let has_value = cached_bool(el, UIA_IsValuePatternAvailablePropertyId);
            let mut value = if has_value {
                el.GetCachedPropertyValue(UIA_ValueValuePropertyId).ok().and_then(|v| var_str(&v))
            } else {
                None
            };
            if cached_bool(el, UIA_IsPasswordPropertyId) {
                value = value.map(|v| if v.is_empty() { v } else { "•••".into() });
            }
            if matches!(role, Role::Button | Role::Link | Role::Item | Role::Menu | Role::Tab | Role::Check | Role::Radio) && value.as_deref() == Some(name.as_str()) {
                value = None;
            }
            if name.is_empty() && role == Role::Text {
                name = "document".into();
            }
            let mut f = 0u16;
            if !el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true) {
                f |= Flags::DISABLED;
            }
            // State properties are only meaningful where the pattern exists.
            if cached_bool(el, UIA_IsTogglePatternAvailablePropertyId) {
                match cached_i32(el, UIA_ToggleToggleStatePropertyId) {
                    Some(1) => f |= Flags::CHECKED,
                    Some(2) => f |= Flags::MIXED,
                    _ => {}
                }
            }
            if cached_bool(el, UIA_IsSelectionItemPatternAvailablePropertyId) && cached_bool(el, UIA_SelectionItemIsSelectedPropertyId) {
                f |= Flags::SELECTED;
            }
            if cached_bool(el, UIA_IsExpandCollapsePatternAvailablePropertyId) {
                match cached_i32(el, UIA_ExpandCollapseExpandCollapseStatePropertyId) {
                    Some(0) if role != Role::Item || class.contains("Tree") => f |= Flags::COLLAPSED,
                    Some(1) => f |= Flags::EXPANDED,
                    _ => {}
                }
            }
            if el.CachedHasKeyboardFocus().map(|b| b.as_bool()).unwrap_or(false) {
                f |= Flags::FOCUSED;
            }
            if has_value && cached_bool(el, UIA_ValueIsReadOnlyPropertyId) && role == Role::Input {
                f |= Flags::READONLY;
            }
            let r = el.CachedBoundingRectangle().unwrap_or_default();
            let locator = {
                let n = crate::model::clip(&name, 60).replace('"', "'");
                if !aid.is_empty() && !aid.chars().all(|c| c.is_ascii_digit()) {
                    Some(format!("aid={aid} role={} name=\"{n}\"", role.code()))
                } else {
                    Some(format!("role={} name=\"{n}\"", role.code()))
                }
            };
            RawElement {
                key: key.to_string(),
                role,
                name,
                value,
                flags: Flags(f),
                rect: Rect { x: (r.left - cx) as f64, y: (r.top - cy) as f64, w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64 },
                locator,
            }
        }
    }

    pub(super) fn element(&self, handle: &str, key: &str) -> Result<IUIAutomationElement, String> {
        if let Some(e) = self.elements.lock().unwrap().get(handle).and_then(|m| m.get(key)) {
            return Ok(e.0.clone());
        }
        // Not in the last snapshot: look again.
        for (k, el) in self.elements_of(handle, true)?.0 {
            if k == key {
                return Ok(el);
            }
        }
        Err("element is gone".into())
    }

    /// The items of the classic menu shown for a window, as elements under its menu bar.
    fn menu_elements(&self, h: HWND, handle: &str) -> Vec<RawElement> {
        let Some(items) = self.menus.lock().unwrap().get(handle).cloned() else { return Vec::new() };
        let (cx, cy, _, _) = win::client_rect_screen(h).unwrap_or((0, 0, 0, 0));
        let (x, y) = win::menu_bar(h).map_or((0, 0), |b| (b.left - cx, b.bottom - cy));
        items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let mut f = 0u16;
                if !it.enabled {
                    f |= Flags::DISABLED;
                }
                if it.checked {
                    f |= Flags::CHECKED;
                }
                if it.sub.is_some() {
                    f |= Flags::COLLAPSED;
                }
                RawElement {
                    key: format!("{MENU_KEY}{i}"),
                    role: Role::Menu,
                    name: it.name.clone(),
                    value: None,
                    flags: Flags(f),
                    rect: crate::model::Rect { x: x as f64 + 8.0, y: y as f64 + 4.0 + 22.0 * i as f64, w: 200.0, h: 22.0 },
                    locator: None,
                }
            })
            .collect()
    }

    pub(super) fn text_of(&self, handle: &str) -> Result<String, String> {
        ensure_mta();
        let h = hwnd(handle)?;
        let u = &self.uia.0;
        let mut out = win::title(h);
        out.push('\n');
        unsafe {
            let root = u.auto.ElementFromHandle(h).map_err(|e| e.to_string())?;
            let arr = root.FindAllBuildCache(TreeScope_Descendants, &u.text_cond, &u.cache).map_err(|e| e.to_string())?;
            let n = arr.Length().unwrap_or(0);
            let mut seen = HashSet::new();
            for i in 0..n {
                let Ok(el) = arr.GetElement(i) else { continue };
                let name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
                let val = el.GetCachedPropertyValue(UIA_ValueValuePropertyId).ok().and_then(|v| var_str(&v)).unwrap_or_default();
                for t in [name, val] {
                    let t = t.trim().to_string();
                    if !t.is_empty() && seen.insert(t.clone()) {
                        out.push_str(&t);
                        out.push('\n');
                    }
                }
            }
        }
        Ok(out)
    }

    /// Resolve the UIA scrollable container at `at` (element ancestor for `Key`, smallest bounding
    /// scroll container containing client `(x, y)` for `Pixel`, or largest visible scroller for `None`).
    /// Works identically on occluded background windows because it queries the window's own UIA tree
    /// instead of relying on foreground `ElementFromPoint`.
    pub(super) fn scroll_container_at(&self, handle: &str, at: Option<&crate::engine::Pointer>) -> Option<IUIAutomationElement> {
        ensure_mta();
        let h = hwnd(handle).ok()?;
        let u = &self.uia.0;
        unsafe {
            let root = u.auto.ElementFromHandle(h).ok()?;
            match at {
                Some(crate::engine::Pointer::Key(k)) => {
                    let mut cur = self.element(handle, k).ok()?;
                    let walker = u.auto.ControlViewWalker().ok()?;
                    for _ in 0..16 {
                        if cur.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).is_ok() {
                            return Some(cur);
                        }
                        if u.auto.CompareElements(&cur, &root).is_ok_and(|b| b.as_bool()) {
                            break;
                        }
                        let Ok(parent) = walker.GetParentElement(&cur) else { break };
                        cur = parent;
                    }
                    None
                }
                Some(crate::engine::Pointer::Pixel(x, y)) => {
                    let (cx, cy, _, _) = win::client_rect_screen(h)?;
                    let (sx, sy) = (cx + x.round() as i32, cy + y.round() as i32);
                    let cond = u.auto.CreatePropertyCondition(UIA_IsScrollPatternAvailablePropertyId, &VARIANT::from(true)).ok()?;
                    let arr = root.FindAllBuildCache(TreeScope_Subtree, &cond, &u.cache).ok()?;
                    let mut best: Option<(i64, IUIAutomationElement)> = None;
                    for i in 0..arr.Length().unwrap_or(0) {
                        let Ok(el) = arr.GetElement(i) else { continue };
                        let r = el.CachedBoundingRectangle().unwrap_or_default();
                        if r.right <= r.left || r.bottom <= r.top {
                            continue;
                        }
                        if sx >= r.left && sx <= r.right && sy >= r.top && sy <= r.bottom {
                            let area = i64::from(r.right - r.left) * i64::from(r.bottom - r.top);
                            if best.as_ref().is_none_or(|(ba, _)| area < *ba) {
                                best = Some((area, el));
                            }
                        }
                    }
                    best.map(|(_, el)| el)
                }
                None => {
                    let cond = u.auto.CreatePropertyCondition(UIA_IsScrollPatternAvailablePropertyId, &VARIANT::from(true)).ok()?;
                    let arr = root.FindAllBuildCache(TreeScope_Subtree, &cond, &u.cache).ok()?;
                    let mut best: Option<(i64, IUIAutomationElement)> = None;
                    let mut first: Option<IUIAutomationElement> = None;
                    for i in 0..arr.Length().unwrap_or(0) {
                        let Ok(el) = arr.GetElement(i) else { continue };
                        if first.is_none() {
                            first = Some(el.clone());
                        }
                        let r = el.CachedBoundingRectangle().unwrap_or_default();
                        if r.right > r.left && r.bottom > r.top {
                            let area = i64::from(r.right - r.left) * i64::from(r.bottom - r.top);
                            if best.as_ref().is_none_or(|(ba, _)| area > *ba) {
                                best = Some((area, el));
                            }
                        }
                    }
                    best.map(|(_, el)| el).or(first)
                }
            }
        }
    }

    /// Visible text scoped to the scrollable/pane container under `at`, skipping sidebar panes and
    /// offscreen virtualized UIA items.
    pub(super) fn text_at_uia(&self, handle: &str, at: &crate::engine::Pointer) -> Result<String, String> {
        ensure_mta();
        let h = hwnd(handle)?;
        let u = &self.uia.0;
        let container = self.scroll_container_at(handle, Some(at)).or_else(|| unsafe {
            let root = u.auto.ElementFromHandle(h).ok()?;
            match at {
                crate::engine::Pointer::Key(k) => {
                    let mut cur = self.element(handle, k).ok()?;
                    let walker = u.auto.ControlViewWalker().ok()?;
                    for _ in 0..16 {
                        if u.auto.CompareElements(&cur, &root).is_ok_and(|b| b.as_bool()) {
                            break;
                        }
                        let ct = cur.CurrentControlType().unwrap_or(UIA_CONTROLTYPE_ID(0));
                        if matches!(
                            ct,
                            UIA_PaneControlTypeId
                                | UIA_DocumentControlTypeId
                                | UIA_ListControlTypeId
                                | UIA_DataGridControlTypeId
                                | UIA_TreeControlTypeId
                                | UIA_EditControlTypeId
                                | UIA_GroupControlTypeId
                        ) {
                            return Some(cur);
                        }
                        let Ok(parent) = walker.GetParentElement(&cur) else { break };
                        cur = parent;
                    }
                    None
                }
                crate::engine::Pointer::Pixel(x, y) => {
                    let (cx, cy, cw, ch) = win::client_rect_screen(h)?;
                    let (sx, sy) = (cx + x.round() as i32, cy + y.round() as i32);
                    let win_area = i64::from(cw.max(1)) * i64::from(ch.max(1));
                    let mut cond: Option<IUIAutomationCondition> = None;
                    for ct in [
                        UIA_PaneControlTypeId,
                        UIA_DocumentControlTypeId,
                        UIA_ListControlTypeId,
                        UIA_DataGridControlTypeId,
                        UIA_TreeControlTypeId,
                        UIA_GroupControlTypeId,
                    ] {
                        let c = u.auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(ct.0)).ok()?;
                        cond = Some(match cond {
                            None => c,
                            Some(prev) => u.auto.CreateOrCondition(&prev, &c).ok()?,
                        });
                    }
                    let arr = root.FindAllBuildCache(TreeScope_Descendants, &cond?, &u.cache).ok()?;
                    let mut best: Option<(i64, IUIAutomationElement)> = None;
                    for i in 0..arr.Length().unwrap_or(0) {
                        let Ok(el) = arr.GetElement(i) else { continue };
                        let r = el.CachedBoundingRectangle().unwrap_or_default();
                        if r.right <= r.left || r.bottom <= r.top {
                            continue;
                        }
                        if sx >= r.left && sx <= r.right && sy >= r.top && sy <= r.bottom {
                            let area = i64::from(r.right - r.left) * i64::from(r.bottom - r.top);
                            if area * 10 < win_area * 9 && best.as_ref().is_none_or(|(ba, _)| area < *ba) {
                                best = Some((area, el));
                            }
                        }
                    }
                    best.map(|(_, el)| el)
                }
            }
        });
        let Some(container) = container else {
            return self.text_of(handle);
        };
        unsafe {
            let win_clip = look_area(h);
            let cr = container.CurrentBoundingRectangle().unwrap_or(win_clip);
            let clip = RECT {
                left: cr.left.max(win_clip.left),
                top: cr.top.max(win_clip.top),
                right: cr.right.min(win_clip.right),
                bottom: cr.bottom.min(win_clip.bottom),
            };
            let arr = container.FindAllBuildCache(TreeScope_Descendants, &u.text_cond, &u.cache).map_err(|e| e.to_string())?;
            let n = arr.Length().unwrap_or(0);
            let collect = |filter_clip: bool| {
                let mut out = String::new();
                let mut seen = HashSet::new();
                for i in 0..n {
                    let Ok(el) = arr.GetElement(i) else { continue };
                    if filter_clip {
                        if el.CachedIsOffscreen().is_ok_and(|b| b.as_bool()) {
                            continue;
                        }
                        let r = el.CachedBoundingRectangle().unwrap_or_default();
                        if r.right > r.left && r.bottom > r.top {
                            let vis = r.right > clip.left && r.bottom > clip.top && r.left < clip.right && r.top < clip.bottom;
                            if !vis {
                                continue;
                            }
                        }
                    }
                    let name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
                    let val = el.GetCachedPropertyValue(UIA_ValueValuePropertyId).ok().and_then(|v| var_str(&v)).unwrap_or_default();
                    for t in [name, val] {
                        let t = t.trim().to_string();
                        if !t.is_empty() && seen.insert(t.clone()) {
                            out.push_str(&t);
                            out.push('\n');
                        }
                    }
                }
                out
            };
            let visible = collect(true);
            if !visible.is_empty() {
                return Ok(visible);
            }
            let all = collect(false);
            if !all.is_empty() {
                return Ok(all);
            }
        }
        self.text_of(handle)
    }

    /// Window text, reused while change events say nothing moved.
    pub(super) fn text_cached(&self, handle: &str) -> Result<String, String> {
        let h = hwnd(handle)?;
        let hooked = watch_window(h);
        let v = version(h);
        if hooked {
            if let Some((g, at, t)) = self.texts.lock().unwrap().get(handle)
                && *g == v && at.elapsed() < CACHE_MAX_AGE {
                    return Ok(t.clone());
                }
            let t = self.text_of(handle)?;
            self.texts.lock().unwrap().insert(handle.to_string(), (v, Instant::now(), t.clone()));
            return Ok(t);
        }
        self.text_of(handle)
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;

    const ROOT: isize = 1;

    fn child(hwnd: isize, parent: isize) -> Child {
        Child { hwnd, parent, look: 0, label: false, visible: true }
    }

    fn label(hwnd: isize) -> Child {
        Child { label: true, ..child(hwnd, ROOT) }
    }

    /// Name label 10, name box 11, button 12, panel 13 holding box 14, hidden label 15, hidden box 16, box 17.
    fn form() -> Vec<Child> {
        vec![
            label(10),
            child(11, ROOT),
            child(12, ROOT),
            child(13, ROOT),
            child(14, 13),
            Child { visible: false, ..label(15) },
            Child { visible: false, ..child(16, ROOT) },
            child(17, ROOT),
        ]
    }

    fn changed_look(mut c: Vec<Child>, hwnd: isize) -> Vec<Child> {
        c.iter_mut().filter(|c| c.hwnd == hwnd).for_each(|c| c.look += 1);
        c
    }

    #[test]
    fn owners_are_read_from_hwnd_runtime_ids() {
        assert_eq!(owner_of_key("r.2a.8c120c"), Some(0x8c120c));
        assert_eq!(owner_of_key("r.2a.91116e.4.80000001.91116e.fffffffc.1"), Some(0x91116e), "an item of a list box");
        assert_eq!(owner_of_key("r.2a.ffff8000"), Some(0xffff8000u32 as i32 as isize), "handles are sign-extended");
        assert_eq!(owner_of_key("r.7.2a.10"), None, "not a window's runtime id");
        assert_eq!(owner_of_key("r.2a"), None);
        assert_eq!(owner_of_key("menu:2"), None);
    }

    #[test]
    fn a_changed_layout_or_a_window_without_children_is_read_whole() {
        let was = form();
        assert_eq!(dirty_tops(ROOT, &[], &[], &[12], None), None, "no child windows (WPF, WinUI)");
        let mut now = form();
        now.swap(1, 2);
        assert_eq!(dirty_tops(ROOT, &was, &now, &[12], None), None, "reordered");
        let mut now = form();
        now[4].parent = 12;
        assert_eq!(dirty_tops(ROOT, &was, &now, &[12], None), None, "moved to another parent");
        assert_eq!(dirty_tops(ROOT, &was, &form()[..7], &[12], None), None, "one fewer");
    }

    #[test]
    fn reported_children_are_read_again_by_their_top_level_child() {
        let was = form();
        assert_eq!(dirty_tops(ROOT, &was, &form(), &[12], None), Some(vec![12]));
        assert_eq!(dirty_tops(ROOT, &was, &form(), &[14], None), Some(vec![13]), "a nested child: its panel");
        assert_eq!(dirty_tops(ROOT, &was, &form(), &[17, 12, 14], None), Some(vec![12, 13, 17]), "in window order");
        assert_eq!(dirty_tops(ROOT, &was, &form(), &[ROOT], None), None, "the window itself");
        assert_eq!(dirty_tops(ROOT, &was, &form(), &[99], None), None, "not a child of it");
    }

    #[test]
    fn a_child_that_changed_without_an_event_is_read_again() {
        assert_eq!(dirty_tops(ROOT, &form(), &changed_look(form(), 12), &[], None), Some(vec![12]));
        assert_eq!(dirty_tops(ROOT, &form(), &changed_look(form(), 14), &[17], None), Some(vec![13, 17]));
    }

    #[test]
    fn a_changed_label_reads_the_control_it_names_too() {
        assert_eq!(dirty_tops(ROOT, &form(), &changed_look(form(), 10), &[], None), Some(vec![10, 11]));
        // The named control is the next shown one that is not a label itself.
        assert_eq!(dirty_tops(ROOT, &form(), &form(), &[15], None), Some(vec![15, 16, 17]));
    }

    #[test]
    fn the_focused_child_is_read_again_and_focus_elsewhere_is_ignored() {
        assert_eq!(dirty_tops(ROOT, &form(), &form(), &[12], Some(14)), Some(vec![12, 13]));
        assert_eq!(dirty_tops(ROOT, &form(), &form(), &[12], Some(ROOT)), Some(vec![12]));
        assert_eq!(dirty_tops(ROOT, &form(), &form(), &[12], Some(99)), Some(vec![12]));
    }

    #[test]
    fn too_many_changed_children_are_read_whole() {
        let was: Vec<Child> = (0..12).map(|i| child(100 + i, ROOT)).collect();
        let eight: Vec<isize> = (0..8).map(|i| 100 + i).collect();
        assert_eq!(dirty_tops(ROOT, &was, &was, &eight, None).map(|t| t.len()), Some(8));
        let nine: Vec<isize> = (0..9).map(|i| 100 + i).collect();
        assert_eq!(dirty_tops(ROOT, &was, &was, &nine, None), None);
    }

    fn tops() -> HashMap<isize, isize> {
        tops_of(ROOT, &form())
    }

    #[test]
    fn each_window_maps_to_its_top_level_child() {
        let t = tops();
        assert_eq!(t.get(&ROOT), Some(&ROOT));
        assert_eq!(t.get(&12), Some(&12));
        assert_eq!(t.get(&14), Some(&13));
        assert_eq!(t.get(&99), None);
    }

    /// Menu bar item of the window, name box, list items of 12, a box in panel 13, box 17.
    fn old() -> Vec<(&'static str, isize)> {
        vec![("m", ROOT), ("n", 11), ("i1", 12), ("i2", 12), ("p", 14), ("z", 17)]
    }

    #[test]
    fn a_reread_part_replaces_its_elements_in_place() {
        use Pick::*;
        let parts = vec![(12, vec![("i1", 12), ("i3", 12), ("i2", 12)])];
        assert_eq!(splice(&old(), &parts, &tops()), Some(vec![Kept(0), Kept(1), Read(0, 0), Read(0, 1), Read(0, 2), Kept(4), Kept(5)]));
        let parts = vec![(11, vec![("n", 11)]), (13, vec![("p", 14), ("q", 13)])];
        assert_eq!(splice(&old(), &parts, &tops()), Some(vec![Kept(0), Read(0, 0), Kept(2), Kept(3), Read(1, 0), Read(1, 1), Kept(5)]));
        let parts = vec![(12, vec![])];
        assert_eq!(splice(&old(), &parts, &tops()), Some(vec![Kept(0), Kept(1), Kept(4), Kept(5)]), "its elements went out of view");
        let parts = vec![(10, vec![])];
        assert_eq!(splice(&old(), &parts, &tops()), Some((0..6).map(Kept).collect()), "a label shows no elements");
    }

    #[test]
    fn a_splice_that_cannot_be_exact_is_refused() {
        let parts = vec![(10, vec![("l", 10)])];
        assert_eq!(splice(&old(), &parts, &tops()), None, "where elements of a part that had none go is unknown");
        let parts = vec![(12, vec![("i1", 12), ("x", 17)])];
        assert_eq!(splice(&old(), &parts, &tops()), None, "an element of another part");
        let parts = vec![(12, vec![("z", 12)])];
        assert_eq!(splice(&old(), &parts, &tops()), None, "a key already in the look");
        let split = vec![("i1", 12), ("n", 11), ("i2", 12)];
        assert_eq!(splice(&split, &[(12, vec![("i1", 12)])], &tops()), None, "the part's elements were not together");
        let stranger = vec![("s", 99)];
        assert_eq!(splice(&stranger, &[(12, vec![])], &tops()), None, "an element of a window that is not a child");
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::engine::Driver;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HMENU, LB_ADDSTRING, MSG, PostThreadMessageW, RegisterClassW,
        SendMessageW, SetWindowTextW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_QUIT, WNDCLASSW, WS_BORDER, WS_CHILD,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_VISIBLE, WS_VSCROLL,
    };
    use windows::core::w;

    unsafe extern "system" fn form_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> windows::Win32::Foundation::LRESULT {
        unsafe { DefWindowProcW(h, m, wp, lp) }
    }

    /// A classic form of this process parked off every monitor (a hidden one shows UIA no elements),
    /// its messages pumped by a thread of its own.
    struct Form {
        root: HWND,
        /// Count label, Add, Name label, name box, Agree, list, Status label, Submit.
        controls: Vec<HWND>,
        tid: u32,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    impl Form {
        /// The form with `extra` more buttons beside its controls.
        fn open(extra: usize) -> Form {
            let (tx, rx) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || unsafe {
                let inst = GetModuleHandleW(None).unwrap_or_default();
                let wc = WNDCLASSW { lpfnWndProc: Some(form_proc), hInstance: inst.into(), lpszClassName: w!("CuaTestForm"), ..Default::default() };
                RegisterClassW(&wc);
                let ex = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
                let root = CreateWindowExW(ex, w!("CuaTestForm"), w!("cua test form"), WS_OVERLAPPEDWINDOW, win::PARK_X, win::PARK_Y, 800, 600, None, None, Some(inst.into()), None)
                    .expect("test form");
                let child = |class: PCWSTR, text: &str, style: u32, (x, y, cw, ch): (i32, i32, i32, i32), id: usize| {
                    let t = wide(text);
                    CreateWindowExW(WINDOW_EX_STYLE(0), class, PCWSTR(t.as_ptr()), WINDOW_STYLE(style) | WS_CHILD | WS_VISIBLE, x, y, cw, ch, Some(root), Some(HMENU(id as *mut core::ffi::c_void)), Some(inst.into()), None)
                        .expect("test control")
                };
                let list_style = WS_BORDER.0 | WS_VSCROLL.0 | 0x1; // LBS_NOTIFY
                let controls = vec![
                    child(w!("STATIC"), "Count: 0", 0, (20, 20, 200, 20), 100),
                    child(w!("BUTTON"), "Add", 0, (240, 16, 80, 26), 101),
                    child(w!("STATIC"), "Name:", 0, (20, 60, 60, 20), 102),
                    child(w!("EDIT"), "", WS_BORDER.0, (90, 58, 230, 22), 103),
                    child(w!("BUTTON"), "Agree", 3, (20, 95, 200, 22), 104), // BS_AUTOCHECKBOX
                    child(w!("LISTBOX"), "", list_style, (20, 125, 200, 70), 105),
                    child(w!("STATIC"), "Not submitted", 0, (20, 205, 320, 20), 106),
                    child(w!("BUTTON"), "Submit", 0, (20, 235, 100, 28), 107),
                    child(w!("STATIC"), "City:", 0, (240, 125, 60, 20), 108),
                    child(w!("COMBOBOX"), "", 3 | WS_VSCROLL.0, (240, 150, 120, 200), 109), // CBS_DROPDOWNLIST
                ];
                for item in ["Berlin", "Paris"] {
                    let t = wide(item);
                    SendMessageW(controls[9], windows::Win32::UI::WindowsAndMessaging::CB_ADDSTRING, Some(WPARAM(0)), Some(LPARAM(t.as_ptr() as isize)));
                }
                for item in ["alpha", "beta", "gamma"] {
                    let t = wide(item);
                    SendMessageW(controls[5], LB_ADDSTRING, Some(WPARAM(0)), Some(LPARAM(t.as_ptr() as isize)));
                }
                for i in 0..extra {
                    let (x, y) = (400 + (i as i32 % 4) * 95, 10 + (i as i32 / 4) * 30);
                    child(w!("BUTTON"), &format!("Extra {i}"), 0, (x, y, 90, 26), 200 + i);
                }
                let _ = ShowWindow(root, SW_SHOWNOACTIVATE);
                let _ = tx.send((root.0 as isize, controls.iter().map(|c| c.0 as isize).collect::<Vec<_>>(), GetCurrentThreadId()));
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(root);
            });
            let (root, controls, tid) = rx.recv().expect("form thread");
            let h = |v: isize| HWND(v as *mut core::ffi::c_void);
            Form { root: h(root), controls: controls.into_iter().map(h).collect(), tid, thread: Some(thread) }
        }

        fn set_text(&self, i: usize, text: &str) {
            let t = wide(text);
            unsafe {
                let _ = SetWindowTextW(self.controls[i], PCWSTR(t.as_ptr()));
            }
        }
    }

    impl Drop for Form {
        fn drop(&mut self) {
            unsafe {
                let _ = PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// What a change does to its control.
    enum Do {
        Text(&'static str),
        Send(u32, usize),
        /// Move the whole window by this much.
        Move(i32),
    }

    /// A change to the form: the control, what is done to it, the event raised and the control that
    /// raises it (None: none at all), and whether the next look may be refreshed in parts.
    struct Change {
        what: &'static str,
        control: usize,
        does: Do,
        event: Option<(u32, usize)>,
        partial: bool,
    }

    fn changes() -> Vec<Change> {
        use windows::Win32::UI::WindowsAndMessaging::{
            BM_SETCHECK, CB_SETCURSEL, EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SELECTION, EVENT_OBJECT_SHOW, EVENT_OBJECT_STATECHANGE,
            EVENT_OBJECT_VALUECHANGE, LB_SETCURSEL,
        };
        let c = |what, control, does, event: Option<u32>, partial| Change { what, control, does, event: event.map(|e| (e, control)), partial };
        vec![
            c("button text", 1, Do::Text("Add more"), Some(EVENT_OBJECT_NAMECHANGE), true),
            c("label naming the box after it", 2, Do::Text("Full name:"), Some(EVENT_OBJECT_NAMECHANGE), true),
            c("text typed in the box", 3, Do::Text("Ada"), Some(EVENT_OBJECT_VALUECHANGE), true),
            c("count label", 0, Do::Text("Count: 1"), Some(EVENT_OBJECT_NAMECHANGE), true),
            c("check box", 4, Do::Send(BM_SETCHECK, 1), Some(EVENT_OBJECT_STATECHANGE), true),
            c("list selection", 5, Do::Send(LB_SETCURSEL, 1), Some(EVENT_OBJECT_SELECTION), true),
            c("combo selection", 9, Do::Send(CB_SETCURSEL, 1), Some(EVENT_OBJECT_VALUECHANGE), true),
            c("status label without an event", 6, Do::Text("Submitted"), None, false),
            Change { what: "a label changed without an event while a button raised one", control: 8, does: Do::Text("Town:"), event: Some((EVENT_OBJECT_NAMECHANGE, 1)), partial: true },
            c("a structural event", 7, Do::Text("Send"), Some(EVENT_OBJECT_SHOW), false),
            c("button text again", 1, Do::Text("Add"), Some(EVENT_OBJECT_NAMECHANGE), true),
            Change { what: "the window moved while a button raised an event", control: 1, does: Do::Move(30), event: Some((EVENT_OBJECT_NAMECHANGE, 1)), partial: false },
            c("button text after the move", 1, Do::Text("Add once"), Some(EVENT_OBJECT_NAMECHANGE), true),
        ]
    }

    impl Form {
        fn apply(&self, c: &Change) {
            match c.does {
                Do::Text(t) => self.set_text(c.control, t),
                Do::Move(by) => unsafe {
                    use windows::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos};
                    let _ = SetWindowPos(self.root, None, win::PARK_X + by, win::PARK_Y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                },
                Do::Send(m, wp) => unsafe {
                    SendMessageW(self.controls[c.control], m, Some(WPARAM(wp)), Some(LPARAM(0)));
                },
            }
            if let Some((e, by)) = c.event {
                events::note_event(e, self.controls[by]);
            }
        }
    }

    /// A trusted look needs this process's hook in place (installed asynchronously).
    fn watched(h: HWND) {
        let t = Instant::now();
        while !watch_window(h) {
            assert!(t.elapsed() < Duration::from_secs(5), "hook never installed");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_partial_refresh_gives_what_a_full_read_of_the_same_form_gives() {
        let f = Form::open(0);
        watched(f.root);
        let handle = win::handle_of(f.root);
        let d = DesktopDriver::new().expect("UIA");
        let whole = DesktopDriver::new().expect("UIA");
        let (_, partial) = d.snapshot_parts(&handle, false).unwrap();
        assert!(!partial, "the first look reads the window whole");
        for c in changes() {
            f.apply(&c);
            let (snap, partial) = d.snapshot_parts(&handle, false).unwrap();
            whole.cache.lock().unwrap().clear();
            let full = whole.snapshot(&handle, false).unwrap();
            assert_eq!(partial, c.partial, "{}: refreshed in parts only after child events", c.what);
            assert_eq!(snap, full, "{}", c.what);
        }
    }

    #[test]
    #[ignore = "timing, run by hand"]
    fn time_a_partial_refresh_against_a_full_read() {
        use windows::Win32::UI::WindowsAndMessaging::EVENT_OBJECT_NAMECHANGE;
        let f = Form::open(40);
        watched(f.root);
        let handle = win::handle_of(f.root);
        let d = DesktopDriver::new().expect("UIA");
        let whole = DesktopDriver::new().expect("UIA");
        let (first, _) = d.snapshot_parts(&handle, false).unwrap();
        let n = 40u32;
        let (mut partial, mut full) = (Duration::ZERO, Duration::ZERO);
        for i in 0..n {
            f.set_text(1, if i % 2 == 0 { "Add more" } else { "Add" });
            events::note_event(EVENT_OBJECT_NAMECHANGE, f.controls[1]);
            let t = Instant::now();
            let (snap, parts) = d.snapshot_parts(&handle, false).unwrap();
            partial += t.elapsed();
            assert!(parts);
            whole.cache.lock().unwrap().clear();
            let t = Instant::now();
            assert_eq!(snap, whole.snapshot(&handle, false).unwrap());
            full += t.elapsed();
        }
        let t = Instant::now();
        for _ in 0..n {
            assert!(!children(f.root).is_empty() && frame_look(f.root) != 0);
        }
        let layout = t.elapsed() / n;
        eprintln!("{} elements: partial refresh {:?}, full read {:?} per look; layout read {layout:?}", first.elements.len(), partial / n, full / n);
    }
}

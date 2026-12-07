//! Self-correcting runtime capability profiles learned per desktop app binary.
//!
//! Avoids re-discovering whether an app exposes UIA controls, accepts Unicode typing, or warps
//! the cursor during continuous drags. Every learned hint carries a TTL or self-invalidates on
//! mismatch so app updates or state transitions (e.g. splash screen -> main window) recover cleanly.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::vision::Region;

/// How long an app marked `pixel_first` skips slow UIA re-probing before checking again.
const PIXEL_FIRST_TTL: Duration = Duration::from_secs(30);
/// Consecutive 0-element UIA snapshots required to classify a desktop app as `pixel_first`.
const EMPTY_UIA_THRESHOLD: u8 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextTransport {
    /// Default: hardware scancode for current-layout ASCII, Unicode fallback for others.
    #[default]
    Auto,
    /// Learned that direct typing produces no visual change on this app; use clipboard paste.
    Paste,
}

#[derive(Clone, Debug)]
struct AppEntry {
    empty_uia_streak: u8,
    pixel_first_until: Option<Instant>,
    text_transport: TextTransport,
    cursor_warp_seen: bool,
}

impl Default for AppEntry {
    fn default() -> Self {
        Self { empty_uia_streak: 0, pixel_first_until: None, text_transport: TextTransport::Auto, cursor_warp_seen: false }
    }
}

#[derive(Clone, Debug)]
struct TargetVisualState {
    last_dirty: Option<Region>,
    updated_at: Instant,
}

/// True when a desktop UIA snapshot exposes zero application content — either completely empty or
/// containing only standard OS non-client window-frame titlebar chrome (`System`, `Minimize`,
/// `Maximize`, `Restore`, `Close` in English/Russian). OpenGL/DirectX/SDL windows frequently flip
/// between 0 elements and 4 titlebar buttons when secondary windows open.
pub fn is_pixel_only_tree(elements: &[crate::model::Element]) -> bool {
    if elements.is_empty() {
        return true;
    }
    if elements.len() > 6 {
        return false;
    }
    elements.iter().all(|e| {
        let n = e.name.trim().to_lowercase();
        matches!(
            n.as_str(),
            "system"
                | "minimize"
                | "maximize"
                | "restore"
                | "close"
                | "система"
                | "свернуть"
                | "развернуть"
                | "восстановить"
                | "закрыть"
        )
    })
}

pub struct Profiles {
    apps: Mutex<HashMap<String, AppEntry>>,
    targets: Mutex<HashMap<String, TargetVisualState>>,
}

impl Default for Profiles {
    fn default() -> Self {
        Self::new()
    }
}

impl Profiles {
    pub fn new() -> Self {
        Self { apps: Mutex::new(HashMap::new()), targets: Mutex::new(HashMap::new()) }
    }

    fn key(app: &str) -> Option<String> {
        let k = app.trim().to_ascii_lowercase();
        (!k.is_empty()).then_some(k)
    }

    /// Record the element count returned by a desktop UIA snapshot for `app`.
    pub fn record_uia(&self, app: &str, element_count: usize, uia_busy: bool) {
        let Some(k) = Self::key(app) else { return };
        let mut map = self.apps.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(k).or_default();
        if element_count > 0 {
            entry.empty_uia_streak = 0;
            entry.pixel_first_until = None;
        } else if !uia_busy {
            entry.empty_uia_streak = entry.empty_uia_streak.saturating_add(1);
            if entry.empty_uia_streak >= EMPTY_UIA_THRESHOLD {
                entry.pixel_first_until = Some(Instant::now() + PIXEL_FIRST_TTL);
            }
        }
    }

    /// True when `app` is currently known to have no UIA tree (OpenGL/DX/custom-drawn UI).
    pub fn is_pixel_first(&self, app: &str) -> bool {
        let Some(k) = Self::key(app) else { return false };
        let map = self.apps.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&k).is_some_and(|e| e.pixel_first_until.is_some_and(|until| Instant::now() < until))
    }

    pub fn text_transport(&self, app: &str) -> TextTransport {
        let Some(k) = Self::key(app) else { return TextTransport::Auto };
        let map = self.apps.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&k).map_or(TextTransport::Auto, |e| e.text_transport)
    }

    pub fn set_text_transport(&self, app: &str, mode: TextTransport) {
        let Some(k) = Self::key(app) else { return };
        let mut map = self.apps.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(k).or_default().text_transport = mode;
    }

    pub fn record_cursor_warp(&self, app: &str) {
        let Some(k) = Self::key(app) else { return };
        let mut map = self.apps.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(k).or_default().cursor_warp_seen = true;
    }

    pub fn cursor_warp_seen(&self, app: &str) -> bool {
        let Some(k) = Self::key(app) else { return false };
        let map = self.apps.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&k).is_some_and(|e| e.cursor_warp_seen)
    }

    /// Remember the latest localized visual change (e.g. a popup menu or search box) for `target_id`
    /// so the next pull-based `click name:"..."` searches inside that popup first.
    pub fn set_last_dirty(&self, target_id: &str, rect: Option<Region>) {
        let mut map = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        match rect {
            Some(r) => {
                map.insert(target_id.to_string(), TargetVisualState { last_dirty: Some(r), updated_at: Instant::now() });
            }
            None => {
                map.remove(target_id);
            }
        }
    }

    /// Return the recent localized dirty rect for `target_id` (within 15s) to prioritize popup OCR.
    pub fn recent_dirty(&self, target_id: &str) -> Option<Region> {
        let map = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        let st = map.get(target_id)?;
        (st.updated_at.elapsed() <= Duration::from_secs(15)).then_some(st.last_dirty).flatten()
    }

    pub fn forget_target(&self, target_id: &str) {
        self.targets.lock().unwrap_or_else(|e| e.into_inner()).remove(target_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_first_activates_after_two_empty_reads_and_clears_on_elements() {
        let p = Profiles::new();
        assert!(!p.is_pixel_first("blender.exe"));
        p.record_uia("blender.exe", 0, false);
        assert!(!p.is_pixel_first("blender.exe"));
        p.record_uia("blender.exe", 0, false);
        assert!(p.is_pixel_first("Blender.EXE"));
        // Busy timeout alone does not flip a UIA app into pixel_first.
        p.record_uia("notepad.exe", 0, true);
        p.record_uia("notepad.exe", 0, true);
        assert!(!p.is_pixel_first("notepad.exe"));
        // Once elements appear, pixel_first clears immediately.
        p.record_uia("blender.exe", 12, false);
        assert!(!p.is_pixel_first("blender.exe"));
    }

    #[test]
    fn remembers_text_transport_and_dirty_rect_per_target() {
        let p = Profiles::new();
        assert_eq!(p.text_transport("blender.exe"), TextTransport::Auto);
        p.set_text_transport("blender.exe", TextTransport::Paste);
        assert_eq!(p.text_transport("blender.exe"), TextTransport::Paste);
        let r = Region { x: 100, y: 200, w: 240, h: 180 };
        p.set_last_dirty("s1", Some(r));
        assert_eq!(p.recent_dirty("s1"), Some(r));
        p.forget_target("s1");
        assert_eq!(p.recent_dirty("s1"), None);
    }

    #[test]
    fn treats_empty_and_titlebar_chrome_only_uia_trees_as_pixel_only() {
        use crate::model::{Element, Flags, Rect, Role};
        let mk = |name: &str| Element {
            id: 1,
            role: Role::Button,
            name: name.into(),
            value: None,
            flags: Flags(0),
            rect: Rect::default(),
            locator: None,
        };
        assert!(is_pixel_only_tree(&[]));
        assert!(is_pixel_only_tree(&[mk("Система"), mk("Свернуть"), mk("Развернуть"), mk("Закрыть")]));
        assert!(is_pixel_only_tree(&[mk("System"), mk("Minimize"), mk("Maximize"), mk("Close")]));
        assert!(!is_pixel_only_tree(&[mk("Система"), mk("Карандаш"), mk("Закрыть")]));
    }
}

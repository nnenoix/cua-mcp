//! Automatic UI transition graph: learns verified screen-to-screen click/select transitions
//! during normal `act` execution and computes shortest BFS click routes for `skill action="goto"`.
//! Stores only screen titles, query-stripped URL paths, and semantic element names (never typed
//! values, passwords, or query strings).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::model::Snapshot;
use crate::steps::{Action, Button, ElemRef, Mods, Op, Point, Step};

const MAX_APPS: usize = 64;
const MAX_EDGES_PER_APP: usize = 128;
const MAX_BFS_DEPTH: usize = 8;
const SAVE_DEBOUNCE: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenNode {
    pub sig: String,
    pub title: String,
    pub location: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub hits: u32,
    pub last_used: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AppGraph {
    nodes: BTreeMap<String, ScreenNode>,
    edges: Vec<Edge>,
    last_used: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Store {
    apps: BTreeMap<String, AppGraph>,
}

struct PersistState {
    dirty: bool,
    last_saved: Option<Instant>,
}

pub struct UiGraph {
    path: PathBuf,
    persist: bool,
    store: Mutex<Store>,
    save: Mutex<PersistState>,
}

impl UiGraph {
    pub fn load(dir: &Path) -> UiGraph {
        let path = dir.join("graph.json");
        let store = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Store>(&s).ok())
            .unwrap_or_default();
        UiGraph {
            path,
            persist: true,
            store: Mutex::new(store),
            save: Mutex::new(PersistState { dirty: false, last_saved: None }),
        }
    }

    pub fn in_memory() -> UiGraph {
        UiGraph {
            path: PathBuf::new(),
            persist: false,
            store: Mutex::new(Store::default()),
            save: Mutex::new(PersistState { dirty: false, last_saved: None }),
        }
    }

    /// Flush any debounced graph mutations to disk (called on master shutdown and Drop).
    pub fn flush(&self) {
        if !self.persist {
            return;
        }
        let mut ps = self.save.lock().unwrap_or_else(|e| e.into_inner());
        if !ps.dirty {
            return;
        }
        let st = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if save_store(&self.path, &st).is_ok() {
            ps.dirty = false;
            ps.last_saved = Some(Instant::now());
        }
    }

    fn maybe_persist(&self, st: &Store, force: bool) {
        if !self.persist {
            return;
        }
        let mut ps = self.save.lock().unwrap_or_else(|e| e.into_inner());
        let due = force || ps.last_saved.is_none_or(|t| t.elapsed() >= SAVE_DEBOUNCE);
        if due {
            if save_store(&self.path, st).is_ok() {
                ps.dirty = false;
                ps.last_saved = Some(Instant::now());
            } else {
                ps.dirty = true;
            }
        } else {
            ps.dirty = true;
        }
    }

    /// Record a verified UI transition when a click/select step changes the screen.
    pub fn record(&self, app_key: &str, before: &Snapshot, after: &Snapshot, step: &Step, elem_name: Option<&str>) {
        if app_key.is_empty() {
            return;
        }
        let (op, name, text) = match &step.action {
            Action::Click { button: Button::Left, count: 1, .. } => {
                let Some(n) = step.name_ref().or(elem_name).map(str::trim).filter(|s| !s.is_empty()) else {
                    return;
                };
                ("click".to_string(), Some(n.to_string()), None)
            }
            Action::Select { option, .. } => {
                let Some(n) = step.name_ref().or(elem_name).map(str::trim).filter(|s| !s.is_empty()) else {
                    return;
                };
                ("select".to_string(), Some(n.to_string()), Some(option.clone()))
            }
            _ => return,
        };
        let from_node = screen_of(before);
        let to_node = screen_of(after);
        if from_node.sig == to_node.sig {
            return;
        }
        let now = now_secs();
        let mut st = self.store.lock().unwrap();
        let app = st.apps.entry(app_key.to_ascii_lowercase()).or_default();
        app.last_used = now;
        app.nodes.insert(from_node.sig.clone(), from_node.clone());
        app.nodes.insert(to_node.sig.clone(), to_node.clone());
        if let Some(existing) = app
            .edges
            .iter_mut()
            .find(|e| e.from == from_node.sig && e.to == to_node.sig && e.op == op && e.name == name && e.text == text)
        {
            existing.hits = existing.hits.saturating_add(1);
            existing.last_used = now;
        } else {
            app.edges.push(Edge { from: from_node.sig, to: to_node.sig, op, name, text, hits: 1, last_used: now });
            if app.edges.len() > MAX_EDGES_PER_APP {
                app.edges.sort_by_key(|e| std::cmp::Reverse((e.last_used, e.hits)));
                app.edges.truncate(MAX_EDGES_PER_APP);
            }
        }
        if st.apps.len() > MAX_APPS {
            let mut order: Vec<(String, u64)> = st.apps.iter().map(|(k, v)| (k.clone(), v.last_used)).collect();
            order.sort_by_key(|(_, t)| *t);
            for (k, _) in order.into_iter().take(st.apps.len() - MAX_APPS) {
                st.apps.remove(&k);
            }
        }
        self.maybe_persist(&st, false);
    }

    /// Drop a learned edge whose element no longer exists; true when one was removed.
    pub fn prune_edge(&self, app_key: &str, from: &str, to: &str, op: &str, name: Option<&str>) -> bool {
        let mut st = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let Some(app) = st.apps.get_mut(&app_key.to_ascii_lowercase()) else {
            return false;
        };
        let before = app.edges.len();
        app.edges.retain(|e| !(e.from == from && e.to == to && e.op == op && e.name.as_deref() == name));
        let pruned = app.edges.len() < before;
        if pruned {
            self.maybe_persist(&st, true);
        }
        pruned
    }

    /// Find the shortest verified click/select path from `current` to any learned screen whose
    /// title or location matches `target_query` (case-insensitive). Skips commit-like buttons
    /// unless `allow_commit` is true.
    pub fn find_path(&self, app_key: &str, current: &Snapshot, target_query: &str, allow_commit: bool) -> Result<(Vec<Edge>, ScreenNode), String> {
        let q = target_query.trim().to_lowercase();
        if q.is_empty() {
            return Err("goto needs a non-empty screen name or path".into());
        }
        let st = self.store.lock().unwrap();
        let Some(app) = st.apps.get(&app_key.to_ascii_lowercase()) else {
            return Err(format!("no learned UI graph yet for '{app_key}'"));
        };
        let cur_sig = screen_of(current).sig;
        let goals: HashSet<&str> = app
            .nodes
            .values()
            .filter(|n| n.title.to_lowercase().contains(&q) || n.location.to_lowercase().contains(&q))
            .map(|n| n.sig.as_str())
            .collect();
        if goals.is_empty() {
            let known: Vec<&str> = app.nodes.values().take(6).map(|n| n.title.as_str()).filter(|s| !s.is_empty()).collect();
            return Err(format!(
                "no learned screen matching '{target_query}' in '{app_key}' (known: {})",
                if known.is_empty() { "none".into() } else { known.join(", ") }
            ));
        }
        if goals.contains(cur_sig.as_str()) {
            let node = app.nodes.get(&cur_sig).cloned().unwrap_or_else(|| screen_of(current));
            return Ok((Vec::new(), node));
        }
        let mut adj: HashMap<&str, Vec<&Edge>> = HashMap::new();
        for e in &app.edges {
            if !allow_commit && e.name.as_deref().is_some_and(is_commit_label) {
                continue;
            }
            adj.entry(e.from.as_str()).or_default().push(e);
        }
        for list in adj.values_mut() {
            list.sort_by_key(|e| std::cmp::Reverse((e.hits, e.last_used)));
        }
        let mut queue: VecDeque<(&str, Vec<Edge>)> = VecDeque::new();
        let mut visited: HashSet<&str> = HashSet::new();
        visited.insert(cur_sig.as_str());
        queue.push_back((cur_sig.as_str(), Vec::new()));
        while let Some((node, path)) = queue.pop_front() {
            if path.len() >= MAX_BFS_DEPTH {
                continue;
            }
            if let Some(edges) = adj.get(node) {
                for &edge in edges {
                    if !visited.insert(edge.to.as_str()) {
                        continue;
                    }
                    let mut next_path = path.clone();
                    next_path.push(edge.clone());
                    if goals.contains(edge.to.as_str()) {
                        let dest = app.nodes.get(edge.to.as_str()).cloned().unwrap_or(ScreenNode {
                            sig: edge.to.clone(),
                            title: String::new(),
                            location: String::new(),
                        });
                        return Ok((next_path, dest));
                    }
                    queue.push_back((edge.to.as_str(), next_path));
                }
            }
        }
        Err(format!("no safe click path from current screen to '{target_query}' in '{app_key}'"))
    }
}

impl Drop for UiGraph {
    fn drop(&mut self) {
        self.flush();
    }
}

pub fn edges_to_steps(edges: &[Edge]) -> Vec<Step> {
    edges
        .iter()
        .filter_map(|e| match e.op.as_str() {
            "click" => e.name.as_ref().map(|n| Step {
                op: Op::Click,
                action: Action::Click { at: Point::Named(n.clone()), button: Button::Left, count: 1, mods: Mods::default(), warp: false },
                expect: None,
                timeout_ms: None,
                target_id: None,
                if_text: None,
                if_not_text: None,
                optional: false,
                repeat: None,
                until: None,
            }),
            "select" => e.name.as_ref().map(|n| Step {
                op: Op::Select,
                action: Action::Select { at: ElemRef::Name(n.clone()), option: e.text.clone().unwrap_or_default() },
                expect: None,
                timeout_ms: None,
                target_id: None,
                if_text: None,
                if_not_text: None,
                optional: false,
                repeat: None,
                until: None,
            }),
            _ => None,
        })
        .collect()
}

pub fn app_key_of(location: &str, app: &str) -> String {
    if let Some(host) = crate::net::host_of(location) {
        return host.to_ascii_lowercase();
    }
    app.trim().to_ascii_lowercase()
}

pub fn screen_of(s: &Snapshot) -> ScreenNode {
    let title = s.title.trim().to_string();
    let location = strip_query_and_fragment(s.location.trim());
    let mut sig = format!("{}|{}", title.to_lowercase(), location.to_lowercase());
    if title.is_empty() && location.is_empty() {
        let top: Vec<String> = s
            .elements
            .iter()
            .filter(|e| !e.name.is_empty())
            .take(4)
            .map(|e| format!("{}:{}", e.role.code(), e.name.to_lowercase()))
            .collect();
        sig = top.join(",");
    }
    ScreenNode { sig, title, location }
}

fn strip_query_and_fragment(u: &str) -> String {
    u.split(['?', '#']).next().unwrap_or(u).to_string()
}

fn is_commit_label(label: &str) -> bool {
    let l = label.trim().to_lowercase();
    const COMMIT_WORDS: &[&str] = &[
        "pay", "order", "submit", "send", "delete", "remove", "buy", "confirm", "purchase", "оплат", "отправ", "удал", "подтверд", "заказ",
    ];
    COMMIT_WORDS.iter().any(|w| l.contains(w))
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn save_store(path: &Path, store: &Store) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let json = serde_json::to_string(store).map_err(|e| format!("serialize graph: {e}"))?;
    std::fs::write(&tmp, json).map_err(|e| format!("write graph: {e}"))?;
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::copy(&tmp, path);
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Element, Flags, Role};

    #[test]
    fn commit_buttons_are_known_in_any_case_and_language() {
        for label in ["Отправить", "УДАЛИТЬ", "Подтвердить заказ", "Оплатить", "Place Order", "SUBMIT"] {
            assert!(is_commit_label(label), "{label}");
        }
        for label in ["Далее", "Settings", "Корзина"] {
            assert!(!is_commit_label(label), "{label}");
        }
    }

    fn snap(title: &str, url: &str) -> Snapshot {
        Snapshot {
            title: title.into(),
            location: url.into(),
            elements: vec![Element {
                id: 1,
                role: Role::Button,
                name: "Go".into(),
                value: None,
                flags: Flags::default(),
                rect: crate::model::Rect::default(),
                locator: Some("k1".into()),
            }],
            offscreen: 0,
        }
    }

    fn click_step(name: &str) -> Step {
        Step {
            op: Op::Click,
            action: Action::Click { at: Point::Named(name.into()), button: Button::Left, count: 1, mods: Mods::default(), warp: false },
            expect: None,
            timeout_ms: None,
            target_id: None,
            if_text: None,
            if_not_text: None,
            optional: false,
            repeat: None,
            until: None,
        }
    }

    #[test]
    fn bfs_finds_shortest_safe_path_and_blocks_commit_edges() {
        let g = UiGraph::in_memory();
        let home = snap("Shop · Home", "https://shop.test/?utm=1");
        let cat = snap("Shop · Catalog", "https://shop.test/catalog");
        let cart = snap("Shop · Cart", "https://shop.test/cart");
        let done = snap("Shop · Done", "https://shop.test/done");
        g.record("shop.test", &home, &cat, &click_step("Catalog"), None);
        g.record("shop.test", &cat, &cart, &click_step("Cart"), None);
        g.record("shop.test", &cart, &done, &click_step("Place order"), None);

        let (edges, dest) = g.find_path("shop.test", &home, "Cart", false).unwrap();
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[0].name.as_deref(), Some("Catalog"));
        assert_eq!(edges[1].name.as_deref(), Some("Cart"));
        assert_eq!(dest.title, "Shop · Cart");

        // Commit edge ("Place order") is blocked by default.
        assert!(g.find_path("shop.test", &home, "Done", false).is_err());
        assert_eq!(g.find_path("shop.test", &home, "Done", true).unwrap().0.len(), 3);
    }

    #[test]
    fn graph_persists_and_strips_query_strings() {
        let dir = std::env::temp_dir().join(format!("cua-graph-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let g1 = UiGraph::load(&dir);
        let a = snap("Inbox", "https://mail.test/inbox?token=secret");
        let b = snap("Settings", "https://mail.test/settings?tab=1");
        g1.record("mail.test", &a, &b, &click_step("Settings"), None);
        let raw = std::fs::read_to_string(dir.join("graph.json")).unwrap();
        assert!(!raw.contains("secret"), "query strings must not be persisted");

        let g2 = UiGraph::load(&dir);
        let (edges, _) = g2.find_path("mail.test", &a, "Settings", false).unwrap();
        assert_eq!(edges.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pruning_a_stale_edge_sends_bfs_the_other_way_then_nowhere() {
        let g = UiGraph::in_memory();
        let home = snap("Shop · Home", "https://shop.test/");
        let cat = snap("Shop · Catalog", "https://shop.test/catalog");
        let cart = snap("Shop · Cart", "https://shop.test/cart");
        g.record("shop.test", &home, &cart, &click_step("Basket"), None);
        g.record("shop.test", &home, &cat, &click_step("Catalog"), None);
        g.record("shop.test", &cat, &cart, &click_step("Cart"), None);
        let (direct, _) = g.find_path("shop.test", &home, "Cart", false).unwrap();
        assert_eq!(direct.len(), 1);
        let e = &direct[0];

        assert!(g.prune_edge("Shop.Test", &e.from, &e.to, &e.op, e.name.as_deref()));
        assert!(!g.prune_edge("shop.test", &e.from, &e.to, &e.op, e.name.as_deref()), "already gone");
        let (detour, _) = g.find_path("shop.test", &home, "Cart", false).unwrap();
        let names: Vec<_> = detour.iter().map(|e| e.name.as_deref()).collect();
        assert_eq!(names, [Some("Catalog"), Some("Cart")]);

        let first = &detour[0];
        assert!(g.prune_edge("shop.test", &first.from, &first.to, &first.op, first.name.as_deref()));
        let err = g.find_path("shop.test", &home, "Cart", false).unwrap_err();
        assert!(err.contains("no safe click path"), "{err}");
        assert!(!g.prune_edge("other.test", &first.from, &first.to, &first.op, first.name.as_deref()), "unknown app");
    }

    #[test]
    fn a_pruned_edge_stays_gone_after_reload() {
        let dir = std::env::temp_dir().join(format!("cua-graph-prune-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let g1 = UiGraph::load(&dir);
        let a = snap("Inbox", "https://mail.test/inbox");
        let b = snap("Settings", "https://mail.test/settings");
        g1.record("mail.test", &a, &b, &click_step("Settings"), None);
        let (edges, _) = g1.find_path("mail.test", &a, "Settings", false).unwrap();
        let e = &edges[0];
        assert!(g1.prune_edge("mail.test", &e.from, &e.to, &e.op, e.name.as_deref()));

        let g2 = UiGraph::load(&dir);
        assert!(g2.find_path("mail.test", &a, "Settings", false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cyrillic_titles_and_signatures_match_case_insensitively() {
        let g = UiGraph::in_memory();
        let home = snap("Магазин · Главная", "https://shop.test/");
        let cart = snap("Магазин · КОРЗИНА", "https://shop.test/cart");
        g.record("shop.test", &home, &cart, &click_step("Корзина"), None);

        let home_lower = snap("магазин · главная", "https://shop.test/");
        assert_eq!(screen_of(&home).sig, screen_of(&home_lower).sig);
        let (edges, dest) = g.find_path("shop.test", &home_lower, "корзина", false).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(dest.title, "Магазин · КОРЗИНА");

        let empty_upper = Snapshot {
            title: String::new(),
            location: String::new(),
            elements: vec![Element {
                id: 1,
                role: Role::Button,
                name: "Профиль".into(),
                value: None,
                flags: Flags::default(),
                rect: crate::model::Rect::default(),
                locator: None,
            }],
            offscreen: 0,
        };
        assert_eq!(screen_of(&empty_upper).sig, "btn:профиль");
    }
}

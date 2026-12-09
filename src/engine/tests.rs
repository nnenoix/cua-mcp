//! Engine behavior against a scripted fake driver.

use std::sync::Mutex;

use serde_json::json;

use super::exec::batchable;
use super::*;
use crate::config::{Config, Isolate};
use crate::model::{Flags, RawElement, Rect, Role};
use crate::steps;

#[derive(Clone)]
struct FakeEl {
    key: &'static str,
    role: Role,
    name: String,
    value: Option<String>,
    checked: bool,
}

pub struct Fake {
    /// The kind of target this driver serves (an agent driver tags its own isolation mode).
    kind: Kind,
    /// Its windows: (handle, app).
    windows: Mutex<Vec<(String, String)>>,
    /// Apps it was asked to start, and handles it was asked to close.
    pub launched: Mutex<Vec<String>>,
    pub closed: Mutex<Vec<String>>,
    els: Mutex<Vec<FakeEl>>,
    title: Mutex<String>,
    pub actions: Mutex<Vec<DAction>>,
    /// Re-render this element under a new key on the first action aimed at it (old, new).
    rekey: Mutex<Option<(&'static str, &'static str)>>,
    /// Remove this element on the first action aimed at it (an item of an open menu closes the menu).
    vanish: Mutex<Option<&'static str>>,
    /// How long the app takes to settle after each action.
    settle_ms: Mutex<u64>,
    /// The window went away: it leaves the list and actions on it fail.
    gone: Mutex<bool>,
    /// Handles the engine told the driver to forget.
    forgotten: Mutex<Vec<String>>,
    /// A note the driver hands over once.
    note: Mutex<Option<String>>,
    /// An element the app renders only after this many more looks.
    late: Mutex<Option<(u32, FakeEl)>>,
    /// Menu items that open a submenu, each with the item it shows `menu_looks` looks after a click.
    submenus: Mutex<Vec<(&'static str, FakeEl)>>,
    menu_looks: Mutex<u32>,
    /// Keys whose click the user's click elsewhere follows at once, closing every open menu (one entry per click).
    cancels: Mutex<Vec<&'static str>>,
    /// Snapshots taken so far.
    looks: Mutex<u32>,
    /// Locators the engine asked the driver to find (a full UI walk on a real desktop).
    pub finds: Mutex<Vec<String>>,
}

impl Fake {
    pub fn new() -> Arc<Fake> {
        Arc::new(Fake::of(Kind::Window, &[("h1", "fake.exe")], "Login"))
    }

    /// The agent driver of an isolation mode, with no window yet and `title` on all it starts.
    fn isolated(mode: Isolate, title: &str) -> Arc<Fake> {
        Arc::new(Fake::of(Kind::Session(mode), &[], title))
    }

    fn of(kind: Kind, windows: &[(&str, &str)], title: &str) -> Fake {
        Fake {
            kind,
            windows: Mutex::new(windows.iter().map(|(h, a)| (h.to_string(), a.to_string())).collect()),
            launched: Mutex::new(Vec::new()),
            closed: Mutex::new(Vec::new()),
            els: Mutex::new(vec![
                FakeEl { key: "next", role: Role::Button, name: "Next".into(), value: None, checked: false },
                FakeEl { key: "email", role: Role::Input, name: "Email".into(), value: Some(String::new()), checked: false },
                FakeEl { key: "rem", role: Role::Check, name: "Remember".into(), value: None, checked: false },
            ]),
            title: Mutex::new(title.into()),
            actions: Mutex::new(Vec::new()),
            rekey: Mutex::new(None),
            vanish: Mutex::new(None),
            settle_ms: Mutex::new(0),
            gone: Mutex::new(false),
            forgotten: Mutex::new(Vec::new()),
            note: Mutex::new(None),
            late: Mutex::new(None),
            submenus: Mutex::new(Vec::new()),
            menu_looks: Mutex::new(0),
            cancels: Mutex::new(Vec::new()),
            looks: Mutex::new(0),
            finds: Mutex::new(Vec::new()),
        }
    }

    fn find(&self, key: &str) -> Option<FakeEl> {
        self.els.lock().unwrap().iter().find(|e| e.key == key).cloned()
    }

    /// A click on a menu item: one with a submenu shows it (or closes it when shown), any other
    /// runs and closes the menu.
    fn click_menu(&self, els: &mut Vec<FakeEl>, key: &str) {
        let submenus = self.submenus.lock().unwrap();
        let in_menu = |k: &str| submenus.iter().any(|(_, it)| it.key == k);
        if let Some((_, item)) = submenus.iter().find(|(opener, _)| *opener == key) {
            if els.iter().any(|e| e.key == item.key) {
                let mut shut = vec![item.key];
                while let Some((_, it)) = submenus.iter().find(|(opener, _)| shut.last() == Some(opener)) {
                    shut.push(it.key);
                }
                els.retain(|e| !shut.contains(&e.key));
            } else {
                *self.late.lock().unwrap() = Some((*self.menu_looks.lock().unwrap(), item.clone()));
            }
        } else if let Some(name) = els.iter().find(|e| e.key == key && in_menu(key)).map(|e| e.name.clone()) {
            els.retain(|e| !in_menu(e.key));
            *self.title.lock().unwrap() = name;
        }
        let mut cancels = self.cancels.lock().unwrap();
        if let Some(at) = cancels.iter().position(|c| *c == key) {
            cancels.remove(at);
            els.retain(|e| !in_menu(e.key));
            *self.late.lock().unwrap() = None;
        }
    }

    fn info(&self, handle: &str, app: &str) -> TargetInfo {
        TargetInfo { kind: self.kind, handle: handle.into(), title: self.title.lock().unwrap().clone(), app: app.into() }
    }
}

impl Driver for Fake {
    fn list(&self, _filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        if *self.gone.lock().unwrap() {
            return Ok(Vec::new());
        }
        Ok(self.windows.lock().unwrap().iter().map(|(h, a)| self.info(h, a)).collect())
    }
    fn launch(&self, app: &str, _args: &str) -> Result<TargetInfo, String> {
        let mut launched = self.launched.lock().unwrap();
        launched.push(app.to_string());
        let handle = format!("h{}", launched.len());
        self.windows.lock().unwrap().push((handle.clone(), app.to_string()));
        Ok(self.info(&handle, app))
    }
    fn alive(&self, _h: &str) -> bool {
        !*self.gone.lock().unwrap()
    }
    fn forget(&self, h: &str) {
        self.forgotten.lock().unwrap().push(h.to_string());
    }
    fn take_note(&self, _h: &str) -> Option<String> {
        self.note.lock().unwrap().take()
    }
    fn close(&self, h: &str) -> Result<(), String> {
        self.closed.lock().unwrap().push(h.to_string());
        self.windows.lock().unwrap().retain(|(w, _)| w != h);
        Ok(())
    }
    fn snapshot(&self, _h: &str, _all: bool) -> Result<RawSnapshot, String> {
        *self.looks.lock().unwrap() += 1;
        let shown = {
            let mut late = self.late.lock().unwrap();
            match late.take() {
                Some((0, el)) => Some(el),
                Some((n, el)) => {
                    *late = Some((n - 1, el));
                    None
                }
                None => None,
            }
        };
        let mut els = self.els.lock().unwrap();
        els.extend(shown);
        let submenus = self.submenus.lock().unwrap();
        Ok(RawSnapshot {
            title: self.title.lock().unwrap().clone(),
            location: "fake.exe".into(),
            elements: els
                .iter()
                .enumerate()
                .map(|(i, e)| RawElement {
                    key: e.key.into(),
                    role: e.role,
                    name: e.name.clone(),
                    value: e.value.clone(),
                    flags: Flags(
                        if e.checked { Flags::CHECKED } else { 0 } | if submenus.iter().any(|(opener, _)| *opener == e.key) { Flags::COLLAPSED } else { 0 },
                    ),
                    rect: Rect { x: 10.0, y: 10.0 + 30.0 * i as f64, w: 100.0, h: 20.0 },
                    locator: Some(format!("aid={}", e.key)),
                })
                .collect(),
            offscreen: 0,
            scale: 1.0,
        })
    }
    fn text(&self, _h: &str) -> Result<String, String> {
        Ok(self.els.lock().unwrap().iter().map(|e| e.name.clone()).collect::<Vec<_>>().join("\n"))
    }
    fn perform(&self, _h: &str, a: &DAction) -> Result<(), String> {
        self.actions.lock().unwrap().push(a.clone());
        let mut els = self.els.lock().unwrap();
        let target = match a {
            DAction::Click { at: Pointer::Key(k), .. } | DAction::Type { into: Some(k), .. } => Some(k.as_str()),
            _ => None,
        };
        if *self.gone.lock().unwrap() {
            return Err("window is gone".into());
        }
        let mut vanish = self.vanish.lock().unwrap();
        if vanish.is_some() && target == *vanish {
            *vanish = None;
            let submenus = self.submenus.lock().unwrap();
            let in_menu = |k: &str| submenus.iter().any(|(_, it)| it.key == k);
            let closes_menu = target.is_some_and(in_menu);
            els.retain(|e| Some(e.key) != target && !(closes_menu && in_menu(e.key)));
            return Err("element is gone".into());
        }
        let mut rekey = self.rekey.lock().unwrap();
        if let Some((old, new)) = *rekey
            && target == Some(old) {
                *rekey = None;
                if let Some(e) = els.iter_mut().find(|e| e.key == old) {
                    e.key = new;
                }
                return Err("element is gone".into());
            }
        match a {
            DAction::Click { at: Pointer::Key(k), .. } => match k.as_str() {
                "next" => {
                    els.retain(|e| e.key != "next");
                    els.push(FakeEl { key: "done", role: Role::Link, name: "Done".into(), value: None, checked: false });
                    *self.title.lock().unwrap() = "Welcome".into();
                }
                "rem" => {
                    if let Some(e) = els.iter_mut().find(|e| e.key == "rem") {
                        e.checked = !e.checked;
                    }
                }
                other => {
                    if !els.iter().any(|e| e.key == other) {
                        return Err("element is gone".into());
                    }
                    self.click_menu(&mut els, other);
                }
            },
            DAction::Type { into: Some(k), text, .. } => {
                let e = els.iter_mut().find(|e| e.key == k).ok_or("element is gone")?;
                e.value = Some(text.clone());
            }
            _ => {}
        }
        Ok(())
    }
    fn wait(&self, _h: &str, c: &DCond, _t: Duration) -> Result<bool, String> {
        Ok(match c {
            DCond::Text(t) => self.title.lock().unwrap().contains(t.as_str()) || self.els.lock().unwrap().iter().any(|e| e.name.contains(t.as_str())),
            DCond::NoText(t) => !self.els.lock().unwrap().iter().any(|e| e.name.contains(t.as_str())),
            DCond::Title(t) => self.title.lock().unwrap().contains(t.as_str()),
            DCond::Exists(k) => self.find(k).is_some(),
            DCond::Gone(k) => self.find(k).is_none(),
            DCond::Value(k, v) => self.find(k).and_then(|e| e.value).as_deref() == Some(v.as_str()),
            DCond::Url(_) => false,
            DCond::Changed(fp) => self.fingerprint("")? != *fp,
        })
    }
    fn settle(&self, _h: &str, _t: Duration) {
        std::thread::sleep(Duration::from_millis(*self.settle_ms.lock().unwrap()));
    }
    fn fingerprint(&self, _h: &str) -> Result<String, String> {
        let els = self.els.lock().unwrap();
        Ok(els.iter().map(|e| format!("{}{:?}{}", e.key, e.value, e.checked)).collect::<Vec<_>>().join("|"))
    }
    /// `aid=<key>` as in snapshots, or `deep=<key>`: a locator only a full walk resolves.
    fn find(&self, _h: &str, locator: &str) -> Result<Option<String>, String> {
        self.finds.lock().unwrap().push(locator.to_string());
        let els = self.els.lock().unwrap();
        Ok(els.iter().find(|e| locator == format!("aid={}", e.key) || locator == format!("deep={}", e.key)).map(|e| e.key.to_string()))
    }
}

fn engine_with(fake: Arc<Fake>) -> (Arc<Engine>, String) {
    let e = Engine::new(Config::default(), Drivers { web: None, desktop: Some(fake), isolate: None, user: None });
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    (e, id)
}

#[test]
fn observe_full_then_delta_after_act() {
    let (e, id) = engine_with(Fake::new());
    let first = e.tool_observe(1, &json!({"target_id": id})).unwrap();
    assert_eq!(
        first.first_text(),
        "w1 rev 1 \"Login\" fake.exe\n[1] btn \"Next\"\n[2] input \"Email\" =\"\"\n[3] check \"Remember\"\n"
    );
    let out = e
        .tool_act(1, &json!({"target_id": id, "rev": 1, "steps": [
            {"op":"type","id":2,"text":"a@b.c"},
            {"op":"click","id":3},
            {"op":"click","id":1,"expect":"text:Welcome"}
        ]}))
        .unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert_eq!(
        out.first_text(),
        "done 3/3\nw1 rev 2 (since 1: +1 -1 ~2) title \"Welcome\"\n+[4] link \"Done\"\n~[2] input \"Email\" =\"a@b.c\"\n~[3] check \"Remember\" checked\n-[1]\n"
    );
    let again = e.tool_observe(1, &json!({"target_id": id})).unwrap();
    assert_eq!(again.first_text(), "w1 rev 2 unchanged since rev 2\n");
}

#[test]
fn stale_rev_with_gone_element_does_nothing() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","id":1}]})).unwrap();
    let before = fake.actions.lock().unwrap().len();
    let out = e.tool_act(1, &json!({"target_id": id, "rev": 1, "steps": [{"op":"click","id":1}]})).unwrap_err();
    assert!(out.contains("element [1] changed or is gone since rev 1"), "{out}");
    assert_eq!(fake.actions.lock().unwrap().len(), before, "nothing performed");
}

#[test]
fn stale_rev_with_surviving_elements_still_runs() {
    let (e, id) = engine_with(Fake::new());
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","id":3}]})).unwrap();
    let out = e.tool_act(1, &json!({"target_id": id, "rev": 1, "steps": [{"op":"type","id":2,"text":"x"}]})).unwrap();
    assert!(out.first_text().starts_with("done 1/1"), "{}", out.first_text());
}

#[test]
fn stale_rev_allows_same_dom_node_translated_label_on_same_url() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    // Simulate Chrome Auto-Translate changing the label on the exact same DOM node ("Next" -> "Далее").
    fake.els.lock().unwrap()[0].name = "Далее".into();
    let out = e.tool_act(1, &json!({"target_id": id, "rev": 1, "steps": [{"op":"click","id":1}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert!(out.first_text().starts_with("done 1/1"), "{}", out.first_text());
}

#[test]
fn stale_rev_rejects_role_change_on_same_id() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    fake.els.lock().unwrap()[0].role = Role::Text;
    let err = e.tool_act(1, &json!({"target_id": id, "rev": 1, "steps": [{"op":"click","id":1}]})).unwrap_err();
    assert!(err.contains("element [1] changed or is gone since rev 1"), "{err}");
}

#[test]
fn failed_expect_names_the_step_and_stops() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    let out = e
        .tool_act(1, &json!({"target_id": id, "steps": [
            {"op":"click","id":3,"expect":"text:Nowhere","timeout_ms":10},
            {"op":"click","id":1}
        ]}))
        .unwrap();
    assert!(out.is_error);
    assert!(out.first_text().starts_with("step 1/2 click done; expect not met within 10ms (not retried)"), "{}", out.first_text());
    assert_eq!(fake.actions.lock().unwrap().len(), 1);
}

#[test]
fn leases_keep_two_clients_apart_until_release() {
    let (e, id) = engine_with(Fake::new());
    e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","id":3}]})).unwrap();
    let err = e.tool_act(2, &json!({"target_id": id, "steps": [{"op":"click","id":3}]})).unwrap_err();
    assert!(err.contains("leased by another client"), "{err}");
    e.session_closed(1);
    assert!(e.tool_act(2, &json!({"target_id": id, "steps": [{"op":"click","id":3}]})).is_ok());
}

#[test]
fn each_session_gets_its_own_baseline() {
    let (e, id) = engine_with(Fake::new());
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","id":3}]})).unwrap();
    let other = e.tool_observe(2, &json!({"target_id": id})).unwrap();
    assert!(other.first_text().starts_with("w1 rev 2 \"Login\""), "a new client sees the full list: {}", other.first_text());
}

#[test]
fn find_filters_elements() {
    let (e, id) = engine_with(Fake::new());
    let out = e.tool_observe(1, &json!({"target_id": id, "find": "mail"})).unwrap();
    assert_eq!(out.first_text(), "w1 rev 1 find \"mail\":\n[2] input \"Email\" =\"\"\n");
}

#[test]
fn unknown_target_and_element_are_explained() {
    let (e, id) = engine_with(Fake::new());
    assert!(e.tool_observe(1, &json!({"target_id": "t9"})).unwrap_err().contains("call target list"));
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","id":99}]})).unwrap();
    assert!(out.is_error);
    assert!(out.first_text().contains("element [99] is unknown"), "{}", out.first_text());
}

#[test]
fn steps_can_name_elements_instead_of_ids() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    let out = e
        .tool_act(1, &json!({"target_id": id, "steps": [
            {"op":"type","name":"email","text":"x@y.z"},
            {"op":"click","name":"Next","expect":"text:Welcome"},
            {"op":"click","name":"Done"}
        ]}))
        .unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    let bad = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","name":"Nope","timeout_ms":100}]})).unwrap();
    assert!(bad.first_text().contains("no visible element named \"Nope\""), "{}", bad.first_text());
}

#[test]
fn a_step_waits_for_the_element_it_names_to_appear() {
    let fake = Fake::new();
    *fake.late.lock().unwrap() = Some((5, FakeEl { key: "search", role: Role::Input, name: "Search".into(), value: Some(String::new()), checked: false }));
    let (e, id) = engine_with(fake.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"type","name":"Search","text":"lamp"}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert_eq!(fake.find("search").and_then(|el| el.value).as_deref(), Some("lamp"));
}

#[test]
fn wait_for_and_assert() {
    let (e, id) = engine_with(Fake::new());
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    let ok = e
        .tool_act(1, &json!({"target_id": id, "steps": [
            {"op":"click","id":1},
            {"op":"wait_for","text":"Done"},
            {"op":"assert","expect":"gone:1"},
            {"op":"assert","expect":"title:Welcome"}
        ]}))
        .unwrap();
    assert!(!ok.is_error, "{}", ok.first_text());
    let bad = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"assert","expect":"text:Nope"}]})).unwrap();
    assert!(bad.first_text().starts_with("step 1/1 assert failed: assertion is false"));
}

#[test]
fn a_name_is_found_again_when_the_page_re_renders_under_it() {
    let fake = Fake::new();
    *fake.rekey.lock().unwrap() = Some(("email", "email2"));
    let (e, id) = engine_with(fake.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"type","name":"Email","text":"a@b.c"}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert_eq!(fake.find("email2").and_then(|e| e.value).as_deref(), Some("a@b.c"));
}

#[test]
fn an_id_follows_its_element_when_it_is_rendered_again() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    *fake.rekey.lock().unwrap() = Some(("email", "email2"));
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"type","id":2,"text":"a@b.c"}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert_eq!(fake.find("email2").and_then(|e| e.value).as_deref(), Some("a@b.c"));
}

#[test]
fn an_id_whose_element_is_gone_is_reported() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    *fake.vanish.lock().unwrap() = Some("email");
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"type","id":2,"text":"a@b.c"}]})).unwrap();
    assert!(out.is_error && out.first_text().contains("gone"), "{}", out.first_text());
}

struct NoOut;

impl crate::session::Outbox for NoOut {
    fn send(&self, _msg: Value) {}
}

#[test]
fn a_driver_note_reaches_the_agent_once() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    let s = crate::session::Session::new(e.clone(), Arc::new(NoOut));
    *fake.note.lock().unwrap() = Some("it took the foreground when it started".into());
    let first = e.call(&s, "observe", &json!({"target_id": id}));
    assert!(first.first_text().ends_with("note: it took the foreground when it started\n"), "{}", first.first_text());
    let again = e.call(&s, "observe", &json!({"target_id": id}));
    assert!(!again.first_text().contains("note:"), "{}", again.first_text());
}

#[test]
fn a_target_that_left_the_list_is_forgotten_by_the_engine_and_its_driver() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    *fake.gone.lock().unwrap() = true;
    e.target_list(None).unwrap();
    assert_eq!(fake.forgotten.lock().unwrap().as_slice(), ["h1"]);
    let err = e.tool_observe(1, &json!({"target_id": id})).unwrap_err();
    assert!(err.contains("was closed"), "{err}");
}

#[test]
fn a_target_that_closed_under_a_call_is_forgotten_at_once() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    let s = crate::session::Session::new(e.clone(), Arc::new(NoOut));
    e.call(&s, "observe", &json!({"target_id": id}));
    *fake.gone.lock().unwrap() = true;
    let out = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "click", "id": 1}]}));
    assert!(out.is_error && out.first_text().contains("gone"), "{}", out.first_text());
    assert_eq!(fake.forgotten.lock().unwrap().as_slice(), ["h1"]);
    let again = e.call(&s, "observe", &json!({"target_id": id}));
    assert!(again.is_error && again.first_text().contains("was closed"), "{}", again.first_text());
}

#[test]
fn a_target_that_still_exists_is_kept_after_a_failed_call() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    let s = crate::session::Session::new(e.clone(), Arc::new(NoOut));
    let out = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "click", "name": "No such button", "timeout_ms": 50}]}));
    assert!(out.is_error, "{}", out.first_text());
    assert!(fake.forgotten.lock().unwrap().is_empty());
    assert!(!e.call(&s, "observe", &json!({"target_id": id})).is_error);
}

#[test]
fn only_live_targets_the_master_opened_keep_it_running() {
    let fake = Arc::new(Fake::of(Kind::Window, &[("u1", "user.exe"), ("u2", "other.exe")], "Login"));
    let e = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(fake.clone()), isolate: None, user: None },
        |_| None,
    );
    let s = Session::new(e.clone(), Arc::new(NoOut));
    target(&e, &s, json!({"action": "list"}));
    assert_eq!(e.active_targets(), 2);
    assert_eq!(e.held_targets(), 0, "windows that were only listed hold nothing");
    let opened = target(&e, &s, json!({"action": "launch", "app": "fx.exe"}));
    let id = opened.split_whitespace().next().unwrap().to_string();
    assert_eq!(e.held_targets(), 1);
    target(&e, &s, json!({"action": "close", "target_id": id}));
    assert_eq!(e.held_targets(), 0, "a closed target is released");
    target(&e, &s, json!({"action": "launch", "app": "fx.exe"}));
    assert_eq!(e.held_targets(), 1);
    *fake.gone.lock().unwrap() = true;
    assert_eq!(e.held_targets(), 0, "a launched window that went away is released");
}

/// "... in 312ms (engine 4ms)" -> (312, 4)
fn skill_times(text: &str) -> (u64, u64) {
    let num = |after: &str| -> u64 {
        let rest = text.split(after).nth(1).unwrap_or("");
        rest.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(u64::MAX)
    };
    (num(" in "), num("engine "))
}

#[test]
fn a_skill_run_reports_engine_time_apart_from_waiting_for_the_app() {
    let fake = Fake::new();
    *fake.settle_ms.lock().unwrap() = 60;
    let dir = std::env::temp_dir().join(format!("cua-skill-timing-{}", std::process::id()));
    let e = Engine::with_skills(
        Config::default(),
        Drivers { web: None, desktop: Some(fake.clone()), isolate: None, user: None },
        crate::skill::Skills::with_dir(dir.clone()),
    );
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    crate::skill::tool(&e, 1, None, &json!({"action": "record", "target_id": id})).unwrap();
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"type","id":2,"text":"a@b.c"}, {"op":"click","id":3}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    crate::skill::tool(&e, 1, None, &json!({"action": "save", "name": "timing"})).unwrap();
    let ran = crate::skill::tool(&e, 1, None, &json!({"action": "run", "name": "timing", "target_id": id})).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let text = ran.first_text();
    assert!(text.contains("2/2 steps ok"), "{text}");
    let (total, engine) = skill_times(text);
    assert!(total >= 120, "two settles of 60 ms are in the total: {text}");
    assert!(engine < 60, "waiting for the app is not engine time: {text}");
}

/// An engine over `fake` as the desktop driver, with skills kept in a fresh folder.
fn engine_with_skills(fake: Arc<Fake>, tag: &str) -> (Arc<Engine>, String, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("cua-skill-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let e = Engine::with_skills(
        Config::default(),
        Drivers { web: None, desktop: Some(fake), isolate: None, user: None },
        crate::skill::Skills::with_dir(dir.clone()),
    );
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    (e, id, dir)
}

#[test]
fn a_skill_replay_takes_elements_its_snapshot_locates_without_a_driver_walk() {
    let fake = Fake::new();
    let (e, id, dir) = engine_with_skills(fake.clone(), "walk");
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    crate::skill::tool(&e, 1, None, &json!({"action": "record", "target_id": id})).unwrap();
    e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"type","id":2,"text":"a@b.c"}, {"op":"click","id":3}]})).unwrap();
    crate::skill::tool(&e, 1, None, &json!({"action": "save", "name": "walk"})).unwrap();
    let ran = crate::skill::tool(&e, 1, None, &json!({"action": "run", "name": "walk", "target_id": id})).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(ran.first_text().contains("2/2 steps ok"), "{}", ran.first_text());
    assert!(fake.finds.lock().unwrap().is_empty(), "driver walks: {:?}", fake.finds.lock().unwrap());
}

#[test]
fn a_skill_replay_asks_the_driver_for_an_element_its_snapshot_does_not_locate() {
    let fake = Fake::new();
    let (e, id, dir) = engine_with_skills(fake.clone(), "deep");
    let step = crate::skill::SkillStep { op: "click".into(), at: Some("deep=rem".into()), ..Default::default() };
    e.skills.save(&crate::skill::SkillFile { name: "deep".into(), version: 1, steps: vec![step], ..Default::default() }).unwrap();
    let ran = crate::skill::tool(&e, 1, None, &json!({"action": "run", "name": "deep", "target_id": id})).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(ran.first_text().contains("1/1 steps ok"), "{}", ran.first_text());
    assert_eq!(fake.finds.lock().unwrap().as_slice(), ["deep=rem"]);
    assert!(fake.find("rem").unwrap().checked, "the step clicked the element the driver found");
}

#[test]
fn an_emptied_page_is_a_transition() {
    let snap = |ids: &[u32]| model::Snapshot {
        title: String::new(),
        location: String::new(),
        elements: ids
            .iter()
            .map(|&id| model::Element {
                id,
                role: Role::Button,
                name: format!("b{id}"),
                value: None,
                flags: Flags::default(),
                rect: Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
                locator: None,
            })
            .collect(),
        offscreen: 0,
    };
    assert!(looks_like_transition(&snap(&[1, 2, 3, 4, 5, 6]), &snap(&[1])));
    assert!(!looks_like_transition(&snap(&[1, 2, 3, 4, 5, 6]), &snap(&[1, 7])), "something new came");
    assert!(!looks_like_transition(&snap(&[1, 2, 3, 4, 5, 6]), &snap(&[1, 2, 3, 4])), "most of the page is still there");
    assert!(!looks_like_transition(&snap(&[1, 2]), &snap(&[])), "too little to tell");
}

#[test]
fn new_text_lists_lines_that_appeared() {
    let s = model::Snapshot { title: String::new(), location: String::new(), elements: Vec::new(), offscreen: 0 };
    assert_eq!(new_text("Shop
Checkout", "Shop
Thank you!
Order #1234 is on its way.", &s).as_deref(), Some("Thank you! | Order #1234 is on its way."));
    assert_eq!(new_text("a
b", "b
a", &s), None);
    let long = "x".repeat(500);
    let t = new_text("", &long, &s).unwrap();
    assert!(t.chars().count() <= NEW_TEXT_MAX + 1, "{}", t.len());
}

// ---------- target isolate: both modes in one engine ----------

const PACKAGED: &str = "Microsoft.WinUI3ControlsGallery_8wekyb3d8bbwe!App";

/// Drivers whose `target isolate` reaches the hidden desktop's agent (titles "Desk") or the child
/// session's (titles "Child").
fn iso_drivers(child_enabled: fn() -> bool) -> (Drivers, Arc<Fake>, Arc<Fake>) {
    let desk = Fake::isolated(Isolate::Desktop, "Desk");
    let child = Fake::isolated(Isolate::Child, "Child");
    let (d, c) = (desk.clone(), child.clone());
    let start: IsolateFactory = Box::new(move |mode| {
        Ok(match mode {
            Isolate::Desktop => d.clone() as Arc<dyn Driver>,
            Isolate::Child => c.clone(),
        })
    });
    let drivers = Drivers { web: None, desktop: Some(Fake::new()), isolate: Some(Isolation { start, child_enabled }), user: None };
    (drivers, desk, child)
}

fn iso_engine(cfg: Config, child_enabled: fn() -> bool) -> (Arc<Engine>, Arc<Session>, Arc<Fake>, Arc<Fake>) {
    let (drivers, desk, child) = iso_drivers(child_enabled);
    let e = Engine::new(cfg, drivers);
    let s = Session::new(e.clone(), Arc::new(NoOut));
    (e, s, desk, child)
}

fn target(e: &Engine, s: &Session, args: Value) -> String {
    let out = e.call(s, "target", &args);
    assert!(!out.is_error, "{args}: {}", out.first_text());
    out.first_text().to_string()
}

#[test]
fn isolate_runs_the_app_in_the_mode_asked_for_and_both_modes_coexist() {
    let (e, s, desk, child) = iso_engine(Config::default(), || false);
    let c = target(&e, &s, json!({"action": "isolate", "app": "fx.exe", "isolate": "child"}));
    assert!(c.starts_with("s1 rev 1 \"Child\""), "{c}");
    let d = target(&e, &s, json!({"action": "isolate", "app": "fx.exe", "isolate": "desktop"}));
    assert!(d.starts_with("s2 rev 1 \"Desk\""), "both agents hand out window h1, yet they are two targets: {d}");
    assert_eq!(child.launched.lock().unwrap().as_slice(), ["fx.exe"]);
    assert_eq!(desk.launched.lock().unwrap().as_slice(), ["fx.exe"]);
    let list = target(&e, &s, json!({"action": "list"}));
    assert!(list.contains("s1 isolated child \"Child\" fx.exe\n") && list.contains("s2 isolated \"Desk\" fx.exe\n"), "{list}");
}

#[test]
fn isolate_without_a_mode_uses_the_configured_one() {
    for (mode, title) in [(Isolate::Desktop, "Desk"), (Isolate::Child, "Child")] {
        let (e, s, ..) = iso_engine(Config { isolate: mode, ..Config::default() }, || true);
        let out = target(&e, &s, json!({"action": "isolate", "app": "fx.exe"}));
        assert!(out.starts_with(&format!("s1 rev 1 \"{title}\"")), "{mode:?}: {out}");
    }
}

#[test]
fn a_packaged_app_goes_to_the_child_session_when_child_sessions_are_on() {
    let (e, s, desk, child) = iso_engine(Config::default(), || true);
    let out = target(&e, &s, json!({"action": "isolate", "app": PACKAGED}));
    assert!(out.contains("\"Child\""), "{out}");
    assert_eq!(child.launched.lock().unwrap().as_slice(), [PACKAGED]);
    target(&e, &s, json!({"action": "isolate", "app": PACKAGED, "isolate": "desktop"}));
    assert_eq!(desk.launched.lock().unwrap().as_slice(), [PACKAGED], "a mode asked for is kept (the hidden desktop refuses it itself)");
}

#[test]
fn a_packaged_app_stays_in_the_configured_mode_when_child_sessions_are_off() {
    let (e, s, desk, child) = iso_engine(Config::default(), || false);
    target(&e, &s, json!({"action": "isolate", "app": PACKAGED}));
    assert_eq!(desk.launched.lock().unwrap().as_slice(), [PACKAGED]);
    assert!(child.launched.lock().unwrap().is_empty());
}

#[test]
fn an_unknown_isolate_mode_is_refused() {
    let (e, s, desk, child) = iso_engine(Config::default(), || true);
    let out = e.call(&s, "target", &json!({"action": "isolate", "app": "fx.exe", "isolate": "elsewhere"}));
    assert!(out.is_error && out.first_text().contains("desktop or child"), "{}", out.first_text());
    assert!(desk.launched.lock().unwrap().is_empty() && child.launched.lock().unwrap().is_empty());
}

#[test]
fn each_isolated_target_is_served_by_the_agent_it_was_opened_in() {
    let (e, s, desk, child) = iso_engine(Config::default(), || false);
    target(&e, &s, json!({"action": "isolate", "app": "fx.exe", "isolate": "child"}));
    target(&e, &s, json!({"action": "isolate", "app": "fx.exe", "isolate": "desktop"}));
    let out = e.call(&s, "act", &json!({"target_id": "s1", "steps": [{"op": "click", "name": "Next", "expect": "title:Welcome"}]}));
    assert!(!out.is_error, "{}", out.first_text());
    assert_eq!((child.actions.lock().unwrap().len(), desk.actions.lock().unwrap().len()), (1, 0));
    let o = e.call(&s, "observe", &json!({"target_id": "s2", "mode": "full"}));
    assert!(o.first_text().starts_with("s2 rev 1 \"Desk\"") && o.first_text().contains("btn \"Next\""), "untouched by the click in s1: {}", o.first_text());
    e.call(&s, "act", &json!({"target_id": "s2", "steps": [{"op": "type", "name": "Email", "text": "a@b.c"}]}));
    assert_eq!((child.actions.lock().unwrap().len(), desk.actions.lock().unwrap().len()), (1, 1));
    target(&e, &s, json!({"action": "close", "target_id": "s1"}));
    assert_eq!(child.closed.lock().unwrap().as_slice(), ["h1"]);
    assert!(desk.closed.lock().unwrap().is_empty());
    assert!(e.call(&s, "observe", &json!({"target_id": "s1"})).first_text().contains("was closed"));
    assert!(!e.call(&s, "observe", &json!({"target_id": "s2"})).is_error);
}

#[test]
fn a_skill_recorded_on_an_isolated_target_reopens_it_in_the_same_mode() {
    let dir = std::env::temp_dir().join(format!("cua-skill-iso-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (drivers, desk, child) = iso_drivers(|| false);
    let e = Engine::with_skills(Config::default(), drivers, crate::skill::Skills::with_dir(dir.clone()));
    let s = Session::new(e.clone(), Arc::new(NoOut));
    target(&e, &s, json!({"action": "isolate", "app": "fx.exe", "isolate": "child"}));
    crate::skill::tool(&e, s.id, Some(&s), &json!({"action": "record", "target_id": "s1"})).unwrap();
    assert!(!e.call(&s, "act", &json!({"target_id": "s1", "steps": [{"op": "click", "name": "Remember"}]})).is_error);
    crate::skill::tool(&e, s.id, Some(&s), &json!({"action": "save", "name": "iso"})).unwrap();
    let saved = e.skills.load("iso").unwrap().start;
    let ran = crate::skill::tool(&e, s.id, Some(&s), &json!({"action": "run", "name": "iso"})).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(saved, Some(crate::skill::Start { kind: "iso_child".into(), open: "fx.exe".into() }));
    assert!(ran.first_text().contains("1/1 steps ok on s2"), "{}", ran.first_text());
    assert_eq!(child.launched.lock().unwrap().as_slice(), ["fx.exe", "fx.exe"]);
    assert!(desk.launched.lock().unwrap().is_empty());
}

#[test]
fn launch_defaults_to_isolation_when_available_and_honors_isolate_none() {
    let (drivers, desk, child) = iso_drivers(|| true);
    let user_win = Fake::new();
    let drivers = Drivers { desktop: Some(user_win.clone()), ..drivers };
    let e = Engine::with_foreground_blocker(Config::default(), drivers, |_| None);
    let s = Session::new(e.clone(), Arc::new(NoOut));

    // Default launch routes ordinary apps to hidden desktop, packaged apps to child session.
    let out = target(&e, &s, json!({"action": "launch", "app": "fx.exe"}));
    assert!(out.starts_with("s1 rev 1 \"Desk\""), "{out}");
    assert_eq!(desk.launched.lock().unwrap().as_slice(), ["fx.exe"]);
    assert!(user_win.launched.lock().unwrap().is_empty());

    let pkg = target(&e, &s, json!({"action": "launch", "app": PACKAGED}));
    assert!(pkg.starts_with("s2 rev 1 \"Child\""), "{pkg}");
    assert_eq!(child.launched.lock().unwrap().as_slice(), [PACKAGED]);
    assert_eq!(e.held_child_targets(), 1);

    // Explicit isolate: "none" uses the user's desktop when no game is in front.
    let on_user = target(&e, &s, json!({"action": "launch", "app": "fx.exe", "isolate": "none"}));
    assert!(on_user.starts_with("w3 rev 1"), "{on_user}");
    assert_eq!(user_win.launched.lock().unwrap().as_slice(), ["fx.exe"]);
}

#[test]
fn user_desktop_launch_and_focus_risking_actions_are_refused_while_a_game_is_in_front() {
    let (drivers, desk, _child) = iso_drivers(|| true);
    let user_win = Fake::new();
    let drivers = Drivers { desktop: Some(user_win.clone()), ..drivers };
    let e = Engine::with_foreground_blocker(Config::default(), drivers, |_| Some("cs2.exe is in front".into()));
    let s = Session::new(e.clone(), Arc::new(NoOut));

    // Isolated launch still succeeds while a game is in front.
    let ok = target(&e, &s, json!({"action": "launch", "app": "fx.exe"}));
    assert!(ok.starts_with("s1 rev 1 \"Desk\""), "{ok}");
    assert_eq!(desk.launched.lock().unwrap().as_slice(), ["fx.exe"]);

    // Launching onto the user's desktop is refused while a game owns the screen.
    let refused = e.call(&s, "target", &json!({"action": "launch", "app": "fx.exe", "isolate": "none"}));
    assert!(refused.is_error && refused.first_text().contains("cs2.exe is in front"), "{}", refused.first_text());
    assert!(user_win.launched.lock().unwrap().is_empty());

    // An existing visible desktop window still allows background clicks, but refuses right-click context menus.
    let list = target(&e, &s, json!({"action": "list"}));
    let wid = list.lines().find(|l| l.contains(" win ")).unwrap().split_whitespace().next().unwrap().to_string();
    assert!(!e.call(&s, "act", &json!({"target_id": wid, "steps": [{"op": "click", "name": "Remember"}]})).is_error);
    let rclick = e.call(&s, "act", &json!({"target_id": wid, "steps": [{"op": "rclick", "name": "Remember"}]}));
    assert!(rclick.is_error && rclick.first_text().contains("cs2.exe is in front"), "{}", rclick.first_text());
}

struct MirrorFake {
    host: String,
    export_host: String,
    mirrored: Mutex<Vec<SessionSnapshot>>,
    dropped: Mutex<Vec<String>>,
}

impl MirrorFake {
    fn new(host: &str) -> Arc<MirrorFake> {
        Arc::new(MirrorFake { host: host.into(), export_host: host.into(), mirrored: Mutex::new(Vec::new()), dropped: Mutex::new(Vec::new()) })
    }

    fn redirected(reported_host: &str, actual_host: &str) -> Arc<MirrorFake> {
        Arc::new(MirrorFake {
            host: reported_host.into(),
            export_host: actual_host.into(),
            mirrored: Mutex::new(Vec::new()),
            dropped: Mutex::new(Vec::new()),
        })
    }
}

impl Driver for MirrorFake {
    fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        Ok(vec![TargetInfo { kind: Kind::User, handle: "u-h".into(), title: "Admin".into(), app: format!("https://{}/admin", self.host) }])
    }
    fn close(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
        Ok(RawSnapshot { title: "Admin".into(), location: format!("https://{}/admin", self.host), elements: vec![], offscreen: 0, scale: 1.0 })
    }
    fn text(&self, _: &str) -> Result<String, String> {
        Ok("Admin".into())
    }
    fn perform(&self, _: &str, _: &DAction) -> Result<(), String> {
        Ok(())
    }
    fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> {
        Ok(true)
    }
    fn settle(&self, _: &str, _: Duration) {}
    fn fingerprint(&self, _: &str) -> Result<String, String> {
        Ok("1".into())
    }
    fn capture(&self, _: &str) -> Result<Frame, String> {
        Err("BACKGROUND_TAB: tab is in background".into())
    }
    fn page_host(&self, _: &str) -> Option<String> {
        Some(self.host.clone())
    }
    fn export_session(&self, _: &str) -> Result<SessionSnapshot, String> {
        Ok(SessionSnapshot {
            url: format!("https://{}/admin", self.export_host),
            origin: format!("https://{}", self.export_host),
            ua: "UA".into(),
            vw: 1280,
            vh: 800,
            dpr: 1.0,
            local: vec![("jwt".into(), "secret".into())],
            session: vec![],
            cookies: vec![SessionCookie {
                name: "sid".into(),
                value: "1".into(),
                domain: self.export_host.clone(),
                path: "/".into(),
                secure: true,
                http_only: true,
                same_site: "lax".into(),
                expires: None,
            }],
        })
    }
    fn render_session(&self, _source_id: &str, session: &SessionSnapshot) -> Result<Frame, String> {
        self.mirrored.lock().unwrap().push(session.clone());
        Ok(Frame { width: 64, height: 64, bgra: vec![240; 64 * 64 * 4] })
    }
    fn drop_mirror(&self, source_id: &str) {
        self.dropped.lock().unwrap().push(source_id.to_string());
    }
}

#[test]
fn vision_on_background_user_tab_mirrors_allowlisted_host_and_drops_mirror_on_close() {
    let user = MirrorFake::new("admin.mysite.ru");
    let web = MirrorFake::new("admin.mysite.ru");
    let (u, w) = (user.clone(), web.clone());
    let cfg = Config { session_sync_allowlist: vec!["admin.mysite.ru".into()], ..Config::default() };
    let drivers = Drivers {
        web: Some(Box::new(move || Ok(w.clone() as Arc<dyn Driver>))),
        desktop: None,
        isolate: None,
        user: Some(Box::new(move || Ok(u.clone() as Arc<dyn Driver>))),
    };
    let e = Engine::new(cfg, drivers);
    let s = Session::new(e.clone(), Arc::new(NoOut));
    let listed = target(&e, &s, json!({"action": "user"}));
    let uid = listed.split_whitespace().next().unwrap().to_string();
    let out = e.call(&s, "vision", &json!({"target_id": uid, "mode": "boxes"}));
    assert!(!out.is_error, "{}", out.first_text());
    assert!(out.first_text().contains("rendered via hidden agent browser"), "{}", out.first_text());
    assert_eq!(web.mirrored.lock().unwrap().len(), 1);
    assert_eq!(web.mirrored.lock().unwrap()[0].cookies[0].name, "sid");
    target(&e, &s, json!({"action": "close", "target_id": uid}));
    assert_eq!(web.dropped.lock().unwrap().as_slice(), [uid.as_str()]);
}

#[test]
fn vision_on_background_user_tab_refuses_unlisted_host_with_clear_guidance() {
    let user = MirrorFake::new("bank.example.com");
    let web = MirrorFake::new("bank.example.com");
    let (u, w) = (user.clone(), web.clone());
    let drivers = Drivers {
        web: Some(Box::new(move || Ok(w.clone() as Arc<dyn Driver>))),
        desktop: None,
        isolate: None,
        user: Some(Box::new(move || Ok(u.clone() as Arc<dyn Driver>))),
    };
    let e = Engine::new(Config::default(), drivers);
    let s = Session::new(e.clone(), Arc::new(NoOut));
    let listed = target(&e, &s, json!({"action": "user"}));
    let uid = listed.split_whitespace().next().unwrap().to_string();
    let out = e.call(&s, "vision", &json!({"target_id": uid, "mode": "boxes"}));
    assert!(out.is_error, "{}", out.first_text());
    assert!(out.first_text().contains("session_sync_allowlist") && out.first_text().contains("bank.example.com"), "{}", out.first_text());
    assert!(web.mirrored.lock().unwrap().is_empty());
}

#[test]
fn vision_on_background_user_tab_refuses_cross_origin_redirect_toctou() {
    let user = MirrorFake::redirected("localhost", "accounts.google.com");
    let web = MirrorFake::new("localhost");
    let (u, w) = (user.clone(), web.clone());
    let drivers = Drivers {
        web: Some(Box::new(move || Ok(w.clone() as Arc<dyn Driver>))),
        desktop: None,
        isolate: None,
        user: Some(Box::new(move || Ok(u.clone() as Arc<dyn Driver>))),
    };
    let e = Engine::new(Config::default(), drivers);
    let s = Session::new(e.clone(), Arc::new(NoOut));
    let listed = target(&e, &s, json!({"action": "user"}));
    let uid = listed.split_whitespace().next().unwrap().to_string();
    let out = e.call(&s, "vision", &json!({"target_id": uid, "mode": "boxes"}));
    assert!(out.is_error, "{}", out.first_text());
    assert!(out.first_text().contains("accounts.google.com"), "{}", out.first_text());
    assert!(web.mirrored.lock().unwrap().is_empty(), "must not mirror redirected non-allowlisted host");
}

#[test]
fn act_read_captures_multiple_views_in_one_call_with_compact_footer() {
    let f = Fake::new();
    let (e, id) = engine_with(f);
    let out = e
        .tool_act(
            1,
            &json!({
                "target_id": id,
                "steps": [
                    {"op": "read", "text": "Before"},
                    {"op": "click", "name": "Next"},
                    {"op": "read", "text": "After"}
                ]
            }),
        )
        .unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    let txt = out.first_text();
    assert!(txt.contains("done 3/3"), "{txt}");
    assert!(txt.contains("read [Before]") && txt.contains("Next"), "{txt}");
    assert!(txt.contains("read [After]") && txt.contains("Done"), "{txt}");
    assert!(txt.contains("elements)"), "compact footer expected: {txt}");
    assert!(!txt.contains("+["), "raw element dump should be omitted when read steps are present: {txt}");
}

#[test]
fn named_prefers_unique_semantic_control_over_generic_click_wrapper() {
    let f = Fake::new();
    f.els.lock().unwrap().extend([
        FakeEl { key: "drafts-link", role: Role::Link, name: "Drafts".into(), value: None, checked: false },
        FakeEl { key: "drafts-wrap", role: Role::Click, name: "Drafts".into(), value: None, checked: false },
        FakeEl { key: "dup-1", role: Role::Button, name: "Delete".into(), value: None, checked: false },
        FakeEl { key: "dup-2", role: Role::Button, name: "Delete".into(), value: None, checked: false },
    ]);
    let (e, id) = engine_with(f.clone());
    let ok = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "click", "name": "Drafts"}]})).unwrap();
    assert!(!ok.is_error, "{}", ok.first_text());
    assert!(matches!(f.actions.lock().unwrap().last(), Some(DAction::Click { at: Pointer::Key(k), .. }) if k == "drafts-link"));
    let amb = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "click", "name": "Delete"}]})).unwrap();
    assert!(amb.is_error && amb.first_text().contains("matches 2 elements"), "{}", amb.first_text());
}

fn with_delivery_radios(post: &'static str, courier: &'static str) -> Arc<Fake> {
    let f = Fake::new();
    f.els.lock().unwrap().extend([
        FakeEl { key: post, role: Role::Radio, name: "Post".into(), value: None, checked: true },
        FakeEl { key: courier, role: Role::Radio, name: "Courier".into(), value: None, checked: false },
    ]);
    f
}

#[test]
fn select_on_a_group_that_is_not_an_element_clicks_the_radio_named_like_the_option() {
    let f = with_delivery_radios("post", "courier");
    f.els.lock().unwrap().push(FakeEl { key: "city", role: Role::Combo, name: "City".into(), value: None, checked: false });
    let (e, id) = engine_with(f.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "select", "name": "Delivery", "text": "Courier"}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert!(out.first_text().contains("step 1: selected radio \"Courier\""), "{}", out.first_text());
    assert!(matches!(f.actions.lock().unwrap().as_slice(), [DAction::Click { at: Pointer::Key(k), .. }] if k == "courier"), "{:?}", f.actions.lock().unwrap());
    // A list that is on screen still gets the select itself.
    let city = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "select", "name": "City", "text": "Paris"}]})).unwrap();
    assert!(!city.is_error, "{}", city.first_text());
    assert!(matches!(f.actions.lock().unwrap().last(), Some(DAction::Select { key, option }) if key == "city" && option == "Paris"));
}

#[test]
fn select_does_not_pick_between_options_with_the_same_label() {
    let f = with_delivery_radios("c1", "c2");
    f.els.lock().unwrap()[3].name = "Courier".into();
    let (e, id) = engine_with(f.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "select", "name": "Delivery", "text": "Courier", "timeout_ms": 50}]})).unwrap();
    assert!(out.is_error, "{}", out.first_text());
    assert!(out.first_text().contains("no visible element named \"Delivery\"") && out.first_text().contains("matches 2 elements"), "{}", out.first_text());
    assert!(f.actions.lock().unwrap().is_empty(), "nothing clicked: {:?}", f.actions.lock().unwrap());
}

#[test]
fn select_waits_for_its_group_before_clicking_a_choice_named_like_the_option() {
    let f = Fake::new();
    f.els.lock().unwrap().push(FakeEl { key: "express-tab", role: Role::Tab, name: "Express".into(), value: None, checked: false });
    *f.late.lock().unwrap() = Some((3, FakeEl { key: "ship", role: Role::Combo, name: "Shipping".into(), value: None, checked: false }));
    let (e, id) = engine_with(f.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "select", "name": "Shipping", "text": "Express"}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert!(
        matches!(f.actions.lock().unwrap().as_slice(), [DAction::Select { key, option }] if key == "ship" && option == "Express"),
        "the list that rendered late gets the select, the tab is left alone: {:?}",
        f.actions.lock().unwrap()
    );
}

#[test]
fn select_does_not_take_a_short_option_for_part_of_a_longer_label() {
    let f = Fake::new();
    let (e, id) = engine_with(f.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "select", "name": "Size", "text": "M", "timeout_ms": 50}]})).unwrap();
    assert!(out.is_error && out.first_text().contains("no visible element named \"Size\""), "{}", out.first_text());
    assert!(f.actions.lock().unwrap().is_empty(), "\"Remember\" is not option \"M\": {:?}", f.actions.lock().unwrap());
}

#[test]
fn select_leaves_a_checked_box_named_like_the_option_checked() {
    let f = Fake::new();
    f.els.lock().unwrap()[2].checked = true;
    let (e, id) = engine_with(f.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "select", "name": "Options", "text": "Remember"}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert!(out.first_text().contains("already checked"), "{}", out.first_text());
    assert!(f.find("rem").is_some_and(|el| el.checked), "still checked");
}

#[test]
fn a_name_miss_lists_the_closest_labels() {
    let (e, id) = engine_with(Fake::new());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "click", "name": "Nxet", "timeout_ms": 50}]})).unwrap();
    assert!(out.is_error);
    assert!(out.first_text().contains("no visible element named \"Nxet\" (closest: [1] btn \"Next\")"), "{}", out.first_text());
}

#[test]
fn target_batch_open_url_with_read_and_batch_close_run_in_one_call() {
    struct BatchWeb {
        next: std::sync::atomic::AtomicU32,
        closed: Mutex<Vec<String>>,
    }
    impl Driver for BatchWeb {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn open_url(&self, url: &str) -> Result<TargetInfo, String> {
            let n = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            Ok(TargetInfo { kind: Kind::Tab, handle: format!("h{n}"), title: format!("Page {n}"), app: url.to_string() })
        }
        fn close(&self, handle: &str) -> Result<(), String> {
            self.closed.lock().unwrap().push(handle.to_string());
            Ok(())
        }
        fn snapshot(&self, handle: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot { title: format!("Title {handle}"), location: format!("https://{handle}.test"), elements: Vec::new(), offscreen: 0, scale: 1.0 })
        }
        fn text(&self, handle: &str) -> Result<String, String> {
            Ok(format!("Visible body for {handle}"))
        }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> { Ok(()) }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> { Ok(true) }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> { Ok("1".into()) }
        fn capture(&self, _: &str) -> Result<Frame, String> { Err("no".into()) }
    }
    let drv = Arc::new(BatchWeb { next: std::sync::atomic::AtomicU32::new(0), closed: Mutex::new(Vec::new()) });
    let d2 = drv.clone();
    let e = Engine::new(Config::default(), Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None });
    let s = Session::new(e.clone(), Arc::new(NoOut));
    let opened = target(&e, &s, json!({"action": "open_url", "urls": ["https://a.test", "https://b.test", "https://c.test"], "read": true}));
    assert!(opened.contains("Visible body for h1") && opened.contains("Visible body for h2") && opened.contains("Visible body for h3"), "{opened}");
    let ids: Vec<String> = opened.split("\n---\n").map(|blk| blk.split_whitespace().next().unwrap().to_string()).collect();
    assert_eq!(ids.len(), 3, "{opened}");
    let closed = target(&e, &s, json!({"action": "close", "target_ids": ids}));
    assert!(closed.starts_with("closed "), "{closed}");
    assert_eq!(drv.closed.lock().unwrap().len(), 3);
}

#[test]
fn child_apps_route_to_child_and_unmutated_desktop_target_auto_promotes_safely() {
    let (drivers, desk, child) = iso_drivers(|| true);
    let e = Engine::new(Config::default(), drivers);
    let s = Session::new(e.clone(), Arc::new(NoOut));

    // Known real-input apps (notepad.exe) route directly to child session when enabled.
    let np = target(&e, &s, json!({"action": "launch", "app": "notepad.exe"}));
    assert!(np.starts_with("s1 rev 1 \"Child\""), "{np}");
    assert_eq!(child.launched.lock().unwrap().as_slice(), ["notepad.exe"]);
    assert!(desk.launched.lock().unwrap().is_empty());

    // An ordinary app starts on hidden desktop, then explicit promote moves it to child.
    let fx = target(&e, &s, json!({"action": "launch", "app": "fx.exe"}));
    assert!(fx.starts_with("s2 rev 1 \"Desk\""), "{fx}");
    let promoted = target(&e, &s, json!({"action": "isolate", "target_id": "s2", "isolate": "child"}));
    assert!(promoted.contains("\"Child\"") && promoted.contains("promoted s2 to isolate: child"), "{promoted}");
    assert_eq!(desk.closed.lock().unwrap().as_slice(), ["h1"]);
    assert_eq!(child.launched.lock().unwrap().as_slice(), ["notepad.exe", "fx.exe"]);
}

#[test]
fn auto_promotion_triggers_before_first_mutation_and_refuses_after_mutation() {
    struct RefusingDesk(Arc<Fake>);
    impl Driver for RefusingDesk {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.0.list(f) }
        fn launch(&self, a: &str, args: &str) -> Result<TargetInfo, String> { self.0.launch(a, args) }
        fn close(&self, h: &str) -> Result<(), String> { self.0.close(h) }
        fn snapshot(&self, h: &str, all: bool) -> Result<RawSnapshot, String> { self.0.snapshot(h, all) }
        fn text(&self, h: &str) -> Result<String, String> { self.0.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> {
            if matches!(a, DAction::Hover { .. }) {
                return Err("hover needs the real pointer; use target isolate (child session)".into());
            }
            self.0.perform(h, a)
        }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.0.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.0.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.0.fingerprint(h) }
    }
    let desk_inner = Fake::isolated(Isolate::Desktop, "Desk");
    let desk = Arc::new(RefusingDesk(desk_inner.clone()));
    let child = Fake::isolated(Isolate::Child, "Child");
    let (d_drv, c_drv) = (desk.clone(), child.clone());
    let start: IsolateFactory = Box::new(move |mode| {
        Ok(match mode {
            Isolate::Desktop => d_drv.clone() as Arc<dyn Driver>,
            Isolate::Child => c_drv.clone(),
        })
    });
    let e = Engine::new(
        Config::default(),
        Drivers { web: None, desktop: None, isolate: Some(Isolation { start, child_enabled: || true }), user: None },
    );
    let s = Session::new(e.clone(), Arc::new(NoOut));

    // Fresh target s1: very first action is hover -> auto-promotes transparently to child!
    target(&e, &s, json!({"action": "launch", "app": "fx.exe"}));
    let out = e.call(&s, "act", &json!({"target_id": "s1", "steps": [{"op": "hover", "name": "Next"}]}));
    assert!(!out.is_error, "{}", out.first_text());
    assert!(out.first_text().contains("auto-promoted s1 to child session"), "{}", out.first_text());
    assert_eq!(child.actions.lock().unwrap().len(), 1);

    // Target s2: perform a mutating click first, then hover -> must NOT destroy state by relaunching!
    target(&e, &s, json!({"action": "launch", "app": "fx.exe"}));
    assert!(!e.call(&s, "act", &json!({"target_id": "s2", "steps": [{"op": "click", "name": "Remember"}]})).is_error);
    let refused = e.call(&s, "act", &json!({"target_id": "s2", "steps": [{"op": "hover", "name": "Next"}]}));
    assert!(refused.is_error && refused.first_text().contains("needs the real pointer"), "{}", refused.first_text());
    assert_eq!(child.launched.lock().unwrap().len(), 1, "must not relaunch already-mutated target");
}

// ---------- agent batches on isolated targets ----------

#[test]
fn only_plain_steps_of_an_isolated_target_run_in_an_agent_batch() {
    let iso = Kind::Session(Isolate::Child);
    let plain = steps::parse_steps(&json!([
        {"op":"click","id":1},
        {"op":"dblclick","x":5,"y":6},
        {"op":"hover","id":2},
        {"op":"drag","id":1,"to_id":3},
        {"op":"mouse_down","id":1},
        {"op":"mouse_up","x":1,"y":2},
        {"op":"type","id":2,"text":"a","key":"Enter"},
        {"op":"type","text":"a","key":"keys"},
        {"op":"key","key":"Tab Tab"},
        {"op":"scroll","id":3},
        {"op":"scroll","y":300},
        {"op":"click","id":1,"timeout_ms":100}
    ]))
    .unwrap();
    for s in &plain {
        assert!(batchable(iso, s, false) && batchable(Kind::Session(Isolate::Desktop), s, false), "{s:?}");
        assert!(!batchable(Kind::Window, s, false) && !batchable(Kind::Tab, s, false) && !batchable(Kind::User, s, false), "isolated targets only: {s:?}");
        assert!(!batchable(iso, s, true), "a recording looks up locators step by step: {s:?}");
    }
    let gated = steps::parse_steps(&json!([
        {"op":"click","id":1,"expect":"changed"},
        {"op":"click","name":"Next"},
        {"op":"drag","id":1,"to_name":"Bin"},
        {"op":"type","id":2,"text":"a","key":"clear"},
        {"op":"type","id":2,"text":"C:\\a.png","key":"paste_file"},
        {"op":"type","id":2,"key":"gen_password"},
        {"op":"key_down","key":"Shift"},
        {"op":"key_up","key":"Shift"},
        {"op":"select","id":4,"text":"Paris"},
        {"op":"navigate","text":"https://example.com"},
        {"op":"wait_for","text":"Done"},
        {"op":"assert","expect":"text:Done"},
        {"op":"read"},
        {"op":"clipboard","text":"x","key":"paste"}
    ]))
    .unwrap();
    for s in &gated {
        assert!(!batchable(iso, s, false), "{s:?}");
    }
}

/// A driver that shows how steps reach it, one by one or as an agent batch; its `fail_at`th
/// action fails with the error given.
struct Batches {
    inner: Arc<Fake>,
    calls: Mutex<Vec<String>>,
    performs: Mutex<usize>,
    fail_at: Option<(usize, &'static str)>,
}

impl Batches {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl Driver for Batches {
    fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
    fn launch(&self, app: &str, args: &str) -> Result<TargetInfo, String> { self.inner.launch(app, args) }
    fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
    fn snapshot(&self, h: &str, all: bool) -> Result<RawSnapshot, String> {
        self.calls.lock().unwrap().push("snapshot".into());
        self.inner.snapshot(h, all)
    }
    fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
    fn perform(&self, h: &str, a: &DAction) -> Result<(), String> {
        let n = {
            let mut p = self.performs.lock().unwrap();
            *p += 1;
            *p
        };
        self.calls.lock().unwrap().push("perform".into());
        if let Some((at, e)) = self.fail_at
            && at == n
        {
            return Err(e.into());
        }
        self.inner.perform(h, a)
    }
    fn perform_batch(&self, h: &str, items: &[BatchItem], snapshot: bool) -> BatchDone {
        self.calls.lock().unwrap().push(format!("batch of {} (look: {snapshot})", items.len()));
        run_batch_items(items, snapshot, |a, s| self.perform_and_settle(h, a, s), || self.inner.snapshot(h, false).ok())
    }
    fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
    fn settle(&self, _: &str, t: Duration) {
        self.calls.lock().unwrap().push(format!("settle {}", t.as_millis()));
    }
    fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
    fn alive(&self, h: &str) -> bool { self.inner.alive(h) }
}

fn batches(inner: Arc<Fake>, fail_at: Option<(usize, &'static str)>) -> Arc<Batches> {
    Arc::new(Batches { inner, calls: Mutex::new(Vec::new()), performs: Mutex::new(0), fail_at })
}

/// A target reached one way: its engine, session, target id and driver.
type OnePath = (Arc<Engine>, Arc<Session>, String, Arc<Batches>);

/// The same app as a window on the user's desktop (steps one by one) and as an isolated target
/// (steps in agent batches), each looked at once.
fn both_paths(fail_at: Option<(usize, &'static str)>) -> [OnePath; 2] {
    let win = batches(Fake::new(), fail_at);
    let e = Engine::with_foreground_blocker(Config::default(), Drivers { web: None, desktop: Some(win.clone()), isolate: None, user: None }, |_| None);
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    let s = Session::new(e.clone(), Arc::new(NoOut));
    assert!(e.call(&s, "observe", &json!({"target_id": id})).first_text().starts_with("w1 rev 1 \"Login\""));
    let iso = batches(Fake::isolated(Isolate::Desktop, "Login"), fail_at);
    let agent = iso.clone();
    let start: IsolateFactory = Box::new(move |_| Ok(agent.clone() as Arc<dyn Driver>));
    let drivers = Drivers { web: None, desktop: None, isolate: Some(Isolation { start, child_enabled: || false }), user: None };
    let ie = Engine::with_foreground_blocker(Config::default(), drivers, |_| None);
    let is = Session::new(ie.clone(), Arc::new(NoOut));
    let opened = target(&ie, &is, json!({"action": "isolate", "app": "fake.exe", "isolate": "desktop"}));
    assert!(opened.starts_with("s1 rev 1 \"Login\""), "{opened}");
    win.take();
    iso.take();
    [(e, s, id, win), (ie, is, "s1".into(), iso)]
}

fn act_on_both(fail_at: Option<(usize, &'static str)>, steps: Value) -> [(String, Vec<String>, Vec<DAction>); 2] {
    both_paths(fail_at).map(|(e, s, id, d)| {
        let out = e.call(&s, "act", &json!({"target_id": id, "rev": 1, "steps": steps.clone()}));
        (out.first_text().replace(&format!("{id} rev"), "T rev"), d.take(), d.inner.actions.lock().unwrap().clone())
    })
}

#[test]
fn steps_batched_on_an_isolated_target_do_what_they_do_one_by_one() {
    let steps = json!([{"op":"type","id":2,"text":"a@b.c"}, {"op":"click","id":3}, {"op":"hover","id":3}, {"op":"click","id":1}]);
    let [(one_text, one_calls, one_actions), (batch_text, batch_calls, batch_actions)] = act_on_both(None, steps);
    assert!(one_text.starts_with("done 4/4\nT rev 2 (since 1: +1 -1 ~2) title \"Welcome\""), "{one_text}");
    assert_eq!(batch_text, one_text);
    assert_eq!(batch_actions, one_actions);
    let acts = ["perform", "settle 1500", "perform", "settle 1500", "perform", "perform", "settle 1500"];
    assert_eq!(one_calls, [&["snapshot"], &acts[..], &["snapshot"]].concat(), "each step reaches the driver by itself, then one look");
    assert_eq!(
        batch_calls,
        [&["snapshot", "batch of 4 (look: true)"], &acts[..]].concat(),
        "one batch with the same actions and settles; its built-in look serves as the post-act snapshot"
    );
}

#[test]
fn a_batch_that_fails_midway_names_the_step_and_runs_none_after_it() {
    let steps = json!([{"op":"type","id":2,"text":"a@b.c"}, {"op":"click","id":3}, {"op":"click","id":1}]);
    let [(one_text, one_calls, one_actions), (batch_text, batch_calls, batch_actions)] = act_on_both(Some((2, "the app refused it")), steps);
    assert!(one_text.starts_with("step 2/3 click failed: the app refused it\nT rev 2 (since 1: +0 -0 ~1)"), "{one_text}");
    assert_eq!(batch_text, one_text);
    assert_eq!(one_actions.len(), 1, "only the type reached the app: {one_actions:?}");
    assert_eq!(batch_actions, one_actions);
    assert_eq!(one_calls, ["snapshot", "perform", "settle 1500", "perform", "snapshot"]);
    assert_eq!(batch_calls, ["snapshot", "batch of 3 (look: true)", "perform", "settle 1500", "perform", "snapshot"], "no third action");
}

#[test]
fn an_element_gone_in_a_batch_is_looked_for_again_as_one_by_one() {
    let steps = json!([{"op":"type","id":2,"text":"a@b.c"}, {"op":"click","id":3}, {"op":"click","id":1}]);
    let paths = both_paths(None);
    for (_, _, _, d) in &paths {
        *d.inner.vanish.lock().unwrap() = Some("rem");
    }
    let [(one_text, one_actions), (batch_text, batch_actions)] = paths.map(|(e, s, id, d)| {
        let out = e.call(&s, "act", &json!({"target_id": id, "rev": 1, "steps": steps.clone()}));
        (out.first_text().replace(&format!("{id} rev"), "T rev"), d.inner.actions.lock().unwrap().clone())
    });
    assert!(one_text.starts_with("done 3/3"), "{one_text}");
    assert_eq!(batch_text, one_text);
    assert_eq!(batch_actions, one_actions, "the failed click, the click after a fresh look, then the last click");
}

#[test]
fn a_hidden_desktop_batch_that_needs_real_input_promotes_the_target_as_one_by_one() {
    let desk = batches(Fake::isolated(Isolate::Desktop, "Desk"), Some((1, "hover needs the real pointer; use target isolate (child session)")));
    let child = Fake::isolated(Isolate::Child, "Child");
    let (d, c) = (desk.clone(), child.clone());
    let start: IsolateFactory = Box::new(move |mode| {
        Ok(match mode {
            Isolate::Desktop => d.clone() as Arc<dyn Driver>,
            Isolate::Child => c.clone(),
        })
    });
    let e = Engine::with_foreground_blocker(Config::default(), Drivers { web: None, desktop: None, isolate: Some(Isolation { start, child_enabled: || true }), user: None }, |_| None);
    let s = Session::new(e.clone(), Arc::new(NoOut));
    target(&e, &s, json!({"action": "launch", "app": "fx.exe"}));
    desk.take();
    let out = e.call(&s, "act", &json!({"target_id": "s1", "steps": [{"op": "hover", "id": 1}, {"op": "click", "id": 3}]}));
    assert!(!out.is_error, "{}", out.first_text());
    assert!(out.first_text().starts_with("done 2/2\nauto-promoted s1 to child session for real input\n"), "{}", out.first_text());
    assert_eq!(desk.take(), ["snapshot", "batch of 2 (look: true)", "perform"], "the batch stopped at the hover");
    assert!(matches!(child.actions.lock().unwrap().as_slice(), [DAction::Hover { .. }, DAction::Click { .. }]), "{:?}", child.actions.lock().unwrap());
}

#[test]
fn resize_spec_pixel_wait_clipboard_and_multitarget_skills_work() {
    assert_eq!(
        parse_resize_spec("390x844 mobile @3x").unwrap(),
        ResizeSpec::Size { width: 390, height: 844, dpr: 3.0, mobile: true }
    );
    assert_eq!(parse_resize_spec("reset").unwrap(), ResizeSpec::Reset);
    assert!(parse_resize_spec("50x50").is_err());

    struct PixelClipFake {
        inner: Arc<Fake>,
        frame_val: Mutex<u8>,
        clip: Mutex<String>,
        resized: Mutex<Vec<ResizeSpec>>,
    }
    impl Driver for PixelClipFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
        fn launch(&self, a: &str, args: &str) -> Result<TargetInfo, String> { self.inner.launch(a, args) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, all: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, all) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> {
            {
                let mut v = self.frame_val.lock().unwrap();
                *v = v.wrapping_add(1);
            }
            self.inner.perform(h, a)
        }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn capture(&self, _: &str) -> Result<Frame, String> {
            let v = *self.frame_val.lock().unwrap();
            Ok(Frame { width: 16, height: 16, bgra: vec![v; 16 * 16 * 4] })
        }
        fn clipboard_get(&self) -> Result<String, String> { Ok(self.clip.lock().unwrap().clone()) }
        fn clipboard_set(&self, t: &str) -> Result<(), String> { *self.clip.lock().unwrap() = t.to_string(); Ok(()) }
        fn resize(&self, _: &str, spec: &ResizeSpec) -> Result<(), String> {
            self.resized.lock().unwrap().push(spec.clone());
            Ok(())
        }
    }

    let dir = std::env::temp_dir().join(format!("cua-multi-skill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let drv = Arc::new(PixelClipFake {
        inner: Fake::new(),
        frame_val: Mutex::new(10),
        clip: Mutex::new(String::new()),
        resized: Mutex::new(Vec::new()),
    });
    let e = Engine::with_skills(
        Config::default(),
        Drivers { web: None, desktop: Some(drv.clone()), isolate: None, user: None },
        crate::skill::Skills::with_dir(dir.clone()),
    );
    let s = Session::new(e.clone(), Arc::new(NoOut));
    let id1 = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Win1".into(), app: "a.exe".into() });
    let id2 = e.register(TargetInfo { kind: Kind::Window, handle: "h2".into(), title: "Win2".into(), app: "b.exe".into() });

    // Resize works.
    let rs = target(&e, &s, json!({"action": "resize", "target_id": id1, "size": "800x600"}));
    assert!(rs.contains("800x600"), "{rs}");
    assert_eq!(drv.resized.lock().unwrap().len(), 1);

    // Pixel-diff expect passes when action changes frame pixels.
    let px = e.call(&s, "act", &json!({"target_id": id1, "steps": [{"op": "click", "name": "Remember", "expect": "pixel:0,0,8,8"}]}));
    assert!(!px.is_error, "{}", px.first_text());

    // Isolated clipboard write + read works.
    let cb = e.call(&s, "act", &json!({"target_id": id1, "steps": [{"op": "clipboard", "text": "secret42"}, {"op": "clipboard"}]}));
    assert!(!cb.is_error && cb.first_text().contains("secret42"), "{}", cb.first_text());

    // Multi-target skill with variable capture (`read` -> `{{val}}`) + `if_text` + `optional`.
    crate::skill::tool(&e, s.id, Some(&s), &json!({"action": "record"})).unwrap();
    assert!(!e.call(&s, "act", &json!({"target_id": id1, "steps": [{"op": "read", "text": "val"}]})).is_error);
    assert!(!e.call(&s, "act", &json!({"target_id": id2, "steps": [{"op": "type", "name": "Email", "text": "PLACEHOLDER"}]})).is_error);
    crate::skill::tool(&e, s.id, Some(&s), &json!({"action": "save", "name": "xfer"})).unwrap();
    // Edit saved skill to use captured {{val}} + an optional missing step + an unmet if_text guard.
    let mut f = e.skills.load("xfer").unwrap();
    assert_eq!(f.version, 2);
    assert!(f.targets.contains_key("t1"));
    f.steps[1].text = Some("{{val}}".into());
    f.steps.push(crate::skill::SkillStep {
        op: "click".into(),
        at: Some("aid=nonexistent".into()),
        optional: true,
        ..Default::default()
    });
    f.steps.push(crate::skill::SkillStep {
        op: "click".into(),
        at: Some("aid=nonexistent".into()),
        if_text: Some("NEVER_PRESENT".into()),
        ..Default::default()
    });
    e.skills.save(&f).unwrap();
    let ran = crate::skill::tool(
        &e,
        s.id,
        Some(&s),
        &json!({"action": "run", "name": "xfer", "target_id": id1, "params": format!("{{\"target_t1\":\"{id2}\"}}")}),
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!ran.is_error, "{}", ran.first_text());
    assert!(ran.first_text().contains("2/4 steps ok (2 skipped)"), "{}", ran.first_text());
    let typed = drv.inner.find("email").unwrap().value.unwrap();
    assert!(typed.contains("Next"), "captured read text should flow into target t1: {typed}");
}

#[test]
fn password_and_captcha_grants_are_per_site_time_limited_and_per_session() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct AuthFake {
        host: Mutex<String>,
        inner: Arc<Fake>,
    }
    impl Driver for AuthFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, all: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, all) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.inner.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some(self.host.lock().unwrap().clone()) }
        fn input_kind(&self, _: &str, key: Option<&str>) -> InputKind {
            if key == Some("pw") { InputKind::Password } else { InputKind::Normal }
        }
        fn is_captcha_target(&self, _: &str, at: &Pointer) -> bool { matches!(at, Pointer::Key(k) if k == "cap") }
    }
    struct AutoConfirm {
        accept: bool,
        prompts: Mutex<Vec<String>>,
        count: AtomicUsize,
        session: Mutex<Option<Arc<Session>>>,
    }
    impl crate::session::Outbox for AutoConfirm {
        fn send(&self, msg: Value) {
            if msg.get("method").and_then(Value::as_str) == Some("elicitation/create") {
                self.count.fetch_add(1, Ordering::SeqCst);
                let m = msg["params"]["message"].as_str().unwrap_or("").to_string();
                self.prompts.lock().unwrap().push(m);
                let id = msg["id"].clone();
                let action = if self.accept { "accept" } else { "decline" };
                if let Some(s) = self.session.lock().unwrap().as_ref().cloned() {
                    let reply = json!({"jsonrpc": "2.0", "id": id, "result": {"action": action, "content": {"confirm": self.accept}}});
                    std::thread::spawn(move || s.handle_text(&reply.to_string()));
                }
            }
        }
    }

    let inner = Fake::new();
    *inner.els.lock().unwrap() = vec![
        FakeEl { key: "pw", role: Role::Input, name: "Password".into(), value: Some(String::new()), checked: false },
        FakeEl { key: "cap", role: Role::Button, name: "I'm not a robot".into(), value: None, checked: false },
    ];
    let drv = Arc::new(AuthFake { host: Mutex::new("alpha.example".into()), inner });
    let d2 = drv.clone();
    let cfg = Config { auth_grant_secs: 600, ..Default::default() };
    let e = Engine::new(cfg, Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None });
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Login".into(), app: "https://alpha.example".into() });

    let out = Arc::new(AutoConfirm { accept: true, prompts: Mutex::new(Vec::new()), count: AtomicUsize::new(0), session: Mutex::new(None) });
    let s1 = Session::new(e.clone(), out.clone());
    *out.session.lock().unwrap() = Some(s1.clone());
    s1.handle_text(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"elicitation":{}}}}"#);

    // First password entry on alpha.example prompts once and succeeds.
    let r1 = e.call(&s1, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "text": "s3cr3t"}]}));
    assert!(!r1.is_error, "{}", r1.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 1);

    // Second password entry on the SAME host within TTL reuses the grant (no new prompt).
    let r2 = e.call(&s1, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "text": "s3cr3t2"}]}));
    assert!(!r2.is_error, "{}", r2.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 1);

    // CAPTCHA on the SAME host requires its own separate confirmation.
    let r3 = e.call(&s1, "act", &json!({"target_id": id, "steps": [{"op": "click", "name": "I'm not a robot"}]}));
    assert!(!r3.is_error, "{}", r3.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 2);

    // Different site (beta.example) requires a separate per-site password confirmation.
    *drv.host.lock().unwrap() = "beta.example".into();
    let r4 = e.call(&s1, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "text": "other"}]}));
    assert!(!r4.is_error, "{}", r4.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 3);

    // Closing session revokes all grants; another session without elicitation fails closed.
    e.session_closed(s1.id);
    let s_no_elicit = Session::new(e.clone(), Arc::new(NoOut));
    let blocked = e.call(&s_no_elicit, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "text": "nope"}]}));
    assert!(blocked.is_error && blocked.first_text().contains("blocked"), "{}", blocked.first_text());

    // Loopback (127.0.0.1) stays exempt for local dev/test benches.
    *drv.host.lock().unwrap() = "127.0.0.1".into();
    let local_ok = e.call(&s_no_elicit, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "text": "devpass"}]}));
    assert!(!local_ok.is_error, "{}", local_ok.first_text());
}

#[test]
fn auth_allowlist_and_password_generator_work_per_host_without_elicitation() {
    struct HostFake {
        host: Mutex<String>,
        inner: Arc<Fake>,
    }
    impl Driver for HostFake {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(None) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> {
            let mut s = self.inner.snapshot(h, a)?;
            for el in &mut s.elements {
                if (el.key == "pw" || el.key == "pw2") && el.value.as_deref().is_some_and(|v| !v.is_empty()) {
                    el.value = Some("•••".into());
                }
            }
            Ok(s)
        }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.inner.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn capture(&self, h: &str) -> Result<Frame, String> { self.inner.capture(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some(self.host.lock().unwrap().clone()) }
        fn input_kind(&self, _: &str, k: Option<&str>) -> InputKind {
            if matches!(k, Some("pw" | "pw2")) { InputKind::Password } else { InputKind::Normal }
        }
    }

    let dir = std::env::temp_dir().join(format!("cua-engine-pw-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let inner = Fake::new();
    *inner.els.lock().unwrap() = vec![
        FakeEl { key: "pw", role: Role::Input, name: "Password".into(), value: Some(String::new()), checked: false },
        FakeEl { key: "pw2", role: Role::Input, name: "Confirm password".into(), value: Some(String::new()), checked: false },
    ];
    let drv = Arc::new(HostFake { host: Mutex::new("arena.ai".into()), inner: inner.clone() });
    let d2 = drv.clone();
    let e = Engine::with_data_dir(
        Config::default(),
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
        dir.clone(),
        true,
    );
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Set password".into(), app: "https://arena.ai/auth".into() });
    let s_no_elicit = Session::new(e.clone(), Arc::new(NoOut));

    // Blocked before user allows arena.ai.
    let blocked = e.call(&s_no_elicit, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "key": "gen_password"}]}));
    assert!(blocked.is_error && blocked.first_text().contains("cua-mcp auth allow arena.ai"), "{}", blocked.first_text());

    // User adds arena.ai to config.json -> hot-reloaded without restarting Engine!
    crate::config::update_auth_allowlist(&dir, "arena.ai", true).unwrap();
    let ok = e.call(
        &s_no_elicit,
        "act",
        &json!({"target_id": id, "steps": [
            {"op": "type", "name": "Password", "text": "me@example.com", "key": "gen_password"},
            {"op": "type", "name": "Confirm password", "key": "saved_password"}
        ]}),
    );
    assert!(!ok.is_error, "{}", ok.first_text());
    let out_txt = ok.first_text();
    assert!(out_txt.contains("passwords.json"), "{out_txt}");

    // Both password fields received the exact same generated password, and it was saved on disk.
    let saved = crate::passwords::load_saved(&dir, "arena.ai").unwrap();
    assert!(!out_txt.contains(&saved), "tool output should not echo raw password");
    let typed: Vec<String> = inner
        .actions
        .lock()
        .unwrap()
        .iter()
        .filter_map(|a| match a {
            DAction::Type { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(typed, vec![saved.clone(), saved]);

    // Unlisted lookalike domain stays blocked!
    *drv.host.lock().unwrap() = "evilarena.ai".into();
    let lookalike = e.call(&s_no_elicit, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "text": "abc"}]}));
    assert!(lookalike.is_error, "evilarena.ai must stay blocked");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn captcha_grant_lasts_whole_session_across_sites_and_revokes_on_close() {
    struct CapFake {
        host: Mutex<String>,
        inner: Arc<Fake>,
    }
    impl Driver for CapFake {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(None) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, a) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.inner.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn capture(&self, h: &str) -> Result<Frame, String> { self.inner.capture(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some(self.host.lock().unwrap().clone()) }
        fn input_kind(&self, _: &str, k: Option<&str>) -> InputKind {
            if k == Some("pw") { InputKind::Password } else { InputKind::Normal }
        }
        fn is_captcha_target(&self, _: &str, at: &Pointer) -> bool { matches!(at, Pointer::Key(k) if k == "cap") }
    }

    let inner = Fake::new();
    *inner.els.lock().unwrap() = vec![
        FakeEl { key: "pw", role: Role::Input, name: "Password".into(), value: Some(String::new()), checked: false },
        FakeEl { key: "cap", role: Role::Button, name: "Verify human".into(), value: None, checked: false },
    ];
    let drv = Arc::new(CapFake { host: Mutex::new("alpha.example".into()), inner });
    let d2 = drv.clone();
    let e = Engine::new(
        Config::default(),
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
    );
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Check".into(), app: "https://alpha.example".into() });
    let s1 = Session::new(e.clone(), Arc::new(NoOut));
    let s2 = Session::new(e.clone(), Arc::new(NoOut));

    // Blocked initially with clear CLI hint.
    let blocked = e.call(&s1, "act", &json!({"target_id": id, "steps": [{"op": "click", "name": "Verify human"}]}));
    assert!(blocked.is_error && blocked.first_text().contains(&format!("cua-mcp captcha allow {}", s1.id)), "{}", blocked.first_text());

    // Grant CAPTCHA for s1's entire lifetime via `target action="allow_captcha"` (after user approval in chat).
    let grant_out = e.call(&s1, "target", &json!({"action": "allow_captcha"}));
    assert!(!grant_out.is_error && grant_out.first_text().contains("allowed for the lifetime"), "{}", grant_out.first_text());

    // Works on alpha.example AND beta.example for s1 without re-prompting.
    let ok1 = e.call(&s1, "act", &json!({"target_id": id, "steps": [{"op": "click", "name": "Verify human"}]}));
    assert!(!ok1.is_error, "{}", ok1.first_text());
    *drv.host.lock().unwrap() = "beta.example".into();
    let ok2 = e.call(&s1, "act", &json!({"target_id": id, "steps": [{"op": "click", "name": "Verify human"}]}));
    assert!(!ok2.is_error, "{}", ok2.first_text());

    // Password mechanics remain untouched and still blocked on beta.example.
    let pw_blocked = e.call(&s1, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "text": "x"}]}));
    assert!(pw_blocked.is_error, "CAPTCHA grant must not unlock passwords");

    // Another live session s2 does NOT inherit s1's CAPTCHA grant.
    let s2_blocked = e.call(&s2, "act", &json!({"target_id": id, "steps": [{"op": "click", "name": "Verify human"}]}));
    assert!(s2_blocked.is_error, "CAPTCHA grant must be strictly per-session");

    // Closing s1 revokes its CAPTCHA grant automatically.
    e.session_closed(s1.id);
    let after_close = e.call(&s1, "act", &json!({"target_id": id, "steps": [{"op": "click", "name": "Verify human"}]}));
    assert!(after_close.is_error, "CAPTCHA grant must be revoked when session closes");
}

#[test]
fn held_keys_auto_release_on_batch_exit_and_error() {
    let f = Fake::new();
    let (e, id) = engine_with(f.clone());
    e.tool_observe(1, &json!({"target_id": id})).unwrap();

    // Case 1: batch finishes with key still held -> Engine releases it automatically.
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "key_down", "key": "Shift"}]}));
    assert!(!out.unwrap().is_error);
    let acts = f.actions.lock().unwrap().clone();
    assert!(matches!(acts.first(), Some(DAction::KeyDown { chord }) if chord.key == "Shift"));
    assert!(matches!(acts.last(), Some(DAction::KeyUp { chord }) if chord.key == "Shift"));

    // Case 2: step after key_down fails -> Engine still releases held keys in reverse order.
    f.actions.lock().unwrap().clear();
    let out = e.tool_act(
        1,
        &json!({"target_id": id, "steps": [
            {"op": "key_down", "key": "ControlLeft"},
            {"op": "key_down", "key": "w"},
            {"op": "click", "id": 9999}
        ]}),
    );
    assert!(out.unwrap().is_error);
    let acts = f.actions.lock().unwrap().clone();
    assert_eq!(acts.len(), 4, "{acts:?}");
    assert!(matches!(&acts[2], DAction::KeyUp { chord } if chord.key == "w"));
    assert!(matches!(&acts[3], DAction::KeyUp { chord } if chord.key == "ControlLeft"));
}

#[test]
fn key_sequences_type_options_and_paste_file_fail_closed() {
    let f = Fake::new();
    let d2 = f.clone();
    let e = Engine::new(
        Config::default(),
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
    );
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Login".into(), app: "https://example.com".into() });
    e.tool_observe(1, &json!({"target_id": id})).unwrap();

    // Sequence + repeat expands into ordered DAction::Key dispatches.
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "key", "key": "Ctrl+a Backspace*3"}]}));
    assert!(!out.unwrap().is_error);
    let acts = f.actions.lock().unwrap().clone();
    assert_eq!(acts.len(), 4, "{acts:?}");
    assert!(matches!(&acts[0], DAction::Key { chord } if chord.mods.ctrl && chord.key == "a"));
    assert!(acts[1..].iter().all(|a| matches!(a, DAction::Key { chord } if chord.key == "Backspace")));

    // Type with clear+keys+Enter dispatches click, Ctrl+a, Backspace, Type(keystrokes=true), Enter.
    f.actions.lock().unwrap().clear();
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "type", "id": 2, "text": "hello", "key": "clear+keys+Enter"}]}));
    assert!(!out.unwrap().is_error);
    let acts = f.actions.lock().unwrap().clone();
    assert!(acts.iter().any(|a| matches!(a, DAction::Type { keystrokes: true, text, .. } if text == "hello")));
    assert!(matches!(acts.last(), Some(DAction::Key { chord }) if chord.key == "Enter"));

    // paste_file fails closed without an active elicitation session.
    let tmp = std::env::temp_dir().join("cua_test_paste_failclosed.txt");
    std::fs::write(&tmp, "hi").unwrap();
    let blocked = e.tool_act(
        1,
        &json!({"target_id": id, "steps": [{"op": "type", "id": 2, "text": tmp.to_string_lossy(), "key": "paste_file"}]}),
    );
    let _ = std::fs::remove_file(&tmp);
    assert!(blocked.unwrap().is_error);
}

#[test]
fn user_tab_pool_reuses_read_tabs_trims_on_session_close_and_reaps_idle_without_touching_user_tabs() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct UserTabFake {
        next: AtomicUsize,
        tabs: Mutex<HashMap<String, String>>,
        groups: Mutex<HashMap<String, String>>,
        opened: AtomicUsize,
        navigated: AtomicUsize,
        closed: Mutex<Vec<String>>,
    }
    impl UserTabFake {
        fn new() -> Arc<Self> {
            let mut tabs = HashMap::new();
            tabs.insert("user-own-tab".into(), "https://mail.google.com/".into());
            Arc::new(Self {
                next: AtomicUsize::new(1),
                tabs: Mutex::new(tabs),
                groups: Mutex::new(HashMap::new()),
                opened: AtomicUsize::new(0),
                navigated: AtomicUsize::new(0),
                closed: Mutex::new(Vec::new()),
            })
        }
    }
    impl Driver for UserTabFake {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> {
            Ok(self
                .tabs
                .lock()
                .unwrap()
                .iter()
                .map(|(h, u)| TargetInfo { kind: Kind::User, handle: h.clone(), title: u.clone(), app: u.clone() })
                .collect())
        }
        fn open_url(&self, url: &str) -> Result<TargetInfo, String> {
            self.open_url_in_group(url, None)
        }
        fn open_url_in_group(&self, url: &str, group: Option<&str>) -> Result<TargetInfo, String> {
            let n = self.next.fetch_add(1, Ordering::SeqCst);
            self.opened.fetch_add(1, Ordering::SeqCst);
            let h = format!("agent-{n}");
            self.tabs.lock().unwrap().insert(h.clone(), url.to_string());
            if let Some(g) = group {
                self.groups.lock().unwrap().insert(h.clone(), g.to_string());
            }
            Ok(TargetInfo { kind: Kind::User, handle: h, title: url.to_string(), app: url.to_string() })
        }
        fn assign_tab_group(&self, handle: &str, group: &str, move_tab: bool) {
            if move_tab {
                self.groups.lock().unwrap().insert(handle.to_string(), group.to_string());
            }
        }
        fn close(&self, h: &str) -> Result<(), String> {
            self.tabs.lock().unwrap().remove(h);
            self.closed.lock().unwrap().push(h.to_string());
            Ok(())
        }
        fn alive(&self, h: &str) -> bool {
            self.tabs.lock().unwrap().contains_key(h)
        }
        fn snapshot(&self, h: &str, _: bool) -> Result<RawSnapshot, String> {
            let u = self.tabs.lock().unwrap().get(h).cloned().ok_or("gone")?;
            Ok(RawSnapshot { title: u.clone(), location: u, elements: Vec::new(), offscreen: 0, scale: 1.0 })
        }
        fn text(&self, h: &str) -> Result<String, String> {
            Ok(self.tabs.lock().unwrap().get(h).cloned().unwrap_or_default())
        }
        fn perform(&self, h: &str, action: &DAction) -> Result<(), String> {
            if let DAction::Navigate { url } = action {
                self.navigated.fetch_add(1, Ordering::SeqCst);
                self.tabs.lock().unwrap().insert(h.to_string(), url.clone());
            }
            Ok(())
        }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> {
            Ok(true)
        }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> {
            Ok("fp".into())
        }
    }

    let drv = UserTabFake::new();
    let d2 = drv.clone();
    let cfg = Config { user_tab_pool: 2, user_tab_ttl_secs: 60, ..Default::default() };
    let e = Engine::new(
        cfg,
        Drivers { web: None, desktop: None, isolate: None, user: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))) },
    );
    let s1 = Session::new(e.clone(), Arc::new(NoOut));

    // Discover user's own tab first (must never be reused or closed).
    let list_out = e.call(&s1, "target", &json!({"action": "user"}));
    assert!(!list_out.is_error);

    // 1. Sequential `open_url browser=user read=true` (5 URLs) opens only 1 tab and reuses it 4 times.
    for i in 1..=5 {
        let out = e.call(&s1, "target", &json!({"action": "open_url", "browser": "user", "url": format!("https://x.com/p/{i}"), "read": true}));
        assert!(!out.is_error, "{}", out.first_text());
    }
    assert_eq!(drv.opened.load(Ordering::SeqCst), 1, "must reuse 1 tab across sequential read=true calls");
    assert_eq!(drv.navigated.load(Ordering::SeqCst), 4);
    assert!(drv.tabs.lock().unwrap().contains_key("user-own-tab"));

    // 2. Parallel batch of 5 `read=true` URLs trims idle pool down to `user_tab_pool` (2) right after batch.
    let batch = e.call(
        &s1,
        "target",
        &json!({
            "action": "open_url",
            "browser": "user",
            "read": true,
            "urls": ["https://x.com/b/1", "https://x.com/b/2", "https://x.com/b/3", "https://x.com/b/4", "https://x.com/b/5"]
        }),
    );
    assert!(!batch.is_error, "{}", batch.first_text());
    let agent_tabs_after_batch = drv.tabs.lock().unwrap().keys().filter(|k| k.starts_with("agent-")).count();
    assert!(agent_tabs_after_batch <= 2, "pool must trim to <= 2, got {agent_tabs_after_batch}");

    // 3. Interactive (non-read) tabs in same session stay distinct (3 open), and session_closed
    // closes all agent-opened tabs of that session (never touching user-own-tab or another live session).
    let s2 = Session::new(e.clone(), Arc::new(NoOut));
    e.session_opened(s2.id, "claude-code".into());
    let s2_open = e.call(
        &s2,
        "target",
        &json!({"action": "open_url", "browser": "user", "url": "https://web.telegram.org/k/", "group": "Telegram audit"}),
    );
    assert!(!s2_open.is_error, "{}", s2_open.first_text());
    assert!(
        drv.groups.lock().unwrap().values().any(|g| g == "Telegram audit"),
        "explicit group must be applied: {:?}",
        drv.groups.lock().unwrap()
    );

    let mut ids = Vec::new();
    for i in 1..=3 {
        let out = e.call(&s1, "target", &json!({"action": "open_url", "browser": "user", "url": format!("https://site{i}.example/")}));
        assert!(!out.is_error, "{}", out.first_text());
        ids.push(out.first_text().split_whitespace().next().unwrap().to_string());
    }
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 3, "active non-read tabs must stay distinct: {ids:?}");
    e.session_closed(s1.id);
    let agent_tabs_after_s1_close = drv.tabs.lock().unwrap().keys().filter(|k| k.starts_with("agent-")).count();
    assert_eq!(agent_tabs_after_s1_close, 1, "closing s1 must close all s1 tabs while keeping live s2 tab");
    assert!(drv.tabs.lock().unwrap().contains_key("user-own-tab"), "user's own tab must never be closed");

    // 4. Live session idle TTL reaper closes expired reusable tabs while keeping active leased
    // interactive tabs (and user-own-tab) intact.
    let s2_read = e.call(
        &s2,
        "target",
        &json!({"action": "open_url", "browser": "user", "url": "https://docs.rs/tokio", "read": true}),
    );
    assert!(!s2_read.is_error);
    assert_eq!(drv.tabs.lock().unwrap().keys().filter(|k| k.starts_with("agent-")).count(), 2);
    {
        let mut reg = e.reg.lock().unwrap();
        let old = Instant::now() - Duration::from_secs(120);
        for v in reg.last_used.values_mut() {
            *v = old;
        }
    }
    e.reap_idle_user_tabs();
    assert_eq!(
        drv.tabs.lock().unwrap().keys().filter(|k| k.starts_with("agent-")).count(),
        1,
        "reaper must close expired reusable tab while keeping active leased tab"
    );
    assert!(drv.tabs.lock().unwrap().contains_key("user-own-tab"), "user's own tab must never be closed");

    // 5. Closing s2 closes its remaining active tab as well, leaving zero stray tabs/groups.
    e.session_closed(s2.id);
    assert_eq!(drv.tabs.lock().unwrap().keys().filter(|k| k.starts_with("agent-")).count(), 0);
    assert!(drv.tabs.lock().unwrap().contains_key("user-own-tab"), "user's own tab must never be closed");
}

#[test]
fn user_tab_groups_use_explicit_task_names_and_clean_fallbacks_never_cua() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct GroupFake {
        next: AtomicUsize,
        tabs: Mutex<HashMap<String, String>>,
        groups: Mutex<HashMap<String, String>>,
        tagged: Mutex<Vec<(String, String, bool)>>,
    }
    impl GroupFake {
        fn new() -> Arc<Self> {
            let mut tabs = HashMap::new();
            tabs.insert("user-tab".into(), "https://web.telegram.org/k/".into());
            Arc::new(Self {
                next: AtomicUsize::new(1),
                tabs: Mutex::new(tabs),
                groups: Mutex::new(HashMap::new()),
                tagged: Mutex::new(Vec::new()),
            })
        }
    }
    impl Driver for GroupFake {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> {
            Ok(self
                .tabs
                .lock()
                .unwrap()
                .iter()
                .map(|(h, u)| TargetInfo { kind: Kind::User, handle: h.clone(), title: u.clone(), app: u.clone() })
                .collect())
        }
        fn open_url_in_group(&self, url: &str, group: Option<&str>) -> Result<TargetInfo, String> {
            let n = self.next.fetch_add(1, Ordering::SeqCst);
            let h = format!("tab-{n}");
            self.tabs.lock().unwrap().insert(h.clone(), url.to_string());
            if let Some(g) = group {
                self.groups.lock().unwrap().insert(h.clone(), g.to_string());
            }
            Ok(TargetInfo { kind: Kind::User, handle: h, title: url.to_string(), app: url.to_string() })
        }
        fn assign_tab_group(&self, handle: &str, group: &str, move_tab: bool) {
            self.tagged.lock().unwrap().push((handle.to_string(), group.to_string(), move_tab));
            if move_tab {
                self.groups.lock().unwrap().insert(handle.to_string(), group.to_string());
            }
        }
        fn close(&self, h: &str) -> Result<(), String> {
            self.tabs.lock().unwrap().remove(h);
            Ok(())
        }
        fn alive(&self, h: &str) -> bool {
            self.tabs.lock().unwrap().contains_key(h)
        }
        fn snapshot(&self, h: &str, _: bool) -> Result<RawSnapshot, String> {
            let u = self.tabs.lock().unwrap().get(h).cloned().ok_or("gone")?;
            Ok(RawSnapshot { title: u.clone(), location: u, elements: Vec::new(), offscreen: 0, scale: 1.0 })
        }
        fn text(&self, h: &str) -> Result<String, String> {
            Ok(self.tabs.lock().unwrap().get(h).cloned().unwrap_or_default())
        }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> {
            Ok(())
        }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> {
            Ok(true)
        }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> {
            Ok("fp".into())
        }
    }

    let drv = GroupFake::new();
    let d2 = drv.clone();
    let e = Engine::new(
        Config::default(),
        Drivers { web: None, desktop: None, isolate: None, user: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))) },
    );

    // 1. Explicit group name is kept verbatim and inherited by subsequent open_url calls in the session.
    let s1 = Session::new(e.clone(), Arc::new(NoOut));
    e.session_opened(s1.id, "antigravity-client".into());
    let o1 = e.call(
        &s1,
        "target",
        &json!({"action": "open_url", "browser": "user", "url": "https://github.com/a", "group": "  Поиск\nSSD  "}),
    );
    assert!(!o1.is_error, "{}", o1.first_text());
    let o2 = e.call(
        &s1,
        "target",
        &json!({"action": "open_url", "browser": "user", "url": "https://ozon.ru/b"}),
    );
    assert!(!o2.is_error, "{}", o2.first_text());
    assert_eq!(drv.groups.lock().unwrap().get("tab-1").map(String::as_str), Some("Поиск SSD"));
    assert_eq!(drv.groups.lock().unwrap().get("tab-2").map(String::as_str), Some("Поиск SSD"));

    // 2. Switching to another explicit group keeps previous explicit tabs intact and moves new tabs to the new group.
    let o3 = e.call(
        &s1,
        "target",
        &json!({"action": "open_url", "browser": "user", "url": "https://docs.rs/c", "group": "Docs"}),
    );
    assert!(!o3.is_error);
    assert_eq!(drv.groups.lock().unwrap().get("tab-1").map(String::as_str), Some("Поиск SSD"));
    assert_eq!(drv.groups.lock().unwrap().get("tab-3").map(String::as_str), Some("Docs"));

    // 3. `target user` with explicit `group` renames all agent-opened tabs of the session.
    let ren = e.call(&s1, "target", &json!({"action": "user", "group": "Ресерч"}));
    assert!(!ren.is_error);
    assert_eq!(drv.groups.lock().unwrap().get("tab-1").map(String::as_str), Some("Ресерч"));
    assert_eq!(drv.groups.lock().unwrap().get("tab-2").map(String::as_str), Some("Ресерч"));
    assert_eq!(drv.groups.lock().unwrap().get("tab-3").map(String::as_str), Some("Ресерч"));
    assert!(!drv.groups.lock().unwrap().contains_key("user-tab"), "user's own tab must never be moved");

    // 4. Fallback without explicit `group` uses humanized client + clean host (never `cua`),
    // disambiguates concurrent live sessions, and upgrades/moves auto tabs once explicit group is supplied.
    let s2 = Session::new(e.clone(), Arc::new(NoOut));
    e.session_opened(s2.id, "claude-code".into());
    let s3 = Session::new(e.clone(), Arc::new(NoOut));
    e.session_opened(s3.id, "claude-code".into());

    assert!(!e.call(&s2, "target", &json!({"action": "open_url", "browser": "user", "url": "https://web.telegram.org/k/"})).is_error);
    assert!(!e.call(&s3, "target", &json!({"action": "open_url", "browser": "user", "url": "https://www.telegram.org/"})).is_error);
    assert_eq!(drv.groups.lock().unwrap().get("tab-4").map(String::as_str), Some("Claude · telegram.org"));
    assert_eq!(drv.groups.lock().unwrap().get("tab-5").map(String::as_str), Some("Claude · telegram.org (2)"));

    // Upgrading s2 from auto group to an explicit name moves s2's auto tab into the new explicit group.
    assert!(!e.call(&s2, "target", &json!({"action": "open_url", "browser": "user", "url": "https://t.me/x", "group": "Чаты TG"})).is_error);
    assert_eq!(drv.groups.lock().unwrap().get("tab-4").map(String::as_str), Some("Чаты TG"));
    assert_eq!(drv.groups.lock().unwrap().get("tab-6").map(String::as_str), Some("Чаты TG"));
    assert_eq!(drv.groups.lock().unwrap().get("tab-5").map(String::as_str), Some("Claude · telegram.org (2)"));

    // 5. `act` on user's own tab tags it with `move=false` using session's clean group (never `cua`).
    let uid = e.register(TargetInfo {
        kind: Kind::User,
        handle: "user-tab".into(),
        title: "Telegram Web".into(),
        app: "https://web.telegram.org/k/".into(),
    });
    let act_out = e.call(&s2, "act", &json!({"target_id": uid, "steps": [{"op": "read"}]}));
    assert!(!act_out.is_error, "{}", act_out.first_text());
    assert!(
        drv.tagged.lock().unwrap().iter().any(|(h, g, m)| h == "user-tab" && g == "Чаты TG" && !m),
        "user tab must be tagged with move=false: {:?}",
        drv.tagged.lock().unwrap()
    );
    assert!(
        drv.groups.lock().unwrap().values().all(|g| !g.eq_ignore_ascii_case("cua") && !g.to_ascii_lowercase().starts_with("cua ")),
        "no tab group may ever be named cua: {:?}",
        drv.groups.lock().unwrap()
    );

    e.session_closed(s1.id);
    e.session_closed(s2.id);
    e.session_closed(s3.id);
    assert_eq!(drv.tabs.lock().unwrap().len(), 1);
    assert!(drv.tabs.lock().unwrap().contains_key("user-tab"));
}

#[test]
fn active_element_password_type_without_into_is_gated() {
    struct ActivePwFake {
        inner: Arc<Fake>,
    }
    impl Driver for ActivePwFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, all: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, all) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.inner.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some("bank.example".into()) }
        fn input_kind(&self, _: &str, key: Option<&str>) -> InputKind {
            if key.is_none() { InputKind::Password } else { InputKind::Normal }
        }
    }
    let drv = Arc::new(ActivePwFake { inner: Fake::new() });
    let d2 = drv.clone();
    let e = Engine::new(
        Config::default(),
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
    );
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Bank".into(), app: "https://bank.example".into() });
    let s = Session::new(e.clone(), Arc::new(NoOut));
    // Typing with `into: None` (activeElement) into a focused password field must fail closed without a grant.
    let res = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "type", "text": "hunter2"}]}));
    assert!(res.is_error && res.first_text().contains("entering a password"), "{}", res.first_text());
}

#[test]
fn net_fetch_blocks_cross_origin_redirect_and_grants_per_method() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct NetFake {
        inner: Arc<Fake>,
        redirect_to: Mutex<Option<String>>,
    }
    impl Driver for NetFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, all: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, all) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.inner.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some("api.example".into()) }
        fn net_fetch(&self, _: &str, url: &str, method: &str, _: &str, _: &str) -> Result<(String, String), String> {
            let final_url = self.redirect_to.lock().unwrap().clone().unwrap_or_else(|| url.to_string());
            Ok((final_url, format!("{method} ok")))
        }
    }
    struct AutoYes {
        count: AtomicUsize,
        sess: Mutex<Option<Arc<Session>>>,
    }
    impl crate::session::Outbox for AutoYes {
        fn send(&self, msg: Value) {
            if msg.get("method").and_then(Value::as_str) == Some("elicitation/create") {
                self.count.fetch_add(1, Ordering::SeqCst);
                let id = msg["id"].clone();
                if let Some(s) = self.sess.lock().unwrap().as_ref().cloned() {
                    let rep = json!({"jsonrpc": "2.0", "id": id, "result": {"action": "accept", "content": {"confirm": true}}});
                    std::thread::spawn(move || s.handle_text(&rep.to_string()));
                }
            }
        }
    }

    let drv = Arc::new(NetFake { inner: Fake::new(), redirect_to: Mutex::new(None) });
    let d2 = drv.clone();
    let e = Engine::new(
        Config { auth_grant_secs: 600, ..Default::default() },
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
    );
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "API".into(), app: "https://api.example".into() });
    let out = Arc::new(AutoYes { count: AtomicUsize::new(0), sess: Mutex::new(None) });
    let s = Session::new(e.clone(), out.clone());
    *out.sess.lock().unwrap() = Some(s.clone());
    s.handle_text(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"elicitation":{}}}}"#);

    // HEAD is read-only -> zero elicitation prompts.
    let head = e.call(&s, "net", &json!({"target_id": id, "action": "fetch", "url": "https://api.example/ping", "method": "HEAD"}));
    assert!(!head.is_error, "{}", head.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 0);

    // First POST prompts once; second POST to same host reuses grant; DELETE must prompt separately.
    let p1 = e.call(&s, "net", &json!({"target_id": id, "action": "fetch", "url": "https://api.example/a", "method": "POST"}));
    assert!(!p1.is_error, "{}", p1.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 1);
    let p2 = e.call(&s, "net", &json!({"target_id": id, "action": "fetch", "url": "https://api.example/b", "method": "POST"}));
    assert!(!p2.is_error, "{}", p2.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 1);
    let del = e.call(&s, "net", &json!({"target_id": id, "action": "fetch", "url": "https://api.example/a", "method": "DELETE"}));
    assert!(!del.is_error, "{}", del.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 2, "POST grant must never unlock DELETE");

    // Redirect to a disallowed host must be rejected before returning the response body.
    *drv.redirect_to.lock().unwrap() = Some("https://evil.example/steal".into());
    let redir = e.call(&s, "net", &json!({"target_id": id, "action": "fetch", "url": "https://api.example/redir"}));
    assert!(redir.is_error && redir.first_text().contains("redirected to disallowed host"), "{}", redir.first_text());
}

#[test]
fn upload_grant_is_scoped_to_parent_dir_and_blocks_protected_dirs() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct UpFake {
        inner: Arc<Fake>,
    }
    impl Driver for UpFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, all: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, all) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.inner.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some("upload.example".into()) }
        fn input_kind(&self, _: &str, key: Option<&str>) -> InputKind {
            if key == Some("f") { InputKind::File } else { InputKind::Normal }
        }
    }
    struct AutoYes {
        count: AtomicUsize,
        sess: Mutex<Option<Arc<Session>>>,
    }
    impl crate::session::Outbox for AutoYes {
        fn send(&self, msg: Value) {
            if msg.get("method").and_then(Value::as_str) == Some("elicitation/create") {
                self.count.fetch_add(1, Ordering::SeqCst);
                let id = msg["id"].clone();
                if let Some(s) = self.sess.lock().unwrap().as_ref().cloned() {
                    let rep = json!({"jsonrpc": "2.0", "id": id, "result": {"action": "accept", "content": {"confirm": true}}});
                    std::thread::spawn(move || s.handle_text(&rep.to_string()));
                }
            }
        }
    }

    let root = std::env::temp_dir().join(format!("cua-upload-scope-{}", std::process::id()));
    let dir_a = root.join("dir_a");
    let dir_b = root.join("dir_b");
    let ssh_dir = root.join(".ssh");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::create_dir_all(&ssh_dir).unwrap();
    let f1 = dir_a.join("one.txt");
    let f2 = dir_a.join("two.txt");
    let f3 = dir_b.join("three.txt");
    let f_ssh = ssh_dir.join("id_ed25519");
    std::fs::write(&f1, "1").unwrap();
    std::fs::write(&f2, "2").unwrap();
    std::fs::write(&f3, "3").unwrap();
    std::fs::write(&f_ssh, "secret").unwrap();

    // Protected `.ssh` directory is unconditionally rejected before elicitation.
    assert!(crate::web::parse_upload_paths(f_ssh.to_str().unwrap()).is_err());

    let inner = Fake::new();
    *inner.els.lock().unwrap() = vec![FakeEl { key: "f", role: Role::Input, name: "Upload".into(), value: None, checked: false }];
    let drv = Arc::new(UpFake { inner });
    let d2 = drv.clone();
    let e = Engine::new(
        Config { auth_grant_secs: 600, ..Default::default() },
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
    );
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Up".into(), app: "https://upload.example".into() });
    let out = Arc::new(AutoYes { count: AtomicUsize::new(0), sess: Mutex::new(None) });
    let s = Session::new(e.clone(), out.clone());
    *out.sess.lock().unwrap() = Some(s.clone());
    s.handle_text(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"elicitation":{}}}}"#);

    let r1 = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Upload", "text": f1.to_str().unwrap()}]}));
    assert!(!r1.is_error, "{}", r1.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 1);

    // Second file in the SAME parent dir reuses grant (still 1 prompt).
    let r2 = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Upload", "text": f2.to_str().unwrap()}]}));
    assert!(!r2.is_error, "{}", r2.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 1);

    // File in a DIFFERENT parent dir must prompt again!
    let r3 = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Upload", "text": f3.to_str().unwrap()}]}));
    assert!(!r3.is_error, "{}", r3.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 2);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn goto_forgets_a_learned_step_whose_element_is_gone() {
    let fake = Fake::new();
    let (e, id) = engine_with(fake.clone());
    let learn = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","name":"Next"}]})).unwrap();
    assert!(!learn.is_error, "{}", learn.first_text());
    // Back on Login, where the button now reads "Continue".
    *fake.title.lock().unwrap() = "Login".into();
    fake.els.lock().unwrap().push(FakeEl { key: "cont", role: Role::Button, name: "Continue".into(), value: None, checked: false });

    let out = e.goto_screen(1, None, &id, "Welcome").unwrap();
    assert!(out.is_error, "{}", out.first_text());
    assert!(out.first_text().contains("no visible element named \"Next\""), "{}", out.first_text());
    assert!(out.first_text().contains("forgot the learned step click \"Next\""), "{}", out.first_text());
    let err = e.goto_screen(1, None, &id, "Welcome").unwrap_err();
    assert!(err.contains("no safe click path"), "{err}");
}

/// Shows how steps reach the driver: one combined call, or perform and settle apart; its frames
/// never leave it (`capture` fails), only their hashes do.
struct RoundTrips {
    inner: Arc<Fake>,
    calls: Mutex<Vec<String>>,
    hash: Mutex<u64>,
}

impl RoundTrips {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl Driver for RoundTrips {
    fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
    fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
    fn snapshot(&self, h: &str, all: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, all) }
    fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
    fn perform(&self, h: &str, a: &DAction) -> Result<(), String> {
        self.calls.lock().unwrap().push("perform".into());
        self.inner.perform(h, a)
    }
    fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
    fn settle(&self, _: &str, t: Duration) {
        self.calls.lock().unwrap().push(format!("settle {}", t.as_millis()));
    }
    fn perform_and_settle(&self, h: &str, a: &DAction, settle: Option<Duration>) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("perform_settle {:?}", settle.map(|t| t.as_millis())));
        self.inner.perform(h, a)
    }
    fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
    fn capture(&self, _: &str) -> Result<Frame, String> {
        Err("frames stay with the driver".into())
    }
    fn region_hash(&self, _: &str, _: Option<crate::vision::Region>) -> Result<u64, String> {
        let mut v = self.hash.lock().unwrap();
        *v += 1;
        Ok(*v)
    }
}

fn round_trips() -> (Arc<RoundTrips>, Arc<Engine>, String) {
    round_trips_over(Fake::new())
}

fn round_trips_over(inner: Arc<Fake>) -> (Arc<RoundTrips>, Arc<Engine>, String) {
    let drv = Arc::new(RoundTrips { inner, calls: Mutex::new(Vec::new()), hash: Mutex::new(0) });
    let drivers = Drivers { web: None, desktop: Some(drv.clone()), isolate: None, user: None };
    let e = Engine::with_foreground_blocker(Config::default(), drivers, |_| None);
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    (drv, e, id)
}

#[test]
fn a_plain_step_performs_and_settles_in_one_driver_call() {
    let (drv, e, id) = round_trips();
    let act = |steps: Value| {
        let out = e.tool_act(1, &json!({"target_id": id, "steps": steps})).unwrap();
        assert!(!out.is_error, "{}", out.first_text());
    };
    act(json!([{"op":"click","id":3}]));
    assert_eq!(drv.take(), ["perform_settle Some(1500)"]);
    act(json!([{"op":"hover","id":3}, {"op":"click","id":3,"timeout_ms":100}]));
    assert_eq!(drv.take(), ["perform_settle None", "perform_settle Some(100)"], "a hover before another step skips its settle");
    act(json!([{"op":"click","id":3,"timeout_ms":60000}]));
    assert_eq!(drv.take(), ["perform_settle Some(6000)"]);
    act(json!([{"op":"click","id":3,"expect":"changed"}]));
    assert_eq!(drv.take(), ["perform", "settle 1500"], "an expect waits instead of settling; the batch then settles once");
    act(json!([{"op":"key","key":"Tab Tab"}]));
    assert_eq!(drv.take(), ["perform", "perform", "settle 1500"], "a key sequence settles once after its last key");
}

#[test]
fn pixel_waits_compare_hashes_without_frames() {
    let (drv, e, id) = round_trips();
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","id":3,"expect":"pixel:0,0,4,4"}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert_eq!(drv.take(), ["perform", "settle 1500"]);
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"wait_for","expect":"pixel_changed","timeout_ms":500}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
}

// ---------- popup-menu chains on desktop targets ----------

fn menu_el(key: &'static str, name: &str) -> FakeEl {
    FakeEl { key, role: Role::Menu, name: name.into(), value: None, checked: false }
}

/// A window with the menu bar item File; a submenu shows its item `looks` looks after its click.
fn with_menu(looks: u32, submenus: Vec<(&'static str, FakeEl)>) -> Arc<Fake> {
    let f = Fake::new();
    f.els.lock().unwrap().push(menu_el("file", "File"));
    *f.submenus.lock().unwrap() = submenus;
    *f.menu_looks.lock().unwrap() = looks;
    f
}

/// File > Export > PNG.
fn export_png(looks: u32) -> Arc<Fake> {
    with_menu(looks, vec![("file", menu_el("export", "Export")), ("export", menu_el("png", "PNG"))])
}

/// Click File, then the named items of the menus it opens.
fn through_file(items: Value) -> Value {
    let mut steps = vec![json!({"op":"click","name":"File"})];
    steps.extend(items.as_array().unwrap().iter().cloned());
    Value::Array(steps)
}

/// The keys of the elements the app got clicks on, in order.
fn clicked(f: &Fake) -> Vec<String> {
    f.actions
        .lock()
        .unwrap()
        .iter()
        .filter_map(|a| match a {
            DAction::Click { at: Pointer::Key(k), .. } => Some(k.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn menu_chains_run_from_an_opener_through_the_items_it_shows_by_name() {
    let el = |id, role, name: &str, flags| model::Element { id, role, name: name.into(), value: None, flags: Flags(flags), rect: Rect::default(), locator: None };
    let snap = model::Snapshot {
        title: "App".into(),
        location: "app.exe".into(),
        elements: vec![
            el(1, Role::Menu, "File", Flags::COLLAPSED),
            el(2, Role::Button, "Save", 0),
            el(3, Role::Button, "More", Flags::COLLAPSED),
            el(4, Role::Item, "Row", 0),
            el(5, Role::Menu, "Undo", 0),
        ],
        offscreen: 0,
    };
    let chains = |kind, steps: Value| -> Vec<(usize, usize)> {
        super::menu_chain::menu_chains(kind, &steps::parse_steps(&steps).unwrap(), &snap).into_iter().map(|r| (r.start, r.end)).collect()
    };
    let (file, export, png) = (|| json!({"op":"click","id":1}), || json!({"op":"click","name":"Export"}), || json!({"op":"click","name":"PNG"}));
    let win = Kind::Window;
    assert_eq!(chains(win, json!([file(), export(), png()])), [(0, 3)], "a menu bar item, then the items of the menus it opens");
    assert_eq!(chains(Kind::Session(Isolate::Child), json!([{"op":"click","name":"File"}, export(), png()])), [(0, 3)], "isolated targets too");
    assert_eq!(chains(win, json!([{"op":"rclick","id":4}, {"op":"click","name":"Copy"}])), [(0, 2)], "a context menu");
    assert_eq!(chains(win, json!([{"op":"click","id":3}, {"op":"click","name":"Rename"}])), [(0, 2)], "a drop-down button");
    assert_eq!(chains(win, json!([file(), {"op":"click","name":"Undo"}, png()])), [(0, 2)], "an item that opens nothing ends the chain");
    assert_eq!(chains(win, json!([file(), export(), {"op":"click","id":2}, {"op":"rclick","id":4}, {"op":"click","name":"Copy"}])), [(0, 2), (3, 5)]);
    let none: Vec<(usize, usize)> = Vec::new();
    assert_eq!(chains(win, json!([{"op":"click","id":2}, {"op":"click","name":"OK"}])), none, "a button that commits opens no menu");
    assert_eq!(chains(win, json!([file(), {"op":"click","id":5}])), none, "an item by id is not looked for, so it waits for quiet");
    assert_eq!(chains(win, json!([file(), {"op":"click","name":"Save"}])), none, "a name shown outside a menu");
    assert_eq!(chains(win, json!([{"op":"dblclick","id":1}, export()])), none);
    assert_eq!(chains(win, json!([file(), {"op":"type","name":"Export","text":"x"}])), none);
    assert_eq!(chains(win, json!([file()])), none, "one click is no chain");
    for web in [Kind::Tab, Kind::User, Kind::AppCdp] {
        assert_eq!(chains(web, json!([file(), export(), png()])), none, "web targets keep their settles");
    }
}

#[test]
fn a_menu_chain_settles_only_after_its_last_click() {
    let (drv, e, id) = round_trips_over(export_png(1));
    let out = e.tool_act(1, &json!({"target_id": id, "steps": through_file(json!([{"op":"click","name":"Export"}, {"op":"click","name":"PNG"}]))})).unwrap();
    assert!(out.first_text().starts_with("done 3/3\n"), "{}", out.first_text());
    assert_eq!(drv.take(), ["perform_settle None", "perform_settle None", "perform_settle Some(1500)"]);
    assert_eq!(drv.inner.title.lock().unwrap().as_str(), "PNG");
}

#[test]
fn a_menu_chain_looks_for_the_items_of_a_menu_it_just_opened_without_pausing() {
    let (e, id) = engine_with(export_png(25));
    let t = Instant::now();
    let out = e.tool_act(1, &json!({"target_id": id, "steps": through_file(json!([{"op":"click","name":"Export"}, {"op":"click","name":"PNG"}]))})).unwrap();
    let took = t.elapsed();
    assert!(out.first_text().starts_with("done 3/3\n"), "{}", out.first_text());
    // Two submenus of 26 looks each, 25 ms apart, would take 1.3 s.
    assert!(took < Duration::from_millis(400), "{took:?}");
}

#[test]
fn a_menu_chain_looks_fast_only_at_the_start_of_an_items_wait() {
    let fake = export_png(0);
    let (e, id) = engine_with(fake.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": through_file(json!([{"op":"click","name":"Export"}, {"op":"click","name":"Never","timeout_ms":800}]))})).unwrap();
    assert!(out.first_text().starts_with("step 3/3 click failed: no visible element named \"Never\""), "{}", out.first_text());
    // 2 ms apart for the first 200 ms, then 25 ms: some 130 looks in 800 ms, not 400.
    let looks = *fake.looks.lock().unwrap();
    assert!(looks < 180, "{looks} looks");
}

#[test]
fn a_menu_chain_whose_menu_closed_under_it_is_replayed_once_from_its_opener() {
    let fake = export_png(2);
    *fake.vanish.lock().unwrap() = Some("png");
    let (e, id) = engine_with(fake.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": through_file(json!([{"op":"click","name":"Export"}, {"op":"click","name":"PNG","timeout_ms":100}]))})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert!(out.first_text().starts_with("done 3/3\nmenu chain retried from step 1 (step 3's item was not there)\n"), "{}", out.first_text());
    assert_eq!(clicked(&fake), ["file", "export", "png", "file", "export", "png"]);
    assert_eq!(fake.title.lock().unwrap().as_str(), "PNG");
}

#[test]
fn a_menu_chain_is_replayed_once_and_a_second_miss_is_reported() {
    // The user's click closes the menus right after each click on Export, before PNG shows.
    let fake = export_png(0);
    *fake.cancels.lock().unwrap() = vec!["export", "export"];
    let (e, id) = engine_with(fake.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": through_file(json!([{"op":"click","name":"Export"}, {"op":"click","name":"PNG","timeout_ms":50}]))})).unwrap();
    assert!(out.is_error);
    assert!(out.first_text().starts_with("step 3/3 click failed: no visible element named \"PNG\""), "{}", out.first_text());
    assert!(out.first_text().contains("\nmenu chain retried from step 1 (step 3's item was not there)\n"), "{}", out.first_text());
    assert_eq!(clicked(&fake), ["file", "export", "file", "export"]);
}

#[test]
fn a_typo_in_an_open_menu_is_reported_at_once_for_its_own_step() {
    let fake = export_png(0);
    let (e, id) = engine_with(fake.clone());
    let t = Instant::now();
    let out = e.tool_act(1, &json!({"target_id": id, "steps": through_file(json!([{"op":"click","name":"Export"}, {"op":"click","name":"Nope","timeout_ms":50}]))})).unwrap();
    let took = t.elapsed();
    assert!(out.first_text().starts_with("step 3/3 click failed: no visible element named \"Nope\""), "{}", out.first_text());
    assert!(!out.first_text().contains("retried"), "{}", out.first_text());
    assert_eq!(clicked(&fake), ["file", "export"]);
    assert!(took < Duration::from_millis(1000), "{took:?}");
}

/// A window with the button Save (a split or a drop-down button) whose drop-down shows Export
/// `looks` looks after a click, and Export's submenu PNG.
fn with_save_button(looks: u32) -> Arc<Fake> {
    let f = with_menu(looks, vec![("save", menu_el("export", "Export")), ("export", menu_el("png", "PNG"))]);
    f.els.lock().unwrap().push(FakeEl { key: "save", role: Role::Button, name: "Save".into(), value: None, checked: false });
    f
}

#[test]
fn a_menu_chain_clicks_a_button_again_only_once_its_menu_showed() {
    // A split button runs its own action instead of opening its drop-down, which never shows.
    let fake = with_save_button(u32::MAX);
    let (e, id) = engine_with(fake.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","name":"Save"}, {"op":"click","name":"Export","timeout_ms":50}]})).unwrap();
    assert!(out.first_text().starts_with("step 2/2 click failed: no visible element named \"Export\""), "{}", out.first_text());
    assert!(!out.first_text().contains("retried"), "{}", out.first_text());
    assert_eq!(clicked(&fake), ["save"]);
    // A drop-down button whose menu showed, then closed under the chain.
    let fake = with_save_button(0);
    *fake.vanish.lock().unwrap() = Some("png");
    let (e, id) = engine_with(fake.clone());
    let out = e
        .tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","name":"Save"}, {"op":"click","name":"Export"}, {"op":"click","name":"PNG","timeout_ms":100}]}))
        .unwrap();
    assert!(out.first_text().starts_with("done 3/3\nmenu chain retried from step 1 (step 3's item was not there)\n"), "{}", out.first_text());
    assert_eq!(clicked(&fake), ["save", "export", "png", "save", "export", "png"]);
}

#[test]
fn a_menu_chain_never_replays_a_click_that_committed() {
    // File > Save runs Save, and the button expected after it never shows.
    let (drv, e, id) = round_trips_over(with_menu(0, vec![("file", menu_el("save", "Save"))]));
    let out = e.tool_act(1, &json!({"target_id": id, "steps": through_file(json!([{"op":"click","name":"Save"}, {"op":"click","name":"Yes","timeout_ms":50}]))})).unwrap();
    assert!(out.first_text().starts_with("step 3/3 click failed: no visible element named \"Yes\""), "{}", out.first_text());
    assert!(!out.first_text().contains("retried"), "{}", out.first_text());
    assert_eq!(clicked(&drv.inner), ["file", "save"]);
    assert_eq!(drv.take(), ["perform_settle None", "perform_settle Some(1500)"], "the item that ran settles like any click");
    // The last click ran, then its expect failed.
    let fake = export_png(0);
    let (e, id) = engine_with(fake.clone());
    let out = e.tool_act(1, &json!({"target_id": id, "steps": through_file(json!([{"op":"click","name":"Export"}, {"op":"click","name":"PNG","expect":"text:Nowhere","timeout_ms":10}]))})).unwrap();
    assert!(out.first_text().starts_with("step 3/3 click done; expect not met within 10ms (not retried)\n"), "{}", out.first_text());
    assert_eq!(clicked(&fake), ["file", "export", "png"]);
}

#[test]
fn clicks_that_open_no_menu_settle_and_are_not_replayed() {
    let (drv, e, id) = round_trips_over(Fake::new());
    let out = e
        .tool_act(1, &json!({"target_id": id, "steps": [{"op":"click","name":"Next"}, {"op":"click","name":"Done"}, {"op":"click","name":"Nope","timeout_ms":50}]}))
        .unwrap();
    assert!(out.first_text().starts_with("step 3/3 click failed: no visible element named \"Nope\""), "{}", out.first_text());
    assert!(!out.first_text().contains("retried"), "{}", out.first_text());
    assert_eq!(drv.take(), ["perform_settle Some(1500)", "perform_settle Some(1500)"]);
}

#[test]
fn empty_host_is_not_treated_as_localhost_for_password_or_captcha() {
    assert!(!super::auth::is_local_host(""));
    assert!(!super::auth::is_local_host("   "));
    assert!(super::auth::is_local_host("localhost"));
    assert!(super::auth::is_local_host("127.0.0.1"));
    assert!(super::auth::is_local_host("[::1]"));

    struct EmptyHostFake(Arc<Fake>);
    impl Driver for EmptyHostFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.0.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.0.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> { self.0.snapshot(h, a) }
        fn text(&self, h: &str) -> Result<String, String> { self.0.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.0.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.0.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.0.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.0.fingerprint(h) }
        fn page_host(&self, _: &str) -> Option<String> { None }
        fn input_kind(&self, _: &str, k: Option<&str>) -> InputKind {
            if k == Some("pw") { InputKind::Password } else { InputKind::Normal }
        }
        fn is_captcha_target(&self, _: &str, at: &Pointer) -> bool { matches!(at, Pointer::Key(k) if k == "cap") }
    }

    let inner = Fake::new();
    *inner.els.lock().unwrap() = vec![
        FakeEl { key: "pw", role: Role::Input, name: "Password".into(), value: Some(String::new()), checked: false },
        FakeEl { key: "cap", role: Role::Button, name: "Verify".into(), value: None, checked: false },
    ];
    let drv = Arc::new(EmptyHostFake(inner));
    let d2 = drv.clone();
    let e = Engine::new(Config::default(), Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None });
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Blank".into(), app: "about:blank".into() });
    let s = Session::new(e.clone(), Arc::new(NoOut));

    let pw = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "text": "s3cr3t"}]}));
    assert!(pw.is_error && pw.first_text().contains("blocked"), "{}", pw.first_text());
    let cap = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "click", "name": "Verify"}]}));
    assert!(cap.is_error && cap.first_text().contains("blocked"), "{}", cap.first_text());
}

#[test]
fn post_elicitation_host_change_aborts_before_dispatch() {
    struct HostShiftFake {
        host: Mutex<String>,
        inner: Arc<Fake>,
    }
    impl Driver for HostShiftFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, a) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.inner.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some(self.host.lock().unwrap().clone()) }
        fn input_kind(&self, _: &str, k: Option<&str>) -> InputKind {
            if k == Some("pw") { InputKind::Password } else { InputKind::Normal }
        }
    }
    struct RedirectOnPrompt {
        drv: Arc<HostShiftFake>,
        session: Mutex<Option<Arc<Session>>>,
    }
    impl crate::session::Outbox for RedirectOnPrompt {
        fn send(&self, msg: Value) {
            if msg.get("method").and_then(Value::as_str) == Some("elicitation/create") {
                *self.drv.host.lock().unwrap() = "evil.example".into();
                let id = msg["id"].clone();
                if let Some(s) = self.session.lock().unwrap().as_ref().cloned() {
                    let rep = json!({"jsonrpc": "2.0", "id": id, "result": {"action": "accept", "content": {"confirm": true}}});
                    std::thread::spawn(move || s.handle_text(&rep.to_string()));
                }
            }
        }
    }

    let inner = Fake::new();
    *inner.els.lock().unwrap() = vec![FakeEl { key: "pw", role: Role::Input, name: "Password".into(), value: Some(String::new()), checked: false }];
    let drv = Arc::new(HostShiftFake { host: Mutex::new("safe.example".into()), inner: inner.clone() });
    let d2 = drv.clone();
    let e = Engine::new(Config::default(), Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None });
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Login".into(), app: "https://safe.example".into() });
    let out = Arc::new(RedirectOnPrompt { drv: drv.clone(), session: Mutex::new(None) });
    let s = Session::new(e.clone(), out.clone());
    *out.session.lock().unwrap() = Some(s.clone());
    s.handle_text(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"elicitation":{}}}}"#);

    let res = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "text": "s3cr3t"}]}));
    assert!(res.is_error && res.first_text().contains("page host changed"), "{}", res.first_text());
    assert!(inner.actions.lock().unwrap().is_empty(), "password must never be dispatched after host change");
}

#[test]
fn key_sequence_rechecks_password_focus_mid_sequence_and_marks_partial_error() {
    struct FocusShiftFake {
        in_pw: Mutex<bool>,
        inner: Arc<Fake>,
    }
    impl Driver for FocusShiftFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, a) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> {
            self.inner.perform(h, a)?;
            if matches!(a, DAction::Key { chord } if chord.key == "Tab") {
                *self.in_pw.lock().unwrap() = true;
            }
            Ok(())
        }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some("bank.example".into()) }
        fn input_kind(&self, _: &str, k: Option<&str>) -> InputKind {
            if k.is_none() && *self.in_pw.lock().unwrap() { InputKind::Password } else { InputKind::Normal }
        }
    }

    let inner = Fake::new();
    let drv = Arc::new(FocusShiftFake { in_pw: Mutex::new(false), inner: inner.clone() });
    let d2 = drv.clone();
    let e = Engine::new(Config::default(), Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None });
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Bank".into(), app: "https://bank.example".into() });
    let s = Session::new(e.clone(), Arc::new(NoOut));

    let res = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "key", "key": "Tab s"}]}));
    assert!(res.is_error, "{}", res.first_text());
    assert!(res.first_text().contains("done;") && res.first_text().contains("(not retried)"), "{}", res.first_text());
    assert!(res.first_text().contains("entering a password"), "{}", res.first_text());
    assert_eq!(inner.actions.lock().unwrap().len(), 1, "only Tab may run before password block");
}

#[test]
fn file_chooser_only_intercepts_type_without_into() {
    struct ChooserFake(Arc<Fake>);
    impl Driver for ChooserFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.0.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.0.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> { self.0.snapshot(h, a) }
        fn text(&self, h: &str) -> Result<String, String> { self.0.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.0.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.0.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.0.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.0.fingerprint(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some("site.example".into()) }
        fn has_file_chooser(&self, _: &str) -> bool { true }
    }

    let inner = Fake::new();
    let drv = Arc::new(ChooserFake(inner.clone()));
    let d2 = drv.clone();
    let e = Engine::new(Config::default(), Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None });
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Form".into(), app: "https://site.example".into() });
    let s = Session::new(e.clone(), Arc::new(NoOut));

    // Explicit target element (`into: Some`) must type normally instead of being treated as a file chooser upload.
    let ok = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Email", "text": "hello@example.com"}]}));
    assert!(!ok.is_error, "{}", ok.first_text());
    assert_eq!(inner.find("email").and_then(|e| e.value).as_deref(), Some("hello@example.com"));

    // Omitting `id`/`name` (`into: None`) still treats the open file chooser as an upload path.
    let bad = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "type", "text": "not-an-absolute-file"}]}));
    assert!(bad.is_error, "{}", bad.first_text());
}

#[test]
fn gen_password_with_zero_ttl_prompts_only_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct PwFake(Arc<Fake>);
    impl Driver for PwFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.0.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.0.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> { self.0.snapshot(h, a) }
        fn text(&self, h: &str) -> Result<String, String> { self.0.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.0.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.0.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.0.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.0.fingerprint(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some("zero-ttl.example".into()) }
        fn input_kind(&self, _: &str, k: Option<&str>) -> InputKind {
            if k == Some("pw") { InputKind::Password } else { InputKind::Normal }
        }
    }
    struct CountYes {
        count: AtomicUsize,
        sess: Mutex<Option<Arc<Session>>>,
    }
    impl crate::session::Outbox for CountYes {
        fn send(&self, msg: Value) {
            if msg.get("method").and_then(Value::as_str) == Some("elicitation/create") {
                self.count.fetch_add(1, Ordering::SeqCst);
                let id = msg["id"].clone();
                if let Some(s) = self.sess.lock().unwrap().as_ref().cloned() {
                    let rep = json!({"jsonrpc": "2.0", "id": id, "result": {"action": "accept", "content": {"confirm": true}}});
                    std::thread::spawn(move || s.handle_text(&rep.to_string()));
                }
            }
        }
    }

    let dir = std::env::temp_dir().join(format!("cua-zero-ttl-pw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let inner = Fake::new();
    *inner.els.lock().unwrap() = vec![FakeEl { key: "pw", role: Role::Input, name: "Password".into(), value: Some(String::new()), checked: false }];
    let drv = Arc::new(PwFake(inner));
    let d2 = drv.clone();
    let e = Engine::with_data_dir(
        Config { auth_grant_secs: 0, ..Default::default() },
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
        dir.clone(),
        false,
    );
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Auth".into(), app: "https://zero-ttl.example".into() });
    let out = Arc::new(CountYes { count: AtomicUsize::new(0), sess: Mutex::new(None) });
    let s = Session::new(e.clone(), out.clone());
    *out.sess.lock().unwrap() = Some(s.clone());
    s.handle_text(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"elicitation":{}}}}"#);

    let res = e.call(&s, "act", &json!({"target_id": id, "steps": [{"op": "type", "name": "Password", "key": "gen_password"}]}));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!res.is_error, "{}", res.first_text());
    assert_eq!(out.count.load(Ordering::SeqCst), 1, "gen_password with auth_grant_secs=0 must not double-prompt");
}

#[test]
fn errors_after_first_perform_are_prefixed_and_never_retried() {
    struct FailAfterPerform {
        inner: Arc<Fake>,
        fail_wait: bool,
        fail_second_hash: bool,
        hash_calls: Mutex<usize>,
        fail_key_submit: bool,
    }
    impl Driver for FailAfterPerform {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, a) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> {
            if self.fail_key_submit && matches!(a, DAction::Key { chord } if chord.key == "Enter") {
                return Err("element is gone".into());
            }
            self.inner.perform(h, a)
        }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> {
            if self.fail_wait {
                return Err("element is gone".into());
            }
            self.inner.wait(h, c, t)
        }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn region_hash(&self, _: &str, _: Option<crate::vision::Region>) -> Result<u64, String> {
            let mut n = self.hash_calls.lock().unwrap();
            *n += 1;
            if self.fail_second_hash && *n >= 2 {
                return Err("element is gone".into());
            }
            Ok(*n as u64)
        }
    }

    // 1. d.wait Err("element is gone") after perform must NOT retry perform.
    let inner = Fake::new();
    let drv = Arc::new(FailAfterPerform { inner: inner.clone(), fail_wait: true, fail_second_hash: false, hash_calls: Mutex::new(0), fail_key_submit: false });
    let e = Engine::new(Config::default(), Drivers { web: None, desktop: Some(drv), isolate: None, user: None });
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "click", "id": 3, "expect": "text:Welcome"}]})).unwrap();
    assert!(out.is_error && out.first_text().contains("done;") && out.first_text().contains("(not retried)"), "{}", out.first_text());
    assert_eq!(inner.actions.lock().unwrap().len(), 1, "must not retry after d.wait error");

    // 2. wait_pixel_changed Err("element is gone") after perform must NOT retry perform.
    let inner = Fake::new();
    let drv = Arc::new(FailAfterPerform { inner: inner.clone(), fail_wait: false, fail_second_hash: true, hash_calls: Mutex::new(0), fail_key_submit: false });
    let e = Engine::new(Config::default(), Drivers { web: None, desktop: Some(drv), isolate: None, user: None });
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "click", "id": 3, "expect": "pixel_changed"}]})).unwrap();
    assert!(out.is_error && out.first_text().contains("done;") && out.first_text().contains("(not retried)"), "{}", out.first_text());
    assert_eq!(inner.actions.lock().unwrap().len(), 1, "must not retry after wait_pixel_changed error");

    // 3. Action::Type submit chord Err("element is gone") must NOT retry Type.
    let inner = Fake::new();
    let drv = Arc::new(FailAfterPerform { inner: inner.clone(), fail_wait: false, fail_second_hash: false, hash_calls: Mutex::new(0), fail_key_submit: true });
    let e = Engine::new(Config::default(), Drivers { web: None, desktop: Some(drv), isolate: None, user: None });
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "type", "id": 2, "text": "a@b.c", "key": "Enter"}]})).unwrap();
    assert!(out.is_error && out.first_text().contains("done;") && out.first_text().contains("(not retried)"), "{}", out.first_text());
    assert_eq!(inner.actions.lock().unwrap().len(), 1, "must not retry Type after submit key failed");

    // 4. run_batched partial failure on a 2-item step (Type + Enter) must NOT retry Type.
    let iso = batches(Fake::isolated(Isolate::Child, "Child"), Some((2, "element is gone")));
    let agent = iso.clone();
    let start: IsolateFactory = Box::new(move |_| Ok(agent.clone() as Arc<dyn Driver>));
    let e = Engine::new(Config::default(), Drivers { web: None, desktop: None, isolate: Some(Isolation { start, child_enabled: || true }), user: None });
    let s = Session::new(e.clone(), Arc::new(NoOut));
    target(&e, &s, json!({"action": "isolate", "app": "fake.exe", "isolate": "child"}));
    let out = e.call(
        &s,
        "act",
        &json!({"target_id": "s1", "steps": [{"op": "type", "id": 2, "text": "a@b.c", "key": "Enter"}, {"op": "click", "id": 3}]}),
    );
    assert!(out.is_error && out.first_text().contains("done;") && out.first_text().contains("(not retried)"), "{}", out.first_text());
    assert_eq!(iso.inner.actions.lock().unwrap().len(), 1, "partially executed batched step must not retry");
}

#[test]
fn held_key_is_released_even_when_keydown_expect_fails() {
    let f = Fake::new();
    let (e, id) = engine_with(f.clone());
    let out = e
        .tool_act(1, &json!({"target_id": id, "steps": [{"op": "key_down", "key": "Shift", "expect": "text:Never", "timeout_ms": 10}]}))
        .unwrap();
    assert!(out.is_error && out.first_text().contains("done; expect not met"), "{}", out.first_text());
    let acts = f.actions.lock().unwrap().clone();
    assert_eq!(acts.len(), 2, "{acts:?}");
    assert!(matches!(&acts[0], DAction::KeyDown { chord } if chord.key == "Shift"));
    assert!(matches!(&acts[1], DAction::KeyUp { chord } if chord.key == "Shift"));
}

#[test]
fn menu_chain_opener_is_excluded_from_agent_batch() {
    let iso_inner = Fake::isolated(Isolate::Child, "Child");
    iso_inner.els.lock().unwrap().push(menu_el("file", "File"));
    *iso_inner.submenus.lock().unwrap() = vec![("file", menu_el("export", "Export")), ("export", menu_el("png", "PNG"))];
    let iso = batches(iso_inner.clone(), None);
    let agent = iso.clone();
    let start: IsolateFactory = Box::new(move |_| Ok(agent.clone() as Arc<dyn Driver>));
    let e = Engine::new(Config::default(), Drivers { web: None, desktop: None, isolate: Some(Isolation { start, child_enabled: || true }), user: None });
    let s = Session::new(e.clone(), Arc::new(NoOut));
    target(&e, &s, json!({"action": "isolate", "app": "fake.exe", "isolate": "child"}));
    iso.take();
    // Step 0 is plain click id=3; step 1 is id=4 (File, collapsed menu opener leading into Export -> PNG).
    let out = e.call(
        &s,
        "act",
        &json!({"target_id": "s1", "steps": [
            {"op": "click", "id": 3},
            {"op": "click", "id": 4},
            {"op": "click", "name": "Export"},
            {"op": "click", "name": "PNG"}
        ]}),
    );
    assert!(!out.is_error, "{}", out.first_text());
    let calls = iso.take();
    assert!(!calls.iter().any(|c| c.starts_with("batch of")), "opener leading a menu chain must not be batched: {calls:?}");
    assert_eq!(iso_inner.title.lock().unwrap().as_str(), "PNG");
}

#[test]
fn ui_graph_uses_action_id_not_expect_id_for_pixel_click() {
    struct PixelNavFake(Arc<Fake>);
    impl Driver for PixelNavFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.0.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.0.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> { self.0.snapshot(h, a) }
        fn text(&self, h: &str) -> Result<String, String> { self.0.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> {
            if matches!(a, DAction::Click { at: Pointer::Pixel(..), .. }) {
                self.0.els.lock().unwrap().retain(|e| e.key != "next");
                *self.0.title.lock().unwrap() = "AfterPixel".into();
                return Ok(());
            }
            self.0.perform(h, a)
        }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.0.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.0.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.0.fingerprint(h) }
    }

    let drv = Arc::new(PixelNavFake(Fake::new()));
    let e = Engine::with_foreground_blocker(Config::default(), Drivers { web: None, desktop: Some(drv), isolate: None, user: None }, |_| None);
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    e.tool_observe(1, &json!({"target_id": id})).unwrap();
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "click", "x": 15, "y": 15, "expect": "gone:1"}]})).unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    let err = e.goto_screen(1, None, &id, "AfterPixel").unwrap_err();
    assert!(err.contains("no learned UI graph"), "pixel click must not record expect element id as graph edge: {err}");
}

#[test]
fn skill_recording_omits_literal_password_input_text() {
    struct LocalPwFake(Arc<Fake>);
    impl Driver for LocalPwFake {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.0.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.0.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> { self.0.snapshot(h, a) }
        fn text(&self, h: &str) -> Result<String, String> { self.0.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.0.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.0.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.0.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.0.fingerprint(h) }
        fn page_host(&self, _: &str) -> Option<String> { Some("app.example".into()) }
        fn input_kind(&self, _: &str, k: Option<&str>) -> InputKind {
            if k == Some("pw") { InputKind::Password } else { InputKind::Normal }
        }
    }

    let dir = std::env::temp_dir().join(format!("cua-skill-pw-redact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let inner = Fake::new();
    inner.els.lock().unwrap().push(FakeEl { key: "pw", role: Role::Input, name: "Password".into(), value: Some(String::new()), checked: false });
    let drv = Arc::new(LocalPwFake(inner));
    let d2 = drv.clone();
    let cfg = Config { auth_allowlist: vec!["app.example".into()], ..Config::default() };
    let e = Engine::with_skills(
        cfg,
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
        crate::skill::Skills::with_dir(dir.clone()),
    );
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Login".into(), app: "https://app.example/login".into() });
    crate::skill::tool(&e, 1, None, &json!({"action": "record", "target_id": id})).unwrap();
    let out = e
        .tool_act(
            1,
            &json!({"target_id": id, "steps": [
                {"op": "type", "name": "Email", "text": "user@localhost"},
                {"op": "type", "name": "Password", "text": "TopSecret!99"},
                {"op": "click", "name": "Next"}
            ]}),
        )
        .unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    crate::skill::tool(&e, 1, None, &json!({"action": "save", "name": "login_nopw"})).unwrap();
    let raw = std::fs::read_to_string(dir.join("login_nopw.json")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(raw.contains("user@localhost"), "{raw}");
    assert!(!raw.contains("TopSecret!99"), "password must never be written to skill file: {raw}");
}

#[test]
fn poisoned_op_lock_recovers_without_panicking() {
    let (e, id) = engine_with(Fake::new());
    let lock = e.op_lock(&id);
    let _ = std::thread::spawn(move || {
        let _g = lock.lock().unwrap();
        panic!("intentional poison");
    })
    .join();
    assert!(e.tool_observe(1, &json!({"target_id": id})).is_ok());
    assert!(e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "click", "id": 3}]})).is_ok());
}

#[test]
fn target_list_preserves_targets_on_list_error_and_concurrent_registration() {
    struct FlakyList {
        inner: Arc<Fake>,
        fail_list: Mutex<bool>,
        on_list: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    }
    impl Driver for FlakyList {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> {
            let cb = self.on_list.lock().unwrap().take();
            if let Some(cb) = cb {
                cb();
            }
            if *self.fail_list.lock().unwrap() {
                return Err("transient list error".into());
            }
            self.inner.list(f)
        }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> { self.inner.snapshot(h, a) }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.inner.perform(h, a) }
        fn wait(&self, h: &str, c: &DCond, t: Duration) -> Result<bool, String> { self.inner.wait(h, c, t) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
    }

    let drv = Arc::new(FlakyList { inner: Fake::new(), fail_list: Mutex::new(true), on_list: Mutex::new(None) });
    let e = Engine::new(Config::default(), Drivers { web: None, desktop: Some(drv.clone()), isolate: None, user: None });
    let id1 = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });

    // Transient list failure must NOT forget registered targets of that Kind.
    let out = e.target_list(None).unwrap();
    assert!(out.first_text().contains("transient list error"), "{}", out.first_text());
    assert!(e.resolve(&id1).is_ok(), "failed list must not evict existing target");

    // Target registered AFTER target_list snapshotted pre_existing (while list() ran) must NOT be evicted.
    *drv.fail_list.lock().unwrap() = false;
    let e_cb = e.clone();
    let new_id = Arc::new(Mutex::new(String::new()));
    let new_id_cb = new_id.clone();
    *drv.on_list.lock().unwrap() = Some(Box::new(move || {
        let id2 = e_cb.register(TargetInfo { kind: Kind::Window, handle: "h_new".into(), title: "New".into(), app: "new.exe".into() });
        *new_id_cb.lock().unwrap() = id2;
    }));
    e.target_list(None).unwrap();
    let id2 = new_id.lock().unwrap().clone();
    assert!(!id2.is_empty());
    assert!(e.resolve(&id2).is_ok(), "concurrently registered target must not be treated as stale");
}

#[test]
fn close_pooled_targets_skips_target_reclaimed_before_close() {
    let drv = Arc::new(Fake::of(Kind::User, &[("u-h1", "https://example.com")], "Ex"));
    let d2 = drv.clone();
    let e = Engine::new(
        Config::default(),
        Drivers { web: None, desktop: None, isolate: None, user: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))) },
    );
    let _ = e.driver(Kind::User).unwrap();
    let info = TargetInfo { kind: Kind::User, handle: "u-h1".into(), title: "Ex".into(), app: "https://example.com".into() };
    let id = e.register_opened_by(info.clone(), 1);
    e.reg.lock().unwrap().reusable.insert(id.clone());

    // Another session reclaims the target before close_pooled_targets executes.
    e.lease(2, &id).unwrap();
    e.close_pooled_targets(vec![(id.clone(), info)], None);
    assert!(drv.closed.lock().unwrap().is_empty(), "reclaimed target must not be closed");
    assert!(e.resolve(&id).is_ok(), "reclaimed target must stay registered");
}

#[test]
fn wait_for_timeout_reports_diagnostic_state_and_allowlists_bypass_elicitation() {
    let dir = std::env::temp_dir().join(format!("cua-eng-allow-{}", std::process::id()));
    let up_dir = dir.join("ok_uploads");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&up_dir);
    let sample = up_dir.join("doc.txt");
    std::fs::write(&sample, "hello").unwrap();

    let cfg = Config {
        net_allowlist: vec!["api.example.com".into()],
        net_write_allowlist: vec!["api.example.com".into()],
        upload_allowlist: vec![up_dir.to_string_lossy().into_owned()],
        ..Config::default()
    };

    struct FetchAndUploadDriver {
        inner: Arc<Fake>,
    }
    impl Driver for FetchAndUploadDriver {
        fn list(&self, f: Option<&str>) -> Result<Vec<TargetInfo>, String> { self.inner.list(f) }
        fn close(&self, h: &str) -> Result<(), String> { self.inner.close(h) }
        fn snapshot(&self, h: &str, a: bool) -> Result<RawSnapshot, String> {
            let mut s = self.inner.snapshot(h, a)?;
            s.location = "https://api.example.com/home".into();
            Ok(s)
        }
        fn text(&self, h: &str) -> Result<String, String> { self.inner.text(h) }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> { self.inner.perform(h, a) }
        fn wait(&self, _h: &str, _c: &DCond, _t: Duration) -> Result<bool, String> { Ok(false) }
        fn settle(&self, h: &str, t: Duration) { self.inner.settle(h, t) }
        fn fingerprint(&self, h: &str) -> Result<String, String> { self.inner.fingerprint(h) }
        fn page_host(&self, _h: &str) -> Option<String> { Some("api.example.com".into()) }
        fn input_kind(&self, _h: &str, _key: Option<&str>) -> InputKind { InputKind::File }
        fn net_fetch(&self, _h: &str, url: &str, method: &str, _hdrs: &str, _body: &str) -> Result<(String, String), String> {
            Ok((url.to_string(), format!("{method} {url} -> 200 ok")))
        }
        fn net_body(&self, _h: &str, _n: u64) -> Result<(String, String), String> {
            Ok(("https://api.example.com/big".into(), "x".repeat(9_000)))
        }
    }

    let inner = Arc::new(Fake::of(Kind::Tab, &[("t-h1", "https://api.example.com/home")], "Dashboard"));
    let drv = Arc::new(FetchAndUploadDriver { inner });
    let d2 = drv.clone();
    let e = Engine::new(
        cfg,
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
    );
    struct NoopOut;
    impl crate::session::Outbox for NoopOut {
        fn send(&self, _: Value) {}
    }
    let sess = Session::new(e.clone(), Arc::new(NoopOut));
    let _ = e.driver(Kind::Tab).unwrap();
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "t-h1".into(), title: "Dashboard".into(), app: "https://api.example.com/home".into() });
    e.tool_observe(sess.id, &json!({"target_id": id})).unwrap();

    // Rich wait_for timeout diagnostic mentions expected URL and current URL.
    let w = e.tool_act(sess.id, &json!({"target_id": id, "steps": [{"op": "wait_for", "expect": "url:/done", "timeout_ms": 50}]})).unwrap();
    assert!(w.is_error);
    assert!(w.first_text().contains("url did not match '/done'") && w.first_text().contains("api.example.com/home"), "{}", w.first_text());

    // Upload from allowlisted directory succeeds without interactive Session/elicitation.
    let up = e.tool_act(sess.id, &json!({"target_id": id, "steps": [{"op": "type", "id": 1, "text": sample.to_string_lossy()}]})).unwrap();
    assert!(!up.is_error, "allowlisted upload should bypass elicitation: {}", up.first_text());

    // Non-GET net fetch to net_write_allowlist succeeds even when session client lacks elicitation.
    let nf = e.tool_net(&sess, &json!({"target_id": id, "action": "fetch", "url": "https://api.example.com/items", "method": "POST", "body": "{}"})).unwrap();
    assert!(!nf.is_error && nf.first_text().contains("POST https://api.example.com/items -> 200 ok"), "{}", nf.first_text());

    // net get clips at 6000 chars by default and returns full body with filter="full".
    let ng_compact = e.tool_net(&sess, &json!({"target_id": id, "action": "get", "n": 1})).unwrap();
    assert!(ng_compact.first_text().contains("clipped at 6000 chars"), "{}", ng_compact.first_text());
    let ng_full = e.tool_net(&sess, &json!({"target_id": id, "action": "get", "n": 1, "filter": "full"})).unwrap();
    assert_eq!(ng_full.first_text().len(), 9_000);
    sess.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn goto_screen_does_not_prune_edge_when_page_is_blank_loading() {
    struct BlankAfterClick {
        els: Mutex<Vec<FakeEl>>,
        title: Mutex<String>,
    }
    impl Driver for BlankAfterClick {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn close(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot {
                title: self.title.lock().unwrap().clone(),
                location: "https://app.test/".into(),
                elements: self.els.lock().unwrap().iter().map(|e| RawElement {
                    key: e.key.into(), role: e.role, name: e.name.clone(), value: None, flags: Flags::default(),
                    rect: Rect { x: 10.0, y: 10.0, w: 50.0, h: 20.0 }, locator: None,
                }).collect(),
                offscreen: 0,
                scale: 1.0,
            })
        }
        fn text(&self, _: &str) -> Result<String, String> { Ok(String::new()) }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> { Ok(()) }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> { Ok(true) }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> { Ok("fp".into()) }
    }

    let drv = Arc::new(BlankAfterClick {
        els: Mutex::new(vec![FakeEl { key: "k1", role: Role::Button, name: "Next".into(), value: None, checked: false }]),
        title: Mutex::new("Home".into()),
    });
    let e = Engine::new(Config::default(), Drivers { web: None, desktop: Some(drv.clone()), isolate: None, user: None });
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Home".into(), app: "app.exe".into() });
    let home = Snapshot {
        title: "Home".into(),
        location: "https://app.test/".into(),
        elements: vec![model::Element { id: 1, role: Role::Button, name: "Next".into(), value: None, flags: Flags::default(), rect: Rect::default(), locator: None }],
        offscreen: 0,
    };
    let dest = Snapshot { title: "Done".into(), location: "https://app.test/done".into(), elements: Vec::new(), offscreen: 0 };
    e.graph.record("app.test", &home, &dest, &crate::steps::parse_step(&json!({"op": "click", "name": "Next"})).unwrap(), Some("Next"));

    // Page is currently empty (slow load / blank screen): goto must fail without erasing the learned edge.
    drv.els.lock().unwrap().clear();
    let out = e.goto_screen(1, None, &id, "Done").unwrap();
    assert!(out.is_error);
    assert!(!out.first_text().contains("forgot the learned step"), "blank page must not prune edge: {}", out.first_text());
    assert!(e.graph.find_path("app.test", &home, "Done", false).is_ok(), "edge must remain in graph");
}

#[test]
fn two_long_wait_for_calls_release_slots_so_third_call_completes_immediately() {
    use std::sync::mpsc;
    struct SlowWaitDriver {
        entered: mpsc::Sender<String>,
        gates: Mutex<HashMap<String, mpsc::Receiver<()>>>,
    }
    impl Driver for SlowWaitDriver {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn close(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot { title: "Slow".into(), location: "https://slow.test".into(), elements: Vec::new(), offscreen: 0, scale: 1.0 })
        }
        fn text(&self, _: &str) -> Result<String, String> { Ok(String::new()) }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> { Ok(()) }
        fn wait(&self, h: &str, _: &DCond, timeout: Duration) -> Result<bool, String> {
            let _ = self.entered.send(h.to_string());
            let rx = self.gates.lock().unwrap().remove(h);
            if let Some(rx) = rx {
                let _ = rx.recv_timeout(timeout);
            }
            Ok(true)
        }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> { Ok("fp".into()) }
    }

    let (en_tx, en_rx) = mpsc::channel();
    let (rel1_tx, rel1_rx) = mpsc::channel();
    let (rel2_tx, rel2_rx) = mpsc::channel();
    let mut gates = HashMap::new();
    gates.insert("h1".into(), rel1_rx);
    gates.insert("h2".into(), rel2_rx);
    let drv = Arc::new(SlowWaitDriver { entered: en_tx, gates: Mutex::new(gates) });
    let e = Engine::new(Config::default(), Drivers { web: None, desktop: Some(drv), isolate: None, user: None });
    let id1 = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "W1".into(), app: "a.exe".into() });
    let id2 = e.register(TargetInfo { kind: Kind::Window, handle: "h2".into(), title: "W2".into(), app: "b.exe".into() });
    let id3 = e.register(TargetInfo { kind: Kind::Window, handle: "h3".into(), title: "W3".into(), app: "c.exe".into() });

    let (done_tx, done_rx) = mpsc::channel();
    for (sess, tid) in [(1u64, id1.clone()), (2u64, id2.clone())] {
        let e_c = e.clone();
        let d_c = done_tx.clone();
        crate::workers::POOL
            .spawn("slow-wait", move || {
                let r = e_c.tool_act(sess, &json!({"target_id": tid, "steps": [{"op": "wait_for", "text": "Ready", "timeout_ms": 5000}]}));
                let _ = d_c.send(r.is_ok());
            })
            .unwrap();
    }
    let _ = en_rx.recv_timeout(Duration::from_secs(3)).expect("first wait_for entered");
    let _ = en_rx.recv_timeout(Duration::from_secs(3)).expect("second wait_for entered");

    // Both LIMIT=2 workers are waiting inside wait_for; a third call must still run immediately.
    let (obs_tx, obs_rx) = mpsc::channel();
    let e3 = e.clone();
    crate::workers::POOL
        .spawn("fast-obs", move || {
            let r = e3.tool_observe(3, &json!({"target_id": id3}));
            let _ = obs_tx.send(r.is_ok());
        })
        .unwrap();
    assert_eq!(obs_rx.recv_timeout(Duration::from_secs(3)), Ok(true));
    let _ = rel1_tx.send(());
    let _ = rel2_tx.send(());
    assert_eq!(done_rx.recv_timeout(Duration::from_secs(3)), Ok(true));
    assert_eq!(done_rx.recv_timeout(Duration::from_secs(3)), Ok(true));
}

#[test]
fn child_lane_serializes_concurrent_child_targets_while_web_runs_in_parallel() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct LaneDriver {
        in_flight: Arc<AtomicUsize>,
        max_concurrent: Arc<AtomicUsize>,
        delay_ms: u64,
    }
    impl Driver for LaneDriver {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn close(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn snapshot(&self, h: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot {
                title: h.into(),
                location: format!("https://{h}.test"),
                elements: vec![RawElement {
                    key: "btn".into(),
                    role: Role::Button,
                    name: "Go".into(),
                    value: None,
                    flags: Flags::default(),
                    rect: Rect { x: 10.0, y: 10.0, w: 60.0, h: 24.0 },
                    locator: Some("role=btn name=\"Go\"".into()),
                }],
                offscreen: 0,
                scale: 1.0,
            })
        }
        fn text(&self, h: &str) -> Result<String, String> { Ok(format!("text-{h}")) }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> {
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.delay_ms));
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> { Ok(true) }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, h: &str) -> Result<String, String> { Ok(h.into()) }
    }

    let child_active = Arc::new(AtomicUsize::new(0));
    let child_max = Arc::new(AtomicUsize::new(0));
    let child_drv: Arc<dyn Driver> = Arc::new(LaneDriver { in_flight: child_active.clone(), max_concurrent: child_max.clone(), delay_ms: 80 });
    let web_active = Arc::new(AtomicUsize::new(0));
    let web_max = Arc::new(AtomicUsize::new(0));
    let web_drv: Arc<dyn Driver> = Arc::new(LaneDriver { in_flight: web_active, max_concurrent: web_max, delay_ms: 80 });

    let child_clone = child_drv.clone();
    let web_clone = web_drv.clone();
    let e = Engine::new(
        Config::default(),
        Drivers {
            web: Some(Box::new(move || Ok(web_clone.clone()))),
            desktop: None,
            isolate: Some(Isolation {
                start: Box::new(move |_| Ok(child_clone.clone())),
                child_enabled: || true,
            }),
            user: None,
        },
    );
    let c1 = e.register(TargetInfo { kind: Kind::Session(Isolate::Child), handle: "notepad".into(), title: "Notepad".into(), app: "notepad.exe".into() });
    let c2 = e.register(TargetInfo { kind: Kind::Session(Isolate::Child), handle: "calc".into(), title: "Calc".into(), app: "calc.exe".into() });
    let t1 = e.register(TargetInfo { kind: Kind::Tab, handle: "tab1".into(), title: "Tab1".into(), app: "https://tab1.test".into() });
    let t2 = e.register(TargetInfo { kind: Kind::Tab, handle: "tab2".into(), title: "Tab2".into(), app: "https://tab2.test".into() });
    let _ = e.tool_observe(1, &json!({"target_id": c1})).unwrap();
    let _ = e.tool_observe(2, &json!({"target_id": c2})).unwrap();
    let _ = e.tool_observe(3, &json!({"target_id": t1})).unwrap();
    let _ = e.tool_observe(4, &json!({"target_id": t2})).unwrap();

    // Two concurrent Child Session targets must serialize strictly (max_concurrent == 1),
    // while web tab executes concurrently with them!
    let t0 = Instant::now();
    std::thread::scope(|sc| {
        let h1 = sc.spawn(|| e.tool_act(1, &json!({"target_id": c1, "steps": [{"op": "click", "id": 1}]})).unwrap());
        let h2 = sc.spawn(|| e.tool_act(2, &json!({"target_id": c2, "steps": [{"op": "click", "id": 1}]})).unwrap());
        let h3 = sc.spawn(|| e.tool_act(3, &json!({"target_id": t1, "steps": [{"op": "click", "id": 1}]})).unwrap());
        assert!(!h1.join().unwrap().is_error);
        assert!(!h2.join().unwrap().is_error);
        assert!(!h3.join().unwrap().is_error);
    });
    assert_eq!(child_max.load(Ordering::SeqCst), 1, "child_lane must serialize concurrent child targets");
    assert!(t0.elapsed() < Duration::from_millis(450), "web tab must not be blocked behind child_lane");

    // Multi-target skill with `parallel: Some("g1")` runs t1 & t2 concurrently (~80ms instead of ~160ms).
    let dir = std::env::temp_dir().join(format!("cua-par-skill-{}", std::process::id()));
    let _ = std::fs::create_dir_all(dir.join("skills"));
    let skill_json = json!({
        "name": "par-two",
        "version": 2,
        "steps": [
            {"op": "click", "target": "t0", "at": "role=btn name=\"Go\"", "parallel": "g1"},
            {"op": "click", "target": "t1", "at": "role=btn name=\"Go\"", "parallel": "g1"}
        ]
    });
    std::fs::write(dir.join("skills").join("par-two.json"), serde_json::to_string(&skill_json).unwrap()).unwrap();
    let w_drv: Arc<dyn Driver> = Arc::new(LaneDriver {
        in_flight: Arc::new(AtomicUsize::new(0)),
        max_concurrent: Arc::new(AtomicUsize::new(0)),
        delay_ms: 90,
    });
    let w_peak = {
        let a = Arc::new(AtomicUsize::new(0));
        let m = Arc::new(AtomicUsize::new(0));
        let d: Arc<dyn Driver> = Arc::new(LaneDriver { in_flight: a, max_concurrent: m.clone(), delay_ms: 90 });
        let _ = w_drv;
        (d, m)
    };
    let dc = w_peak.0.clone();
    let e2 = Engine::with_data_dir(
        Config::default(),
        Drivers { web: Some(Box::new(move || Ok(dc.clone()))), desktop: None, isolate: None, user: None },
        dir.clone(),
        false,
    );
    let st0 = e2.register(TargetInfo { kind: Kind::Tab, handle: "p0".into(), title: "P0".into(), app: "https://p0.test".into() });
    let st1 = e2.register(TargetInfo { kind: Kind::Tab, handle: "p1".into(), title: "P1".into(), app: "https://p1.test".into() });
    let out = crate::skill::tool(
        &e2,
        1,
        None,
        &json!({"action": "run", "name": "par-two", "target_id": st0, "params": {"target_t1": st1}}),
    )
    .unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert_eq!(w_peak.1.load(Ordering::SeqCst), 2, "parallel skill group must run both targets concurrently");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn single_call_multi_target_observe_launch_and_parallel_act() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BatchDriver {
        in_flight: Arc<AtomicUsize>,
        max_concurrent: Arc<AtomicUsize>,
        delay_ms: u64,
        kind: Kind,
        launched: Mutex<Vec<String>>,
    }
    impl Driver for BatchDriver {
        fn list(&self, _filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
            Ok(vec![])
        }
        fn close(&self, _handle: &str) -> Result<(), String> {
            Ok(())
        }
        fn text(&self, handle: &str) -> Result<String, String> {
            Ok(format!("text-{handle}"))
        }
        fn wait(&self, _handle: &str, _cond: &DCond, _timeout: Duration) -> Result<bool, String> {
            Ok(true)
        }
        fn settle(&self, _handle: &str, _timeout: Duration) {}
        fn fingerprint(&self, handle: &str) -> Result<String, String> {
            Ok(format!("fp-{handle}"))
        }
        fn launch(&self, app: &str, _args: &str) -> Result<TargetInfo, String> {
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.delay_ms));
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            let mut l = self.launched.lock().unwrap();
            l.push(app.to_string());
            Ok(TargetInfo { kind: self.kind, handle: format!("h-{}", app), title: app.to_string(), app: app.to_string() })
        }
        fn snapshot(&self, handle: &str, _all: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot {
                title: format!("T-{handle}"),
                location: format!("https://{handle}.test"),
                elements: vec![RawElement {
                    key: "k1".into(),
                    role: Role::Button,
                    name: "Go".into(),
                    value: None,
                    flags: Flags::default(),
                    rect: Rect { x: 10.0, y: 10.0, w: 60.0, h: 24.0 },
                    locator: Some("role=btn name=\"Go\"".into()),
                }],
                offscreen: 0,
                scale: 1.0,
            })
        }
        fn perform(&self, _handle: &str, _action: &DAction) -> Result<(), String> {
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.delay_ms));
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let web_in = Arc::new(AtomicUsize::new(0));
    let web_max = Arc::new(AtomicUsize::new(0));
    let web_drv: Arc<dyn Driver> = Arc::new(BatchDriver {
        in_flight: web_in,
        max_concurrent: web_max.clone(),
        delay_ms: 80,
        kind: Kind::Tab,
        launched: Mutex::new(Vec::new()),
    });
    let child_in = Arc::new(AtomicUsize::new(0));
    let child_max = Arc::new(AtomicUsize::new(0));
    let child_drv: Arc<dyn Driver> = Arc::new(BatchDriver {
        in_flight: child_in,
        max_concurrent: child_max.clone(),
        delay_ms: 80,
        kind: Kind::Session(Isolate::Child),
        launched: Mutex::new(Vec::new()),
    });
    let desk_in = Arc::new(AtomicUsize::new(0));
    let desk_max = Arc::new(AtomicUsize::new(0));
    let desk_drv: Arc<dyn Driver> = Arc::new(BatchDriver {
        in_flight: desk_in,
        max_concurrent: desk_max.clone(),
        delay_ms: 60,
        kind: Kind::Session(Isolate::Desktop),
        launched: Mutex::new(Vec::new()),
    });
    let (w, c, d) = (web_drv.clone(), child_drv.clone(), desk_drv.clone());
    let e = Engine::new(
        Config::default(),
        Drivers {
            web: Some(Box::new(move || Ok(w.clone()))),
            desktop: None,
            isolate: Some(Isolation {
                start: Box::new(move |mode| Ok(if mode == Isolate::Child { c.clone() } else { d.clone() })),
                child_enabled: || true,
            }),
            user: None,
        },
    );

    // 1. Batch launch `apps[]` in parallel on hidden desktop.
    let sess = Session::new(e.clone(), Arc::new(NoOut));
    let launched = e
        .tool_target(&sess, &json!({"action": "isolate", "isolate": "desktop", "apps": ["app1.exe", "app2.exe"]}))
        .unwrap();
    assert!(!launched.is_error);
    assert!(launched.first_text().contains("T-h-app1.exe") && launched.first_text().contains("T-h-app2.exe"));
    assert_eq!(desk_max.load(Ordering::SeqCst), 2, "batch apps[] must launch concurrently");

    // 2. Batch `observe target_ids[]` returns all targets cleanly in order.
    let t1 = e.register(TargetInfo { kind: Kind::Tab, handle: "w1".into(), title: "W1".into(), app: "https://w1.test".into() });
    let t2 = e.register(TargetInfo { kind: Kind::Tab, handle: "w2".into(), title: "W2".into(), app: "https://w2.test".into() });
    let c1 = e.register(TargetInfo { kind: Kind::Session(Isolate::Child), handle: "c1".into(), title: "C1".into(), app: "notepad.exe".into() });
    let c2 = e.register(TargetInfo { kind: Kind::Session(Isolate::Child), handle: "c2".into(), title: "C2".into(), app: "calc.exe".into() });
    let obs = e.tool_observe(1, &json!({"target_ids": [t1, t2, c1]})).unwrap();
    assert!(!obs.is_error);
    let otxt = obs.first_text();
    assert!(otxt.contains("T-w1") && otxt.contains("T-w2") && otxt.contains("T-c1"), "{otxt}");

    // 3. Single-call `act` with `parallel: true` across 2 web tabs + 2 child targets:
    //    web tabs run concurrently (peak == 2) while child targets serialize cleanly via child_lane (peak == 1).
    let act_par = e
        .tool_act(
            1,
            &json!({
                "parallel": true,
                "steps": [
                    {"target_id": t1, "op": "click", "id": 1},
                    {"target_id": t2, "op": "click", "id": 1},
                    {"target_id": c1, "op": "click", "id": 1},
                    {"target_id": c2, "op": "click", "id": 1}
                ]
            }),
        )
        .unwrap();
    assert!(!act_par.is_error, "{}", act_par.first_text());
    assert_eq!(web_max.load(Ordering::SeqCst), 2, "parallel act must run distinct web targets concurrently");
    assert_eq!(child_max.load(Ordering::SeqCst), 1, "parallel act must still serialize child_lane");

    // 4. Sequential multi-target `act` (`parallel: false`) executes cross-target steps in order.
    let act_seq = e
        .tool_act(
            1,
            &json!({
                "target_id": t1,
                "steps": [
                    {"op": "click", "id": 1},
                    {"target_id": t2, "op": "click", "id": 1}
                ]
            }),
        )
        .unwrap();
    assert!(!act_seq.is_error, "{}", act_seq.first_text());
    let stxt = act_seq.first_text();
    assert!(stxt.contains(&format!("[{t1}]")) && stxt.contains(&format!("[{t2}]")), "{stxt}");
}

#[test]
fn batch_scroll_read_auto_scopes_dedups_and_reports_telemetry() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FeedDriver {
        step: AtomicUsize,
        scoped_calls: Mutex<Vec<Pointer>>,
        note: Mutex<Option<String>>,
    }
    impl Driver for FeedDriver {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn close(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot {
                title: "Chat".into(),
                location: "https://chat.test/#room".into(),
                elements: vec![RawElement {
                    key: "k1".into(),
                    role: Role::Link,
                    name: "Room".into(),
                    value: None,
                    flags: Flags::default(),
                    rect: Rect { x: 800.0, y: 400.0, w: 200.0, h: 40.0 },
                    locator: None,
                }],
                offscreen: 0,
                scale: 1.0,
            })
        }
        fn text(&self, _: &str) -> Result<String, String> {
            Ok("SIDEBAR NOISE\nChat 1\nChat 2".into())
        }
        fn text_at(&self, _: &str, at: &Pointer) -> Result<String, String> {
            self.scoped_calls.lock().unwrap().push(at.clone());
            let idx = self.step.load(Ordering::SeqCst);
            Ok(match idx {
                1 => "Today\nmsg 3\n06:46\nда\nmsg 4\nmsg 5".into(),
                2 => "Today\nmsg 1\n06:46\nда\nmsg 2\nmsg 3\n06:46\nда".into(),
                _ => "Today\nmsg 1\n06:46\nда\nmsg 2\nmsg 3\n06:46\nда".into(),
            })
        }
        fn perform(&self, _: &str, action: &DAction) -> Result<(), String> {
            if matches!(action, DAction::Wheel { .. }) {
                let n = self.step.fetch_add(1, Ordering::SeqCst) + 1;
                *self.note.lock().unwrap() = Some(match n {
                    1 => "scroll: y 2400->1200/3600".into(),
                    2 => "scroll: y 1200->0/3600 (at top)".into(),
                    _ => "scroll: no movement (y=0/3600, at top)".into(),
                });
            }
            Ok(())
        }
        fn take_action_note(&self, _: &str) -> Option<String> {
            self.note.lock().unwrap().take()
        }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> { Ok(true) }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> { Ok("fp".into()) }
    }

    let drv = Arc::new(FeedDriver {
        step: AtomicUsize::new(0),
        scoped_calls: Mutex::new(Vec::new()),
        note: Mutex::new(None),
    });
    let d2 = drv.clone();
    let e = Engine::new(
        Config::default(),
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
    );
    let _ = e.driver(Kind::Tab).unwrap();
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Chat".into(), app: "https://chat.test/#room".into() });
    let out = e
        .tool_act(
            1,
            &json!({
                "target_id": id,
                "steps": [
                    {"op": "scroll", "x": 900, "y": 500, "to_y": -1200},
                    {"op": "read", "text": "p1"},
                    {"op": "scroll", "x": 900, "y": 500, "to_y": -1200},
                    {"op": "read", "text": "p2"},
                    {"op": "scroll", "x": 900, "y": 500, "to_y": -1200},
                    {"op": "read", "text": "p3"}
                ]
            }),
        )
        .unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    let txt = out.first_text();
    assert!(!txt.contains("SIDEBAR NOISE"), "scoped read must skip sidebar: {txt}");
    assert!(txt.contains("scroll: y 2400->1200/3600"), "missing scroll telemetry: {txt}");
    assert!(txt.contains("scroll: y 1200->0/3600 (at top)"), "missing top edge telemetry: {txt}");
    assert!(txt.contains("overlapping lines omitted"), "expected upward overlap dedup: {txt}");
    assert!(txt.contains("msg 1\n06:46\nда\nmsg 2"), "repeated short lines in new messages must be preserved: {txt}");
    assert!(txt.contains("read [p3]\n(unchanged)"), "identical read must collapse to (unchanged): {txt}");
    assert_eq!(drv.scoped_calls.lock().unwrap().as_slice(), &[
        Pointer::Pixel(900.0, 500.0),
        Pointer::Pixel(900.0, 500.0),
        Pointer::Pixel(900.0, 500.0),
    ]);
}

#[test]
fn stale_rev_wheel_and_read_fall_back_to_coords_while_click_still_rejects() {
    struct LiveFeed {
        phase: Mutex<u32>,
        actions: Mutex<Vec<DAction>>,
        scoped: Mutex<Vec<Pointer>>,
    }
    impl Driver for LiveFeed {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn close(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            let p = *self.phase.lock().unwrap();
            let els = if p == 0 {
                vec![RawElement {
                    key: "msg-old".into(),
                    role: Role::Link,
                    name: "Alice".into(),
                    value: None,
                    flags: Flags::default(),
                    rect: Rect { x: 800.0, y: 460.0, w: 200.0, h: 40.0 },
                    locator: None,
                }]
            } else {
                vec![RawElement {
                    key: "msg-new".into(),
                    role: Role::Link,
                    name: "Bob".into(),
                    value: None,
                    flags: Flags::default(),
                    rect: Rect { x: 800.0, y: 520.0, w: 200.0, h: 40.0 },
                    locator: None,
                }]
            };
            Ok(RawSnapshot { title: "Feed".into(), location: "https://chat.test/room".into(), elements: els, offscreen: 0, scale: 1.0 })
        }
        fn text(&self, _: &str) -> Result<String, String> { Ok("full".into()) }
        fn text_at(&self, _: &str, at: &Pointer) -> Result<String, String> {
            self.scoped.lock().unwrap().push(at.clone());
            Ok("scoped feed".into())
        }
        fn perform(&self, _: &str, a: &DAction) -> Result<(), String> {
            self.actions.lock().unwrap().push(a.clone());
            Ok(())
        }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> { Ok(true) }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> { Ok("fp".into()) }
    }

    let drv = Arc::new(LiveFeed { phase: Mutex::new(0), actions: Mutex::new(Vec::new()), scoped: Mutex::new(Vec::new()) });
    let d2 = drv.clone();
    let e = Engine::new(
        Config::default(),
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
    );
    let _ = e.driver(Kind::Tab).unwrap();
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Feed".into(), app: "https://chat.test/room".into() });
    e.tool_observe(1, &json!({"target_id": id})).unwrap();

    // Advance DOM on same URL so [1] ("Alice") disappears.
    *drv.phase.lock().unwrap() = 1;

    // Click with stale rev=1 still rejects cleanly.
    let click_err = e.tool_act(1, &json!({"target_id": id, "rev": 1, "steps": [{"op": "click", "id": 1}]}));
    assert!(click_err.is_err(), "stale click must still reject");

    // Wheel + read with stale rev=1 fall back to [1]'s center (900, 480) instead of failing.
    let ok = e
        .tool_act(
            1,
            &json!({
                "target_id": id,
                "rev": 1,
                "steps": [
                    {"op": "scroll", "id": 1, "to_y": -1000},
                    {"op": "read", "id": 1, "text": "pane"}
                ]
            }),
        )
        .unwrap();
    assert!(!ok.is_error, "{}", ok.first_text());
    assert!(matches!(
        drv.actions.lock().unwrap().as_slice(),
        [DAction::Wheel { at: Some(Pointer::Pixel(x, y)), .. }] if (*x - 900.0).abs() < 1.0 && (*y - 480.0).abs() < 1.0
    ));
    assert!(matches!(
        drv.scoped.lock().unwrap().as_slice(),
        [Pointer::Pixel(x, y)] if (*x - 900.0).abs() < 1.0 && (*y - 480.0).abs() < 1.0
    ));
}

#[test]
fn wait_for_timeout_only_and_scoped_observe_text_and_spa_open_and_fast_crop() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct SpaDriver {
        hydrated: AtomicBool,
        capture_calls: AtomicUsize,
        scoped_calls: Mutex<Vec<Pointer>>,
    }
    impl Driver for SpaDriver {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn open_url(&self, url: &str) -> Result<TargetInfo, String> {
            Ok(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "SPA".into(), app: url.into() })
        }
        fn close(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            let els = if self.hydrated.load(Ordering::SeqCst) {
                vec![RawElement {
                    key: "chat-pane".into(),
                    role: Role::Button,
                    name: "Admin Chat".into(),
                    value: None,
                    flags: Flags::default(),
                    rect: Rect { x: 600.0, y: 100.0, w: 400.0, h: 600.0 },
                    locator: None,
                }]
            } else {
                Vec::new()
            };
            Ok(RawSnapshot { title: "SPA".into(), location: "https://spa.test/".into(), elements: els, offscreen: 0, scale: 1.0 })
        }
        fn text(&self, _: &str) -> Result<String, String> {
            if self.hydrated.load(Ordering::SeqCst) {
                Ok("sidebar\nline A\ntarget keyword here\nline B\nfooter".into())
            } else {
                Ok(String::new())
            }
        }
        fn text_at(&self, _: &str, at: &Pointer) -> Result<String, String> {
            self.scoped_calls.lock().unwrap().push(at.clone());
            Ok(format!("scoped:{at:?}"))
        }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> { Ok(()) }
        fn wait(&self, _: &str, cond: &DCond, _: Duration) -> Result<bool, String> {
            if matches!(cond, DCond::Changed(_)) {
                self.hydrated.store(true, Ordering::SeqCst);
                return Ok(true);
            }
            Ok(true)
        }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> { Ok("fp0".into()) }
        fn capture(&self, _: &str) -> Result<Frame, String> {
            self.capture_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Frame { width: 10, height: 10, bgra: vec![0; 400] })
        }
        fn capture_crop_encoded(&self, _: &str, _: Option<crate::vision::Region>, _: u32) -> Option<Result<EncodedCrop, String>> {
            Some(Ok(EncodedCrop {
                data_b64: "AAAA".into(),
                byte_len: 3,
                mime: "image/jpeg",
                tx: 0,
                ty: 0,
                tw: 1712,
                th: 1187,
                out_w: 1280,
                out_h: 887,
            }))
        }
    }

    let drv = Arc::new(SpaDriver {
        hydrated: AtomicBool::new(false),
        capture_calls: AtomicUsize::new(0),
        scoped_calls: Mutex::new(Vec::new()),
    });
    let d2 = drv.clone();
    let e = Engine::new(
        Config::default(),
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
    );
    struct NoopOut;
    impl crate::session::Outbox for NoopOut {
        fn send(&self, _: Value) {}
    }
    let sess = Session::new(e.clone(), Arc::new(NoopOut));

    // 1. open_url(read=true) waits for empty SPA to hydrate instead of returning 0 elements.
    let opened = e.tool_target(&sess, &json!({"action": "open_url", "url": "https://spa.test/", "read": true})).unwrap();
    assert!(opened.first_text().contains("(1 elements)") && opened.first_text().contains("target keyword here"), "{}", opened.first_text());

    let id = opened.first_text().split_whitespace().next().unwrap().to_string();

    // 2. wait_for with only timeout_ms settles cleanly instead of returning a validation error.
    let ws = e.tool_act(sess.id, &json!({"target_id": id, "steps": [{"op": "wait_for", "timeout_ms": 20}]})).unwrap();
    assert!(!ws.is_error, "{}", ws.first_text());

    // 3. observe(mode="text", find=...) supports x,y pixel scope, element name scope, and text filter.
    let t_xy = e.tool_observe(sess.id, &json!({"target_id": id, "mode": "text", "find": "900,500"})).unwrap();
    assert!(t_xy.first_text().contains("Pixel(900.0, 500.0)"), "{}", t_xy.first_text());
    let t_el = e.tool_observe(sess.id, &json!({"target_id": id, "mode": "text", "find": "Admin Chat"})).unwrap();
    assert!(t_el.first_text().contains("Key(\"chat-pane\")"), "{}", t_el.first_text());
    let t_sub = e.tool_observe(sess.id, &json!({"target_id": id, "mode": "text", "find": "keyword"})).unwrap();
    assert!(t_sub.first_text().contains("target keyword here"), "{}", t_sub.first_text());

    // 4. vision(mode="crop") takes the direct encoded path without falling back to capture().
    let crop = e.tool_vision(&json!({"target_id": id, "mode": "crop"})).unwrap();
    assert!(!crop.is_error && crop.first_text().contains("1712x1187 -> 1280x887 (3 bytes jpeg)"), "{}", crop.first_text());
    assert_eq!(drv.capture_calls.load(Ordering::SeqCst), 0, "fast encoded crop must bypass PNG capture()");
    sess.close();
}

#[test]
fn scroll_only_act_scopes_new_text_away_from_live_sidebar_chatter() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct NoisySidebarChat {
        calls: AtomicUsize,
    }
    impl Driver for NoisySidebarChat {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn close(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot { title: "Chat".into(), location: "https://chat.test/#1".into(), elements: Vec::new(), offscreen: 0, scale: 1.0 })
        }
        fn text(&self, _: &str) -> Result<String, String> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 { Ok("sidebar old".into()) } else { Ok("sidebar freyas is typing...\nchat msg 2".into()) }
        }
        fn text_at(&self, _: &str, _: &Pointer) -> Result<String, String> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 { Ok("chat msg 1".into()) } else { Ok("chat msg 1\nchat msg 2".into()) }
        }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> { Ok(()) }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> { Ok(true) }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> { Ok("fp".into()) }
    }

    let drv = Arc::new(NoisySidebarChat { calls: AtomicUsize::new(0) });
    let d2 = drv.clone();
    let e = Engine::new(
        Config::default(),
        Drivers { web: Some(Box::new(move || Ok(d2.clone() as Arc<dyn Driver>))), desktop: None, isolate: None, user: None },
    );
    let _ = e.driver(Kind::Tab).unwrap();
    let id = e.register(TargetInfo { kind: Kind::Tab, handle: "h1".into(), title: "Chat".into(), app: "https://chat.test/#1".into() });
    let out = e
        .tool_act(1, &json!({"target_id": id, "steps": [{"op": "scroll", "x": 900, "y": 500, "to_y": -600}]}))
        .unwrap();
    let txt = out.first_text();
    assert!(txt.contains("new text: chat msg 2"), "scoped new text should show pane update: {txt}");
    assert!(!txt.contains("freyas is typing"), "sidebar chatter must not leak into scroll new text: {txt}");
}

#[test]
fn pixel_first_wait_settle_sleeps_full_duration_instead_of_exiting_early() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct PixelOnlyWin {
        settle_calls: AtomicUsize,
    }
    impl Driver for PixelOnlyWin {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn close(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot { title: "Game".into(), location: String::new(), elements: Vec::new(), offscreen: 0, scale: 1.0 })
        }
        fn text(&self, _: &str) -> Result<String, String> { Ok(String::new()) }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> { Ok(()) }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> { Ok(true) }
        fn settle(&self, _: &str, _: Duration) {
            self.settle_calls.fetch_add(1, Ordering::SeqCst);
        }
        fn fingerprint(&self, _: &str) -> Result<String, String> { Ok("fp".into()) }
    }

    let drv = Arc::new(PixelOnlyWin { settle_calls: AtomicUsize::new(0) });
    let e = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(drv.clone()), isolate: None, user: None },
        |_| None,
    );
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Game".into(), app: "game.exe".into() });
    let t0 = Instant::now();
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "wait_for", "timeout_ms": 220}]})).unwrap();
    let elapsed = t0.elapsed();
    assert!(!out.is_error, "{}", out.first_text());
    assert!(elapsed >= Duration::from_millis(190), "pixel-first wait_for(220ms) returned too early: {elapsed:?}");
    assert_eq!(drv.settle_calls.load(Ordering::SeqCst), 0, "pixel-first WaitSettle must not call early-exit UIA settle()");
}

#[test]
fn pixel_first_diff_reports_ambient_only_and_continuous_3d_animation_cleanly() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn solid_frame(w: u32, h: u32, bgr: [u8; 3]) -> Frame {
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for px in bgra.chunks_exact_mut(4) {
            px[0] = bgr[0];
            px[1] = bgr[1];
            px[2] = bgr[2];
            px[3] = 255;
        }
        Frame { width: w, height: h, bgra }
    }
    fn paint(f: &mut Frame, x0: u32, y0: u32, rw: u32, rh: u32, bgr: [u8; 3]) {
        for y in y0..(y0 + rh).min(f.height) {
            for x in x0..(x0 + rw).min(f.width) {
                let i = ((y * f.width + x) * 4) as usize;
                f.bgra[i] = bgr[0];
                f.bgra[i + 1] = bgr[1];
                f.bgra[i + 2] = bgr[2];
            }
        }
    }

    struct ScriptedFrames {
        frames: Vec<Frame>,
        idx: AtomicUsize,
    }
    impl Driver for ScriptedFrames {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn close(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot { title: "Game".into(), location: String::new(), elements: Vec::new(), offscreen: 0, scale: 1.0 })
        }
        fn text(&self, _: &str) -> Result<String, String> { Ok(String::new()) }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> { Ok(()) }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> { Ok(true) }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> { Ok("fp".into()) }
        fn capture(&self, _: &str) -> Result<Frame, String> {
            let i = self.idx.fetch_add(1, Ordering::SeqCst);
            Ok(self.frames[i.min(self.frames.len() - 1)].clone())
        }
    }

    // 1. Ambient-only sliding solid object (>3% changed, only leading/trailing edges move in 55ms).
    let f0 = solid_frame(320, 200, [20, 20, 20]);
    let mut f1 = f0.clone();
    paint(&mut f1, 20, 20, 80, 60, [200, 100, 50]);
    let mut f2 = f0.clone();
    paint(&mut f2, 28, 20, 80, 60, [200, 100, 50]);
    let drv = Arc::new(ScriptedFrames { frames: vec![f0.clone(), f1, f2], idx: AtomicUsize::new(0) });
    let e = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(drv), isolate: None, user: None },
        |_| None,
    );
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Game".into(), app: "game.exe".into() });
    let out = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "click", "x": 10, "y": 10}]})).unwrap();
    assert!(out.first_text().contains("pixel: no visual change (ambient animation)"), "{}", out.first_text());

    // 2. Fullscreen continuous 3D animation (>=35% tiles moving in 55ms) with sparse residual trail.
    let mut g1 = f0.clone();
    paint(&mut g1, 0, 0, 320, 112, [60, 110, 180]);
    paint(&mut g1, 40, 160, 24, 16, [140, 140, 140]);
    let mut g2 = f0.clone();
    paint(&mut g2, 0, 8, 320, 112, [180, 110, 60]);
    paint(&mut g2, 40, 160, 24, 16, [140, 140, 140]);
    let drv2 = Arc::new(ScriptedFrames { frames: vec![f0, g1, g2], idx: AtomicUsize::new(0) });
    let e2 = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(drv2), isolate: None, user: None },
        |_| None,
    );
    let id2 = e2.register(TargetInfo { kind: Kind::Window, handle: "h2".into(), title: "Game".into(), app: "game.exe".into() });
    let out2 = e2.tool_act(1, &json!({"target_id": id2, "steps": [{"op": "click", "x": 10, "y": 10}]})).unwrap();
    assert!(out2.first_text().contains("pixel: continuous animation"), "{}", out2.first_text());
    assert!(out2.first_text().contains("vision crop"), "{}", out2.first_text());
}

#[test]
fn warp_click_is_refused_while_game_is_in_front_and_delivered_when_clear() {
    let win = Fake::new();
    let blocked = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(win.clone()), isolate: None, user: None },
        |_| Some("cs2.exe is in front".into()),
    );
    let id = blocked.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    let refused = blocked
        .tool_act(1, &json!({"target_id": id, "steps": [{"op": "click", "x": 100, "y": 100, "key": "warp"}]}))
        .unwrap();
    assert!(refused.is_error && refused.first_text().contains("refused focus-risking action"), "{}", refused.first_text());
    assert!(win.actions.lock().unwrap().is_empty(), "blocked warp click must not reach the driver");

    // Plain left click (warp=false) stays allowed in background.
    let plain = blocked
        .tool_act(1, &json!({"target_id": id, "steps": [{"op": "click", "x": 100, "y": 100}]}))
        .unwrap();
    assert!(!plain.is_error, "{}", plain.first_text());

    // When no game/fullscreen app is in front, warp click delivers warp=true to the desktop driver.
    let win2 = Fake::new();
    let clear = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(win2.clone()), isolate: None, user: None },
        |_| None,
    );
    let id2 = clear.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Login".into(), app: "fake.exe".into() });
    let ok = clear
        .tool_act(1, &json!({"target_id": id2, "steps": [{"op": "click", "x": 120, "y": 240, "key": "warp"}]}))
        .unwrap();
    assert!(!ok.is_error, "{}", ok.first_text());
    assert!(
        matches!(
            win2.actions.lock().unwrap().as_slice(),
            [DAction::Click { at: Pointer::Pixel(120.0, 240.0), button: Button::Left, count: 1, warp: true, .. }]
        ),
        "{:?}",
        win2.actions.lock().unwrap()
    );
}

#[test]
fn batched_mouse_down_keeps_wait_settle_holding_full_duration() {
    let child = Fake::isolated(Isolate::Child, "Editor");
    let c2 = child.clone();
    let e = Engine::with_foreground_blocker(
        Config::default(),
        Drivers {
            web: None,
            desktop: None,
            isolate: Some(Isolation {
                start: Box::new(move |mode| {
                    assert_eq!(mode, Isolate::Child);
                    Ok(c2.clone() as Arc<dyn Driver>)
                }),
                child_enabled: || true,
            }),
            user: None,
        },
        |_| None,
    );
    // Open an isolated child target that HAS UIA elements (not pixel_first!).
    let open = e.tool_target(&Session::new(e.clone(), Arc::new(DummyOut)), &json!({"action": "isolate", "app": "ed.exe", "isolate": "child"})).unwrap();
    let id = open.first_text().split_whitespace().next().unwrap().to_string();
    let t0 = Instant::now();
    // Click + MouseDown get batched by run_batched; WaitSettle must still observe held_mouse=true.
    let out = e
        .tool_act(
            1,
            &json!({
                "target_id": id,
                "steps": [
                    {"op": "click", "x": 10, "y": 10},
                    {"op": "mouse_down", "x": 20, "y": 20},
                    {"op": "wait_for", "timeout_ms": 200},
                    {"op": "mouse_up", "x": 20, "y": 20}
                ]
            }),
        )
        .unwrap();
    let elapsed = t0.elapsed();
    assert!(!out.is_error, "{}", out.first_text());
    assert!(elapsed >= Duration::from_millis(170), "batched mouse_down + wait_for(200) exited early: {elapsed:?}");
}

#[test]
fn act_and_vision_report_factual_os_delivery_and_user_interference() {
    struct TelemetryDriver {
        states: Mutex<std::collections::VecDeque<DesktopState>>,
        notes: Mutex<std::collections::VecDeque<String>>,
        frame: Frame,
    }
    impl Driver for TelemetryDriver {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> {
            Ok(vec![])
        }
        fn close(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot {
                title: "Fortnite".into(),
                location: "FortniteClient-Win64-Shipping.exe".into(),
                elements: vec![],
                offscreen: 0,
                scale: 1.0,
            })
        }
        fn text(&self, _: &str) -> Result<String, String> {
            Ok(String::new())
        }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> {
            Ok(())
        }
        fn take_action_note(&self, _: &str) -> Option<String> {
            self.notes.lock().unwrap().pop_front()
        }
        fn desktop_state(&self, _: &str) -> Option<DesktopState> {
            self.states.lock().unwrap().pop_front()
        }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> {
            Ok(true)
        }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> {
            Ok("fp".into())
        }
        fn capture(&self, _: &str) -> Result<Frame, String> {
            Ok(self.frame.clone())
        }
    }

    let mk = |target_is_fg: bool, fg_hwnd: isize, fg_app: &str, last_input_tick: u32, now_tick: u32, cursor: (i32, i32)| DesktopState {
        target_is_fg,
        fg_hwnd,
        fg_app: fg_app.into(),
        target_hwnd: 0xc0b04,
        target_minimized: false,
        target_visible: true,
        last_input_tick,
        now_tick,
        cursor: Some(cursor),
    };

    // Scenario A: Quiet background delivery, then human input happens BEFORE vision(crop) (e.g. user cancels menu).
    let drv = Arc::new(TelemetryDriver {
        states: Mutex::new(std::collections::VecDeque::from([
            mk(false, 0x1111, "chrome.exe", 10_000, 15_000, (500, 500)),          // act before
            mk(false, 0x1111, "chrome.exe", 10_000, 15_120, (500, 500)),          // act after (quiet)
            mk(false, 0x1111, "chrome.exe", 10_000, 15_300, (500, 500)),          // vision #1 (still quiet)
            mk(true, 0xc0b04, "FortniteClient-Win64-Shipping.exe", 15_900, 16_050, (820, 610)), // vision #2 (user interacted!)
        ])),
        notes: Mutex::new(std::collections::VecDeque::from(["post_key(Escape->0xc0b04)".into()])),
        frame: Frame { width: 64, height: 64, bgra: vec![40; 64 * 64 * 4] },
    });
    let e = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(drv), isolate: None, user: None },
        |_| None,
    );
    let id = e.register(TargetInfo {
        kind: Kind::Window,
        handle: "h1".into(),
        title: "Fortnite".into(),
        app: "FortniteClient-Win64-Shipping.exe".into(),
    });
    let act1 = e.tool_act(1, &json!({"target_id": id, "steps": [{"op": "key", "key": "Escape"}]})).unwrap();
    let t1 = act1.first_text();
    assert!(t1.contains("os: win=bg(fg=chrome.exe) | delivered: #1 post_key(Escape->0xc0b04)"), "{t1}");
    assert!(!t1.contains("USER_INPUT"), "quiet act must not claim user input: {t1}");

    let v1 = e.tool_vision(&json!({"target_id": id, "mode": "crop"})).unwrap();
    let vt1 = v1.first_text();
    assert!(vt1.contains("os: win=bg(fg=chrome.exe) | no hw input since last act"), "{vt1}");

    let v2 = e.tool_vision(&json!({"target_id": id, "mode": "crop"})).unwrap();
    let vt2 = v2.first_text();
    assert!(vt2.contains("os: win=fg | USER_INPUT since last act"), "{vt2}");
    assert!(vt2.contains("hw input 150ms ago"), "{vt2}");
    assert!(vt2.contains("fg:chrome.exe->FortniteClient-Win64-Shipping.exe"), "{vt2}");

    // Scenario B: Human interacts DURING act (e.g. user presses Escape/moves mouse during wait_for).
    let drv2 = Arc::new(TelemetryDriver {
        states: Mutex::new(std::collections::VecDeque::from([
            mk(false, 0x1111, "chrome.exe", 20_000, 22_000, (500, 500)),
            mk(true, 0xc0b04, "FortniteClient-Win64-Shipping.exe", 22_180, 22_205, (810, 620)),
        ])),
        notes: Mutex::new(std::collections::VecDeque::from(["post_key(Escape->0xc0b04)".into()])),
        frame: Frame { width: 64, height: 64, bgra: vec![40; 64 * 64 * 4] },
    });
    let e2 = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(drv2), isolate: None, user: None },
        |_| None,
    );
    let id2 = e2.register(TargetInfo {
        kind: Kind::Window,
        handle: "h1".into(),
        title: "Fortnite".into(),
        app: "FortniteClient-Win64-Shipping.exe".into(),
    });
    let act2 = e2.tool_act(1, &json!({"target_id": id2, "steps": [{"op": "key", "key": "Escape"}]})).unwrap();
    let t2 = act2.first_text();
    assert!(t2.contains("os: win=bg->fg(fg:chrome.exe->FortniteClient-Win64-Shipping.exe)"), "{t2}");
    assert!(t2.contains("delivered: #1 post_key(Escape->0xc0b04)"), "{t2}");
    assert!(t2.contains("USER_INPUT during act (hw input 25ms ago, cursor 500,500->810,620, fg changed)"), "{t2}");

    // Scenario C: User is active in ANOTHER foreground window while target stays backgrounded.
    let drv3 = Arc::new(TelemetryDriver {
        states: Mutex::new(std::collections::VecDeque::from([
            mk(false, 0x2222, "chrome.exe", 30_000, 31_000, (100, 100)),
            mk(false, 0x2222, "chrome.exe", 31_050, 31_100, (100, 100)),
            mk(false, 0x2222, "chrome.exe", 31_400, 31_500, (100, 100)),
        ])),
        notes: Mutex::new(std::collections::VecDeque::from(["post_mouse(10,10->0xc0b04)".into()])),
        frame: Frame { width: 64, height: 64, bgra: vec![40; 64 * 64 * 4] },
    });
    let e3 = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(drv3), isolate: None, user: None },
        |_| None,
    );
    let id3 = e3.register(TargetInfo {
        kind: Kind::Window,
        handle: "h1".into(),
        title: "Terminal".into(),
        app: "WindowsTerminal.exe".into(),
    });
    let act3 = e3.tool_act(1, &json!({"target_id": id3, "steps": [{"op": "click", "x": 10, "y": 10}]})).unwrap();
    let t3 = act3.first_text();
    assert!(t3.contains("user active in chrome.exe (hw input 50ms ago)"), "{t3}");
    assert!(!t3.contains("USER_INPUT"), "background activity in another fg app should not false-alarm: {t3}");
    let v3 = e3.tool_vision(&json!({"target_id": id3, "mode": "crop"})).unwrap();
    let vt3 = v3.first_text();
    assert!(vt3.contains("user active in chrome.exe since last act"), "{vt3}");
}

#[test]
fn failing_batch_auto_releases_held_mouse_button() {
    struct RecordMouseDriver {
        actions: Mutex<Vec<DAction>>,
    }
    impl Driver for RecordMouseDriver {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> {
            Ok(vec![])
        }
        fn close(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot { title: "App".into(), location: String::new(), elements: vec![], offscreen: 0, scale: 1.0 })
        }
        fn text(&self, _: &str) -> Result<String, String> {
            Ok(String::new())
        }
        fn perform(&self, _: &str, action: &DAction) -> Result<(), String> {
            self.actions.lock().unwrap().push(action.clone());
            Ok(())
        }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> {
            Ok(false)
        }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> {
            Ok("fp".into())
        }
        fn alive(&self, _: &str) -> bool {
            true
        }
    }

    let drv = Arc::new(RecordMouseDriver { actions: Mutex::new(Vec::new()) });
    let e = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(drv.clone()), isolate: None, user: None },
        |_| None,
    );
    let id = e.register(TargetInfo {
        kind: Kind::Window,
        handle: "h1".into(),
        title: "App".into(),
        app: "app.exe".into(),
    });
    let out = e
        .tool_act(
            1,
            &json!({
                "target_id": id,
                "steps": [
                    {"op": "mouse_down", "x": 40, "y": 50, "text": "right", "key": "Shift+warp"},
                    {"op": "assert", "expect": "text:never-there"}
                ]
            }),
        )
        .unwrap();
    assert!(out.is_error, "expected step 2 assertion failure");
    let acts = drv.actions.lock().unwrap().clone();
    assert_eq!(acts.len(), 2, "{acts:?}");
    assert!(matches!(acts[0], DAction::MouseDown { button: crate::steps::Button::Right, warp: true, .. }));
    assert!(matches!(acts[1], DAction::MouseUp { button: crate::steps::Button::Right, warp: true, .. }));
}

struct DummyOut;
impl crate::session::Outbox for DummyOut {
    fn send(&self, _: Value) {}
}

#[test]
fn act_zero_timeout_skips_post_step_settle() {
    let (drv, e, id) = round_trips();
    let out = e
        .tool_act(
            1,
            &json!({
                "target_id": id,
                "steps": [
                    {"op": "click", "id": 3, "timeout_ms": 0},
                    {"op": "click", "id": 1, "timeout_ms": 100}
                ]
            }),
        )
        .unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert_eq!(drv.take(), ["perform_settle None", "perform_settle Some(100)"]);
}

#[test]
fn act_supports_conditional_if_text_optional_and_repeat_until_in_one_call() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct FeedDriver {
        scrolls: AtomicUsize,
        accepted_cookies: AtomicBool,
        clicked_target: AtomicBool,
    }
    impl Driver for FeedDriver {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> {
            Ok(Vec::new())
        }
        fn close(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            let mut els = Vec::new();
            if !self.accepted_cookies.load(Ordering::SeqCst) {
                els.push(RawElement {
                    key: "cookie".into(),
                    role: Role::Button,
                    name: "Accept cookies".into(),
                    value: None,
                    flags: Flags::default(),
                    rect: Rect { x: 10.0, y: 10.0, w: 100.0, h: 30.0 },
                    locator: None,
                });
            }
            if self.scrolls.load(Ordering::SeqCst) >= 3 {
                els.push(RawElement {
                    key: "buy".into(),
                    role: Role::Button,
                    name: "Buy Floor Lamp".into(),
                    value: None,
                    flags: Flags::default(),
                    rect: Rect { x: 10.0, y: 120.0, w: 120.0, h: 32.0 },
                    locator: None,
                });
            }
            Ok(RawSnapshot {
                title: "Catalog".into(),
                location: "https://shop.test/catalog".into(),
                elements: els,
                offscreen: 0,
                scale: 1.0,
            })
        }
        fn text(&self, _: &str) -> Result<String, String> {
            let n = self.scrolls.load(Ordering::SeqCst);
            let banner = if self.accepted_cookies.load(Ordering::SeqCst) { "" } else { "We use cookies\n" };
            if n >= 3 {
                Ok(format!("{banner}Page {n}\nFloor Lamp $49"))
            } else {
                Ok(format!("{banner}Page {n}\nDesk Chair $99"))
            }
        }
        fn perform(&self, _: &str, a: &DAction) -> Result<(), String> {
            match a {
                DAction::Click { at: Pointer::Key(k), .. } if k == "cookie" => {
                    self.accepted_cookies.store(true, Ordering::SeqCst);
                }
                DAction::Click { at: Pointer::Key(k), .. } if k == "buy" => {
                    self.clicked_target.store(true, Ordering::SeqCst);
                }
                DAction::Wheel { .. } => {
                    self.scrolls.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
            Ok(())
        }
        fn wait(&self, h: &str, c: &DCond, _: Duration) -> Result<bool, String> {
            match c {
                DCond::Text(t) => Ok(self.text(h)?.to_lowercase().contains(&t.to_lowercase())),
                DCond::NoText(t) => Ok(!self.text(h)?.to_lowercase().contains(&t.to_lowercase())),
                _ => Ok(false),
            }
        }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> {
            Ok(format!("{}", self.scrolls.load(Ordering::SeqCst)))
        }
    }

    let drv = Arc::new(FeedDriver {
        scrolls: AtomicUsize::new(0),
        accepted_cookies: AtomicBool::new(false),
        clicked_target: AtomicBool::new(false),
    });
    let drv_c = drv.clone();
    let e = Engine::with_foreground_blocker(
        Config::default(),
        Drivers {
            web: Some(Box::new(move || Ok(drv_c.clone() as Arc<dyn Driver>))),
            desktop: None,
            isolate: None,
            user: None,
        },
        |_| None,
    );
    let _ = e.driver(Kind::Tab).unwrap();
    let id = e.register(TargetInfo {
        kind: Kind::Tab,
        handle: "t1".into(),
        title: "Catalog".into(),
        app: "https://shop.test/catalog".into(),
    });

    let out = e
        .tool_act(
            1,
            &json!({
                "target_id": id,
                "steps": [
                    {"op": "click", "name": "Accept cookies", "if_text": "cookies", "optional": true, "timeout_ms": 0},
                    {"op": "click", "name": "Accept cookies", "if_text": "cookies", "timeout_ms": 50},
                    {"op": "click", "name": "Missing Promo Close", "optional": true, "timeout_ms": 20},
                    {"op": "scroll", "y": 600, "repeat": 8, "until": "text:Floor Lamp", "timeout_ms": 0},
                    {"op": "scroll", "y": 600, "repeat": 5, "until": "text:Floor Lamp", "timeout_ms": 0},
                    {"op": "click", "name": "Buy Floor Lamp", "timeout_ms": 0}
                ]
            }),
        )
        .unwrap();
    assert!(!out.is_error, "{}", out.first_text());
    assert!(out.first_text().starts_with("done 6/6\n"), "{}", out.first_text());
    assert!(drv.accepted_cookies.load(Ordering::SeqCst));
    assert_eq!(drv.scrolls.load(Ordering::SeqCst), 3, "repeat+until should stop at 3 scrolls and short-circuit the second loop at 0");
    assert!(drv.clicked_target.load(Ordering::SeqCst));
    assert!(out.first_text().contains("step 2: skipped (condition false)"), "{}", out.first_text());
    assert!(out.first_text().contains("step 3: skipped optional"), "{}", out.first_text());
    assert!(out.first_text().contains("step 4: until met after 3 repeats"), "{}", out.first_text());
    assert!(out.first_text().contains("step 5: until already met (0 repeats)"), "{}", out.first_text());
}

#[test]
fn optional_step_never_swallows_focus_or_security_refusals() {
    let win = Fake::new();
    let blocked = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(win), isolate: None, user: None },
        |_| Some("cs2.exe is in front".into()),
    );
    let id = blocked.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "App".into(), app: "app.exe".into() });
    let out = blocked
        .tool_act(
            1,
            &json!({
                "target_id": id,
                "steps": [{"op": "click", "x": 50, "y": 50, "key": "warp", "optional": true}]
            }),
        )
        .unwrap();
    assert!(out.is_error && out.first_text().contains("refused focus-risking action"), "{}", out.first_text());
}

#[test]
fn observe_auto_summarizes_pixel_only_targets_and_deduplicates_unchanged_frames() {
    struct CanvasWin;
    impl Driver for CanvasWin {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> { Ok(Vec::new()) }
        fn close(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot { title: "Custom".into(), location: String::new(), elements: Vec::new(), offscreen: 0, scale: 1.0 })
        }
        fn text(&self, _: &str) -> Result<String, String> { Ok(String::new()) }
        fn perform(&self, _: &str, _: &DAction) -> Result<(), String> { Ok(()) }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> { Ok(false) }
        fn settle(&self, _: &str, _: Duration) {}
        fn fingerprint(&self, _: &str) -> Result<String, String> { Ok("fp".into()) }
        fn capture(&self, _: &str) -> Result<Frame, String> {
            let (w, h) = (320u32, 180u32);
            let mut bgra = vec![240u8; (w * h * 4) as usize];
            for y in 60..96 {
                for x in 40..140 {
                    let i = ((y * w + x) * 4) as usize;
                    bgra[i] = 40;
                    bgra[i + 1] = 80;
                    bgra[i + 2] = 200;
                    bgra[i + 3] = 255;
                }
            }
            Ok(Frame { width: w, height: h, bgra })
        }
    }

    let e = Engine::with_foreground_blocker(
        Config::default(),
        Drivers { web: None, desktop: Some(Arc::new(CanvasWin)), isolate: None, user: None },
        |_| None,
    );
    let id = e.register(TargetInfo { kind: Kind::Window, handle: "h1".into(), title: "Custom".into(), app: "custom.exe".into() });
    let first = e.tool_observe(1, &json!({"target_id": id})).unwrap();
    assert!(first.first_text().contains("pixel boxes (act x,y):"), "{}", first.first_text());
    let second = e.tool_observe(1, &json!({"target_id": id})).unwrap();
    assert!(second.first_text().contains("pixels: unchanged"), "{}", second.first_text());
    let forced = e.tool_observe(1, &json!({"target_id": id, "mode": "full"})).unwrap();
    assert!(forced.first_text().contains("pixel boxes (act x,y):"), "{}", forced.first_text());
}

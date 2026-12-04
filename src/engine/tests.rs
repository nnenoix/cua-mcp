//! Engine behavior against a scripted fake driver.

use std::sync::Mutex;

use serde_json::json;

use super::*;
use crate::config::{Config, Isolate};
use crate::model::{Flags, RawElement, Rect, Role};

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
    /// Remove this element on the first action aimed at it.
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
            finds: Mutex::new(Vec::new()),
        }
    }

    fn find(&self, key: &str) -> Option<FakeEl> {
        self.els.lock().unwrap().iter().find(|e| e.key == key).cloned()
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
        let mut late = self.late.lock().unwrap();
        match late.take() {
            Some((0, el)) => self.els.lock().unwrap().push(el),
            Some((n, el)) => *late = Some((n - 1, el)),
            None => {}
        }
        let els = self.els.lock().unwrap();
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
                    flags: if e.checked { Flags(Flags::CHECKED) } else { Flags::default() },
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
            els.retain(|e| Some(e.key) != target);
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
    assert!(out.first_text().starts_with("step 1/2 click failed: expect not met within 10ms"), "{}", out.first_text());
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

    // 3. Interactive (non-read) tabs in same session stay distinct (3 open), then trim to 2 on session_closed.
    let mut ids = Vec::new();
    for i in 1..=3 {
        let out = e.call(&s1, "target", &json!({"action": "open_url", "browser": "user", "url": format!("https://site{i}.example/")}));
        assert!(!out.is_error, "{}", out.first_text());
        ids.push(out.first_text().split_whitespace().next().unwrap().to_string());
    }
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 3, "active non-read tabs must stay distinct: {ids:?}");
    e.session_closed(s1.id);
    let agent_tabs_after_close = drv.tabs.lock().unwrap().keys().filter(|k| k.starts_with("agent-")).count();
    assert_eq!(agent_tabs_after_close, 2, "session_closed must trim excess agent tabs to user_tab_pool=2");
    // Surviving warm-pool tabs move out of closed session's `cua #<s1>` group into idle `cua`.
    for (h, g) in drv.groups.lock().unwrap().iter() {
        if drv.tabs.lock().unwrap().contains_key(h) {
            assert_eq!(g, "cua", "surviving warm tab {h} must move to idle cua group");
        }
    }

    // 4. New session reuses one of the warm pooled tabs and moves it into its own `cua #<s2>` group.
    let opened_before = drv.opened.load(Ordering::SeqCst);
    let s2 = Session::new(e.clone(), Arc::new(NoOut));
    let reused = e.call(&s2, "target", &json!({"action": "open_url", "browser": "user", "url": "https://site2.example/next"}));
    assert!(!reused.is_error);
    assert_eq!(drv.opened.load(Ordering::SeqCst), opened_before, "new session should reuse warm pooled tab");
    let expected_s2_group = format!("cua #{}", s2.id);
    assert!(
        drv.groups.lock().unwrap().values().any(|g| g == &expected_s2_group),
        "reused tab must move into {expected_s2_group}: {:?}",
        drv.groups.lock().unwrap()
    );

    // 5. Idle TTL reaper closes expired agent tabs, leaving user-own-tab untouched.
    e.session_closed(s2.id);
    {
        let mut reg = e.reg.lock().unwrap();
        let old = Instant::now() - Duration::from_secs(120);
        for v in reg.last_used.values_mut() {
            *v = old;
        }
    }
    e.reap_idle_user_tabs();
    assert_eq!(drv.tabs.lock().unwrap().keys().filter(|k| k.starts_with("agent-")).count(), 0);
    assert!(drv.tabs.lock().unwrap().contains_key("user-own-tab"), "user's own tab must never be closed");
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

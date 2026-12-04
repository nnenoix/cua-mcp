//! Menus and drop-downs open as windows of their own: their items must show in the target's
//! element list and be usable from there. Run on the hidden desktop, where opening them shows
//! nothing to the user.

use std::path::Path;

use cua_mcp::client::{Client, Elicit};
use serde_json::json;

use super::apps::first_line;
use super::{Report, TestInstance, first_token, kill_pid, status, watchdog};

const BRAW_PLAYER: &str = r"C:\Program Files (x86)\Blackmagic Design\Blackmagic RAW\Blackmagic RAW Player\BlackmagicRAWPlayer.exe";

fn call(c: &Client, tool: &str, args: serde_json::Value) -> (bool, String) {
    c.call(tool, args).unwrap_or_else(|e| (true, e))
}

/// Menu entries (`menu "..."`) of an element listing.
fn menu_entries(t: &str) -> Vec<String> {
    t.lines().filter(|l| l.starts_with('[') && l.contains("] menu \"")).map(|l| l.split_once(' ').map_or(l, |(_, rest)| rest).to_string()).collect()
}

pub fn menus() -> i32 {
    let mut r = Report::new();
    let ti = TestInstance::new("menus");
    let watch = watchdog::start();
    let c = ti.client(Elicit::Accept).expect("client");

    // A classic Win32 menu bar: the open menu is a #32768 window.
    let (e, t) = call(&c, "target", json!({"action": "isolate", "app": "fx-menu"}));
    let id = first_token(&t);
    r.check("Win32: fx-menu isolated, its menu bar listed", !e && t.contains("menu \"File\""), first_line(&t));
    let (e, a) = call(&c, "act", json!({"target_id": id, "steps": [{"op": "click", "name": "File", "expect": "changed"}]}));
    let (_, o) = call(&c, "observe", json!({"target_id": id, "mode": "full"}));
    println!("--- after opening File ->\n{a}\n{o}");
    let items = menu_entries(&o);
    r.check(
        "Win32: the open menu's items are in the element list",
        !e && ["New", "Open", "Exit"].iter().all(|n| items.iter().any(|i| i.contains(&format!("\"{n}\"")))),
        format!("{items:?}"),
    );
    let (e, a) = call(&c, "act", json!({"target_id": id, "steps": [{"op": "click", "name": "Open", "expect": "text:Picked: Open"}]}));
    r.check("Win32: picking a menu item from the list runs its command", !e, first_line(&a));
    let (_, o) = call(&c, "observe", json!({"target_id": id, "mode": "full"}));
    r.check("Win32: the closed menu's items leave the list", !menu_entries(&o).iter().any(|i| i.contains("\"Open\"")), format!("{:?}", menu_entries(&o)));
    let _ = call(&c, "target", json!({"action": "close", "target_id": id}));

    // Qt Widgets: QMenu is a top-level popup window.
    if Path::new(BRAW_PLAYER).exists() {
        let (e, t) = call(&c, "target", json!({"action": "isolate", "app": BRAW_PLAYER}));
        let id = first_token(&t);
        let before = menu_entries(&t).len();
        let (e2, _) = call(&c, "act", json!({"target_id": id, "steps": [{"op": "click", "name": "File", "expect": "changed"}]}));
        let (_, o) = call(&c, "observe", json!({"target_id": id, "mode": "full"}));
        let after = menu_entries(&o);
        println!("--- Qt File menu ->\n{o}");
        r.check("Qt Widgets: the open File menu's items are in the element list", !e && !e2 && after.len() >= before + 2, format!("{before} -> {} menu entries: {after:?}", after.len()));
        let _ = call(&c, "act", json!({"target_id": id, "steps": [{"op": "key", "key": "Escape"}]}));
        let _ = call(&c, "target", json!({"action": "close", "target_id": id}));
    } else {
        println!("--- Blackmagic RAW Player is not installed: Qt Widgets skipped");
    }

    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(master);
    let w = watch.stop();
    let v = w.violations();
    r.check("FocusWatchdog: 0 violations", v.is_empty(), if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") });
    r.finish()
}

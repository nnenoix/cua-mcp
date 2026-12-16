//! Linux HUD status and foreground game/fullscreen detector (via `/proc` and optional X11 EWMH).

pub mod paint;

use std::sync::Mutex;

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    pub point: Option<(i32, i32)>,
    pub rect: Option<(i32, i32, i32, i32)>,
    pub click: bool,
    pub target: Option<isize>,
}

static STATE: Mutex<(bool, Vec<String>)> = Mutex::new((false, Vec::new()));

pub fn init(enabled: bool, games: &[String], _style: &str, _offscreen: bool) {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    g.0 = enabled;
    g.1 = games.to_vec();
}

pub fn enabled() -> bool {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).0
}

pub fn show(_m: Mark) {}

pub fn status() -> Value {
    json!({"shown": false, "marks": 0, "hidden_for": Value::Null})
}

fn game_stem(s: &str) -> &str {
    let base = s.rsplit(['\\', '/']).next().unwrap_or(s).trim();
    if base.len() > 4 && base.as_bytes()[base.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &base[..base.len() - 4]
    } else {
        base
    }
}

pub fn matches_game(exe: &str, games: &[String]) -> bool {
    let stem = game_stem(exe);
    !stem.is_empty() && games.iter().any(|g| game_stem(g).eq_ignore_ascii_case(stem))
}

pub fn running_game_in<I, S>(procs: I, games: &[String]) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    if games.is_empty() {
        return None;
    }
    for p in procs {
        let s = p.as_ref();
        if matches_game(s, games) {
            return Some(s.rsplit(['\\', '/']).next().unwrap_or(s).to_ascii_lowercase());
        }
    }
    None
}

pub fn running_game(games: &[String]) -> Option<String> {
    running_game_in(crate::win::running_processes().into_iter().map(|(_, n)| n), games)
}

pub fn hide_reason(fg_exe: &str, _quns: i32, games: &[String]) -> Option<String> {
    if matches_game(fg_exe, games) {
        return Some(format!("game {}", fg_exe.to_ascii_lowercase()));
    }
    None
}

/// Detect whether a listed game or a fullscreen X11 window owns the active display.
pub fn foreground_blocker(games: &[String]) -> Option<String> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
    let disp = std::env::var("DISPLAY").ok()?;
    if disp.is_empty() {
        return None;
    }
    let (conn, screen_num) = x11rb::connect(Some(&disp)).ok()?;
    let root = conn.setup().roots[screen_num].root;
    let active_atom = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW").ok()?.reply().ok()?.atom;
    let state_atom = conn.intern_atom(false, b"_NET_WM_STATE").ok()?.reply().ok()?.atom;
    let fs_atom = conn.intern_atom(false, b"_NET_WM_STATE_FULLSCREEN").ok()?.reply().ok()?.atom;
    let pid_atom = conn.intern_atom(false, b"_NET_WM_PID").ok()?.reply().ok()?.atom;

    let active_rep = conn.get_property(false, root, active_atom, AtomEnum::WINDOW, 0, 1).ok()?.reply().ok()?;
    let win = active_rep.value32()?.next()?;
    if win == 0 {
        return None;
    }
    if let Ok(c) = conn.get_property(false, win, pid_atom, AtomEnum::CARDINAL, 0, 1)
        && let Ok(rep) = c.reply()
        && let Some(pid) = rep.value32().and_then(|mut it| it.next())
    {
        let path = crate::win::process_path(pid);
        let exe = path.rsplit('/').next().unwrap_or(&path);
        if let Some(why) = hide_reason(exe, 0, games) {
            return Some(why);
        }
    }
    if let Ok(c) = conn.get_property(false, win, state_atom, AtomEnum::ATOM, 0, 16)
        && let Ok(rep) = c.reply()
        && rep.value32().is_some_and(|mut it| it.any(|a| a == fs_atom))
    {
        return Some("a full-screen app is in front".into());
    }
    None
}

pub fn resource_cap_reason(games: &[String]) -> Option<String> {
    foreground_blocker(games).or_else(|| running_game(games).map(|g| format!("{g} is running")))
}

pub fn monitor_scale(_x: i32, _y: i32) -> f32 {
    1.0
}

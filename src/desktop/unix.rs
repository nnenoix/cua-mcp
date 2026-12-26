//! Linux X11 desktop driver (`x11rb` + private `Xvfb` + `XTest` + `GetImage` BGRA capture).
//!
//! `DesktopDriver::new_isolated()` starts a private `Xvfb :N` display and private `dbus-daemon`
//! session so launched GUI apps never appear on the user's screen or steal keyboard/mouse focus,
//! while still supporting real keyboard/mouse/drag/hotkey input and full pixel capture.

pub mod isolate_env;
mod pe;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, EventMask, ImageFormat,
    InputFocus, MapState, StackMode, Window,
};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

use crate::engine::{DAction, DCond, Driver, Frame, Kind, Pointer, ResizeSpec, TargetInfo};
use crate::model::{Flags, RawElement, RawSnapshot, Rect, Role};
use crate::steps::{Button, Mods};

const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION_NOTIFY: u8 = 6;

struct Atoms {
    wm_name: Atom,
    net_wm_name: Atom,
    utf8_string: Atom,
    net_wm_pid: Atom,
    wm_protocols: Atom,
    wm_delete_window: Atom,
}

impl Atoms {
    fn load(conn: &RustConnection) -> Result<Self, String> {
        let intern = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("x11 intern: {e}"))?
                .reply()
                .map_err(|e| format!("x11 intern reply: {e}"))
                .map(|r| r.atom)
        };
        Ok(Self {
            wm_name: AtomEnum::WM_NAME.into(),
            net_wm_name: intern(b"_NET_WM_NAME")?,
            utf8_string: intern(b"UTF8_STRING")?,
            net_wm_pid: intern(b"_NET_WM_PID")?,
            wm_protocols: intern(b"WM_PROTOCOLS")?,
            wm_delete_window: intern(b"WM_DELETE_WINDOW")?,
        })
    }
}

struct X11State {
    conn: RustConnection,
    root: Window,
    screen_w: u16,
    screen_h: u16,
    r_mask: u32,
    g_mask: u32,
    b_mask: u32,
    atoms: Atoms,
    /// Map KeySym -> (keycode, needs_shift).
    keysyms: HashMap<u32, (u8, bool)>,
    /// Spare unused keycode for dynamically typing arbitrary Unicode/Cyrillic symbols.
    spare_keycode: Option<u8>,
}

impl X11State {
    fn connect(display: &str) -> Result<Self, String> {
        let (conn, screen_num) = x11rb::connect(Some(display)).map_err(|e| format!("x11 connect {display}: {e}"))?;
        let setup = conn.setup();
        let screen = &setup.roots[screen_num];
        let root = screen.root;
        let screen_w = screen.width_in_pixels;
        let screen_h = screen.height_in_pixels;
        let (mut r_mask, mut g_mask, mut b_mask) = (0x00ff_0000u32, 0x0000_ff00u32, 0x0000_00ffu32);
        'outer: for depth in &screen.allowed_depths {
            for vis in &depth.visuals {
                if vis.visual_id == screen.root_visual {
                    r_mask = vis.red_mask;
                    g_mask = vis.green_mask;
                    b_mask = vis.blue_mask;
                    break 'outer;
                }
            }
        }
        let atoms = Atoms::load(&conn)?;
        let min_kc = setup.min_keycode;
        let max_kc = setup.max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let km = conn
            .get_keyboard_mapping(min_kc, count)
            .map_err(|e| format!("x11 keymap: {e}"))?
            .reply()
            .map_err(|e| format!("x11 keymap reply: {e}"))?;
        let per = km.keysyms_per_keycode as usize;
        let mut keysyms = HashMap::new();
        let mut spare_keycode = None;
        if per > 0 {
            for offset in 0..count as usize {
                let kc = min_kc + offset as u8;
                let base = offset * per;
                let k0 = km.keysyms.get(base).copied().unwrap_or(0);
                let k1 = if per > 1 { km.keysyms.get(base + 1).copied().unwrap_or(0) } else { 0 };
                if k0 == 0 && k1 == 0 {
                    if kc >= 8 {
                        spare_keycode = Some(kc);
                    }
                    continue;
                }
                if k0 != 0 {
                    keysyms.entry(k0).or_insert((kc, false));
                }
                if k1 != 0 && k1 != k0 {
                    keysyms.entry(k1).or_insert((kc, true));
                }
            }
        }
        Ok(Self { conn, root, screen_w, screen_h, r_mask, g_mask, b_mask, atoms, keysyms, spare_keycode })
    }

    fn window_title(&self, w: Window) -> String {
        if let Ok(c) = self.conn.get_property(false, w, self.atoms.net_wm_name, self.atoms.utf8_string, 0, 256)
            && let Ok(rep) = c.reply()
            && !rep.value.is_empty()
        {
            return String::from_utf8_lossy(&rep.value).trim().to_string();
        }
        if let Ok(c) = self.conn.get_property(false, w, self.atoms.wm_name, AtomEnum::STRING, 0, 256)
            && let Ok(rep) = c.reply()
            && !rep.value.is_empty()
        {
            return String::from_utf8_lossy(&rep.value).trim().to_string();
        }
        String::new()
    }

    fn window_pid(&self, w: Window) -> Option<u32> {
        let rep = self.conn.get_property(false, w, self.atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1).ok()?.reply().ok()?;
        rep.value32()?.next()
    }

    fn top_level_windows(&self) -> Vec<(Window, String, u32, Rect)> {
        let mut out = Vec::new();
        let Some(tree) = self.conn.query_tree(self.root).ok().and_then(|c| c.reply().ok()) else { return out };
        for w in tree.children {
            let Ok(attr) = self.conn.get_window_attributes(w).ok().and_then(|c| c.reply().ok()).ok_or(()) else {
                continue;
            };
            if attr.map_state != MapState::VIEWABLE || attr.override_redirect {
                continue;
            }
            let Ok(geom) = self.conn.get_geometry(w).ok().and_then(|c| c.reply().ok()).ok_or(()) else {
                continue;
            };
            if geom.width < 8 || geom.height < 8 {
                continue;
            }
            let title = self.window_title(w);
            let pid = self.window_pid(w).unwrap_or(0);
            out.push((
                w,
                title,
                pid,
                Rect { x: geom.x as f64, y: geom.y as f64, w: geom.width as f64, h: geom.height as f64 },
            ));
        }
        out
    }

    fn root_point(&self, w: Window, x: i16, y: i16) -> Result<(i16, i16), String> {
        let rep = self
            .conn
            .translate_coordinates(w, self.root, x, y)
            .map_err(|e| format!("x11 translate: {e}"))?
            .reply()
            .map_err(|e| format!("x11 translate reply: {e}"))?;
        Ok((rep.dst_x, rep.dst_y))
    }

    fn raise_and_focus(&self, w: Window) -> Result<(), String> {
        let _ = self.conn.configure_window(w, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        let _ = self.conn.set_input_focus(InputFocus::POINTER_ROOT, w, x11rb::CURRENT_TIME);
        self.conn.flush().map_err(|e| format!("x11 flush: {e}"))
    }

    fn motion(&self, rx: i16, ry: i16) -> Result<(), String> {
        let cx = motion_axis(rx, self.screen_w);
        let cy = motion_axis(ry, self.screen_h);
        self.conn
            .xtest_fake_input(MOTION_NOTIFY, 0, 0, self.root, cx, cy, 0)
            .map_err(|e| format!("xtest motion: {e}"))?;
        self.conn.flush().map_err(|e| format!("x11 flush: {e}"))
    }

    fn button_ev(&self, press: bool, btn: u8) -> Result<(), String> {
        let ty = if press { BUTTON_PRESS } else { BUTTON_RELEASE };
        self.conn
            .xtest_fake_input(ty, btn, 0, self.root, 0, 0, 0)
            .map_err(|e| format!("xtest button: {e}"))?;
        self.conn.flush().map_err(|e| format!("x11 flush: {e}"))
    }

    fn key_ev(&self, press: bool, kc: u8) -> Result<(), String> {
        let ty = if press { KEY_PRESS } else { KEY_RELEASE };
        self.conn
            .xtest_fake_input(ty, kc, 0, self.root, 0, 0, 0)
            .map_err(|e| format!("xtest key: {e}"))?;
        self.conn.flush().map_err(|e| format!("x11 flush: {e}"))
    }

    fn mod_keycodes(&self, m: Mods) -> Vec<u8> {
        let mut out = Vec::new();
        let mut add = |sym: u32| {
            if let Some(&(kc, _)) = self.keysyms.get(&sym) {
                out.push(kc);
            }
        };
        if m.ctrl {
            add(0xffe3); // Control_L
        }
        if m.alt {
            add(0xffe9); // Alt_L
        }
        if m.shift {
            add(0xffe1); // Shift_L
        }
        if m.meta {
            add(0xffeb); // Super_L
        }
        out
    }

    fn with_mods(&self, m: Mods, f: impl FnOnce(&Self) -> Result<(), String>) -> Result<(), String> {
        with_pressed(&self.mod_keycodes(m), false, |down, kc| self.key_ev(down, kc), || f(self))
    }

    fn type_keysym(&self, sym: u32, extra_mods: Mods, press_only: Option<bool>) -> Result<(), String> {
        if let Some(&(kc, need_shift)) = self.keysyms.get(&sym) {
            let mut m = extra_mods;
            if need_shift {
                m.shift = true;
            }
            return match press_only {
                Some(true) => with_pressed(&self.mod_keycodes(m), true, |down, code| self.key_ev(down, code), || self.key_ev(true, kc)),
                Some(false) => {
                    let mut result = self.key_ev(false, kc);
                    for mod_kc in self.mod_keycodes(m).into_iter().rev() {
                        result = result.and(self.key_ev(false, mod_kc));
                    }
                    result
                }
                None => self.with_mods(m, |s| {
                    s.key_ev(true, kc)?;
                    s.key_ev(false, kc)
                }),
            };
        }
        // Dynamic keysym fallback on a spare keycode for arbitrary Unicode (e.g. Cyrillic).
        let Some(spare) = self.spare_keycode else {
            return Err(format!("no X11 keycode available for keysym 0x{sym:x}"));
        };
        self.conn
            .change_keyboard_mapping(1, spare, 1, &[sym])
            .map_err(|e| format!("x11 change_keyboard_mapping: {e}"))?;
        let _ = self.conn.get_input_focus().ok().and_then(|c| c.reply().ok());
        let r = self.with_mods(extra_mods, |s| {
            s.key_ev(true, spare)?;
            s.key_ev(false, spare)
        });
        let _ = self.conn.change_keyboard_mapping(1, spare, 1, &[0]);
        let _ = self.conn.flush();
        r
    }

    fn capture(&self, w: Window) -> Result<Frame, String> {
        let geom = self
            .conn
            .get_geometry(w)
            .map_err(|e| format!("x11 geometry: {e}"))?
            .reply()
            .map_err(|e| format!("x11 geometry reply: {e}"))?;
        if geom.width == 0 || geom.height == 0 {
            return Err("window has zero size".into());
        }
        let img = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, w, 0, 0, geom.width, geom.height, !0u32)
            .map_err(|e| format!("x11 get_image: {e}"))?
            .reply()
            .map_err(|e| format!("x11 get_image reply: {e}"))?;
        let (width, height) = (geom.width as u32, geom.height as u32);
        let pixels = (width as usize) * (height as usize);
        let mut bgra = vec![0u8; pixels * 4];
        let bpp = if img.data.len() >= pixels * 4 { 4 } else if img.data.len() >= pixels * 3 { 3 } else {
            return Err(format!("unexpected X11 image buffer size {} for {}x{}", img.data.len(), width, height));
        };
        let r_shift = self.r_mask.trailing_zeros();
        let g_shift = self.g_mask.trailing_zeros();
        let b_shift = self.b_mask.trailing_zeros();
        for i in 0..pixels {
            let off = i * bpp;
            let px = if bpp == 4 {
                u32::from_le_bytes([img.data[off], img.data[off + 1], img.data[off + 2], img.data[off + 3]])
            } else {
                u32::from_le_bytes([img.data[off], img.data[off + 1], img.data[off + 2], 0])
            };
            let r = ((px & self.r_mask) >> r_shift) as u8;
            let g = ((px & self.g_mask) >> g_shift) as u8;
            let b = ((px & self.b_mask) >> b_shift) as u8;
            bgra[i * 4] = b;
            bgra[i * 4 + 1] = g;
            bgra[i * 4 + 2] = r;
            bgra[i * 4 + 3] = 255;
        }
        Ok(Frame { width, height, bgra })
    }
}

struct IsolatedEnv {
    xvfb: Child,
    dbus: Option<(String, Child)>,
}

impl Drop for IsolatedEnv {
    fn drop(&mut self) {
        if let Some((_, mut d)) = self.dbus.take() {
            let _ = d.kill();
            let _ = d.wait();
        }
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
    }
}

fn spawn_private_dbus() -> Option<(String, Child)> {
    let mut child = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut br = BufReader::new(stdout);
    let mut addr = String::new();
    if br.read_line(&mut addr).is_ok() {
        let clean = addr.trim().to_string();
        if !clean.is_empty() {
            return Some((clean, child));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

pub struct DesktopDriver {
    display: String,
    isolated: Mutex<Option<IsolatedEnv>>,
    x11: Mutex<X11State>,
    launched: Mutex<HashMap<String, u32>>,
    clipboard: Mutex<String>,
    kind: Kind,
}

impl DesktopDriver {
    pub fn new() -> Result<Self, String> {
        let display = std::env::var("DISPLAY").ok().filter(|s| !s.is_empty()).ok_or("DISPLAY is not set")?;
        let x11 = X11State::connect(&display)?;
        Ok(Self {
            display,
            isolated: Mutex::new(None),
            x11: Mutex::new(x11),
            launched: Mutex::new(HashMap::new()),
            clipboard: Mutex::new(String::new()),
            kind: Kind::Window,
        })
    }

    pub fn new_isolated() -> Result<Self, String> {
        let (display, xvfb) = crate::web::chrome::spawn_private_xvfb(1600, 900)?;
        let dbus = spawn_private_dbus();
        let x11 = X11State::connect(&display)?;
        Ok(Self {
            display,
            isolated: Mutex::new(Some(IsolatedEnv { xvfb, dbus })),
            x11: Mutex::new(x11),
            launched: Mutex::new(HashMap::new()),
            clipboard: Mutex::new(String::new()),
            kind: Kind::Session(crate::config::Isolate::Child),
        })
    }

    pub fn status_json(&self) -> Value {
        let pid = self
            .isolated
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|i| i.xvfb.id())
            .unwrap_or(0);
        json!({"pid": pid, "display": self.display, "real_input": true})
    }

    pub fn shutdown(&self) {
        let pids: Vec<u32> = self.launched.lock().unwrap_or_else(|e| e.into_inner()).drain().map(|(_, p)| p).collect();
        for p in pids {
            crate::win::kill_process_group(p);
            crate::win::kill_process_group_hard(p);
        }
        let _ = self.isolated.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    fn parse_win(handle: &str) -> Result<Window, String> {
        u32::from_str_radix(handle.trim_start_matches("0x"), 16).map_err(|_| format!("invalid window handle '{handle}'"))
    }

    fn resolve_point(x11: &X11State, w: Window, at: &Pointer) -> Result<(i16, i16), String> {
        match at {
            Pointer::Pixel(x, y) => x11.root_point(w, x.round() as i16, y.round() as i16),
            Pointer::Key(k) => {
                // Element key `win:<hex>` or fallback to target center.
                let target_w = k.strip_prefix("win:").and_then(|h| u32::from_str_radix(h, 16).ok()).unwrap_or(w);
                let g = x11
                    .conn
                    .get_geometry(target_w)
                    .map_err(|e| format!("x11 geometry: {e}"))?
                    .reply()
                    .map_err(|e| format!("x11 geometry reply: {e}"))?;
                x11.root_point(target_w, (g.width / 2) as i16, (g.height / 2) as i16)
            }
        }
    }
}

impl Drop for DesktopDriver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// Unwind successful XTest presses in reverse order, even after a later press or motion fails.
fn with_pressed(
    codes: &[u8],
    keep_down: bool,
    mut emit: impl FnMut(bool, u8) -> Result<(), String>,
    action: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let mut pressed = 0;
    let mut result = codes.iter().try_for_each(|&code| {
        emit(true, code)?;
        pressed += 1;
        Ok(())
    }).and_then(|()| action());
    if !keep_down || result.is_err() {
        for &code in codes[..pressed].iter().rev() {
            result = result.and(emit(false, code));
        }
    }
    result
}

fn motion_axis(point: i16, size: u16) -> i16 {
    // X11 dimensions are unsigned but XTest coordinates are signed.
    point.clamp(0, i16::try_from(size.saturating_sub(1)).unwrap_or(i16::MAX))
}

fn drag_coord(from: i16, to: i16, t: f64) -> i16 {
    let start = f64::from(from);
    (start + ((f64::from(to) - start) * t).round()) as i16
}

fn x11_button(b: Button) -> u8 {
    match b {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 3,
        Button::Back => 8,
        Button::Forward => 9,
    }
}

fn named_keysym(name: &str) -> Option<u32> {
    if name.chars().count() == 1 {
        let c = name.chars().next()?;
        let code = c as u32;
        return Some(if (0x20..=0x7e).contains(&code) { code } else { 0x0100_0000 | code });
    }
    Some(match name {
        "Enter" => 0xff0d,
        "Tab" => 0xff09,
        "Escape" => 0xff1b,
        "Backspace" => 0xff08,
        "Delete" => 0xffff,
        "Insert" => 0xff63,
        "Space" => 0x0020,
        "Home" => 0xff50,
        "End" => 0xff57,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "ArrowLeft" => 0xff51,
        "ArrowUp" => 0xff52,
        "ArrowRight" => 0xff53,
        "ArrowDown" => 0xff54,
        "ContextMenu" => 0xff67,
        "CapsLock" => 0xffe5,
        "PrintScreen" => 0xff61,
        "Pause" => 0xff13,
        "NumLock" => 0xff7f,
        "ScrollLock" => 0xff14,
        "Control" | "ControlLeft" => 0xffe3,
        "ControlRight" => 0xffe4,
        "Shift" | "ShiftLeft" => 0xffe1,
        "ShiftRight" => 0xffe2,
        "Alt" | "AltLeft" => 0xffe9,
        "AltRight" => 0xffea,
        "Meta" | "MetaLeft" => 0xffeb,
        "MetaRight" => 0xffec,
        "F1" => 0xffbe,
        "F2" => 0xffbf,
        "F3" => 0xffc0,
        "F4" => 0xffc1,
        "F5" => 0xffc2,
        "F6" => 0xffc3,
        "F7" => 0xffc4,
        "F8" => 0xffc5,
        "F9" => 0xffc6,
        "F10" => 0xffc7,
        "F11" => 0xffc8,
        "F12" => 0xffc9,
        "Numpad0" => 0xffb0,
        "Numpad1" => 0xffb1,
        "Numpad2" => 0xffb2,
        "Numpad3" => 0xffb3,
        "Numpad4" => 0xffb4,
        "Numpad5" => 0xffb5,
        "Numpad6" => 0xffb6,
        "Numpad7" => 0xffb7,
        "Numpad8" => 0xffb8,
        "Numpad9" => 0xffb9,
        "NumpadMultiply" => 0xffaa,
        "NumpadAdd" => 0xffab,
        "NumpadSubtract" => 0xffad,
        "NumpadDecimal" => 0xffae,
        "NumpadDivide" => 0xffaf,
        "NumpadEnter" => 0xff8d,
        _ => return None,
    })
}

fn split_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut open) = (false, false);
    for c in raw.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                open = true;
            }
            c if c.is_whitespace() && !quoted => {
                if open {
                    out.push(std::mem::take(&mut cur));
                    open = false;
                }
            }
            c => {
                cur.push(c);
                open = true;
            }
        }
    }
    if open {
        out.push(cur);
    }
    out
}

fn resolve_app(app: &str) -> Option<PathBuf> {
    let p = PathBuf::from(app);
    if p.is_file() {
        return Some(p);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(app);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

impl Driver for DesktopDriver {
    fn alive(&self, handle: &str) -> bool {
        let Ok(w) = Self::parse_win(handle) else { return false };
        let x11 = self.x11.lock().unwrap_or_else(|e| e.into_inner());
        x11.conn.get_window_attributes(w).ok().and_then(|c| c.reply().ok()).is_some()
    }

    fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        let needle = filter.map(str::to_lowercase);
        let x11 = self.x11.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for (w, title, pid, _) in x11.top_level_windows() {
            let exe = if pid != 0 {
                let p = crate::win::process_path(pid);
                p.rsplit('/').next().unwrap_or(&p).to_string()
            } else {
                String::new()
            };
            if let Some(ref f) = needle
                && !title.to_lowercase().contains(f)
                && !exe.to_lowercase().contains(f)
            {
                continue;
            }
            out.push(TargetInfo { kind: self.kind, handle: format!("{w:x}"), title, app: exe });
        }
        Ok(out)
    }

    fn launch(&self, app: &str, args: &str) -> Result<TargetInfo, String> {
        let exe = resolve_app(app).ok_or_else(|| format!("cannot find executable '{app}'"))?;
        let before: HashSet<Window> = {
            let x11 = self.x11.lock().unwrap_or_else(|e| e.into_inner());
            x11.top_level_windows().into_iter().map(|(w, _, _, _)| w).collect()
        };
        let dbus_addr = self
            .isolated
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|i| i.dbus.as_ref().map(|(a, _)| a.clone()));
        let mut cmd = Command::new(&exe);
        cmd.args(split_args(args))
            .env("DISPLAY", &self.display)
            .env("XDG_SESSION_TYPE", "x11")
            .env("GDK_BACKEND", "x11")
            .env("QT_QPA_PLATFORM", "xcb")
            .env("SDL_VIDEODRIVER", "x11")
            .env("ELECTRON_OZONE_PLATFORM_HINT", "x11")
            .env("NO_AT_BRIDGE", "0")
            .env("QT_ACCESSIBILITY", "1")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(addr) = dbus_addr {
            cmd.env("DBUS_SESSION_BUS_ADDRESS", addr);
        }
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc::setsid();
                let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 5);
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| format!("launch {}: {e}", exe.display()))?;
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            {
                let x11 = self.x11.lock().unwrap_or_else(|e| e.into_inner());
                let wins = x11.top_level_windows();
                if let Some((w, title, wpid, _)) = wins
                    .iter()
                    .find(|(_, _, p, _)| *p == pid)
                    .or_else(|| wins.iter().find(|(w, _, _, _)| !before.contains(w)))
                {
                    let handle = format!("{w:x}");
                    let _ = x11.raise_and_focus(*w);
                    let app_name = exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| app.into());
                    self.launched.lock().unwrap_or_else(|e| e.into_inner()).insert(handle.clone(), if *wpid != 0 { *wpid } else { pid });
                    return Ok(TargetInfo { kind: self.kind, handle, title: title.clone(), app: app_name });
                }
            }
            if !crate::win::process_alive(pid) {
                return Err(format!("'{app}' exited before opening a window on {}", self.display));
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        crate::win::kill_process_group(pid);
        Err(format!("'{app}' opened no X11 window on {} within 15s", self.display))
    }

    fn close(&self, handle: &str) -> Result<(), String> {
        let pid = self
            .launched
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(handle)
            .ok_or("this window was not started by cua-mcp; close it yourself")?;
        if let Ok(w) = Self::parse_win(handle) {
            let x11 = self.x11.lock().unwrap_or_else(|e| e.into_inner());
            let ev = ClientMessageEvent {
                response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: w,
                type_: x11.atoms.wm_protocols,
                data: ClientMessageData::from([x11.atoms.wm_delete_window, x11rb::CURRENT_TIME, 0, 0, 0]),
            };
            let _ = x11.conn.send_event(false, w, EventMask::NO_EVENT, ev);
            let _ = x11.conn.flush();
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline && self.alive(handle) {
            std::thread::sleep(Duration::from_millis(30));
        }
        if self.alive(handle) || crate::win::process_alive(pid) {
            crate::win::kill_process_group(pid);
            std::thread::sleep(Duration::from_millis(80));
            crate::win::kill_process_group_hard(pid);
        }
        Ok(())
    }

    fn snapshot(&self, handle: &str, _all: bool) -> Result<RawSnapshot, String> {
        let w = Self::parse_win(handle)?;
        let x11 = self.x11.lock().unwrap_or_else(|e| e.into_inner());
        let title = x11.window_title(w);
        let geom = x11
            .conn
            .get_geometry(w)
            .map_err(|e| format!("x11 geometry: {e}"))?
            .reply()
            .map_err(|e| format!("x11 geometry reply: {e}"))?;
        let mut elements = Vec::new();
        elements.push(RawElement {
            key: format!("win:{w:x}"),
            role: Role::Other,
            name: if title.is_empty() { format!("window 0x{w:x}") } else { title.clone() },
            value: None,
            flags: Flags::default(),
            rect: Rect { x: 0.0, y: 0.0, w: geom.width as f64, h: geom.height as f64 },
            locator: Some(format!("win={w:x}")),
        });
        if let Some(tree) = x11.conn.query_tree(w).ok().and_then(|c| c.reply().ok()) {
            for child in tree.children.into_iter().take(64) {
                let Ok(attr) = x11.conn.get_window_attributes(child).ok().and_then(|c| c.reply().ok()).ok_or(()) else {
                    continue;
                };
                if attr.map_state != MapState::VIEWABLE {
                    continue;
                }
                let Ok(cg) = x11.conn.get_geometry(child).ok().and_then(|c| c.reply().ok()).ok_or(()) else {
                    continue;
                };
                if cg.width < 4 || cg.height < 4 {
                    continue;
                }
                let cname = x11.window_title(child);
                if cname.is_empty() {
                    continue;
                }
                elements.push(RawElement {
                    key: format!("win:{child:x}"),
                    role: Role::Click,
                    name: cname,
                    value: None,
                    flags: Flags::default(),
                    rect: Rect { x: cg.x as f64, y: cg.y as f64, w: cg.width as f64, h: cg.height as f64 },
                    locator: Some(format!("win={child:x}")),
                });
            }
        }
        Ok(RawSnapshot { title, location: self.display.clone(), elements, offscreen: 0, scale: 1.0 })
    }

    fn text(&self, handle: &str) -> Result<String, String> {
        let w = Self::parse_win(handle)?;
        let x11 = self.x11.lock().unwrap_or_else(|e| e.into_inner());
        Ok(x11.window_title(w))
    }

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        let w = Self::parse_win(handle)?;
        let x11 = self.x11.lock().unwrap_or_else(|e| e.into_inner());
        match action {
            DAction::Navigate { .. } => return Err("navigate works on browser tabs".into()),
            DAction::InjectFile { .. } => return Err("paste_file/drop_file works on browser tabs only".into()),
            DAction::ScrollTo { .. } | DAction::Select { .. } => {
                return Err("scroll_to/select require a structured accessibility tree; use vision + click/wheel".into());
            }
            _ => {}
        }
        x11.raise_and_focus(w)?;
        match action {
            DAction::Click { at, button, count, mods, .. } => {
                let (rx, ry) = Self::resolve_point(&x11, w, at)?;
                let b = x11_button(*button);
                x11.with_mods(*mods, |s| {
                    s.motion(rx, ry)?;
                    for _ in 0..(*count).max(1) {
                        s.button_ev(true, b)?;
                        s.button_ev(false, b)?;
                    }
                    Ok(())
                })
            }
            DAction::Hover { at, .. } => {
                let (rx, ry) = Self::resolve_point(&x11, w, at)?;
                x11.motion(rx, ry)
            }
            DAction::MouseDown { at, button, mods, .. } => {
                let (rx, ry) = Self::resolve_point(&x11, w, at)?;
                let b = x11_button(*button);
                x11.with_mods(*mods, |s| {
                    s.motion(rx, ry)?;
                    s.button_ev(true, b)
                })
            }
            DAction::MouseUp { at, button, mods, .. } => {
                let (rx, ry) = Self::resolve_point(&x11, w, at)?;
                let b = x11_button(*button);
                x11.with_mods(*mods, |s| {
                    s.motion(rx, ry)?;
                    s.button_ev(false, b)
                })
            }
            DAction::Drag { from, to, button, mods, duration_ms, human, .. } => {
                let (x1, y1) = Self::resolve_point(&x11, w, from)?;
                let (x2, y2) = Self::resolve_point(&x11, w, to)?;
                let b = x11_button(*button);
                let motion = || {
                    let dx = f64::from(x2) - f64::from(x1);
                    let dy = f64::from(y2) - f64::from(y1);
                    let dist = dx.hypot(dy).max(1.0);
                    if *human && dist >= 24.0 {
                        let total_ms = duration_ms.unwrap_or_else(|| (dist * 1.4).clamp(240.0, 520.0).round() as u64);
                        let ux = dx / dist;
                        let uy = dy / dist;
                        let over = (dist * 0.09).clamp(8.0, 26.0);
                        let ox = (x2 as f64 + ux * over).round() as i16;
                        let oy = (y2 as f64 + uy * over).round() as i16;
                        let fwd = (total_ms / 16).clamp(12, 36) as i32;
                        let fp = ((total_ms as f64 * 0.72) / fwd as f64).round().max(4.0) as u64;
                        for i in 1..=fwd {
                            let u = i as f64 / fwd as f64;
                            let k = u * u * u * (10.0 + u * (-15.0 + 6.0 * u));
                            let drift = (std::f64::consts::PI * u).sin() * 1.8;
                            let ix = (x1 as f64 + (f64::from(ox) - f64::from(x1)) * k - uy * drift).round() as i16;
                            let iy = (y1 as f64 + (f64::from(oy) - f64::from(y1)) * k + ux * drift).round() as i16;
                            std::thread::sleep(Duration::from_millis(fp));
                            x11.motion(ix, iy)?;
                        }
                        for i in 1..=5 {
                            let u = i as f64 / 5.0;
                            let k = u * u * (3.0 - 2.0 * u);
                            let ix = (ox as f64 + (f64::from(x2) - f64::from(ox)) * k).round() as i16;
                            let iy = (oy as f64 + (f64::from(y2) - f64::from(oy)) * k).round() as i16;
                            std::thread::sleep(Duration::from_millis(12));
                            x11.motion(ix, iy)?;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                        return Ok(());
                    }
                    let steps = duration_ms.map(|ms| (ms / 12).clamp(10, 100) as i32).unwrap_or(10);
                    let pause = duration_ms.map(|ms| (ms / steps as u64).max(4)).unwrap_or(6);
                    for i in 1..=steps {
                        let u = i as f64 / steps as f64;
                        let k = u * u * (3.0 - 2.0 * u);
                        let ix = drag_coord(x1, x2, k);
                        let iy = drag_coord(y1, y2, k);
                        std::thread::sleep(Duration::from_millis(pause));
                        x11.motion(ix, iy)?;
                    }
                    std::thread::sleep(Duration::from_millis(6));
                    Ok(())
                };
                x11.with_mods(*mods, |s| {
                    s.motion(x1, y1)?;
                    with_pressed(&[b], false, |down, btn| s.button_ev(down, btn), motion)
                })
            }
            DAction::Wheel { at, dx, dy, mods } => {
                if let Some(p) = at {
                    let (rx, ry) = Self::resolve_point(&x11, w, p)?;
                    x11.motion(rx, ry)?;
                }
                let notches = |d: f64| -> usize {
                    if d == 0.0 { 0 } else { (d.abs() / 100.0).round().clamp(1.0, 30.0) as usize }
                };
                x11.with_mods(*mods, |s| {
                    let vb = if *dy > 0.0 { 5u8 } else { 4u8 };
                    for _ in 0..notches(*dy) {
                        s.button_ev(true, vb)?;
                        s.button_ev(false, vb)?;
                    }
                    let hb = if *dx > 0.0 { 7u8 } else { 6u8 };
                    for _ in 0..notches(*dx) {
                        s.button_ev(true, hb)?;
                        s.button_ev(false, hb)?;
                    }
                    Ok(())
                })
            }
            DAction::Type { into, text, .. } => {
                if let Some(k) = into {
                    let (rx, ry) = Self::resolve_point(&x11, w, &Pointer::Key(k.clone()))?;
                    x11.motion(rx, ry)?;
                    x11.button_ev(true, 1)?;
                    x11.button_ev(false, 1)?;
                }
                for ch in text.chars() {
                    let sym = match ch {
                        '\n' | '\r' => 0xff0d,
                        '\t' => 0xff09,
                        c => {
                            let code = c as u32;
                            if (0x20..=0x7e).contains(&code) { code } else { 0x0100_0000 | code }
                        }
                    };
                    x11.type_keysym(sym, Mods::default(), None)?;
                }
                Ok(())
            }
            DAction::Key { chord } => {
                let sym = named_keysym(&chord.key).ok_or_else(|| format!("unknown X11 key '{}'", chord.key))?;
                x11.type_keysym(sym, chord.mods, None)
            }
            DAction::KeyDown { chord } => {
                let sym = named_keysym(&chord.key).ok_or_else(|| format!("unknown X11 key '{}'", chord.key))?;
                x11.type_keysym(sym, chord.mods, Some(true))
            }
            DAction::KeyUp { chord } => {
                let sym = named_keysym(&chord.key).ok_or_else(|| format!("unknown X11 key '{}'", chord.key))?;
                x11.type_keysym(sym, chord.mods, Some(false))
            }
            DAction::Navigate { .. } | DAction::InjectFile { .. } | DAction::ScrollTo { .. } | DAction::Select { .. } => {
                unreachable!()
            }
        }
    }

    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if crate::workers::is_cancelled() {
                return Err("request cancelled".into());
            }
            let met = match cond {
                DCond::Title(t) => self.text(handle)?.to_lowercase().contains(&t.to_lowercase()),
                DCond::Text(t) => self.text(handle)?.to_lowercase().contains(&t.to_lowercase()),
                DCond::NoText(t) => !self.text(handle)?.to_lowercase().contains(&t.to_lowercase()),
                DCond::Changed(fp) => self.fingerprint(handle)? != *fp,
                _ => false,
            };
            if met {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    }

    fn settle(&self, _handle: &str, timeout: Duration) {
        std::thread::sleep(timeout.min(Duration::from_millis(60)));
    }

    fn fingerprint(&self, handle: &str) -> Result<String, String> {
        let title = self.text(handle)?;
        let hash = self
            .capture(handle)
            .map(|f| {
                let mut h = 0xcbf2_9ce4_8422_2325u64;
                for &b in f.bgra.iter().step_by(16) {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
                h
            })
            .unwrap_or(0);
        Ok(format!("{title}|{hash:x}"))
    }

    fn capture(&self, handle: &str) -> Result<Frame, String> {
        let w = Self::parse_win(handle)?;
        let x11 = self.x11.lock().unwrap_or_else(|e| e.into_inner());
        x11.capture(w)
    }

    fn clipboard_get(&self) -> Result<String, String> {
        if self.isolated.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("clipboard is restricted to isolated targets to keep your host clipboard untouched".into());
        }
        Ok(self.clipboard.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    fn clipboard_set(&self, text: &str) -> Result<(), String> {
        if self.isolated.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("clipboard is restricted to isolated targets to keep your host clipboard untouched".into());
        }
        *self.clipboard.lock().unwrap_or_else(|e| e.into_inner()) = text.to_string();
        Ok(())
    }

    fn resize(&self, handle: &str, spec: &ResizeSpec) -> Result<(), String> {
        let w = Self::parse_win(handle)?;
        match spec {
            ResizeSpec::Reset => Err("resize reset is only for browser viewport overrides; pass WxH for desktop windows".into()),
            ResizeSpec::Size { width, height, .. } => {
                let x11 = self.x11.lock().unwrap_or_else(|e| e.into_inner());
                x11.conn
                    .configure_window(w, &ConfigureWindowAux::new().width(*width).height(*height))
                    .map_err(|e| format!("x11 resize: {e}"))?;
                x11.conn.flush().map_err(|e| format!("x11 flush: {e}"))
            }
        }
    }

    fn shutdown(&self) {
        DesktopDriver::shutdown(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_partial_modifier_press_unwinds_only_accepted_keys() {
        let mut events = Vec::new();
        let result = with_pressed(&[1, 2, 3], true, |down, code| {
            events.push((down, code));
            match (down, code) {
                (true, 3) => Err("press".into()),
                (false, 2) => Err("release".into()),
                _ => Ok(()),
            }
        }, || panic!("incomplete chord"));
        assert_eq!(result, Err("press".into()));
        assert_eq!(events, [(true, 1), (true, 2), (true, 3), (false, 2), (false, 1)]);
        events.clear();
        with_pressed(&[1], true, |down, code| { events.push((down, code)); Ok(()) }, || Ok(())).unwrap();
        assert_eq!(events, [(true, 1)]);
    }

    #[test]
    fn x11_drag_motion_error_still_releases_the_button() {
        let mut events = Vec::new();
        let result = with_pressed(&[3], false, |down, code| {
            events.push((down, code));
            Ok(())
        }, || Err("motion".into()));
        assert_eq!(result, Err("motion".into()));
        assert_eq!(events, [(true, 3), (false, 3)]);
    }

    #[test]
    fn x11_drag_spans_the_signed_coordinate_range() {
        for (start, end) in [(i16::MIN, i16::MAX), (i16::MAX, i16::MIN)] {
            assert_eq!(drag_coord(start, end, 0.0), start);
            assert_eq!(drag_coord(start, end, 1.0), end);
        }
        assert_eq!(drag_coord(i16::MIN, i16::MAX, 0.5), 0);
        assert_eq!(drag_coord(i16::MAX, i16::MIN, 0.5), -1);
        assert_eq!(drag_coord(-2, -1, 0.5), -1);
    }

    #[test]
    fn x11_motion_handles_screens_wider_than_signed_coordinates() {
        assert_eq!(motion_axis(-80, 1920), 0);
        assert_eq!(motion_axis(1920, 1920), 1919);
        assert_eq!(motion_axis(30, 0), 0);
        assert_eq!(motion_axis(42, 32769), 42);
        assert_eq!(motion_axis(i16::MAX, u16::MAX), i16::MAX);
    }
}

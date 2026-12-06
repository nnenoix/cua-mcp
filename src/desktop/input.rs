//! Real keyboard and mouse input (SendInput). Only the session agent uses it, inside the child
//! session, where the input never reaches the user's desktop.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, IsIconic, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_RESTORE, SetForegroundWindow, ShowWindow, WHEEL_DELTA,
};

use crate::steps::{Button, Chord, Mods};

fn send(inputs: &[INPUT]) -> Result<(), String> {
    let n = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if n as usize != inputs.len() {
        return Err(format!("SendInput delivered {n} of {} events (the window may run elevated)", inputs.len()));
    }
    Ok(())
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

fn key(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

/// Keys that need the extended-key flag (and its scan code prefix) to mean the right key.
fn extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2C..=0x2E | 0x5B..=0x5D | 0x6F | 0x90 | 0xA3 | 0xA5 | 0xA6..=0xB7)
}

fn vk_events_ext(vk: u16, is_ext: bool, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    let mut flags = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
    if is_ext || extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    key(vk, scan, flags)
}

fn vk_events(vk: u16, up: bool) -> INPUT {
    vk_events_ext(vk, false, up)
}

/// Screen point (physical) as SendInput's absolute 0..65535 over the virtual desktop.
fn absolute(x: i32, y: i32) -> (i32, i32) {
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
        )
    };
    let ax = ((x - vx) as i64 * 65535 + (vw as i64 - 1) / 2) / (vw as i64 - 1);
    let ay = ((y - vy) as i64 * 65535 + (vh as i64 - 1) / 2) / (vh as i64 - 1);
    (ax.clamp(0, 65535) as i32, ay.clamp(0, 65535) as i32)
}

fn button_flags(button: Button) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS, i32) {
    match button {
        Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        Button::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 0x0001),
        Button::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 0x0002),
    }
}

fn mod_vks(m: Mods) -> Vec<u16> {
    let mut v = Vec::new();
    if m.ctrl {
        v.push(VK_CONTROL.0);
    }
    if m.alt {
        v.push(VK_MENU.0);
    }
    if m.shift {
        v.push(VK_SHIFT.0);
    }
    if m.meta {
        v.push(VK_LWIN.0);
    }
    v
}

fn with_mods(m: Mods, f: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    let vks = mod_vks(m);
    if !vks.is_empty() {
        let downs: Vec<INPUT> = vks.iter().map(|vk| vk_events(*vk, false)).collect();
        send(&downs)?;
    }
    let res = f();
    if !vks.is_empty() {
        let ups: Vec<INPUT> = vks.iter().rev().map(|vk| vk_events(*vk, true)).collect();
        let _ = send(&ups);
    }
    res
}

pub fn move_to(x: i32, y: i32) -> Result<(), String> {
    let (ax, ay) = absolute(x, y);
    send(&[mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, ax, ay, 0)])
}

pub fn click(x: i32, y: i32, button: Button, count: u8, mods: Mods) -> Result<(), String> {
    with_mods(mods, || {
        move_to(x, y)?;
        let (down, up, data) = button_flags(button);
        for _ in 0..count.max(1) {
            send(&[mouse(down, 0, 0, data), mouse(up, 0, 0, data)])?;
        }
        Ok(())
    })
}

pub fn mouse_down(x: i32, y: i32, button: Button, mods: Mods) -> Result<(), String> {
    with_mods(mods, || {
        move_to(x, y)?;
        let (down, _, data) = button_flags(button);
        send(&[mouse(down, 0, 0, data)])
    })
}

pub fn mouse_up(x: i32, y: i32, button: Button, mods: Mods) -> Result<(), String> {
    with_mods(mods, || {
        move_to(x, y)?;
        let (_, up, data) = button_flags(button);
        send(&[mouse(up, 0, 0, data)])
    })
}

pub fn drag(from: (i32, i32), to: (i32, i32), button: Button, mods: Mods, duration_ms: Option<u64>, human: bool) -> Result<(), String> {
    let ((x1, y1), (x2, y2)) = (from, to);
    with_mods(mods, || {
        move_to(x1, y1)?;
        let (down, up, data) = button_flags(button);
        send(&[mouse(down, 0, 0, data)])?;
        let dist = (((x2 - x1) as f64).hypot((y2 - y1) as f64)).max(1.0);
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
            )
        };
        if human && dist >= 24.0 {
            let total_ms = duration_ms.unwrap_or_else(|| (dist * 1.4).clamp(240.0, 520.0).round() as u64);
            let ux = (x2 - x1) as f64 / dist;
            let uy = (y2 - y1) as f64 / dist;
            let seed = ((x1 as u64).wrapping_mul(31) ^ (y1 as u64).wrapping_mul(131) ^ (x2 as u64).wrapping_mul(17))
                .wrapping_add(11);
            let frac = 0.07 + ((seed % 7) as f64) * 0.01;
            let over = (dist * frac).clamp(8.0, 28.0);
            let ox = ((x2 as f64 + ux * over).round() as i32).clamp(vx, vx + vw - 1);
            let oy = ((y2 as f64 + uy * over).round() as i32).clamp(vy, vy + vh - 1);
            let perp_sign = if seed & 1 == 0 { 1.0 } else { -1.0 };
            let perp_amp = 1.0 + ((seed >> 3) % 3) as f64;
            let fwd_steps = (total_ms / 16).clamp(12, 40) as i32;
            let fwd_pause = ((total_ms as f64 * 0.72) / fwd_steps as f64).round().max(4.0) as u64;
            for i in 1..=fwd_steps {
                let u = i as f64 / fwd_steps as f64;
                let s = u * u * u * (10.0 + u * (-15.0 + 6.0 * u));
                let drift = (std::f64::consts::PI * u).sin() * perp_amp * perp_sign;
                let ix = (x1 as f64 + (ox - x1) as f64 * s - uy * drift).round() as i32;
                let iy = (y1 as f64 + (oy - y1) as f64 * s + ux * drift).round() as i32;
                sleep_precise(std::time::Duration::from_millis(fwd_pause));
                move_to(ix.clamp(vx, vx + vw - 1), iy.clamp(vy, vy + vh - 1))?;
            }
            let back_steps = 5i32;
            let back_pause = ((total_ms as f64 * 0.22) / back_steps as f64).round().max(5.0) as u64;
            for i in 1..=back_steps {
                let u = i as f64 / back_steps as f64;
                let s = u * u * (3.0 - 2.0 * u);
                let ix = (ox as f64 + (x2 - ox) as f64 * s).round() as i32;
                let iy = (oy as f64 + (y2 - oy) as f64 * s).round() as i32;
                sleep_precise(std::time::Duration::from_millis(back_pause));
                move_to(ix.clamp(vx, vx + vw - 1), iy.clamp(vy, vy + vh - 1))?;
            }
            sleep_precise(std::time::Duration::from_millis(55));
            return send(&[mouse(up, 0, 0, data)]);
        }
        let (steps, pause_ms) = match duration_ms {
            Some(ms) => {
                let s = (ms / 12).clamp(10, 120) as i32;
                (s, (ms / s as u64).max(4))
            }
            None => (10, 6),
        };
        for i in 1..=steps {
            let u = i as f64 / steps as f64;
            let s = u * u * (3.0 - 2.0 * u);
            let ix = x1 + ((x2 - x1) as f64 * s).round() as i32;
            let iy = y1 + ((y2 - y1) as f64 * s).round() as i32;
            sleep_precise(std::time::Duration::from_millis(pause_ms));
            move_to(ix, iy)?;
        }
        sleep_precise(std::time::Duration::from_millis(6));
        send(&[mouse(up, 0, 0, data)])
    })
}

/// dy > 0 scrolls down, dx > 0 right; 100 units = one notch. Supports modifier keys (e.g. Ctrl+Wheel zoom).
pub fn wheel(dx: f64, dy: f64, mods: Mods) -> Result<(), String> {
    with_mods(mods, || {
        let delta = WHEEL_DELTA as i32;
        // Positive wheel data scrolls up (vertical) and right (horizontal).
        let mut ins = Vec::new();
        if dy != 0.0 {
            ins.push(mouse(MOUSEEVENTF_WHEEL, 0, 0, -notches(dy) * delta));
        }
        if dx != 0.0 {
            ins.push(mouse(MOUSEEVENTF_HWHEEL, 0, 0, notches(dx) * delta));
        }
        if ins.is_empty() { Ok(()) } else { send(&ins) }
    })
}

/// Wheel notches for a distance; any nonzero distance is at least one notch.
fn notches(d: f64) -> i32 {
    let n = (d / 100.0).round() as i32;
    // f64::signum(0.0) is 1.0: a zero distance must stay zero notches.
    if d == 0.0 {
        0
    } else if n == 0 {
        d.signum() as i32
    } else {
        n.clamp(-50, 50)
    }
}

fn mods(c: &Chord) -> Vec<u16> {
    mod_vks(c.mods)
}

/// Press a key chord as a person would: modifiers down, the key, modifiers up.
pub fn chord(c: &Chord) -> Result<(), String> {
    let def = crate::web::keys::key_def(c);
    let m = mods(c);
    let mut ins: Vec<INPUT> = m.iter().map(|vk| vk_events(*vk, false)).collect();
    if def.vk != 0 {
        ins.push(vk_events_ext(def.vk as u16, def.extended, false));
        ins.push(vk_events_ext(def.vk as u16, def.extended, true));
    } else {
        for u in c.key.encode_utf16() {
            ins.push(key(0, u, KEYEVENTF_UNICODE));
            ins.push(key(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
        }
    }
    ins.extend(m.iter().rev().map(|vk| vk_events(*vk, true)));
    send(&ins)
}

/// Press and hold a key (and any chord modifiers) until a matching `key_up`.
pub fn key_down(c: &Chord) -> Result<(), String> {
    let def = crate::web::keys::key_def(c);
    let m = mods(c);
    let mut ins: Vec<INPUT> = m.iter().map(|vk| vk_events(*vk, false)).collect();
    if def.vk != 0 {
        ins.push(vk_events_ext(def.vk as u16, def.extended, false));
    } else {
        for u in c.key.encode_utf16() {
            ins.push(key(0, u, KEYEVENTF_UNICODE));
        }
    }
    send(&ins)
}

/// Release a previously held key (and any chord modifiers).
pub fn key_up(c: &Chord) -> Result<(), String> {
    let def = crate::web::keys::key_def(c);
    let m = mods(c);
    let mut ins = Vec::new();
    if def.vk != 0 {
        ins.push(vk_events_ext(def.vk as u16, def.extended, true));
    } else {
        for u in c.key.encode_utf16() {
            ins.push(key(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
        }
    }
    ins.extend(m.iter().rev().map(|vk| vk_events(*vk, true)));
    send(&ins)
}

/// High-resolution sub-tick sleep so per-character SendInput pacing does not stretch to the
/// 15.6 ms default Windows clock tick.
fn sleep_precise(d: std::time::Duration) {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer, TIMER_ALL_ACCESS,
        WaitForSingleObject,
    };
    use windows::core::PCWSTR;
    struct HiResTimer(HANDLE);
    impl Drop for HiResTimer {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    thread_local! {
        static TIMER: Option<HiResTimer> = unsafe {
            CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)
                .ok()
                .map(HiResTimer)
        };
    }
    let due = -((d.as_nanos() / 100).max(1) as i64);
    let ok = TIMER.with(|t| {
        let Some(t) = t else { return false };
        unsafe {
            SetWaitableTimer(t.0, &due, 0, None, None, false).is_ok() && WaitForSingleObject(t.0, INFINITE).0 == 0
        }
    });
    if !ok {
        std::thread::sleep(d);
    }
}

/// Type text as layout-independent Unicode keystrokes; newlines, tabs and spaces use real virtual
/// keys so terminals (Windows Terminal / ConPTY) and WinUI 3 controls never drop whitespace bursts.
pub fn type_text(s: &str) -> Result<(), String> {
    let mut ins = Vec::new();
    for ch in s.chars() {
        match ch {
            '\n' => {
                ins.push(vk_events(VK_RETURN.0, false));
                ins.push(vk_events(VK_RETURN.0, true));
                continue;
            }
            '\t' => {
                ins.push(vk_events(VK_TAB.0, false));
                ins.push(vk_events(VK_TAB.0, true));
                continue;
            }
            ' ' => {
                ins.push(vk_events(VK_SPACE.0, false));
                ins.push(vk_events(VK_SPACE.0, true));
                continue;
            }
            _ => {}
        }
        let mut b = [0u16; 2];
        for u in ch.encode_utf16(&mut b) {
            ins.push(key(0, *u, KEYEVENTF_UNICODE));
            ins.push(key(0, *u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
        }
    }
    for chunk in ins.chunks(8) {
        send(chunk)?;
        sleep_precise(std::time::Duration::from_millis(4));
    }
    Ok(())
}

/// Make the window's top-level owner the foreground window. Sending an input event first gives
/// this process the right to; attaching to the current foreground thread is the fallback.
pub fn bring_to_front(h: HWND) -> Result<(), String> {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    let root = unsafe { GetAncestor(h, GA_ROOT) };
    let root = if root.is_invalid() { h } else { root };
    if unsafe { GetForegroundWindow() } == root {
        return Ok(());
    }
    unsafe {
        if IsIconic(root).as_bool() {
            let _ = ShowWindow(root, SW_RESTORE);
        }
        let _ = send(&[mouse(MOUSEEVENTF_MOVE, 0, 0, 0)]);
        let _ = SetForegroundWindow(root);
        if GetForegroundWindow() != root {
            let fg = GetForegroundWindow();
            let fg_thread = GetWindowThreadProcessId(fg, None);
            let me = GetCurrentThreadId();
            if fg_thread != 0 && fg_thread != me {
                let _ = AttachThreadInput(me, fg_thread, true);
                let _ = SetForegroundWindow(root);
                let _ = AttachThreadInput(me, fg_thread, false);
            }
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while unsafe { GetForegroundWindow() } != root {
        if std::time::Instant::now() >= deadline {
            return Err("could not bring the window to the front of the child session".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

/// Read UTF-16 text from the current Windows session's clipboard (only called inside an isolated
/// child session where `RedirectClipboard = false`, never on the user's WinSta0).
pub fn read_clipboard() -> Result<String, String> {
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    let mut opened = false;
    for _ in 0..8 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    if !opened {
        return Err("could not open the isolated session clipboard".into());
    }
    let res = unsafe {
        match GetClipboardData(CF_UNICODETEXT) {
            Ok(h) if !h.is_invalid() => {
                let hmem = windows::Win32::Foundation::HGLOBAL(h.0);
                let ptr = GlobalLock(hmem) as *const u16;
                if ptr.is_null() {
                    Ok(String::new())
                } else {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 && len < 1_048_576 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let s = String::from_utf16_lossy(slice);
                    let _ = GlobalUnlock(hmem);
                    Ok(s)
                }
            }
            _ => Ok(String::new()),
        }
    };
    unsafe {
        let _ = CloseClipboard();
    }
    res
}

/// Write UTF-16 text to the current Windows session's clipboard (isolated child session only).
pub fn write_clipboard(text: &str) -> Result<(), String> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let bytes = wide.len() * 2;
    let mut opened = false;
    for _ in 0..8 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    if !opened {
        return Err("could not open the isolated session clipboard".into());
    }
    let res = unsafe {
        if let Err(e) = EmptyClipboard() {
            Err(format!("empty clipboard: {e}"))
        } else {
            match GlobalAlloc(GMEM_MOVEABLE, bytes) {
                Ok(hmem) => {
                    let ptr = GlobalLock(hmem) as *mut u16;
                    if ptr.is_null() {
                        let _ = GlobalFree(Some(hmem));
                        Err("clipboard GlobalLock failed".into())
                    } else {
                        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                        let _ = GlobalUnlock(hmem);
                        match SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))) {
                            Ok(_) => Ok(()),
                            Err(e) => {
                                let _ = GlobalFree(Some(hmem));
                                Err(format!("set clipboard: {e}"))
                            }
                        }
                    }
                }
                Err(e) => Err(format!("clipboard alloc: {e}")),
            }
        }
    };
    unsafe {
        let _ = CloseClipboard();
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_keys_are_flagged() {
        assert!(extended(VK_LEFT.0) && extended(VK_DELETE.0) && extended(VK_HOME.0));
        assert!(!extended(VK_RETURN.0) && !extended(0x41));
    }

    #[test]
    fn wheel_distances_become_notches() {
        assert_eq!(notches(300.0), 3);
        assert_eq!(notches(-40.0), -1);
        assert_eq!(notches(0.0), 0);
        assert_eq!(notches(1e9), 50);
    }

    #[test]
    fn chords_put_modifiers_around_the_key() {
        let c = Chord::parse("Ctrl+Shift+s").unwrap();
        assert_eq!(mods(&c), vec![VK_CONTROL.0, VK_SHIFT.0]);
    }
}

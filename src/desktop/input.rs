//! Real keyboard and mouse input (SendInput). Only the session agent uses it, inside the child
//! session, where the input never reaches the user's desktop.

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, IsIconic,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_RESTORE, SetForegroundWindow, ShowWindow,
    WHEEL_DELTA,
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

/// Pure relative pointer delta (no ABSOLUTE flag) for pointer-lock cameras, VST knobs, and
/// continuous-grab sliders that warp the OS cursor.
pub fn move_rel(dx: i32, dy: i32) -> Result<(), String> {
    if dx == 0 && dy == 0 {
        return Ok(());
    }
    send(&[mouse(MOUSEEVENTF_MOVE, dx, dy, 0)])
}

fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.is_ok().then_some((pt.x, pt.y))
}

/// Stream a total relative delta `(dx, dy)` in smooth <= 8px increments so RawInput / continuous-grab
/// handlers never drop or overshoot large steps.
fn stream_rel(dx: i32, dy: i32, duration_ms: Option<u64>) -> Result<(), String> {
    let dist = ((dx as f64).hypot(dy as f64)).max(1.0);
    let min_steps = (dist / 8.0).ceil().clamp(4.0, 160.0) as i32;
    let (steps, pause_ms) = match duration_ms {
        Some(ms) => {
            let s = (ms / 8).clamp(min_steps as u64, 160) as i32;
            (s, (ms / s as u64).max(4))
        }
        None => (min_steps, 6),
    };
    let (mut sent_x, mut sent_y) = (0i32, 0i32);
    for i in 1..=steps {
        let u = i as f64 / steps as f64;
        let s = u * u * (3.0 - 2.0 * u);
        let tx = (dx as f64 * s).round() as i32;
        let ty = (dy as f64 * s).round() as i32;
        let step_dx = tx - sent_x;
        let step_dy = ty - sent_y;
        sent_x = tx;
        sent_y = ty;
        if step_dx != 0 || step_dy != 0 {
            move_rel(step_dx, step_dy)?;
        }
        sleep_precise(std::time::Duration::from_millis(pause_ms));
    }
    Ok(())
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

pub fn drag(
    from: (i32, i32),
    to: (i32, i32),
    button: Button,
    mods: Mods,
    duration_ms: Option<u64>,
    human: bool,
    relative: bool,
) -> Result<(), String> {
    let ((x1, y1), (x2, y2)) = (from, to);
    with_mods(mods, || {
        move_to(x1, y1)?;
        let (down, up, data) = button_flags(button);
        send(&[mouse(down, 0, 0, data)])?;
        if relative {
            sleep_precise(std::time::Duration::from_millis(8));
            stream_rel(x2, y2, duration_ms)?;
            sleep_precise(std::time::Duration::from_millis(6));
            return send(&[mouse(up, 0, 0, data)]);
        }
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
            None => (12, 6),
        };
        let mut expected = (x1, y1);
        for i in 1..=steps {
            sleep_precise(std::time::Duration::from_millis(pause_ms));
            // Detect pointer-lock / cursor-warp (e.g. Blender continuous grab, VST knobs, 3D cameras):
            // if the app warped the OS cursor away from where we placed it, finish the remaining delta
            // using pure relative MOUSEEVENTF_MOVE instead of absolute teleports.
            if i >= 2
                && let Some((cx, cy)) = cursor_pos()
                && ((cx - expected.0).abs() > 6 || (cy - expected.1).abs() > 6)
            {
                let rem_dx = x2 - expected.0;
                let rem_dy = y2 - expected.1;
                crate::log!(
                    "drag cursor warp detected at step {i} (expected {},{}, got {},{}); switching to relative delta ({rem_dx},{rem_dy})",
                    expected.0,
                    expected.1,
                    cx,
                    cy
                );
                let rem_ms = duration_ms.map(|ms| (ms * (steps - i + 1) as u64 / steps as u64).max(30));
                stream_rel(rem_dx, rem_dy, rem_ms)?;
                sleep_precise(std::time::Duration::from_millis(6));
                return send(&[mouse(up, 0, 0, data)]);
            }
            let u = i as f64 / steps as f64;
            let s = u * u * (3.0 - 2.0 * u);
            let ix = x1 + ((x2 - x1) as f64 * s).round() as i32;
            let iy = y1 + ((y2 - y1) as f64 * s).round() as i32;
            move_to(ix, iy)?;
            expected = (ix, iy);
        }
        sleep_precise(std::time::Duration::from_millis(6));
        send(&[mouse(up, 0, 0, data)])
    })
}

/// Multi-point pointer stroke while holding `button` (painting, lasso, sculpting, Bezier strokes).
pub fn drag_path(points: &[(i32, i32)], button: Button, mods: Mods, duration_ms: Option<u64>) -> Result<(), String> {
    if points.len() < 2 {
        return Err("drag_path needs at least 2 points".into());
    }
    with_mods(mods, || {
        let (down, up, data) = button_flags(button);
        move_to(points[0].0, points[0].1)?;
        send(&[mouse(down, 0, 0, data)])?;
        sleep_precise(std::time::Duration::from_millis(8));
        let segs = (points.len() - 1) as u64;
        let per_seg_ms = duration_ms.map(|ms| (ms / segs).max(8));
        for pair in points.windows(2) {
            let ((x1, y1), (x2, y2)) = (pair[0], pair[1]);
            let dist = ((x2 - x1) as f64).hypot((y2 - y1) as f64);
            let sub = ((dist / 10.0).ceil() as i32).clamp(2, 24);
            let pause = per_seg_ms.map(|ms| (ms / sub as u64).max(3)).unwrap_or(4);
            for k in 1..=sub {
                let t = k as f64 / sub as f64;
                let ix = x1 + ((x2 - x1) as f64 * t).round() as i32;
                let iy = y1 + ((y2 - y1) as f64 * t).round() as i32;
                move_to(ix, iy)?;
                sleep_precise(std::time::Duration::from_millis(pause));
            }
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

fn vk_events_hkl(vk: u16, hkl: HKL, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyExW(vk as u32, MAPVK_VK_TO_VSC, Some(hkl)) } as u16;
    let mut flags = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
    if extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    key(vk, scan, flags)
}

/// True when any printable non-whitespace character in `s` cannot be mapped to a simple hardware
/// keystroke (no Ctrl/Alt/AltGr) on the foreground thread's active Windows keyboard layout.
/// OpenGL/SDL/GHOST apps (e.g. Blender) silently drop `KEYEVENTF_UNICODE` fallbacks for such chars.
pub fn has_unmappable_chars(s: &str) -> bool {
    let fg = unsafe { GetForegroundWindow() };
    let fg_tid = if fg.is_invalid() { 0 } else { unsafe { GetWindowThreadProcessId(fg, None) } };
    let hkl = unsafe { GetKeyboardLayout(fg_tid) };
    for ch in s.chars() {
        if matches!(ch, '\n' | '\r' | '\t' | ' ') {
            continue;
        }
        if (ch as u32) > 0xFFFF {
            return true;
        }
        let scanned = unsafe { VkKeyScanExW(ch as u16, hkl) };
        if scanned == -1 {
            return true;
        }
        let vk = (scanned & 0xFF) as u16;
        let shift_state = ((scanned >> 8) & 0xFF) as u8;
        if vk == 0 || shift_state > 1 {
            return true;
        }
    }
    false
}

/// Type text using real hardware VK+scancode events for every character mappable on the foreground
/// thread's keyboard layout (so OpenGL/GHOST/SDL/DirectInput apps like Blender accept text natively),
/// falling back to layout-independent Unicode packets for unmappable characters.
pub fn type_text(s: &str) -> Result<(), String> {
    let fg = unsafe { GetForegroundWindow() };
    let fg_tid = if fg.is_invalid() { 0 } else { unsafe { GetWindowThreadProcessId(fg, None) } };
    let hkl = unsafe { GetKeyboardLayout(fg_tid) };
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
        if (ch as u32) <= 0xFFFF {
            let scanned = unsafe { VkKeyScanExW(ch as u16, hkl) };
            if scanned != -1 {
                let vk = (scanned & 0xFF) as u16;
                let shift_state = ((scanned >> 8) & 0xFF) as u8;
                // Only use hardware scancode when no Ctrl/Alt/AltGr combo is required.
                if vk != 0 && (shift_state == 0 || shift_state == 1) {
                    if shift_state == 1 {
                        ins.push(vk_events_hkl(VK_SHIFT.0, hkl, false));
                    }
                    ins.push(vk_events_hkl(vk, hkl, false));
                    ins.push(vk_events_hkl(vk, hkl, true));
                    if shift_state == 1 {
                        ins.push(vk_events_hkl(VK_SHIFT.0, hkl, true));
                    }
                    continue;
                }
            }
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

/// Place local file paths onto the current Windows session's clipboard as `CF_HDROP` so `Ctrl+v`
/// pastes files into Explorer, Telegram, Discord, VS Code, Obsidian, Paint, Office, etc.
pub fn write_clipboard_files(paths: &[String]) -> Result<(), String> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::core::BOOL;
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::UI::Shell::DROPFILES;
    const CF_HDROP: u32 = 15;

    if paths.is_empty() {
        return Err("paste_file requires at least one local file path".into());
    }
    let mut wide: Vec<u16> = Vec::new();
    for p in paths {
        let norm = p.replace('/', "\\");
        if !std::path::Path::new(&norm).exists() {
            return Err(format!("file not found: {p}"));
        }
        wide.extend(norm.encode_utf16());
        wide.push(0);
    }
    wide.push(0);

    let hdr_size = std::mem::size_of::<DROPFILES>();
    let total = hdr_size + wide.len() * 2;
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
            match GlobalAlloc(GMEM_MOVEABLE, total) {
                Ok(hmem) => {
                    let ptr = GlobalLock(hmem) as *mut u8;
                    if ptr.is_null() {
                        let _ = GlobalFree(Some(hmem));
                        Err("clipboard GlobalLock failed".into())
                    } else {
                        let df = DROPFILES {
                            pFiles: hdr_size as u32,
                            pt: POINT { x: 0, y: 0 },
                            fNC: BOOL(0),
                            fWide: BOOL(1),
                        };
                        std::ptr::write(ptr as *mut DROPFILES, df);
                        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr.add(hdr_size) as *mut u16, wide.len());
                        let _ = GlobalUnlock(hmem);
                        match SetClipboardData(CF_HDROP, Some(HANDLE(hmem.0))) {
                            Ok(_) => Ok(()),
                            Err(e) => {
                                let _ = GlobalFree(Some(hmem));
                                Err(format!("set clipboard CF_HDROP: {e}"))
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

/// Deliver native cross-process OLE file drag-and-drop (`DoDragDrop` with a Shell `IDataObject`)
/// onto screen point `(screen_x, screen_y)` so both `IDropTarget` (Electron/VS Code/Obsidian/
/// Telegram/Blender/Qt) and `WS_EX_ACCEPTFILES` (`WM_DROPFILES`) windows accept the drop.
pub fn drop_files_ole(paths: &[String], screen_x: i32, screen_y: i32) -> Result<(), String> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, S_OK};
    use windows::Win32::System::Com::{CoTaskMemFree, IDataObject};
    use windows::Win32::System::Ole::{
        DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE, DoDragDrop, IDropSource, IDropSource_Impl,
        OleInitialize, OleUninitialize,
    };
    use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
    use windows::Win32::UI::Shell::{Common::ITEMIDLIST, IShellFolder, SHBindToParent, SHCreateDataObject, SHParseDisplayName};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
        WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::{BOOL, HRESULT, HSTRING, implement, w};

    #[implement(IDropSource)]
    struct AutoDropSource {
        started: Instant,
    }

    impl IDropSource_Impl for AutoDropSource_Impl {
        fn QueryContinueDrag(&self, escape_pressed: BOOL, grf_key_state: MODIFIERKEYS_FLAGS) -> HRESULT {
            let elapsed = self.started.elapsed();
            if escape_pressed.as_bool() || elapsed > Duration::from_millis(900) {
                return DRAGDROP_S_CANCEL;
            }
            if (grf_key_state.0 & MK_LBUTTON.0) == 0 && elapsed >= Duration::from_millis(55) {
                return DRAGDROP_S_DROP;
            }
            if elapsed > Duration::from_millis(450) {
                return DRAGDROP_S_DROP;
            }
            S_OK
        }

        fn GiveFeedback(&self, _dw_effect: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    if paths.is_empty() {
        return Err("drop_file requires at least one local file path".into());
    }
    let norm_paths: Vec<String> = paths
        .iter()
        .map(|p| {
            let norm = p.replace('/', "\\");
            if !std::path::Path::new(&norm).exists() {
                return Err(format!("file not found: {p}"));
            }
            Ok(norm)
        })
        .collect::<Result<_, _>>()?;

    // Run OLE drag-and-drop on a dedicated STA thread with a 1x1 drag-origin window (16px left of
    // target) so `DoDragDrop` owns mouse capture cleanly while the pointer sweeps onto the target.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("ole-drop".into())
        .spawn(move || {
            let run = || -> Result<(), String> {
                unsafe { OleInitialize(None) }.map_err(|e| format!("OleInitialize: {e}"))?;
                struct OleGuard;
                impl Drop for OleGuard {
                    fn drop(&mut self) {
                        unsafe { OleUninitialize() };
                    }
                }
                let _ole = OleGuard;

                let mut pidls: Vec<*mut ITEMIDLIST> = Vec::with_capacity(norm_paths.len());
                for p in &norm_paths {
                    let mut pidl = std::ptr::null_mut();
                    let hp = HSTRING::from(p.as_str());
                    let res = unsafe { SHParseDisplayName(&hp, None, &mut pidl, 0, None) };
                    if let Err(e) = res {
                        for ptr in pidls {
                            unsafe { CoTaskMemFree(Some(ptr as *const _)) };
                        }
                        return Err(format!("SHParseDisplayName({p}): {e}"));
                    }
                    pidls.push(pidl);
                }

                let data_obj: Result<IDataObject, String> = unsafe {
                    if pidls.len() == 1 {
                        let mut child: *mut ITEMIDLIST = std::ptr::null_mut();
                        let folder: IShellFolder = SHBindToParent(pidls[0], Some(&mut child))
                            .map_err(|e| format!("SHBindToParent: {e}"))?;
                        let childs = [child as *const ITEMIDLIST];
                        folder
                            .GetUIObjectOf::<IDataObject>(HWND::default(), &childs, None)
                            .map_err(|e| format!("GetUIObjectOf(IDataObject): {e}"))
                    } else {
                        let const_pidls: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| *p as *const ITEMIDLIST).collect();
                        SHCreateDataObject(None, Some(&const_pidls), None)
                            .map_err(|e| format!("SHCreateDataObject: {e}"))
                    }
                };
                for ptr in pidls {
                    unsafe { CoTaskMemFree(Some(ptr as *const _)) };
                }
                let data_obj = data_obj?;

                let origin_x = (screen_x - 16).max(0);
                let origin = unsafe {
                    CreateWindowExW(
                        WS_EX_TOPMOST,
                        w!("STATIC"),
                        w!(""),
                        WS_POPUP | WS_VISIBLE,
                        origin_x,
                        screen_y,
                        1,
                        1,
                        None,
                        None,
                        None,
                        None,
                    )
                }
                .map_err(|e| format!("create OLE drag origin window: {e}"))?;
                struct WndGuard(HWND);
                impl Drop for WndGuard {
                    fn drop(&mut self) {
                        unsafe {
                            let _ = DestroyWindow(self.0);
                        }
                    }
                }
                let _wnd = WndGuard(origin);

                let _ = bring_to_front(origin);
                let _ = move_to(origin_x, screen_y);
                let _ = send(&[mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0)]);
                sleep_precise(Duration::from_millis(20));
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                let finished = Arc::new(AtomicBool::new(false));
                let fin_feeder = finished.clone();
                let feeder = std::thread::spawn(move || {
                    sleep_precise(Duration::from_millis(35));
                    let _ = move_to(screen_x - 10, screen_y);
                    sleep_precise(Duration::from_millis(25));
                    let _ = move_to(screen_x - 4, screen_y);
                    sleep_precise(Duration::from_millis(25));
                    let _ = move_to(screen_x, screen_y);
                    sleep_precise(Duration::from_millis(45));
                    let _ = send(&[mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0)]);
                    // Bounded watchdog: if DoDragDrop did not exit after LEFTUP, nudge mouse/Esc so
                    // its modal loop can never deadlock the session agent.
                    for step in 0..14 {
                        sleep_precise(Duration::from_millis(50));
                        if fin_feeder.load(Ordering::Relaxed) {
                            return;
                        }
                        if step == 4 {
                            let _ = move_to(screen_x + 1, screen_y);
                            let _ = send(&[mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0)]);
                        } else if step >= 9 {
                            let _ = send(&[vk_events(VK_ESCAPE.0, false), vk_events(VK_ESCAPE.0, true)]);
                        }
                    }
                });

                let src: IDropSource = AutoDropSource { started: Instant::now() }.into();
                let mut effect = DROPEFFECT_NONE;
                let hr = unsafe { DoDragDrop(&data_obj, &src, DROPEFFECT_COPY | DROPEFFECT_LINK, &mut effect) };
                finished.store(true, Ordering::Relaxed);
                let _ = feeder.join();
                let _ = send(&[mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0)]);

                if hr == DRAGDROP_S_DROP && effect != DROPEFFECT_NONE {
                    Ok(())
                } else if hr == DRAGDROP_S_DROP {
                    Err("target rejected OLE file drop (DROPEFFECT_NONE); try key=\"paste_file\" or check drop zone coordinates".into())
                } else {
                    Err(format!("OLE file drop did not complete (hr=0x{:08X}, effect={})", hr.0 as u32, effect.0))
                }
            };
            let _ = tx.send(run());
        })
        .map_err(|e| format!("spawn ole-drop: {e}"))?;

    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(res) => res,
        // Some apps open a modal confirmation dialog inside IDropTarget::Drop; the drop was delivered.
        Err(_) => Ok(()),
    }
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

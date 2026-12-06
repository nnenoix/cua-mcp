//! HUD checks: marks follow the agent's actions, the overlay never takes focus or clicks, it hides
//! for games, and what it costs per step. `hudshots` renders the color variants for the user.

use std::time::{Duration, Instant};

use cua_mcp::client::{Client, Elicit};
use cua_mcp::engine::Frame;
use cua_mcp::hud::paint;
use serde_json::{Value, json};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GWL_EXSTYLE, GetAncestor, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, IsWindowVisible, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WindowFromPoint,
};

use super::{Report, TestInstance, kill_pid, save_frame, stats, status, watchdog};

fn hud_of(c: &Client) -> Value {
    status(c)["hud"].clone()
}

/// Poll the HUD status until `pred` holds or `ms` pass: (held, last status, waited ms).
fn wait_hud(c: &Client, ms: u64, pred: impl Fn(&Value) -> bool) -> (bool, Value, u128) {
    let t0 = Instant::now();
    loop {
        let h = hud_of(c);
        if pred(&h) {
            return (true, h, t0.elapsed().as_millis());
        }
        if t0.elapsed() > Duration::from_millis(ms) {
            return (false, h, t0.elapsed().as_millis());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn hud_hwnd(h: &Value) -> Option<HWND> {
    cua_mcp::win::hwnd_from(h["hwnd"].as_str()?)
}

fn launch(c: &Client) -> Option<String> {
    let (e, t) = c.call("target", json!({"action": "launch", "app": "fx-win32", "isolate": "none"})).ok()?;
    (!e).then(|| t.split_whitespace().next().unwrap_or("").to_string())
}

fn fixture_window() -> Option<HWND> {
    let find = || {
        cua_mcp::win::running_processes()
            .into_iter()
            .filter(|(_, n)| n == "fx-win32.exe")
            .flat_map(|(p, _)| cua_mcp::win::windows_of(p))
            .find(|h| cua_mcp::win::title(*h) == "FX Win32 Test")
            .map(|h| h.0 as isize)
    };
    find().or_else(|| cua_mcp::win::on_desktop("Default", find).ok().flatten()).map(|r| HWND(r as *mut _))
}

fn fg_exe() -> String {
    let h = unsafe { GetForegroundWindow() };
    if h.is_invalid() {
        return String::new();
    }
    cua_mcp::win::exe_name(&cua_mcp::win::process_path(cua_mcp::win::pid_of(h))).to_lowercase()
}

fn click_add(c: &Client, wid: &str) -> (bool, String) {
    c.call("act", json!({"target_id": wid, "steps": [{"op": "click", "name": "Add"}]})).unwrap_or((true, "no reply".into()))
}

/// act p50/p95 over `n` single clicks.
fn act_ms(c: &Client, wid: &str, n: usize) -> (f64, f64) {
    let _ = stats(c, true);
    for _ in 0..n {
        let _ = click_add(c, wid);
    }
    let s = stats(c, true);
    (s["act"]["p50_ms"].as_f64().unwrap_or(f64::MAX), s["act"]["p95_ms"].as_f64().unwrap_or(f64::MAX))
}

fn finish_instance(c: Client, wid: &str) {
    let _ = c.call("target", json!({"action": "close", "target_id": wid}));
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(master);
}

fn point_of(h: &Value) -> (i32, i32) {
    (h["last"]["point"][0].as_i64().unwrap_or(0) as i32, h["last"]["point"][1].as_i64().unwrap_or(0) as i32)
}

pub fn hud() -> i32 {
    let mut r = Report::new();
    let watch = watchdog::start();

    // HUD on, drawn over the parked window: marks, window properties, click-through, fade.
    let mut ti = TestInstance::new("hud");
    ti.envs.push(("CUA_HUD_OFFSCREEN", "1".into()));
    let c = ti.client(Elicit::Accept).expect("client");
    let Some(wid) = launch(&c) else {
        r.check("launch fx-win32", false, "");
        return r.finish();
    };
    let fx = fixture_window();
    let frame = fx.and_then(cua_mcp::win::frame_bounds);
    let (e, t) = click_add(&c, &wid);
    r.check("click through act", !e, t.lines().next().unwrap_or(""));
    let (ok, h, ms) = wait_hud(&c, 500, |h| h["shown"] == true && h["marks"] == 1);
    let p = point_of(&h);
    let in_window = frame.is_some_and(|f| (f.left..f.right).contains(&p.0) && (f.top..f.bottom).contains(&p.1));
    r.check(
        "mark drawn over the clicked element (parked window, so off-screen)",
        ok && in_window && h["last"]["click"] == true && h["last"]["rect"].is_array(),
        format!("after {ms} ms: point {p:?} in window {frame:?}; hidden_for {}", h["hidden_for"]),
    );
    let hw = hud_hwnd(&h);
    let ex = hw.map_or(0, |w| unsafe { GetWindowLongPtrW(w, GWL_EXSTYLE) } as u32);
    let need = WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0;
    let not_topmost = (ex & WS_EX_TOPMOST.0) == 0;
    r.check(
        "overlay: layered, click-through, no-activate, no taskbar button, not globally topmost",
        ex & need == need && not_topmost,
        format!("ex-style {ex:#x}"),
    );
    let rect = hw.map(|w| {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetWindowRect(w, &mut rc);
        }
        rc
    });
    let visible = hw.is_some_and(|w| unsafe { IsWindowVisible(w) }.as_bool());
    r.check(
        "overlay window sits on the mark",
        visible && rect.is_some_and(|rc| json!([rc.left, rc.top, rc.right, rc.bottom]) == h["bounds"]),
        format!("{rect:?} vs bounds {}", h["bounds"]),
    );
    let under = unsafe { WindowFromPoint(POINT { x: p.0, y: p.1 }) };
    let root = unsafe { GetAncestor(under, GA_ROOT) };
    r.check(
        "hit-testing passes through the overlay to the app",
        hw.is_some_and(|w| under != w && root != w) && fx.is_some_and(|f| root == f),
        format!("WindowFromPoint {:?} root {:?}, app {:?}, hud {:?}", under.0, root.0, fx.map(|f| f.0), hw.map(|w| w.0)),
    );
    let (gone, h2, ms) = wait_hud(&c, 2500, |h| h["shown"] == false);
    let destroyed = hw.is_some_and(|w| !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(w)) }.as_bool());
    r.check(
        "fades out, then the window is destroyed (no GPU surface while idle)",
        gone && destroyed && h2["hwnd"] == "",
        format!("hidden {ms} ms after the check; window gone {destroyed}"),
    );
    let (e, t) = c
        .call("act", json!({"target_id": wid, "steps": [
            {"op": "type", "name": "Name:", "text": "Ada"},
            {"op": "click", "name": "Agree to terms"},
            {"op": "select", "name": "City:", "text": "Paris"},
            {"op": "click", "name": "Submit", "expect": "text:Submitted: Ada, Paris, agree=true"}
        ]}))
        .unwrap_or((true, "no reply".into()));
    let (ok, h, _) = wait_hud(&c, 500, |h| h["marks"] == 5);
    r.check(
        "a 4-step batch adds 4 marks and ends on Submit",
        !e && ok && h["last"]["click"] == true,
        format!("marks {}; {}", h["marks"], t.lines().next().unwrap_or("")),
    );
    let (on50, on95) = act_ms(&c, &wid, 30);
    let threads_on = status(&c)["threads"].as_u64().unwrap_or(0);
    finish_instance(c, &wid);

    // HUD off: the same clicks, for the cost.
    let mut tb = TestInstance::new("hudoff");
    tb.envs.push(("CUA_HUD", "0".into()));
    let c = tb.client(Elicit::Accept).expect("client");
    let off = hud_of(&c);
    if let Some(wid) = launch(&c) {
        let (off50, off95) = act_ms(&c, &wid, 30);
        let threads_off = status(&c)["threads"].as_u64().unwrap_or(0);
        r.check("the HUD adds at most one (waiting) thread", threads_on <= threads_off + 1, format!("threads with HUD {threads_on}, without {threads_off}"));
        r.check(
            "CUA_HUD=0 turns it off; cost per click step is small",
            off["enabled"] == false && on95 <= off95 + 5.0,
            format!("act p50/p95 with HUD {on50:.2}/{on95:.2} ms, without {off50:.2}/{off95:.2} ms"),
        );
        finish_instance(c, &wid);
    }

    // Default: marks on parked (off-screen) windows are not drawn at all.
    let td = TestInstance::new("hudpark");
    let c = td.client(Elicit::Accept).expect("client");
    if let Some(wid) = launch(&c) {
        let _ = click_add(&c, &wid);
        let (ok, h, _) = wait_hud(&c, 500, |h| h["marks"] == 1);
        r.check(
            "marks on off-screen targets are skipped: no window, nothing drawn",
            ok && h["offscreen"] == 1 && h["shown"] == false && h["hwnd"] == "",
            format!("marks {}, offscreen {}, shown {}, hwnd {:?}", h["marks"], h["offscreen"], h["shown"], h["hwnd"]),
        );
        finish_instance(c, &wid);
    }

    // The app in front listed as a game: the HUD stays hidden.
    let fg = fg_exe();
    let mut tc = TestInstance::new("hudgame");
    tc.envs.push(("CUA_GAMES", fg.clone()));
    tc.envs.push(("CUA_HUD_OFFSCREEN", "1".into()));
    let c = tc.client(Elicit::Accept).expect("client");
    if let Some(wid) = launch(&c) {
        let _ = click_add(&c, &wid);
        let (ok, h, _) = wait_hud(&c, 500, |h| h["marks"] == 1);
        let still = fg_exe() == fg;
        r.check(
            "a listed game in front keeps the HUD hidden",
            !still || (ok && h["shown"] == false && h["hidden_for"] == format!("{fg} is in front")),
            format!("foreground {fg} (unchanged: {still}): shown {}, hidden_for {}", h["shown"], h["hidden_for"]),
        );
        finish_instance(c, &wid);
    }

    let w = watch.stop();
    let v = w.violations();
    let hud_in_front = w.fg.iter().any(|f| f.process.eq_ignore_ascii_case("cua-mcp.exe"));
    r.check(
        "FocusWatchdog: 0 violations, the HUD never in front",
        v.is_empty() && !hud_in_front,
        if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") },
    );
    r.finish()
}

/// Opaque background + premultiplied HUD layer.
fn composite(bg: &Frame, hud: &paint::Canvas) -> Frame {
    let mut out = bg.clone();
    for (o, h) in out.bgra.chunks_exact_mut(4).zip(hud.px.chunks_exact(4)) {
        let inv = 255 - h[3] as u32;
        for i in 0..3 {
            o[i] = (h[i] as u32 + o[i] as u32 * inv / 255).min(255) as u8;
        }
        o[3] = 255;
    }
    out
}

fn crop(f: &Frame, x: i32, y: i32, w: i32, h: i32) -> Frame {
    let mut bgra = vec![255u8; (w * h * 4) as usize];
    for row in 0..h {
        for col in 0..w {
            let (sx, sy) = (x + col, y + row);
            if sx >= 0 && sy >= 0 && (sx as u32) < f.width && (sy as u32) < f.height {
                let s = ((sy as u32 * f.width + sx as u32) * 4) as usize;
                let d = ((row * w + col) * 4) as usize;
                bgra[d..d + 4].copy_from_slice(&f.bgra[s..s + 4]);
            }
        }
    }
    Frame { width: w as u32, height: h as u32, bgra }
}

fn side_by_side(parts: &[Frame], gap: u32) -> Frame {
    let h = parts.iter().map(|p| p.height).max().unwrap_or(0);
    let w = parts.iter().map(|p| p.width).sum::<u32>() + gap * parts.len().saturating_sub(1) as u32;
    let mut bgra = vec![255u8; (w * h * 4) as usize];
    let mut x0 = 0;
    for p in parts {
        for y in 0..p.height {
            let s = (y * p.width * 4) as usize;
            let d = ((y * w + x0) * 4) as usize;
            bgra[d..d + (p.width * 4) as usize].copy_from_slice(&p.bgra[s..s + (p.width * 4) as usize]);
        }
        x0 += p.width + gap;
    }
    Frame { width: w, height: h, bgra }
}

/// Render every HUD color variant over the real fx-win32 window at a real mark.
pub fn hudshots(dir: &str) -> i32 {
    let _ = std::fs::create_dir_all(dir);
    let ti = TestInstance::new("hudshot");
    let c = ti.client(Elicit::Accept).expect("client");
    let Some(wid) = launch(&c) else { return 1 };
    let _ = click_add(&c, &wid);
    let (_, h, _) = wait_hud(&c, 500, |h| h["marks"] == 1);
    let Some(fx) = fixture_window() else { return 1 };
    let bg = match cua_mcp::vision::capture_window(fx) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("capture: {e}");
            return 1;
        }
    };
    let (cx, cy, _, _) = cua_mcp::win::client_rect_screen(fx).unwrap_or_default();
    let (px, py) = point_of(&h);
    let rc = &h["last"]["rect"];
    let n = |i: usize| rc[i].as_f64().unwrap_or(0.0) as f32;
    let (rx, ry) = (n(0) - cx as f32, n(1) - cy as f32);
    let scale = cua_mcp::hud::monitor_scale(px, py);
    let mut crops = Vec::new();
    for (name, st) in paint::STYLES {
        // Mid-click: box, ghost cursor and the ripple.
        let scene = paint::Scene {
            rect: Some([rx, ry, rx + n(2), ry + n(3)]),
            cursor: Some(((px - cx) as f32, (py - cy) as f32)),
            ripple: Some(0.4),
            scale,
        };
        let out = composite(&bg, &paint::render(&scene, bg.width as i32, bg.height as i32, &st));
        save_frame(&out, &format!("{dir}/hud-{name}.png"));
        let (w, ht) = ((300.0 * scale) as i32, (150.0 * scale) as i32);
        let x0 = ((px - cx) - w / 3).clamp(0, (bg.width as i32 - w).max(0));
        let y0 = ((py - cy) - ht / 2).clamp(0, (bg.height as i32 - ht).max(0));
        crops.push(crop(&out, x0, y0, w, ht));
    }
    save_frame(&side_by_side(&crops, 12), &format!("{dir}/hud-variants.png"));
    finish_instance(c, &wid);
    0
}

//! Page input: pointer resolution, clicks, drags, mouse buttons, keys, typing, scroll and page dialogs.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::cdp::Cdp;
use super::{T_CALL, WebDriver, WebMode, js_str, key_ref, keys, parse_frame_key};
use crate::engine::{DAction, Pointer};
use crate::model::Rect;
use crate::steps::{Button, Chord, Mods};

pub(super) struct DragPlan {
    pub moves: Vec<((f64, f64), u64)>,
    pub end_pos: (f64, f64),
    pub release_settle_ms: u64,
}

impl WebDriver {
    fn mouse(&self, target: &str, kind: &str, pos: (f64, f64), btn: (&str, i64, i64), mods: Mods) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let (x, y) = pos;
        let (button, buttons, count) = btn;
        let mut p = json!({"type": kind, "x": x, "y": y, "button": button, "buttons": buttons, "clickCount": count});
        let mask = keys::mod_mask(mods) | ps.data.lock().unwrap().held_mods;
        if mask != 0 {
            p["modifiers"] = Value::from(mask);
        }
        cdp.call_unless(
            Some(&sid),
            "Input.dispatchMouseEvent",
            p,
            T_CALL,
            || ps.data.lock().unwrap().dialog.is_some(),
        )?;
        ps.data.lock().unwrap().last_mouse = Some((x, y));
        Ok(())
    }

    /// Fire-and-forget mouseMoved: the awaited press or release after it flushes Blink's queue, throttled to 1 Hz in background tabs.
    fn mouse_moved_pipelined(&self, target: &str, pos: (f64, f64), btn: (&str, i64, i64), mods: Mods) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let (x, y) = pos;
        let (button, buttons, count) = btn;
        let mut p = json!({"type": "mouseMoved", "x": x, "y": y, "button": button, "buttons": buttons, "clickCount": count});
        let mask = keys::mod_mask(mods) | ps.data.lock().unwrap_or_else(|e| e.into_inner()).held_mods;
        if mask != 0 {
            p["modifiers"] = Value::from(mask);
        }
        cdp.send_pipelined(Some(&sid), "Input.dispatchMouseEvent", p)?;
        ps.data.lock().unwrap_or_else(|e| e.into_inner()).last_mouse = Some((x, y));
        Ok(())
    }

    fn mouse_batch(&self, target: &str, events: Vec<Value>, end_pos: (f64, f64), timeout: Duration) -> Result<bool, String> {
        if !matches!(self.mode, WebMode::LiveBridge(_)) {
            return Ok(false);
        }
        let (cdp, sid, ps) = self.attach(target)?;
        match cdp.call_unless(
            Some(&sid),
            "Cua.mouseBatch",
            json!({"events": events}),
            timeout,
            || ps.data.lock().unwrap_or_else(|e| e.into_inner()).dialog.is_some(),
        ) {
            Ok(_) => {
                ps.data.lock().unwrap_or_else(|e| e.into_inner()).last_mouse = Some(end_pos);
                Ok(true)
            }
            Err(e) if e.contains("unsupported") || e.contains("wasn't found") => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// CSS-pixel point (and optional element bounding box) for a pointer, scrolling the element into view.
    fn css_point(&self, target: &str, at: &Pointer) -> Result<(f64, f64, Option<Rect>), String> {
        let box_from = |r: &Value, ox: f64, oy: f64| -> Option<Rect> {
            let (rx, ry, rw, rh) = (r["rx"].as_f64()?, r["ry"].as_f64()?, r["rw"].as_f64()?, r["rh"].as_f64()?);
            (rw > 0.0 && rh > 0.0).then_some(Rect { x: ox + rx, y: oy + ry, w: rw, h: rh })
        };
        match at {
            Pointer::Pixel(x, y) => {
                let (cx, cy) = self.view(target)?.css(*x, *y);
                Ok((cx, cy, None))
            }
            Pointer::Key(k) => {
                if let Some((frame_id, inner)) = parse_frame_key(k) {
                    let (cdp, parent_sid, _) = self.attach(target)?;
                    self.scroll_subframe_into_view(&cdp, &parent_sid, frame_id);
                    let r = self.eval_subframe(target, frame_id, &format!("__cua.point({})", js_str(inner)), false, T_CALL)?;
                    if let Some(err) = r["err"].as_str() {
                        return Err(err.to_string());
                    }
                    let (ox, oy, _, _) = self.subframe_box(&cdp, &parent_sid, frame_id).ok_or("iframe is not visible")?;
                    return Ok((ox + r["x"].as_f64().unwrap_or(0.0), oy + r["y"].as_f64().unwrap_or(0.0), box_from(&r, ox, oy)));
                }
                let r = self.eval(target, &format!("__cua.point({})", js_str(k)), false, T_CALL)?;
                if let Some(err) = r["err"].as_str() {
                    if err == "covered" {
                        let by = r["by"].as_str().map(key_ref).unwrap_or_else(|| r["byText"].as_str().unwrap_or("").to_string());
                        return Err(format!("covered by {by}; close or act on that first"));
                    }
                    return Err(err.to_string());
                }
                Ok((r["x"].as_f64().unwrap_or(0.0), r["y"].as_f64().unwrap_or(0.0), box_from(&r, 0.0, 0.0)))
            }
        }
    }

    fn button_cdp(button: Button) -> (&'static str, i64) {
        match button {
            Button::Left => ("left", 1),
            Button::Right => ("right", 2),
            Button::Middle => ("middle", 4),
            Button::Back => ("back", 8),
            Button::Forward => ("forward", 16),
        }
    }

    fn glide_points(from: (f64, f64), to: (f64, f64)) -> Vec<(f64, f64)> {
        let mut pts = Vec::new();
        let dx = to.0 - from.0;
        let dy = to.1 - from.1;
        let dist = dx.hypot(dy);
        if dist >= 4.0 {
            let steps = ((dist / 55.0).round() as usize).clamp(5, 9);
            let bend = (dist * 0.08).clamp(4.0, 22.0);
            let sign = if ((to.0 as i64) ^ (to.1 as i64)) & 1 == 0 { 1.0 } else { -1.0 };
            let nx = -dy / dist;
            let ny = dx / dist;
            let cx = (from.0 + to.0) * 0.5 + nx * bend * sign;
            let cy = (from.1 + to.1) * 0.5 + ny * bend * sign;
            for i in 1..steps {
                let u = i as f64 / steps as f64;
                let t = 1.0 - (1.0 - u) * (1.0 - u);
                let omt = 1.0 - t;
                let ix = omt * omt * from.0 + 2.0 * omt * t * cx + t * t * to.0;
                let iy = omt * omt * from.1 + 2.0 * omt * t * cy + t * t * to.1;
                pts.push((ix, iy));
            }
        }
        pts.push(to);
        pts
    }

    /// Move the pointer to `to` ahead of a press; on live user tabs or stealth mode, interpolate a short curved
    /// pointer path from the last mouse position so pointer-event listeners observe a continuous trajectory.
    fn glide_mouse(&self, target: &str, to: (f64, f64), mods: Mods) -> Result<(), String> {
        if !self.is_live() && !self.cfg.stealth {
            return self.mouse(target, "mouseMoved", to, ("none", 0, 0), mods);
        }
        let ps = self.page_state(target)?;
        let from = ps
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_mouse
            .unwrap_or(((to.0 - 48.0).max(4.0), (to.1 - 32.0).max(4.0)));
        let pts = Self::glide_points(from, to);
        if matches!(self.mode, WebMode::LiveBridge(_)) && pts.len() > 1 {
            let (cdp, sid, _) = self.attach(target)?;
            let mask = keys::mod_mask(mods) | ps.data.lock().unwrap_or_else(|e| e.into_inner()).held_mods;
            let events: Vec<Value> = pts
                .iter()
                .enumerate()
                .map(|(idx, (ix, iy))| {
                    let mut ev = json!({"type": "mouseMoved", "x": ix, "y": iy, "button": "none", "buttons": 0, "clickCount": 0});
                    if mask != 0 {
                        ev["modifiers"] = Value::from(mask);
                    }
                    if idx + 1 < pts.len() {
                        ev["delayMs"] = Value::from(5);
                    }
                    ev
                })
                .collect();
            match cdp.call_unless(
                Some(&sid),
                "Cua.mouseBatch",
                json!({"events": events}),
                T_CALL,
                || ps.data.lock().unwrap_or_else(|e| e.into_inner()).dialog.is_some(),
            ) {
                Ok(_) => {
                    ps.data.lock().unwrap_or_else(|e| e.into_inner()).last_mouse = Some(to);
                    return Ok(());
                }
                Err(e) if e.contains("unsupported") || e.contains("wasn't found") => {}
                Err(e) => return Err(e),
            }
        }
        for (idx, p) in pts.iter().enumerate() {
            if ps.data.lock().unwrap_or_else(|e| e.into_inner()).dialog.is_some() {
                return Ok(());
            }
            self.mouse_moved_pipelined(target, *p, ("none", 0, 0), mods)?;
            if idx + 1 < pts.len() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(())
    }

    fn click(&self, target: &str, at: &Pointer, button: Button, count: u8, mods: Mods) -> Result<(), String> {
        let (x, y, rect) = self.css_point(target, at)?;
        self.hud_at(target, x, y, true, "клик", rect);
        let (b, bs) = Self::button_cdp(button);
        // On LiveBridge (MV3 extension), execute the curved glide + press/release sequence in ONE
        // IPC round-trip inside the extension instead of 10-12 sequential Native Messaging hops.
        if matches!(self.mode, WebMode::LiveBridge(_)) {
            let (cdp, sid, ps) = self.attach(target)?;
            let (from, mask) = {
                let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
                (
                    d.last_mouse.unwrap_or(((x - 48.0).max(4.0), (y - 32.0).max(4.0))),
                    keys::mod_mask(mods) | d.held_mods,
                )
            };
            let pts = Self::glide_points(from, (x, y));
            let mut events: Vec<Value> = Vec::with_capacity(pts.len() + count as usize * 2);
            for (idx, (ix, iy)) in pts.iter().enumerate() {
                let mut ev = json!({"type": "mouseMoved", "x": ix, "y": iy, "button": "none", "buttons": 0, "clickCount": 0});
                if mask != 0 {
                    ev["modifiers"] = Value::from(mask);
                }
                if idx + 1 < pts.len() {
                    ev["delayMs"] = Value::from(5);
                }
                events.push(ev);
            }
            let jitter = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0))
                % 25;
            for c in 1..=count as i64 {
                let mut down = json!({"type": "mousePressed", "x": x, "y": y, "button": b, "buttons": bs, "clickCount": c, "delayMs": 38 + jitter});
                let mut up = json!({"type": "mouseReleased", "x": x, "y": y, "button": b, "buttons": 0, "clickCount": c});
                if mask != 0 {
                    down["modifiers"] = Value::from(mask);
                    up["modifiers"] = Value::from(mask);
                }
                if c < count as i64 {
                    up["delayMs"] = Value::from(40);
                }
                events.push(down);
                events.push(up);
            }
            match cdp.call_unless(
                Some(&sid),
                "Cua.mouseBatch",
                json!({"events": events}),
                T_CALL,
                || ps.data.lock().unwrap_or_else(|e| e.into_inner()).dialog.is_some(),
            ) {
                Ok(_) => {
                    ps.data.lock().unwrap_or_else(|e| e.into_inner()).last_mouse = Some((x, y));
                    return Ok(());
                }
                Err(e) if e.contains("unsupported") || e.contains("wasn't found") => {}
                Err(e) => return Err(e),
            }
        }
        self.glide_mouse(target, (x, y), mods)?;
        let ps = self.page_state(target)?;
        for c in 1..=count as i64 {
            self.mouse(target, "mousePressed", (x, y), (b, bs, c), mods)?;
            if (self.is_live() || self.cfg.stealth) && ps.data.lock().unwrap_or_else(|e| e.into_inner()).dialog.is_none() {
                let jitter = (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos() as u64)
                    .unwrap_or(0))
                    % 25;
                std::thread::sleep(Duration::from_millis(38 + jitter));
            }
            self.mouse(target, "mouseReleased", (x, y), (b, 0, c), mods)?;
            if ps.data.lock().unwrap_or_else(|e| e.into_inner()).dialog.is_some() {
                break;
            }
            if (self.is_live() || self.cfg.stealth) && c < count as i64 {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        Ok(())
    }

    /// `edge` moves (first after the press, last before the release) are awaited: a native drag starts while the page handles them.
    fn drag_moved(&self, target: &str, pos: (f64, f64), btn: (&str, i64, i64), mods: Mods, edge: bool) -> Result<(), String> {
        if edge { self.mouse(target, "mouseMoved", pos, btn, mods) } else { self.mouse_moved_pipelined(target, pos, btn, mods) }
    }

    /// Build drag trajectory points `(pos, delay_ms)` + final release position + pre-release settle.
    /// `human == false`: smooth cubic S-curve landing exact on `to` with ZERO overshoot (safe for
    /// scrollbars, file drag-to-folder, window borders, Kanban columns).
    /// `human == true` (CAPTCHA slider/puzzle): minimum-jerk quintic S-curve, perpendicular micro-drift
    /// (±1-3 px), 6-14% overshoot (clamped to 8-32 px and viewport bounds), slower damped pullback,
    /// settle pause (45-85 ms), and ±1-2 px natural endpoint micro-variance.
    pub(super) fn drag_trajectory(
        from: (f64, f64),
        to: (f64, f64),
        duration_ms: Option<u64>,
        human: bool,
        viewport: Option<(f64, f64)>,
        seed: u64,
    ) -> DragPlan {
        let clamp_vp = |(x, y): (f64, f64)| -> (f64, f64) {
            match viewport {
                Some((vw, vh)) if vw >= 8.0 && vh >= 8.0 => (x.clamp(1.0, vw - 1.0), y.clamp(1.0, vh - 1.0)),
                _ => (x, y),
            }
        };
        let dx = to.0 - from.0;
        let dy = to.1 - from.1;
        let dist = dx.hypot(dy);
        if !human || dist < 12.0 {
            let (steps, pause_ms) = match duration_ms {
                Some(ms) => {
                    let s = (ms / 12).clamp(10, 120) as usize;
                    (s, (ms / s as u64).max(4))
                }
                None => (12, 6),
            };
            let mut pts = Vec::with_capacity(steps);
            for i in 1..=steps {
                let u = i as f64 / steps as f64;
                // Smooth cubic S-curve (3u^2 - 2u^3), landing exact on `to` at u=1.
                let s = if i == steps { 1.0 } else { u * u * (3.0 - 2.0 * u) };
                let p = if i == steps { to } else { (from.0 + dx * s, from.1 + dy * s) };
                pts.push((p, if i < steps { pause_ms } else { 0 }));
            }
            return DragPlan { moves: pts, end_pos: to, release_settle_ms: 0 };
        }

        // Deterministic xorshift64* PRNG from `seed` (wall-clock nanos in prod, fixed in tests).
        let mut st = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut next_u01 = || -> f64 {
            st ^= st >> 12;
            st ^= st << 25;
            st ^= st >> 27;
            let v = st.wrapping_mul(0x2545_F491_4F6C_DD1D);
            ((v >> 11) as f64) / ((1u64 << 53) as f64)
        };

        let ux = dx / dist;
        let uy = dy / dist;
        let px = -uy;
        let py = ux;

        // Slight natural stopping imperfection (±1.5 px along, ±1.2 px perpendicular).
        let err_along = (next_u01() * 2.0 - 1.0) * 1.5;
        let err_perp = (next_u01() * 2.0 - 1.0) * 1.2;
        let end = clamp_vp((to.0 + ux * err_along + px * err_perp, to.1 + uy * err_along + py * err_perp));

        let use_overshoot = dist >= 24.0;
        let over_frac = 0.06 + next_u01() * 0.08;
        let over_px = if use_overshoot { (dist * over_frac).clamp(8.0, 32.0) } else { 0.0 };
        let peak = clamp_vp((end.0 + ux * over_px, end.1 + uy * over_px));

        let total_ms = duration_ms.unwrap_or_else(|| (360.0 + dist * 0.65 + next_u01() * 140.0).clamp(380.0, 720.0) as u64);
        let fwd_steps = ((dist / 10.0).round() as usize).clamp(14, 28);
        let back_steps = if use_overshoot { 5 + (next_u01() * 3.0) as usize } else { 0 };
        let drift_sign = if next_u01() < 0.5 { 1.0 } else { -1.0 };
        let drift_amp = (1.1 + next_u01() * 1.7) * drift_sign;
        let wobble_phase = next_u01() * std::f64::consts::TAU;

        let fwd_base_ms = ((total_ms as f64 * 0.62) / fwd_steps as f64).clamp(7.0, 22.0);
        let mut pts = Vec::with_capacity(fwd_steps + back_steps);
        for i in 1..=fwd_steps {
            let u = i as f64 / fwd_steps as f64;
            // Minimum-jerk quintic S-curve: slow launch, fast cruise, smooth decel.
            let s = u * u * u * (10.0 + u * (-15.0 + 6.0 * u));
            let arch = (std::f64::consts::PI * u).sin();
            let perp = drift_amp * arch + (u * std::f64::consts::TAU * 1.5 + wobble_phase).sin() * 0.55 * arch;
            let p = clamp_vp((from.0 + (peak.0 - from.0) * s + px * perp, from.1 + (peak.1 - from.1) * s + py * perp));
            // Slightly slower near launch and deceleration peak, faster mid-flight.
            let speed_factor = 1.35 - 0.65 * arch;
            let delay = if i == fwd_steps && use_overshoot {
                (35.0 + next_u01() * 30.0).round() as u64
            } else {
                (fwd_base_ms * speed_factor * (0.85 + next_u01() * 0.3)).round().clamp(5.0, 35.0) as u64
            };
            pts.push((p, delay));
        }

        if use_overshoot {
            let back_base_ms = ((total_ms as f64 * 0.24) / back_steps as f64).clamp(12.0, 28.0);
            for i in 1..=back_steps {
                let u = i as f64 / back_steps as f64;
                // Cubic ease-out pullback from overshoot peak to final target.
                let omt = 1.0 - u;
                let s = 1.0 - omt * omt * omt;
                let settle_perp = (1.0 - u) * drift_amp * 0.25;
                let p = if i == back_steps {
                    end
                } else {
                    clamp_vp((peak.0 + (end.0 - peak.0) * s + px * settle_perp, peak.1 + (end.1 - peak.1) * s + py * settle_perp))
                };
                let delay = if i < back_steps {
                    (back_base_ms * (0.85 + next_u01() * 0.35)).round().clamp(8.0, 38.0) as u64
                } else {
                    0
                };
                pts.push((p, delay));
            }
        }
        let release_settle_ms = (45.0 + next_u01() * 40.0).round() as u64;
        DragPlan { moves: pts, end_pos: end, release_settle_ms }
    }

    #[allow(clippy::too_many_arguments)]
    fn drag(&self, target: &str, from: &Pointer, to: &Pointer, button: Button, mods: Mods, duration_ms: Option<u64>, human: bool) -> Result<(), String> {
        let (x1, y1, rect1) = self.css_point(target, from)?;
        let (x2, y2, rect2) = self.css_point(target, to)?;
        self.hud_at(target, x1, y1, true, "перетаскивание", rect1);
        let (b, bs) = Self::button_cdp(button);
        let ps = self.page_state(target)?;
        let vp = self.view(target).ok().map(|v| (v.vw, v.vh));
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0xCAFE_BABE);
        let DragPlan { moves, end_pos, release_settle_ms } = Self::drag_trajectory((x1, y1), (x2, y2), duration_ms, human, vp, seed);
        let press_delay = if human { 28 + (seed % 24) } else { moves.first().map_or(6, |m| m.1.max(4)) };
        if matches!(self.mode, WebMode::LiveBridge(_)) {
            let mask = keys::mod_mask(mods) | ps.data.lock().unwrap_or_else(|e| e.into_inner()).held_mods;
            let mut events: Vec<Value> = Vec::with_capacity(moves.len() + 3);
            let push_ev = |events: &mut Vec<Value>, kind: &str, x: f64, y: f64, eb: &str, ebs: i64, cc: i64, delay: u64| {
                let mut ev = json!({"type": kind, "x": x, "y": y, "button": eb, "buttons": ebs, "clickCount": cc});
                if mask != 0 {
                    ev["modifiers"] = Value::from(mask);
                }
                if delay > 0 {
                    ev["delayMs"] = Value::from(delay);
                }
                events.push(ev);
            };
            push_ev(&mut events, "mouseMoved", x1, y1, "none", 0, 0, 0);
            push_ev(&mut events, "mousePressed", x1, y1, b, bs, 1, press_delay);
            for (idx, ((ix, iy), delay)) in moves.iter().enumerate() {
                let d = if idx + 1 == moves.len() { release_settle_ms } else { *delay };
                push_ev(&mut events, "mouseMoved", *ix, *iy, b, bs, 0, d);
                if idx == 0 || idx + 1 == moves.len() {
                    sync_last(&mut events);
                }
            }
            push_ev(&mut events, "mouseReleased", end_pos.0, end_pos.1, b, 0, 1, 0);
            let planned_ms: u64 = press_delay + release_settle_ms + moves.iter().map(|m| m.1).sum::<u64>();
            let timeout = T_CALL.max(Duration::from_millis(planned_ms + 15_000));
            if self.mouse_batch(target, events, end_pos, timeout)? {
                self.hud_at(target, end_pos.0, end_pos.1, true, "перетаскивание", rect2);
                return Ok(());
            }
        }
        self.mouse_moved_pipelined(target, (x1, y1), ("none", 0, 0), mods)?;
        self.mouse(target, "mousePressed", (x1, y1), (b, bs, 1), mods)?;
        if press_delay > 0 {
            std::thread::sleep(Duration::from_millis(press_delay));
        }
        for (idx, ((ix, iy), delay)) in moves.iter().enumerate() {
            if ps.data.lock().unwrap_or_else(|e| e.into_inner()).dialog.is_some() {
                return Ok(());
            }
            let last = idx + 1 == moves.len();
            self.drag_moved(target, (*ix, *iy), (b, bs, 0), mods, idx == 0 || last)?;
            let d = if last { release_settle_ms } else { *delay };
            if d > 0 {
                std::thread::sleep(Duration::from_millis(d));
            }
        }
        self.hud_at(target, end_pos.0, end_pos.1, true, "перетаскивание", rect2);
        self.mouse(target, "mouseReleased", end_pos, (b, 0, 1), mods)
    }

    /// Multi-point pointer stroke on a web/WebGL canvas (Photopea, Figma, Excalidraw, Canvas 2D).
    fn drag_path(&self, target: &str, path: &[(f64, f64)], button: Button, mods: Mods, duration_ms: Option<u64>) -> Result<(), String> {
        if path.len() < 2 {
            return Err("drag_path needs at least 2 points".into());
        }
        let mut pts = Vec::with_capacity(path.len());
        let mut last_rect = None;
        for &(px, py) in path {
            let (cx, cy, rect) = self.css_point(target, &Pointer::Pixel(px, py))?;
            pts.push((cx, cy));
            last_rect = rect;
        }
        let (b, bs) = Self::button_cdp(button);
        let ps = self.page_state(target)?;
        let segs = (pts.len() - 1) as u64;
        let per_seg_ms = duration_ms.map(|ms| (ms / segs).max(8));
        // (point, delay, corner): Chrome merges moves a busy page has not taken yet, so the corners are awaited.
        let mut moves: Vec<((f64, f64), u64, bool)> = Vec::new();
        for pair in pts.windows(2) {
            let ((x1, y1), (x2, y2)) = (pair[0], pair[1]);
            let dist = (x2 - x1).hypot(y2 - y1);
            let sub = ((dist / 12.0).ceil() as usize).clamp(2, 24);
            let delay = per_seg_ms.map(|ms| (ms / sub as u64).max(3)).unwrap_or(4);
            for k in 1..=sub {
                let t = k as f64 / sub as f64;
                moves.push(((x1 + (x2 - x1) * t, y1 + (y2 - y1) * t), delay, k == sub));
            }
        }
        let start = pts[0];
        let end = *pts.last().unwrap();
        if matches!(self.mode, WebMode::LiveBridge(_)) {
            let mask = keys::mod_mask(mods) | ps.data.lock().unwrap_or_else(|e| e.into_inner()).held_mods;
            let mut events: Vec<Value> = Vec::with_capacity(moves.len() + 3);
            let push_ev = |events: &mut Vec<Value>, kind: &str, x: f64, y: f64, eb: &str, ebs: i64, cc: i64, delay: u64| {
                let mut ev = json!({"type": kind, "x": x, "y": y, "button": eb, "buttons": ebs, "clickCount": cc});
                if mask != 0 {
                    ev["modifiers"] = Value::from(mask);
                }
                if delay > 0 {
                    ev["delayMs"] = Value::from(delay);
                }
                events.push(ev);
            };
            push_ev(&mut events, "mouseMoved", start.0, start.1, "none", 0, 0, 0);
            push_ev(&mut events, "mousePressed", start.0, start.1, b, bs, 1, 6);
            let mut synced = 0;
            for (idx, ((ix, iy), delay, corner)) in moves.iter().enumerate() {
                push_ev(&mut events, "mouseMoved", *ix, *iy, b, bs, 0, *delay);
                if idx == 0 || *corner {
                    sync_last(&mut events);
                    synced += 1;
                }
            }
            push_ev(&mut events, "mouseReleased", end.0, end.1, b, 0, 1, 0);
            // An inactive tab answers an awaited move about once a second.
            let planned_ms: u64 = 12 + moves.iter().map(|m| m.1).sum::<u64>() + synced * 1000;
            let timeout = T_CALL.max(Duration::from_millis(planned_ms + 15_000));
            if self.mouse_batch(target, events, end, timeout)? {
                self.hud_at(target, end.0, end.1, true, "штрих", last_rect);
                return Ok(());
            }
        }
        self.mouse_moved_pipelined(target, start, ("none", 0, 0), mods)?;
        self.mouse(target, "mousePressed", start, (b, bs, 1), mods)?;
        std::thread::sleep(Duration::from_millis(6));
        for (idx, (pos, delay, corner)) in moves.into_iter().enumerate() {
            if ps.data.lock().unwrap_or_else(|e| e.into_inner()).dialog.is_some() {
                return Ok(());
            }
            self.drag_moved(target, pos, (b, bs, 0), mods, idx == 0 || corner)?;
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
        }
        self.hud_at(target, end.0, end.1, true, "штрих", last_rect);
        self.mouse(target, "mouseReleased", end, (b, 0, 1), mods)
    }

    fn mouse_down(&self, target: &str, at: &Pointer, button: Button, mods: Mods) -> Result<(), String> {
        let (x, y, rect) = self.css_point(target, at)?;
        self.hud_at(target, x, y, true, "удержание", rect);
        let (b, bs) = Self::button_cdp(button);
        let ps = self.page_state(target)?;
        let (held, mask) = {
            let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            d.held_buttons |= bs;
            (d.held_buttons, keys::mod_mask(mods) | d.held_mods)
        };
        if matches!(self.mode, WebMode::LiveBridge(_)) {
            let mut m = json!({"type": "mouseMoved", "x": x, "y": y, "button": "none", "buttons": held & !bs, "clickCount": 0});
            let mut p = json!({"type": "mousePressed", "x": x, "y": y, "button": b, "buttons": held, "clickCount": 1});
            if mask != 0 {
                m["modifiers"] = Value::from(mask);
                p["modifiers"] = Value::from(mask);
            }
            if self.mouse_batch(target, vec![m, p], (x, y), T_CALL)? {
                return Ok(());
            }
        }
        self.mouse_moved_pipelined(target, (x, y), ("none", held & !bs, 0), mods)?;
        self.mouse(target, "mousePressed", (x, y), (b, held, 1), mods)
    }

    fn mouse_up(&self, target: &str, at: &Pointer, button: Button, mods: Mods) -> Result<(), String> {
        let (x, y, rect) = self.css_point(target, at)?;
        self.hud_at(target, x, y, false, "отпускание", rect);
        let (b, bs) = Self::button_cdp(button);
        let ps = self.page_state(target)?;
        let (held, mask) = {
            let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            d.held_buttons &= !bs;
            (d.held_buttons, keys::mod_mask(mods) | d.held_mods)
        };
        if matches!(self.mode, WebMode::LiveBridge(_)) {
            let mut m = json!({"type": "mouseMoved", "x": x, "y": y, "button": b, "buttons": held | bs, "clickCount": 0});
            let mut r = json!({"type": "mouseReleased", "x": x, "y": y, "button": b, "buttons": held, "clickCount": 1});
            if mask != 0 {
                m["modifiers"] = Value::from(mask);
                r["modifiers"] = Value::from(mask);
            }
            if self.mouse_batch(target, vec![m, r], (x, y), T_CALL)? {
                return Ok(());
            }
        }
        self.drag_moved(target, (x, y), (b, held | bs, 0), mods, true)?;
        self.mouse(target, "mouseReleased", (x, y), (b, held, 1), mods)
    }

    fn key(&self, target: &str, chord: &Chord) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        if ps.data.lock().unwrap().dialog.is_some() {
            let accept = match chord.key.as_str() {
                "Enter" => true,
                "Escape" => false,
                _ => return Err("a page dialog is open; press Enter or Escape, or click OK/Cancel".into()),
            };
            return self.close_dialog(target, accept);
        }
        let held_mods = ps.data.lock().unwrap().held_mods;
        let mods = keys::modifiers(chord) | held_mods;
        let def = keys::key_def(chord);
        let mod_keys: [(bool, &str, &str, i32); 4] = [
            (chord.mods.ctrl, "Control", "ControlLeft", 17),
            (chord.mods.shift, "Shift", "ShiftLeft", 16),
            (chord.mods.alt, "Alt", "AltLeft", 18),
            (chord.mods.meta, "Meta", "MetaLeft", 91),
        ];
        let send = |p: Value| {
            cdp.call_unless(Some(&sid), "Input.dispatchKeyEvent", p, T_CALL, || ps.data.lock().unwrap().dialog.is_some()).map(|_| ())
        };
        for (on, k, c, vk) in mod_keys {
            if on {
                send(json!({"type": "rawKeyDown", "modifiers": mods, "key": k, "code": c, "windowsVirtualKeyCode": vk, "location": 1}))?;
            }
        }
        let mut down = json!({
            "type": if def.text.is_some() { "keyDown" } else { "rawKeyDown" },
            "modifiers": mods, "key": def.key, "code": def.code, "windowsVirtualKeyCode": def.vk,
        });
        if def.location == 3 {
            down["isKeypad"] = Value::from(true);
        } else if def.location != 0 {
            down["location"] = Value::from(def.location);
        }
        if let Some(t) = &def.text {
            down["text"] = Value::from(t.clone());
            down["unmodifiedText"] = Value::from(t.clone());
        }
        send(down)?;
        let mut up = json!({"type": "keyUp", "modifiers": mods, "key": def.key, "code": def.code, "windowsVirtualKeyCode": def.vk});
        if def.location == 3 {
            up["isKeypad"] = Value::from(true);
        } else if def.location != 0 {
            up["location"] = Value::from(def.location);
        }
        send(up)?;
        for (on, k, c, vk) in mod_keys.iter().rev() {
            if *on {
                send(json!({"type": "keyUp", "modifiers": held_mods, "key": k, "code": c, "windowsVirtualKeyCode": vk, "location": 1}))?;
            }
        }
        Ok(())
    }

    fn key_down(&self, target: &str, chord: &Chord) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let def = keys::key_def(chord);
        let self_bit = keys::modifier_bit(&chord.key);
        let mods = {
            let mut d = ps.data.lock().unwrap();
            d.held_mods |= keys::modifiers(chord) | self_bit;
            d.held_mods
        };
        let send = |p: Value| {
            cdp.call_unless(Some(&sid), "Input.dispatchKeyEvent", p, T_CALL, || ps.data.lock().unwrap().dialog.is_some()).map(|_| ())
        };
        let mod_keys: [(bool, &str, &str, i32); 4] = [
            (chord.mods.ctrl, "Control", "ControlLeft", 17),
            (chord.mods.shift, "Shift", "ShiftLeft", 16),
            (chord.mods.alt, "Alt", "AltLeft", 18),
            (chord.mods.meta, "Meta", "MetaLeft", 91),
        ];
        for (on, k, c, vk) in mod_keys {
            if on {
                send(json!({"type": "rawKeyDown", "modifiers": mods, "key": k, "code": c, "windowsVirtualKeyCode": vk, "location": 1}))?;
            }
        }
        let mut down = json!({
            "type": if def.text.is_some() { "keyDown" } else { "rawKeyDown" },
            "modifiers": mods, "key": def.key, "code": def.code, "windowsVirtualKeyCode": def.vk,
        });
        if def.location == 3 {
            down["isKeypad"] = Value::from(true);
        } else if def.location != 0 {
            down["location"] = Value::from(def.location);
        }
        if let Some(t) = &def.text {
            down["text"] = Value::from(t.clone());
            down["unmodifiedText"] = Value::from(t.clone());
        }
        send(down)
    }

    fn key_up(&self, target: &str, chord: &Chord) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let def = keys::key_def(chord);
        let self_bit = keys::modifier_bit(&chord.key);
        let clear_mask = keys::modifiers(chord) | self_bit;
        let mods = {
            let mut d = ps.data.lock().unwrap();
            d.held_mods &= !clear_mask;
            d.held_mods
        };
        let send = |p: Value| {
            cdp.call_unless(Some(&sid), "Input.dispatchKeyEvent", p, T_CALL, || ps.data.lock().unwrap().dialog.is_some()).map(|_| ())
        };
        let mut up = json!({"type": "keyUp", "modifiers": mods, "key": def.key, "code": def.code, "windowsVirtualKeyCode": def.vk});
        if def.location == 3 {
            up["isKeypad"] = Value::from(true);
        } else if def.location != 0 {
            up["location"] = Value::from(def.location);
        }
        send(up)?;
        let mod_keys: [(bool, &str, &str, i32); 4] = [
            (chord.mods.ctrl, "Control", "ControlLeft", 17),
            (chord.mods.shift, "Shift", "ShiftLeft", 16),
            (chord.mods.alt, "Alt", "AltLeft", 18),
            (chord.mods.meta, "Meta", "MetaLeft", 91),
        ];
        for (on, k, c, vk) in mod_keys.iter().rev() {
            if *on {
                send(json!({"type": "keyUp", "modifiers": mods, "key": k, "code": c, "windowsVirtualKeyCode": vk, "location": 1}))?;
            }
        }
        Ok(())
    }

    fn type_keystrokes(&self, cdp: &Cdp, sid: &str, text: &str) -> Result<(), String> {
        for ch in text.chars() {
            match ch {
                '\n' => {
                    cdp.call(Some(sid), "Input.dispatchKeyEvent", json!({"type": "keyDown", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "text": "\r", "unmodifiedText": "\r"}), T_CALL)?;
                    cdp.call(Some(sid), "Input.dispatchKeyEvent", json!({"type": "keyUp", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13}), T_CALL)?;
                }
                '\r' => {}
                '\t' => {
                    cdp.call(Some(sid), "Input.dispatchKeyEvent", json!({"type": "rawKeyDown", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9}), T_CALL)?;
                    cdp.call(Some(sid), "Input.dispatchKeyEvent", json!({"type": "keyUp", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9}), T_CALL)?;
                }
                _ => {
                    let s = ch.to_string();
                    if let Some((code, vk, shifted)) = keys::ascii_char_def(ch) {
                        let mods = if shifted { 8 } else { 0 };
                        cdp.call(
                            Some(sid),
                            "Input.dispatchKeyEvent",
                            json!({"type": "keyDown", "modifiers": mods, "key": s, "code": code, "windowsVirtualKeyCode": vk, "text": s, "unmodifiedText": s}),
                            T_CALL,
                        )?;
                        cdp.call(
                            Some(sid),
                            "Input.dispatchKeyEvent",
                            json!({"type": "keyUp", "modifiers": mods, "key": s, "code": code, "windowsVirtualKeyCode": vk}),
                            T_CALL,
                        )?;
                    } else {
                        cdp.call(
                            Some(sid),
                            "Input.dispatchKeyEvent",
                            json!({"type": "keyDown", "key": s, "text": s, "unmodifiedText": s}),
                            T_CALL,
                        )?;
                        cdp.call(Some(sid), "Input.dispatchKeyEvent", json!({"type": "keyUp", "key": s}), T_CALL)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn close_dialog(&self, target: &str, accept: bool) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let prompt = ps.data.lock().unwrap().prompt_text.clone();
        let mut p = json!({"accept": accept});
        if let Some(t) = prompt {
            p["promptText"] = Value::from(t);
        }
        cdp.call(Some(&sid), "Page.handleJavaScriptDialog", p, T_CALL)?;
        ps.wait_until(Instant::now() + Duration::from_secs(2), |d| d.dialog.is_none());
        Ok(())
    }

    fn scroll_info(&self, handle: &str, wx: f64, wy: f64, axis: &str) -> Option<ScrollInfo> {
        let v = self
            .eval(handle, &format!("__cua.scrollInfo({wx:.2}, {wy:.2}, {})", js_str(axis)), false, Duration::from_millis(800))
            .ok()?;
        Some(ScrollInfo {
            top: v["top"].as_i64().unwrap_or(0),
            max: v["max"].as_i64().unwrap_or(0),
            left: v["left"].as_i64().unwrap_or(0),
            max_x: v["maxX"].as_i64().unwrap_or(0),
            ch: v["ch"].as_i64().unwrap_or(0),
            found: v["found"].as_bool().unwrap_or(false),
        })
    }

    pub(super) fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        let ps = self.page_state(handle)?;
        let dialog_open = ps.data.lock().unwrap().dialog.is_some();
        if dialog_open {
            return match action {
                DAction::Click { at: Pointer::Key(k), .. } if k == "__dlg_ok" => self.close_dialog(handle, true),
                DAction::Click { at: Pointer::Key(k), .. } if k == "__dlg_cancel" => self.close_dialog(handle, false),
                DAction::Type { into: Some(k), text, .. } if k == "__dlg_input" => {
                    ps.data.lock().unwrap().prompt_text = Some(text.clone());
                    Ok(())
                }
                DAction::Key { chord } => self.key(handle, chord),
                _ => Err("a page dialog is open; click its OK or Cancel element first".into()),
            };
        }
        match action {
            DAction::Click { at, button, count, mods, .. } => self.click(handle, at, *button, *count, *mods),
            DAction::Hover { at, .. } => {
                let (x, y, rect) = self.css_point(handle, at)?;
                self.hud_at(handle, x, y, false, "наведение", rect);
                let held = ps.data.lock().unwrap().held_buttons;
                let btn = if held & 1 != 0 {
                    "left"
                } else if held & 2 != 0 {
                    "right"
                } else if held & 4 != 0 {
                    "middle"
                } else if held & 8 != 0 {
                    "back"
                } else if held & 16 != 0 {
                    "forward"
                } else {
                    "none"
                };
                self.mouse(handle, "mouseMoved", (x, y), (btn, held, 0), Mods::default())
            }
            DAction::Drag { from, to, button, mods, duration_ms, human, relative, path, .. } => {
                if !path.is_empty() {
                    self.drag_path(handle, path, *button, *mods, *duration_ms)
                } else if *relative {
                    let (x1, y1, _) = self.css_point(handle, from)?;
                    let dpr = self.view(handle).map(|v| v.dpr).unwrap_or(1.0).max(0.5);
                    let to_resolved = match to {
                        Pointer::Pixel(dx, dy) => Pointer::Pixel(x1 * dpr + dx, y1 * dpr + dy),
                        other => other.clone(),
                    };
                    self.drag(handle, from, &to_resolved, *button, *mods, *duration_ms, false)
                } else {
                    self.drag(handle, from, to, *button, *mods, *duration_ms, *human)
                }
            }
            DAction::MouseDown { at, button, mods, .. } => self.mouse_down(handle, at, *button, *mods),
            DAction::MouseUp { at, button, mods, .. } => self.mouse_up(handle, at, *button, *mods),
            DAction::InjectFile { into, files, drop } => self.inject_files(handle, into.as_deref(), files, *drop),
            DAction::Type { into, text, keystrokes, .. } => {
                let mut target_frame: Option<String> = None;
                let mut inner_key: Option<String> = None;
                if let Some(k) = into {
                    self.hud_key(handle, k, false, "ввод");
                    let (fid, ik) = match parse_frame_key(k) {
                        Some((f, i)) => (Some(f.to_string()), i.to_string()),
                        None => (None, k.clone()),
                    };
                    let eval_focus = |fid: Option<&str>, ik: &str| match fid {
                        Some(f) => self.eval_subframe(handle, f, &format!("__cua.focus({}, true)", js_str(ik)), false, T_CALL),
                        None => self.eval(handle, &format!("__cua.focus({}, true)", js_str(ik)), false, T_CALL),
                    };
                    let r = eval_focus(fid.as_deref(), &ik)?;
                    match r.as_str() {
                        Some("ok") => {}
                        Some("select") => return self.perform(handle, &DAction::Select { key: k.clone(), option: text.clone() }),
                        Some("file") => return self.set_files(handle, fid.as_deref(), &ik, text),
                        _ => {
                            // Not focusable through script: click it instead. Text never goes to
                            // whatever else has the focus.
                            self.click(handle, &Pointer::Key(k.clone()), Button::Left, 1, Mods::default())?;
                            if ps.wait_until(Instant::now() + Duration::from_millis(150), |d| d.file_chooser.is_some()) {
                                return Err("clicking this element opened an intercepted file chooser; send op=\"type\" without id/name with the absolute file path so upload confirmation can run".into());
                            }
                            let r = eval_focus(fid.as_deref(), &ik)?;
                            if r.as_str() == Some("file") {
                                return self.set_files(handle, fid.as_deref(), &ik, text);
                            }
                            if r.as_str() != Some("ok") {
                                return Err(format!(
                                    "this element does not take typed text ({}); nothing was typed. To type where a click puts the cursor, click it, then type without a name",
                                    r.as_str().unwrap_or("?")
                                ));
                            }
                        }
                    }
                    target_frame = fid;
                    inner_key = Some(ik);
                } else if ps.data.lock().unwrap().file_chooser.is_some() {
                    return self.set_files_via_chooser(handle, text);
                }
                let (cdp, parent_sid, ps) = self.attach(handle)?;
                let input_sid = match target_frame.as_deref() {
                    Some(fid) => ps
                        .data
                        .lock()
                        .unwrap()
                        .subframes
                        .get(fid)
                        .map(|sf| sf.session_id.clone())
                        .unwrap_or_else(|| parent_sid.clone()),
                    None => parent_sid,
                };
                if text.is_empty() {
                    cdp.call(Some(&input_sid), "Input.dispatchKeyEvent", json!({"type": "rawKeyDown", "key": "Delete", "code": "Delete", "windowsVirtualKeyCode": 46}), T_CALL)?;
                    cdp.call(Some(&input_sid), "Input.dispatchKeyEvent", json!({"type": "keyUp", "key": "Delete", "code": "Delete", "windowsVirtualKeyCode": 46}), T_CALL)?;
                } else if *keystrokes {
                    self.type_keystrokes(&cdp, &input_sid, text)?;
                } else {
                    cdp.call(Some(&input_sid), "Input.insertText", json!({"text": text}), T_CALL)?;
                }
                if let Some(ik) = inner_key {
                    let now = match target_frame.as_deref() {
                        Some(fid) => self.eval_subframe(handle, fid, &format!("__cua.valueNow({})", js_str(&ik)), false, T_CALL)?,
                        None => self.eval(handle, &format!("__cua.valueNow({})", js_str(&ik)), false, T_CALL)?,
                    };
                    if now.as_str() == Some("") && !text.is_empty() {
                        let r = match target_frame.as_deref() {
                            Some(fid) => self.eval_subframe(handle, fid, &format!("__cua.setValue({}, {})", js_str(&ik), js_str(text)), false, T_CALL)?,
                            None => self.eval(handle, &format!("__cua.setValue({}, {})", js_str(&ik), js_str(text)), false, T_CALL)?,
                        };
                        if r.as_str() != Some("ok") {
                            return Err(format!("the field did not take the text ({})", r.as_str().unwrap_or("?")));
                        }
                    }
                }
                Ok(())
            }
            DAction::Key { chord } => self.key(handle, chord),
            DAction::KeyDown { chord } => self.key_down(handle, chord),
            DAction::KeyUp { chord } => self.key_up(handle, chord),
            DAction::ScrollTo { key } => {
                let r = match parse_frame_key(key) {
                    Some((fid, ik)) => {
                        let (cdp, parent_sid, _) = self.attach(handle)?;
                        self.scroll_subframe_into_view(&cdp, &parent_sid, fid);
                        self.eval_subframe(handle, fid, &format!("__cua.point({})", js_str(ik)), false, T_CALL)?
                    }
                    None => self.eval(handle, &format!("__cua.point({})", js_str(key)), false, T_CALL)?,
                };
                self.hud_key(handle, key, false, "прокрутка");
                match r["err"].as_str() {
                    Some("covered") | None => Ok(()),
                    Some(e) => Err(e.to_string()),
                }
            }
            DAction::Wheel { at, dx, dy, mods } => {
                let v = self.view(handle)?;
                let (wx, wy) = match at {
                    Some(p) => {
                        let (x, y, _) = self.css_point(handle, p)?;
                        (x, y)
                    }
                    None => (v.vw / 2.0, v.vh / 2.0),
                };
                let (cdx, cdy) = v.css(*dx, *dy);
                self.hud_at(handle, wx, wy, false, "прокрутка", None);
                let (cdp, sid, ps) = self.attach(handle)?;
                let mask = keys::mod_mask(*mods) | ps.data.lock().unwrap().held_mods;
                let axis = if cdy.abs() >= cdx.abs() { "y" } else { "x" };
                let track_scroll = mask == 0;
                let before = if track_scroll { self.scroll_info(handle, wx, wy, axis) } else { None };
                let dispatch = |ddx: f64, ddy: f64| -> Result<(), String> {
                    let mut p = json!({"type": "mouseWheel", "x": wx, "y": wy, "deltaX": ddx, "deltaY": ddy});
                    if mask != 0 {
                        p["modifiers"] = Value::from(mask);
                    }
                    cdp.call(Some(&sid), "Input.dispatchMouseEvent", p, T_CALL).map(|_| ())
                };
                // Virtualized infinite lists (Telegram/Discord/Slack/X) ignore a wheel event when
                // already pinned at scrollTop=0 (or bottom) because scrollTop does not change and no
                // `scroll` event fires; synchronously nudge scrollTop inward first (avoiding opposing
                // smooth-wheel momentum) so the real wheel crosses the edge and triggers lazy load.
                if let Some(b) = before
                    && b.found
                    && b.max > 0
                {
                    if cdy < -10.0 && b.top <= 2 {
                        let _ = self.eval(handle, &format!("__cua.scrollNudge({wx:.2}, {wy:.2}, 40, 0)"), false, Duration::from_millis(400));
                        std::thread::sleep(Duration::from_millis(20));
                    } else if cdy > 10.0 && b.top >= b.max - 2 {
                        let _ = self.eval(handle, &format!("__cua.scrollNudge({wx:.2}, {wy:.2}, -40, 0)"), false, Duration::from_millis(400));
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                // Split large deltas into bounded wheel steps so custom scrollers & virtualizers
                // process intermediate frames instead of clamping a single huge delta.
                let chunks = ((cdx.abs().max(cdy.abs()) / 600.0).ceil() as usize).clamp(1, 6);
                let (sdx, sdy) = (cdx / chunks as f64, cdy / chunks as f64);
                for c in 0..chunks {
                    dispatch(sdx, sdy)?;
                    if c + 1 < chunks {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                if let Some(b) = before {
                    // Wait briefly for Chromium's smooth-wheel animation (and any edge lazy-load) to settle
                    // so telemetry reports the real landed scroll position instead of mid-flight pixels.
                    let deadline = Instant::now() + Duration::from_millis(280);
                    let mut prev_pos = (b.top, b.left, b.max);
                    let mut after = None;
                    let mut stable_ticks = 0u8;
                    loop {
                        std::thread::sleep(Duration::from_millis(40));
                        let cur = self.scroll_info(handle, wx, wy, axis);
                        if let Some(a) = cur {
                            let pos = (a.top, a.left, a.max);
                            after = Some(a);
                            if pos == prev_pos {
                                stable_ticks += 1;
                                if stable_ticks >= 2 || (pos != (b.top, b.left, b.max) && Instant::now() + Duration::from_millis(60) >= deadline) {
                                    break;
                                }
                            } else {
                                prev_pos = pos;
                                stable_ticks = 0;
                            }
                        } else {
                            break;
                        }
                        if Instant::now() >= deadline {
                            break;
                        }
                    }
                    if let Some(a) = after {
                        let at_edge = (cdy < 0.0 && a.top <= 2) || (cdy > 0.0 && a.max > 0 && a.top >= a.max - 2);
                        let final_a = if a.found && at_edge && a.max == b.max {
                            std::thread::sleep(Duration::from_millis(120));
                            self.scroll_info(handle, wx, wy, axis).unwrap_or(a)
                        } else {
                            a
                        };
                        let note = format_scroll_note(b, final_a, cdx, cdy);
                        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).insert(handle.to_string(), note);
                    }
                }
                Ok(())
            }
            DAction::Select { key, option } => {
                self.hud_key(handle, key, false, "выбор");
                let r = match parse_frame_key(key) {
                    Some((fid, ik)) => self.eval_subframe(handle, fid, &format!("__cua.select({}, {})", js_str(ik), js_str(option)), false, T_CALL)?,
                    None => self.eval(handle, &format!("__cua.select({}, {})", js_str(key), js_str(option)), false, T_CALL)?,
                };
                match r.as_str() {
                    Some("ok") => Ok(()),
                    Some(p) if p.starts_with("pick:") => {
                        let ik = &p["pick:".len()..];
                        let k = parse_frame_key(key).map_or_else(|| ik.to_string(), |(fid, _)| format!("f:{fid}:{ik}"));
                        self.click(handle, &Pointer::Key(k), Button::Left, 1, Mods::default())
                    }
                    Some("custom") => {
                        self.click(handle, &Pointer::Key(key.clone()), Button::Left, 1, Mods::default())?;
                        self.settle(handle, Duration::from_millis(800));
                        let opt = match parse_frame_key(key) {
                            Some((fid, _)) => self
                                .eval_subframe(handle, fid, &format!("__cua.findOption({})", js_str(option)), false, T_CALL)?
                                .as_str()
                                .map(|ik| format!("f:{fid}:{ik}")),
                            None => self.eval(handle, &format!("__cua.findOption({})", js_str(option)), false, T_CALL)?.as_str().map(str::to_string),
                        };
                        let k = opt.ok_or_else(|| format!("no visible option \"{option}\" after opening the list"))?;
                        self.click(handle, &Pointer::Key(k), Button::Left, 1, Mods::default())
                    }
                    Some(other) => Err(other.to_string()),
                    None => Err("select failed".into()),
                }
            }
            DAction::Navigate { url } => self.navigate(handle, url),
        }
    }

    pub(super) fn input_kind(&self, handle: &str, key: Option<&str>) -> crate::engine::InputKind {
        use crate::engine::InputKind;
        let classify = |expr: &str| {
            format!(
                "(() => {{ const e = {expr}; if (!e) return 'normal'; if (e.tagName === 'IFRAME') return 'iframe'; const t = (e.type || '').toLowerCase(); if (e.tagName === 'INPUT' && t === 'file') return 'file'; const ac = (e.getAttribute && e.getAttribute('autocomplete') || '').toLowerCase(); if ((e.tagName === 'INPUT' && t === 'password') || ac.includes('password')) return 'password'; return 'normal'; }})()"
            )
        };
        let parse = |v: Result<Value, String>| match v.ok().and_then(|x| x.as_str().map(str::to_string)).as_deref() {
            Some("file") => (InputKind::File, false),
            Some("password") => (InputKind::Password, false),
            Some("iframe") => (InputKind::Normal, true),
            _ => (InputKind::Normal, false),
        };
        match key {
            Some(k) => {
                let res = match parse_frame_key(k) {
                    Some((fid, ik)) => self.eval_subframe(handle, fid, &classify(&format!("__cua.deepActive(__cua.el({}))", js_str(ik))), false, Duration::from_secs(2)),
                    None => self.eval(handle, &classify(&format!("__cua.deepActive(__cua.el({}))", js_str(k))), false, Duration::from_secs(2)),
                };
                parse(res).0
            }
            None => {
                let (kind, is_iframe) = parse(self.eval(handle, &classify("__cua.deepActive()"), false, Duration::from_secs(2)));
                if kind != InputKind::Normal || !is_iframe {
                    return kind;
                }
                let fids: Vec<String> = self
                    .page_state(handle)
                    .ok()
                    .map(|ps| ps.data.lock().unwrap().subframes.keys().cloned().collect())
                    .unwrap_or_default();
                for fid in fids {
                    let (sk, _) = parse(self.eval_subframe(handle, &fid, &classify("__cua.deepActive()"), false, Duration::from_secs(1)));
                    if sk != InputKind::Normal {
                        return sk;
                    }
                }
                InputKind::Normal
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ScrollInfo {
    top: i64,
    max: i64,
    left: i64,
    max_x: i64,
    ch: i64,
    found: bool,
}

fn format_scroll_note(b: ScrollInfo, a: ScrollInfo, cdx: f64, cdy: f64) -> String {
    if !a.found {
        return "scroll: no DOM scrollTop (custom scroller or non-scrollable)".into();
    }
    let view = if a.ch > 0 { format!(", view {}px", a.ch) } else { String::new() };
    if cdy.abs() >= cdx.abs() {
        let dmax = a.max - b.max;
        if a.top == b.top && dmax == 0 && a.left == b.left {
            let edge = if a.top <= 1 && cdy < 0.0 {
                ", at top"
            } else if a.max > 0 && a.top >= a.max - 1 && cdy > 0.0 {
                ", at bottom"
            } else {
                ""
            };
            format!("scroll: no movement (y={}/{}{edge}{view})", a.top, a.max)
        } else {
            let mut tags = Vec::new();
            if a.top <= 1 {
                tags.push("at top".to_string());
            } else if a.max > 0 && a.top >= a.max - 1 {
                tags.push("at bottom".to_string());
            }
            if dmax > 20 {
                tags.push(format!("+{dmax}px loaded"));
            }
            if a.ch > 0 {
                tags.push(format!("view {}px", a.ch));
            }
            let suffix = if tags.is_empty() { String::new() } else { format!(" ({})", tags.join(", ")) };
            format!("scroll: y {}->{}/{}{suffix}", b.top, a.top, a.max)
        }
    } else if a.left == b.left && a.max_x == b.max_x {
        format!("scroll: no movement (x={}/{})", a.left, a.max_x)
    } else {
        format!("scroll: x {}->{}/{}", b.left, a.left, a.max_x)
    }
}

/// Have the extension await the last move of a `Cua.mouseBatch`: a busy page merges the ones that are not.
fn sync_last(events: &mut [Value]) {
    if let Some(ev) = events.last_mut() {
        ev["sync"] = Value::from(true);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use super::super::Browser;
    use super::*;
    use crate::config::Config;

    /// Tab "7" of a stealth driver over a loopback CDP peer, which returns the mouse events it got up
    /// to the release and leaves those that `answers` turns down without a reply.
    fn tab(mode: WebMode, mut answers: impl FnMut(&Value) -> bool + Send + 'static) -> (Arc<WebDriver>, JoinHandle<Vec<Value>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut events = Vec::new();
            loop {
                ws.get_ref().set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let msg = ws.read().unwrap();
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                let mut kind = req["params"]["type"].as_str().unwrap_or("").to_string();
                let result = match req["method"].as_str().unwrap() {
                    "Runtime.evaluate" => json!({"result": {"value": {"dpr": 1, "vw": 1280, "vh": 800}}}),
                    "Input.dispatchMouseEvent" => {
                        events.push(req["params"].clone());
                        if !answers(&req["params"]) { continue; }
                        if kind == "mouseMoved" {
                            ws.get_ref().set_read_timeout(Some(Duration::from_millis(60))).unwrap();
                            assert!(ws.read().is_err(), "the driver went on before the reply to {}", req["params"]);
                        }
                        json!({})
                    }
                    "Cua.mouseBatch" => {
                        events.extend(req["params"]["events"].as_array().unwrap().iter().cloned());
                        kind = events.last().unwrap()["type"].as_str().unwrap().to_string();
                        json!({})
                    }
                    other => panic!("unexpected {other}"),
                };
                ws.send(tungstenite::Message::text(json!({"id": req["id"], "result": result}).to_string())).unwrap();
                if kind == "mouseReleased" { return events; }
            }
        });
        let d = WebDriver::with(Config { stealth: true, ..Config::default() }, mode);
        let cdp = Cdp::connect(port, "/test", Duration::from_secs(5)).unwrap();
        cdp.add_page("s", "7").data.lock().unwrap().context = Some(1);
        d.sessions.lock().unwrap().insert("7".into(), "s".into());
        *d.browser.lock().unwrap() = Some(Browser { chrome: None, cdp, keepalive: None });
        (d, peer)
    }

    fn kinds(events: &[Value]) -> Vec<&str> {
        events.iter().map(|e| e["type"].as_str().unwrap()).collect()
    }

    #[test]
    fn a_stealth_click_does_not_wait_for_its_pointer_moves() {
        for mode in [WebMode::Agent, WebMode::LiveCdp, WebMode::AppCdp { port: 1, ws_path: "/test".into() }] {
            let (d, peer) = tab(mode, |e| e["type"] != "mouseMoved");
            let start = Instant::now();
            d.click("7", &Pointer::Pixel(400.0, 300.0), Button::Left, 1, Mods::default()).unwrap();
            let took = start.elapsed();
            assert!(took < Duration::from_secs(1), "{took:?}");
            let events = peer.join().unwrap();
            let (moves, rest) = events.split_at(events.len() - 2);
            assert!(moves.len() > 1 && moves.iter().all(|e| e["type"] == "mouseMoved"), "{events:?}");
            assert_eq!(kinds(rest), ["mousePressed", "mouseReleased"]);
        }
    }

    #[test]
    fn a_drag_waits_only_for_its_first_and_last_moves() {
        let mut after_press = false;
        let (d, peer) = tab(WebMode::Agent, move |e| match e["type"].as_str() {
            Some("mousePressed") => { after_press = true; true }
            Some("mouseMoved") => std::mem::take(&mut after_press) || e["x"] == 300.0,
            _ => true,
        });
        d.drag("7", &Pointer::Pixel(100.0, 200.0), &Pointer::Pixel(300.0, 200.0), Button::Left, Mods::default(), None, false).unwrap();
        let events = peer.join().unwrap();
        let kinds = kinds(&events);
        assert_eq!(kinds[..2], ["mouseMoved", "mousePressed"]);
        assert!(kinds.len() > 5 && kinds[2..kinds.len() - 1].iter().all(|k| *k == "mouseMoved"), "{kinds:?}");
        assert_eq!(kinds.last(), Some(&"mouseReleased"));
    }

    #[test]
    fn a_stroke_waits_for_every_corner() {
        let corners = [(100.0, 100.0), (200.0, 100.0), (200.0, 200.0), (100.0, 200.0)];
        let mut after_press = false;
        let (d, peer) = tab(WebMode::Agent, move |e| match e["type"].as_str() {
            Some("mousePressed") => { after_press = true; true }
            // The peer checks that nothing arrives before it answers a move.
            Some("mouseMoved") => std::mem::take(&mut after_press) || corners[1..].iter().any(|c| e["x"] == c.0 && e["y"] == c.1),
            _ => true,
        });
        d.drag_path("7", &corners, Button::Left, Mods::default(), None).unwrap();
        let events = peer.join().unwrap();
        for c in &corners[1..] {
            assert!(events.iter().any(|e| e["type"] == "mouseMoved" && e["x"] == c.0 && e["y"] == c.1), "{c:?}");
        }
        assert_eq!(kinds(&events).last(), Some(&"mouseReleased"));
    }

    #[test]
    fn a_drag_sent_to_the_extension_in_one_batch_marks_the_moves_to_wait_for() {
        let synced = |events: &[Value]| -> Vec<(f64, f64)> {
            let press = events.iter().position(|e| e["type"] == "mousePressed").unwrap();
            let marked = events.iter().enumerate().filter(|(_, e)| e["sync"] == true);
            marked.inspect(|(i, e)| assert!(*i > press && e["type"] == "mouseMoved", "{e}")).map(|(_, e)| (e["x"].as_f64().unwrap(), e["y"].as_f64().unwrap())).collect()
        };
        let (d, peer) = tab(WebMode::LiveBridge(1), |_| true);
        d.drag("7", &Pointer::Pixel(100.0, 200.0), &Pointer::Pixel(300.0, 200.0), Button::Left, Mods::default(), None, false).unwrap();
        let events = peer.join().unwrap();
        let first = events.iter().skip_while(|e| e["type"] != "mousePressed").nth(1).unwrap();
        assert_eq!(synced(&events), [(first["x"].as_f64().unwrap(), first["y"].as_f64().unwrap()), (300.0, 200.0)]);
        assert!(events.iter().filter(|e| e["type"] == "mouseMoved").count() > 4, "{events:?}");

        let corners = [(100.0, 100.0), (200.0, 100.0), (200.0, 200.0), (100.0, 200.0)];
        let (d, peer) = tab(WebMode::LiveBridge(1), |_| true);
        d.drag_path("7", &corners, Button::Left, Mods::default(), None).unwrap();
        let marked = synced(&peer.join().unwrap());
        assert_eq!(marked[1..], corners[1..]);
    }

    #[test]
    fn format_scroll_note_reports_movement_edges_and_lazy_load() {
        let s = |top, max| ScrollInfo { top, max, left: 0, max_x: 0, ch: 800, found: true };
        assert_eq!(format_scroll_note(s(1200, 4000), s(400, 4000), 0.0, -800.0), "scroll: y 1200->400/4000 (view 800px)");
        assert_eq!(format_scroll_note(s(400, 4000), s(0, 4000), 0.0, -800.0), "scroll: y 400->0/4000 (at top, view 800px)");
        assert_eq!(
            format_scroll_note(s(0, 4000), s(900, 4900), 0.0, -800.0),
            "scroll: y 0->900/4900 (+900px loaded, view 800px)"
        );
        assert_eq!(
            format_scroll_note(s(0, 4000), s(0, 4000), 0.0, -800.0),
            "scroll: no movement (y=0/4000, at top, view 800px)"
        );
        assert_eq!(
            format_scroll_note(
                ScrollInfo { top: 0, max: 0, left: 0, max_x: 0, ch: 800, found: false },
                ScrollInfo { top: 0, max: 0, left: 0, max_x: 0, ch: 800, found: false },
                0.0,
                -400.0
            ),
            "scroll: no DOM scrollTop (custom scroller or non-scrollable)"
        );
    }
}

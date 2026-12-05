//! Page input: pointer resolution, clicks, drags, mouse buttons, keys, typing, scroll and page dialogs.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::cdp::Cdp;
use super::{T_CALL, WebDriver, js_str, key_ref, keys, parse_frame_key};
use crate::engine::{DAction, Pointer};
use crate::model::Rect;
use crate::steps::{Button, Chord, Mods};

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

    /// Move the pointer to `to`; on live user tabs or stealth mode, interpolate a short curved pointer path
    /// from the last mouse position so hover/pointer-event listeners observe a continuous trajectory.
    fn glide_mouse(&self, target: &str, to: (f64, f64), mods: Mods) -> Result<(), String> {
        if !self.is_live() && !self.cfg.stealth {
            return self.mouse(target, "mouseMoved", to, ("none", 0, 0), mods);
        }
        let ps = self.page_state(target)?;
        let from = ps
            .data
            .lock()
            .unwrap()
            .last_mouse
            .unwrap_or(((to.0 - 48.0).max(4.0), (to.1 - 32.0).max(4.0)));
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
                if ps.data.lock().unwrap().dialog.is_some() {
                    return Ok(());
                }
                let u = i as f64 / steps as f64;
                let t = 1.0 - (1.0 - u) * (1.0 - u);
                let omt = 1.0 - t;
                let ix = omt * omt * from.0 + 2.0 * omt * t * cx + t * t * to.0;
                let iy = omt * omt * from.1 + 2.0 * omt * t * cy + t * t * to.1;
                self.mouse(target, "mouseMoved", (ix, iy), ("none", 0, 0), mods)?;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        self.mouse(target, "mouseMoved", to, ("none", 0, 0), mods)
    }

    fn click(&self, target: &str, at: &Pointer, button: Button, count: u8, mods: Mods) -> Result<(), String> {
        let (x, y, rect) = self.css_point(target, at)?;
        self.hud_at(target, x, y, true, "клик", rect);
        let (b, bs) = Self::button_cdp(button);
        self.glide_mouse(target, (x, y), mods)?;
        let ps = self.page_state(target)?;
        for c in 1..=count as i64 {
            self.mouse(target, "mousePressed", (x, y), (b, bs, c), mods)?;
            if (self.is_live() || self.cfg.stealth) && ps.data.lock().unwrap().dialog.is_none() {
                let jitter = (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos() as u64)
                    .unwrap_or(0))
                    % 25;
                std::thread::sleep(Duration::from_millis(38 + jitter));
            }
            self.mouse(target, "mouseReleased", (x, y), (b, 0, c), mods)?;
            if ps.data.lock().unwrap().dialog.is_some() {
                break;
            }
            if (self.is_live() || self.cfg.stealth) && c < count as i64 {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        Ok(())
    }

    fn drag(&self, target: &str, from: &Pointer, to: &Pointer, button: Button, mods: Mods, duration_ms: Option<u64>) -> Result<(), String> {
        let (x1, y1, rect1) = self.css_point(target, from)?;
        let (x2, y2, rect2) = self.css_point(target, to)?;
        self.hud_at(target, x1, y1, true, "перетаскивание", rect1);
        let (b, bs) = Self::button_cdp(button);
        let ps = self.page_state(target)?;
        self.mouse(target, "mouseMoved", (x1, y1), ("none", 0, 0), mods)?;
        self.mouse(target, "mousePressed", (x1, y1), (b, bs, 1), mods)?;
        let (steps, pause_ms) = match duration_ms {
            Some(ms) => {
                let s = (ms / 12).clamp(10, 120) as i32;
                (s, (ms / s as u64).max(4))
            }
            None => (10, 6),
        };
        for i in 1..=steps {
            if ps.data.lock().unwrap().dialog.is_some() {
                return Ok(());
            }
            let t = i as f64 / steps as f64;
            let ix = x1 + (x2 - x1) * t;
            let iy = y1 + (y2 - y1) * t;
            std::thread::sleep(Duration::from_millis(pause_ms));
            self.mouse(target, "mouseMoved", (ix, iy), (b, bs, 0), mods)?;
        }
        self.hud_at(target, x2, y2, true, "перетаскивание", rect2);
        self.mouse(target, "mouseReleased", (x2, y2), (b, 0, 1), mods)
    }

    fn mouse_down(&self, target: &str, at: &Pointer, button: Button, mods: Mods) -> Result<(), String> {
        let (x, y, rect) = self.css_point(target, at)?;
        self.hud_at(target, x, y, true, "удержание", rect);
        let (b, bs) = Self::button_cdp(button);
        let ps = self.page_state(target)?;
        let held = {
            let mut d = ps.data.lock().unwrap();
            d.held_buttons |= bs;
            d.held_buttons
        };
        self.mouse(target, "mouseMoved", (x, y), ("none", held & !bs, 0), mods)?;
        self.mouse(target, "mousePressed", (x, y), (b, held, 1), mods)
    }

    fn mouse_up(&self, target: &str, at: &Pointer, button: Button, mods: Mods) -> Result<(), String> {
        let (x, y, rect) = self.css_point(target, at)?;
        self.hud_at(target, x, y, false, "отпускание", rect);
        let (b, bs) = Self::button_cdp(button);
        let ps = self.page_state(target)?;
        let held = {
            let mut d = ps.data.lock().unwrap();
            d.held_buttons &= !bs;
            d.held_buttons
        };
        self.mouse(target, "mouseMoved", (x, y), (b, held | bs, 0), mods)?;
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

    pub(super) fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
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
            DAction::Click { at, button, count, mods } => self.click(handle, at, *button, *count, *mods),
            DAction::Hover { at } => {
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
            DAction::Drag { from, to, button, mods, duration_ms } => self.drag(handle, from, to, *button, *mods, *duration_ms),
            DAction::MouseDown { at, button, mods } => self.mouse_down(handle, at, *button, *mods),
            DAction::MouseUp { at, button, mods } => self.mouse_up(handle, at, *button, *mods),
            DAction::InjectFile { into, files, drop } => self.inject_files(handle, into.as_deref(), files, *drop),
            DAction::Type { into, text, keystrokes } => {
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
                let mut p = json!({"type": "mouseWheel", "x": wx, "y": wy, "deltaX": cdx, "deltaY": cdy});
                if mask != 0 {
                    p["modifiers"] = Value::from(mask);
                }
                cdp.call(Some(&sid), "Input.dispatchMouseEvent", p, T_CALL)?;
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
                "(() => {{ let e = {expr}; while (e && e.shadowRoot && e.shadowRoot.activeElement) e = e.shadowRoot.activeElement; if (!e) return 'normal'; if (e.tagName === 'IFRAME') return 'iframe'; const t = (e.type || '').toLowerCase(); if (e.tagName === 'INPUT' && t === 'file') return 'file'; const ac = (e.getAttribute && e.getAttribute('autocomplete') || '').toLowerCase(); if ((e.tagName === 'INPUT' && t === 'password') || ac.includes('password')) return 'password'; return 'normal'; }})()"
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
                    Some((fid, ik)) => self.eval_subframe(handle, fid, &classify(&format!("__cua.el({})", js_str(ik))), false, Duration::from_secs(2)),
                    None => self.eval(handle, &classify(&format!("__cua.el({})", js_str(k))), false, Duration::from_secs(2)),
                };
                parse(res).0
            }
            None => {
                let (kind, is_iframe) = parse(self.eval(handle, &classify("document.activeElement"), false, Duration::from_secs(2)));
                if kind != InputKind::Normal || !is_iframe {
                    return kind;
                }
                let fids: Vec<String> = self
                    .page_state(handle)
                    .ok()
                    .map(|ps| ps.data.lock().unwrap().subframes.keys().cloned().collect())
                    .unwrap_or_default();
                for fid in fids {
                    let (sk, _) = parse(self.eval_subframe(handle, &fid, &classify("document.activeElement"), false, Duration::from_secs(1)));
                    if sk != InputKind::Normal {
                        return sk;
                    }
                }
                InputKind::Normal
            }
        }
    }
}

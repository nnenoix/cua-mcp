//! Action delivery to windows: UIA patterns, posted messages with synthetic focus, real input and vfocus.

use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{
    PostMessageW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_SETTEXT,
};
use windows::core::{BSTR, Interface};

use super::{DesktopDriver, MENU_KEY, click_guard, ensure_mta, focus_of, hwnd, input, menu, users_desktop, vfocus};
use crate::engine::{DAction, Pointer};
use crate::steps::{Button, Chord, Mods};
use crate::win;

impl DesktopDriver {
    /// Screen point (physical) of a pointer: an element's center or client pixels.
    fn screen_point(&self, handle: &str, at: &Pointer) -> Result<(i32, i32), String> {
        match at {
            Pointer::Pixel(x, y) => {
                let (cx, cy, _, _) = win::client_rect_screen(hwnd(handle)?).ok_or("window is gone")?;
                Ok((cx + x.round() as i32, cy + y.round() as i32))
            }
            Pointer::Key(k) => {
                ensure_mta();
                let el = self.element(handle, k)?;
                let r = unsafe { el.CurrentBoundingRectangle() }.map_err(|e| e.to_string())?;
                if r.right <= r.left || r.bottom <= r.top {
                    return Err("the element has no area on screen; scroll it into view first".into());
                }
                Ok(((r.left + r.right) / 2, (r.top + r.bottom) / 2))
            }
        }
    }

    pub(super) fn perform_real(&self, handle: &str, action: &DAction) -> Result<(), String> {
        let h = hwnd(handle)?;
        match action {
            DAction::ScrollTo { key } => return self.scroll_into_view(handle, key),
            DAction::Select { key, option } => return self.select_option(handle, key, option),
            DAction::Navigate { .. } => return Err("navigate works on browser tabs".into()),
            _ => {}
        }
        input::bring_to_front(h)?;
        match action {
            DAction::Click { at, button, count, mods, .. } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::click(x, y, *button, *count, *mods)
            }
            DAction::Hover { at, .. } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::move_to(x, y)
            }
            DAction::Drag { from, to, button, mods, duration_ms, human, relative, path, .. } => {
                if !path.is_empty() {
                    let (cx, cy, _, _) = win::client_rect_screen(h).ok_or("window is gone")?;
                    let pts: Vec<(i32, i32)> = path.iter().map(|&(x, y)| (cx + x.round() as i32, cy + y.round() as i32)).collect();
                    input::drag_path(&pts, *button, *mods, *duration_ms)
                } else if *relative {
                    let p1 = self.screen_point(handle, from)?;
                    let delta = match to {
                        Pointer::Pixel(dx, dy) => (dx.round() as i32, dy.round() as i32),
                        other => {
                            let p2 = self.screen_point(handle, other)?;
                            (p2.0 - p1.0, p2.1 - p1.1)
                        }
                    };
                    input::drag(p1, delta, *button, *mods, *duration_ms, false, true)
                } else {
                    let p1 = self.screen_point(handle, from)?;
                    let p2 = self.screen_point(handle, to)?;
                    input::drag(p1, p2, *button, *mods, *duration_ms, *human, false)
                }
            }
            DAction::MouseDown { at, button, mods, .. } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::mouse_down(x, y, *button, *mods)
            }
            DAction::MouseUp { at, button, mods, .. } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::mouse_up(x, y, *button, *mods)
            }
            DAction::Type { into, text, keystrokes, clear } => {
                // Classic Win32 `Edit` controls (e.g. #32770 File Open/Save "File name:", Explorer
                // address bar, Run dialog) ignore Ctrl+A or get hijacked by Shell AutoComplete during
                // SendInput bursts. Set their text atomically via EM_SETSEL + EM_REPLACESEL.
                let mut target_edit: Option<HWND> = None;
                if let Some(k) = into {
                    if !*keystrokes
                        && let Ok(el) = self.element(handle, k)
                        && let Some(nh) = Self::native_hwnd(&el)
                        && matches!(win::class(nh).as_str(), "Edit" | "RichEditD2DPT")
                    {
                        target_edit = Some(nh);
                    }
                    let (x, y) = self.screen_point(handle, &Pointer::Key(k.clone()))?;
                    input::click(x, y, Button::Left, 1, Mods::default())?;
                } else if !*keystrokes
                    && let Some(f) = focus_of(h)
                    && matches!(win::class(f).as_str(), "Edit" | "RichEditD2DPT")
                {
                    target_edit = Some(f);
                }
                if let Some(edit_hwnd) = target_edit {
                    return self.replace_edit_text(edit_hwnd, text, *clear);
                }
                if *clear {
                    if let Ok(ca) = Chord::parse("Ctrl+a") {
                        let _ = input::chord(&ca);
                    }
                    if let Ok(bs) = Chord::parse("Backspace") {
                        let _ = input::chord(&bs);
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                // On layout mismatch (e.g. English text on Russian HKL or Cyrillic on English HKL),
                // OpenGL/SDL/GHOST apps silently drop `KEYEVENTF_UNICODE` while accepting spaces/digits.
                // Route through isolated clipboard paste atomically unless raw `keystrokes` were asked.
                if !*keystrokes && !text.is_empty() && input::has_unmappable_chars(text) {
                    let fg = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
                    if win::class(fg) != "ConsoleWindowClass" {
                        let saved = input::read_clipboard().ok();
                        if input::write_clipboard(text).is_ok()
                            && let Ok(paste) = Chord::parse("Ctrl+v")
                            && input::chord(&paste).is_ok()
                        {
                            std::thread::sleep(Duration::from_millis(45));
                            if let Some(old) = saved {
                                let _ = input::write_clipboard(&old);
                            }
                            return Ok(());
                        }
                    }
                }
                input::type_text(text)
            }
            DAction::InjectFile { into, files, drop } => {
                if *drop {
                    let (x, y) = match into {
                        Some(k) => self.screen_point(handle, &Pointer::Key(k.clone()))?,
                        None => {
                            let (cx, cy, cw, ch) = win::client_rect_screen(h).ok_or("window is gone")?;
                            (cx + cw / 2, cy + ch / 2)
                        }
                    };
                    input::drop_files_ole(files, x, y)
                } else {
                    if let Some(k) = into {
                        let (x, y) = self.screen_point(handle, &Pointer::Key(k.clone()))?;
                        input::click(x, y, Button::Left, 1, Mods::default())?;
                        std::thread::sleep(Duration::from_millis(30));
                    }
                    input::write_clipboard_files(files)?;
                    let paste = Chord::parse("Ctrl+v")?;
                    input::chord(&paste)?;
                    std::thread::sleep(Duration::from_millis(80));
                    Ok(())
                }
            }
            DAction::Key { chord } => input::chord(chord),
            DAction::KeyDown { chord } => input::key_down(chord),
            DAction::KeyUp { chord } => input::key_up(chord),
            DAction::Wheel { at, dx, dy, mods } => {
                let sc = if mods.is_empty() { self.scroll_container_at(handle, at.as_ref()) } else { None };
                let before = sc.as_ref().and_then(read_uia_scroll_pct);
                let (x, y) = match at {
                    Some(p) => self.screen_point(handle, p)?,
                    None => {
                        let (cx, cy, cw, ch) = win::client_rect_screen(h).ok_or("window is gone")?;
                        (cx + cw / 2, cy + ch / 2)
                    }
                };
                input::move_to(x, y)?;
                input::wheel(*dx, *dy, *mods)?;
                if let (Some(sc), Some(b)) = (sc.as_ref(), before) {
                    self.record_uia_scroll_note(handle, sc, b, *dx, *dy);
                }
                Ok(())
            }
            DAction::ScrollTo { .. } | DAction::Select { .. } | DAction::Navigate { .. } => unreachable!("handled above"),
        }
    }

    fn native_hwnd(el: &IUIAutomationElement) -> Option<HWND> {
        unsafe { el.CachedNativeWindowHandle() }.ok().filter(|h| !h.is_invalid()).or_else(|| unsafe { el.CurrentNativeWindowHandle() }.ok().filter(|h| !h.is_invalid()))
    }

/// Classic BUTTON controls: do what a click does (state + BN_CLICKED to the parent) without
    /// BM_CLICK, which needs the window active and makes UIA's proxy activate it.
    fn press_win32_button(&self, b: HWND) -> Result<(), String> {
        use windows::Win32::UI::WindowsAndMessaging::{
            BM_GETCHECK, BM_SETCHECK, BN_CLICKED, GW_HWNDNEXT, GW_HWNDPREV, GWL_STYLE, GetDlgCtrlID, GetParent, GetWindow,
            GetWindowLongW, WM_COMMAND, WS_GROUP,
        };
        use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
        let send = |h: HWND, m: u32, wp: usize, lp: isize| -> isize {
            let mut res = 0usize;
            unsafe { SendMessageTimeoutW(h, m, WPARAM(wp), LPARAM(lp), SMTO_ABORTIFHUNG, 2000, Some(&mut res)) };
            res as isize
        };
        unsafe {
            if !IsWindowEnabled(b).as_bool() {
                return Err("the button is disabled".into());
            }
            let style = GetWindowLongW(b, GWL_STYLE) as u32;
            let kind = style & 0x0F;
            let class_of = |h: HWND| win::class(h).eq_ignore_ascii_case("Button");
            match kind {
                3 => {
                    // BS_AUTOCHECKBOX
                    let st = send(b, BM_GETCHECK, 0, 0);
                    send(b, BM_SETCHECK, if st == 1 { 0 } else { 1 }, 0);
                }
                6 => {
                    // BS_AUTO3STATE
                    let st = send(b, BM_GETCHECK, 0, 0);
                    send(b, BM_SETCHECK, ((st + 1) % 3) as usize, 0);
                }
                9 => {
                    // BS_AUTORADIOBUTTON: check it and clear the rest of its group across any non-Button siblings.
                    send(b, BM_SETCHECK, 1, 0);
                    // Unless it starts the group itself, walk back to the control with WS_GROUP.
                    let mut h = b;
                    if style & WS_GROUP.0 == 0 {
                        loop {
                            match GetWindow(h, GW_HWNDPREV) {
                                Ok(p) if !p.is_invalid() => {
                                    let ps = GetWindowLongW(p, GWL_STYLE) as u32;
                                    if class_of(p) && (ps & 0x0F) == 9 {
                                        send(p, BM_SETCHECK, 0, 0);
                                    }
                                    if ps & WS_GROUP.0 != 0 {
                                        break;
                                    }
                                    h = p;
                                }
                                _ => break,
                            }
                        }
                    }
                    let mut h = b;
                    loop {
                        match GetWindow(h, GW_HWNDNEXT) {
                            Ok(n) if !n.is_invalid() => {
                                let ns = GetWindowLongW(n, GWL_STYLE) as u32;
                                if ns & WS_GROUP.0 != 0 {
                                    break;
                                }
                                if class_of(n) && (ns & 0x0F) == 9 {
                                    send(n, BM_SETCHECK, 0, 0);
                                }
                                h = n;
                            }
                            _ => break,
                        }
                    }
                }
                7 => return Err("a group box has no action".into()),
                _ => {}
            }
            let id = GetDlgCtrlID(b) as usize;
            let parent = GetParent(b).map_err(|e| e.to_string())?;
            send(parent, WM_COMMAND, (BN_CLICKED as usize) << 16 | (id & 0xFFFF), b.0 as isize);
        }
        Ok(())
    }

    /// Default action without the mouse: Invoke, Toggle, Select, Expand, LegacyIAccessible.
    fn press(&self, handle: &str, key: &str) -> Result<(), String> {
        if let Some(i) = key.strip_prefix(MENU_KEY) {
            return self.press_menu_item(handle, i);
        }
        ensure_mta();
        let el = self.element(handle, key)?;
        if let Some(h) = Self::native_hwnd(&el)
            && win::class(h).eq_ignore_ascii_case("Button") {
                return self.press_win32_button(h);
            }
        unsafe {
            // A menu item with a submenu opens by Expand; its Invoke (Qt's) may do nothing.
            if el.CurrentControlType().is_ok_and(|t| t == UIA_MenuItemControlTypeId)
                && let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                && let Ok(st) = p.CurrentExpandCollapseState()
                && st != ExpandCollapseState_LeafNode
            {
                // A classic menu bar opens only for an active window: its menu is read instead.
                if st != ExpandCollapseState_Expanded
                    && let Some(h) = win::hwnd_from(handle)
                    && let Ok(name) = el.CurrentName()
                    && let Some(sub) = menu::bar_submenu(h, &name.to_string())
                {
                    self.show_menu(handle, Some(menu::items(sub)));
                    return Ok(());
                }
                if (if st == ExpandCollapseState_Expanded { p.Collapse() } else { p.Expand() }).is_ok() {
                    return Ok(());
                }
                // Background Chromium/Electron/WinUI menu items often advertise ExpandCollapsePattern
                // but fail Expand() with E_FAIL (0x80004005); fall through to Invoke/Legacy/PostMessage.
            }
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                return p.Invoke().map_err(|e| format!("invoke: {e}"));
            }
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
                return p.Toggle().map_err(|e| format!("toggle: {e}"));
            }
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) {
                return p.Select().map_err(|e| format!("select: {e}"));
            }
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) {
                let st = p.CurrentExpandCollapseState().unwrap_or(ExpandCollapseState_Collapsed);
                if (if st == ExpandCollapseState_Expanded { p.Collapse() } else { p.Expand() }).is_ok() {
                    return Ok(());
                }
            }
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                && p.DoDefaultAction().is_ok() {
                    return Ok(());
                }
        }
        // Classic controls accept posted clicks without focus.
        self.post_click(handle, hwnd(handle)?, &el, Button::Left, 1, Mods::default())
    }

    /// Show (Some) or close (None) the classic menu read for a window; its next look shows it.
    pub(super) fn show_menu(&self, handle: &str, items: Option<Vec<menu::Item>>) {
        let mut m = self.menus.lock().unwrap();
        let changed = match items {
            Some(i) => {
                m.insert(handle.to_string(), i);
                true
            }
            None => m.remove(handle).is_some(),
        };
        if changed {
            self.cache.lock().unwrap().remove(handle);
        }
    }

    /// An item of a shown classic menu: a submenu shows next, a command runs through WM_COMMAND.
    fn press_menu_item(&self, handle: &str, index: &str) -> Result<(), String> {
        let h = hwnd(handle)?;
        let item = index
            .parse::<usize>()
            .ok()
            .and_then(|i| self.menus.lock().unwrap().get(handle).and_then(|m| m.get(i)).cloned())
            .ok_or("that menu is closed; open it again")?;
        if !item.enabled {
            return Err(format!("the menu item \"{}\" is disabled", item.name));
        }
        if let Some(sub) = item.sub {
            let sub = windows::Win32::UI::WindowsAndMessaging::HMENU(sub as *mut core::ffi::c_void);
            menu::open(h, sub, index.parse().unwrap_or(0));
            self.show_menu(handle, Some(menu::items(sub)));
            return Ok(());
        }
        self.show_menu(handle, None);
        menu::run(h, item.id)
    }

    fn agent_mods_for(&self, handle: &str) -> Mods {
        self.agent_held_mods
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(handle)
            .copied()
            .unwrap_or_default()
    }

    fn effective_mods(&self, handle: &str, action_mods: Mods) -> Mods {
        let held = self.agent_mods_for(handle);
        Mods {
            ctrl: held.ctrl || action_mods.ctrl,
            alt: held.alt || action_mods.alt,
            shift: held.shift || action_mods.shift,
            meta: held.meta || action_mods.meta,
        }
    }

    fn sanitize_target_modifiers(&self, handle: &str, top: HWND, target: HWND, action_mods: Mods) {
        if self.real_input || !users_desktop(&win::thread_desktop()) {
            return;
        }
        let keep = self.effective_mods(handle, action_mods);
        let tick = click_guard::last_hardware_input_tick();
        let clear_once = |w: HWND| {
            if w.is_invalid() {
                return;
            }
            if let Some(dw) = tick {
                let mut map = self.cleared_mod_tick.lock().unwrap_or_else(|e| e.into_inner());
                if map.get(&(top.0 as isize, w.0 as isize)).copied() == Some(dw) {
                    return;
                }
                map.insert((top.0 as isize, w.0 as isize), dw);
            }
            clear_stuck_target_modifiers(w, keep);
        };
        clear_once(target);
        if top != target {
            clear_once(top);
        }
    }

    fn post_click(&self, handle: &str, top: HWND, el: &IUIAutomationElement, button: Button, count: u8, mods: Mods) -> Result<(), String> {
        let target = Self::native_hwnd(el).ok_or("this element has no background action; use target isolate for real clicks")?;
        let r = unsafe { el.CurrentBoundingRectangle() }.map_err(|e| e.to_string())?;
        if r.right <= r.left || r.bottom <= r.top {
            return Err("the element has no area on screen; scroll it into view first".into());
        }
        let (tx, ty, _, _) = win::client_rect_screen(target).ok_or("window is gone")?;
        let (x, y) = (((r.left + r.right) / 2 - tx).max(0), ((r.top + r.bottom) / 2 - ty).max(0));
        let eff_mods = self.effective_mods(handle, mods);
        self.sanitize_target_modifiers(handle, top, target, eff_mods);
        post_mouse(target, x, y, button, count, eff_mods).map(|_| ())
    }

    fn set_text(&self, handle: &str, key: &str, text: &str) -> Result<(), String> {
        ensure_mta();
        let el = self.element(handle, key)?;
        unsafe {
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                && p.SetValue(&BSTR::from(text)).is_ok() {
                    return Ok(());
                }
            if let Ok(num) = text.trim().parse::<f64>()
                && let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
                && p.SetValue(num).is_ok()
            {
                return Ok(());
            }
            if let Some(h) = Self::native_hwnd(&el) {
                let w: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
                let mut res = 0usize;
                let ok = SendMessageTimeoutW(h, WM_SETTEXT, WPARAM(0), LPARAM(w.as_ptr() as isize), SMTO_ABORTIFHUNG, 2000, Some(&mut res));
                if ok.0 != 0 {
                    return Ok(());
                }
            }
        }
        Err("this field takes no background input; use target isolate to type into it".into())
    }

    /// Insert text into a Win32 RichEdit control (`RichEditD2DPT`, Windows 11 Notepad): tries
    /// cross-process `EM_REPLACESEL` first (single atomic message, millisecond latency, preserves
    /// Atomically replace (when `clear`) or insert `text` into a classic Win32 `Edit` / `RichEditD2DPT`
    /// control via `EM_SETSEL` + `EM_REPLACESEL`, immune to Russian keyboard layout and Shell AutoComplete.
    fn replace_edit_text(&self, edit_hwnd: HWND, text: &str, clear: bool) -> Result<(), String> {
        use windows::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;
        const EM_SETSEL: u32 = 0x00B1;
        const EM_REPLACESEL: u32 = 0x00C2;
        if clear {
            let mut r = 0usize;
            unsafe {
                let _ = SendMessageTimeoutW(edit_hwnd, EM_SETSEL, WPARAM(0), LPARAM(-1), SMTO_ABORTIFHUNG, 1000, Some(&mut r));
            }
        }
        let crlf = normalize_crlf(text);
        let wide: Vec<u16> = crlf.encode_utf16().chain(Some(0)).collect();
        let mut res = 0usize;
        let ok = unsafe {
            SendMessageTimeoutW(
                edit_hwnd,
                EM_REPLACESEL,
                WPARAM(1),
                LPARAM(wide.as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                2000,
                Some(&mut res),
            )
        };
        if ok.0 != 0 {
            return Ok(());
        }
        if clear {
            let mut r = 0usize;
            let set = unsafe {
                SendMessageTimeoutW(
                    edit_hwnd,
                    WM_SETTEXT,
                    WPARAM(0),
                    LPARAM(wide.as_ptr() as isize),
                    SMTO_ABORTIFHUNG,
                    2000,
                    Some(&mut r),
                )
            };
            if set.0 != 0 {
                return Ok(());
            }
        }
        for ch in text.chars() {
            if ch == '\n' {
                let mut r = 0usize;
                unsafe {
                    let _ = SendMessageTimeoutW(edit_hwnd, WM_KEYDOWN, WPARAM(VK_RETURN.0 as usize), LPARAM(1), SMTO_ABORTIFHUNG, 1000, Some(&mut r));
                    let _ = SendMessageTimeoutW(edit_hwnd, WM_KEYUP, WPARAM(VK_RETURN.0 as usize), LPARAM(0xC000_0001u32 as isize), SMTO_ABORTIFHUNG, 1000, Some(&mut r));
                }
                continue;
            }
            if ch == '\r' {
                continue;
            }
            let mut b = [0u16; 2];
            for u in ch.encode_utf16(&mut b) {
                let mut r = 0usize;
                let sent = unsafe { SendMessageTimeoutW(edit_hwnd, WM_CHAR, WPARAM(*u as usize), LPARAM(1), SMTO_ABORTIFHUNG, 1000, Some(&mut r)) };
                if sent.0 == 0 {
                    return input::type_text(text);
                }
            }
        }
        Ok(())
    }

    /// Characters to the window's focused control, by posted messages.
    fn post_chars(&self, handle: &str, text: &str) -> Result<HWND, String> {
        let h = hwnd(handle)?;
        let focus = focus_of(h).unwrap_or(h);
        post_synthetic_focus(h, focus);
        self.sanitize_target_modifiers(handle, h, focus, Mods::default());
        for ch in wm_char_units(text) {
            unsafe { PostMessageW(Some(focus), WM_CHAR, WPARAM(ch as usize), LPARAM(1)) }.map_err(|e| e.to_string())?;
        }
        Ok(focus)
    }

    fn post_key(&self, handle: &str, chord: &Chord) -> Result<HWND, String> {
        use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC, MapVirtualKeyW, VK_SHIFT};
        if chord.mods.ctrl || chord.mods.alt || chord.mods.meta {
            return Err(format!(
                "{} needs a real keyboard state; run the app with target isolate (child session) or target vfocus for hotkeys",
                chord.key
            ));
        }
        let h = hwnd(handle)?;
        let focus = focus_of(h).unwrap_or(h);
        post_synthetic_focus(h, focus);
        self.sanitize_target_modifiers(handle, h, focus, chord.mods);
        let def = crate::web::keys::key_def(chord);
        if def.vk == 0 {
            return self.post_chars(handle, &chord.key);
        }
        let held = self.agent_mods_for(handle);
        let wrap_shift = chord.mods.shift && !held.shift;
        let shift_scan = (unsafe { MapVirtualKeyW(VK_SHIFT.0 as u32, MAPVK_VK_TO_VSC) } & 0xFF) << 16;
        let scan = (unsafe { MapVirtualKeyW(def.vk as u32, MAPVK_VK_TO_VSC) } & 0xFF) << 16;
        let ext_bit = if def.extended { 1u32 << 24 } else { 0 };
        unsafe {
            if wrap_shift {
                PostMessageW(Some(focus), WM_KEYDOWN, WPARAM(VK_SHIFT.0 as usize), LPARAM((1u32 | shift_scan) as isize))
                    .map_err(|e| e.to_string())?;
            }
            PostMessageW(Some(focus), WM_KEYDOWN, WPARAM(def.vk as usize), LPARAM((1u32 | scan | ext_bit) as isize))
                .map_err(|e| e.to_string())?;
            if let Some(t) = def.text.as_deref().filter(|t| *t != "\r" || chord.key == "Enter" || chord.key == "NumpadEnter") {
                for u in t.encode_utf16() {
                    PostMessageW(Some(focus), WM_CHAR, WPARAM(u as usize), LPARAM((1u32 | scan) as isize))
                        .map_err(|e| e.to_string())?;
                }
            }
            PostMessageW(Some(focus), WM_KEYUP, WPARAM(def.vk as usize), LPARAM((0xC000_0001u32 | scan | ext_bit) as isize))
                .map_err(|e| e.to_string())?;
            if wrap_shift {
                let _ = PostMessageW(
                    Some(focus),
                    WM_KEYUP,
                    WPARAM(VK_SHIFT.0 as usize),
                    LPARAM((0xC000_0001u32 | shift_scan) as isize),
                );
            }
        }
        Ok(focus)
    }

    fn post_key_state(&self, handle: &str, chord: &Chord, down: bool) -> Result<HWND, String> {
        use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC, MapVirtualKeyW};
        if chord.mods.ctrl || chord.mods.alt || chord.mods.meta {
            return Err(format!(
                "{} needs a real keyboard state; run the app with target isolate (child session) or target vfocus",
                chord.key
            ));
        }
        let h = hwnd(handle)?;
        let focus = focus_of(h).unwrap_or(h);
        let def = crate::web::keys::key_def(chord);
        if def.vk == 0 {
            return if down { self.post_chars(handle, &chord.key) } else { Ok(focus) };
        }
        let mut self_mod = chord.mods;
        let is_mod_key = update_held_mod(&mut self_mod, &chord.key, true);
        let scan = (unsafe { MapVirtualKeyW(def.vk as u32, MAPVK_VK_TO_VSC) } & 0xFF) << 16;
        let ext_bit = if def.extended { 1u32 << 24 } else { 0 };
        unsafe {
            if down {
                post_synthetic_focus(h, focus);
                self.sanitize_target_modifiers(handle, h, focus, self_mod);
                PostMessageW(Some(focus), WM_KEYDOWN, WPARAM(def.vk as usize), LPARAM((1u32 | scan | ext_bit) as isize))
                    .map_err(|e| e.to_string())?;
                if is_mod_key {
                    let mut map = self.agent_held_mods.lock().unwrap_or_else(|e| e.into_inner());
                    let entry = map.entry(handle.to_string()).or_default();
                    update_held_mod(entry, &chord.key, true);
                }
                if let Some(t) = def.text.as_deref().filter(|t| *t != "\r" || chord.key == "Enter" || chord.key == "NumpadEnter") {
                    for u in t.encode_utf16() {
                        PostMessageW(Some(focus), WM_CHAR, WPARAM(u as usize), LPARAM((1u32 | scan) as isize))
                            .map_err(|e| e.to_string())?;
                    }
                }
            } else {
                if is_mod_key {
                    let mut map = self.agent_held_mods.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = map.get_mut(handle) {
                        update_held_mod(entry, &chord.key, false);
                        if entry.is_empty() {
                            map.remove(handle);
                        }
                    }
                }
                PostMessageW(Some(focus), WM_KEYUP, WPARAM(def.vk as usize), LPARAM((0xC000_0001u32 | scan | ext_bit) as isize))
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(focus)
    }

    /// Classic combo boxes: select by message and tell the parent, as a user's pick would.
    fn select_win32_combo(&self, combo: HWND, option: &str) -> Result<(), String> {
        use windows::Win32::UI::WindowsAndMessaging::{CB_ERR, CB_FINDSTRING, CB_FINDSTRINGEXACT, CB_SETCURSEL, CBN_SELCHANGE, GetDlgCtrlID, GetParent, WM_COMMAND};
        let w: Vec<u16> = option.encode_utf16().chain(Some(0)).collect();
        let send = |h: HWND, m: u32, wp: usize, lp: isize| -> isize {
            let mut res = 0usize;
            unsafe { SendMessageTimeoutW(h, m, WPARAM(wp), LPARAM(lp), SMTO_ABORTIFHUNG, 2000, Some(&mut res)) };
            res as isize
        };
        let mut idx = send(combo, CB_FINDSTRINGEXACT, usize::MAX, w.as_ptr() as isize);
        if idx == CB_ERR as isize {
            idx = send(combo, CB_FINDSTRING, usize::MAX, w.as_ptr() as isize);
        }
        if idx == CB_ERR as isize {
            return Err(format!("no option \"{option}\""));
        }
        send(combo, CB_SETCURSEL, idx as usize, 0);
        unsafe {
            let id = GetDlgCtrlID(combo) as usize;
            if let Ok(parent) = GetParent(combo) {
                send(parent, WM_COMMAND, (CBN_SELCHANGE as usize) << 16 | (id & 0xFFFF), combo.0 as isize);
            }
        }
        Ok(())
    }

    fn select_option(&self, handle: &str, key: &str, option: &str) -> Result<(), String> {
        ensure_mta();
        let el = self.element(handle, key)?;
        let class = unsafe { el.CachedClassName().or_else(|_| el.CurrentClassName()) }.map(|b| b.to_string()).unwrap_or_default();
        if class == "ComboBox"
            && let Some(h) = Self::native_hwnd(&el) {
                return self.select_win32_combo(h, option);
            }
        let u = &self.uia.0;
        unsafe {
            let ec = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId).ok();
            if let Some(p) = &ec {
                let _ = p.Expand();
            }
            let want = option.trim().to_lowercase();
            let items = el.FindAll(TreeScope_Descendants, &u.auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ListItemControlTypeId.0)).map_err(|e| e.to_string())?);
            let mut found: Option<IUIAutomationElement> = None;
            if let Ok(items) = items {
                let n = items.Length().unwrap_or(0);
                for i in 0..n {
                    if let Ok(it) = items.GetElement(i) {
                        let name = it.CurrentName().map(|b| b.to_string()).unwrap_or_default().to_lowercase();
                        if name == want || (found.is_none() && name.contains(&want)) {
                            found = Some(it);
                            if name == want {
                                break;
                            }
                        }
                    }
                }
            }
            let result = match &found {
                Some(it) => it
                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                    .map_err(|_| "option cannot be selected".to_string())
                    .and_then(|p| p.Select().map_err(|e| e.to_string())),
                None => match el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                    Ok(v) => v.SetValue(&BSTR::from(option)).map_err(|e| e.to_string()),
                    Err(_) => Err(format!("no option \"{option}\"")),
                },
            };
            if let Some(p) = &ec {
                let _ = p.Collapse();
            }
            result
        }
    }

    fn scroll_into_view(&self, handle: &str, key: &str) -> Result<(), String> {
        ensure_mta();
        let el = self.element(handle, key)?;
        unsafe {
            match el.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId) {
                Ok(p) => p.ScrollIntoView().map_err(|e| e.to_string()),
                Err(_) => Ok(()),
            }
        }
    }

    fn wheel_on_pattern(&self, sc: &IUIAutomationElement, dx: f64, dy: f64) -> Result<(), String> {
        unsafe {
            let p = sc.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).map_err(|e| e.to_string())?;
            let (v_amt, v_steps) = uia_scroll_steps(dy);
            for _ in 0..v_steps {
                p.Scroll(ScrollAmount_NoAmount, v_amt).map_err(|e| e.to_string())?;
            }
            let (h_amt, h_steps) = uia_scroll_steps(dx);
            for _ in 0..h_steps {
                p.Scroll(h_amt, ScrollAmount_NoAmount).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn record_uia_scroll_note(&self, handle: &str, sc: &IUIAutomationElement, before: (f64, f64), dx: f64, dy: f64) {
        let mut after = read_uia_scroll_pct(sc);
        if after == Some(before) {
            std::thread::sleep(Duration::from_millis(30));
            after = read_uia_scroll_pct(sc);
        }
        if let Some(a) = after
            && let Some(note) = format_uia_scroll_note(before, a, dx, dy)
        {
            self.append_action_note(handle, note);
        }
    }

    fn wheel(&self, handle: &str, at: Option<&Pointer>, dx: f64, dy: f64) -> Result<(), String> {
        ensure_mta();
        let sc = self
            .scroll_container_at(handle, at)
            .ok_or_else(|| "nothing scrollable in this window".to_string())?;
        let before = read_uia_scroll_pct(&sc);
        self.wheel_on_pattern(&sc, dx, dy)?;
        if let Some(b) = before {
            self.record_uia_scroll_note(handle, &sc, b, dx, dy);
        }
        Ok(())
    }
}

/// Convert UTF-16 units for posted `WM_CHAR`: collapse `\r\n` to one `\r` and map bare `\n` to `\r`.
fn wm_char_units(text: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(text.len());
    let mut units = text.encode_utf16().peekable();
    while let Some(u) = units.next() {
        if u == b'\r' as u16 && units.peek() == Some(&(b'\n' as u16)) {
            continue;
        }
        out.push(if u == b'\n' as u16 { b'\r' as u16 } else { u });
    }
    out
}

/// Convert physical pixels to logical coordinates for a window with `win::logical_scale == scale`.
fn scale_point(x: i32, y: i32, scale: f64) -> (i32, i32) {
    if scale > 0.0 && scale.is_finite() {
        ((x as f64 / scale).round() as i32, (y as f64 / scale).round() as i32)
    } else {
        (x, y)
    }
}

/// Normalize `\n` and bare `\r` to `\r\n` for Win32 Edit/RichEdit `EM_REPLACESEL`.
pub(super) fn normalize_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push_str("\r\n");
        } else if c == '\n' {
            out.push_str("\r\n");
        } else {
            out.push(c);
        }
    }
    out
}

fn warps_cursor(action: &DAction) -> bool {
    matches!(
        action,
        DAction::Click { warp: true, .. }
            | DAction::Hover { warp: true, .. }
            | DAction::MouseDown { warp: true, .. }
            | DAction::MouseUp { warp: true, .. }
            | DAction::Drag { warp: true, .. }
    )
}

fn update_held_mod(held: &mut Mods, key: &str, down: bool) -> bool {
    let k = key.to_ascii_lowercase();
    if k.starts_with("shift") || k == "lshift" || k == "rshift" {
        held.shift = down;
        true
    } else if k.starts_with("control") || k.starts_with("ctrl") || k == "lcontrol" || k == "rcontrol" || k == "lctrl" || k == "rctrl" {
        held.ctrl = down;
        true
    } else if k.starts_with("alt") || k == "lalt" || k == "ralt" || k == "menu" || k == "lmenu" || k == "rmenu" {
        held.alt = down;
        true
    } else {
        false
    }
}

/// Actions that press a button or warp the real cursor where the user's own mouse lives.
/// Plain MouseUp only ends a press already let through; warp actions always wait for quiet.
fn presses_pointer(action: &DAction) -> bool {
    matches!(
        action,
        DAction::Click { .. }
            | DAction::MouseDown { .. }
            | DAction::MouseUp { warp: true, .. }
            | DAction::Hover { warp: true, .. }
            | DAction::Drag { .. }
    )
}

/// Actions whose delivered Windows messages (`WM_KEYDOWN`/`WM_CHAR`/`WM_*BUTTON*`/`WM_MOUSEWHEEL`)
/// can combine with physically held user modifier keys (`Alt`/`Ctrl`/`Shift`/`Win`) into unintended
/// chords (`Alt+Enter`, `Alt+F4`, `Ctrl+W`, `Ctrl+Click`, `Ctrl+Wheel` zoom). Releasing an already
/// held key/button (`KeyUp`, non-warp `MouseUp`) is never blocked so inputs never stick.
fn collides_with_user_modifiers(action: &DAction) -> bool {
    matches!(
        action,
        DAction::Key { .. }
            | DAction::KeyDown { .. }
            | DAction::Type { into: None, .. }
            | DAction::Click { .. }
            | DAction::Hover { warp: true, .. }
            | DAction::MouseDown { .. }
            | DAction::MouseUp { warp: true, .. }
            | DAction::Drag { .. }
            | DAction::Wheel { .. }
    )
}

fn wm_mouse_info(button: Button, mods: Mods) -> (u32, u32, usize, usize) {
    use windows::Win32::UI::WindowsAndMessaging::{
        WM_MBUTTONDOWN, WM_MBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
    };
    let mk_mod = (if mods.shift { 0x0004usize } else { 0 }) | (if mods.ctrl { 0x0008usize } else { 0 });
    let (down, up, bmk, xhi) = match button {
        Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, 0x0001usize, 0usize),
        Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, 0x0002usize, 0usize),
        Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, 0x0010usize, 0usize),
        Button::Back => (WM_XBUTTONDOWN, WM_XBUTTONUP, 0x0020usize, 1usize << 16),
        Button::Forward => (WM_XBUTTONDOWN, WM_XBUTTONUP, 0x0040usize, 2usize << 16),
    };
    (down, up, xhi | bmk | mk_mod, xhi | mk_mod)
}

fn deepest_child_at(top: HWND, x: i32, y: i32) -> (HWND, LPARAM) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::MapWindowPoints;
    use windows::Win32::UI::WindowsAndMessaging::{CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, ChildWindowFromPointEx};
    let mut target = top;
    let mut p = POINT { x, y };
    unsafe {
        loop {
            let c = ChildWindowFromPointEx(target, p, CWP_SKIPINVISIBLE | CWP_SKIPDISABLED);
            if c.is_invalid() || c == target {
                break;
            }
            let mut pts = [p];
            MapWindowPoints(Some(target), Some(c), &mut pts);
            p = pts[0];
            target = c;
        }
    }
    let k = win::logical_scale(target);
    let (lx, ly) = ((p.x as f64 / k).round() as i32, (p.y as f64 / k).round() as i32);
    let lp = LPARAM(((ly as u32 as isize & 0xFFFF) << 16) | (lx as u32 as isize & 0xFFFF));
    (target, lp)
}

fn lparam_for(target: HWND, top: HWND, x: i32, y: i32) -> LPARAM {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::MapWindowPoints;
    let mut pts = [POINT { x, y }];
    if target != top {
        unsafe {
            MapWindowPoints(Some(top), Some(target), &mut pts);
        }
    }
    let k = win::logical_scale(target);
    let (lx, ly) = ((pts[0].x as f64 / k).round() as i32, (pts[0].y as f64 / k).round() as i32);
    LPARAM(((ly as u32 as isize & 0xFFFF) << 16) | (lx as u32 as isize & 0xFFFF))
}

/// Release stale modifier flags inside a background target window's userspace input state
/// (e.g. UE5 `ModifierKeyState[LeftAlt]` left stuck after `Alt+Tab`) using plain `WM_KEYUP`
/// (never `WM_SYSKEYUP`, so classic Win32 menu bars are never triggered), while preserving any
/// modifiers intentionally held by the agent (`keep`). Only called on the user's desktop after
/// `guard_user_input` confirmed no physical modifier keys are held.
fn clear_stuck_target_modifiers(focus: HWND, keep: Mods) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_SHIFT,
    };
    const ALT_KEYS: [(u16, u32); 3] = [
        (VK_MENU.0, 0xC038_0001),
        (VK_LMENU.0, 0xC038_0001),
        (VK_RMENU.0, 0xC138_0001),
    ];
    const CTRL_KEYS: [(u16, u32); 3] = [
        (VK_CONTROL.0, 0xC01D_0001),
        (VK_LCONTROL.0, 0xC01D_0001),
        (VK_RCONTROL.0, 0xC11D_0001),
    ];
    const SHIFT_KEYS: [(u16, u32); 3] = [
        (VK_SHIFT.0, 0xC02A_0001),
        (VK_LSHIFT.0, 0xC02A_0001),
        (VK_RSHIFT.0, 0xC036_0001),
    ];
    unsafe {
        if !keep.alt {
            for (vk, lp) in ALT_KEYS {
                let _ = PostMessageW(Some(focus), WM_KEYUP, WPARAM(vk as usize), LPARAM(lp as isize));
            }
        }
        if !keep.ctrl {
            for (vk, lp) in CTRL_KEYS {
                let _ = PostMessageW(Some(focus), WM_KEYUP, WPARAM(vk as usize), LPARAM(lp as isize));
            }
        }
        if !keep.shift {
            for (vk, lp) in SHIFT_KEYS {
                let _ = PostMessageW(Some(focus), WM_KEYUP, WPARAM(vk as usize), LPARAM(lp as isize));
            }
        }
    }
}

/// Window-local synthetic activation/focus messages that help classic Win32/Qt/WPF controls accept
/// posted clicks and typing; only where nobody looks, as DefWindowProc answers WM_ACTIVATE with a
/// real SetFocus that takes the foreground whenever Windows lets the window's process.
fn post_synthetic_focus(top: HWND, target: HWND) {
    post_synthetic_focus_on(&win::thread_desktop(), top, target);
}

fn post_synthetic_focus_on(desktop: &str, top: HWND, target: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{WM_ACTIVATE, WM_NCACTIVATE, WM_SETFOCUS};
    if users_desktop(desktop) {
        return;
    }
    unsafe {
        let _ = PostMessageW(Some(top), WM_NCACTIVATE, WPARAM(1), LPARAM(0));
        let _ = PostMessageW(Some(top), WM_ACTIVATE, WPARAM(1 /* WA_ACTIVE */), LPARAM(0));
        let _ = PostMessageW(Some(target), WM_SETFOCUS, WPARAM(0), LPARAM(0));
    }
}

/// Posted mouse messages at a physical client point of `top`, sent to the deepest child under it.
/// Posted coordinates are not DPI-virtualized, so they are converted to that child's own units.
/// Works for apps that read WM_*BUTTON* messages; apps that read the real cursor need child session or vfocus.
fn post_mouse(top: HWND, x: i32, y: i32, button: Button, count: u8, mods: Mods) -> Result<HWND, String> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
    if mods.alt || mods.meta {
        return Err("Alt/Win modifier clicks need a real keyboard state; use target isolate (child session) or target vfocus".into());
    }
    let (target, lp) = deepest_child_at(top, x, y);
    let (down, up, mk, mk_up) = wm_mouse_info(button, mods);
    let mk_move = mk_up & 0xFFFF;
    post_synthetic_focus(top, target);
    unsafe {
        PostMessageW(Some(target), WM_MOUSEMOVE, WPARAM(mk_move), lp).map_err(|e| e.to_string())?;
        for i in 0..count.max(1) {
            let d = if i == 1 && button == Button::Left { WM_LBUTTONDBLCLK } else { down };
            PostMessageW(Some(target), d, WPARAM(mk), lp).map_err(|e| e.to_string())?;
            PostMessageW(Some(target), up, WPARAM(mk_up), lp).map_err(|e| e.to_string())?;
        }
    }
    Ok(target)
}

/// Frame-paced delays for cursor-warp delivery to apps that poll `GetCursorPos()` on their render
/// tick (e.g. UE5 Slate at 30 FPS = 33 ms/frame) without taking foreground focus.
const WARP_HOVER_MS: u64 = 45;
const WARP_HOLD_MS: u64 = 45;
const WARP_AFTER_MS: u64 = 35;
/// Cursor drift (px) past which we treat the user as having taken control of the mouse during a warp.
const WARP_USER_DRIFT_PX: i32 = 16;
/// Pre-press retries when a brief user mouse flick or modifier tap interrupts hover before any button press is sent.
const WARP_MAX_RETRIES: u8 = 3;

#[derive(Clone, Copy, Debug)]
struct WarpTiming {
    hover_ms: u64,
    hold_ms: u64,
    after_ms: u64,
}

impl WarpTiming {
    const NORMAL: Self = Self { hover_ms: WARP_HOVER_MS, hold_ms: WARP_HOLD_MS, after_ms: WARP_AFTER_MS };
    /// Sleep-mode / throttled render loops (`IsHungAppWindow`) tick at 5-10 FPS (~100-200 ms).
    const THROTTLED: Self = Self { hover_ms: 120, hold_ms: 120, after_ms: 80 };

    fn for_window(top: HWND) -> Self {
        if unsafe { windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow(top) }.as_bool() {
            Self::THROTTLED
        } else {
            Self::NORMAL
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WarpErr {
    /// Aborted BEFORE any button press was posted (safe to retry once user pauses).
    PrePressYield(String),
    /// Aborted mid-click or Win32 failure (NEVER retry automatically).
    Fatal(String),
}

impl WarpErr {
    fn into_msg(self) -> String {
        match self {
            Self::PrePressYield(s) | Self::Fatal(s) => s,
        }
    }
}

fn point_on_monitor(x: i32, y: i32) -> bool {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
    unsafe { !MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL).is_invalid() }
}

/// Platform hooks for cursor-warp delivery so user-interference, restore, and button-release
/// invariants can be tested deterministically without touching the real cursor.
trait WarpIo {
    fn get_cursor(&mut self) -> Option<(i32, i32)>;
    fn set_cursor(&mut self, x: i32, y: i32) -> Result<(), String>;
    fn user_button_down(&mut self) -> bool;
    fn user_modifier_down(&mut self) -> bool {
        false
    }
    /// Non-focus-stealing activation notification (`WM_ACTIVATEAPP(1,0)` and optional `WM_MOUSEACTIVATE`)
    /// so inactive UE5/Slate/DXGI windows accept background mouse messages without `SetFocus`.
    fn wake_inactive(&mut self, _down_msg: Option<u32>) {}
    fn post_msg(&mut self, msg: u32, wp: usize, lp: isize) -> Result<(), String>;
    fn sleep_ms(&mut self, ms: u64);
}

struct Win32WarpIo {
    top: HWND,
    target: HWND,
    was_inactive: bool,
    fg_tid: u32,
    woke: bool,
    keep_awake: bool,
    force_deactivate: bool,
    orig_clip: Option<windows::Win32::Foundation::RECT>,
}

impl Win32WarpIo {
    fn new(top: HWND, target: HWND) -> Self {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::{GetClipCursor, GetForegroundWindow, GetWindowThreadProcessId};
        let fg = unsafe { GetForegroundWindow() };
        let was_inactive = fg != top;
        let fg_tid = if fg.is_invalid() { 0 } else { unsafe { GetWindowThreadProcessId(fg, None) } };
        let mut rc = RECT::default();
        let orig_clip = unsafe { GetClipCursor(&mut rc) }.is_ok().then_some(rc);
        Self {
            top,
            target,
            was_inactive,
            fg_tid,
            woke: false,
            keep_awake: false,
            force_deactivate: false,
            orig_clip,
        }
    }

    fn restore_clip_if_hijacked(&self) {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::{
            ClipCursor, GetClipCursor, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };
        let Some(orig) = self.orig_clip else { return };
        let mut cur = RECT::default();
        if unsafe { GetClipCursor(&mut cur) }.is_err() || cur == orig {
            return;
        }
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
        let full = RECT { left: vx, top: vy, right: vx + vw, bottom: vy + vh };
        unsafe {
            if orig == full {
                let _ = ClipCursor(None);
            } else {
                let _ = ClipCursor(Some(&orig));
            }
        }
    }
}

impl Drop for Win32WarpIo {
    fn drop(&mut self) {
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, WM_ACTIVATEAPP};
        if (self.woke || self.force_deactivate) && !self.keep_awake {
            let cur_fg = unsafe { GetForegroundWindow() };
            if cur_fg != self.top {
                let cur_tid = if cur_fg.is_invalid() {
                    0
                } else {
                    unsafe { GetWindowThreadProcessId(cur_fg, None) }
                };
                unsafe {
                    let _ = PostMessageW(Some(self.top), WM_ACTIVATEAPP, WPARAM(0), LPARAM(cur_tid as isize));
                }
                self.restore_clip_if_hijacked();
            }
        }
    }
}

impl WarpIo for Win32WarpIo {
    fn get_cursor(&mut self) -> Option<(i32, i32)> {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = POINT::default();
        unsafe { GetCursorPos(&mut pt) }.is_ok().then_some((pt.x, pt.y))
    }

    fn set_cursor(&mut self, x: i32, y: i32) -> Result<(), String> {
        unsafe { windows::Win32::UI::WindowsAndMessaging::SetCursorPos(x, y) }.map_err(|e| format!("SetCursorPos: {e}"))
    }

    fn user_button_down(&mut self) -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
        unsafe {
            (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_MBUTTON.0 as i32) as u16 & 0x8000) != 0
        }
    }

    fn user_modifier_down(&mut self) -> bool {
        click_guard::held_modifiers_now() != 0
    }

    fn wake_inactive(&mut self, down_msg: Option<u32>) {
        use windows::Win32::UI::WindowsAndMessaging::{HTCLIENT, WM_ACTIVATEAPP, WM_MOUSEACTIVATE};
        if !self.was_inactive {
            return;
        }
        unsafe {
            if !self.woke {
                let _ = PostMessageW(Some(self.top), WM_ACTIVATEAPP, WPARAM(1), LPARAM(self.fg_tid as isize));
                self.woke = true;
            }
            if let Some(d) = down_msg {
                let lp = ((d as isize) << 16) | (HTCLIENT as isize & 0xFFFF);
                let _ = PostMessageW(Some(self.top), WM_MOUSEACTIVATE, WPARAM(self.top.0 as usize), LPARAM(lp));
            }
        }
    }

    fn post_msg(&mut self, msg: u32, wp: usize, lp: isize) -> Result<(), String> {
        unsafe { PostMessageW(Some(self.target), msg, WPARAM(wp), LPARAM(lp)) }.map_err(|e| e.to_string())
    }

    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// True ONLY when the user physically took over the mouse (pressed a mouse button or moved the
/// cursor away from `(sx, sy)`). Keyboard typing (`Shift`/`Ctrl` in PowerShell) is checked
/// separately so we NEVER strand the user's cursor at `(sx, sy)` or abort mid-click on typing.
fn mouse_claimed_by_user(io: &mut impl WarpIo, sx: i32, sy: i32) -> bool {
    if io.user_button_down() {
        return true;
    }
    io.get_cursor()
        .is_some_and(|(cx, cy)| (cx - sx).abs() > WARP_USER_DRIFT_PX || (cy - sy).abs() > WARP_USER_DRIFT_PX)
}

fn restore_if_unclaimed(io: &mut impl WarpIo, orig: Option<(i32, i32)>, sx: i32, sy: i32) -> bool {
    if let Some((ox, oy)) = orig
        && !mouse_claimed_by_user(io, sx, sy)
    {
        return io.set_cursor(ox, oy).is_ok();
    }
    false
}

fn run_mouse_warp(
    io: &mut impl WarpIo,
    screen_pt: (i32, i32),
    lp: isize,
    button: Button,
    count: u8,
    mods: Mods,
    timing: WarpTiming,
) -> Result<bool, WarpErr> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
    let (sx, sy) = screen_pt;
    if mods.alt || mods.meta {
        return Err(WarpErr::Fatal(
            "Alt/Win modifier clicks need a real keyboard state; use target isolate (child session) or target vfocus".into(),
        ));
    }
    let (down, up, mk, mk_up) = wm_mouse_info(button, mods);
    let mk_move = mk_up & 0xFFFF;
    if io.user_button_down() {
        return Err(WarpErr::PrePressYield(
            "warp click yielded before move: user is holding a mouse button".into(),
        ));
    }
    if io.user_modifier_down() {
        return Err(WarpErr::PrePressYield(
            "warp click yielded before move: user is holding a modifier key".into(),
        ));
    }
    let orig = io.get_cursor();
    io.wake_inactive(None);
    if let Err(e) = io.set_cursor(sx, sy).and_then(|()| io.post_msg(WM_MOUSEMOVE, mk_move, lp)) {
        let _ = restore_if_unclaimed(io, orig, sx, sy);
        return Err(WarpErr::Fatal(e));
    }
    io.sleep_ms(timing.hover_ms);
    for i in 0..count.max(1) {
        if mouse_claimed_by_user(io, sx, sy) {
            return Err(if i == 0 {
                WarpErr::PrePressYield("warp click yielded: user moved or clicked the mouse".into())
            } else {
                WarpErr::Fatal("warp click yielded between clicks: user moved or clicked the mouse".into())
            });
        }
        if io.user_modifier_down() {
            let _ = restore_if_unclaimed(io, orig, sx, sy);
            return Err(if i == 0 {
                WarpErr::PrePressYield("warp click yielded: user pressed a modifier key".into())
            } else {
                WarpErr::Fatal("warp click yielded between clicks: user pressed a modifier key".into())
            });
        }
        let d = if i == 1 && button == Button::Left { WM_LBUTTONDBLCLK } else { down };
        let _ = io.set_cursor(sx, sy);
        io.wake_inactive(Some(d));
        if let Err(e) = io.post_msg(d, mk, lp) {
            let _ = restore_if_unclaimed(io, orig, sx, sy);
            return Err(WarpErr::Fatal(e));
        }
        io.sleep_ms(timing.hold_ms);
        let mouse_taken = mouse_claimed_by_user(io, sx, sy);
        if !mouse_taken {
            let _ = io.set_cursor(sx, sy);
        }
        // Always pair WM_*BUTTONDOWN with WM_*BUTTONUP even if the user took over mid-click.
        let up_res = io.post_msg(up, mk_up, lp);
        if mouse_taken {
            return Err(WarpErr::Fatal("warp click yielded mid-click: user moved or clicked the mouse".into()));
        }
        if let Err(e) = up_res {
            let _ = restore_if_unclaimed(io, orig, sx, sy);
            return Err(WarpErr::Fatal(e));
        }
        io.sleep_ms(timing.after_ms);
    }
    Ok(restore_if_unclaimed(io, orig, sx, sy))
}

fn run_mouse_state_warp(
    io: &mut impl WarpIo,
    screen_pt: (i32, i32),
    lp: isize,
    button: Button,
    mods: Mods,
    down_state: bool,
    timing: WarpTiming,
) -> Result<bool, WarpErr> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
    let (sx, sy) = screen_pt;
    if mods.alt || mods.meta {
        return Err(WarpErr::Fatal(
            "Alt/Win modifier mouse actions need a real keyboard state; use target isolate (child session)".into(),
        ));
    }
    let (down, up, mk, mk_up) = wm_mouse_info(button, mods);
    if io.user_button_down() {
        if !down_state {
            // Still release an already-held button without teleporting the user's cursor.
            let _ = io.post_msg(up, mk_up, lp);
            return Err(WarpErr::Fatal("warp mouse action yielded before move: user is holding a mouse button".into()));
        }
        return Err(WarpErr::PrePressYield(
            "warp mouse action yielded before move: user is holding a mouse button".into(),
        ));
    }
    if down_state && io.user_modifier_down() {
        return Err(WarpErr::PrePressYield(
            "warp mouse action yielded before move: user is holding a modifier key".into(),
        ));
    }
    let orig = io.get_cursor();
    let move_mk = if down_state { mk_up & 0xFFFF } else { mk & 0xFFFF };
    io.wake_inactive(None);
    if let Err(e) = io.set_cursor(sx, sy).and_then(|()| io.post_msg(WM_MOUSEMOVE, move_mk, lp)) {
        let _ = restore_if_unclaimed(io, orig, sx, sy);
        return Err(WarpErr::Fatal(e));
    }
    io.sleep_ms(timing.hover_ms);
    let (msg, wp) = if down_state { (down, mk) } else { (up, mk_up) };
    if mouse_claimed_by_user(io, sx, sy) {
        if !down_state {
            // Still release an already-held button without fighting the user's cursor.
            let _ = io.post_msg(msg, wp, lp);
            return Err(WarpErr::Fatal("warp mouse action yielded: user moved or clicked the mouse".into()));
        }
        return Err(WarpErr::PrePressYield("warp mouse action yielded: user moved or clicked the mouse".into()));
    }
    if down_state && io.user_modifier_down() {
        let _ = restore_if_unclaimed(io, orig, sx, sy);
        return Err(WarpErr::PrePressYield("warp mouse action yielded: user pressed a modifier key".into()));
    }
    let _ = io.set_cursor(sx, sy);
    if down_state {
        io.wake_inactive(Some(msg));
    }
    if let Err(e) = io.post_msg(msg, wp, lp) {
        let _ = restore_if_unclaimed(io, orig, sx, sy);
        return Err(WarpErr::Fatal(e));
    }
    io.sleep_ms(timing.after_ms);
    Ok(restore_if_unclaimed(io, orig, sx, sy))
}

fn run_hover_warp(io: &mut impl WarpIo, sx: i32, sy: i32, lp: isize, timing: WarpTiming) -> Result<bool, WarpErr> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
    if io.user_button_down() || io.user_modifier_down() {
        return Err(WarpErr::PrePressYield(
            "warp hover yielded before move: user is holding a mouse button or modifier".into(),
        ));
    }
    let orig = io.get_cursor();
    io.wake_inactive(None);
    if let Err(e) = io.set_cursor(sx, sy).and_then(|()| io.post_msg(WM_MOUSEMOVE, 0, lp)) {
        let _ = restore_if_unclaimed(io, orig, sx, sy);
        return Err(WarpErr::Fatal(e));
    }
    io.sleep_ms(timing.hover_ms);
    Ok(restore_if_unclaimed(io, orig, sx, sy))
}

fn run_drag_warp(
    io: &mut impl WarpIo,
    waypoints: &[(i32, i32, isize)],
    button: Button,
    mods: Mods,
    step_pause_ms: u64,
    timing: WarpTiming,
) -> Result<bool, WarpErr> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
    let Some(&(sx0, sy0, lp0)) = waypoints.first() else {
        return Err(WarpErr::Fatal("warp drag requires at least 2 points".into()));
    };
    if waypoints.len() < 2 {
        return Err(WarpErr::Fatal("warp drag requires at least 2 points".into()));
    }
    if mods.alt || mods.meta {
        return Err(WarpErr::Fatal(
            "Alt/Win modifier drag needs a real keyboard state; use target isolate (child session) or target vfocus".into(),
        ));
    }
    let (down, up, mk, mk_up) = wm_mouse_info(button, mods);
    let mk_idle = mk_up & 0xFFFF;
    let mk_drag = mk & 0xFFFF;
    if io.user_button_down() || io.user_modifier_down() {
        return Err(WarpErr::PrePressYield(
            "warp drag yielded before move: user is holding a mouse button or modifier".into(),
        ));
    }
    let orig = io.get_cursor();
    io.wake_inactive(None);
    if let Err(e) = io.set_cursor(sx0, sy0).and_then(|()| io.post_msg(WM_MOUSEMOVE, mk_idle, lp0)) {
        let _ = restore_if_unclaimed(io, orig, sx0, sy0);
        return Err(WarpErr::Fatal(e));
    }
    io.sleep_ms(timing.hover_ms);
    if mouse_claimed_by_user(io, sx0, sy0) {
        return Err(WarpErr::PrePressYield("warp drag yielded: user moved or clicked the mouse".into()));
    }
    if io.user_modifier_down() {
        let _ = restore_if_unclaimed(io, orig, sx0, sy0);
        return Err(WarpErr::PrePressYield("warp drag yielded: user pressed a modifier key".into()));
    }
    let _ = io.set_cursor(sx0, sy0);
    io.wake_inactive(Some(down));
    if let Err(e) = io.post_msg(down, mk, lp0) {
        let _ = restore_if_unclaimed(io, orig, sx0, sy0);
        return Err(WarpErr::Fatal(e));
    }
    let (mut cur_sx, mut cur_sy, mut cur_lp) = (sx0, sy0, lp0);
    for &(nx, ny, nlp) in &waypoints[1..] {
        io.sleep_ms(step_pause_ms);
        if mouse_claimed_by_user(io, cur_sx, cur_sy) {
            let _ = io.post_msg(up, mk_up, cur_lp);
            return Err(WarpErr::Fatal("warp drag yielded mid-drag: user moved or clicked the mouse".into()));
        }
        cur_sx = nx;
        cur_sy = ny;
        cur_lp = nlp;
        if let Err(e) = io.set_cursor(cur_sx, cur_sy).and_then(|()| io.post_msg(WM_MOUSEMOVE, mk_drag, cur_lp)) {
            let _ = io.post_msg(up, mk_up, cur_lp);
            let _ = restore_if_unclaimed(io, orig, cur_sx, cur_sy);
            return Err(WarpErr::Fatal(e));
        }
    }
    io.sleep_ms(timing.hold_ms);
    let mouse_taken = mouse_claimed_by_user(io, cur_sx, cur_sy);
    if !mouse_taken {
        let _ = io.set_cursor(cur_sx, cur_sy);
    }
    let up_res = io.post_msg(up, mk_up, cur_lp);
    if mouse_taken {
        return Err(WarpErr::Fatal("warp drag yielded mid-drag: user moved or clicked the mouse".into()));
    }
    if let Err(e) = up_res {
        let _ = restore_if_unclaimed(io, orig, cur_sx, cur_sy);
        return Err(WarpErr::Fatal(e));
    }
    io.sleep_ms(timing.after_ms);
    Ok(restore_if_unclaimed(io, orig, cur_sx, cur_sy))
}

/// Retry a warp action up to `max_retries` ONLY when it aborted strictly BEFORE posting any button
/// press (`WarpErr::PrePressYield`), pausing via `on_retry` for the user's brief flick to pass.
fn run_warp_with_retries(
    max_retries: u8,
    mut attempt: impl FnMut() -> Result<bool, WarpErr>,
    mut on_retry: impl FnMut() -> Result<(), String>,
) -> Result<(bool, u8), String> {
    let mut retries = 0u8;
    loop {
        match attempt() {
            Ok(restored) => return Ok((restored, retries)),
            Err(WarpErr::PrePressYield(msg)) if retries < max_retries => {
                on_retry()?;
                retries += 1;
                if retries > max_retries {
                    return Err(msg);
                }
            }
            Err(e) => return Err(e.into_msg()),
        }
    }
}

fn wait_before_warp_retry() -> Result<(), String> {
    if crate::workers::is_cancelled() {
        return Err("request cancelled".into());
    }
    std::thread::sleep(Duration::from_millis(25));
    match click_guard::yield_for_warp() {
        click_guard::WarpQuietVerdict::Clear { .. } => Ok(()),
        click_guard::WarpQuietVerdict::Busy { waited, reason } => {
            Err(format!("refused warp retry: {reason} (waited {}ms)", waited.as_millis()))
        }
    }
}

#[derive(Debug)]
struct WarpReport {
    target: HWND,
    sx: i32,
    sy: i32,
    restored: bool,
    retries: u8,
}

fn prepare_warp_point(top: HWND, x: i32, y: i32) -> Result<(HWND, LPARAM, i32, i32), String> {
    if !users_desktop(&win::thread_desktop()) {
        return Err("cursor warp needs the real pointer on the active desktop; use target isolate (child session)".into());
    }
    let (cx, cy, cw, ch) = win::client_rect_screen(top).ok_or("window is gone")?;
    if cw <= 0 || ch <= 0 {
        return Err("the window has no client area".into());
    }
    let (sx, sy) = (cx + x, cy + y);
    if !point_on_monitor(sx, sy) {
        return Err("warp action requires the target point to be on a monitor (window is off-screen); use isolate: \"child\" or vfocus".into());
    }
    let (target, lp) = deepest_child_at(top, x, y);
    Ok((target, lp, sx, sy))
}

/// Opt-in background click for apps that ignore posted `lParam` coordinates and poll `GetCursorPos()`
/// (e.g. UE5 Slate / anti-cheat titles where `vfocus` is refused): sends non-focus-stealing
/// `WM_ACTIVATEAPP(1)` + `WM_MOUSEACTIVATE`, temporarily warps the cursor without activating or
/// raising the target window, posts WM_MOUSEMOVE + WM_*BUTTON*, retries cleanly if a brief user
/// mouse flick interrupts before press, and restores the cursor if unclaimed.
fn post_mouse_warp(top: HWND, x: i32, y: i32, button: Button, count: u8, mods: Mods) -> Result<WarpReport, String> {
    let (target, lp, sx, sy) = prepare_warp_point(top, x, y)?;
    let timing = WarpTiming::for_window(top);
    let mut io = Win32WarpIo::new(top, target);
    let (restored, retries) = run_warp_with_retries(
        WARP_MAX_RETRIES,
        || run_mouse_warp(&mut io, (sx, sy), lp.0, button, count, mods, timing),
        wait_before_warp_retry,
    )?;
    Ok(WarpReport { target, sx, sy, restored, retries })
}

fn post_mouse_state_warp(top: HWND, x: i32, y: i32, button: Button, mods: Mods, down_state: bool) -> Result<WarpReport, String> {
    let (target, lp, sx, sy) = prepare_warp_point(top, x, y)?;
    let timing = WarpTiming::for_window(top);
    let mut io = Win32WarpIo::new(top, target);
    if !down_state {
        io.force_deactivate = io.was_inactive;
    }
    let (restored, retries) = run_warp_with_retries(
        if down_state { WARP_MAX_RETRIES } else { 0 },
        || run_mouse_state_warp(&mut io, (sx, sy), lp.0, button, mods, down_state, timing),
        wait_before_warp_retry,
    )?;
    if down_state {
        io.keep_awake = true;
    }
    Ok(WarpReport { target, sx, sy, restored, retries })
}

fn post_hover_warp(top: HWND, x: i32, y: i32) -> Result<WarpReport, String> {
    let (target, lp, sx, sy) = prepare_warp_point(top, x, y)?;
    let timing = WarpTiming::for_window(top);
    let mut io = Win32WarpIo::new(top, target);
    let (restored, retries) = run_warp_with_retries(
        WARP_MAX_RETRIES,
        || run_hover_warp(&mut io, sx, sy, lp.0, timing),
        wait_before_warp_retry,
    )?;
    Ok(WarpReport { target, sx, sy, restored, retries })
}

fn post_drag_warp(
    top: HWND,
    from: (i32, i32),
    to: (i32, i32),
    path: &[(f64, f64)],
    button: Button,
    mods: Mods,
    duration_ms: Option<u64>,
) -> Result<WarpReport, String> {
    if !users_desktop(&win::thread_desktop()) {
        return Err("cursor warp needs the real pointer on the active desktop; use target isolate (child session)".into());
    }
    let (cx, cy, cw, ch) = win::client_rect_screen(top).ok_or("window is gone")?;
    if cw <= 0 || ch <= 0 {
        return Err("the window has no client area".into());
    }
    let client_pts: Vec<(i32, i32)> = if !path.is_empty() {
        path.iter().map(|&(px, py)| (px.round() as i32, py.round() as i32)).collect()
    } else {
        let total = duration_ms.unwrap_or(180);
        let steps = (total / 18).clamp(6, 60) as i32;
        (0..=steps)
            .map(|i| {
                let t = i as f64 / steps as f64;
                (
                    from.0 + ((to.0 - from.0) as f64 * t).round() as i32,
                    from.1 + ((to.1 - from.1) as f64 * t).round() as i32,
                )
            })
            .collect()
    };
    if client_pts.len() < 2 {
        return Err("warp drag requires at least 2 points".into());
    }
    let (x1, y1) = client_pts[0];
    let &(x_last, y_last) = client_pts.last().unwrap();
    if !point_on_monitor(cx + x1, cy + y1) || !point_on_monitor(cx + x_last, cy + y_last) {
        return Err("warp action requires the target point to be on a monitor (window is off-screen); use isolate: \"child\" or vfocus".into());
    }
    let (target, lp1) = deepest_child_at(top, x1, y1);
    let mut waypoints = Vec::with_capacity(client_pts.len());
    waypoints.push((cx + x1, cy + y1, lp1.0));
    for &(ix, iy) in &client_pts[1..] {
        let lp = lparam_for(target, top, ix, iy);
        waypoints.push((cx + ix, cy + iy, lp.0));
    }
    let step_pause_ms = match duration_ms {
        Some(ms) => (ms / (waypoints.len().saturating_sub(1).max(1) as u64)).max(4),
        None => 14,
    };
    let timing = WarpTiming::for_window(top);
    let mut io = Win32WarpIo::new(top, target);
    let (restored, retries) = run_warp_with_retries(
        WARP_MAX_RETRIES,
        || run_drag_warp(&mut io, &waypoints, button, mods, step_pause_ms, timing),
        wait_before_warp_retry,
    )?;
    Ok(WarpReport { target, sx: cx + x_last, sy: cy + y_last, restored, retries })
}

fn post_mouse_state(top: HWND, x: i32, y: i32, button: Button, mods: Mods, down_state: bool) -> Result<HWND, String> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
    if mods.alt || mods.meta {
        return Err("Alt/Win modifier mouse actions need a real keyboard state; use target isolate (child session)".into());
    }
    let (target, lp) = deepest_child_at(top, x, y);
    let (down, up, mk, mk_up) = wm_mouse_info(button, mods);
    unsafe {
        PostMessageW(Some(target), WM_MOUSEMOVE, WPARAM(if down_state { mk_up & 0xFFFF } else { mk & 0xFFFF }), lp).map_err(|e| e.to_string())?;
        let (msg, wp) = if down_state { (down, mk) } else { (up, mk_up) };
        PostMessageW(Some(target), msg, WPARAM(wp), lp).map_err(|e| e.to_string())?;
    }
    Ok(target)
}

fn post_drag(top: HWND, from: (i32, i32), to: (i32, i32), button: Button, mods: Mods, duration_ms: Option<u64>) -> Result<HWND, String> {
    use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;
    if mods.alt || mods.meta {
        return Err("Alt/Win modifier drag needs a real keyboard state; use target isolate (child session)".into());
    }
    let (x1, y1) = from;
    let (x2, y2) = to;
    let (target, lp1) = deepest_child_at(top, x1, y1);
    let (down, up, mk, mk_up) = wm_mouse_info(button, mods);
    let mk_move = mk & 0xFFFF;
    unsafe {
        PostMessageW(Some(target), WM_MOUSEMOVE, WPARAM(mk_up & 0xFFFF), lp1).map_err(|e| e.to_string())?;
        PostMessageW(Some(target), down, WPARAM(mk), lp1).map_err(|e| e.to_string())?;
        let (steps, pause_ms) = match duration_ms {
            Some(ms) => {
                let s = (ms / 12).clamp(8, 120) as i32;
                (s, (ms / s as u64).max(4))
            }
            None => (8, 6),
        };
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let ix = x1 + ((x2 - x1) as f64 * t).round() as i32;
            let iy = y1 + ((y2 - y1) as f64 * t).round() as i32;
            let lp = lparam_for(target, top, ix, iy);
            std::thread::sleep(Duration::from_millis(pause_ms));
            PostMessageW(Some(target), WM_MOUSEMOVE, WPARAM(mk_move), lp).map_err(|e| e.to_string())?;
        }
        let lp2 = lparam_for(target, top, x2, y2);
        PostMessageW(Some(target), up, WPARAM(mk_up), lp2).map_err(|e| e.to_string())?;
    }
    Ok(target)
}

fn wheel_delta_from_px(d: f64, invert: bool) -> i32 {
    if d == 0.0 {
        return 0;
    }
    let notches = ((d / 100.0).round() as i32).clamp(-50, 50);
    let n = if notches == 0 { d.signum() as i32 } else { notches };
    (if invert { -n } else { n }) * 120
}

fn post_wheel(top: HWND, x: i32, y: i32, dx: f64, dy: f64, mods: Mods) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{WM_MOUSEHWHEEL, WM_MOUSEWHEEL};
    let (target, _) = deepest_child_at(top, x, y);
    let (cx, cy, _, _) = win::client_rect_screen(top).ok_or("window is gone")?;
    let (sx, sy) = scale_point(cx + x, cy + y, win::logical_scale(target));
    let lp = LPARAM(((sy as u32 as isize & 0xFFFF) << 16) | (sx as u32 as isize & 0xFFFF));
    let mk_mod = (if mods.shift { 0x0004usize } else { 0 }) | (if mods.ctrl { 0x0008usize } else { 0 });
    let v_delta = wheel_delta_from_px(dy, true);
    let h_delta = wheel_delta_from_px(dx, false);
    unsafe {
        if v_delta != 0 {
            let wp = (((v_delta as i16 as u16) as usize) << 16) | mk_mod;
            PostMessageW(Some(target), WM_MOUSEWHEEL, WPARAM(wp), lp).map_err(|e| e.to_string())?;
        }
        if h_delta != 0 {
            let wp = (((h_delta as i16 as u16) as usize) << 16) | mk_mod;
            PostMessageW(Some(target), WM_MOUSEHWHEEL, WPARAM(wp), lp).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

impl DesktopDriver {
    fn vfocus_client_point(&self, handle: &str, at: &Pointer) -> Result<(i32, i32), String> {
        let (h, x, y) = self.client_point(handle, at)?;
        Ok(scale_point(x, y, win::logical_scale(h)))
    }

    pub(super) fn perform_vfocus(&self, handle: &str, vf: &vfocus::VFocusClient, action: &DAction) -> Result<(), String> {
        match action {
            DAction::Click { at, button, count, mods, .. } => {
                let (x, y) = self.vfocus_client_point(handle, at)?;
                vf.click(x, y, *button, *count, *mods)
            }
            DAction::Hover { at, .. } => {
                let (x, y) = self.vfocus_client_point(handle, at)?;
                vf.move_to(x, y)
            }
            DAction::Drag { from, to, button, mods, duration_ms, .. } => {
                let (x1, y1) = self.vfocus_client_point(handle, from)?;
                let (x2, y2) = self.vfocus_client_point(handle, to)?;
                vf.drag((x1, y1), (x2, y2), *button, *mods, *duration_ms)
            }
            DAction::MouseDown { at, button, mods, .. } => {
                let (x, y) = self.vfocus_client_point(handle, at)?;
                vf.mouse_state(x, y, *button, *mods, true)
            }
            DAction::MouseUp { at, button, mods, .. } => {
                let (x, y) = self.vfocus_client_point(handle, at)?;
                vf.mouse_state(x, y, *button, *mods, false)
            }
            DAction::Type { into: Some(k), text, .. } => {
                let (x, y) = self.vfocus_client_point(handle, &Pointer::Key(k.clone()))?;
                vf.click(x, y, Button::Left, 1, Mods::default())?;
                vf.type_text(text)
            }
            DAction::Type { into: None, text, .. } => vf.type_text(text),
            DAction::Key { chord } => vf.key(chord),
            DAction::KeyDown { chord } => vf.key_state(chord, true),
            DAction::KeyUp { chord } => vf.key_state(chord, false),
            DAction::Wheel { at, dx, dy, mods } => {
                let sc = if mods.is_empty() { self.scroll_container_at(handle, at.as_ref()) } else { None };
                let before = sc.as_ref().and_then(read_uia_scroll_pct);
                let (x, y) = match at {
                    Some(p) => self.vfocus_client_point(handle, p)?,
                    None => {
                        let h = hwnd(handle)?;
                        let (_, _, cw, ch) = win::client_rect_screen(h).ok_or("window is gone")?;
                        scale_point(cw / 2, ch / 2, win::logical_scale(h))
                    }
                };
                vf.wheel(x, y, wheel_delta_from_px(*dx, false), wheel_delta_from_px(*dy, true), *mods)?;
                if let (Some(sc), Some(b)) = (sc.as_ref(), before) {
                    self.record_uia_scroll_note(handle, sc, b, *dx, *dy);
                }
                Ok(())
            }
            other => self.perform_inner(handle, other),
        }
    }

    fn client_point(&self, handle: &str, at: &Pointer) -> Result<(HWND, i32, i32), String> {
        let h = hwnd(handle)?;
        match at {
            Pointer::Pixel(x, y) => Ok((h, x.round() as i32, y.round() as i32)),
            Pointer::Key(k) => {
                let (sx, sy) = self.screen_point(handle, &Pointer::Key(k.clone()))?;
                let (cx, cy, _, _) = win::client_rect_screen(h).ok_or("window is gone")?;
                Ok((h, sx - cx, sy - cy))
            }
        }
    }

    /// On the user's desktop, guard against colliding with physically held user modifier keys
    /// (`Alt`/`Ctrl`/`Shift`/`Win`) and active mouse clicks/drags; isolated sessions and vfocus
    /// drive input of their own and never share physical keyboard/mouse state with the user.
    pub(super) fn guard_user_input(&self, handle: &str, action: &DAction) -> Result<(), String> {
        if self.real_input
            || self.vfocus.lock().unwrap().contains_key(handle)
            || !users_desktop(&win::thread_desktop())
        {
            return Ok(());
        }
        if warps_cursor(action) {
            match click_guard::yield_for_warp() {
                click_guard::WarpQuietVerdict::Clear { waited, .. } if waited.is_zero() => {}
                click_guard::WarpQuietVerdict::Clear { waited, reason } => {
                    self.append_action_note(handle, format!("warp_wait={}ms({reason})", waited.as_millis()));
                }
                click_guard::WarpQuietVerdict::Busy { waited, reason } => {
                    // Never block releasing an already-held mouse button (`MouseUp`); `run_mouse_state_warp`
                    // posts `WM_*BUTTONUP` without moving the cursor if the user is active.
                    if !matches!(action, DAction::MouseUp { .. }) {
                        return Err(format!(
                            "refused warp action on your desktop: {reason} (waited {}ms)",
                            waited.as_millis()
                        ));
                    }
                }
            }
            return Ok(());
        }
        let check_mods = |this: &Self| -> Result<(), String> {
            match click_guard::yield_to_user_modifiers() {
                click_guard::ModVerdict::Clear => Ok(()),
                click_guard::ModVerdict::Released { seen, waited } => {
                    this.append_action_note(
                        handle,
                        format!("mod_wait={}ms({})", waited.as_millis(), click_guard::format_modifiers(seen)),
                    );
                    Ok(())
                }
                click_guard::ModVerdict::StillHeld { still_held, waited } => Err(format!(
                    "refused desktop input while you hold {} (waited {}ms) — would collide into unintended hotkey/click",
                    click_guard::format_modifiers(still_held),
                    waited.as_millis()
                )),
            }
        };
        let needs_mods = collides_with_user_modifiers(action);
        if needs_mods {
            check_mods(self)?;
        }
        if presses_pointer(action) {
            let v = click_guard::yield_to_user();
            if v.cause == click_guard::Cause::Timeout && v.held == Some(click_guard::Hold::ButtonDown) {
                return Err(format!(
                    "refused pointer action on your desktop: user is still holding a mouse button (waited {}ms)",
                    v.waited.as_millis()
                ));
            }
            if let Some(h) = v.held {
                self.append_action_note(handle, format!("yield={}ms({h:?}->{:?})", v.waited.as_millis(), v.cause));
                // Re-check modifiers in case the user pressed Alt/Ctrl/Shift/Win while we waited on the mouse.
                if needs_mods {
                    check_mods(self)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn perform_inner(&self, handle: &str, action: &DAction) -> Result<(), String> {
        let on_user_desktop = !self.real_input && users_desktop(&win::thread_desktop());
        let note_warp = |op: &str, x: i32, y: i32, r: &WarpReport| {
            let tail = if r.restored { "restored" } else { "cursor_kept_by_user" };
            let ret = if r.retries > 0 { format!(", retries={}", r.retries) } else { String::new() };
            format!("{op}({x},{y} screen={},{}->0x{:x}, {tail}{ret})", r.sx, r.sy, r.target.0 as usize)
        };
        match action {
            DAction::Click { at, button, count, mods, warp: true } => {
                let (h, x, y) = self.client_point(handle, at)?;
                let eff_mods = self.effective_mods(handle, *mods);
                let (target, _) = deepest_child_at(h, x, y);
                self.sanitize_target_modifiers(handle, h, target, eff_mods);
                let r = post_mouse_warp(h, x, y, *button, *count, eff_mods)?;
                if on_user_desktop {
                    self.append_action_note(handle, note_warp("warp_click", x, y, &r));
                }
                Ok(())
            }
            DAction::Click { at: Pointer::Key(k), button: Button::Left, count: 1, mods, warp: false }
                if self.effective_mods(handle, *mods).is_empty() =>
            {
                self.press(handle, k)
            }
            DAction::Click { at: Pointer::Key(k), button: Button::Left, count, mods, warp: false } => {
                ensure_mta();
                let el = self.element(handle, k)?;
                let eff_mods = self.effective_mods(handle, *mods);
                if eff_mods.is_empty() && *count > 1 {
                    let legacy = unsafe { el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId) };
                    if let Ok(p) = legacy
                        && unsafe { p.DoDefaultAction() }.is_ok()
                    {
                        return Ok(());
                    }
                }
                self.post_click(handle, hwnd(handle)?, &el, Button::Left, *count, eff_mods)
            }
            DAction::Click { at: Pointer::Key(k), button: Button::Right, mods, warp: false, .. }
                if self.effective_mods(handle, *mods).is_empty() =>
            {
                ensure_mta();
                let el = self.element(handle, k)?;
                let e3: IUIAutomationElement3 = el.cast().map_err(|_| "context menus need Windows 10+".to_string())?;
                unsafe { e3.ShowContextMenu() }.map_err(|e| format!("context menu: {e}"))
            }
            DAction::Click { at: Pointer::Key(k), button, count, mods, warp: false } => {
                ensure_mta();
                let el = self.element(handle, k)?;
                self.post_click(handle, hwnd(handle)?, &el, *button, *count, *mods)
            }
            DAction::Click { at: Pointer::Pixel(x, y), button, count, mods, warp: false } => {
                let h = hwnd(handle)?;
                let (ix, iy) = (x.round() as i32, y.round() as i32);
                let eff_mods = self.effective_mods(handle, *mods);
                let (target_hint, _) = deepest_child_at(h, ix, iy);
                self.sanitize_target_modifiers(handle, h, target_hint, eff_mods);
                let target = post_mouse(h, ix, iy, *button, *count, eff_mods)?;
                if on_user_desktop {
                    self.append_action_note(handle, format!("post_mouse({ix},{iy}->0x{:x})", target.0 as usize));
                }
                Ok(())
            }
            DAction::Hover { at, warp: true } => {
                let (h, x, y) = self.client_point(handle, at)?;
                let (target, _) = deepest_child_at(h, x, y);
                self.sanitize_target_modifiers(handle, h, target, Mods::default());
                let r = post_hover_warp(h, x, y)?;
                if on_user_desktop {
                    self.append_action_note(handle, note_warp("warp_hover", x, y, &r));
                }
                Ok(())
            }
            DAction::Hover { warp: false, .. } => {
                Err("hover needs the real pointer; use key: \"warp\", target vfocus, or target isolate (child session)".into())
            }
            DAction::Drag { from, to, button, mods, duration_ms, relative, path, warp, .. } => {
                let (h, x1, y1) = self.client_point(handle, from)?;
                let (x2, y2) = if *relative {
                    match to {
                        Pointer::Pixel(dx, dy) => (x1 + dx.round() as i32, y1 + dy.round() as i32),
                        other => {
                            let (_, tx, ty) = self.client_point(handle, other)?;
                            (tx, ty)
                        }
                    }
                } else {
                    let (_, tx, ty) = self.client_point(handle, to)?;
                    (tx, ty)
                };
                let eff_mods = self.effective_mods(handle, *mods);
                let (target_hint, _) = deepest_child_at(h, x1, y1);
                self.sanitize_target_modifiers(handle, h, target_hint, eff_mods);
                if *warp {
                    let r = post_drag_warp(h, (x1, y1), (x2, y2), path, *button, eff_mods, *duration_ms)?;
                    if on_user_desktop {
                        self.append_action_note(handle, note_warp("warp_drag", x2, y2, &r));
                    }
                } else {
                    let target = post_drag(h, (x1, y1), (x2, y2), *button, eff_mods, *duration_ms)?;
                    if on_user_desktop {
                        self.append_action_note(handle, format!("post_drag({x1},{y1}->{x2},{y2}->0x{:x})", target.0 as usize));
                    }
                }
                Ok(())
            }
            DAction::MouseDown { at, button, mods, warp } => {
                let (h, x, y) = self.client_point(handle, at)?;
                let eff_mods = self.effective_mods(handle, *mods);
                let (target_hint, _) = deepest_child_at(h, x, y);
                self.sanitize_target_modifiers(handle, h, target_hint, eff_mods);
                if *warp {
                    let r = post_mouse_state_warp(h, x, y, *button, eff_mods, true)?;
                    if on_user_desktop {
                        self.append_action_note(handle, note_warp("warp_down", x, y, &r));
                    }
                } else {
                    let target = post_mouse_state(h, x, y, *button, eff_mods, true)?;
                    if on_user_desktop {
                        self.append_action_note(handle, format!("post_down({x},{y}->0x{:x})", target.0 as usize));
                    }
                }
                Ok(())
            }
            DAction::MouseUp { at, button, mods, warp } => {
                let (h, x, y) = self.client_point(handle, at)?;
                let eff_mods = self.effective_mods(handle, *mods);
                if *warp {
                    let r = post_mouse_state_warp(h, x, y, *button, eff_mods, false)?;
                    if on_user_desktop {
                        self.append_action_note(handle, note_warp("warp_up", x, y, &r));
                    }
                } else {
                    let target = post_mouse_state(h, x, y, *button, eff_mods, false)?;
                    if on_user_desktop {
                        self.append_action_note(handle, format!("post_up({x},{y}->0x{:x})", target.0 as usize));
                    }
                }
                Ok(())
            }
            DAction::Type { into: Some(k), text, .. } => self.set_text(handle, k, text),
            DAction::Type { into: None, text, .. } => {
                let focus = self.post_chars(handle, text)?;
                if on_user_desktop {
                    self.append_action_note(handle, format!("post_chars({}ch->0x{:x})", text.chars().count(), focus.0 as usize));
                }
                Ok(())
            }
            DAction::InjectFile { .. } => {
                Err("paste_file/drop_file needs real input; use target isolate (child session) for this app".into())
            }
            DAction::Key { chord } => {
                let focus = self.post_key(handle, chord)?;
                if on_user_desktop {
                    self.append_action_note(handle, format!("post_key({}->0x{:x})", chord.key, focus.0 as usize));
                }
                Ok(())
            }
            DAction::KeyDown { chord } => {
                let focus = self.post_key_state(handle, chord, true)?;
                if on_user_desktop {
                    self.append_action_note(handle, format!("post_keydown({}->0x{:x})", chord.key, focus.0 as usize));
                }
                Ok(())
            }
            DAction::KeyUp { chord } => {
                let focus = self.post_key_state(handle, chord, false)?;
                if on_user_desktop {
                    self.append_action_note(handle, format!("post_keyup({}->0x{:x})", chord.key, focus.0 as usize));
                }
                Ok(())
            }
            DAction::ScrollTo { key } => self.scroll_into_view(handle, key),
            DAction::Wheel { at, dx, dy, mods } => {
                let eff_mods = self.effective_mods(handle, *mods);
                if let Some(p) = at {
                    let sc = if eff_mods.is_empty() { self.scroll_container_at(handle, Some(p)) } else { None };
                    let before = sc.as_ref().and_then(read_uia_scroll_pct);
                    let (h, x, y) = self.client_point(handle, p)?;
                    let (target_hint, _) = deepest_child_at(h, x, y);
                    self.sanitize_target_modifiers(handle, h, target_hint, eff_mods);
                    post_wheel(h, x, y, *dx, *dy, eff_mods)?;
                    if let (Some(sc), Some(b)) = (sc.as_ref(), before) {
                        std::thread::sleep(Duration::from_millis(25));
                        let after = read_uia_scroll_pct(sc);
                        // UWP/WinUI/XAML panes silently swallow background WM_MOUSEWHEEL; fall back
                        // automatically to UIA IUIAutomationScrollPattern on the exact pane under `at`.
                        let (b_axis, d_axis) = if dy.abs() >= dx.abs() { (b.0, *dy) } else { (b.1, *dx) };
                        let stuck = after.is_some_and(|a| {
                            let a_axis = if dy.abs() >= dx.abs() { a.0 } else { a.1 };
                            b_axis >= 0.0
                                && (a_axis - b_axis).abs() < 0.05
                                && !((d_axis < 0.0 && b_axis <= 0.1) || (d_axis > 0.0 && b_axis >= 99.9))
                        });
                        if stuck {
                            let _ = self.wheel_on_pattern(sc, *dx, *dy);
                        }
                        self.record_uia_scroll_note(handle, sc, b, *dx, *dy);
                    }
                    Ok(())
                } else if !eff_mods.is_empty() {
                    let h = hwnd(handle)?;
                    let (_, _, cw, ch) = win::client_rect_screen(h).ok_or("window is gone")?;
                    let (target_hint, _) = deepest_child_at(h, cw / 2, ch / 2);
                    self.sanitize_target_modifiers(handle, h, target_hint, eff_mods);
                    post_wheel(h, cw / 2, ch / 2, *dx, *dy, eff_mods)
                } else {
                    self.wheel(handle, None, *dx, *dy)
                }
            }
            DAction::Select { key, option } => self.select_option(handle, key, option),
            DAction::Navigate { .. } => Err("navigate works on browser tabs".into()),
        }
    }
}

fn read_uia_scroll_pct(sc: &IUIAutomationElement) -> Option<(f64, f64)> {
    unsafe {
        let p = sc.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).ok()?;
        let v = p.CurrentVerticalScrollPercent().unwrap_or(-1.0);
        let h = p.CurrentHorizontalScrollPercent().unwrap_or(-1.0);
        Some((v, h))
    }
}

fn uia_scroll_steps(d: f64) -> (ScrollAmount, i32) {
    if d == 0.0 {
        return (ScrollAmount_NoAmount, 0);
    }
    if d.abs() >= 400.0 {
        let amt = if d > 0.0 { ScrollAmount_LargeIncrement } else { ScrollAmount_LargeDecrement };
        let steps = ((d.abs() / 400.0).round() as i32).clamp(1, 6);
        (amt, steps)
    } else {
        let amt = if d > 0.0 { ScrollAmount_SmallIncrement } else { ScrollAmount_SmallDecrement };
        let steps = ((d.abs() / 100.0).ceil() as i32).clamp(1, 6);
        (amt, steps)
    }
}

fn format_uia_scroll_note(b: (f64, f64), a: (f64, f64), dx: f64, dy: f64) -> Option<String> {
    let (axis, bp, ap, d) = if dy.abs() >= dx.abs() { ('y', b.0, a.0, dy) } else { ('x', b.1, a.1, dx) };
    if bp < 0.0 && ap < 0.0 {
        return None;
    }
    let bi = bp.clamp(0.0, 100.0).round() as i64;
    let ai = ap.clamp(0.0, 100.0).round() as i64;
    if (ap - bp).abs() < 0.05 {
        let edge = if ai <= 0 && d < 0.0 {
            ", at top"
        } else if ai >= 100 && d > 0.0 {
            ", at bottom"
        } else {
            ""
        };
        Some(format!("scroll: no movement ({axis}={ai}%{edge})"))
    } else {
        let edge = if ai <= 0 {
            " (at top)"
        } else if ai >= 100 {
            " (at bottom)"
        } else {
            ""
        };
        Some(format!("scroll: {axis} {bi}%->{ai}%{edge}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};
    use windows::core::HSTRING;

    unsafe extern "system" fn plain_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> windows::Win32::Foundation::LRESULT {
        unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(h, m, wp, lp) }
    }

    #[test]
    fn only_pointer_presses_wait_for_the_users_mouse() {
        let at = || Pointer::Pixel(10.0, 10.0);
        let m = Mods::default();
        let chord = Chord { mods: m, key: "a".into() };
        for a in [
            DAction::Click { at: Pointer::Key("e1".into()), button: Button::Left, count: 1, mods: m, warp: false },
            DAction::Click { at: at(), button: Button::Right, count: 2, mods: m, warp: true },
            DAction::MouseDown { at: at(), button: Button::Left, mods: m, warp: false },
            DAction::MouseUp { at: at(), button: Button::Left, mods: m, warp: true },
            DAction::Hover { at: at(), warp: true },
            DAction::Drag { from: at(), to: at(), button: Button::Left, mods: m, duration_ms: None, human: false, relative: false, path: Vec::new(), warp: false },
        ] {
            assert!(presses_pointer(&a), "{a:?}");
        }
        for a in [
            DAction::MouseUp { at: at(), button: Button::Left, mods: m, warp: false },
            DAction::Hover { at: at(), warp: false },
            DAction::Key { chord: chord.clone() },
            DAction::KeyDown { chord },
            DAction::Type { into: None, text: "hi".into(), keystrokes: false, clear: false },
            DAction::Wheel { at: Some(at()), dx: 0.0, dy: 120.0, mods: m },
            DAction::Select { key: "e2".into(), option: "x".into() },
        ] {
            assert!(!presses_pointer(&a), "{a:?}");
        }
    }

    #[test]
    fn offscreen_parked_coordinates_are_rejected_for_warp() {
        assert!(!point_on_monitor(win::PARK_X, win::PARK_Y));
    }

    #[test]
    fn warp_state_machine_restores_cursor_and_yields_cleanly_on_user_input() {
        use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;

        struct FakeWarp {
            cursor: (i32, i32),
            button_down: bool,
            mod_down: bool,
            /// Optional user mouse intervention injected on a given sleep index (0-based): (new_cursor, btn_down).
            intervene_on_sleep: Option<(usize, (i32, i32), bool)>,
            /// Optional user keyboard modifier tap injected on a given sleep index (0-based).
            mod_on_sleep: Option<usize>,
            sleeps: usize,
            cursor_log: Vec<(i32, i32)>,
            msgs: Vec<u32>,
        }
        impl FakeWarp {
            fn new(orig: (i32, i32)) -> Self {
                Self {
                    cursor: orig,
                    button_down: false,
                    mod_down: false,
                    intervene_on_sleep: None,
                    mod_on_sleep: None,
                    sleeps: 0,
                    cursor_log: Vec::new(),
                    msgs: Vec::new(),
                }
            }
        }
        impl WarpIo for FakeWarp {
            fn get_cursor(&mut self) -> Option<(i32, i32)> {
                Some(self.cursor)
            }
            fn set_cursor(&mut self, x: i32, y: i32) -> Result<(), String> {
                self.cursor = (x, y);
                self.cursor_log.push((x, y));
                Ok(())
            }
            fn user_button_down(&mut self) -> bool {
                self.button_down
            }
            fn user_modifier_down(&mut self) -> bool {
                self.mod_down
            }
            fn post_msg(&mut self, msg: u32, _: usize, _: isize) -> Result<(), String> {
                self.msgs.push(msg);
                Ok(())
            }
            fn sleep_ms(&mut self, _: u64) {
                if let Some((idx, pos, btn)) = self.intervene_on_sleep
                    && self.sleeps == idx
                {
                    self.cursor = pos;
                    self.button_down = btn;
                }
                if self.mod_on_sleep == Some(self.sleeps) {
                    self.mod_down = true;
                }
                self.sleeps += 1;
            }
        }

        // 1. Clean single click restores original cursor and sends MOVE -> DOWN -> UP.
        let mut io = FakeWarp::new((50, 60));
        assert!(run_mouse_warp(&mut io, (400, 300), 0, Button::Left, 1, Mods::default(), WarpTiming::NORMAL).unwrap());
        assert_eq!(io.msgs, vec![WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP]);
        assert_eq!(io.cursor, (50, 60), "original cursor restored");

        // 2. User moves mouse during hover wait -> aborts before press (PrePressYield) and NEVER yanks cursor back.
        let mut io = FakeWarp::new((50, 60));
        io.intervene_on_sleep = Some((0, (900, 700), false));
        let err = run_mouse_warp(&mut io, (400, 300), 0, Button::Left, 1, Mods::default(), WarpTiming::NORMAL).unwrap_err();
        assert!(matches!(err, WarpErr::PrePressYield(ref s) if s.contains("yielded")), "{err:?}");
        assert_eq!(io.msgs, vec![WM_MOUSEMOVE], "no button press after user moved");
        assert_eq!(io.cursor, (900, 700), "must not yank user's cursor back to orig");

        // 3. User grabs mouse mid-click (after DOWN) -> Fatal (never retried), still releases UP without yanking cursor.
        let mut io = FakeWarp::new((50, 60));
        io.intervene_on_sleep = Some((1, (950, 720), false));
        let err = run_mouse_warp(&mut io, (400, 300), 0, Button::Left, 1, Mods::default(), WarpTiming::NORMAL).unwrap_err();
        assert!(matches!(err, WarpErr::Fatal(ref s) if s.contains("yielded mid-click")), "{err:?}");
        assert_eq!(io.msgs, vec![WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP], "must pair DOWN with UP");
        assert_eq!(io.cursor, (950, 720), "must not yank user's cursor back after mid-click yield");

        // 4. Clean double click sends DBLCLK on second press and restores orig.
        let mut io = FakeWarp::new((10, 20));
        assert!(run_mouse_warp(&mut io, (300, 300), 0, Button::Left, 2, Mods::default(), WarpTiming::NORMAL).unwrap());
        assert_eq!(io.msgs, vec![WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, WM_LBUTTONUP]);
        assert_eq!(io.cursor, (10, 20));

        // 5. Hover restores orig when unclaimed, yields without yank when user moves.
        let mut io = FakeWarp::new((15, 25));
        assert!(run_hover_warp(&mut io, 300, 300, 0, WarpTiming::NORMAL).unwrap());
        assert_eq!(io.msgs, vec![WM_MOUSEMOVE]);
        assert_eq!(io.cursor, (15, 25));
        let mut io = FakeWarp::new((15, 25));
        io.intervene_on_sleep = Some((0, (800, 400), false));
        assert!(!run_hover_warp(&mut io, 300, 300, 0, WarpTiming::NORMAL).unwrap(), "must report cursor_kept_by_user when user moved");
        assert_eq!(io.cursor, (800, 400), "hover must not yank if user moved");

        // 6. User already holding mouse button at entry -> PrePressYield BEFORE set_cursor (zero cursor jump).
        let mut io = FakeWarp::new((120, 240));
        io.button_down = true;
        let err = run_mouse_warp(&mut io, (400, 300), 0, Button::Left, 1, Mods::default(), WarpTiming::NORMAL).unwrap_err();
        assert!(matches!(err, WarpErr::PrePressYield(ref s) if s.contains("before move")), "{err:?}");
        assert!(io.msgs.is_empty(), "must not post any message when button held at entry");
        assert_eq!(io.cursor, (120, 240), "must never jump cursor before aborting");

        let mut io = FakeWarp::new((120, 240));
        io.button_down = true;
        let err = run_hover_warp(&mut io, 400, 300, 0, WarpTiming::NORMAL).unwrap_err();
        assert!(matches!(err, WarpErr::PrePressYield(ref s) if s.contains("before move")), "{err:?}");
        assert!(io.msgs.is_empty());
        assert_eq!(io.cursor, (120, 240));

        // Releasing an already-held button via warp_up while user holds a button still posts UP without jumping cursor.
        let mut io = FakeWarp::new((120, 240));
        io.button_down = true;
        let err = run_mouse_state_warp(&mut io, (400, 300), 0, Button::Left, Mods::default(), false, WarpTiming::NORMAL).unwrap_err();
        assert!(matches!(err, WarpErr::Fatal(ref s) if s.contains("before move")), "{err:?}");
        assert_eq!(io.msgs, vec![WM_LBUTTONUP], "must still release UP without moving cursor");
        assert_eq!(io.cursor, (120, 240));

        // 7. Pre-press flick retries cleanly; mid-click Fatal error NEVER retries.
        let mut tries = 0u8;
        let (restored, retries) = run_warp_with_retries(
            2,
            || {
                tries += 1;
                if tries == 1 {
                    Err(WarpErr::PrePressYield("brief flick".into()))
                } else {
                    Ok(true)
                }
            },
            || Ok(()),
        )
        .unwrap();
        assert!(restored && retries == 1 && tries == 2);

        let mut mid_tries = 0u8;
        let mid_err = run_warp_with_retries(
            2,
            || {
                mid_tries += 1;
                Err(WarpErr::Fatal("yielded mid-click".into()))
            },
            || Ok(()),
        )
        .unwrap_err();
        assert!(mid_err.contains("mid-click") && mid_tries == 1, "mid-click must never retry");

        // 8. Typing Shift in PowerShell during hover (mouse untouched) MUST restore orig cursor and PrePressYield.
        let mut io = FakeWarp::new((77, 88));
        io.mod_on_sleep = Some(0);
        let err = run_mouse_warp(&mut io, (400, 300), 0, Button::Left, 1, Mods::default(), WarpTiming::NORMAL).unwrap_err();
        assert!(matches!(err, WarpErr::PrePressYield(ref s) if s.contains("modifier")), "{err:?}");
        assert_eq!(io.msgs, vec![WM_MOUSEMOVE], "must yield before button press");
        assert_eq!(io.cursor, (77, 88), "PowerShell Shift tap must restore cursor to orig, never strand it at (400,300)");

        // 9. Typing Shift in PowerShell during hold_ms (after DOWN, mouse untouched) MUST finish UP, restore orig, and succeed.
        let mut io = FakeWarp::new((77, 88));
        io.mod_on_sleep = Some(1);
        assert!(run_mouse_warp(&mut io, (400, 300), 0, Button::Left, 1, Mods::default(), WarpTiming::NORMAL).unwrap());
        assert_eq!(io.msgs, vec![WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP]);
        assert_eq!(io.cursor, (77, 88), "cursor restored cleanly even when Shift was tapped during hold_ms");

        // 10. Warp drag moves across waypoints, restores orig, and releases UP without yanking if user grabs mouse mid-drag.
        let pts = [(100, 100, 1), (150, 120, 2), (200, 140, 3)];
        let mut io = FakeWarp::new((33, 44));
        assert!(run_drag_warp(&mut io, &pts, Button::Left, Mods::default(), 10, WarpTiming::NORMAL).unwrap());
        assert_eq!(io.msgs, vec![WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEMOVE, WM_LBUTTONUP]);
        assert_eq!(io.cursor, (33, 44));

        let mut io = FakeWarp::new((33, 44));
        io.intervene_on_sleep = Some((1, (900, 800), false));
        let err = run_drag_warp(&mut io, &pts, Button::Left, Mods::default(), 10, WarpTiming::NORMAL).unwrap_err();
        assert!(matches!(err, WarpErr::Fatal(ref s) if s.contains("mid-drag")), "{err:?}");
        assert_eq!(io.msgs, vec![WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP], "must pair DOWN with UP on mid-drag yield");
        assert_eq!(io.cursor, (900, 800), "must not yank cursor back when user grabbed mouse mid-drag");
    }

    #[test]
    fn activateapp_mouseactivate_and_modifier_keyup_never_steal_focus_or_open_menu() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::System::StationsAndDesktops::{CloseDesktop, DESKTOP_CONTROL_FLAGS, HDESK, OpenDesktopW, SetThreadDesktop};
        use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
        use windows::Win32::UI::WindowsAndMessaging::{
            AppendMenuW, CreateMenu, CreateWindowExW, DestroyWindow, DispatchMessageW, HTCLIENT, MF_STRING, MSG, PM_REMOVE,
            PeekMessageW, RegisterClassW, SW_SHOW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WINDOW_EX_STYLE,
            WM_ACTIVATEAPP, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        };
        let name = format!("cua-test-wake-{}", std::process::id());
        win::hidden_desktop(&name).unwrap();
        let d = unsafe { OpenDesktopW(&HSTRING::from(name.as_str()), DESKTOP_CONTROL_FLAGS(0), false, 0x1000_0000) }
            .expect("open test desktop");
        let raw = d.0 as usize;
        let stole = std::thread::spawn(move || unsafe {
            SetThreadDesktop(HDESK(raw as *mut core::ffi::c_void)).expect("set thread desktop");
            let inst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(plain_proc),
                hInstance: inst.into(),
                lpszClassName: windows::core::w!("CuaTestWakeSafety"),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let menu = CreateMenu().unwrap();
            let _ = AppendMenuW(menu, MF_STRING, 1, windows::core::w!("File"));
            let bg = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("CuaTestWakeSafety"),
                windows::core::w!("bg"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                300,
                200,
                None,
                Some(menu),
                Some(inst.into()),
                None,
            )
            .expect("bg window");
            let fg = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("CuaTestWakeSafety"),
                windows::core::w!("fg"),
                WS_OVERLAPPEDWINDOW,
                320,
                0,
                300,
                200,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .expect("fg window");
            let _ = ShowWindow(fg, SW_SHOW);
            let _ = ShowWindow(bg, SW_SHOWNOACTIVATE);
            let pump = || {
                let mut msg = MSG::default();
                for _ in 0..15 {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            pump();
            assert_eq!(GetActiveWindow(), fg);
            let _ = PostMessageW(Some(bg), WM_ACTIVATEAPP, WPARAM(1), LPARAM(0));
            let lp = ((WM_LBUTTONDOWN as isize) << 16) | (HTCLIENT as isize & 0xFFFF);
            let _ = PostMessageW(Some(bg), WM_MOUSEACTIVATE, WPARAM(bg.0 as usize), LPARAM(lp));
            clear_stuck_target_modifiers(bg, Mods::default());
            pump();
            let active = GetActiveWindow();
            let _ = DestroyWindow(bg);
            let _ = DestroyWindow(fg);
            active == bg
        })
        .join()
        .expect("wake safety thread");
        unsafe {
            let _ = CloseDesktop(d);
        }
        assert!(!stole, "WM_ACTIVATEAPP + WM_MOUSEACTIVATE + clear_stuck_target_modifiers must never steal focus");
    }

    #[test]
    fn win32_warp_io_pairs_activateapp_on_background_window_and_preserves_kept_modifiers() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::System::StationsAndDesktops::{CloseDesktop, DESKTOP_CONTROL_FLAGS, HDESK, OpenDesktopW, SetThreadDesktop};
        use windows::Win32::UI::Input::KeyboardAndMouse::{VK_LSHIFT, VK_MENU, VK_RSHIFT, VK_SHIFT};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow,
            WINDOW_EX_STYLE, WM_ACTIVATEAPP, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        };
        let name = format!("cua-test-pair-{}", std::process::id());
        win::hidden_desktop(&name).unwrap();
        let d = unsafe { OpenDesktopW(&HSTRING::from(name.as_str()), DESKTOP_CONTROL_FLAGS(0), false, 0x1000_0000) }
            .expect("open test desktop");
        let raw = d.0 as usize;
        let (activate_wparams, keyups_with_shift_kept) = std::thread::spawn(move || unsafe {
            SetThreadDesktop(HDESK(raw as *mut core::ffi::c_void)).expect("set thread desktop");
            let inst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(plain_proc),
                hInstance: inst.into(),
                lpszClassName: windows::core::w!("CuaTestPairWake"),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let bg = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("CuaTestPairWake"),
                windows::core::w!("bg"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                240,
                180,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .expect("bg window");
            let _ = ShowWindow(bg, SW_SHOWNOACTIVATE);
            let mut msg = MSG::default();
            for _ in 0..64 {
                if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
            }

            {
                let mut io = Win32WarpIo {
                    top: bg,
                    target: bg,
                    was_inactive: true,
                    fg_tid: 42,
                    woke: false,
                    keep_awake: false,
                    force_deactivate: false,
                    orig_clip: None,
                };
                // Multiple wake_inactive calls during one click must emit WM_ACTIVATEAPP(1) ONLY ONCE,
                // and Drop must pair it with WM_ACTIVATEAPP(0).
                io.wake_inactive(None);
                io.wake_inactive(Some(WM_LBUTTONDOWN));
            }
            {
                // Foreground window (was_inactive=false) must receive NEITHER WM_ACTIVATEAPP nor WM_MOUSEACTIVATE.
                let mut fg_io = Win32WarpIo {
                    top: bg,
                    target: bg,
                    was_inactive: false,
                    fg_tid: 0,
                    woke: false,
                    keep_awake: false,
                    force_deactivate: false,
                    orig_clip: None,
                };
                fg_io.wake_inactive(None);
                fg_io.wake_inactive(Some(WM_LBUTTONDOWN));
            }

            let mut acts = Vec::new();
            let mut ma_count = 0usize;
            for _ in 0..64 {
                if !PeekMessageW(&mut msg, Some(bg), 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                if msg.message == WM_ACTIVATEAPP {
                    acts.push(msg.wParam.0);
                } else if msg.message == WM_MOUSEACTIVATE {
                    ma_count += 1;
                }
                windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
            }
            assert_eq!(ma_count, 1, "only the inactive io's press sends WM_MOUSEACTIVATE");

            // Keeping Shift held (as after KeyDown("Shift")) clears Alt/Ctrl without releasing Shift.
            clear_stuck_target_modifiers(bg, Mods { shift: true, ..Mods::default() });
            let mut keyups = Vec::new();
            for _ in 0..64 {
                if !PeekMessageW(&mut msg, Some(bg), 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                if msg.message == WM_KEYUP {
                    keyups.push(msg.wParam.0 as u16);
                }
                windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(bg);
            (acts, keyups)
        })
        .join()
        .expect("pair wake thread");
        unsafe {
            let _ = CloseDesktop(d);
        }
        assert_eq!(activate_wparams, vec![1, 0], "WM_ACTIVATEAPP(1) must fire once and pair with WM_ACTIVATEAPP(0) on drop");
        assert!(keyups_with_shift_kept.contains(&VK_MENU.0), "Alt must still be cleared");
        assert!(
            !keyups_with_shift_kept.contains(&VK_SHIFT.0)
                && !keyups_with_shift_kept.contains(&VK_LSHIFT.0)
                && !keyups_with_shift_kept.contains(&VK_RSHIFT.0),
            "held Shift must NOT be cleared: {keyups_with_shift_kept:?}"
        );
    }

    #[test]
    fn modifier_collision_guard_covers_posted_input_and_allows_releases() {
        let m = Mods::default();
        let at = || Pointer::Pixel(10.0, 10.0);
        let chord = || Chord::parse("Enter").unwrap();
        for guarded in [
            DAction::Key { chord: chord() },
            DAction::KeyDown { chord: chord() },
            DAction::Type { into: None, text: "hi".into(), keystrokes: false, clear: false },
            DAction::Click { at: at(), button: Button::Left, count: 1, mods: m, warp: false },
            DAction::Click { at: at(), button: Button::Left, count: 1, mods: m, warp: true },
            DAction::Hover { at: at(), warp: true },
            DAction::MouseDown { at: at(), button: Button::Left, mods: m, warp: false },
            DAction::MouseUp { at: at(), button: Button::Left, mods: m, warp: true },
            DAction::Drag { from: at(), to: at(), button: Button::Left, mods: m, duration_ms: None, human: false, relative: false, path: vec![], warp: false },
            DAction::Wheel { at: Some(at()), dx: 0.0, dy: 120.0, mods: m },
        ] {
            assert!(collides_with_user_modifiers(&guarded), "{guarded:?}");
        }
        for unguarded in [
            DAction::KeyUp { chord: chord() },
            DAction::MouseUp { at: at(), button: Button::Left, mods: m, warp: false },
            DAction::Type { into: Some("e1".into()), text: "hi".into(), keystrokes: false, clear: false },
            DAction::Select { key: "e1".into(), option: "A".into() },
            DAction::ScrollTo { key: "e1".into() },
        ] {
            assert!(!collides_with_user_modifiers(&unguarded), "{unguarded:?}");
        }
    }

    #[test]
    fn synthetic_focus_activates_a_window_so_it_is_posted_only_where_the_user_does_not_look() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::System::StationsAndDesktops::{CloseDesktop, DESKTOP_CONTROL_FLAGS, HDESK, OpenDesktopW, SetThreadDesktop};
        use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, TranslateMessage, WINDOW_EX_STYLE, WNDCLASSW,
            WS_OVERLAPPEDWINDOW,
        };
        // A desktop nobody sees: a window activated there cannot take the user's foreground.
        let name = format!("cua-test-focus-{}", std::process::id());
        win::hidden_desktop(&name).unwrap();
        let d = unsafe { OpenDesktopW(&HSTRING::from(name.as_str()), DESKTOP_CONTROL_FLAGS(0), false, 0x1000_0000) }.expect("open the test desktop");
        let raw = d.0 as usize;
        let (on_users, unseen) = std::thread::spawn(move || unsafe {
            SetThreadDesktop(HDESK(raw as *mut core::ffi::c_void)).expect("move to the test desktop");
            let inst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW { lpfnWndProc: Some(plain_proc), hInstance: inst.into(), lpszClassName: windows::core::w!("CuaTestSyntheticFocus"), ..Default::default() };
            RegisterClassW(&wc);
            let pump = || {
                let mut msg = MSG::default();
                for _ in 0..20 {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            // Whether a fresh window that leaves WM_ACTIVATE to DefWindowProc ends up active.
            let activated = |desktop: &str| {
                let h = CreateWindowExW(WINDOW_EX_STYLE(0), windows::core::w!("CuaTestSyntheticFocus"), windows::core::w!("plain"), WS_OVERLAPPEDWINDOW, 0, 0, 300, 200, None, None, Some(inst.into()), None)
                    .expect("test window");
                let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                pump();
                assert_ne!(GetActiveWindow(), h, "shown without activation");
                post_synthetic_focus_on(desktop, h, h);
                pump();
                let active = GetActiveWindow() == h;
                let _ = DestroyWindow(h);
                active
            };
            (activated("Default"), activated(&name))
        })
        .join()
        .expect("test desktop thread");
        unsafe {
            let _ = CloseDesktop(d);
        }
        assert!(!on_users, "on the user's desktop the window would have taken the foreground whenever Windows let its process");
        assert!(unseen, "on a desktop nobody sees, posted activation still makes the window active");
    }

    #[test]
    fn wm_char_units_skips_cr_before_lf() {
        let cr = b'\r' as u16;
        assert_eq!(wm_char_units("a\r\nb"), vec![b'a' as u16, cr, b'b' as u16]);
        assert_eq!(wm_char_units("a\nb"), vec![b'a' as u16, cr, b'b' as u16]);
        assert_eq!(wm_char_units("a\rb"), vec![b'a' as u16, cr, b'b' as u16]);
        assert_eq!(wm_char_units("\r\n\r\n"), vec![cr, cr]);
    }

    #[test]
    fn scale_point_converts_physical_to_logical() {
        assert_eq!(scale_point(150, 300, 1.5), (100, 200));
        assert_eq!(scale_point(100, 200, 1.0), (100, 200));
        assert_eq!(scale_point(100, 200, 0.0), (100, 200));
    }

    #[test]
    fn uia_scroll_helpers_step_and_format_telemetry() {
        assert_eq!(uia_scroll_steps(0.0), (ScrollAmount_NoAmount, 0));
        assert_eq!(uia_scroll_steps(-120.0), (ScrollAmount_SmallDecrement, 2));
        assert_eq!(uia_scroll_steps(-800.0), (ScrollAmount_LargeDecrement, 2));
        assert_eq!(uia_scroll_steps(450.0), (ScrollAmount_LargeIncrement, 1));
        assert_eq!(format_uia_scroll_note((85.0, -1.0), (62.0, -1.0), 0.0, -600.0).as_deref(), Some("scroll: y 85%->62%"));
        assert_eq!(format_uia_scroll_note((12.0, -1.0), (0.0, -1.0), 0.0, -600.0).as_deref(), Some("scroll: y 12%->0% (at top)"));
        assert_eq!(
            format_uia_scroll_note((0.0, -1.0), (0.0, -1.0), 0.0, -600.0).as_deref(),
            Some("scroll: no movement (y=0%, at top)")
        );
        assert_eq!(format_uia_scroll_note((-1.0, -1.0), (-1.0, -1.0), 0.0, -600.0), None);
    }

    #[test]
    #[ignore = "live interactive desktop test against occluded fx-fgonly.exe"]
    fn live_warp_against_occluded_fx_fgonly() {
        use std::path::PathBuf;
        use std::process::{Child, Command};
        use std::time::Instant;
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetCursorPos, GetForegroundWindow, HWND_BOTTOM, HWND_TOP, SWP_NOACTIVATE, SWP_NOSIZE, SetCursorPos,
            SetForegroundWindow, SetWindowPos,
        };

        assert!(
            users_desktop(&win::thread_desktop()),
            "must run on an active interactive Default desktop (e.g. Session 2 child), got {:?}",
            win::thread_desktop()
        );

        struct KillGuard(Vec<Child>);
        impl Drop for KillGuard {
            fn drop(&mut self) {
                for c in &mut self.0 {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let find_fx = |name: &str| {
            let rel = root.join("target").join("release").join(name);
            if rel.exists() { rel } else { root.join("target").join("debug").join(name) }
        };
        let fgonly_bin = find_fx("fx-fgonly.exe");
        let canvas_bin = find_fx("fx-canvas.exe");
        assert!(fgonly_bin.exists(), "missing {}", fgonly_bin.display());
        assert!(canvas_bin.exists(), "missing {}", canvas_bin.display());

        let mut guard = KillGuard(Vec::new());
        let p_fgonly = Command::new(&fgonly_bin).spawn().expect("spawn fx-fgonly");
        let fgonly_pid = p_fgonly.id();
        guard.0.push(p_fgonly);

        let p_occ = Command::new(&canvas_bin).spawn().expect("spawn fx-canvas occluder");
        let occ_pid = p_occ.id();
        guard.0.push(p_occ);

        let wait_hwnd = |pid: u32| -> HWND {
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                if let Some(h) = win::app_windows().into_iter().find(|&h| win::pid_of(h) == pid) {
                    return h;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("window for pid {pid} did not appear");
        };

        let fgonly = wait_hwnd(fgonly_pid);
        let occluder = wait_hwnd(occ_pid);
        std::thread::sleep(Duration::from_millis(200));

        // Position fx-fgonly occluded strictly behind fx-canvas, with fx-canvas as foreground.
        unsafe {
            let _ = SetWindowPos(fgonly, Some(HWND_BOTTOM), 220, 220, 640, 320, SWP_NOACTIVATE);
            let _ = SetWindowPos(occluder, Some(HWND_TOP), 180, 180, 740, 440, SWP_NOACTIVATE);
            let _ = SetForegroundWindow(occluder);
            let _ = SetCursorPos(980, 520);
        }
        std::thread::sleep(Duration::from_millis(150));

        let fg_before = unsafe { GetForegroundWindow() };
        assert_ne!(fg_before, fgonly, "fx-fgonly must start strictly behind another foreground window");
        let cursor = || -> (i32, i32) {
            let mut pt = POINT::default();
            unsafe { GetCursorPos(&mut pt) }.expect("GetCursorPos");
            (pt.x, pt.y)
        };
        let cur_before = cursor();

        let ocr_text = |h: HWND| -> String {
            std::thread::sleep(Duration::from_millis(120));
            let frame = crate::vision::capture_window(h).expect("capture fx-fgonly");
            let r = crate::vision::Region { x: 0, y: 0, w: frame.width, h: frame.height };
            crate::vision::forget("live-warp-test");
            let lines = crate::vision::ocr_cached("live-warp-test", &frame, r, "FX FgOnly Test").expect("ocr fx-fgonly");
            lines.into_iter().map(|l| l.text).collect::<Vec<_>>().join(" | ")
        };

        // 1. Plain PostMessageW click without warp fails on GetCursorPos()-polling app.
        post_mouse(fgonly, 140, 172, Button::Left, 1, Mods::default()).expect("plain post_mouse");
        let t1 = ocr_text(fgonly);
        assert!(t1.to_lowercase().contains("not real"), "expected 'not real' without warp, got: {t1}");

        // 2. Opt-in warp click delivers real GetCursorPos() hit with ZERO focus steal & cursor restore.
        post_mouse_warp(fgonly, 140, 172, Button::Left, 1, Mods::default()).expect("post_mouse_warp");
        assert_eq!(unsafe { GetForegroundWindow() }, fg_before, "warp click must not steal focus");
        assert_eq!(cursor(), cur_before, "warp click must restore cursor exactly");
        let t2 = ocr_text(fgonly);
        assert!(t2.to_lowercase().contains("click: real") && !t2.to_lowercase().contains("not real"), "expected 'Click: real' with warp, got: {t2}");

        // 3. Opt-in warp hover succeeds without focus steal and restores cursor.
        post_hover_warp(fgonly, 140, 172).expect("post_hover_warp");
        assert_eq!(unsafe { GetForegroundWindow() }, fg_before, "warp hover must not steal focus");
        assert_eq!(cursor(), cur_before, "warp hover must restore cursor exactly");

        // 4. Reset to 'not real', then verify warp mouse_down + 250ms hold + warp mouse_up produces 'Click: real'.
        post_mouse(fgonly, 140, 172, Button::Left, 1, Mods::default()).expect("reset plain click");
        assert!(ocr_text(fgonly).to_lowercase().contains("not real"));
        post_mouse_state_warp(fgonly, 140, 172, Button::Left, Mods::default(), true).expect("warp mouse_down");
        std::thread::sleep(Duration::from_millis(250));
        post_mouse_state_warp(fgonly, 140, 172, Button::Left, Mods::default(), false).expect("warp mouse_up");
        assert_eq!(unsafe { GetForegroundWindow() }, fg_before, "warp mouse_down/up must not steal focus");
        assert_eq!(cursor(), cur_before, "warp mouse_down/up must restore cursor exactly");
        let t4 = ocr_text(fgonly);
        assert!(t4.to_lowercase().contains("click: real") && !t4.to_lowercase().contains("not real"), "expected 'Click: real' from warp down+up, got: {t4}");

        // 5. Parked off-screen window must be refused cleanly.
        unsafe {
            let _ = SetWindowPos(fgonly, None, -12000, -12000, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE);
        }
        std::thread::sleep(Duration::from_millis(50));
        let err = post_mouse_warp(fgonly, 140, 172, Button::Left, 1, Mods::default()).unwrap_err();
        assert!(err.contains("off-screen"), "expected off-screen refusal, got: {err}");
    }
}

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
            DAction::Click { at, button, count, mods } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::click(x, y, *button, *count, *mods)
            }
            DAction::Hover { at } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::move_to(x, y)
            }
            DAction::Drag { from, to, button, mods, duration_ms, human, relative, path } => {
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
            DAction::MouseDown { at, button, mods } => {
                let (x, y) = self.screen_point(handle, at)?;
                input::mouse_down(x, y, *button, *mods)
            }
            DAction::MouseUp { at, button, mods } => {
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
        self.post_click(&el, Button::Left, 1, Mods::default())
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

    fn post_click(&self, el: &IUIAutomationElement, button: Button, count: u8, mods: Mods) -> Result<(), String> {
        let target = Self::native_hwnd(el).ok_or("this element has no background action; use target isolate for real clicks")?;
        let r = unsafe { el.CurrentBoundingRectangle() }.map_err(|e| e.to_string())?;
        if r.right <= r.left || r.bottom <= r.top {
            return Err("the element has no area on screen; scroll it into view first".into());
        }
        let (tx, ty, _, _) = win::client_rect_screen(target).ok_or("window is gone")?;
        let (x, y) = (((r.left + r.right) / 2 - tx).max(0), ((r.top + r.bottom) / 2 - ty).max(0));
        post_mouse(target, x, y, button, count, mods)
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
    fn post_chars(&self, handle: &str, text: &str) -> Result<(), String> {
        let h = hwnd(handle)?;
        let focus = focus_of(h).unwrap_or(h);
        post_synthetic_focus(h, focus);
        for ch in wm_char_units(text) {
            unsafe { PostMessageW(Some(focus), WM_CHAR, WPARAM(ch as usize), LPARAM(1)) }.map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn post_key(&self, handle: &str, chord: &Chord) -> Result<(), String> {
        if chord.mods.ctrl || chord.mods.alt || chord.mods.meta {
            return Err(format!(
                "{} needs a real keyboard state; run the app with target isolate (child session) or target vfocus for hotkeys",
                chord.key
            ));
        }
        let h = hwnd(handle)?;
        let focus = focus_of(h).unwrap_or(h);
        post_synthetic_focus(h, focus);
        let def = crate::web::keys::key_def(chord);
        if def.vk == 0 {
            return self.post_chars(handle, &chord.key);
        }
        let ext_bit = if def.extended { 1u32 << 24 } else { 0 };
        unsafe {
            PostMessageW(Some(focus), WM_KEYDOWN, WPARAM(def.vk as usize), LPARAM((1u32 | ext_bit) as isize)).map_err(|e| e.to_string())?;
            if let Some(t) = def.text.as_deref().filter(|t| *t != "\r" || chord.key == "Enter" || chord.key == "NumpadEnter") {
                for u in t.encode_utf16() {
                    PostMessageW(Some(focus), WM_CHAR, WPARAM(u as usize), LPARAM(1)).map_err(|e| e.to_string())?;
                }
            }
            PostMessageW(Some(focus), WM_KEYUP, WPARAM(def.vk as usize), LPARAM((0xC000_0001u32 | ext_bit) as isize)).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn post_key_state(&self, handle: &str, chord: &Chord, down: bool) -> Result<(), String> {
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
            return if down { self.post_chars(handle, &chord.key) } else { Ok(()) };
        }
        let ext_bit = if def.extended { 1u32 << 24 } else { 0 };
        unsafe {
            if down {
                post_synthetic_focus(h, focus);
                PostMessageW(Some(focus), WM_KEYDOWN, WPARAM(def.vk as usize), LPARAM((1u32 | ext_bit) as isize)).map_err(|e| e.to_string())?;
                if let Some(t) = def.text.as_deref().filter(|t| *t != "\r" || chord.key == "Enter" || chord.key == "NumpadEnter") {
                    for u in t.encode_utf16() {
                        PostMessageW(Some(focus), WM_CHAR, WPARAM(u as usize), LPARAM(1)).map_err(|e| e.to_string())?;
                    }
                }
            } else {
                PostMessageW(Some(focus), WM_KEYUP, WPARAM(def.vk as usize), LPARAM((0xC000_0001u32 | ext_bit) as isize)).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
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
            self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).insert(handle.to_string(), note);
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

/// Actions that press a button where the user's own clicks land. MouseUp only ends a press already
/// let through, and holding it would just stretch that press; the rest send no pointer press.
fn presses_pointer(action: &DAction) -> bool {
    matches!(action, DAction::Click { .. } | DAction::MouseDown { .. } | DAction::Drag { .. })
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
fn post_mouse(top: HWND, x: i32, y: i32, button: Button, count: u8, mods: Mods) -> Result<(), String> {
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
    Ok(())
}

fn post_mouse_state(top: HWND, x: i32, y: i32, button: Button, mods: Mods, down_state: bool) -> Result<(), String> {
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
    Ok(())
}

fn post_drag(top: HWND, from: (i32, i32), to: (i32, i32), button: Button, mods: Mods, duration_ms: Option<u64>) -> Result<(), String> {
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
    Ok(())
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
            DAction::Click { at, button, count, mods } => {
                let (x, y) = self.vfocus_client_point(handle, at)?;
                vf.click(x, y, *button, *count, *mods)
            }
            DAction::Hover { at } => {
                let (x, y) = self.vfocus_client_point(handle, at)?;
                vf.move_to(x, y)
            }
            DAction::Drag { from, to, button, mods, duration_ms, .. } => {
                let (x1, y1) = self.vfocus_client_point(handle, from)?;
                let (x2, y2) = self.vfocus_client_point(handle, to)?;
                vf.drag((x1, y1), (x2, y2), *button, *mods, *duration_ms)
            }
            DAction::MouseDown { at, button, mods } => {
                let (x, y) = self.vfocus_client_point(handle, at)?;
                vf.mouse_state(x, y, *button, *mods, true)
            }
            DAction::MouseUp { at, button, mods } => {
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

    /// On the user's desktop a pointer press waits for a quiet moment of the user's own mouse;
    /// real input and vfocus drive a pointer of their own.
    pub(super) fn yield_to_user_mouse(&self, handle: &str, action: &DAction) {
        if self.real_input
            || !presses_pointer(action)
            || self.vfocus.lock().unwrap().contains_key(handle)
            || !users_desktop(&win::thread_desktop())
        {
            return;
        }
        click_guard::yield_to_user();
    }

    pub(super) fn perform_inner(&self, handle: &str, action: &DAction) -> Result<(), String> {
        match action {
            DAction::Click { at: Pointer::Key(k), button: Button::Left, count: 1, mods } if mods.is_empty() => self.press(handle, k),
            DAction::Click { at: Pointer::Key(k), button: Button::Left, count, mods } => {
                ensure_mta();
                let el = self.element(handle, k)?;
                if mods.is_empty() && *count > 1 {
                    let legacy = unsafe { el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId) };
                    if let Ok(p) = legacy
                        && unsafe { p.DoDefaultAction() }.is_ok()
                    {
                        return Ok(());
                    }
                }
                self.post_click(&el, Button::Left, *count, *mods)
            }
            DAction::Click { at: Pointer::Key(k), button: Button::Right, mods, .. } if mods.is_empty() => {
                ensure_mta();
                let el = self.element(handle, k)?;
                let e3: IUIAutomationElement3 = el.cast().map_err(|_| "context menus need Windows 10+".to_string())?;
                unsafe { e3.ShowContextMenu() }.map_err(|e| format!("context menu: {e}"))
            }
            DAction::Click { at: Pointer::Key(k), button, count, mods } => {
                ensure_mta();
                let el = self.element(handle, k)?;
                self.post_click(&el, *button, *count, *mods)
            }
            DAction::Click { at: Pointer::Pixel(x, y), button, count, mods } => {
                post_mouse(hwnd(handle)?, x.round() as i32, y.round() as i32, *button, *count, *mods)
            }
            DAction::Hover { .. } => Err("hover needs the real pointer; use target isolate (child session) for this app".into()),
            DAction::Drag { from, to, button, mods, duration_ms, .. } => {
                let (h, x1, y1) = self.client_point(handle, from)?;
                let (_, x2, y2) = self.client_point(handle, to)?;
                post_drag(h, (x1, y1), (x2, y2), *button, *mods, *duration_ms)
            }
            DAction::MouseDown { at, button, mods } => {
                let (h, x, y) = self.client_point(handle, at)?;
                post_mouse_state(h, x, y, *button, *mods, true)
            }
            DAction::MouseUp { at, button, mods } => {
                let (h, x, y) = self.client_point(handle, at)?;
                post_mouse_state(h, x, y, *button, *mods, false)
            }
            DAction::Type { into: Some(k), text, .. } => self.set_text(handle, k, text),
            DAction::Type { into: None, text, .. } => self.post_chars(handle, text),
            DAction::InjectFile { .. } => {
                Err("paste_file/drop_file needs real input; use target isolate (child session) for this app".into())
            }
            DAction::Key { chord } => self.post_key(handle, chord),
            DAction::KeyDown { chord } => self.post_key_state(handle, chord, true),
            DAction::KeyUp { chord } => self.post_key_state(handle, chord, false),
            DAction::ScrollTo { key } => self.scroll_into_view(handle, key),
            DAction::Wheel { at, dx, dy, mods } => {
                if let Some(p) = at {
                    let sc = if mods.is_empty() { self.scroll_container_at(handle, Some(p)) } else { None };
                    let before = sc.as_ref().and_then(read_uia_scroll_pct);
                    let (h, x, y) = self.client_point(handle, p)?;
                    post_wheel(h, x, y, *dx, *dy, *mods)?;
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
                } else if !mods.is_empty() {
                    let h = hwnd(handle)?;
                    let (_, _, cw, ch) = win::client_rect_screen(h).ok_or("window is gone")?;
                    post_wheel(h, cw / 2, ch / 2, *dx, *dy, *mods)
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
            DAction::Click { at: Pointer::Key("e1".into()), button: Button::Left, count: 1, mods: m },
            DAction::Click { at: at(), button: Button::Right, count: 2, mods: m },
            DAction::MouseDown { at: at(), button: Button::Left, mods: m },
            DAction::Drag { from: at(), to: at(), button: Button::Left, mods: m, duration_ms: None, human: false, relative: false, path: Vec::new() },
        ] {
            assert!(presses_pointer(&a), "{a:?}");
        }
        for a in [
            DAction::MouseUp { at: at(), button: Button::Left, mods: m },
            DAction::Hover { at: at() },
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
}

//! Classic (Win32 HMENU) menus without opening them. A menu opens only in a menu loop, which
//! needs its window active: in the background UI Automation cannot expand a menu bar item. The
//! window's HMENU holds the same commands, and WM_COMMAND runs one as picking it would.

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMenu, GetMenuItemCount, GetMenuItemInfoW, HMENU, MENUITEMINFOW, MF_CHECKED, MF_DISABLED, MF_GRAYED, MFT_SEPARATOR, MIIM_FTYPE, MIIM_ID,
    MIIM_STATE, MIIM_STRING, MIIM_SUBMENU, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COMMAND, WM_INITMENUPOPUP,
};

/// One item of a classic menu.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: u32,
    pub name: String,
    pub enabled: bool,
    pub checked: bool,
    /// The submenu it opens, if any.
    pub sub: Option<isize>,
}

/// A menu text as it reads: without the mnemonic marks and the shortcut after a tab.
pub fn name_of(text: &str) -> String {
    let label = text.split('\t').next().unwrap_or("");
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '&' {
            // "&&" is a literal ampersand.
            if chars.peek() == Some(&'&') {
                out.push('&');
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// The items of a menu, separators and unnamed (owner-drawn) items left out.
pub fn items(menu: HMENU) -> Vec<Item> {
    let n = unsafe { GetMenuItemCount(Some(menu)) };
    let mut out = Vec::new();
    for pos in 0..n.max(0) as u32 {
        let mut mi = MENUITEMINFOW {
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_ID | MIIM_STATE | MIIM_FTYPE | MIIM_STRING | MIIM_SUBMENU,
            ..Default::default()
        };
        if unsafe { GetMenuItemInfoW(menu, pos, true, &mut mi) }.is_err() || mi.fType.0 & MFT_SEPARATOR.0 != 0 {
            continue;
        }
        let mut text = vec![0u16; mi.cch as usize + 1];
        mi.dwTypeData = windows::core::PWSTR(text.as_mut_ptr());
        mi.cch = text.len() as u32;
        if unsafe { GetMenuItemInfoW(menu, pos, true, &mut mi) }.is_err() {
            continue;
        }
        let name = name_of(&String::from_utf16_lossy(&text[..mi.cch as usize]));
        if name.is_empty() {
            continue;
        }
        out.push(Item {
            id: mi.wID,
            name,
            enabled: mi.fState.0 & (MF_GRAYED.0 | MF_DISABLED.0) == 0,
            checked: mi.fState.0 & MF_CHECKED.0 != 0,
            sub: (!mi.hSubMenu.is_invalid()).then_some(mi.hSubMenu.0 as isize),
        });
    }
    out
}

/// The submenu of the menu bar item named `name`, its items brought up to date as when it opens.
pub fn bar_submenu(h: HWND, name: &str) -> Option<HMENU> {
    let bar = unsafe { GetMenu(h) };
    if bar.is_invalid() {
        return None;
    }
    let pos = items(bar).into_iter().position(|i| i.name.eq_ignore_ascii_case(name))?;
    let sub = HMENU(items(bar)[pos].sub? as *mut core::ffi::c_void);
    open(h, sub, pos);
    Some(sub)
}

/// What the window hears as a menu opens: apps enable, disable and check its items then.
pub fn open(h: HWND, menu: HMENU, pos: usize) {
    let mut r = 0usize;
    unsafe { SendMessageTimeoutW(h, WM_INITMENUPOPUP, WPARAM(menu.0 as usize), LPARAM(pos as isize), SMTO_ABORTIFHUNG, 2000, Some(&mut r)) };
}

/// Run a menu command as picking it would.
pub fn run(h: HWND, id: u32) -> Result<(), String> {
    unsafe { windows::Win32::UI::WindowsAndMessaging::PostMessageW(Some(h), WM_COMMAND, WPARAM(id as usize & 0xFFFF), LPARAM(0)) }
        .map_err(|e| format!("menu command: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, CreatePopupMenu, DestroyMenu, MF_POPUP, MF_SEPARATOR, MF_STRING};
    use windows::core::w;

    #[test]
    fn a_menu_text_reads_without_marks_and_shortcuts() {
        assert_eq!(name_of("&Open...\tCtrl+O"), "Open...");
        assert_eq!(name_of("Save &As"), "Save As");
        assert_eq!(name_of("Fish && Chips"), "Fish & Chips");
    }

    #[test]
    fn a_menu_lists_its_commands_with_their_state() {
        unsafe {
            let sub = CreatePopupMenu().unwrap();
            AppendMenuW(sub, MF_STRING, 301, w!("&Recent")).unwrap();
            let m = CreatePopupMenu().unwrap();
            AppendMenuW(m, MF_STRING, 101, w!("&New\tCtrl+N")).unwrap();
            AppendMenuW(m, MF_SEPARATOR, 0, None).unwrap();
            AppendMenuW(m, MF_STRING | MF_GRAYED, 102, w!("Close")).unwrap();
            AppendMenuW(m, MF_STRING | MF_CHECKED, 103, w!("Word wrap")).unwrap();
            AppendMenuW(m, MF_POPUP, sub.0 as usize, w!("Open recent")).unwrap();
            let got = items(m);
            let names: Vec<&str> = got.iter().map(|i| i.name.as_str()).collect();
            assert_eq!(names, ["New", "Close", "Word wrap", "Open recent"]);
            assert_eq!((got[0].id, got[0].enabled), (101, true));
            assert!(!got[1].enabled, "grayed");
            assert!(got[2].checked);
            assert_eq!(got[3].sub, Some(sub.0 as isize));
            assert_eq!(items(HMENU(got[3].sub.unwrap() as *mut core::ffi::c_void))[0].name, "Recent");
            let _ = DestroyMenu(m);
        }
    }
}

//! Test fixture: an app that only reacts to real input, like many games and custom UIs. Hotkeys
//! read the keyboard state (posted messages do not change it), typing counts only while the window
//! is in front, a click counts only if the real cursor is on the button, and Ctrl+C puts the typed
//! text on the clipboard. Custom-drawn: pixels only.
#![cfg(windows)]
#![windows_subsystem = "windows"]

use std::sync::Mutex;

use windows::Win32::Foundation::{COLORREF, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

const BUTTON: RECT = RECT { left: 40, top: 150, right: 240, bottom: 194 };

struct St {
    hotkey: String,
    typed: String,
    click: String,
}

static ST: Mutex<St> = Mutex::new(St { hotkey: String::new(), typed: String::new(), click: String::new() });

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn copy_to_clipboard(hwnd: HWND, s: &str) {
    let data: Vec<u16> = s.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2) {
            let p = GlobalLock(mem) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
                let _ = GlobalUnlock(mem);
                let _ = SetClipboardData(13 /* CF_UNICODETEXT */, Some(HANDLE(mem.0)));
            }
            let _: HGLOBAL = mem;
        }
        let _ = CloseClipboard();
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let bg = CreateSolidBrush(COLORREF(0x00F0F0F0));
                FillRect(dc, &rc, bg);
                let _ = DeleteObject(bg.into());
                let font = CreateFontW(-22, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
                let old = SelectObject(dc, font.into());
                SetBkMode(dc, TRANSPARENT);
                let st = ST.lock().unwrap();
                for (i, line) in [st.hotkey.clone(), format!("Typed: {}", st.typed), st.click.clone()].iter().enumerate() {
                    let mut t = wide(line);
                    let mut r = RECT { left: 40, top: 20 + i as i32 * 40, right: 600, bottom: 56 + i as i32 * 40 };
                    if i == 2 {
                        r.top = 210;
                        r.bottom = 246;
                    }
                    SetTextColor(dc, COLORREF(0x00202020));
                    DrawTextW(dc, &mut t, &mut r, DT_LEFT | DT_SINGLELINE);
                }
                let br = CreateSolidBrush(COLORREF(0x00508040));
                FillRect(dc, &BUTTON, br);
                let _ = DeleteObject(br.into());
                SetTextColor(dc, COLORREF(0x00FFFFFF));
                let mut t = wide("Real click");
                let mut r = BUTTON;
                DrawTextW(dc, &mut t, &mut r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                SelectObject(dc, old);
                let _ = DeleteObject(font.into());
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                if ctrl && wp.0 == 'S' as usize {
                    ST.lock().unwrap().hotkey = "Hotkey: Ctrl+S".into();
                }
                if ctrl && wp.0 == 'C' as usize {
                    let typed = ST.lock().unwrap().typed.clone();
                    copy_to_clipboard(hwnd, &typed);
                    ST.lock().unwrap().hotkey = "Hotkey: Ctrl+C".into();
                }
                let _ = InvalidateRect(Some(hwnd), None, true);
                LRESULT(0)
            }
            WM_CHAR => {
                let c = char::from_u32(wp.0 as u32).unwrap_or('?');
                if GetForegroundWindow() == hwnd && !c.is_control() {
                    ST.lock().unwrap().typed.push(c);
                    let _ = InvalidateRect(Some(hwnd), None, true);
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let mut p = POINT::default();
                let _ = GetCursorPos(&mut p);
                let _ = ScreenToClient(hwnd, &mut p);
                let real = p.x >= BUTTON.left && p.x < BUTTON.right && p.y >= BUTTON.top && p.y < BUTTON.bottom;
                ST.lock().unwrap().click = if real { "Click: real".into() } else { "Click: not real".into() };
                let _ = InvalidateRect(Some(hwnd), None, true);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn main() {
    {
        let mut st = ST.lock().unwrap();
        st.hotkey = "Hotkey: none".into();
        st.click = "Click: none".into();
    }
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: w!("FxFgOnly"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("FxFgOnly"),
            w!("FX FgOnly Test"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            640,
            320,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .unwrap_or_default();
        let _ = ShowWindow(hwnd, SW_SHOWDEFAULT);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

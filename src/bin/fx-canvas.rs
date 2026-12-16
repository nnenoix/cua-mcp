//! Test fixture: a custom-drawn window (GDI) with no child controls and no accessibility, so only
//! pixels show what is on it. Clicks are handled by coordinates.
#![cfg(windows)]
#![windows_subsystem = "windows"]

use std::sync::Mutex;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

const BUTTONS: [(&str, i32, i32, i32, i32); 3] = [("Save", 40, 80, 140, 44), ("Open", 220, 80, 140, 44), ("Quit", 400, 80, 140, 44)];
static STATUS: Mutex<String> = Mutex::new(String::new());

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let bg = CreateSolidBrush(COLORREF(0x00F4F4F4));
                FillRect(dc, &rc, bg);
                let _ = DeleteObject(bg.into());
                let font = CreateFontW(-22, 0, 0, 0, 500, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
                let old = SelectObject(dc, font.into());
                SetBkMode(dc, TRANSPARENT);
                let mut t = wide("Canvas Test");
                let mut r = RECT { left: 40, top: 20, right: 560, bottom: 60 };
                DrawTextW(dc, &mut t, &mut r, DT_LEFT | DT_SINGLELINE);
                for (label, x, y, w, h) in BUTTONS {
                    let br = CreateSolidBrush(COLORREF(0x00D8A060));
                    let r = RECT { left: x, top: y, right: x + w, bottom: y + h };
                    FillRect(dc, &r, br);
                    let _ = DeleteObject(br.into());
                    SetTextColor(dc, COLORREF(0x00FFFFFF));
                    let mut t = wide(label);
                    let mut rr = r;
                    DrawTextW(dc, &mut t, &mut rr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
                SetTextColor(dc, COLORREF(0x00202020));
                let status = STATUS.lock().unwrap().clone();
                let mut t = wide(&status);
                let mut r = RECT { left: 40, top: 200, right: 560, bottom: 240 };
                DrawTextW(dc, &mut t, &mut r, DT_LEFT | DT_SINGLELINE);
                SelectObject(dc, old);
                let _ = DeleteObject(font.into());
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let x = (lp.0 & 0xFFFF) as i16 as i32;
                let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
                for (label, bx, by, w, h) in BUTTONS {
                    if x >= bx && x < bx + w && y >= by && y < by + h {
                        *STATUS.lock().unwrap() = format!("Clicked: {label}");
                        let _ = InvalidateRect(Some(hwnd), None, true);
                    }
                }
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
    *STATUS.lock().unwrap() = "Clicked: none".into();
    unsafe {
        // `--unaware`: let Windows bitmap-scale the window on scaled monitors, like old apps.
        if !std::env::args().any(|a| a == "--unaware") {
            let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: w!("FxCanvas"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("FxCanvas"),
            w!("FX Canvas Test"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            620,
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

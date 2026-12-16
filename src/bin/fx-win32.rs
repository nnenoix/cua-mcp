//! Test fixture: a classic Win32 form (standard controls, reachable through UIA's Win32 proxies).
#![cfg(windows)]
#![windows_subsystem = "windows"]

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_BTNFACE, GetStockObject, HBRUSH, DEFAULT_GUI_FONT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const ID_ADD: i32 = 101;
const ID_NAME: i32 = 102;
const ID_AGREE: i32 = 103;
const ID_CITY: i32 = 104;
const ID_SUBMIT: i32 = 105;
const ID_RESULT: i32 = 106;
const ID_COUNT: i32 = 100;

static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

unsafe fn child(parent: HWND, class: PCWSTR, text: &str, style: u32, (x, y, w, h): (i32, i32, i32, i32), id: i32) -> HWND {
    let t = wide(text);
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(t.as_ptr()),
            WINDOW_STYLE(style) | WS_CHILD | WS_VISIBLE,
            x,
            y,
            w,
            h,
            Some(parent),
            Some(HMENU(id as isize as *mut core::ffi::c_void)),
            None,
            None,
        )
    }
    .unwrap_or_default();
    unsafe {
        SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize)), Some(LPARAM(1)));
    }
    hwnd
}

fn get_text(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn set_text(h: HWND, s: &str) {
    let t = wide(s);
    unsafe {
        let _ = SetWindowTextW(h, PCWSTR(t.as_ptr()));
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CREATE => {
                let bs = (BS_PUSHBUTTON as u32) | WS_TABSTOP.0;
                child(hwnd, w!("STATIC"), "Count: 0", 0, (20, 20, 200, 20), ID_COUNT);
                child(hwnd, w!("BUTTON"), "Add", bs, (240, 16, 80, 26), ID_ADD);
                child(hwnd, w!("STATIC"), "Name:", 0, (20, 60, 60, 20), 200);
                child(hwnd, w!("EDIT"), "", WS_BORDER.0 | WS_TABSTOP.0 | (ES_AUTOHSCROLL as u32), (90, 58, 230, 22), ID_NAME);
                child(hwnd, w!("BUTTON"), "Agree to terms", (BS_AUTOCHECKBOX as u32) | WS_TABSTOP.0, (20, 95, 200, 22), ID_AGREE);
                child(hwnd, w!("STATIC"), "City:", 0, (20, 132, 60, 20), 201);
                let combo = child(hwnd, w!("COMBOBOX"), "", (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0 | WS_VSCROLL.0, (90, 128, 230, 200), ID_CITY);
                for c in ["Berlin", "Paris", "Madrid"] {
                    let t = wide(c);
                    SendMessageW(combo, CB_ADDSTRING, Some(WPARAM(0)), Some(LPARAM(t.as_ptr() as isize)));
                }
                child(hwnd, w!("BUTTON"), "Submit", bs, (20, 170, 100, 28), ID_SUBMIT);
                child(hwnd, w!("STATIC"), "Not submitted", 0, (20, 215, 320, 20), ID_RESULT);
                LRESULT(0)
            }
            WM_COMMAND => {
                let id = (wp.0 & 0xFFFF) as i32;
                let code = ((wp.0 >> 16) & 0xFFFF) as u32;
                if id == ID_ADD && code == BN_CLICKED {
                    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    set_text(GetDlgItem(Some(hwnd), ID_COUNT).unwrap_or_default(), &format!("Count: {n}"));
                }
                if id == ID_SUBMIT && code == BN_CLICKED {
                    let name = get_text(GetDlgItem(Some(hwnd), ID_NAME).unwrap_or_default());
                    let combo = GetDlgItem(Some(hwnd), ID_CITY).unwrap_or_default();
                    let sel = SendMessageW(combo, CB_GETCURSEL, None, None).0;
                    let city = if sel >= 0 {
                        let mut buf = [0u16; 64];
                        let n = SendMessageW(combo, CB_GETLBTEXT, Some(WPARAM(sel as usize)), Some(LPARAM(buf.as_mut_ptr() as isize))).0;
                        String::from_utf16_lossy(&buf[..n.max(0) as usize])
                    } else {
                        "-".into()
                    };
                    let agree = SendMessageW(GetDlgItem(Some(hwnd), ID_AGREE).unwrap_or_default(), BM_GETCHECK, None, None).0 == 1;
                    set_text(GetDlgItem(Some(hwnd), ID_RESULT).unwrap_or_default(), &format!("Submitted: {name}, {city}, agree={agree}"));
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
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: w!("FxWin32"),
            hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as isize as *mut core::ffi::c_void),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let title = std::env::args().nth(1).unwrap_or_else(|| "FX Win32 Test".into());
        let t = wide(&title);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("FxWin32"),
            PCWSTR(t.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            380,
            300,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .unwrap_or_default();
        let _ = ShowWindow(hwnd, SW_SHOWDEFAULT);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

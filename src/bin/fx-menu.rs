//! Test fixture: a classic Win32 window with a menu bar. Its menu opens as a window of its own
//! (class #32768); the command picked shows in a label.
#![cfg(windows)]
#![windows_subsystem = "windows"]

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

const ID_NEW: usize = 101;
const ID_OPEN: usize = 102;
const ID_EXIT: usize = 103;
const ID_LABEL: i32 = 200;

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let picked = match wp.0 & 0xFFFF {
                    ID_NEW => Some(w!("Picked: New")),
                    ID_OPEN => Some(w!("Picked: Open")),
                    ID_EXIT => {
                        let _ = DestroyWindow(hwnd);
                        None
                    }
                    _ => None,
                };
                if let (Some(text), Ok(label)) = (picked, GetDlgItem(Some(hwnd), ID_LABEL)) {
                    let _ = SetWindowTextW(label, text);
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
            lpszClassName: w!("FxMenu"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH((windows::Win32::Graphics::Gdi::COLOR_BTNFACE.0 + 1) as isize as *mut core::ffi::c_void),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let file = CreatePopupMenu().unwrap_or_default();
        let _ = AppendMenuW(file, MF_STRING, ID_NEW, w!("New"));
        let _ = AppendMenuW(file, MF_STRING, ID_OPEN, w!("Open"));
        let _ = AppendMenuW(file, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(file, MF_STRING, ID_EXIT, w!("Exit"));
        let bar = CreateMenu().unwrap_or_default();
        let _ = AppendMenuW(bar, MF_POPUP, file.0 as usize, w!("File"));
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("FxMenu"),
            w!("FX Menu Test"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            420,
            220,
            None,
            Some(bar),
            Some(inst.into()),
            None,
        )
        .unwrap_or_default();
        let _ = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("Picked: none"),
            WS_CHILD | WS_VISIBLE,
            20,
            20,
            300,
            24,
            Some(hwnd),
            Some(HMENU(ID_LABEL as isize as *mut core::ffi::c_void)),
            Some(inst.into()),
            None,
        );
        let _ = ShowWindow(hwnd, SW_SHOWDEFAULT);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

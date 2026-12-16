//! Test fixture: an OpenGL window (WGL, legacy immediate mode) with no child controls and no
//! accessibility; its text is drawn with font display lists, so only pixels show what is on it.
//! Clicks are handled by coordinates, in physical pixels (per-monitor DPI aware).
#![cfg(windows)]
#![windows_subsystem = "windows"]

use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

const BUTTONS: [(&str, i32, i32, i32, i32); 3] = [("Start", 40, 80, 140, 44), ("Options", 220, 80, 140, 44), ("Quit", 400, 80, 140, 44)];
static STATUS: Mutex<String> = Mutex::new(String::new());
/// First display list of the font's glyphs 32..127.
static FONT_BASE: Mutex<u32> = Mutex::new(0);

/// PIXELFORMATDESCRIPTOR.
#[repr(C)]
#[derive(Default)]
struct PixelFormat {
    size: u16,
    version: u16,
    flags: u32,
    pixel_type: u8,
    color_bits: u8,
    /// Red, green, blue and alpha bits and shifts, then the accumulation buffer's five counts.
    rest: [u8; 13],
    depth_bits: u8,
    stencil_bits: u8,
    aux_buffers: u8,
    layer_type: u8,
    reserved: u8,
    layer_mask: u32,
    visible_mask: u32,
    damage_mask: u32,
}

const _: () = assert!(std::mem::size_of::<PixelFormat>() == 40, "PIXELFORMATDESCRIPTOR is 40 bytes");

const PFD_DOUBLEBUFFER: u32 = 0x1;
const PFD_DRAW_TO_WINDOW: u32 = 0x4;
const PFD_SUPPORT_OPENGL: u32 = 0x20;
const PFD_SUPPORT_COMPOSITION: u32 = 0x8000;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_PROJECTION: u32 = 0x1701;
const GL_MODELVIEW: u32 = 0x1700;
const GL_QUADS: u32 = 0x0007;
const GL_UNSIGNED_BYTE: u32 = 0x1401;

#[link(name = "gdi32")]
unsafe extern "system" {
    fn ChoosePixelFormat(dc: HDC, pfd: *const PixelFormat) -> i32;
    fn SetPixelFormat(dc: HDC, format: i32, pfd: *const PixelFormat) -> i32;
    fn SwapBuffers(dc: HDC) -> i32;
}

#[link(name = "opengl32")]
unsafe extern "system" {
    fn wglCreateContext(dc: HDC) -> isize;
    fn wglMakeCurrent(dc: HDC, rc: isize) -> i32;
    fn wglUseFontBitmapsW(dc: HDC, first: u32, count: u32, base: u32) -> i32;
    fn glGenLists(range: i32) -> u32;
    fn glViewport(x: i32, y: i32, w: i32, h: i32);
    fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    fn glClear(mask: u32);
    fn glMatrixMode(mode: u32);
    fn glLoadIdentity();
    fn glOrtho(l: f64, r: f64, b: f64, t: f64, n: f64, f: f64);
    fn glColor3f(r: f32, g: f32, b: f32);
    fn glBegin(mode: u32);
    fn glEnd();
    fn glVertex2f(x: f32, y: f32);
    fn glRasterPos2f(x: f32, y: f32);
    fn glListBase(base: u32);
    fn glCallLists(n: i32, kind: u32, lists: *const u8);
    fn glFinish();
    fn glGetError() -> u32;
    fn glReadPixels(x: i32, y: i32, w: i32, h: i32, format: u32, kind: u32, data: *mut u8);
}

/// With FX_GL_LOG set, one line per setup step and frame to that file.
fn log(line: &str) {
    // `--log <path>` for runs that cannot set the environment (the child session's agent starts it).
    let arg = std::env::args().skip_while(|a| a != "--log").nth(1).map(std::ffi::OsString::from);
    if let Some(p) = std::env::var_os("FX_GL_LOG").or(arg) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Text with its left end at x and its baseline at y.
unsafe fn text(s: &str, x: f32, y: f32) {
    let base = *FONT_BASE.lock().unwrap();
    let bytes: Vec<u8> = s.bytes().filter(|b| (32..128).contains(b)).collect();
    unsafe {
        glRasterPos2f(x, y);
        // GL adds each character code to the list base modulo 2^32: list base + 'A' is the glyph of 'A'.
        glListBase(base.wrapping_sub(32));
        glCallLists(bytes.len() as i32, GL_UNSIGNED_BYTE, bytes.as_ptr());
    }
}

unsafe fn text_width(dc: HDC, s: &str) -> f32 {
    let w: Vec<u16> = s.encode_utf16().collect();
    let mut size = SIZE::default();
    unsafe {
        let _ = GetTextExtentPoint32W(dc, &w, &mut size);
    }
    size.cx as f32
}

unsafe fn rect(x: f32, y: f32, w: f32, h: f32) {
    unsafe {
        glBegin(GL_QUADS);
        glVertex2f(x, y);
        glVertex2f(x + w, y);
        glVertex2f(x + w, y + h);
        glVertex2f(x, y + h);
        glEnd();
    }
}

unsafe fn setup(hwnd: HWND) {
    unsafe {
        let dc = GetDC(Some(hwnd));
        let pfd = PixelFormat {
            size: std::mem::size_of::<PixelFormat>() as u16,
            version: 1,
            flags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER | PFD_SUPPORT_COMPOSITION,
            color_bits: 32,
            depth_bits: 24,
            ..Default::default()
        };
        let format = ChoosePixelFormat(dc, &pfd);
        let set = SetPixelFormat(dc, format, &pfd);
        let rc = wglCreateContext(dc);
        let current = wglMakeCurrent(dc, rc);
        let font = CreateFontW(-22, 0, 0, 0, 500, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, 0, w!("Segoe UI"));
        SelectObject(dc, font.into());
        let base = glGenLists(96);
        let glyphs = wglUseFontBitmapsW(dc, 32, 96, base);
        *FONT_BASE.lock().unwrap() = base;
        log(&format!("setup: format {format}, set {set}, context {rc:#x}, current {current}, lists {base}, glyphs {glyphs}"));
    }
}

unsafe fn paint(hwnd: HWND) {
    unsafe {
        let dc = GetDC(Some(hwnd));
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right as f32, rc.bottom as f32);
        glViewport(0, 0, rc.right, rc.bottom);
        glMatrixMode(GL_PROJECTION);
        glLoadIdentity();
        glOrtho(0.0, w as f64, h as f64, 0.0, -1.0, 1.0);
        glMatrixMode(GL_MODELVIEW);
        glLoadIdentity();
        glClearColor(0.95, 0.95, 0.95, 1.0);
        glClear(GL_COLOR_BUFFER_BIT);
        glColor3f(0.12, 0.12, 0.12);
        text("GL Test", 40.0, 50.0);
        for (label, x, y, bw, bh) in BUTTONS {
            let (x, y, bw, bh) = (x as f32, y as f32, bw as f32, bh as f32);
            glColor3f(0.20, 0.45, 0.80);
            rect(x, y, bw, bh);
            glColor3f(1.0, 1.0, 1.0);
            text(label, x + (bw - text_width(dc, label)) / 2.0, y + bh / 2.0 + 8.0);
        }
        glColor3f(0.12, 0.12, 0.12);
        let status = STATUS.lock().unwrap().clone();
        text(&status, 40.0, 230.0);
        glFinish();
        // The back buffer's pixel inside "Start" (blue when drawing works), before the swap.
        let mut px = [0u8; 4];
        glReadPixels(60, rc.bottom - 100, 1, 1, 0x1908, GL_UNSIGNED_BYTE, px.as_mut_ptr());
        let err = glGetError();
        let swapped = SwapBuffers(dc);
        log(&format!("paint {}x{}: back buffer {px:?}, gl error {err:#x}, swapped {swapped}", rc.right, rc.bottom));
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CREATE => {
                setup(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut ps);
                paint(hwnd);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let x = (lp.0 & 0xFFFF) as i16 as i32;
                let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
                for (label, bx, by, w, h) in BUTTONS {
                    if x >= bx && x < bx + w && y >= by && y < by + h {
                        *STATUS.lock().unwrap() = format!("Clicked: {label}");
                        let _ = InvalidateRect(Some(hwnd), None, false);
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
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            style: CS_OWNDC | CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: w!("FxGl"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("FxGl"),
            w!("FX GL Test"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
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

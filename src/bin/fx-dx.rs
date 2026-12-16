//! Test fixture: a window drawn with Direct2D on a flip-model DXGI swap chain, like games and
//! GPU-rendered apps: no child windows, no accessibility, no GDI content. Per-monitor DPI aware;
//! the layout is in DIPs and scales with the monitor.
#![cfg(windows)]
#![windows_subsystem = "windows"]

use std::cell::RefCell;

use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, w};

const BUTTONS: [(&str, f32, f32, f32, f32); 3] =
    [("Play", 40.0, 80.0, 140.0, 44.0), ("Settings", 220.0, 80.0, 140.0, 44.0), ("Exit", 400.0, 80.0, 140.0, 44.0)];

struct Gfx {
    swap: IDXGISwapChain1,
    dc: ID2D1DeviceContext,
    text: IDWriteTextFormat,
    status: String,
}

thread_local! {
    static GFX: RefCell<Option<Gfx>> = const { RefCell::new(None) };
}

fn color(r: f32, g: f32, b: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a: 1.0 }
}

fn init(hwnd: HWND) -> windows::core::Result<Gfx> {
    unsafe {
        let mut device = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
        let device: ID3D11Device = device.unwrap();
        let dxgi: IDXGIDevice = device.cast()?;
        let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let swap = factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)?;
        let d2f: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let dc = d2f.CreateDevice(&dxgi)?.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let text = dw.CreateTextFormat(
            w!("Segoe UI"),
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            22.0,
            w!("en-us"),
        )?;
        Ok(Gfx { swap, dc, text, status: "Pressed: none".into() })
    }
}

fn text(g: &Gfx, s: &str, r: D2D_RECT_F, brush: &ID2D1SolidColorBrush, center: bool) -> windows::core::Result<()> {
    let s: Vec<u16> = s.encode_utf16().collect();
    unsafe {
        g.text.SetTextAlignment(if center { DWRITE_TEXT_ALIGNMENT_CENTER } else { DWRITE_TEXT_ALIGNMENT_LEADING })?;
        g.text.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        g.dc.DrawText(&s, &g.text, &r, brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    }
    Ok(())
}

fn render(hwnd: HWND, g: &Gfx) -> windows::core::Result<()> {
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96) as f32;
        let surface: IDXGISurface = g.swap.GetBuffer(0)?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
            dpiX: dpi,
            dpiY: dpi,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        let target = g.dc.CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
        g.dc.SetTarget(&target);
        g.dc.SetDpi(dpi, dpi);
        g.dc.BeginDraw();
        g.dc.Clear(Some(&color(0.93, 0.94, 0.96)));
        let btn = g.dc.CreateSolidColorBrush(&color(0.15, 0.45, 0.55), None)?;
        let white = g.dc.CreateSolidColorBrush(&color(1.0, 1.0, 1.0), None)?;
        let ink = g.dc.CreateSolidColorBrush(&color(0.1, 0.1, 0.12), None)?;
        text(g, "DX Test", D2D_RECT_F { left: 40.0, top: 20.0, right: 560.0, bottom: 60.0 }, &ink, false)?;
        for (label, x, y, w, h) in BUTTONS {
            let r = D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h };
            g.dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: 8.0, radiusY: 8.0 }, &btn);
            text(g, label, r, &white, true)?;
        }
        text(g, &g.status, D2D_RECT_F { left: 40.0, top: 200.0, right: 560.0, bottom: 240.0 }, &ink, false)?;
        g.dc.EndDraw(None, None)?;
        g.dc.SetTarget(None);
        g.swap.Present(1, DXGI_PRESENT(0)).ok()
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                GFX.with(|g| {
                    if let Some(g) = g.borrow().as_ref() {
                        let _ = render(hwnd, g);
                    }
                });
                let _ = ValidateRect(Some(hwnd), None);
                LRESULT(0)
            }
            WM_SIZE => {
                GFX.with(|g| {
                    if let Some(g) = g.borrow().as_ref() {
                        let _ = g.swap.ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0));
                        let _ = render(hwnd, g);
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let k = 96.0 / GetDpiForWindow(hwnd).max(96) as f32;
                let x = (lp.0 & 0xFFFF) as i16 as f32 * k;
                let y = ((lp.0 >> 16) & 0xFFFF) as i16 as f32 * k;
                GFX.with(|g| {
                    if let Some(g) = g.borrow_mut().as_mut() {
                        for (label, bx, by, w, h) in BUTTONS {
                            if x >= bx && x < bx + w && y >= by && y < by + h {
                                g.status = format!("Pressed: {label}");
                            }
                        }
                    }
                    if let Some(g) = g.borrow().as_ref() {
                        let _ = render(hwnd, g);
                    }
                });
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const windows::Win32::Foundation::RECT);
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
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
            lpszClassName: w!("FxDx"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("FxDx"),
            w!("FX DX Test"),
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
        // The layout is in DIPs: a window made at 620 x 320 pixels grows with its monitor's scale.
        let k = GetDpiForWindow(hwnd).max(96) as i32;
        let _ = SetWindowPos(hwnd, None, 0, 0, 620 * k / 96, 320 * k / 96, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        match init(hwnd) {
            Ok(g) => GFX.with(|c| *c.borrow_mut() = Some(g)),
            Err(e) => {
                let m: Vec<u16> = format!("DX init failed: {e}").encode_utf16().chain(Some(0)).collect();
                let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(hwnd, windows::core::PCWSTR(m.as_ptr()));
            }
        }
        let _ = ShowWindow(hwnd, SW_SHOWDEFAULT);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

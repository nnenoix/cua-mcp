//! Per-window capture of the client area: physical pixels, BGRA. Works for windows parked
//! off-screen or behind others, not for minimized ones.
//!
//! PrintWindow with PW_RENDERFULLCONTENT is the main path: it draws GDI child controls (which never
//! paint while their window is off-screen) as well as DirectX flip-model content, in a few ms and
//! without a GPU device in this process. Windows.Graphics.Capture is the fallback when that frame
//! is blank. It runs in a helper process (`cua-mcp wgc-capture <hwnd>`): every capture leaves GPU
//! memory behind in the process that made it, and the helper's exit gives all of it back.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::time::{Duration, Instant};

use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::Interface;

use crate::engine::Frame;
use crate::win;

struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
}

/// How long a WGC helper may take for one frame (it waits 1.5 s for the window's frame itself).
const WGC_HELPER_MAX: Duration = Duration::from_secs(5);

fn new_gpu() -> Result<Gpu, String> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| format!("D3D11: {e}"))?;
    }
    let device: ID3D11Device = device.ok_or("no D3D device")?;
    let context = context.ok_or("no D3D context")?;
    let dxgi: IDXGIDevice = device.cast().map_err(|e| e.to_string())?;
    let insp = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }.map_err(|e| e.to_string())?;
    let winrt: IDirect3DDevice = insp.cast().map_err(|e| e.to_string())?;
    Ok(Gpu { device, context, winrt })
}

/// A frame as the WGC helper writes it to its stdout: width and height (u32, little-endian),
/// then the BGRA pixels.
pub fn encode_frame(f: &Frame) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + f.bgra.len());
    b.extend_from_slice(&f.width.to_le_bytes());
    b.extend_from_slice(&f.height.to_le_bytes());
    b.extend_from_slice(&f.bgra);
    b
}

fn decode_frame(b: &[u8]) -> Result<Frame, String> {
    let word = |i: usize| b.get(i..i + 4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
    let (Some(width), Some(height)) = (word(0), word(4)) else { return Err("wgc helper: no frame header".into()) };
    let bgra = b[8..].to_vec();
    if bgra.len() != width as usize * height as usize * 4 {
        return Err(format!("wgc helper: {} bytes for a {width}x{height} frame", bgra.len()));
    }
    Ok(Frame { width, height, bgra })
}

/// The WGC fallback, in a helper process that exits after the one frame.
fn wgc(h: HWND) -> Result<Frame, String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("cua-mcp.exe");
    let mut child = std::process::Command::new(&exe)
        .args(["wgc-capture", &(h.0 as isize).to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("wgc helper {}: {e}", exe.display()))?;
    let mut out = child.stdout.take().ok_or("wgc helper: no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + WGC_HELPER_MAX;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("wgc helper: no frame in {} s", WGC_HELPER_MAX.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let bytes = reader.join().unwrap_or_default();
    if !status.success() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        return Err(if err.trim().is_empty() { format!("wgc helper exited with {status}") } else { err.trim().to_string() });
    }
    decode_frame(&bytes)
}

/// Set by the child session's agent: that session's screen is seen by no one.
static SCREEN_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Let blank windows be read off this session's screen; only the child session's agent calls it.
pub fn allow_screen() {
    SCREEN_OK.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// A process this young may not have shown its first frame yet (OpenGL and Direct3D present
/// after the window appears); how long a blank-looking capture of it is retried.
const YOUNG: Duration = Duration::from_secs(5);
const FIRST_FRAME_WAIT: Duration = Duration::from_millis(1500);

/// Client area of a window, in physical pixels, BGRA.
pub fn capture_window(h: HWND) -> Result<Frame, String> {
    let mut f = capture_seen(h)?;
    let young = win::process_started(win::content_pid(h)).is_some_and(|t| win::now_filetime().saturating_sub(t) < YOUNG.as_nanos() as u64 / 100);
    if young && nearly_blank(&f) {
        let deadline = Instant::now() + FIRST_FRAME_WAIT;
        while nearly_blank(&f) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            f = capture_seen(h)?;
        }
    }
    Ok(f)
}

/// Nearly every sampled pixel has the color of the center one: a window before its first frame
/// (white, but for the rounded corners DWM draws).
fn nearly_blank(f: &Frame) -> bool {
    let n = f.bgra.len() / 4;
    if n == 0 {
        return true;
    }
    let c = ((f.height as usize / 2) * f.width as usize + f.width as usize / 2) * 4;
    let center = &f.bgra[c..c + 3];
    let step = (n / 4096).max(1);
    let (mut same, mut all) = (0usize, 0usize);
    for p in f.bgra.chunks_exact(4).step_by(step) {
        all += 1;
        same += usize::from(p[..3].iter().zip(center).all(|(a, b)| a.abs_diff(*b) <= 2));
    }
    same * 100 >= all * 99
}

/// The window's own pixels, or in the child session what its screen shows.
fn capture_seen(h: HWND) -> Result<Frame, String> {
    let f = capture_own(h)?;
    // Legacy OpenGL draws past WM_PRINT and DWM's copy of the window, yet onto the screen.
    if uniform(&f)
        && SCREEN_OK.load(std::sync::atomic::Ordering::SeqCst)
        && let Ok(s) = screen(h)
        && !uniform(&s)
    {
        return Ok(s);
    }
    Ok(f)
}

/// What the screen shows in the window's client area, with the window brought in front first.
fn screen(h: HWND) -> Result<Frame, String> {
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
        ReleaseDC, SRCCOPY, SelectObject,
    };
    crate::desktop::input::bring_to_front(h)?;
    let _ = unsafe { windows::Win32::Graphics::Dwm::DwmFlush() };
    let (x, y, w, ht) = win::client_rect_screen(h).ok_or("window is gone")?;
    if w <= 0 || ht <= 0 {
        return Err("the window has no client area".into());
    }
    unsafe {
        let scr = GetDC(None);
        let mem = CreateCompatibleDC(Some(scr));
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -ht,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let made = CreateDIBSection(Some(mem), &bi, DIB_RGB_COLORS, &mut bits, None, 0);
        let out = made.as_ref().ok().map(|bmp| {
            let old = SelectObject(mem, (*bmp).into());
            let ok = BitBlt(mem, 0, 0, w, ht, Some(scr), x, y, SRCCOPY | CAPTUREBLT).is_ok();
            let px = std::slice::from_raw_parts(bits as *const u8, (w * ht * 4) as usize).to_vec();
            SelectObject(mem, old);
            ok.then_some(px)
        });
        if let Ok(bmp) = made {
            let _ = DeleteObject(bmp.into());
        }
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, scr);
        let bgra = out.flatten().ok_or("screen capture failed")?;
        Ok(opaque(Frame { width: w as u32, height: ht as u32, bgra }))
    }
}

fn capture_own(h: HWND) -> Result<Frame, String> {
    if win::is_minimized(h) {
        return Err("the window is minimized; restore it (parked windows are never minimized)".into());
    }
    if unsafe { windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow(h) }.as_bool() {
        return Err("the window is not responding".into());
    }
    match std::env::var("CUA_CAPTURE").as_deref() {
        Ok("wgc") => return wgc(h),
        Ok("print") => return print(h, Source::Dwm).map(opaque),
        Ok("gdi") => return print(h, Source::Gdi).map(opaque),
        _ => {}
    }
    // GDI first: the app paints its current state into our bitmap, children included.
    let gdi = print(h, Source::Gdi);
    let holes = gdi.as_ref().map_or(usize::MAX, unpainted);
    if let Ok(g) = &gdi
        && holes == 0 && !uniform(g) {
            return Ok(opaque(g.clone()));
        }
    // Some area GDI could not draw (Direct3D, DirectComposition): take it from DWM's copy.
    let fill = match print(h, Source::Dwm) {
        Ok(f) if !uniform(&f) => Ok(f),
        dwm => match wgc(h) {
            Ok(f) if !uniform(&f) => Ok(f),
            Ok(f) => dwm.or(Ok(f)),
            Err(e) => dwm.map_err(|de| format!("{de}; {e}")),
        },
    };
    match (gdi, fill) {
        // Nothing (or one flat color) from GDI: a Direct3D or composed window.
        (Ok(g), Ok(f)) if uniform(&g) => Ok(opaque(if uniform(&f) { g } else { f })),
        (Ok(g), Ok(f)) if holes > 0 && same_size(&g, &f) => Ok(merge(g, &f)),
        (Ok(g), _) => Ok(opaque(g)),
        (Err(_), Ok(f)) => Ok(opaque(f)),
        (Err(e), Err(fe)) => Err(format!("{e}; {fe}")),
    }
}

/// BGR value pre-filled before a GDI capture; pixels that still hold it were not painted.
const UNPAINTED: [u8; 3] = [0x03, 0xFE, 0x01];

fn is_unpainted(px: &[u8]) -> bool {
    px[..3] == UNPAINTED
}

fn unpainted(f: &Frame) -> usize {
    f.bgra.chunks_exact(4).filter(|p| is_unpainted(p)).count()
}

fn same_size(a: &Frame, b: &Frame) -> bool {
    a.width == b.width && a.height == b.height
}

/// GDI frame with its unpainted pixels taken from a full (composed) frame of the same window.
fn merge(mut gdi: Frame, full: &Frame) -> Frame {
    for (g, f) in gdi.bgra.chunks_exact_mut(4).zip(full.bgra.chunks_exact(4)) {
        if is_unpainted(g) {
            g[..3].copy_from_slice(&f[..3]);
        }
    }
    opaque(gdi)
}

fn opaque(mut f: Frame) -> Frame {
    for px in f.bgra.chunks_exact_mut(4) {
        if is_unpainted(px) {
            px[..3].fill(0);
        }
        px[3] = 255;
    }
    f
}

/// True when sampled pixels are all the same color: what a failed capture looks like.
fn uniform(f: &Frame) -> bool {
    let n = f.bgra.len() / 4;
    if n == 0 {
        return true;
    }
    let first = &f.bgra[0..3];
    f.bgra.chunks_exact(4).step_by((n / 4096).max(1)).all(|p| p[..3].iter().zip(first).all(|(a, b)| a.abs_diff(*b) <= 2))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    /// WM_PRINT: the app paints its current state now; Direct3D and DirectComposition areas stay
    /// unpainted (pre-filled with UNPAINTED).
    Gdi,
    /// PW_RENDERFULLCONTENT: DWM's copy of the window, Direct3D included, as of the last
    /// composition (it lags behind fresh GDI paints and may miss children of a new window).
    Dwm,
}

/// The window paints itself into memory, children included. Alpha is left as captured.
fn print(h: HWND, src: Source) -> Result<Frame, String> {
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, SelectObject,
    };
    use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PW_CLIENTONLY, PrintWindow};
    use windows::Win32::UI::WindowsAndMessaging::PW_RENDERFULLCONTENT;
    let (_, _, pw, ph) = win::client_rect_screen(h).ok_or("window is gone")?;
    if pw <= 0 || ph <= 0 {
        return Err("the window has no client area".into());
    }
    // A bitmap-scaled window paints in its own (smaller) units; the frame is scaled up after.
    let k = win::logical_scale(h);
    let (w, ht) = (((pw as f64) / k).round().max(1.0) as i32, ((ph as f64) / k).round().max(1.0) as i32);
    let bgra = unsafe {
        let mem = CreateCompatibleDC(None);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -ht,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bmp = match CreateDIBSection(Some(mem), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(e) => {
                let _ = DeleteDC(mem);
                return Err(format!("bitmap: {e}"));
            }
        };
        let old = SelectObject(mem, bmp.into());
        let flags = match src {
            Source::Gdi => {
                let px = std::slice::from_raw_parts_mut(bits as *mut u8, (w * ht * 4) as usize);
                for p in px.chunks_exact_mut(4) {
                    p[..3].copy_from_slice(&UNPAINTED);
                }
                PW_CLIENTONLY.0
            }
            Source::Dwm => {
                // Let DWM compose what the app has painted since its last frame.
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                PW_CLIENTONLY.0 | PW_RENDERFULLCONTENT
            }
        };
        let ok = PrintWindow(h, mem, PRINT_WINDOW_FLAGS(flags)).as_bool();
        let out = std::slice::from_raw_parts(bits as *const u8, (w * ht * 4) as usize).to_vec();
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        if !ok {
            return Err("PrintWindow failed".into());
        }
        out
    };
    let mut f = Frame { width: w as u32, height: ht as u32, bgra };
    if (w, ht) != (pw, ph) {
        f = resize(&f, pw as u32, ph as u32);
    }
    Ok(f)
}

/// Nearest-neighbour resize: enough to put a bitmap-scaled window's pixels where they are on screen.
fn resize(f: &Frame, w: u32, h: u32) -> Frame {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let sy = (y as u64 * f.height as u64 / h as u64) as u32;
        for x in 0..w {
            let sx = (x as u64 * f.width as u64 / w as u64) as u32;
            let s = ((sy * f.width + sx) * 4) as usize;
            let o = ((y * w + x) * 4) as usize;
            out[o..o + 4].copy_from_slice(&f.bgra[s..s + 4]);
        }
    }
    Frame { width: w, height: h, bgra: out }
}

/// Windows.Graphics.Capture of the composed window, cropped to the client area, made in this
/// process: only the `wgc-capture` helper calls it.
pub fn wgc_here(h: HWND) -> Result<Frame, String> {
    crate::desktop::ensure_mta();
    let gpu = new_gpu()?;
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|e| e.to_string())?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(h) }.map_err(|e| format!("capture item: {e}"))?;
    let size = item.Size().map_err(|e| e.to_string())?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&gpu.winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, 1, size)
        .map_err(|e| format!("frame pool: {e}"))?;
    let session = pool.CreateCaptureSession(&item).map_err(|e| e.to_string())?;
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(false);
    session.StartCapture().map_err(|e| format!("start capture: {e}"))?;
    let deadline = Instant::now() + Duration::from_millis(1500);
    let frame = loop {
        if let Ok(f) = pool.TryGetNextFrame() {
            break f;
        }
        if Instant::now() >= deadline {
            let _ = session.Close();
            let _ = pool.Close();
            return Err("no frame from the window in 1.5 s".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let read = read_frame(&gpu, &frame);
    let _ = frame.Close();
    let _ = session.Close();
    let _ = pool.Close();
    let Frame { width: fw, height: fh, bgra } = read?;
    // The capture covers the window's visible frame; keep only the client area.
    let fb = win::frame_bounds(h).ok_or("window is gone")?;
    let (cx, cy, cw, ch) = win::client_rect_screen(h).ok_or("window is gone")?;
    let ox = (cx - fb.left).clamp(0, fw as i32) as u32;
    let oy = (cy - fb.top).clamp(0, fh as i32) as u32;
    let w = (cw.max(0) as u32).min(fw - ox);
    let ht = (ch.max(0) as u32).min(fh - oy);
    let mut out = vec![0u8; (w * ht * 4) as usize];
    for y in 0..ht {
        let s = (((oy + y) * fw + ox) * 4) as usize;
        out[(y * w * 4) as usize..((y + 1) * w * 4) as usize].copy_from_slice(&bgra[s..s + (w * 4) as usize]);
    }
    let mut f = Frame { width: w, height: ht, bgra: out };
    fill_transparent(&mut f);
    Ok(f)
}

/// The pixels of one WGC frame (the window's visible frame, not yet cropped).
fn read_frame(gpu: &Gpu, frame: &windows::Graphics::Capture::Direct3D11CaptureFrame) -> Result<Frame, String> {
    let surface = frame.Surface().map_err(|e| e.to_string())?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| e.to_string())?;
    let tex: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(|e| e.to_string())?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging = None;
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut staging)) }.map_err(|e| e.to_string())?;
    let staging = staging.ok_or("no staging texture")?;
    unsafe { gpu.context.CopyResource(&staging, &tex) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { gpu.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.map_err(|e| e.to_string())?;
    let cs = frame.ContentSize().map_err(|e| e.to_string())?;
    let (fw, fh) = ((cs.Width as u32).min(desc.Width), (cs.Height as u32).min(desc.Height));
    let mut bgra = vec![0u8; (fw * fh * 4) as usize];
    for y in 0..fh as usize {
        let src = unsafe { std::slice::from_raw_parts((mapped.pData as *const u8).add(y * mapped.RowPitch as usize), fw as usize * 4) };
        bgra[y * fw as usize * 4..(y + 1) * fw as usize * 4].copy_from_slice(src);
    }
    unsafe { gpu.context.Unmap(&staging, 0) };
    Ok(Frame { width: fw, height: fh, bgra })
}

/// Rounded window corners come out transparent (black); give them the neighbouring color so they
/// do not read as UI edges.
fn fill_transparent(f: &mut Frame) {
    let w = f.width as usize;
    for row in f.bgra.chunks_exact_mut(w * 4) {
        let Some(first) = row.chunks_exact(4).position(|p| p[3] > 0) else { continue };
        let last = row.chunks_exact(4).rposition(|p| p[3] > 0).unwrap_or(first);
        let (a, b) = (row[first * 4..first * 4 + 4].to_vec(), row[last * 4..last * 4 + 4].to_vec());
        for x in 0..first {
            row[x * 4..x * 4 + 4].copy_from_slice(&a);
        }
        for x in last + 1..w {
            row[x * 4..x * 4 + 4].copy_from_slice(&b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpainted_pixels_come_from_the_composed_frame() {
        let m = UNPAINTED;
        let gdi = Frame { width: 3, height: 1, bgra: vec![10, 20, 30, 0, m[0], m[1], m[2], 0, 0, 0, 0, 0] };
        let full = Frame { width: 3, height: 1, bgra: vec![1, 1, 1, 255, 7, 8, 9, 255, 5, 5, 5, 255] };
        assert_eq!(unpainted(&gdi), 1);
        assert_eq!(merge(gdi, &full).bgra, vec![10, 20, 30, 255, 7, 8, 9, 255, 0, 0, 0, 255], "painted black stays black");
    }

    #[test]
    fn opaque_frames_keep_no_marker() {
        let m = UNPAINTED;
        let f = opaque(Frame { width: 2, height: 1, bgra: vec![m[0], m[1], m[2], 0, 40, 50, 60, 0] });
        assert_eq!(f.bgra, vec![0, 0, 0, 255, 40, 50, 60, 255]);
    }

    #[test]
    fn uniform_frames_are_detected() {
        let blank = Frame { width: 50, height: 40, bgra: vec![255; 50 * 40 * 4] };
        assert!(uniform(&blank));
        let mut drawn = Frame { width: 200, height: 200, bgra: vec![240; 200 * 200 * 4] };
        for i in (0..drawn.bgra.len()).step_by(4 * 7) {
            drawn.bgra[i] = 10;
        }
        assert!(!uniform(&drawn));
    }

    #[test]
    fn a_window_before_its_first_frame_looks_blank() {
        // White, with a few colored pixels in the rounded corners DWM draws.
        let mut fresh = Frame { width: 200, height: 100, bgra: vec![255; 200 * 100 * 4] };
        for (x, y) in [(0, 0), (1, 0), (0, 1), (199, 99), (198, 99), (199, 98)] {
            let i = (y * 200 + x) * 4;
            fresh.bgra[i..i + 3].copy_from_slice(&[120, 100, 0]);
        }
        assert!(!uniform(&fresh) || nearly_blank(&fresh));
        assert!(nearly_blank(&fresh));
        // The same window once it has drawn its buttons: a tenth of it blue.
        let mut drawn = fresh.clone();
        for px in drawn.bgra.chunks_exact_mut(4).skip(2000).take(2000) {
            px[..3].copy_from_slice(&[204, 115, 51]);
        }
        assert!(!nearly_blank(&drawn));
    }

    #[test]
    fn resize_maps_pixels_to_scaled_positions() {
        let mut f = Frame { width: 2, height: 2, bgra: vec![0; 16] };
        f.bgra[4..8].copy_from_slice(&[9, 9, 9, 255]);
        let r = resize(&f, 3, 3);
        assert_eq!((r.width, r.height), (3, 3));
        assert_eq!(&r.bgra[2 * 4..2 * 4 + 4], &[9, 9, 9, 255]);
        assert_eq!(&r.bgra[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn transparent_corners_take_neighbour_color() {
        let mut f = Frame { width: 4, height: 1, bgra: vec![0, 0, 0, 0, 7, 7, 7, 255, 8, 8, 8, 255, 0, 0, 0, 0] };
        fill_transparent(&mut f);
        assert_eq!(f.bgra, vec![7, 7, 7, 255, 7, 7, 7, 255, 8, 8, 8, 255, 8, 8, 8, 255]);
    }

    #[test]
    fn a_frame_crosses_the_helper_pipe_whole() {
        let f = Frame { width: 2, height: 1, bgra: vec![1, 2, 3, 255, 4, 5, 6, 255] };
        let back = decode_frame(&encode_frame(&f)).expect("decodes");
        assert_eq!((back.width, back.height, back.bgra), (2, 1, f.bgra.clone()));
        assert!(decode_frame(&encode_frame(&f)[..9]).is_err(), "a cut stream is an error, not a short frame");
        assert!(decode_frame(&[]).is_err());
    }
}

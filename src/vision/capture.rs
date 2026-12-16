//! Per-window capture of the client area: physical pixels, BGRA. Works for windows parked
//! off-screen or behind others, not for minimized ones.
//!
//! PrintWindow with PW_RENDERFULLCONTENT is the main path: it draws GDI child controls (which never
//! paint while their window is off-screen) as well as DirectX flip-model content, in a few ms and
//! without a GPU device in this process. Windows.Graphics.Capture is the fallback when that frame
//! is blank. It runs in a helper process (`cua-mcp wgc-capture --serve`) that keeps one D3D device
//! for a run of captures: every capture leaves GPU memory behind in the process that made it, and
//! the helper's exit (when idle, or after WGC_MAX_CAPTURES) gives all of it back.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Mutex, OnceLock, PoisonError};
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

fn frame_dimensions(b: &[u8], pixel_bytes: usize) -> Result<(u32, u32), String> {
    let word = |i: usize| b.get(i..i + 4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
    let (Some(width), Some(height)) = (word(0), word(4)) else { return Err("wgc helper: no frame header".into()) };
    if width == 0 || height == 0 {
        return Err(format!("wgc helper: empty {width}x{height} frame"));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| format!("wgc helper: {width}x{height} frame size overflow"))?;
    if pixel_bytes != expected {
        return Err(format!("wgc helper: {pixel_bytes} bytes for a {width}x{height} frame"));
    }
    Ok((width, height))
}

// ---------- the serving helper's pipe protocol ----------

/// The serving helper exits after this long without a request, giving its GPU memory back.
pub const WGC_IDLE: Duration = Duration::from_secs(15);
/// ...and after this many captures, which bounds what WGC leaves behind in it.
pub const WGC_MAX_CAPTURES: usize = 50;
/// A helper this close to its idle exit is replaced rather than asked.
const WGC_IDLE_MARGIN: Duration = Duration::from_secs(2);
/// A longer reply means a broken stream (an 8K frame is 256 MiB).
const WGC_REPLY_LIMIT: usize = 8 + 8192 * 8192 * 4;
const TAG_ERR: u8 = 0;
const TAG_OK: u8 = 1;

/// A request: the window handle as an i64, little-endian.
fn write_request(w: &mut impl Write, h: i64) -> std::io::Result<()> {
    w.write_all(&h.to_le_bytes())?;
    w.flush()
}

/// The next request; None at the end of the stream.
fn read_request(r: &mut impl Read) -> std::io::Result<Option<i64>> {
    let mut b = [0u8; 8];
    match r.read_exact(&mut b) {
        Ok(()) => Ok(Some(i64::from_le_bytes(b))),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

/// A reply: tag (1 = frame, 0 = error), payload length (u32, little-endian), then the payload:
/// `encode_frame` bytes or the error text.
fn write_reply(w: &mut impl Write, reply: &Result<Frame, String>) -> std::io::Result<()> {
    // Send the frame from its existing buffer. Only the envelope and dimensions need staging.
    let mut header = [0u8; 13];
    let (header_len, payload) = match reply {
        Ok(f) => {
            header[0] = TAG_OK;
            header[5..9].copy_from_slice(&f.width.to_le_bytes());
            header[9..].copy_from_slice(&f.height.to_le_bytes());
            (13, f.bgra.as_slice())
        }
        Err(e) => {
            header[0] = TAG_ERR;
            (5, e.as_bytes())
        }
    };
    let len = u32::try_from(payload.len() + (header_len - 5))
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "reply too long"))?;
    header[1..5].copy_from_slice(&len.to_le_bytes());
    w.write_all(&header[..header_len])?;
    w.write_all(payload)?;
    w.flush()
}

/// The next reply; None at the end of the stream, Err when the stream is broken.
fn read_reply(r: &mut impl Read) -> std::io::Result<Option<Result<Frame, String>>> {
    let bad = |m: String| std::io::Error::new(std::io::ErrorKind::InvalidData, m);
    let mut tag = [0u8; 1];
    match r.read_exact(&mut tag) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > WGC_REPLY_LIMIT {
        return Err(bad(format!("a {len}-byte reply")));
    }
    match tag[0] {
        TAG_OK => {
            // Keep the frame header separate so the read buffer becomes the frame itself.
            let mut header = [0; 8];
            let header_len = len.min(header.len());
            r.read_exact(&mut header[..header_len])?;
            let pixel_bytes = len - header_len;
            let (width, height) = match frame_dimensions(&header[..header_len], pixel_bytes) {
                Ok(size) => size,
                Err(e) => {
                    // Drain without allocating the advertised frame, preserving the next reply.
                    let mut rest = r.take(pixel_bytes as u64);
                    std::io::copy(&mut rest, &mut std::io::sink())?;
                    if rest.limit() != 0 {
                        return Err(std::io::ErrorKind::UnexpectedEof.into());
                    }
                    return Ok(Some(Err(e)));
                }
            };
            let mut bgra = vec![0; pixel_bytes];
            r.read_exact(&mut bgra)?;
            Ok(Some(Ok(Frame { width, height, bgra })))
        }
        TAG_ERR => {
            let mut payload = vec![0; len];
            r.read_exact(&mut payload)?;
            Ok(Some(Err(String::from_utf8_lossy(&payload).into_owned())))
        }
        t => Err(bad(format!("reply tag {t}"))),
    }
}

// ---------- the serving helper ----------

/// Answers requests until their stream ends, none comes for `idle`, or `max` are answered; a
/// failed capture is an answer like any other. Returns how many were answered.
fn serve_requests(
    requests: &Receiver<i64>,
    out: &mut impl Write,
    idle: Duration,
    max: usize,
    mut capture: impl FnMut(i64) -> Result<Frame, String>,
) -> usize {
    let mut served = 0;
    while served < max {
        let Ok(h) = requests.recv_timeout(idle) else { break };
        let reply = capture(h);
        served += 1;
        if write_reply(out, &reply).is_err() {
            break;
        }
    }
    served
}

/// `wgc-capture --serve`: one frame per window handle on stdin, framed on stdout, all with one
/// D3D device made on the first request.
pub fn wgc_serve() -> i32 {
    let (tx, requests) = channel::<i64>();
    let reader = std::thread::Builder::new().name("wgc-requests".into()).spawn(move || {
        let mut stdin = std::io::stdin().lock();
        while let Ok(Some(h)) = read_request(&mut stdin) {
            if tx.send(h).is_err() {
                break;
            }
        }
    });
    if reader.is_err() {
        return 1;
    }
    crate::desktop::ensure_mta();
    let mut gpu: Option<Gpu> = None;
    let mut out = std::io::stdout().lock();
    serve_requests(&requests, &mut out, WGC_IDLE, WGC_MAX_CAPTURES, |h| {
        let g = match gpu.take() {
            Some(g) => g,
            None => new_gpu()?,
        };
        // A failed capture may mean a lost device: the next request makes a fresh one.
        let frame = wgc_with(&g, HWND(h as isize as *mut core::ffi::c_void))?;
        gpu = Some(g);
        Ok(frame)
    });
    0
}

// ---------- the caller's side ----------

/// What the caller needs of a serving helper; a fake stands in for it in tests.
trait Helper {
    /// Fit to take one more request.
    fn usable(&mut self) -> bool;
    /// The helper's answer for window `h`; Err when the helper is gone (exited, crashed or
    /// silent past its deadline).
    fn ask(&mut self, h: i64) -> Result<Result<Frame, String>, String>;
}

/// A helper that has answered `served` requests and then waited `idle_for` may take another.
fn reusable(served: usize, idle_for: Duration) -> bool {
    served < WGC_MAX_CAPTURES && idle_for + WGC_IDLE_MARGIN < WGC_IDLE
}

/// Asks the helper in `slot`, first replacing one unfit to ask; a gone helper is dropped and the
/// request is asked once more of a fresh one.
fn ask_with_retry<H: Helper>(slot: &mut Option<H>, mut spawn: impl FnMut() -> Result<H, String>, h: i64) -> Result<Frame, String> {
    let mut gone = String::new();
    for _ in 0..2 {
        let fit = slot.as_mut().is_some_and(H::usable);
        let mut helper = match slot.take() {
            Some(x) if fit => x,
            old => {
                drop(old);
                spawn()?
            }
        };
        match helper.ask(h) {
            Ok(answer) => {
                *slot = Some(helper);
                return answer;
            }
            Err(e) => gone = e,
        }
    }
    Err(gone)
}

/// A running `wgc-capture --serve` child; dropping it kills the process and reaps it within REAP_MAX.
struct WgcHelper {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<std::io::Result<Result<Frame, String>>>,
    served: usize,
    last: Instant,
}

/// How long a killed helper is waited for; its drop runs under WGC_HELPER, which every capture needs.
const REAP_MAX: Duration = Duration::from_secs(1);

impl Drop for WgcHelper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        if !reaped_within(&mut self.child, REAP_MAX) {
            crate::log!("wgc helper pid {} still runs {} s after its kill (a driver call holds it?); left behind", self.child.id(), REAP_MAX.as_secs());
        }
    }
}

/// Whether `child` exits within `limit`; waits no longer than that.
pub(crate) fn reaped_within(child: &mut Child, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => return false,
        }
    }
}

impl WgcHelper {
    /// The helper exits at the end of its stdin, so it never outlives this process for long.
    fn spawn() -> Result<WgcHelper, String> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("cua-mcp.exe");
        let mut child = Command::new(&exe)
            .args(["wgc-capture", "--serve"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("wgc helper {}: {e}", exe.display()))?;
        let (Some(mut stdout), Some(stdin)) = (child.stdout.take(), child.stdin.take()) else {
            return Err("wgc helper: no pipes".into());
        };
        let (tx, replies) = channel();
        let helper = WgcHelper { child, stdin, replies, served: 0, last: Instant::now() };
        std::thread::Builder::new()
            .name("wgc-replies".into())
            .spawn(move || {
                loop {
                    match read_reply(&mut stdout) {
                        Ok(Some(answer)) => {
                            if tx.send(Ok(answer)).is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            break;
                        }
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(helper)
    }
}

impl Helper for WgcHelper {
    fn usable(&mut self) -> bool {
        reusable(self.served, self.last.elapsed()) && matches!(self.child.try_wait(), Ok(None))
    }

    fn ask(&mut self, h: i64) -> Result<Result<Frame, String>, String> {
        write_request(&mut self.stdin, h).map_err(|e| format!("wgc helper: {e}"))?;
        let answer = match self.replies.recv_timeout(WGC_HELPER_MAX) {
            Ok(Ok(answer)) => answer,
            Ok(Err(e)) => return Err(format!("wgc helper: {e}")),
            Err(RecvTimeoutError::Timeout) => return Err(format!("wgc helper: no frame in {} s", WGC_HELPER_MAX.as_secs())),
            Err(RecvTimeoutError::Disconnected) => return Err("wgc helper exited".into()),
        };
        self.served += 1;
        self.last = Instant::now();
        Ok(answer)
    }
}

/// This process's serving helper, started on the first WGC capture.
static WGC_HELPER: Mutex<Option<WgcHelper>> = Mutex::new(None);

/// The WGC fallback, in the serving helper process.
fn wgc(h: HWND) -> Result<Frame, String> {
    let mut slot = WGC_HELPER.lock().unwrap_or_else(PoisonError::into_inner);
    ask_with_retry(&mut *slot, WgcHelper::spawn, h.0 as isize as i64)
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
    if looks_degenerate(&f)
        && SCREEN_OK.load(std::sync::atomic::Ordering::SeqCst)
        && let Ok(s) = screen(h)
        && !looks_degenerate(&s)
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

/// Window classes backed by DXGI, Vulkan, OpenGL, DirectComposition, Qt RHI/DXGI, WPF, Chromium,
/// Flutter, or UWP whose GDI redirection surface (`PW_CLIENTONLY`) is either blank/degenerate,
/// leaves white/black GPU viewport holes (e.g. OBS Studio Qt6 D3D11 canvas), or holds a stale frame.
fn prefers_dwm_class(cls: &str) -> bool {
    cls.starts_with("Avalonia-")
        || cls.starts_with("HwndWrapper[")
        || ((cls.starts_with("Qt5") || cls.starts_with("Qt6")) && cls.contains("QWindow"))
        || matches!(
            cls,
            "UnrealWindow"
                | "LaunchUnrealUWindowsClient"
                | "UnityWndClass"
                | "Valve001"
                | "SDL_app"
                | "GLFW30"
                | "LWJGL"
                | "RiotWindowClass"
                | "CryENGINE"
                | "grcWindow"
                | "RAGEWindow"
                | "Direct3DWindowClass"
                | "D3DWindowClass"
                | "GHOST_WindowClass"
                | "FLUTTER_RUNNER_WIN32_WINDOW"
                | "Chrome_WidgetWin_0"
                | "Chrome_WidgetWin_1"
                | "Chrome_RenderWidgetHostHWND"
                | "ApplicationFrameWindow"
                | "Windows.UI.Core.CoreWindow"
                | "WinUIDesktopWin32WindowClass"
                | "CASCADIA_HOSTING_WINDOW_CLASS"
        )
}

/// Child window classes that host DirectComposition, WinUI 3 / XAML Islands, Direct2D RichEdit,
/// or Chromium/WebView2/D3D surfaces inside a Win32 host (e.g. Win11 Notepad, Explorer, Paint,
/// Terminal, WebView2/CEF hosts). When present, `PW_CLIENTONLY` paints only the empty host shell
/// while missing the real composed content, so the window must go through `Source::Dwm`.
fn is_composition_bridge_class(cls: &str) -> bool {
    matches!(
        cls,
        "Windows.UI.Composition.DesktopWindowContentBridge"
            | "Microsoft.UI.Content.DesktopChildSiteBridge"
            | "DesktopWindowXamlSource"
            | "RichEditD2DPT"
            | "Intermediate D3D Window"
            | "Chrome_WidgetWin_0"
            | "Chrome_WidgetWin_1"
            | "Chrome_RenderWidgetHostHWND"
            | "Windows.UI.Core.CoreWindow"
    )
}

fn has_composition_child(h: HWND) -> bool {
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::UI::WindowsAndMessaging::{CS_OWNDC, EnumChildWindows, GCL_STYLE, GetClassLongPtrW};
    use windows::core::BOOL;
    unsafe extern "system" fn cb(c: HWND, l: LPARAM) -> BOOL {
        let found = unsafe { &mut *(l.0 as *mut bool) };
        let own_dc = (unsafe { GetClassLongPtrW(c, GCL_STYLE) } as u32 & CS_OWNDC.0) != 0;
        if own_dc || is_composition_bridge_class(&win::class(c)) {
            *found = true;
            return false.into();
        }
        true.into()
    }
    let mut found = false;
    unsafe {
        let _ = EnumChildWindows(Some(h), Some(cb), LPARAM(&mut found as *mut bool as isize));
    }
    found
}

/// True for borderless fullscreen `WS_POPUP` windows with no caption and no Win32 child controls
/// (typical D3D/Vulkan games using custom window classes).
fn is_borderless_fullscreen(h: HWND) -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    use windows::Win32::UI::WindowsAndMessaging::{
        GW_CHILD, GWL_STYLE, GetWindow, GetWindowLongPtrW, GetWindowRect, WS_CAPTION, WS_POPUP,
    };
    unsafe {
        let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
        if (style & WS_POPUP.0) == 0 || (style & WS_CAPTION.0) == WS_CAPTION.0 {
            return false;
        }
        if GetWindow(h, GW_CHILD).is_ok_and(|c| !c.is_invalid()) {
            return false;
        }
        let mut wr = RECT::default();
        if GetWindowRect(h, &mut wr).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        if mon.is_invalid() {
            return false;
        }
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let (ww, wh) = (wr.right - wr.left, wr.bottom - wr.top);
        let (mw, mh) = (mi.rcMonitor.right - mi.rcMonitor.left, mi.rcMonitor.bottom - mi.rcMonitor.top);
        mw > 0 && mh > 0 && ww >= mw && wh >= mh
    }
}

const DWM_CACHE_MAX: usize = 256;

#[derive(Default)]
struct DwmCache {
    entries: HashMap<isize, u32>,
}

impl DwmCache {
    fn contains(&mut self, key: isize, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        match self.entries.get(&key).copied() {
            Some(cached) if cached == pid => true,
            Some(_) => {
                self.entries.remove(&key);
                false
            }
            None => false,
        }
    }

    fn insert(&mut self, key: isize, pid: u32, is_alive: impl Fn(isize, u32) -> bool) {
        if pid == 0 {
            return;
        }
        if self.entries.len() >= DWM_CACHE_MAX && !self.entries.contains_key(&key) {
            self.entries.retain(|&k, &mut v| is_alive(k, v));
            if self.entries.len() >= DWM_CACHE_MAX {
                self.entries.clear();
            }
        }
        self.entries.insert(key, pid);
    }
}

static DWM_FIRST: OnceLock<Mutex<DwmCache>> = OnceLock::new();

fn dwm_cache() -> &'static Mutex<DwmCache> {
    DWM_FIRST.get_or_init(|| Mutex::new(DwmCache::default()))
}

fn dwm_cache_contains(h: HWND, pid: u32) -> bool {
    dwm_cache().lock().unwrap_or_else(PoisonError::into_inner).contains(h.0 as isize, pid)
}

fn dwm_cache_insert(h: HWND, pid: u32) {
    dwm_cache().lock().unwrap_or_else(PoisonError::into_inner).insert(h.0 as isize, pid, |raw, p| {
        let cand = HWND(raw as *mut core::ffi::c_void);
        unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(cand)) }.as_bool() && win::content_pid(cand) == p
    });
}

fn capture_dwm_or_wgc(h: HWND, cls: &str) -> Result<Frame, String> {
    match print(h, Source::Dwm) {
        Ok(f) if !looks_degenerate(&f) => Ok(f),
        dwm => {
            let reason = if dwm.is_ok() { "dwm_degenerate" } else { "dwm_err" };
            crate::log!("capture fallback to wgc for hwnd={:x} class={cls} reason={reason}", h.0 as usize);
            match wgc(h) {
                Ok(f) if !looks_degenerate(&f) => Ok(f),
                Ok(f) => match dwm {
                    Ok(d) if !uniform(&d) => Ok(d),
                    _ if !uniform(&f) => Ok(f),
                    other => other.or(Ok(f)),
                },
                Err(e) => dwm.map_err(|de| format!("{de}; {e}")),
            }
        }
    }
}

fn capture_own(h: HWND) -> Result<Frame, String> {
    if win::is_minimized(h) {
        return Err("the window is minimized; restore it (parked windows are never minimized)".into());
    }
    let cls = win::class(h);
    if unsafe { windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow(h) }.as_bool() {
        // Never send synchronous WM_PRINT to a hung/busy UI thread (e.g. shader compilation);
        // WGC reads directly from DWM's last composed surface without blocking on the app thread.
        crate::log!("capture fallback to wgc for hwnd={:x} class={cls} reason=hung", h.0 as usize);
        return wgc(h).map(opaque).map_err(|e| format!("the window is not responding ({e})"));
    }
    match std::env::var("CUA_CAPTURE").as_deref() {
        Ok("wgc") => return wgc(h).map(opaque),
        Ok("print") => return print(h, Source::Dwm).map(opaque),
        Ok("gdi") => return print(h, Source::Gdi).map(opaque),
        _ => {}
    }
    let pid = win::content_pid(h);
    if prefers_dwm_class(&cls) || is_borderless_fullscreen(h) || dwm_cache_contains(h, pid) {
        return capture_dwm_or_wgc(h, &cls).map(opaque);
    }
    if has_composition_child(h) {
        dwm_cache_insert(h, pid);
        return capture_dwm_or_wgc(h, &cls).map(opaque);
    }
    // GDI first for classic Win32 windows: the app paints its current state into our bitmap, children included.
    let gdi = print(h, Source::Gdi);
    let holes = gdi.as_ref().map_or(usize::MAX, unpainted);
    if let Ok(g) = &gdi
        && holes == 0
        && !looks_degenerate(g)
    {
        return Ok(opaque(g.clone()));
    }
    let gdi_useless = match &gdi {
        Err(_) => true,
        Ok(g) => looks_degenerate(g),
    };
    // Some area GDI could not draw (Direct3D, DirectComposition): take it from DWM's copy.
    let fill = capture_dwm_or_wgc(h, &cls);
    if gdi_useless && fill.as_ref().is_ok_and(|f| !looks_degenerate(f)) {
        dwm_cache_insert(h, pid);
    }
    match (gdi, fill) {
        // Nothing (or degenerate flat body) from GDI: prefer a live DWM/WGC frame, and never
        // discard a non-uniform composed frame in favor of a uniform blank GDI surface.
        (Ok(g), Ok(f)) if looks_degenerate(&g) => {
            Ok(opaque(if !looks_degenerate(&f) || (uniform(&g) && !uniform(&f)) { f } else { g }))
        }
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

fn band_uniform(f: &Frame, x0: u32, x1: u32, y0: u32, y1: u32, ref_bgr: &[u8]) -> bool {
    let bw = x1.saturating_sub(x0);
    let bh = y1.saturating_sub(y0);
    if bw == 0 || bh == 0 {
        return false;
    }
    // Keep vertical step <= 8 px and horizontal step <= ~1% width so sparse text lines cannot hide between samples.
    let step_x = (bw / 96).max(1);
    let step_y = (bh / 128).clamp(1, 8);
    let stride = f.width as usize * 4;
    let mut y = y0;
    while y < y1 {
        let row = y as usize * stride;
        let mut x = x0;
        while x < x1 {
            let i = row + x as usize * 4;
            if f.bgra[i].abs_diff(ref_bgr[0]) > 2
                || f.bgra[i + 1].abs_diff(ref_bgr[1]) > 2
                || f.bgra[i + 2].abs_diff(ref_bgr[2]) > 2
            {
                return false;
            }
            x += step_x;
        }
        y += step_y;
    }
    true
}

/// True when every sampled row in `[y0..y1]` is horizontally flat across `[x0..x1]`: a solid
/// taskbar/letterbox strip has zero horizontal UI transitions, whereas tabs, prompts, menus, or
/// status-bar text break row flatness immediately.
fn rows_horizontally_flat(f: &Frame, x0: u32, x1: u32, y0: u32, y1: u32) -> bool {
    let bw = x1.saturating_sub(x0);
    let bh = y1.saturating_sub(y0);
    if bw == 0 || bh == 0 {
        return true;
    }
    let step_x = (bw / 128).clamp(1, 8);
    let step_y = (bh / 32).clamp(1, 2);
    let stride = f.width as usize * 4;
    let mut y = y0;
    while y < y1 {
        let row = y as usize * stride;
        let first = row + x0 as usize * 4;
        let (b0, g0, r0) = (f.bgra[first], f.bgra[first + 1], f.bgra[first + 2]);
        let mut x = x0 + step_x;
        while x < x1 {
            let i = row + x as usize * 4;
            if f.bgra[i].abs_diff(b0) > 4 || f.bgra[i + 1].abs_diff(g0) > 4 || f.bgra[i + 2].abs_diff(r0) > 4 {
                return false;
            }
            x += step_x;
        }
        y += step_y;
    }
    true
}

/// True when a full-size frame has a completely flat body AND only horizontally solid edge strips
/// (e.g. a blank GDI redirection bitmap with a 48 px solid black taskbar strip or DWM rounded
/// corners), rejecting sparse real UIs such as Windows Terminal or Notepad with top-only text.
fn strip_only(f: &Frame) -> bool {
    if f.width < 64 || f.height < 64 || f.bgra.len() < (f.width as usize * f.height as usize * 4) {
        return false;
    }
    let ci = (((f.height / 2) * f.width + (f.width / 2)) * 4) as usize;
    let center = &f.bgra[ci..ci + 3];
    let mx = (f.width * 2 / 100).max(2);
    let my_small = (f.height * 2 / 100).max(2);
    let my_band = (f.height * 8 / 100).max(8);
    let x0 = mx;
    let x1 = f.width.saturating_sub(mx);
    let top_body = band_uniform(f, x0, x1, my_small, f.height.saturating_sub(my_band), center)
        && rows_horizontally_flat(f, x0, x1, f.height.saturating_sub(my_band), f.height)
        && rows_horizontally_flat(f, x0, x1, 0, my_small);
    let bot_body = band_uniform(f, x0, x1, my_band, f.height.saturating_sub(my_small), center)
        && rows_horizontally_flat(f, x0, x1, 0, my_band)
        && rows_horizontally_flat(f, x0, x1, f.height.saturating_sub(my_small), f.height);
    top_body || bot_body
}

fn looks_degenerate(f: &Frame) -> bool {
    uniform(f) || strip_only(f)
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
/// process: only the single-shot `wgc-capture <hwnd>` helper calls it.
pub fn wgc_here(h: HWND) -> Result<Frame, String> {
    crate::desktop::ensure_mta();
    wgc_with(&new_gpu()?, h)
}

/// One WGC frame of the window made with `gpu`; only `wgc-capture` helpers call it.
fn wgc_with(gpu: &Gpu, h: HWND) -> Result<Frame, String> {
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
    let read = read_frame(gpu, &frame);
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
    if w == 0 || ht == 0 {
        return Err("the window has no client area".into());
    }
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
    if w == 0 {
        return;
    }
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
        let mut empty = Frame { width: 0, height: 0, bgra: Vec::new() };
        fill_transparent(&mut empty);
    }

    fn frame(w: u32, h: u32, v: u8) -> Frame {
        Frame { width: w, height: h, bgra: vec![v; (w * h * 4) as usize] }
    }

    #[test]
    fn serving_frames_writes_the_original_pixels_with_the_existing_wire_header() {
        #[derive(Default)]
        struct Sink {
            bytes: Vec<u8>,
            last_buffer: Option<*const u8>,
        }
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.last_buffer = Some(buf.as_ptr());
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let f = frame(3, 2, 17);
        let pixels = f.bgra.as_ptr();
        let mut expected = vec![TAG_OK, 32, 0, 0, 0];
        expected.extend(encode_frame(&f));
        let reply = Ok(f);
        let mut sink = Sink::default();
        write_reply(&mut sink, &reply).unwrap();
        assert_eq!(sink.last_buffer, Some(pixels));
        assert_eq!(sink.bytes, expected);
        let mut bytes = Vec::new();
        write_reply(&mut bytes, &Err("я".into())).unwrap();
        assert_eq!(bytes, [TAG_ERR, 2, 0, 0, 0, 0xd1, 0x8f]);
    }

    #[test]
    fn wgc_reader_keeps_the_pixel_buffer_and_rejects_bad_tags_before_payload() {
        struct Source<'a> {
            bytes: &'a [u8],
            last_buffer: *const u8,
        }
        impl Read for Source<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.last_buffer = buf.as_ptr();
                self.bytes.read(buf)
            }
        }
        let mut wire = Vec::new();
        write_reply(&mut wire, &Ok(frame(10, 4, 9))).unwrap();
        let mut src = Source { bytes: &wire, last_buffer: std::ptr::null() };
        let f = read_reply(&mut src).unwrap().unwrap().unwrap();
        assert_eq!(f.bgra.as_ptr(), src.last_buffer);
        assert_eq!(f.bgra, vec![9; 160]);
        assert!(read_reply(&mut &wire[..wire.len() - 1]).is_err());
        wire[0] = 9;
        let mut input = &wire[..];
        assert_eq!(read_reply(&mut input).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(input, &wire[5..]);
    }

    #[test]
    fn inconsistent_wgc_dimensions_drain_in_bounded_reads_and_keep_stream_alignment() {
        struct Bounded<'a>(&'a [u8]);
        impl Read for Bounded<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                assert!(buf.len() < 1024 * 1024, "allocated the full invalid payload");
                self.0.read(buf)
            }
        }
        let mut wire = Vec::new();
        let mut bad = frame(512, 512, 0);
        bad.width = 1;
        write_reply(&mut wire, &Ok(bad)).unwrap();
        let cut = wire.len() - 1;
        write_reply(&mut wire, &Ok(frame(1, 1, 7))).unwrap();
        let mut source = Bounded(&wire);
        assert!(read_reply(&mut source).unwrap().unwrap().unwrap_err().contains("1x512"));
        assert_eq!(read_reply(&mut source).unwrap().unwrap().unwrap().bgra, [7; 4]);
        assert_eq!(read_reply(&mut &wire[..cut]).unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn serve_replies_cross_the_pipe_whole() {
        let mut pipe = Vec::new();
        write_reply(&mut pipe, &Ok(frame(2, 1, 7))).unwrap();
        write_reply(&mut pipe, &Err("capture item: invalid window".into())).unwrap();
        let mut r = &pipe[..];
        let ok = read_reply(&mut r).unwrap().expect("an ok reply").expect("a frame");
        assert_eq!((ok.width, ok.height, ok.bgra), (2, 1, vec![7; 8]));
        assert_eq!(read_reply(&mut r).unwrap().expect("an err reply").unwrap_err(), "capture item: invalid window");
        assert!(read_reply(&mut r).unwrap().is_none(), "the end of the stream is no reply, not an error");
        assert!(read_reply(&mut &pipe[..7]).is_err(), "a cut reply is a broken stream");
        assert!(read_reply(&mut &[9u8, 0, 0, 0, 0][..]).is_err(), "an unknown tag is a broken stream");
    }

    #[test]
    fn serve_requests_are_eight_little_endian_bytes() {
        let mut pipe = Vec::new();
        write_request(&mut pipe, 0x0001_0203_0405_0607).unwrap();
        write_request(&mut pipe, -1).unwrap();
        assert_eq!(&pipe[..8], &[7, 6, 5, 4, 3, 2, 1, 0]);
        let mut r = &pipe[..];
        assert_eq!(read_request(&mut r).unwrap(), Some(0x0001_0203_0405_0607));
        assert_eq!(read_request(&mut r).unwrap(), Some(-1));
        assert_eq!(read_request(&mut r).unwrap(), None);
    }

    fn replies_in(out: &[u8]) -> Vec<Result<Frame, String>> {
        let mut r = out;
        std::iter::from_fn(|| read_reply(&mut r).unwrap()).collect()
    }

    #[test]
    fn the_server_answers_in_order_survives_errors_and_stops_at_the_end_of_stdin() {
        let (tx, rx) = std::sync::mpsc::channel();
        for h in [5, 0, 6] {
            tx.send(h).unwrap();
        }
        drop(tx);
        let mut out = Vec::new();
        let served = serve_requests(&rx, &mut out, Duration::from_secs(5), 50, |h| if h == 0 { Err("no window".into()) } else { Ok(frame(1, 1, h as u8)) });
        assert_eq!(served, 3);
        let r = replies_in(&out);
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].as_ref().unwrap().bgra, vec![5; 4]);
        assert_eq!(r[1].as_ref().unwrap_err(), "no window");
        assert_eq!(r[2].as_ref().unwrap().bgra, vec![6; 4]);
    }

    #[test]
    fn the_server_stops_after_its_capture_limit() {
        let (tx, rx) = std::sync::mpsc::channel();
        for h in 1..=5 {
            tx.send(h).unwrap();
        }
        let mut out = Vec::new();
        assert_eq!(serve_requests(&rx, &mut out, Duration::from_secs(5), 2, |_| Ok(frame(1, 1, 1))), 2);
        assert_eq!(replies_in(&out).len(), 2);
    }

    #[test]
    fn the_server_stops_when_idle() {
        let (_tx, rx) = std::sync::mpsc::channel::<i64>();
        let t0 = Instant::now();
        assert_eq!(serve_requests(&rx, &mut Vec::new(), Duration::from_millis(30), 50, |_| Ok(frame(1, 1, 1))), 0);
        let waited = t0.elapsed();
        assert!(waited >= Duration::from_millis(30) && waited < Duration::from_secs(2), "waited {waited:?}");
    }

    #[test]
    fn a_helper_near_its_exit_is_replaced_rather_than_asked() {
        assert!(reusable(0, Duration::ZERO));
        assert!(reusable(WGC_MAX_CAPTURES - 1, Duration::from_secs(5)));
        assert!(!reusable(WGC_MAX_CAPTURES, Duration::ZERO), "it exits after its last capture");
        assert!(!reusable(3, WGC_IDLE - Duration::from_secs(1)), "it is about to exit for idleness");
    }

    /// A helper that gives scripted answers; an empty script means it has exited.
    struct Fake {
        fit: bool,
        script: std::collections::VecDeque<Result<Result<Frame, String>, String>>,
    }

    impl Helper for Fake {
        fn usable(&mut self) -> bool {
            self.fit
        }
        fn ask(&mut self, _h: i64) -> Result<Result<Frame, String>, String> {
            self.script.pop_front().unwrap_or_else(|| Err("wgc helper exited".into()))
        }
    }

    fn fake(fit: bool, script: Vec<Result<Result<Frame, String>, String>>) -> Fake {
        Fake { fit, script: script.into() }
    }

    /// Runs one request against `slot`, spawning from `fresh` in order; returns the result and the spawn count.
    fn ask_once(slot: &mut Option<Fake>, fresh: &mut Vec<Fake>) -> (Result<Frame, String>, usize) {
        let mut spawned = 0;
        let r = ask_with_retry(slot, || {
            spawned += 1;
            if fresh.is_empty() { Err("no exe".into()) } else { Ok(fresh.remove(0)) }
        }, 1);
        (r, spawned)
    }

    #[test]
    fn one_helper_serves_request_after_request() {
        let mut slot = None;
        let mut fresh = vec![fake(true, vec![Ok(Ok(frame(1, 1, 1))), Ok(Ok(frame(1, 1, 2)))])];
        assert_eq!(ask_once(&mut slot, &mut fresh).1, 1);
        let (r, spawned) = ask_once(&mut slot, &mut fresh);
        assert_eq!((r.unwrap().bgra, spawned), (vec![2; 4], 0));
    }

    #[test]
    fn a_gone_helper_is_replaced_once() {
        let mut slot = Some(fake(true, vec![]));
        let mut fresh = vec![fake(true, vec![Ok(Ok(frame(1, 1, 3)))])];
        let (r, spawned) = ask_once(&mut slot, &mut fresh);
        assert_eq!((r.unwrap().bgra, spawned), (vec![3; 4], 1));
        assert!(slot.is_some(), "the fresh helper is kept");

        let mut slot = Some(fake(true, vec![Err("wgc helper: no frame in 5 s".into())]));
        let mut fresh = vec![fake(true, vec![]), fake(true, vec![Ok(Ok(frame(1, 1, 4)))])];
        let (r, spawned) = ask_once(&mut slot, &mut fresh);
        assert_eq!((r.unwrap_err(), spawned), ("wgc helper exited".to_string(), 1), "no third try");
        assert!(slot.is_none(), "a gone helper is not kept");
    }

    #[test]
    fn a_capture_error_is_an_answer_not_a_gone_helper() {
        let mut slot = Some(fake(true, vec![Ok(Err("no frame from the window in 1.5 s".into()))]));
        let mut fresh = vec![];
        let (r, spawned) = ask_once(&mut slot, &mut fresh);
        assert_eq!((r.unwrap_err(), spawned), ("no frame from the window in 1.5 s".to_string(), 0));
        assert!(slot.is_some());
    }

    #[test]
    fn an_unfit_helper_is_replaced_before_it_is_asked() {
        let mut slot = Some(fake(false, vec![Ok(Ok(frame(1, 1, 8)))]));
        let mut fresh = vec![fake(true, vec![Ok(Ok(frame(1, 1, 9)))])];
        let (r, spawned) = ask_once(&mut slot, &mut fresh);
        assert_eq!((r.unwrap().bgra, spawned), (vec![9; 4], 1));
    }

    /// A hidden console process that runs about `secs` seconds on its own.
    fn sleeper(secs: u32) -> Child {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new("ping")
            .args(["-n", &secs.to_string(), "127.0.0.1"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("ping starts")
    }

    #[test]
    fn a_helper_that_does_not_exit_is_waited_for_a_bounded_time() {
        let mut live = sleeper(10);
        let t0 = Instant::now();
        assert!(!reaped_within(&mut live, Duration::from_millis(200)), "a process still running is not reaped");
        let waited = t0.elapsed();
        assert!(waited >= Duration::from_millis(200) && waited < Duration::from_secs(3), "waited {waited:?}");
        live.kill().unwrap();
        assert!(reaped_within(&mut live, REAP_MAX), "a killed process is reaped");

        let mut child = sleeper(10);
        let stdin = child.stdin.take().unwrap();
        let pid = child.id();
        let t0 = Instant::now();
        drop(WgcHelper { child, stdin, replies: channel().1, served: 0, last: Instant::now() });
        assert!(t0.elapsed() < REAP_MAX + Duration::from_secs(2), "drop took {:?}", t0.elapsed());
        assert!(!win::running_processes().iter().any(|(p, _)| *p == pid), "a dropped helper is killed");
    }

    #[test]
    fn a_frame_crosses_the_helper_pipe_whole() {
        let f = Frame { width: 2, height: 1, bgra: vec![1, 2, 3, 255, 4, 5, 6, 255] };
        let decode_frame = |bytes: &[u8]| {
            let mut wire = vec![TAG_OK];
            wire.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            wire.extend_from_slice(bytes);
            read_reply(&mut wire.as_slice()).unwrap().unwrap()
        };
        let back = decode_frame(&encode_frame(&f)).expect("decodes");
        assert_eq!((back.width, back.height, back.bgra), (2, 1, f.bgra.clone()));
        assert!(decode_frame(&encode_frame(&f)[..9]).is_err(), "a cut stream is an error, not a short frame");
        assert!(decode_frame(&[]).is_err());
        assert!(decode_frame(&[0, 0, 0, 0, 1, 0, 0, 0]).is_err(), "zero width rejected");
        assert!(decode_frame(&[1, 0, 0, 0, 0, 0, 0, 0]).is_err(), "zero height rejected");
        assert!(decode_frame(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]).is_err(), "overflow rejected");
    }

    #[test]
    fn looks_degenerate_catches_white_with_taskbar_strip_and_accepts_drawn_ui() {
        // White GDI redirection surface with a 48 px black bottom taskbar strip (~3.3% height).
        let (w, h) = (344, 144);
        let mut strip = Frame { width: w, height: h, bgra: vec![255; (w * h * 4) as usize] };
        for y in 139..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                strip.bgra[i..i + 3].fill(0);
            }
        }
        assert!(!uniform(&strip), "bottom strip defeats plain uniform()");
        assert!(looks_degenerate(&strip), "interior flat white + bottom strip must look degenerate");

        // A real document/UI frame with both top content (e.g. menu/text) and a bottom status bar.
        let mut doc = strip.clone();
        for y in 4..10 {
            for x in 20..120 {
                let i = ((y * w + x) * 4) as usize;
                doc.bgra[i..i + 3].copy_from_slice(&[20, 20, 20]);
            }
        }
        assert!(!looks_degenerate(&doc), "top content + bottom bar is a real window");

        // A canvas with a painted button in the middle.
        let mut canvas = Frame { width: 200, height: 100, bgra: vec![244; 200 * 100 * 4] };
        for y in 30..50 {
            for x in 30..90 {
                let i = ((y * 200 + x) * 4) as usize;
                canvas.bgra[i..i + 3].copy_from_slice(&[200, 120, 50]);
            }
        }
        // A sparse Windows Terminal (1113x627): tabs + prompt ONLY in top 5%, 95% solid dark body below.
        let (tw, th) = (1113, 627);
        let mut term = Frame { width: tw, height: th, bgra: vec![12; (tw * th * 4) as usize] };
        for y in 10..26 {
            for x in 40..180 {
                let i = ((y * tw + x) * 4) as usize;
                term.bgra[i..i + 3].copy_from_slice(&[210, 210, 210]);
            }
        }
        assert!(!looks_degenerate(&term), "sparse terminal with top-only prompt must NOT look degenerate");

        // Sparse Notepad with a single short 12px text line in the middle of a 1920x1080 white page.
        let (nw, nh) = (1920, 1080);
        let mut note = Frame { width: nw, height: nh, bgra: vec![255; (nw * nh * 4) as usize] };
        for y in 200..212 {
            for x in 100..160 {
                let i = ((y * nw + x) * 4) as usize;
                note.bgra[i..i + 3].copy_from_slice(&[20, 20, 20]);
            }
        }
        assert!(!looks_degenerate(&note), "sparse 12px text line must not be jumped over");
    }

    #[test]
    fn prefers_dwm_class_covers_gpu_engines_browsers_and_uwp_only() {
        for cls in [
            "UnrealWindow",
            "UnityWndClass",
            "Chrome_WidgetWin_1",
            "ApplicationFrameWindow",
            "GHOST_WindowClass",
            "CASCADIA_HOSTING_WINDOW_CLASS",
            "Avalonia-740ebf52-d1b2-4a70-ad64-064ee1fe3f64",
            "Qt683QWindowIcon",
            "Qt5QWindowIcon",
            "Qt663QWindowOwnDCIcon",
            "HwndWrapper[fx-wpf.exe;;316dea32-693d-4a34-90e6-cbca37a6f164]",
            "FLUTTER_RUNNER_WIN32_WINDOW",
        ] {
            assert!(prefers_dwm_class(cls), "{cls}");
        }
        for cls in ["FxCanvas", "FxWin32", "Notepad", "#32770", "CabinetWClass"] {
            assert!(!prefers_dwm_class(cls), "{cls}");
        }
        for bridge in [
            "Windows.UI.Composition.DesktopWindowContentBridge",
            "Microsoft.UI.Content.DesktopChildSiteBridge",
            "DesktopWindowXamlSource",
            "RichEditD2DPT",
            "Intermediate D3D Window",
            "Chrome_WidgetWin_0",
            "Chrome_WidgetWin_1",
        ] {
            assert!(is_composition_bridge_class(bridge), "{bridge}");
        }
        for classic in ["Edit", "Button", "Static", "SysListView32"] {
            assert!(!is_composition_bridge_class(classic), "{classic}");
        }
    }

    #[test]
    fn dwm_cache_invalidates_recycled_hwnd_and_prunes_when_full() {
        let mut cache = DwmCache::default();
        cache.insert(100, 42, |_, _| true);
        assert!(cache.contains(100, 42));
        assert!(!cache.contains(100, 99), "recycled hwnd with a new pid must miss and evict");
        assert!(!cache.contains(100, 42), "evicted entry stays gone");
        for i in 1..=(DWM_CACHE_MAX as isize) {
            cache.insert(i, i as u32, |_, _| true);
        }
        // Inserting one more prunes dead entries (all except even keys).
        cache.insert(9999, 9999, |k, _| k % 2 == 0);
        assert!(cache.contains(9999, 9999));
        assert!(cache.contains(2, 2));
        assert!(!cache.contains(1, 1));
    }
}

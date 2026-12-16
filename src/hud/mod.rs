//! Click-through HUD on the user's desktop: a ghost cursor and a box over the element the agent
//! acts on. It never takes focus or clicks (layered, transparent, no-activate, hit-test
//! transparent) and stays hidden while a game or another full-screen app is in front.
//!
//! Marks on targets nobody can see (parked off-screen windows) are skipped: drawing over them
//! gains nothing and makes DWM hand PrintWindow stale content of the window underneath. The
//! window exists only while a mark is on screen, so an idle HUD holds no GPU memory.

pub mod paint;

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MonitorFromPoint, MonitorFromRect,
    ReleaseDC, SelectObject,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext};
use windows::Win32::UI::Shell::SHQueryUserNotificationState;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GA_ROOT, GW_HWNDPREV, GWL_EXSTYLE, GetAncestor,
    GetForegroundWindow, GetLayeredWindowAttributes, GetMessageW, GetWindow, GetWindowLongPtrW, GetWindowRect, HTTRANSPARENT,
    HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IsWindow, IsWindowVisible, KillTimer, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA,
    LWA_COLORKEY, MA_NOACTIVATE, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, RegisterClassW, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_SHOWWINDOW, SetTimer, SetWindowPos, ULW_ALPHA, UpdateLayeredWindow, WM_APP,
    WM_MOUSEACTIVATE, WM_NCHITTEST, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

use self::paint::{Anim, Canvas, Style};

/// Where an action lands, in physical screen pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    pub point: Option<(i32, i32)>,
    /// The element's box: x, y, width, height.
    pub rect: Option<(i32, i32, i32, i32)>,
    /// A click (adds a ripple) rather than a hover or text entry.
    pub click: bool,
    /// Top-level target HWND this mark belongs to, for Z-order placement and occlusion checks.
    pub target: Option<isize>,
}

#[derive(Clone, Debug, Default)]
struct Status {
    shown: bool,
    hidden_for: Option<String>,
    marks: u64,
    /// Marks skipped because their target is off every monitor.
    offscreen: u64,
    /// Marks skipped because the target window is covered by other windows above it.
    occluded: u64,
    last: Option<Mark>,
    bounds: Option<[i32; 4]>,
}

struct Hud {
    games: Vec<String>,
    style: Style,
    /// Draw marks on off-screen targets too (tests only).
    offscreen: bool,
    /// The HUD thread, once its message queue exists.
    thread: AtomicU32,
    /// The HUD window while a mark is shown.
    window: AtomicIsize,
    pending: Mutex<Option<Mark>>,
    status: Mutex<Status>,
}

static HUD: OnceLock<Hud> = OnceLock::new();
static START: Once = Once::new();

const WM_MARK: u32 = WM_APP + 1;
const TIMER: usize = 1;
const FRAME_MS: u32 = 16;
/// A new mark glides the ghost cursor from the previous one when that was this recent...
const GLIDE_WINDOW: Duration = Duration::from_millis(2500);
/// ...and this close (physical pixels).
const GLIDE_MAX: f32 = 1200.0;

/// Turn the HUD on for this process (the master). Without it every call here is a no-op.
pub fn init(enabled: bool, games: &[String], style: &str, offscreen: bool) {
    if enabled {
        let _ = HUD.set(Hud {
            games: games.iter().map(|g| g.trim().to_lowercase()).filter(|g| !g.is_empty()).collect(),
            style: paint::style(style),
            offscreen,
            thread: AtomicU32::new(0),
            window: AtomicIsize::new(0),
            pending: Mutex::new(None),
            status: Mutex::new(Status::default()),
        });
    }
}

pub fn enabled() -> bool {
    HUD.get().is_some()
}

/// True when part of the mark is on a monitor.
fn on_screen(m: &Mark) -> bool {
    unsafe {
        if let Some((x, y, w, h)) = m.rect {
            let r = RECT { left: x, top: y, right: x + w, bottom: y + h };
            if !MonitorFromRect(&r, MONITOR_DEFAULTTONULL).is_invalid() {
                return true;
            }
        }
        m.point.is_some_and(|(x, y)| !MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL).is_invalid())
    }
}

fn target_hwnd(target: Option<isize>) -> Option<HWND> {
    let raw = target.filter(|&v| v != 0)?;
    let h = HWND(raw as *mut core::ffi::c_void);
    if !unsafe { IsWindow(Some(h)) }.as_bool() {
        return None;
    }
    let root = unsafe { GetAncestor(h, GA_ROOT) };
    Some(if root.is_invalid() { h } else { root })
}

fn current_hud_hwnd(hud: &Hud) -> Option<HWND> {
    let raw = hud.window.load(Ordering::SeqCst);
    (raw != 0).then_some(HWND(raw as *mut core::ffi::c_void))
}

fn is_topmost(w: HWND) -> bool {
    (unsafe { GetWindowLongPtrW(w, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0) != 0
}

fn opaque_bounds(w: HWND) -> Option<[i32; 4]> {
    if !unsafe { IsWindowVisible(w) }.as_bool() || crate::win::is_minimized(w) || crate::win::is_cloaked(w) {
        return None;
    }
    let ex = unsafe { GetWindowLongPtrW(w, GWL_EXSTYLE) } as u32;
    if ex & WS_EX_LAYERED.0 != 0 {
        if ex & WS_EX_TRANSPARENT.0 != 0 {
            return None;
        }
        let mut alpha = 0u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        if unsafe { GetLayeredWindowAttributes(w, None, Some(&mut alpha), Some(&mut flags)) }.is_err() {
            return None;
        }
        if flags.contains(LWA_COLORKEY) || (flags.contains(LWA_ALPHA) && alpha < 250) {
            return None;
        }
    }
    let r = crate::win::frame_bounds(w).or_else(|| {
        let mut r = RECT::default();
        unsafe { GetWindowRect(w, &mut r) }.ok().map(|()| r)
    })?;
    (r.right > r.left && r.bottom > r.top).then_some([r.left, r.top, r.right, r.bottom])
}

/// True when `target` is completely covered by the union of `occluders` (`[left, top, right, bottom]`).
pub(crate) fn is_rect_covered(target: [i32; 4], occluders: &[[i32; 4]]) -> bool {
    if target[2] <= target[0] || target[3] <= target[1] {
        return true;
    }
    let mut rem = vec![target];
    for &c in occluders {
        if c[2] <= c[0] || c[3] <= c[1] {
            continue;
        }
        let mut next = Vec::with_capacity(rem.len());
        for r in rem {
            let il = r[0].max(c[0]);
            let it = r[1].max(c[1]);
            let ir = r[2].min(c[2]);
            let ib = r[3].min(c[3]);
            if il >= ir || it >= ib {
                next.push(r);
                continue;
            }
            if r[1] < it {
                next.push([r[0], r[1], r[2], it]);
            }
            if ib < r[3] {
                next.push([r[0], ib, r[2], r[3]]);
            }
            if r[0] < il {
                next.push([r[0], it, il, ib]);
            }
            if ir < r[2] {
                next.push([ir, it, r[2], ib]);
            }
        }
        if next.is_empty() {
            return true;
        }
        if next.len() > 256 {
            return false;
        }
        rem = next;
    }
    rem.is_empty()
}

pub(crate) fn mark_covered_by(m: &Mark, occluders: &[[i32; 4]]) -> bool {
    let rect_covered = match m.rect {
        Some((x, y, w, h)) if w > 0 && h > 0 => is_rect_covered([x, y, x + w, y + h], occluders),
        _ => true,
    };
    let point_covered = match m.point {
        Some((x, y)) => is_rect_covered([x, y, x + 1, y + 1], occluders),
        None => true,
    };
    rect_covered && point_covered
}

/// True when the mark's target window is not visible or every part of the mark is covered by opaque windows above it.
fn is_occluded(m: &Mark, skip: Option<HWND>) -> bool {
    let Some(raw) = m.target.filter(|&v| v != 0) else {
        return false;
    };
    let Some(root) = target_hwnd(Some(raw)) else {
        return true;
    };
    if !unsafe { IsWindowVisible(root) }.as_bool() || crate::win::is_minimized(root) || crate::win::is_cloaked(root) {
        return true;
    }
    let mut occ = Vec::new();
    let mut cur = unsafe { GetWindow(root, GW_HWNDPREV) }.ok();
    let mut steps = 0usize;
    while let Some(w) = cur {
        if w.is_invalid() || steps >= 2048 {
            break;
        }
        steps += 1;
        if skip != Some(w)
            && let Some(r) = opaque_bounds(w)
        {
            occ.push(r);
        }
        cur = unsafe { GetWindow(w, GW_HWNDPREV) }.ok();
    }
    !occ.is_empty() && mark_covered_by(m, &occ)
}

fn rects_intersect(a: [i32; 4], b: [i32; 4]) -> bool {
    a[0].max(b[0]) < a[2].min(b[2]) && a[1].max(b[1]) < a[3].min(b[3])
}

/// Place the HUD window immediately above `target` in Z-order (never globally topmost unless `target` itself is topmost).
/// Returns false if an elevated covering window prevents safe Z-order placement below it.
fn place_above_target(h: HWND, target: Option<HWND>, bounds: [i32; 4], show: bool) -> bool {
    let base = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
    let flags = if show { base | SWP_SHOWWINDOW } else { base };
    unsafe {
        let Some(root) = target.and_then(|t| target_hwnd(Some(t.0 as isize))) else {
            if is_topmost(h) {
                let _ = SetWindowPos(h, Some(HWND_NOTOPMOST), 0, 0, 0, 0, base);
            }
            return SetWindowPos(h, Some(HWND_TOP), 0, 0, 0, 0, flags).is_ok();
        };
        let target_top = is_topmost(root);
        let hud_top = is_topmost(h);
        if !show && target_top == hud_top && GetWindow(root, GW_HWNDPREV).ok() == Some(h) {
            return true;
        }
        if !target_top && hud_top {
            let _ = SetWindowPos(h, Some(HWND_NOTOPMOST), 0, 0, 0, 0, base);
        } else if target_top && !hud_top {
            let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, base);
        }
        let mut prev = GetWindow(root, GW_HWNDPREV).ok();
        let mut steps = 0usize;
        while let Some(p) = prev {
            if p.is_invalid() || steps >= 2048 {
                break;
            }
            steps += 1;
            if p == h {
                prev = GetWindow(p, GW_HWNDPREV).ok();
                continue;
            }
            if !target_top && is_topmost(p) {
                let _ = SetWindowPos(h, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
                return SetWindowPos(h, Some(HWND_TOP), 0, 0, 0, 0, flags).is_ok();
            }
            if SetWindowPos(h, Some(p), 0, 0, 0, 0, flags).is_ok() {
                if !target_top && is_topmost(h) {
                    let _ = SetWindowPos(h, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
                }
                return true;
            }
            // UIPI or transient failure inserting after `p`: refuse to jump above `p` if it covers the HUD.
            if opaque_bounds(p).is_some_and(|r| rects_intersect(r, bounds)) {
                return false;
            }
            prev = GetWindow(p, GW_HWNDPREV).ok();
        }
        let band_top = if target_top { HWND_TOPMOST } else { HWND_TOP };
        SetWindowPos(h, Some(band_top), 0, 0, 0, 0, flags).is_ok()
    }
}

/// Show a mark. Never blocks: the newest mark replaces one not drawn yet.
pub fn show(m: Mark) {
    let Some(hud) = HUD.get() else { return };
    if !hud.offscreen && !on_screen(&m) {
        let mut s = hud.status.lock().unwrap();
        s.marks += 1;
        s.offscreen += 1;
        s.last = Some(m);
        return;
    }
    if !hud.offscreen && is_occluded(&m, current_hud_hwnd(hud)) {
        let mut s = hud.status.lock().unwrap();
        s.marks += 1;
        s.occluded += 1;
        s.last = Some(m);
        if !s.shown {
            s.hidden_for = Some("target is covered".into());
        }
        return;
    }
    *hud.pending.lock().unwrap() = Some(m);
    START.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("hud".into()).spawn(run) {
            crate::log!("hud: thread failed: {e}");
        }
    });
    post(hud);
}

fn post(hud: &Hud) {
    let t = hud.thread.load(Ordering::SeqCst);
    if t != 0 {
        unsafe {
            let _ = PostThreadMessageW(t, WM_MARK, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn status() -> Value {
    let Some(hud) = HUD.get() else { return json!({"enabled": false}) };
    let s = hud.status.lock().unwrap().clone();
    json!({
        "enabled": true,
        "hwnd": match hud.window.load(Ordering::SeqCst) { 0 => String::new(), h => format!("{h:x}") },
        "shown": s.shown,
        "hidden_for": s.hidden_for,
        "marks": s.marks,
        "offscreen": s.offscreen,
        "occluded": s.occluded,
        "last": s.last.map(|m| json!({
            "point": m.point.map(|p| [p.0, p.1]),
            "rect": m.rect.map(|r| [r.0, r.1, r.2, r.3]),
            "click": m.click,
        })),
        "bounds": s.bounds,
    })
}

fn game_stem(s: &str) -> &str {
    let base = s.rsplit(['\\', '/']).next().unwrap_or(s).trim();
    if base.len() > 4 && base.as_bytes()[base.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &base[..base.len() - 4]
    } else {
        base
    }
}

/// True when `exe` (filename, path, or bare stem) matches any configured game in `games`.
pub fn matches_game(exe: &str, games: &[String]) -> bool {
    let stem = game_stem(exe);
    !stem.is_empty() && games.iter().any(|g| game_stem(g).eq_ignore_ascii_case(stem))
}

/// First process name in `procs` matching `games` (testable pure helper).
pub fn running_game_in<I, S>(procs: I, games: &[String]) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    if games.is_empty() {
        return None;
    }
    for p in procs {
        let s = p.as_ref();
        if matches_game(s, games) {
            return Some(s.rsplit(['\\', '/']).next().unwrap_or(s).to_ascii_lowercase());
        }
    }
    None
}

/// Any configured game process currently alive on the system (even if windowed/alt-tabbed/minimized).
/// Uses Toolhelp process snapshot without opening handles to the game process.
pub fn running_game(games: &[String]) -> Option<String> {
    running_game_in(crate::win::running_processes().into_iter().map(|(_, n)| n), games)
}

/// Why the HUD must stay hidden, if it must: a listed game or any full-screen app in front, or
/// nobody can see the screen. `quns` is SHQueryUserNotificationState.
pub fn hide_reason(fg_exe: &str, quns: i32, games: &[String]) -> Option<String> {
    if matches_game(fg_exe, games) {
        return Some(format!("{} is in front", fg_exe.to_lowercase()));
    }
    match quns {
        1 => Some("the screen is locked".into()),
        2..=4 => Some("a full-screen app is in front".into()),
        _ => None,
    }
}

/// Why actions on the user's visible desktop should avoid showing anything or risking focus now:
/// a listed game or any full-screen app is in front, or the screen is locked.
pub fn foreground_blocker(games: &[String]) -> Option<String> {
    let fg = unsafe { GetForegroundWindow() };
    let exe = if fg.is_invalid() { String::new() } else { crate::win::exe_name(&crate::win::process_path(crate::win::pid_of(fg))) };
    let quns = unsafe { SHQueryUserNotificationState() }.map_or(5, |q| q.0);
    hide_reason(&exe, quns, games)
}

/// Why background worker concurrency and network bursts should throttle down: a full-screen app owns
/// the screen, or a configured game process is running anywhere (including borderless alt-tabbed).
pub fn resource_cap_reason(games: &[String]) -> Option<String> {
    foreground_blocker(games).or_else(|| running_game(games).map(|g| format!("{g} is running")))
}

fn hidden_now(hud: &Hud) -> Option<String> {
    foreground_blocker(&hud.games)
}

struct Running {
    anim: Anim,
    mark: Mark,
    target: Option<HWND>,
    start: Instant,
    bounds: [i32; 4],
    alpha: u8,
    painted: bool,
    was_moving: bool,
}

#[derive(Clone, Copy)]
struct LastMark {
    point: (f32, f32),
    target: Option<isize>,
    at: Instant,
}

thread_local! {
    static WINDOW: Cell<Option<HWND>> = const { Cell::new(None) };
    static RUN: RefCell<Option<Running>> = const { RefCell::new(None) };
    static LAST: RefCell<Option<LastMark>> = const { RefCell::new(None) };
}

const CLASS: windows::core::PCWSTR = w!("cua-mcp-hud");

/// The HUD thread: waits for marks; owns the window while one is on screen.
fn run() {
    let Some(hud) = HUD.get() else { return };
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(hud_proc), hInstance: inst.into(), lpszClassName: CLASS, ..Default::default() };
        RegisterClassW(&wc);
        let mut msg = MSG::default();
        // Create the message queue before telling anyone where to post.
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        hud.thread.store(GetCurrentThreadId(), Ordering::SeqCst);
        // A mark may have come before the queue existed.
        post(hud);
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd.is_invalid() && msg.message == WM_MARK {
                on_mark();
                continue;
            }
            DispatchMessageW(&msg);
        }
    }
}

/// The HUD window, created on first use after the last one was destroyed.
fn window(hud: &Hud) -> Option<HWND> {
    if let Some(h) = WINDOW.get() {
        return Some(h);
    }
    let inst = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let h = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            CLASS,
            w!("cua-mcp HUD"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(inst.into()),
            None,
        )
    };
    match h {
        Ok(h) => {
            WINDOW.set(Some(h));
            hud.window.store(h.0 as isize, Ordering::SeqCst);
            Some(h)
        }
        Err(e) => {
            crate::log!("hud: window failed: {e}");
            None
        }
    }
}

unsafe extern "system" fn hud_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER if wp.0 == TIMER => {
            on_tick(h);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// DPI scale (DPI / 96) of the monitor nearest to a screen point.
pub fn monitor_scale(x: i32, y: i32) -> f32 {
    unsafe {
        let m = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let (mut dx, mut dy) = (0u32, 0u32);
        if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 { dx as f32 / 96.0 } else { 1.0 }
    }
}

fn on_mark() {
    let Some(hud) = HUD.get() else { return };
    let Some(m) = hud.pending.lock().unwrap().take() else { return };
    {
        let mut s = hud.status.lock().unwrap();
        s.marks += 1;
        s.last = Some(m);
    }
    if let Some(why) = hidden_now(hud) {
        stop(Some(why));
        return;
    }
    if !hud.offscreen && is_occluded(&m, WINDOW.get()) {
        hud.status.lock().unwrap().occluded += 1;
        stop(Some("target is covered".into()));
        return;
    }
    let target = target_hwnd(m.target);
    if m.target.is_some() && target.is_none() {
        stop(None);
        return;
    }
    let Some(h) = window(hud) else { return };
    let to = m.point.map(|(x, y)| (x as f32, y as f32));
    // Glide from where the ghost cursor is now on the same target window.
    let now = RUN.with(|r| {
        r.borrow()
            .as_ref()
            .filter(|run| run.mark.target == m.target)
            .and_then(|run| paint::frame_at(&run.anim, run.start.elapsed().as_millis() as u64))
            .and_then(|(s, _)| s.cursor)
    });
    let rest = LAST
        .with(|l| *l.borrow())
        .filter(|last| last.target == m.target && last.at.elapsed() < GLIDE_WINDOW)
        .map(|last| last.point);
    let from = now.or(rest).filter(|p| to.is_some_and(|t| dist(*p, t) <= GLIDE_MAX && dist(*p, t) >= 1.0));
    let anchor = to.or(m.rect.map(|r| ((r.0 + r.2 / 2) as f32, (r.1 + r.3 / 2) as f32)));
    let scale = anchor.map_or(1.0, |(x, y)| monitor_scale(x as i32, y as i32));
    let mut anim = Anim {
        from,
        to,
        rect: m.rect.map(|(x, y, w, ht)| [x as f32, y as f32, (x + w) as f32, (y + ht) as f32]),
        click: m.click,
        scale,
    };
    let Some(bounds) = paint::bounds(&mut anim) else {
        stop(None);
        return;
    };
    if let Some(t) = to {
        LAST.with(|l| *l.borrow_mut() = Some(LastMark { point: t, target: m.target, at: Instant::now() }));
    }
    RUN.with(|r| {
        *r.borrow_mut() = Some(Running { anim, mark: m, target, start: Instant::now(), bounds, alpha: 0, painted: false, was_moving: false });
    });
    unsafe {
        SetTimer(Some(h), TIMER, FRAME_MS, None);
    }
    draw(h, hud);
}

fn on_tick(h: HWND) {
    let Some(hud) = HUD.get() else { return };
    if let Some(why) = hidden_now(hud) {
        stop(Some(why));
        return;
    }
    let covered = !hud.offscreen
        && RUN.with(|r| r.borrow().as_ref().is_some_and(|run| is_occluded(&run.mark, Some(h))));
    if covered {
        stop(Some("target is covered".into()));
        return;
    }
    draw(h, hud);
}

/// What to put on screen at this tick: a new picture, or only a new opacity.
enum Paint {
    Frame(Canvas, [i32; 4], u8),
    Fade(u8),
    Keep,
}

fn draw(h: HWND, hud: &Hud) {
    let step = RUN.with(|r| {
        let mut r = r.borrow_mut();
        let run = r.as_mut()?;
        let t = run.start.elapsed().as_millis() as u64;
        let (scene, alpha) = paint::frame_at(&run.anim, t)?;
        let moving = paint::moving(&run.anim, t);
        let repaint = moving || run.was_moving || !run.painted;
        let faded = alpha != run.alpha;
        run.was_moving = moving;
        run.painted = true;
        run.alpha = alpha;
        let b = run.bounds;
        let target = run.target;
        let paint = if repaint {
            Paint::Frame(paint::render(&scene.translated(-b[0] as f32, -b[1] as f32), b[2] - b[0], b[3] - b[1], &hud.style), b, alpha)
        } else if faded {
            Paint::Fade(alpha)
        } else {
            Paint::Keep
        };
        Some((paint, target, b))
    });
    let Some((paint, target, bounds)) = step else {
        stop(None);
        return;
    };
    let shown = match paint {
        Paint::Frame(c, b, alpha) => present(h, &c, b[0], b[1], alpha).map(|()| Some(b)),
        Paint::Fade(alpha) => fade(h, alpha).map(|()| None),
        Paint::Keep => Ok(None),
    };
    match shown {
        Ok(b) => {
            let need_show = !unsafe { IsWindowVisible(h) }.as_bool();
            if !place_above_target(h, target, bounds, need_show) {
                stop(Some("target is covered".into()));
                return;
            }
            let mut s = hud.status.lock().unwrap();
            s.shown = true;
            s.hidden_for = None;
            if b.is_some() {
                s.bounds = b;
            }
        }
        Err(e) => {
            crate::log!("hud: {e}");
            stop(None);
        }
    }
}

fn blend(alpha: u8) -> BLENDFUNCTION {
    BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 }
}

/// Put a frame on screen at (x, y), physical pixels.
fn present(h: HWND, c: &Canvas, x: i32, y: i32, alpha: u8) -> Result<(), String> {
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: c.w,
                biHeight: -c.h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let r = match CreateDIBSection(Some(mem), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bmp) => {
                std::ptr::copy_nonoverlapping(c.px.as_ptr(), bits as *mut u8, c.px.len());
                let old = SelectObject(mem, bmp.into());
                let (dst, size, src) = (POINT { x, y }, SIZE { cx: c.w, cy: c.h }, POINT { x: 0, y: 0 });
                let b = blend(alpha);
                let r = UpdateLayeredWindow(h, Some(screen), Some(&dst), Some(&size), Some(mem), Some(&src), COLORREF(0), Some(&b), ULW_ALPHA);
                SelectObject(mem, old);
                let _ = DeleteObject(bmp.into());
                r.map_err(|e| format!("draw: {e}"))
            }
            Err(e) => Err(format!("bitmap: {e}")),
        };
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        r
    }
}

fn fade(h: HWND, alpha: u8) -> Result<(), String> {
    let b = blend(alpha);
    unsafe { UpdateLayeredWindow(h, None, None, None, None, None, COLORREF(0), Some(&b), ULW_ALPHA) }.map_err(|e| format!("fade: {e}"))
}

/// End the mark on screen: the window goes away with its surface (no GPU memory while idle).
fn stop(why: Option<String>) {
    RUN.with(|r| *r.borrow_mut() = None);
    if let Some(h) = WINDOW.take() {
        unsafe {
            let _ = KillTimer(Some(h), TIMER);
            let _ = DestroyWindow(h);
        }
    }
    if let Some(hud) = HUD.get() {
        hud.window.store(0, Ordering::SeqCst);
        let mut s = hud.status.lock().unwrap();
        s.shown = false;
        if why.is_some() {
            s.hidden_for = why;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn games() -> Vec<String> {
        vec!["dota2.exe".into(), "cs2.exe".into()]
    }

    #[test]
    fn listed_games_in_front_hide_the_hud() {
        assert_eq!(hide_reason("Dota2.exe", 5, &games()).as_deref(), Some("dota2.exe is in front"));
        assert!(hide_reason("cs2.exe", 5, &games()).is_some());
        assert_eq!(hide_reason("chrome.exe", 5, &games()), None);
        assert_eq!(hide_reason("", 5, &games()), None);
    }

    #[test]
    fn full_screen_apps_and_a_locked_screen_hide_the_hud() {
        for q in [2, 3, 4] {
            assert_eq!(hide_reason("game.exe", q, &games()).as_deref(), Some("a full-screen app is in front"), "QUNS {q}");
        }
        assert!(hide_reason("explorer.exe", 1, &games()).is_some());
        for q in [5, 6, 7] {
            assert_eq!(hide_reason("explorer.exe", q, &games()), None, "QUNS {q}");
        }
    }

    #[test]
    fn calls_are_no_ops_until_init() {
        // This test binary never calls init.
        assert!(!enabled());
        show(Mark { point: Some((1, 1)), rect: None, click: true, target: None });
        assert_eq!(status(), json!({"enabled": false}));
    }

    #[test]
    fn rect_coverage_handles_full_partial_and_multi_window_occlusion() {
        let box_r = [100, 100, 300, 200];
        assert!(!is_rect_covered(box_r, &[]));
        assert!(!is_rect_covered(box_r, &[[0, 0, 50, 50]]));
        assert!(is_rect_covered(box_r, &[[50, 50, 400, 300]]));
        // Two side-by-side windows whose union covers the whole target rect.
        assert!(is_rect_covered(box_r, &[[0, 0, 200, 300], [200, 0, 400, 300]]));
        // Two windows leaving a 10px exposed gap in the middle -> not fully covered.
        assert!(!is_rect_covered(box_r, &[[0, 0, 195, 300], [205, 0, 400, 300]]));
        // Four quadrants covering the entire box.
        assert!(is_rect_covered(
            box_r,
            &[[0, 0, 200, 150], [200, 0, 400, 150], [0, 150, 200, 300], [200, 150, 400, 300]],
        ));
    }

    #[test]
    fn mark_coverage_checks_both_rect_and_point() {
        let m = Mark { point: Some((150, 150)), rect: Some((100, 100, 200, 100)), click: true, target: Some(1) };
        assert!(mark_covered_by(&m, &[[0, 0, 400, 400]]));
        // Covers only the point, leaves part of the rect exposed -> visible on the exposed slice.
        assert!(!mark_covered_by(&m, &[[140, 140, 160, 160]]));
        let pt_only = Mark { point: Some((150, 150)), rect: None, click: true, target: Some(1) };
        assert!(mark_covered_by(&pt_only, &[[140, 140, 160, 160]]));
        assert!(!mark_covered_by(&pt_only, &[[0, 0, 140, 140]]));
    }

    #[test]
    fn live_win32_occlusion_and_target_bound_zorder() {
        use windows::Win32::System::StationsAndDesktops::{CloseDesktop, DESKTOP_CONTROL_FLAGS, HDESK, OpenDesktopW, SetThreadDesktop};
        // A desktop nobody sees: the test windows never reach the user's screen and nothing else covers them.
        let name = format!("cua-test-hud-{}", std::process::id());
        crate::win::hidden_desktop(&name).unwrap();
        let d = unsafe { OpenDesktopW(&windows::core::HSTRING::from(name.as_str()), DESKTOP_CONTROL_FLAGS(0), false, 0x1000_0000) }.expect("open the test desktop");
        let raw = d.0 as usize;
        let run = std::thread::spawn(move || {
            unsafe { SetThreadDesktop(HDESK(raw as *mut core::ffi::c_void)) }.expect("move to the test desktop");
            occlusion_and_target_bound_zorder();
        })
        .join();
        unsafe {
            let _ = CloseDesktop(d);
        }
        if let Err(panic) = run {
            std::panic::resume_unwind(panic);
        }
    }

    fn occlusion_and_target_bound_zorder() {
        use windows::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WS_VISIBLE};
        let inst = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
        let make_win = |ex, x, y, w, h| unsafe {
            CreateWindowExW(ex, w!("STATIC"), w!(""), WS_POPUP | WS_VISIBLE, x, y, w, h, None, None, Some(inst.into()), None)
                .expect("create test window")
        };
        let target = make_win(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, 200, 200, 400, 300);
        let cover = make_win(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, 150, 150, 500, 400);
        let hud = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                200,
                200,
                50,
                50,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .expect("create test hud")
        };
        unsafe {
            // Ensure cover is strictly above target.
            let _ = SetWindowPos(target, Some(cover), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }

        let mark = Mark {
            point: Some((400, 350)),
            rect: Some((300, 300, 200, 100)),
            click: true,
            target: Some(target.0 as isize),
        };
        assert!(is_occluded(&mark, Some(hud)), "fully covered target must be detected as occluded");

        // Shrink cover so it covers only the left half (150..350); right half of mark (350..500) is exposed.
        unsafe {
            let _ = SetWindowPos(cover, Some(HWND_TOP), 150, 150, 200, 400, SWP_NOACTIVATE);
            let _ = SetWindowPos(target, Some(cover), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        assert!(!is_occluded(&mark, Some(hud)), "partially exposed mark must not be reported as fully occluded");

        assert!(place_above_target(hud, Some(target), [300, 300, 500, 400], true));
        assert!(!is_topmost(hud), "HUD over normal target must not be WS_EX_TOPMOST");
        assert_eq!(
            unsafe { GetWindow(target, GW_HWNDPREV) }.ok(),
            Some(hud),
            "HUD must sit immediately above target in Z-order"
        );
        // Walk upward from HUD to confirm cover remains strictly above HUD.
        let mut above = false;
        let mut cur = unsafe { GetWindow(hud, GW_HWNDPREV) }.ok();
        let mut steps = 0;
        while let Some(w) = cur {
            if w.is_invalid() || steps > 2048 {
                break;
            }
            if w == cover {
                above = true;
                break;
            }
            steps += 1;
            cur = unsafe { GetWindow(w, GW_HWNDPREV) }.ok();
        }
        assert!(above, "covering window must stay strictly above HUD in Z-order");

        // Promote target to topmost -> HUD matches topmost band; demote target -> HUD demotes back.
        unsafe {
            let _ = SetWindowPos(target, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        assert!(place_above_target(hud, Some(target), [300, 300, 500, 400], false));
        assert!(is_topmost(hud), "HUD over topmost target should enter topmost band");
        unsafe {
            let _ = SetWindowPos(target, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        assert!(place_above_target(hud, Some(target), [300, 300, 500, 400], false));
        assert!(!is_topmost(hud), "HUD must demote back out of topmost band when target is normal");

        unsafe {
            let _ = DestroyWindow(hud);
            let _ = DestroyWindow(cover);
            let _ = DestroyWindow(target);
        }
    }

    #[test]
    fn unicode_game_stems_without_extensions_are_safe_to_match() {
        let games = vec!["Игра2".into(), "星空".into()];
        assert!(matches_game(r"C:\Игры\Игра2.ExE", &games));
        assert!(matches_game("星空", &games));
        assert!(!matches_game("Игра3", &games));
        assert_eq!(running_game_in(["Игра3", "Игра2.exe"], &games).as_deref(), Some("Игра2.exe"));
    }

    #[test]
    fn background_and_stem_game_matching_catches_windowed_alt_tabbed_games() {
        let games = vec!["dota2.exe".to_string(), "cs2".to_string()];
        assert!(matches_game("dota2.exe", &games));
        assert!(matches_game("DOTA2", &games));
        assert!(matches_game(r"C:\Steam\steamapps\common\dota 2 beta\game\bin\win64\dota2.exe", &games));
        assert!(matches_game("cs2.exe", &games));
        assert!(!matches_game("chrome.exe", &games));
        assert!(!matches_game("dota2_helper.exe", &games));
        assert!(!matches_game("", &games));

        assert_eq!(
            running_game_in(["explorer.exe", "chrome.exe", "Dota2.exe"], &games),
            Some("dota2.exe".to_string())
        );
        assert_eq!(running_game_in(["explorer.exe", "chrome.exe"], &games), None);
        assert_eq!(hide_reason("dota2", 5, &games), Some("dota2 is in front".to_string()));
    }
}

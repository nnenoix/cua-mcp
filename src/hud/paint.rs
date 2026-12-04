//! HUD frames: a small rasterizer into premultiplied BGRA (the format UpdateLayeredWindow takes)
//! and the animation timeline. Pure code, no Win32.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
        Color { r, g, b, a }
    }

    fn with_alpha(self, a: f32) -> Color {
        Color { a: (self.a as f32 * a.clamp(0.0, 1.0)).round() as u8, ..self }
    }
}

/// Colors of the HUD. Not approved by the user yet; `cua-bench hudshots` renders the variants.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    /// Element box border and click ripple.
    pub accent: Color,
    /// Element box fill.
    pub fill: Color,
    pub cursor: Color,
    pub outline: Color,
    pub shadow: Color,
}

pub const STYLES: [(&str, Style); 3] = [
    (
        "blue",
        Style {
            accent: Color::rgba(59, 130, 246, 235),
            fill: Color::rgba(59, 130, 246, 30),
            cursor: Color::rgba(255, 255, 255, 240),
            outline: Color::rgba(30, 41, 59, 240),
            shadow: Color::rgba(0, 0, 0, 70),
        },
    ),
    (
        "violet",
        Style {
            accent: Color::rgba(139, 92, 246, 235),
            fill: Color::rgba(139, 92, 246, 28),
            cursor: Color::rgba(250, 245, 255, 240),
            outline: Color::rgba(46, 16, 101, 240),
            shadow: Color::rgba(0, 0, 0, 70),
        },
    ),
    (
        "amber",
        Style {
            accent: Color::rgba(245, 158, 11, 235),
            fill: Color::rgba(245, 158, 11, 26),
            cursor: Color::rgba(28, 25, 23, 235),
            outline: Color::rgba(255, 251, 235, 240),
            shadow: Color::rgba(0, 0, 0, 60),
        },
    ),
];

/// The style used when none (or an unknown one) is configured.
pub const DEFAULT_STYLE: &str = "violet";

pub fn style(name: &str) -> Style {
    let find = |n: &str| STYLES.iter().find(|(s, _)| s.eq_ignore_ascii_case(n)).map(|(_, st)| *st);
    find(name).or_else(|| find(DEFAULT_STYLE)).unwrap_or(STYLES[0].1)
}

pub struct Canvas {
    pub w: i32,
    pub h: i32,
    /// Premultiplied BGRA, top-down rows.
    pub px: Vec<u8>,
}

impl Canvas {
    pub fn new(w: i32, h: i32) -> Canvas {
        Canvas { w, h, px: vec![0; (w.max(0) as usize) * (h.max(0) as usize) * 4] }
    }

    pub fn pixel(&self, x: i32, y: i32) -> [u8; 4] {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return [0; 4];
        }
        let i = ((y * self.w + x) * 4) as usize;
        [self.px[i], self.px[i + 1], self.px[i + 2], self.px[i + 3]]
    }

    /// Source-over of a straight-alpha color covering `coverage` (0..=1) of the pixel.
    fn blend(&mut self, x: i32, y: i32, c: Color, coverage: f32) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h || coverage <= 0.0 {
            return;
        }
        let a = c.a as f32 / 255.0 * coverage.min(1.0);
        let inv = 1.0 - a;
        let i = ((y * self.w + x) * 4) as usize;
        let p = &mut self.px[i..i + 4];
        p[0] = (c.b as f32 * a + p[0] as f32 * inv).round() as u8;
        p[1] = (c.g as f32 * a + p[1] as f32 * inv).round() as u8;
        p[2] = (c.r as f32 * a + p[2] as f32 * inv).round() as u8;
        p[3] = (255.0 * a + p[3] as f32 * inv).round() as u8;
    }

    /// Axis-aligned rectangle with anti-aliased fractional edges.
    pub fn fill_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, c: Color) {
        for y in (y0.floor() as i32).max(0)..(y1.ceil() as i32).min(self.h) {
            let cy = overlap(y as f32, y as f32 + 1.0, y0, y1);
            for x in (x0.floor() as i32).max(0)..(x1.ceil() as i32).min(self.w) {
                self.blend(x, y, c, cy * overlap(x as f32, x as f32 + 1.0, x0, x1));
            }
        }
    }

    /// Rectangle outline of thickness `t`, drawn inside the given bounds.
    pub fn stroke_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, t: f32, c: Color) {
        self.fill_rect(x0, y0, x1, y0 + t, c);
        self.fill_rect(x0, y1 - t, x1, y1, c);
        self.fill_rect(x0, y0 + t, x0 + t, y1 - t, c);
        self.fill_rect(x1 - t, y0 + t, x1, y1 - t, c);
    }

    /// Even-odd polygon, 4x4 supersampled.
    pub fn fill_polygon(&mut self, pts: &[(f32, f32)], c: Color) {
        if pts.len() < 3 {
            return;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &(x, y) in pts {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
        for y in (y0.floor() as i32).max(0)..(y1.ceil() as i32).min(self.h) {
            for x in (x0.floor() as i32).max(0)..(x1.ceil() as i32).min(self.w) {
                let mut hits = 0;
                for sy in 0..4 {
                    for sx in 0..4 {
                        let (px, py) = (x as f32 + (sx as f32 + 0.5) / 4.0, y as f32 + (sy as f32 + 0.5) / 4.0);
                        if inside(pts, px, py) {
                            hits += 1;
                        }
                    }
                }
                self.blend(x, y, c, hits as f32 / 16.0);
            }
        }
    }

    /// Anti-aliased circle outline of radius `r` and thickness `t`.
    pub fn ring(&mut self, cx: f32, cy: f32, r: f32, t: f32, c: Color) {
        let reach = r + t;
        for y in ((cy - reach).floor() as i32).max(0)..((cy + reach).ceil() as i32).min(self.h) {
            for x in ((cx - reach).floor() as i32).max(0)..((cx + reach).ceil() as i32).min(self.w) {
                let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                self.blend(x, y, c, (t / 2.0 + 0.5 - (d - r).abs()).clamp(0.0, 1.0));
            }
        }
    }
}

fn overlap(a0: f32, a1: f32, b0: f32, b1: f32) -> f32 {
    (a1.min(b1) - a0.max(b0)).max(0.0)
}

fn inside(pts: &[(f32, f32)], x: f32, y: f32) -> bool {
    let mut odd = false;
    let mut j = pts.len() - 1;
    for i in 0..pts.len() {
        let ((xi, yi), (xj, yj)) = (pts[i], pts[j]);
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            odd = !odd;
        }
        j = i;
    }
    odd
}

/// Arrow pointer at 96 DPI, tip at the origin.
const ARROW: [(f32, f32); 7] = [(0.0, 0.0), (0.0, 17.0), (4.0, 13.0), (7.5, 20.0), (10.0, 18.8), (6.6, 12.0), (12.0, 12.0)];

/// Room around the pointer tip that the arrow, its outline and the ripple need (96 DPI px).
pub const CURSOR_REACH: f32 = 24.0;

/// What one frame shows, in the coordinates of the canvas it is drawn on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scene {
    /// Element box: x0, y0, x1, y1.
    pub rect: Option<[f32; 4]>,
    pub cursor: Option<(f32, f32)>,
    /// Click ripple progress 0..1 around the cursor tip.
    pub ripple: Option<f32>,
    /// Monitor scale (DPI / 96).
    pub scale: f32,
}

impl Scene {
    pub fn translated(&self, dx: f32, dy: f32) -> Scene {
        Scene {
            rect: self.rect.map(|[a, b, c, d]| [a + dx, b + dy, c + dx, d + dy]),
            cursor: self.cursor.map(|(x, y)| (x + dx, y + dy)),
            ..*self
        }
    }
}

pub fn render(s: &Scene, w: i32, h: i32, st: &Style) -> Canvas {
    let mut c = Canvas::new(w, h);
    let k = s.scale.max(0.5);
    if let Some([x0, y0, x1, y1]) = s.rect {
        let t = (2.0 * k).round().max(1.0);
        c.fill_rect(x0, y0, x1, y1, st.fill);
        c.stroke_rect(x0 - t, y0 - t, x1 + t, y1 + t, t, st.accent);
    }
    if let (Some((px, py)), Some(p)) = (s.cursor, s.ripple) {
        c.ring(px, py, (4.0 + 16.0 * p) * k, 2.0 * k, st.accent.with_alpha(1.0 - p));
    }
    if let Some((px, py)) = s.cursor {
        let at = |dx: f32, dy: f32| ARROW.iter().map(|&(x, y)| (px + dx + x * k, py + dy + y * k)).collect::<Vec<_>>();
        c.fill_polygon(&at(1.5 * k, 1.5 * k), st.shadow);
        let o = k.max(1.0);
        for (dx, dy) in [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0), (-1.0, -1.0), (1.0, 1.0), (-1.0, 1.0), (1.0, -1.0)] {
            c.fill_polygon(&at(dx * o, dy * o), st.outline);
        }
        c.fill_polygon(&at(0.0, 0.0), st.cursor);
    }
    c
}

pub const GLIDE_MS: u64 = 160;
pub const RIPPLE_MS: u64 = 320;
pub const HOLD_MS: u64 = 1100;
pub const FADE_MS: u64 = 450;

/// One mark on screen, in screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anim {
    /// Where the ghost cursor was before (it glides from there).
    pub from: Option<(f32, f32)>,
    pub to: Option<(f32, f32)>,
    pub rect: Option<[f32; 4]>,
    pub click: bool,
    pub scale: f32,
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// The scene and window opacity `t` ms into the animation; None once it is over.
pub fn frame_at(a: &Anim, t: u64) -> Option<(Scene, u8)> {
    if t >= HOLD_MS + FADE_MS {
        return None;
    }
    let cursor = a.to.map(|(x, y)| match a.from {
        Some((fx, fy)) if t < GLIDE_MS => {
            let e = ease_out(t as f32 / GLIDE_MS as f32);
            (fx + (x - fx) * e, fy + (y - fy) * e)
        }
        _ => (x, y),
    });
    let ripple = (a.click && a.to.is_some() && (GLIDE_MS..GLIDE_MS + RIPPLE_MS).contains(&t))
        .then(|| (t - GLIDE_MS) as f32 / RIPPLE_MS as f32);
    let alpha = if t < HOLD_MS { 255 } else { (255.0 * (1.0 - (t - HOLD_MS) as f32 / FADE_MS as f32)).round() as u8 };
    Some((Scene { rect: a.rect, cursor, ripple, scale: a.scale }, alpha))
}

/// True while frames still change by drawing (not just by opacity).
pub fn moving(a: &Anim, t: u64) -> bool {
    (a.from.is_some() && a.to.is_some() && t < GLIDE_MS) || (a.click && a.to.is_some() && t < GLIDE_MS + RIPPLE_MS)
}

/// Largest window the HUD draws into (pixels); bigger boxes drop the glide, then the element box.
pub const MAX_AREA: i64 = 2_000_000;

/// Screen box (x0, y0, x1, y1) the animation needs, shrinking it to fit MAX_AREA.
pub fn bounds(a: &mut Anim) -> Option<[i32; 4]> {
    let raw = |a: &Anim| -> Option<[f32; 4]> {
        let k = a.scale.max(0.5);
        let reach = CURSOR_REACH * k;
        let mut b: Option<[f32; 4]> = None;
        let mut add = |r: [f32; 4]| {
            b = Some(match b {
                None => r,
                Some(o) => [o[0].min(r[0]), o[1].min(r[1]), o[2].max(r[2]), o[3].max(r[3])],
            })
        };
        if let Some([x0, y0, x1, y1]) = a.rect {
            let m = 4.0 * k;
            add([x0 - m, y0 - m, x1 + m, y1 + m]);
        }
        for (x, y) in a.to.into_iter().chain(a.from) {
            add([x - reach, y - reach, x + reach, y + reach]);
        }
        b
    };
    let area = |b: &[f32; 4]| ((b[2] - b[0]) as i64) * ((b[3] - b[1]) as i64);
    let mut b = raw(a)?;
    if area(&b) > MAX_AREA && a.from.is_some() {
        a.from = None;
        b = raw(a)?;
    }
    if area(&b) > MAX_AREA && a.rect.is_some() {
        a.rect = None;
        b = raw(a)?;
    }
    (area(&b) <= MAX_AREA).then(|| [b[0].floor() as i32, b[1].floor() as i32, b[2].ceil() as i32, b[3].ceil() as i32])
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Color = Color::rgba(255, 0, 0, 255);

    #[test]
    fn rect_fill_is_premultiplied_and_clipped() {
        let mut c = Canvas::new(10, 10);
        c.fill_rect(2.0, 2.0, 5.0, 5.0, Color::rgba(255, 0, 0, 128));
        assert_eq!(c.pixel(3, 3), [0, 0, 128, 128]);
        assert_eq!(c.pixel(6, 6), [0, 0, 0, 0]);
        c.fill_rect(-5.0, -5.0, 20.0, 1.0, RED);
        assert_eq!(c.pixel(9, 0), [0, 0, 255, 255]);
    }

    #[test]
    fn half_covered_pixels_get_half_alpha() {
        let mut c = Canvas::new(4, 1);
        c.fill_rect(0.5, 0.0, 2.0, 1.0, RED);
        assert_eq!(c.pixel(0, 0)[3], 128);
        assert_eq!(c.pixel(1, 0)[3], 255);
        assert_eq!(c.pixel(2, 0)[3], 0);
    }

    #[test]
    fn stroke_leaves_the_middle_empty() {
        let mut c = Canvas::new(20, 20);
        c.stroke_rect(2.0, 2.0, 18.0, 18.0, 2.0, RED);
        assert_eq!(c.pixel(2, 10)[3], 255);
        assert_eq!(c.pixel(17, 10)[3], 255);
        assert_eq!(c.pixel(10, 10)[3], 0);
    }

    #[test]
    fn polygon_covers_inside_and_antialiases_edges() {
        let mut c = Canvas::new(20, 20);
        c.fill_polygon(&[(0.0, 0.0), (16.0, 0.0), (0.0, 16.0)], RED);
        assert_eq!(c.pixel(2, 2)[3], 255);
        assert_eq!(c.pixel(15, 15)[3], 0);
        let edge = c.pixel(7, 8)[3];
        assert!(edge > 0 && edge < 255, "diagonal edge pixel alpha {edge}");
    }

    #[test]
    fn ring_is_hollow() {
        let mut c = Canvas::new(40, 40);
        c.ring(20.0, 20.0, 10.0, 2.0, RED);
        assert!(c.pixel(29, 19)[3] > 200 || c.pixel(30, 19)[3] > 200);
        assert_eq!(c.pixel(20, 20)[3], 0);
        assert_eq!(c.pixel(2, 2)[3], 0);
    }

    #[test]
    fn cursor_draws_at_its_tip() {
        let st = STYLES[0].1;
        let s = Scene { rect: None, cursor: Some((10.0, 10.0)), ripple: None, scale: 1.0 };
        let c = render(&s, 48, 48, &st);
        let body = c.pixel(13, 20);
        assert!(body[3] > 200, "body alpha {}", body[3]);
        assert!(body[0] > 200 && body[1] > 200 && body[2] > 200, "body is the light cursor color: {body:?}");
        assert_eq!(c.pixel(40, 10)[3], 0, "nothing far right of the arrow");
        assert_eq!(c.pixel(5, 40)[3], 0, "nothing below-left of the arrow");
    }

    #[test]
    fn element_box_has_a_border_outside_and_a_light_fill() {
        let st = STYLES[0].1;
        let s = Scene { rect: Some([10.0, 10.0, 30.0, 20.0]), cursor: None, ripple: None, scale: 1.0 };
        let c = render(&s, 40, 30, &st);
        assert!(c.pixel(9, 15)[3] > 200, "border just outside the left edge");
        let fill = c.pixel(20, 15)[3];
        assert!(fill > 0 && fill < 60, "fill alpha {fill}");
    }

    #[test]
    fn timeline_glides_ripples_holds_and_fades() {
        let a = Anim { from: Some((0.0, 0.0)), to: Some((100.0, 0.0)), rect: None, click: true, scale: 1.0 };
        let (s0, a0) = frame_at(&a, 0).unwrap();
        assert_eq!((s0.cursor, a0, s0.ripple), (Some((0.0, 0.0)), 255, None));
        let (mid, _) = frame_at(&a, GLIDE_MS / 2).unwrap();
        let x = mid.cursor.unwrap().0;
        assert!(x > 50.0 && x < 100.0, "ease-out is past halfway at half time: {x}");
        let (r, _) = frame_at(&a, GLIDE_MS + RIPPLE_MS / 2).unwrap();
        assert_eq!(r.cursor, Some((100.0, 0.0)));
        assert!((r.ripple.unwrap() - 0.5).abs() < 0.01);
        let (_, held) = frame_at(&a, HOLD_MS - 1).unwrap();
        assert_eq!(held, 255);
        let (_, fading) = frame_at(&a, HOLD_MS + FADE_MS / 2).unwrap();
        assert!(fading > 100 && fading < 160);
        assert!(frame_at(&a, HOLD_MS + FADE_MS).is_none());
        assert!(moving(&a, 10) && !moving(&a, GLIDE_MS + RIPPLE_MS));
    }

    #[test]
    fn hover_has_no_ripple_and_typing_has_no_cursor() {
        let hover = Anim { from: None, to: Some((5.0, 5.0)), rect: None, click: false, scale: 1.0 };
        assert!(frame_at(&hover, GLIDE_MS + 10).unwrap().0.ripple.is_none());
        let typing = Anim { from: None, to: None, rect: Some([0.0, 0.0, 10.0, 10.0]), click: false, scale: 1.0 };
        let (s, _) = frame_at(&typing, 200).unwrap();
        assert!(s.cursor.is_none() && s.ripple.is_none() && s.rect.is_some());
        assert!(!moving(&typing, 0), "a box alone does not animate");
    }

    #[test]
    fn bounds_cover_box_and_cursor_and_shrink_when_huge() {
        let mut a = Anim { from: None, to: Some((100.0, 100.0)), rect: Some([50.0, 80.0, 150.0, 120.0]), click: true, scale: 1.0 };
        assert_eq!(bounds(&mut a), Some([46, 76, 154, 124]));
        let mut far = Anim { from: Some((0.0, 0.0)), to: Some((3000.0, 2000.0)), rect: None, click: true, scale: 1.0 };
        let b = bounds(&mut far).unwrap();
        assert!(far.from.is_none(), "a long jump drops the glide");
        assert_eq!(b, [2976, 1976, 3024, 2024]);
        let mut pane = Anim { from: None, to: Some((10.0, 10.0)), rect: Some([0.0, 0.0, 3800.0, 2100.0]), click: true, scale: 1.0 };
        assert!(bounds(&mut pane).is_some());
        assert!(pane.rect.is_none(), "a full-screen element box is dropped");
        let mut nothing = Anim { from: None, to: None, rect: None, click: false, scale: 1.0 };
        assert_eq!(bounds(&mut nothing), None);
    }

    #[test]
    fn styles_are_found_by_name_with_a_default() {
        assert_eq!(style("AMBER"), STYLES[2].1);
        assert_eq!(style("nope"), style("violet"), "unknown names get the default, violet");
    }
}

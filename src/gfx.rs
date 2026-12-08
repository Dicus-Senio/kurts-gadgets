//! Drawing: the house palette, DPI-scaled fonts, and everything a gadget draws with.
//!
//! 1.4 (2026-12-05): Direct2D shapes and DirectWrite text (render.rs holds the device),
//! replacing GDI text + GDI+ shapes. The calls the gadgets make are unchanged.
//! Coordinates are real (device) pixels; s()/sf() turn 96-DPI pixels into real pixels.
//! Direct2D's pixel centres sit at +0.5, the same as GDI+'s PixelOffsetModeHalf that
//! 1.3 used, so every shape lands where it did before.

use std::sync::atomic::{AtomicU8, Ordering::SeqCst};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_POINT_2U, D2D_RECT_F, D2D_RECT_U, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW,
    D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
    D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, D2D1_ROUNDED_RECT, ID2D1Bitmap1, ID2D1Image,
    ID2D1PathGeometry1,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteFactory,
    IDWriteFontCollection, IDWriteTextFormat, IDWriteTextLayout,
};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, DEFAULT_CHARSET, FW_NORMAL, HFONT,
    OUT_DEFAULT_PRECIS,
};
use windows::core::{BOOL, PCWSTR, w};

use crate::render::{Ctx, rectf};
use crate::util::wide;

/// A point for lines and shapes.
pub type Pt = windows_numerics::Vector2;

// House palette (dark navy dashboard colours).
pub const BG: u32 = 0x0a0e27;
/// Panel fill. 2026-11-20: lightened from the house `#131938` so each widget stands
/// out from the strip (Kurt: "It's hard to see they are individual widgets").
pub const PANEL: u32 = 0x1c2454;
/// Empty part of the CPU core columns: a dark groove now that panels are lighter (was `#1a2148`).
pub const PANEL2: u32 = 0x10153a;
/// Empty part of horizontal bars (drives, RAM, page file, Wi-Fi signal): lighter than
/// the panel so the full width (= 100%) is visible. 2026-11-20: with the dark groove,
/// C: at 66% used read as "all the way across ... almost full" to Kurt.
pub const TRACK: u32 = 0x36427c;
pub const LINE: u32 = 0x243063;
pub const TEXT: u32 = 0xeef2fa;
pub const DIM: u32 = 0xcfd5eb;
pub const FAINT: u32 = 0xaeb6d3;
pub const GREEN: u32 = 0x4ade80;
pub const CYAN: u32 = 0x22d3ee;
pub const GOLD: u32 = 0xfbbf24;
pub const RED: u32 = 0xf87171;
pub const ORANGE: u32 = 0xfb923c;

/// Traffic-light colour for a "how much is used" value (Kurt, 2026-11-20: "I'm trying
/// to use this to get a quick glance if something is eating resources - so normal
/// color coding would be super helpful"): green below `warn`, orange up to `crit`,
/// red from `crit` up.
pub fn level(frac: f64, warn: f64, crit: f64) -> u32 {
    if frac >= crit {
        RED
    } else if frac >= warn {
        ORANGE
    } else {
        GREEN
    }
}

// The old 8GadgetPack colours for the CPU and Network panels (Kurt, 2026-11-20:
// "Kind of tired of the all green, all the time. Please incorporate these colors.").
// Values from his saved All CPU Meter / Network Meter settings.
pub const OLD_GREEN: u32 = 0x90ee90; // clock, adapter name, upload
pub const OLD_YELLOW: u32 = 0xfff62a; // CPU name, download
pub const OLD_BLUE: u32 = 0x87cefa; // RAM, network info rows
pub const OLD_GOLD: u32 = 0xffcc00; // page file
pub const OLD_ORANGE: u32 = 0xec7527; // firewall
/// One colour per core, repeating after 16 (the old meter's rainbow).
pub const CORE_COLORS: [u32; 16] = [
    0x90ee90, 0xfff62a, 0xfaba00, 0xec7527, 0xe5316c, 0xe2003b, 0xd7007a, 0xae3288, 0x894b94,
    0x5b5099, 0x4d61a8, 0x4d81a2, 0x4da0ae, 0x4db896, 0x64c566, 0x79b63e,
];

pub fn rr(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT { left, top, right, bottom }
}

// ---------------------------------------------------------------------------
// Text measuring mode (dev switch `--text=natural|gdi|classic`, for comparing).
// ---------------------------------------------------------------------------

/// 0 = DirectWrite natural (default), 1 = GDI classic, 2 = GDI natural.
pub static TEXT_MODE: AtomicU8 = AtomicU8::new(0);

fn measuring() -> DWRITE_MEASURING_MODE {
    DWRITE_MEASURING_MODE(TEXT_MODE.load(SeqCst) as i32)
}

/// A text layout measured the same way it will be drawn.
pub fn text_layout(dw: &IDWriteFactory, s: &[u16], fmt: &IDWriteTextFormat, maxw: f32, maxh: f32) -> Option<IDWriteTextLayout> {
    unsafe {
        match TEXT_MODE.load(SeqCst) {
            0 => dw.CreateTextLayout(s, fmt, maxw, maxh).ok(),
            m => dw.CreateGdiCompatibleTextLayout(s, fmt, maxw, maxh, 1.0, None, m == 2).ok(),
        }
    }
}

pub fn metrics(l: &IDWriteTextLayout) -> DWRITE_TEXT_METRICS {
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe {
        let _ = l.GetMetrics(&mut m);
    }
    m
}

// ---------------------------------------------------------------------------
// Fonts
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub enum F {
    Caps,     // 9 px semibold sans: panel labels
    Body,     // 11 px sans
    Small,    // 10 px sans
    Num,      // 11 px mono
    NumSmall, // 10 px mono
    NumMid,   // 14 px mono semibold
    NumBig,   // 24 px mono semibold
    DayBig,   // 26 px mono semibold: the calendar's big date (was 28; Kurt, 2026-11-21: "a tiny bit smaller")
    Tiny,     // 9 px sans: the clock face's place name
    NumTiny,  // 8 px mono: secondary numbers, e.g. a drive's "(66%)" (20% under NumSmall)
    SmallBold, // 10 px semibold sans: the calendar's weekday letters
    Weekday,   // 15 px sans: "Saturday" beside the calendar's big date
    Title,     // 12 px sans: the calendar's "November 2026"
}

/// (size in 96-DPI px, semibold?, monospace?) for each F, in order.
const FONT_TABLE: [(i32, bool, bool); 13] = [
    (9, true, false),
    (11, false, false),
    (10, false, false),
    (11, false, true),
    (10, false, true),
    (14, true, true),
    (24, true, true),
    (26, true, true),
    (9, false, false),
    (8, false, true),
    (10, true, false),
    (15, false, false),
    (12, false, false),
];

/// One DirectWrite text format per F at one DPI: single line, vertically centred,
/// cut with "..." when too long (what 1.3's DrawTextW flags did).
pub struct Fonts {
    pub dpi: u32,
    f: Vec<IDWriteTextFormat>,
}

impl Fonts {
    pub fn new(dw: &IDWriteFactory, dpi: u32, mono: &[u16]) -> Option<Self> {
        let sans = wide("Segoe UI");
        let mut f = Vec::with_capacity(FONT_TABLE.len());
        for (px, semibold, is_mono) in FONT_TABLE {
            // Same whole-pixel sizes as 1.3's GDI fonts.
            let size = ((px * dpi as i32 + 48) / 96) as f32;
            let weight = if semibold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
            f.push(single_line_format(dw, if is_mono { mono } else { &sans }, weight, size)?);
        }
        Some(Fonts { dpi, f })
    }

    pub fn get(&self, f: F) -> &IDWriteTextFormat {
        &self.f[f as usize]
    }
}

fn single_line_format(dw: &IDWriteFactory, face: &[u16], weight: DWRITE_FONT_WEIGHT, size: f32) -> Option<IDWriteTextFormat> {
    unsafe {
        let fmt = dw
            .CreateTextFormat(
                PCWSTR(face.as_ptr()),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )
            .ok()?;
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        if let Ok(sign) = dw.CreateEllipsisTrimmingSign(&fmt) {
            let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            let _ = fmt.SetTrimming(&trim, &sign);
        }
        Some(fmt)
    }
}

/// Segoe UI at 9 pt for ordinary window controls (the ZIP code box). Caller deletes it.
pub fn ui_font(dpi: u32) -> HFONT {
    let face = wide("Segoe UI");
    let h = (12 * dpi as i32 + 48) / 96;
    unsafe {
        CreateFontW(
            -h,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            PCWSTR(face.as_ptr()),
        )
    }
}

/// The house wants monospace numbers (JetBrains Mono style). Cascadia Mono ships with
/// Windows 11; Consolas is on every Windows, including servers.
pub fn pick_mono(dw: &IDWriteFactory) -> Vec<u16> {
    unsafe {
        let mut coll: Option<IDWriteFontCollection> = None;
        if dw.GetSystemFontCollection(&mut coll, false).is_ok() {
            if let Some(coll) = coll {
                for name in ["Cascadia Mono", "Consolas"] {
                    let w = wide(name);
                    let (mut idx, mut exists) = (0u32, BOOL(0));
                    if coll.FindFamilyName(PCWSTR(w.as_ptr()), &mut idx, &mut exists).is_ok() && exists.as_bool() {
                        return w;
                    }
                }
            }
        }
    }
    wide("Consolas")
}

// ---------------------------------------------------------------------------
// Layer: an off-screen picture drawn once and copied in on every frame (the clock
// face), so parts that never change cost almost nothing to show again.
// ---------------------------------------------------------------------------

pub struct Layer {
    bmp: ID2D1Bitmap1,
    pub w: i32,
    pub h: i32,
    pub dpi: u32,
    /// The drawing device it was made on (render.rs Device::epoch).
    epoch: u64,
}

impl Layer {
    /// Make a `w` x `h` picture on background `bg`, painted once by `paint`.
    pub fn new(g: &Gfx, w: i32, h: i32, bg: u32, paint: impl FnOnce(&Gfx)) -> Option<Layer> {
        if g.c.in_layer {
            return None; // pictures inside pictures aren't needed (and would share the layer context)
        }
        let bmp = g.c.dev.new_bitmap(w, h)?;
        let l = Layer { bmp, w, h, dpi: g.dpi, epoch: g.c.dev.epoch };
        l.paint(g, |lg| {
            lg.c.fill(rr(0, 0, w, h), bg);
            paint(lg);
        });
        Some(l)
    }

    /// Whether this picture can be shown as it is: same size, DPI and drawing device.
    pub fn fits(&self, g: &Gfx, w: i32, h: i32) -> bool {
        self.w == w && self.h == h && self.dpi == g.dpi && self.epoch == g.c.dev.epoch
    }

    pub fn blit(&self, g: &Gfx, x: i32, y: i32) {
        let dest = D2D_RECT_F { left: x as f32, top: y as f32, right: (x + self.w) as f32, bottom: (y + self.h) as f32 };
        unsafe {
            g.c.dc.DrawBitmap(&self.bmp, Some(&dest), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
        }
    }

    /// Draw onto the picture again (with the device's second context, so this works
    /// while a window frame is half drawn).
    fn paint(&self, g: &Gfx, f: impl FnOnce(&Gfx)) {
        let dev = g.c.dev;
        let lc = &dev.layer_ctx;
        unsafe {
            lc.SetTarget(&self.bmp);
            lc.BeginDraw();
        }
        let lg = Gfx {
            c: Ctx { fx: g.c.fx, dev, dc: lc, brush: &dev.layer_brush, in_layer: true },
            dpi: self.dpi,
            fonts: g.fonts,
        };
        f(&lg);
        unsafe {
            let r = lc.EndDraw(None, None);
            lc.SetTarget(None::<&ID2D1Image>);
            if let Err(e) = r {
                // D2DERR_RECREATE_TARGET: the device is gone; render.rs rebuilds it after this frame.
                if e.code().0 == 0x8899000C_u32 as i32 {
                    dev.lost.set(true);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// ScrollChart: a time-series graph kept as an off-screen picture, like a paper
// chart recorder. Each second the picture slides 1 px left and only the newest
// pixels are drawn (2026-11-20, Kurt: "trim it"). Before this, every graph (16 core
// lines + RAM/page, drives, network) was redrawn in full every second: 0.41% of the
// machine with the machine busy. A full redraw happens only on a size/DPI change,
// a scale change (network), a missed tick, or a new drawing device.
// One sample = one pixel column; the newest value is in the rightmost column.
// 1.4: Direct2D can't copy a picture onto itself, so the slide copies into a spare
// picture and the two swap places.
// ---------------------------------------------------------------------------

pub struct Series<'a> {
    pub vals: &'a [f32],
    pub color: u32,
    pub width: f32,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ChartKind {
    /// Plain lines, one colour per series.
    Lines,
    /// Filled area coloured green / orange / red by level (drive activity).
    Level { warn: f64, crit: f64 },
}

#[derive(Default)]
pub struct ScrollChart {
    layer: Option<Layer>,
    spare: Option<ID2D1Bitmap1>,
    drawn: u64,
    top: f32,
    nseries: usize,
}

impl ScrollChart {
    /// Show the chart in `r`. `sample` counts samples pushed so far (one per second).
    pub fn draw(&mut self, g: &Gfx, r: RECT, sample: u64, series: &[Series], top: f32, kind: ChartKind) {
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w < 4 || h < 4 {
            return;
        }
        let stale = self.layer.as_ref().map_or(true, |l| !l.fits(g, w, h));
        if stale {
            self.spare = None;
        }
        let full = stale
            || top != self.top
            || series.len() != self.nseries
            || sample < self.drawn
            || sample - self.drawn > 4;
        if full {
            self.layer = Layer::new(g, w, h, BG, |lg| {
                chart_midline(lg, w, h, 0);
                draw_series(lg, w, h, series, top, kind, 0);
            });
        } else if sample > self.drawn {
            if let Some(l) = self.layer.as_mut() {
                let d = (sample - self.drawn) as i32;
                if self.spare.is_none() {
                    self.spare = g.c.dev.new_bitmap(w, h);
                }
                if let Some(spare) = self.spare.as_mut() {
                    let src = D2D_RECT_U { left: d as u32, top: 0, right: w as u32, bottom: h as u32 };
                    let copied = unsafe { spare.CopyFromBitmap(Some(&D2D_POINT_2U { x: 0, y: 0 }), &l.bmp, Some(&src)) };
                    if copied.is_ok() {
                        std::mem::swap(&mut l.bmp, spare);
                    }
                }
                // Redraw the previous rightmost column too: its lines now continue to the right.
                let x0 = (w - 1 - d).max(0);
                l.paint(g, |lg| {
                    lg.c.fill(rr(x0, 0, w, h), BG);
                    chart_midline(lg, w, h, x0);
                    lg.clip(rr(x0, 0, w, h));
                    draw_series(lg, w, h, series, top, kind, x0);
                    lg.unclip();
                });
            }
        }
        self.drawn = sample;
        self.top = top;
        self.nseries = series.len();
        if let Some(l) = &self.layer {
            l.blit(g, r.left, r.top);
        }
    }
}

fn chart_midline(g: &Gfx, w: i32, h: i32, from_x: i32) {
    let mid = h / 2;
    g.fill(rr(from_x, mid, w, mid + 1), LINE);
}

/// Draw the part of each series that touches columns `from_x`..`w`, plus one point to
/// the left so lines enter that area at the right angle.
fn draw_series(g: &Gfx, w: i32, h: i32, series: &[Series], top: f32, kind: ChartKind, from_x: i32) {
    let need = (w - from_x + 1).max(2) as usize;
    for s in series {
        let n = s.vals.len().min(w as usize).min(need);
        if n < 2 {
            continue;
        }
        let vals = &s.vals[s.vals.len() - n..];
        let pts: Vec<Pt> = (0..n)
            .map(|i| {
                let f = if top > 0.0 { (vals[i] / top).clamp(0.0, 1.0) } else { 0.0 };
                Pt { x: w as f32 - 0.5 - (n - 1 - i) as f32, y: h as f32 - 0.5 - f * (h as f32 - 1.0) }
            })
            .collect();
        match kind {
            ChartKind::Lines => g.polyline(&pts, s.width, s.color),
            ChartKind::Level { warn, crit } => {
                let seg = |i: usize| level((vals[i].max(vals[i + 1]) / top) as f64, warn, crit);
                let bottom = h as f32;
                let mut start = 0;
                while start < n - 1 {
                    let c = seg(start);
                    let mut end = start + 1;
                    while end < n - 1 && seg(end) == c {
                        end += 1;
                    }
                    let run = &pts[start..=end];
                    let mut poly = Vec::with_capacity(run.len() + 2);
                    poly.push(Pt { x: run[0].x, y: bottom });
                    poly.extend_from_slice(run);
                    poly.push(Pt { x: run[run.len() - 1].x, y: bottom });
                    g.polygon(&poly, c, 0x55);
                    g.polyline(run, s.width, c);
                    start = end;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Gfx: everything a gadget draws with.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
pub enum Align {
    Left,
    Center,
    Right,
}

pub struct Gfx<'a> {
    pub c: Ctx<'a>,
    pub dpi: u32,
    pub fonts: &'a Fonts,
}

impl<'a> Gfx<'a> {
    pub fn new(c: &Ctx<'a>, dpi: u32, fonts: &'a Fonts) -> Gfx<'a> {
        Gfx { c: *c, dpi, fonts }
    }

    pub fn s(&self, dip: i32) -> i32 {
        (dip * self.dpi as i32 + 48) / 96
    }

    pub fn sf(&self, dip: f32) -> f32 {
        dip * self.dpi as f32 / 96.0
    }

    /// Crisp solid rectangle.
    pub fn fill(&self, r: RECT, c: u32) {
        self.c.fill(r, c);
    }

    /// Single line of text, vertically centred in `r`, cut with "..." if too long.
    /// Not clipped top/bottom, so tight rows never shave off descenders.
    pub fn text(&self, s: &str, r: RECT, f: F, c: u32, a: Align) {
        let w: Vec<u16> = s.encode_utf16().collect();
        if w.is_empty() || r.right <= r.left {
            return;
        }
        let fmt = self.fonts.get(f);
        let align = match a {
            Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
            Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
            Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
        };
        unsafe {
            let _ = fmt.SetTextAlignment(align);
            self.c.dc.DrawText(&w, fmt, &rectf(r), self.c.paint(c, 1.0), D2D1_DRAW_TEXT_OPTIONS_NONE, measuring());
        }
    }

    pub fn text_w(&self, s: &str, f: F) -> i32 {
        let w: Vec<u16> = s.encode_utf16().collect();
        if w.is_empty() {
            return 0;
        }
        match text_layout(&self.c.fx.dwrite, &w, self.fonts.get(f), 100_000.0, 100_000.0) {
            Some(l) => metrics(&l).widthIncludingTrailingWhitespace.ceil() as i32,
            None => 0,
        }
    }

    /// Flat bar: visible track for the whole width (= 100%), `c` fill for the share. No gradients.
    pub fn bar(&self, r: RECT, frac: f64, c: u32) {
        self.fill(r, TRACK);
        let w = ((r.right - r.left) as f64 * frac.clamp(0.0, 1.0)).round() as i32;
        if w > 0 {
            self.fill(rr(r.left, r.top, r.left + w, r.bottom), c);
        }
    }

    /// Smooth rounded rectangle.
    pub fn rrect_f(&self, x: f32, y: f32, w: f32, h: f32, rad: f32, c: u32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let r = (rad * 2.0).min(w).min(h) / 2.0;
        let rect = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h }, radiusX: r, radiusY: r };
        unsafe { self.c.dc.FillRoundedRectangle(&rect, self.c.paint(c, 1.0)) };
    }

    pub fn rrect(&self, r: RECT, rad: f32, c: u32) {
        self.rrect_f(
            r.left as f32,
            r.top as f32,
            (r.right - r.left) as f32,
            (r.bottom - r.top) as f32,
            rad,
            c,
        );
    }

    pub fn circle(&self, cx: f32, cy: f32, rad: f32, c: u32) {
        let e = D2D1_ELLIPSE { point: Pt { x: cx, y: cy }, radiusX: rad, radiusY: rad };
        unsafe { self.c.dc.FillEllipse(&e, self.c.paint(c, 1.0)) };
    }

    pub fn line(&self, x1: f32, y1: f32, x2: f32, y2: f32, width: f32, c: u32) {
        unsafe {
            self.c.dc.DrawLine(Pt { x: x1, y: y1 }, Pt { x: x2, y: y2 }, self.c.paint(c, 1.0), width, &self.c.fx.round);
        }
    }

    fn path(&self, pts: &[Pt], closed: bool) -> Option<ID2D1PathGeometry1> {
        unsafe {
            let geo = self.c.fx.d2d.CreatePathGeometry().ok()?;
            let sink = geo.Open().ok()?;
            sink.BeginFigure(pts[0], if closed { D2D1_FIGURE_BEGIN_FILLED } else { D2D1_FIGURE_BEGIN_HOLLOW });
            sink.AddLines(&pts[1..]);
            sink.EndFigure(if closed { D2D1_FIGURE_END_CLOSED } else { D2D1_FIGURE_END_OPEN });
            sink.Close().ok()?;
            Some(geo)
        }
    }

    pub fn polyline(&self, pts: &[Pt], width: f32, c: u32) {
        if pts.len() < 2 {
            return;
        }
        if let Some(geo) = self.path(pts, false) {
            unsafe { self.c.dc.DrawGeometry(&geo, self.c.paint(c, 1.0), width, &self.c.fx.round) };
        }
    }

    pub fn polygon(&self, pts: &[Pt], c: u32, alpha: u8) {
        if pts.len() < 3 {
            return;
        }
        if let Some(geo) = self.path(pts, true) {
            unsafe { self.c.dc.FillGeometry(&geo, self.c.paint(c, alpha as f32 / 255.0), None) };
        }
    }

    /// Limit drawing to `r` until unclip(). Always used in pairs.
    pub fn clip(&self, r: RECT) {
        unsafe { self.c.dc.PushAxisAlignedClip(&rectf(r), D2D1_ANTIALIAS_MODE_ALIASED) };
    }

    pub fn unclip(&self) {
        unsafe { self.c.dc.PopAxisAlignedClip() };
    }
}

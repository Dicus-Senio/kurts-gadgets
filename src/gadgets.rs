//! The gadgets: Calendar, CPU, Drives, Network, Top Five (Weather is in weather.rs).
//! Each one keeps its own data, says how tall it is, redraws when its numbers
//! change, and answers clicks. Our own design, written from scratch.

use std::cell::RefCell;
use std::sync::atomic::Ordering::SeqCst;

use windows::Win32::Foundation::{RECT, SYSTEMTIME};
use windows::Win32::Globalization::{
    GetLocaleInfoEx, LOCALE_SABBREVMONTHNAME1, LOCALE_SDAYNAME1,
    LOCALE_SMONTHNAME1, LOCALE_SSHORTESTDAYNAME1,
};
use windows::core::PCWSTR;

use crate::gfx::{
    Align, BG, CORE_COLORS, ChartKind, DIM, F, FAINT, GREEN, Gfx, Layer, OLD_BLUE,
    OLD_GOLD, OLD_GREEN, OLD_ORANGE, OLD_YELLOW, ORANGE, PANEL, PANEL2, RED, ScrollChart, Series, TEXT, TRACK,
    level, rr,
};

/// Traffic-light thresholds (fractions). Drive ACTIVITY uses Kurt's own 40/80; CPU and memory
/// use 60/85 so everyday use (e.g. RAM ~52%) stays green; a single process at 25%
/// of the whole machine is about four cores' worth.
const DRIVE_WARN: f64 = 0.40;
const DRIVE_CRIT: f64 = 0.80;

/// Colour of a drive's "(66%)" full figure (Kurt, 2026-11-21: "a quick visual indication
/// of safe, watch, or drives that I need to start thinking about managing"):
/// 50% or under green, 51-79% orange, 80% and over red. Was cyan.
fn drive_full_color(pct: i64) -> u32 {
    if pct >= 80 {
        RED
    } else if pct > 50 {
        ORANGE
    } else {
        GREEN
    }
}
const LOAD_WARN: f64 = 0.60;
const LOAD_CRIT: f64 = 0.85;
const PROC_WARN: f64 = 0.25;
const PROC_CRIT: f64 = 0.50;
use crate::netinfo::{self, Net};
use crate::sys::{self, Cpu, Disks, Procs};
use crate::settings;
use crate::sys::{Battery, ProcRow};
use crate::util::{
    bytes_short, count_short, data_dir, day_of_week, days_in_month, duration_short, gb_short, iso_week, log,
    mem_short, rate_m, thousands,
};

/// "610.2 GB" (binary GB, like Explorer).
fn gb1(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1_073_741_824.0)
}

pub enum Action {
    None,
    Redraw,
    Open(String),
    RefreshExtIp,
    /// Put this text on the clipboard (and redraw the panel). 2026-11-21: click Int IP.
    Copy(String),
}

pub trait Gadget {
    /// Short fixed name, used to save the panel order ("clock", "cpu", ...).
    fn name(&self) -> &'static str;
    /// Content height in 96-DPI pixels.
    fn height(&self) -> i32;
    /// Called once a second. Return true when the face needs redrawing.
    fn tick(&mut self, now: &SYSTEMTIME, sec: u64) -> bool;
    /// Called when a background thread has new data. Return true to redraw.
    fn poll(&mut self) -> bool {
        false
    }
    fn draw(&self, g: &Gfx, r: RECT);
    fn click(&mut self, _x: i32, _y: i32, _dbl: bool) -> Action {
        Action::None
    }
    /// Details to show when the mouse rests here (window coordinates). First line = a
    /// heading. 2026-11-21 (v1.2), like the old gadgets' pop-up panels.
    fn hover(&self, _x: i32, _y: i32) -> Option<String> {
        None
    }
    fn on_exit(&mut self) {}
}

fn hit(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// Samples kept per series. Graphs show one sample per pixel column, so this only
/// needs to exceed the widest graph in pixels (about 150 at 120% on the HP).
const MAX_HISTORY: usize = 400;

/// A "nice" graph top for auto-scaled values: the next 1-2-5 step at or above
/// max x 1.1 (never below `floor`). Steps change rarely, so a scrolling graph
/// seldom needs a full redraw.
fn nice_top(max: f32, floor: f32) -> f32 {
    let v = (max * 1.1).max(floor);
    let p = 10f32.powf(v.log10().floor());
    for m in [1.0, 2.0, 5.0, 10.0] {
        if m * p >= v {
            return m * p;
        }
    }
    10.0 * p
}

fn push_hist(v: &mut Vec<f32>, x: f32, cap: usize) {
    v.push(x);
    if v.len() > cap {
        v.remove(0);
    }
}

// ---------------------------------------------------------------------------
// Analog clock with a seconds hand (Kurt, 2026-11-20: "this type of analog clock
// at the top ... but not if it costs CPU cycles to spike"). The face is drawn once
// into a Layer and copied in each second; only the three hands are drawn live.
// Our own design: light face, 1-12, minute ticks, "Stanwood", orange-red seconds hand.
// ---------------------------------------------------------------------------

/// The clock fills its panel with the same small gap on all four sides (Kurt,
/// 2026-11-20: "same distance from all edges ... I like how close the circle is to
/// top/bottom"). Panel width = strip 150 - 2 x 4 margin = 142; minus the 4 px top/bottom
/// padding on each side = 134. Drawing sizes below are designed at 88 and scale up.
const CLOCK_HEIGHT: i32 = 134;
const CLOCK_DESIGN: f32 = 88.0;
/// Panel padding from main.rs (PAD_X, PAD_Y): the clock may use the side padding.
const PANEL_PAD_X: i32 = 7;
const PANEL_PAD_Y: i32 = 4;
const CLOCK_FACE: u32 = 0xeef2fa;
const CLOCK_RIM: u32 = 0x8a94bd;
const CLOCK_INK: u32 = 0x1a2148;
const CLOCK_TICK: u32 = 0x8a94bd;
const CLOCK_LABEL: u32 = 0x5b6385;
const CLOCK_SECONDS: u32 = 0xe8501e;

pub struct ClockG {
    hms: (u32, u32, u32),
    /// The weather location's city; follows a ZIP change.
    label: String,
    seen_loc: u64,
    face: RefCell<Option<Layer>>,
}

impl ClockG {
    pub fn new(now: &SYSTEMTIME) -> Self {
        ClockG {
            hms: (now.wHour as u32, now.wMinute as u32, now.wSecond as u32),
            label: crate::weather::location().city,
            seen_loc: crate::weather::LOCATION_GEN.load(SeqCst),
            face: RefCell::new(None),
        }
    }
}

/// `k` = this clock's size relative to the 88 px design size.
fn draw_clock_face(g: &Gfx, d: i32, label: &str, k: f32) {
    let r = d as f32 / 2.0;
    let (cx, cy) = (r, r);
    let u = |dip: f32| g.sf(dip * k);
    g.circle(cx, cy, r - 0.5, CLOCK_RIM);
    g.circle(cx, cy, r - u(2.5), CLOCK_FACE);
    for i in 0..60 {
        let (s, c) = (i as f32 * 6.0).to_radians().sin_cos();
        let hour = i % 5 == 0;
        let r1 = r - u(if hour { 8.0 } else { 6.5 });
        let r2 = r - u(4.5);
        let (w, col) = if hour { (u(1.6), CLOCK_INK) } else { (u(0.8), CLOCK_TICK) };
        g.line(cx + s * r1, cy - c * r1, cx + s * r2, cy - c * r2, w, col);
    }
    // Numbers near the rim; a size up once the clock is big enough for it.
    let (num_font, label_font) = if k >= 1.3 { (F::Body, F::Small) } else { (F::Small, F::Tiny) };
    let rn = r - u(13.0);
    for h in 1..=12 {
        let (s, c) = (h as f32 * 30.0).to_radians().sin_cos();
        let (px, py) = ((cx + s * rn) as i32, (cy - c * rn) as i32);
        g.text(&h.to_string(), rr(px - g.s(9), py - g.s(7), px + g.s(9), py + g.s(7)), num_font, CLOCK_INK, Align::Center);
    }
    // The place name sits between the 8 and the 4. Long names ("Mount Vernon") drop to
    // the small font, and only get "..." if they still don't fit.
    let avail = (2.0 * (rn * 0.866 - g.sf(9.0))) as i32;
    let font = if g.text_w(label, label_font) > avail { F::Tiny } else { label_font };
    let ly = (cy + r * 0.26) as i32;
    let lx = cx as i32;
    g.text(label, rr(lx - avail / 2, ly - g.s(7), lx + avail / 2, ly + g.s(7)), font, CLOCK_LABEL, Align::Center);
}

impl Gadget for ClockG {
    fn hover(&self, _x: i32, _y: i32) -> Option<String> {
        let t = crate::util::now();
        let dow = day_of_week(t.wYear as i32, t.wMonth as u32, t.wDay as u32) as usize;
        const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
        const MONTHS: [&str; 12] = [
            "January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
            "November", "December",
        ];
        let h12 = match t.wHour % 12 {
            0 => 12,
            h => h,
        };
        Some(format!(
            "{}, {} {}, {}\n{}:{:02}:{:02} {} \u{00B7} week {}",
            DAYS[dow],
            MONTHS[(t.wMonth as usize).clamp(1, 12) - 1],
            t.wDay,
            t.wYear,
            h12,
            t.wMinute,
            t.wSecond,
            if t.wHour < 12 { "AM" } else { "PM" },
            iso_week(t.wYear as i32, t.wMonth as u32, t.wDay as u32)
        ))
    }

    fn name(&self) -> &'static str {
        "clock"
    }

    fn height(&self) -> i32 {
        CLOCK_HEIGHT
    }

    fn poll(&mut self) -> bool {
        let g = crate::weather::LOCATION_GEN.load(SeqCst);
        if g == self.seen_loc {
            return false;
        }
        self.seen_loc = g;
        self.label = crate::weather::location().city;
        *self.face.borrow_mut() = None; // redraw the face with the new name
        true
    }

    fn tick(&mut self, now: &SYSTEMTIME, _sec: u64) -> bool {
        let t = (now.wHour as u32, now.wMinute as u32, now.wSecond as u32);
        if t == self.hms {
            return false;
        }
        self.hms = t;
        true
    }

    fn draw(&self, g: &Gfx, r: RECT) {
        // Same gap on all four sides: the panel's side gap = its top/bottom padding.
        let side_room = (r.right - r.left) + 2 * g.s(PANEL_PAD_X) - 2 * g.s(PANEL_PAD_Y);
        let d = (r.bottom - r.top).min(side_room);
        let x = (r.left + r.right - d) / 2;
        let y = (r.top + r.bottom - d) / 2;
        let k = d as f32 / g.sf(CLOCK_DESIGN);
        {
            let mut face = self.face.borrow_mut();
            if face.as_ref().map_or(true, |l| !l.fits(g, d, d)) {
                *face = Layer::new(g, d, d, PANEL, |lg| draw_clock_face(lg, d, &self.label, k));
            }
            if let Some(l) = face.as_ref() {
                l.blit(g, x, y);
            }
        }
        let (h, m, s) = self.hms;
        let sf = s as f32;
        let mf = m as f32 + sf / 60.0;
        let hf = (h % 12) as f32 + mf / 60.0;
        let rad = d as f32 / 2.0;
        let (cx, cy) = (x as f32 + rad, y as f32 + rad);
        let hand = |deg: f32, len: f32, tail: f32, w: f32, c: u32| {
            let (sn, cs) = deg.to_radians().sin_cos();
            g.line(cx - sn * tail, cy + cs * tail, cx + sn * len, cy - cs * len, w, c);
        };
        hand(hf * 30.0, rad * 0.50, rad * 0.08, g.sf(3.6 * k), CLOCK_INK);
        hand(mf * 6.0, rad * 0.74, rad * 0.08, g.sf(2.4 * k), CLOCK_INK);
        hand(sf * 6.0, rad * 0.84, rad * 0.20, g.sf(1.2 * k), CLOCK_SECONDS);
        g.circle(cx, cy, g.sf(3.4 * k), CLOCK_INK);
        g.circle(cx, cy, g.sf(1.6 * k), CLOCK_SECONDS);
    }
}

// ---------------------------------------------------------------------------
// Calendar
// ---------------------------------------------------------------------------

fn locale_str(lctype: u32) -> String {
    let mut buf = [0u16; 80];
    let n = unsafe { GetLocaleInfoEx(PCWSTR::null(), lctype, Some(&mut buf)) };
    if n > 1 { String::from_utf16_lossy(&buf[..n as usize - 1]) } else { String::new() }
}

const Z_TODAY: u8 = 1;
const Z_PREV: u8 = 2;
const Z_NEXT: u8 = 3;
const Z_TITLE: u8 = 4; // "November 2026": opens / closes the month picker
const Z_YEAR_PREV: u8 = 5; // picker's year arrows: ‹ › = 1 year
const Z_YEAR_NEXT: u8 = 6;
const Z_YEAR_PREV5: u8 = 7; // « » = 5 years (Kurt, 2026-11-21)
const Z_YEAR_NEXT5: u8 = 8;
const Z_MONTH0: u8 = 10; // picker months: Z_MONTH0 + 0 (Jan) ... + 11 (Dec)

/// Calendar layout, 96-DPI pixels from the top of the panel's content.
/// 2026-11-21 (Kurt): the month under "Saturday" is gone (it repeated the row below),
/// and the "‹ November 2026 ›" row sits centred between the big date and the weekday
/// letters. CAL_NAV_Y was tuned against a screenshot.
const CAL_TOP_H: i32 = 34; // big date
const CAL_NAV_Y: i32 = 33; // "‹ November 2026 ›" row (14 tall); measured centred (HP, 120%)
const CAL_HDR_Y: i32 = 51; // weekday letters (12 tall), then 6 rows of 14
/// From the weekday letters' row to the first row of dates. A bit more than the 14 px
/// date rows so the letters read as a header (Kurt, 2026-11-21: the gap under the
/// letters looked tighter than the gaps between rows). Measured on the HP at 120%: was
/// 7 px under the letters vs 9 px between date rows; now 11 vs 9.
const CAL_HDR_H: i32 = 15;
/// Weeks start on Monday (Kurt, 2026-11-21), whatever the Windows locale says.
const WEEK_START: u32 = 1; // 0 = Sunday, 1 = Monday
/// The month picker closes by itself after this many seconds without a click.
const PICKER_IDLE_S: u32 = 60;
/// Month picker background: a step lighter than the panel (#1c2454), so it reads as a
/// pop-up; framed in TRACK.
const PICKER_BG: u32 = 0x27316b;
/// Weekend columns: lighter and greyer than the panel (#1c2454). #232c60 was too faint
/// (Kurt, 2026-12-03: "Need a little more gray - too hard to see").
const WEEKEND_BG: u32 = 0x2c3358;

pub struct Calendar {
    today: (i32, u32, u32),
    offset: i32, // months away from today's month while browsing
    first_dow: u32, // 0 = Sunday
    short_days: Vec<String>,
    day_names: Vec<String>,
    months: Vec<String>,
    short_months: Vec<String>,
    /// Month picker (Kurt, 2026-11-21: "quick flexibility to move quickly to different
    /// months and years within seconds"): the year it shows, while open.
    picker: Option<i32>,
    picker_idle: u32,
    zones: RefCell<Vec<(RECT, u8)>>,
}

impl Calendar {
    pub fn new(now: &SYSTEMTIME) -> Self {
        // Windows name tables start at Monday; ours are indexed 0 = Sunday.
        let by_sun0 = |base: u32, fallback: &[&str; 7]| -> Vec<String> {
            (0..7u32)
                .map(|d| {
                    let s = locale_str(base + (d + 6) % 7);
                    if s.is_empty() { fallback[d as usize].to_string() } else { s }
                })
                .collect()
        };
        let months = (0..12u32)
            .map(|m| {
                let s = locale_str(LOCALE_SMONTHNAME1 + m);
                if s.is_empty() { format!("Month {}", m + 1) } else { s }
            })
            .collect();
        let short_months = (0..12u32)
            .map(|m| {
                let s = locale_str(LOCALE_SABBREVMONTHNAME1 + m);
                if s.is_empty() {
                    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][m as usize].to_string()
                } else {
                    s
                }
            })
            .collect();
        Calendar {
            today: (now.wYear as i32, now.wMonth as u32, now.wDay as u32),
            offset: 0,
            short_months,
            picker: None,
            picker_idle: 0,
            first_dow: WEEK_START,
            // Single letters: M T W T F S S (Kurt, 2026-11-21), from the locale's shortest names.
            short_days: by_sun0(LOCALE_SSHORTESTDAYNAME1, &["S", "M", "T", "W", "T", "F", "S"])
                .into_iter()
                .map(|s| s.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default())
                .collect(),
            day_names: by_sun0(
                LOCALE_SDAYNAME1,
                &["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"],
            ),
            months,
            zones: RefCell::new(Vec::new()),
        }
    }

    fn viewed(&self) -> (i32, u32) {
        let (y, m, _) = self.today;
        let t = y * 12 + (m as i32 - 1) + self.offset;
        (t.div_euclid(12), t.rem_euclid(12) as u32 + 1)
    }
}

impl Gadget for Calendar {
    fn name(&self) -> &'static str {
        "calendar"
    }

    fn height(&self) -> i32 {
        CAL_HDR_Y + CAL_HDR_H + 6 * 14
    }

    fn tick(&mut self, now: &SYSTEMTIME, _sec: u64) -> bool {
        let mut redraw = false;
        if self.picker.is_some() {
            self.picker_idle += 1;
            if self.picker_idle >= PICKER_IDLE_S {
                self.picker = None; // left open: put the month back
                redraw = true;
            }
        }
        let t = (now.wYear as i32, now.wMonth as u32, now.wDay as u32);
        if t != self.today {
            self.today = t; // midnight rollover
            redraw = true;
        }
        redraw
    }

    fn draw(&self, g: &Gfx, r: RECT) {
        let mut zones = self.zones.borrow_mut();
        zones.clear();
        let (ty, tm, td) = self.today;
        let (x0, x1) = (r.left, r.right);
        let mut y = r.top;
        let today_dow = day_of_week(ty, tm, td);

        // Today: big date and weekday (centred beside it). Click = back to today.
        // Kurt, 2026-11-21: the big date, the weekday and the month are the three things
        // you need most, so the weekday is bigger (15 px, was 11) and the date a touch
        // smaller (26 px, was 28). The weekday starts just after the date's real width.
        let top_h = g.s(CAL_TOP_H);
        let day_str = td.to_string();
        let tx = x0 + g.text_w(&day_str, F::DayBig) + g.s(7);
        g.text(&day_str, rr(x0, y, tx, y + top_h), F::DayBig, TEXT, Align::Left);
        let wd = &self.day_names[today_dow as usize];
        // "Wednesday" is the longest; drop to 11 px only if a locale's name won't fit.
        let wf = if g.text_w(wd, F::Weekday) <= x1 - tx { F::Weekday } else { F::Body };
        g.text(wd, rr(tx, y, x1, y + top_h), wf, TEXT, Align::Left);
        zones.push((rr(x0, y, x1, y + top_h), Z_TODAY));

        // Month navigation, centred between the big date and the weekday letters.
        // The month name opens the month picker.
        let (vy, vm) = self.viewed();
        let ny = r.top + g.s(CAL_NAV_Y);
        let nav_h = g.s(14);
        // 12 px title (was 10, the smallest text in the gadget; Kurt, 2026-11-21) with
        // matching arrows; narrower arrow zones leave room for "September 2026".
        let left = rr(x0, ny, x0 + g.s(14), ny + nav_h);
        let right = rr(x1 - g.s(14), ny, x1, ny + nav_h);
        g.text("\u{2039}", left, F::Title, DIM, Align::Center);
        g.text("\u{203A}", right, F::Title, DIM, Align::Center);
        let title = format!("{} {}", self.months[(vm - 1) as usize], vy);
        let title_r = rr(left.right, ny, right.left, ny + nav_h);
        g.text(&title, title_r, F::Title, TEXT, Align::Center);
        zones.push((left, Z_PREV));
        zones.push((right, Z_NEXT));
        zones.push((title_r, Z_TITLE));
        y = r.top + g.s(CAL_HDR_Y);
        let grid_top = y;

        let cw = (x1 - x0) as f32 / 7.0;
        let col_x = |c: i32| x0 + (c as f32 * cw).round() as i32;

        // Saturday and Sunday on a faintly lighter band, letters to last row, so the
        // weekend reads at a glance (Kurt, 2026-12-03). Drawn first, under the text.
        // Adjacent weekend columns share one band (with Monday first: the two right ones).
        let band_top = grid_top - g.s(2);
        let band_bottom = grid_top + g.s(CAL_HDR_H) + 6 * g.s(14) + g.s(1);
        let weekend = |c: i32| matches!((self.first_dow + c as u32) % 7, 0 | 6);
        let mut c = 0;
        while c < 7 {
            if !weekend(c) {
                c += 1;
                continue;
            }
            let start = c;
            while c < 7 && weekend(c) {
                c += 1;
            }
            g.rrect(rr(col_x(start), band_top, col_x(c), band_bottom), g.sf(3.0), WEEKEND_BG);
        }

        // Weekday initials.
        let hdr_h = g.s(12);
        for c in 0..7 {
            let d = (self.first_dow + c as u32) % 7;
            let col = if self.offset == 0 && d == today_dow { GREEN } else { FAINT };
            g.text(&self.short_days[d as usize], rr(col_x(c), y, col_x(c + 1), y + hdr_h), F::SmallBold, col, Align::Center);
        }
        y += g.s(CAL_HDR_H);

        // Six weeks of dates.
        let rh = g.s(14);
        let lead = (day_of_week(vy, vm, 1) + 7 - self.first_dow) % 7;
        let n_cur = days_in_month(vy, vm);
        let (py, pm) = if vm == 1 { (vy - 1, 12) } else { (vy, vm - 1) };
        let n_prev = days_in_month(py, pm);
        for row in 0..6 {
            for c in 0..7 {
                let idx = row * 7 + c - lead as i32 + 1;
                let (num, cur) = if idx < 1 {
                    ((n_prev as i32 + idx) as u32, false)
                } else if idx as u32 > n_cur {
                    (idx as u32 - n_cur, false)
                } else {
                    (idx as u32, true)
                };
                let cell = rr(col_x(c), y + row * rh, col_x(c + 1), y + (row + 1) * rh);
                let is_today = cur && vy == ty && vm == tm && num == td;
                if is_today {
                    // A box over the whole cell, not a circle (Kurt, 2026-11-21: the circle
                    // "cuts or gets real close to edge of the number").
                    let k = g.s(1).max(1);
                    g.rrect(rr(cell.left + k, cell.top, cell.right - k, cell.bottom), g.sf(2.0), GREEN);
                }
                let color = if is_today { BG } else if cur { TEXT } else { FAINT };
                g.text(&num.to_string(), cell, F::NumSmall, color, Align::Center);
            }
        }

        // Month picker: a pop-up over the weekday letters and dates. "« ‹ 2026 › »" on top,
        // then the twelve months in 3 rows of 4. This month = green pill (as today is in
        // the grid); the month being viewed = outlined.
        if let Some(py) = self.picker {
            let pad = g.s(2);
            let pop = rr(x0 - pad, grid_top - pad, x1 + pad, r.bottom);
            g.rrect(pop, g.sf(5.0), TRACK);
            let inner = rr(pop.left + 1, pop.top + 1, pop.right - 1, pop.bottom - 1);
            g.rrect(inner, g.sf(4.0), PICKER_BG);
            // "«  ‹  2026  ›  »": ‹ › = 1 year, « » = 5 years.
            let (yh, aw) = (g.s(18), g.s(20));
            let yt = inner.top + g.s(2);
            let yl5 = rr(inner.left, yt, inner.left + aw, yt + yh);
            let yl = rr(yl5.right, yt, yl5.right + aw, yt + yh);
            let yr5 = rr(inner.right - aw, yt, inner.right, yt + yh);
            let yr = rr(yr5.left - aw, yt, yr5.left, yt + yh);
            g.text("\u{00AB}", yl5, F::NumMid, DIM, Align::Center);
            g.text("\u{2039}", yl, F::NumMid, DIM, Align::Center);
            g.text("\u{203A}", yr, F::NumMid, DIM, Align::Center);
            g.text("\u{00BB}", yr5, F::NumMid, DIM, Align::Center);
            g.text(&py.to_string(), rr(yl.right, yt, yr.left, yt + yh), F::NumMid, TEXT, Align::Center);
            zones.push((yl5, Z_YEAR_PREV5));
            zones.push((yl, Z_YEAR_PREV));
            zones.push((yr, Z_YEAR_NEXT));
            zones.push((yr5, Z_YEAR_NEXT5));
            let top = yl.bottom + g.s(2);
            let mw = (inner.right - inner.left - 2 * g.s(3)) as f32 / 4.0;
            let mh = (inner.bottom - g.s(3) - top) as f32 / 3.0;
            for m in 0..12u32 {
                let (row, col) = ((m / 4) as f32, (m % 4) as f32);
                let cell = rr(
                    inner.left + g.s(3) + (col * mw).round() as i32,
                    top + (row * mh).round() as i32,
                    inner.left + g.s(3) + ((col + 1.0) * mw).round() as i32,
                    top + ((row + 1.0) * mh).round() as i32,
                );
                let pill = rr(cell.left + g.s(2), cell.top + g.s(3), cell.right - g.s(2), cell.bottom - g.s(3));
                let is_now = py == ty && m + 1 == tm;
                let is_viewed = py == vy && m + 1 == vm;
                // Square-cornered like today's box in the grid.
                if is_now {
                    g.rrect(pill, g.sf(2.0), GREEN);
                } else if is_viewed {
                    g.rrect(pill, g.sf(2.0), DIM);
                    let k = g.s(1).max(1);
                    g.rrect(rr(pill.left + k, pill.top + k, pill.right - k, pill.bottom - k), g.sf(1.5), PICKER_BG);
                }
                let c = if is_now { BG } else { TEXT };
                g.text(&self.short_months[m as usize], cell, F::Body, c, Align::Center);
                zones.push((cell, Z_MONTH0 + m as u8));
            }
        }
    }

    fn click(&mut self, x: i32, y: i32, _dbl: bool) -> Action {
        let zone = self.zones.borrow().iter().find(|(r, _)| hit(r, x, y)).map(|z| z.1);
        self.picker_idle = 0;
        match zone {
            Some(Z_PREV) => {
                self.offset -= 1;
                self.picker = None;
            }
            Some(Z_NEXT) => {
                self.offset += 1;
                self.picker = None;
            }
            Some(Z_TODAY) => {
                self.offset = 0;
                self.picker = None;
            }
            Some(Z_TITLE) => {
                self.picker = match self.picker {
                    Some(_) => None,
                    None => Some(self.viewed().0),
                };
            }
            Some(Z_YEAR_PREV) => self.picker = self.picker.map(|y| y - 1),
            Some(Z_YEAR_NEXT) => self.picker = self.picker.map(|y| y + 1),
            Some(Z_YEAR_PREV5) => self.picker = self.picker.map(|y| y - 5),
            Some(Z_YEAR_NEXT5) => self.picker = self.picker.map(|y| y + 5),
            Some(z) if (Z_MONTH0..Z_MONTH0 + 12).contains(&z) => {
                if let Some(py) = self.picker {
                    // Jump to that month: offset = months between it and today's month.
                    let (ty, tm, _) = self.today;
                    let m = (z - Z_MONTH0) as i32 + 1;
                    self.offset = (py * 12 + m) - (ty * 12 + tm as i32);
                    self.picker = None;
                }
            }
            _ => return Action::None,
        }
        Action::Redraw
    }
}

// ---------------------------------------------------------------------------
// CPU, in the old All CPU Meter's colours (Kurt, 2026-11-20): white title,
// green clock, yellow CPU name, blue RAM, gold page file, a colour per core.
// ---------------------------------------------------------------------------

pub struct CpuG {
    cpu: Cpu,
    cores: Vec<f32>,
    total: f32,
    core_hist: Vec<Vec<f32>>,
    ram_hist: Vec<f32>,
    page_hist: Vec<f32>,
    samples: u64,
    chart: RefCell<ScrollChart>,
    name: String,
    mhz: u32,
    max_mhz: u32,
    mem: (u64, u64),
    page: (u64, u64),
}

/// Uptime colour: a restart clears leaks like the OneDrive handle leak that slowed the
/// HP (2026-11-17), so long uptimes turn orange after a week and red after two.
fn uptime_color(secs: u64) -> u32 {
    if secs >= 14 * 86_400 {
        RED
    } else if secs >= 7 * 86_400 {
        ORANGE
    } else {
        DIM
    }
}

impl CpuG {
    pub fn new() -> Self {
        let cpu = Cpu::new();
        let n = cpu.n;
        let (cur, max) = sys::clock_mhz(n);
        let name = sys::cpu_name();
        log(&format!("CPU: {name}, {n} logical, clock now {cur} MHz (max {max})"));
        let max_mhz = max;
        CpuG {
            cpu,
            cores: vec![0.0; n],
            total: 0.0,
            core_hist: vec![Vec::new(); n],
            ram_hist: Vec::new(),
            page_hist: Vec::new(),
            samples: 0,
            chart: RefCell::new(ScrollChart::default()),
            name,
            mhz: cur,
            max_mhz,
            mem: sys::memory(),
            page: sys::pagefile(),
        }
    }
}

fn frac(used: u64, total: u64) -> f64 {
    if total > 0 { used as f64 / total as f64 } else { 0.0 }
}

/// The old meter's Used / Free / Total table: RAM row blue, page-file row gold.
/// Each tuple is (used, free, total) in bytes.
fn mem_table(g: &Gfx, x0: i32, x1: i32, y: i32, ram: (u64, u64, u64), page: (u64, u64, u64)) {
    let cols = [x0, x0 + g.s(30), x0 + g.s(64), x0 + g.s(97), x1];
    let hh = g.s(11);
    for (i, h) in ["Used", "Free", "Total"].iter().enumerate() {
        g.text(h, rr(cols[i + 1], y, cols[i + 2], y + hh), F::Small, TEXT, Align::Right);
    }
    let rh = g.s(12);
    for (k, (label, v, c)) in [("RAM", ram, OLD_BLUE), ("Page", page, OLD_GOLD)].into_iter().enumerate() {
        let yy = y + hh + k as i32 * rh;
        g.text(label, rr(cols[0], yy, cols[1], yy + rh), F::Small, c, Align::Left);
        if v.2 == 0 {
            g.text("none", rr(cols[1], yy, x1, yy + rh), F::Small, c, Align::Right);
            continue;
        }
        for (i, b) in [v.0, v.1, v.2].into_iter().enumerate() {
            g.text(&gb_short(b), rr(cols[i + 1], yy, cols[i + 2], yy + rh), F::NumSmall, c, Align::Right);
        }
    }
}

/// Bar on the left, label and percent on the right. The label keeps its identity
/// colour (RAM blue, Page gold); the bar and the percent go green / orange / red.
fn bar_row(g: &Gfx, x0: i32, x1: i32, y: i32, label: &str, f: f64, label_c: u32) {
    let h = g.s(11);
    let bx1 = x1 - g.s(60);
    let c = level(f, LOAD_WARN, LOAD_CRIT);
    g.bar(rr(x0, y + h / 2 - g.s(2), bx1, y + h / 2 + g.s(3)), f, c);
    g.text(label, rr(bx1 + g.s(6), y, x1, y + h), F::Small, label_c, Align::Left);
    g.text(&format!("{:.0}%", f * 100.0), rr(bx1, y, x1, y + h), F::NumSmall, c, Align::Right);
}

impl Gadget for CpuG {
    fn name(&self) -> &'static str {
        "cpu"
    }

    fn height(&self) -> i32 {
        14 + 12 + 12 + 2 + (11 + 12 + 12) + 2 + (11 + 11) + 3 + 26 + 4 + 26
    }

    fn tick(&mut self, _now: &SYSTEMTIME, sec: u64) -> bool {
        self.cores = self.cpu.sample();
        self.total = self.cores.iter().sum::<f32>() / self.cores.len().max(1) as f32;
        for (i, v) in self.cores.iter().enumerate() {
            if i >= self.core_hist.len() {
                self.core_hist.push(Vec::new());
            }
            push_hist(&mut self.core_hist[i], *v, MAX_HISTORY);
        }
        self.mem = sys::memory();
        if sec % 5 == 1 {
            self.page = sys::pagefile();
        }
        let (mt, ma) = self.mem;
        let (pt, pu) = self.page;
        push_hist(&mut self.ram_hist, frac(mt.saturating_sub(ma), mt) as f32, MAX_HISTORY);
        push_hist(&mut self.page_hist, frac(pu, pt) as f32, MAX_HISTORY);
        self.samples += 1;
        if sec % 2 == 0 {
            self.mhz = sys::clock_mhz(self.cpu.n).0;
        }
        true
    }

    fn draw(&self, g: &Gfx, r: RECT) {
        let (x0, x1) = (r.left, r.right);
        let w = x1 - x0;
        let mut y = r.top;

        g.text("CPU USAGE", rr(x0, y, x0 + w / 2 + g.s(16), y + g.s(14)), F::Caps, TEXT, Align::Left);
        let total_c = level(self.total as f64, LOAD_WARN, LOAD_CRIT);
        g.text(&format!("{:.0}%", self.total * 100.0), rr(x0 + w / 2, y, x1, y + g.s(14)), F::NumMid, total_c, Align::Right);
        y += g.s(14);

        let clock = if self.mhz > 0 { format!("{:.2} GHz", self.mhz as f64 / 1000.0) } else { "--".into() };
        g.text("Clock", rr(x0, y, x0 + g.s(34), y + g.s(12)), F::Small, OLD_GREEN, Align::Left);
        g.text(&clock, rr(x0 + g.s(34), y, x1, y + g.s(12)), F::NumSmall, OLD_GREEN, Align::Left);
        // Uptime on the right of the clock row (2026-11-21, v1.2).
        let up = sys::uptime_secs();
        let clock_end = x0 + g.s(34) + g.text_w(&clock, F::NumSmall) + g.s(4);
        let mut up_s = format!("Up {}", duration_short(up));
        if x1 - g.text_w(&up_s, F::Small) < clock_end {
            up_s = duration_short(up); // long uptimes: drop "Up" rather than overlap the clock
        }
        g.text(&up_s, rr(clock_end, y, x1, y + g.s(12)), F::Small, uptime_color(up), Align::Right);
        y += g.s(12);
        g.text(&self.name, rr(x0, y, x1, y + g.s(12)), F::Small, OLD_YELLOW, Align::Left);
        y += g.s(12) + g.s(2);

        let (mt, ma) = self.mem;
        let (pt, pu) = self.page;
        let ram = (mt.saturating_sub(ma), ma, mt);
        let page = (pu, pt.saturating_sub(pu), pt);
        mem_table(g, x0, x1, y, ram, page);
        y += g.s(11) + 2 * g.s(12) + g.s(2);
        bar_row(g, x0, x1, y, "RAM", frac(ram.0, mt), OLD_BLUE);
        y += g.s(11);
        if pt > 0 {
            bar_row(g, x0, x1, y, "Page", frac(pu, pt), OLD_GOLD);
        }
        y += g.s(11) + g.s(3);

        // One bar per logical core, each in its own colour (repeats after 16).
        let n = self.cores.len().max(1) as i32;
        let bh = g.s(26);
        let gap = if n <= 16 { g.s(2).max(1) } else { 1 };
        let bw = ((w - gap * (n - 1)) / n).max(1);
        let start = x0 + (w - (bw * n + gap * (n - 1))) / 2;
        for (i, v) in self.cores.iter().enumerate() {
            let bx = start + i as i32 * (bw + gap);
            g.fill(rr(bx, y, bx + bw, y + bh), PANEL2);
            let fh = (v * bh as f32).round() as i32;
            if fh > 0 {
                g.fill(rr(bx, y + bh - fh, bx + bw, y + bh), CORE_COLORS[i % CORE_COLORS.len()]);
            }
        }
        y += bh + g.s(4);

        // Scrolling graph: a line per core in its colour, plus RAM (blue) and page file
        // (gold); core 1 is drawn last so it sits on top.
        let gr = rr(x0, y, x1, y + g.s(26));
        let thin = g.sf(1.0);
        let mut series: Vec<Series> = Vec::with_capacity(self.core_hist.len() + 2);
        series.push(Series { vals: &self.ram_hist, color: OLD_BLUE, width: thin });
        if pt > 0 {
            series.push(Series { vals: &self.page_hist, color: OLD_GOLD, width: thin });
        }
        for (i, h) in self.core_hist.iter().enumerate().rev() {
            series.push(Series { vals: h, color: CORE_COLORS[i % CORE_COLORS.len()], width: thin });
        }
        self.chart.borrow_mut().draw(g, gr, self.samples, &series, 1.0, ChartKind::Lines);
    }

    fn click(&mut self, _x: i32, _y: i32, dbl: bool) -> Action {
        if dbl { Action::Open("taskmgr.exe".into()) } else { Action::None }
    }

    fn hover(&self, _x: i32, _y: i32) -> Option<String> {
        let (mt, ma) = self.mem;
        let (pt, pu) = self.page;
        let up = sys::uptime_secs();
        let mut s = format!(
            "{}\n{} logical processors \u{00B7} now {:.0}% busy\nClock {} MHz (max {} MHz)\nUp {} since the last restart{}\nRAM {} of {} used ({:.0}%)",
            sys::cpu_name_full(),
            self.cores.len(),
            self.total * 100.0,
            self.mhz,
            self.max_mhz,
            duration_short(up),
            if up >= 7 * 86_400 { " (a restart clears memory leaks)" } else { "" },
            gb1(mt.saturating_sub(ma)),
            gb1(mt),
            frac(mt.saturating_sub(ma), mt) * 100.0,
        );
        if pt > 0 {
            s.push_str(&format!("\nPage file {} of {} used", gb1(pu), gb1(pt)));
        }
        s.push_str("\nDouble-click: Task Manager");
        Some(s)
    }
}

// ---------------------------------------------------------------------------
// Drives, compact like the old Drive Activity gadget (Kurt, 2026-11-20): one row
// per drive: letter, activity area chart, then "920G (66%)" (size, and % used in
// cyan). The activity curve is traffic-light coloured by how busy the drive is
// (green < 40%, orange 40-80%, red >= 80%). History of the used-space display, all
// 2026-11-20: a thin bar under the chart (light blue, then violet, then cyan: none
// read well at normal size), then above the chart; Kurt then chose text instead.
// No header, no busy-% number (the chart shows it).
// ---------------------------------------------------------------------------

const DRIVE_HISTORY: usize = MAX_HISTORY;

pub struct DrivesG {
    disks: Disks,
    hist: Vec<Vec<f32>>,
    samples: u64,
    charts: RefCell<Vec<ScrollChart>>,
    /// Each drive's row, for clicks (open in Explorer) and hover details.
    zones: RefCell<Vec<(RECT, usize)>>,
}

impl DrivesG {
    pub fn new() -> Self {
        let disks = Disks::new();
        log(&format!(
            "drives: {}",
            disks
                .drives
                .iter()
                .map(|d| format!("{}: (activity {})", d.letter, if d.perf_ok { "ok" } else { "not available" }))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        let n = disks.drives.len();
        DrivesG { disks, hist: vec![Vec::new(); n], samples: 0, charts: RefCell::new(Vec::new()), zones: RefCell::new(Vec::new()) }
    }
}

impl Gadget for DrivesG {
    fn name(&self) -> &'static str {
        "drives"
    }

    fn height(&self) -> i32 {
        let n = self.disks.drives.len() as i32;
        if n == 0 { 14 } else { n * 13 + (n - 1) * 3 }
    }

    fn tick(&mut self, _now: &SYSTEMTIME, sec: u64) -> bool {
        if sec % 60 == 0 && self.disks.rescan() {
            self.hist = vec![Vec::new(); self.disks.drives.len()];
            self.charts.borrow_mut().clear(); // new drive list: start the graphs fresh
        }
        self.disks.sample();
        if sec % 30 == 1 {
            self.disks.refresh_space();
        }
        for (h, d) in self.hist.iter_mut().zip(&self.disks.drives) {
            push_hist(h, d.busy.unwrap_or(0.0), DRIVE_HISTORY);
        }
        self.samples += 1;
        true
    }

    fn draw(&self, g: &Gfx, r: RECT) {
        let (x0, x1) = (r.left, r.right);
        let mut y = r.top;
        if self.disks.drives.is_empty() {
            g.text("No fixed drives found", rr(x0, y, x1, y + g.s(14)), F::Small, FAINT, Align::Left);
            return;
        }
        let gx0 = x0 + g.s(20);
        let gx1 = x1 - g.s(64);
        let row = g.s(13);
        let mut charts = self.charts.borrow_mut();
        charts.resize_with(self.disks.drives.len(), ScrollChart::default);
        let mut zones = self.zones.borrow_mut();
        zones.clear();
        for (i, (d, h)) in self.disks.drives.iter().zip(&self.hist).enumerate() {
            zones.push((rr(x0, y, x1, y + row + g.s(3)), i));
            // Letter | activity chart | "920G (66%)" = size and how full it is (Kurt,
            // 2026-11-20: "Remove the line. Make the drive size something like 920Gb (xx%)").
            // The used-space line (below, then above the chart) didn't read well at normal size.
            g.text(&format!("{}:", d.letter), rr(x0, y, gx0, y + row), F::Num, TEXT, Align::Left);
            let gr = rr(gx0, y + g.s(1), gx1, y + row);
            let series = [Series { vals: h, color: GREEN, width: g.sf(1.2) }];
            charts[i].draw(g, gr, self.samples, &series, 1.0, ChartKind::Level { warn: DRIVE_WARN, crit: DRIVE_CRIT });
            let used = if d.total > 0 { 1.0 - d.free as f64 / d.total as f64 } else { 0.0 };
            // "(66%)" one size down: it's the less important number (Kurt, 2026-11-20).
            let pct_n = (used * 100.0).round() as i64;
            let pct = format!(" ({pct_n}%)");
            let pct_w = g.text_w(&pct, F::NumTiny);
            g.text(&pct, rr(gx1, y, x1, y + row), F::NumTiny, drive_full_color(pct_n), Align::Right);
            g.text(&gb_short(d.total), rr(gx1, y, x1 - pct_w, y + row), F::NumSmall, DIM, Align::Right);
            y += row + g.s(3);
        }
    }

    /// Click a drive: open it in Explorer (2026-11-21, v1.2).
    fn click(&mut self, x: i32, y: i32, dbl: bool) -> Action {
        if dbl {
            return Action::None; // the first click already opened it
        }
        let hit_i = self.zones.borrow().iter().find(|(r, _)| hit(r, x, y)).map(|z| z.1);
        match hit_i.and_then(|i| self.disks.drives.get(i)) {
            Some(d) => Action::Open(format!("{}:\\", d.letter)),
            None => Action::None,
        }
    }

    fn hover(&self, x: i32, y: i32) -> Option<String> {
        let i = self.zones.borrow().iter().find(|(r, _)| hit(r, x, y)).map(|z| z.1)?;
        let d = self.disks.drives.get(i)?;
        let used = d.total.saturating_sub(d.free);
        let pct = if d.total > 0 { used as f64 / d.total as f64 * 100.0 } else { 0.0 };
        let name = if d.label.is_empty() { format!("{}: drive", d.letter) } else { format!("{}: {}", d.letter, d.label) };
        let busy = match d.busy {
            Some(b) => format!("{:.0}% busy right now", b * 100.0),
            None => "activity not available".into(),
        };
        Some(format!(
            "{name}\n{} total \u{00B7} {} used ({pct:.0}%) \u{00B7} {} free\n{busy}\nClick: open in Explorer",
            gb1(d.total),
            gb1(used),
            gb1(d.free)
        ))
    }
}

// ---------------------------------------------------------------------------
// Network, in the old Network Meter's colours (Kurt, 2026-11-20): green adapter
// name, blue info rows, orange firewall, green upload, yellow download.
// ---------------------------------------------------------------------------

pub struct NetG {
    net: Net,
    down_hist: Vec<f32>,
    up_hist: Vec<f32>,
    sess: (u64, u64),
    total: (u64, u64),
    seen_ip: u64,
    last_lan: Option<String>,
    wan_zone: RefCell<RECT>,
    /// The Int IP row: click copies the address (2026-11-21, v1.2; the old meter did too).
    lan_zone: RefCell<RECT>,
    copied_at: Option<std::time::Instant>,
    samples: u64,
    chart: RefCell<ScrollChart>,
}

fn totals_path() -> Option<std::path::PathBuf> {
    data_dir().map(|d| d.join("network_totals.txt"))
}

impl NetG {
    pub fn new() -> Self {
        let net = Net::new();
        let total = totals_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| {
                let mut it = s.split_whitespace().map(|x| x.parse::<u64>().ok());
                Some((it.next()??, it.next()??))
            })
            .unwrap_or((0, 0));
        let lan = net.info.lan_ip.clone();
        netinfo::request_ext_ip();
        NetG {
            net,
            down_hist: Vec::new(),
            up_hist: Vec::new(),
            sess: (0, 0),
            total,
            seen_ip: 0,
            last_lan: lan,
            wan_zone: RefCell::new(RECT::default()),
            lan_zone: RefCell::new(RECT::default()),
            copied_at: None,
            samples: 0,
            chart: RefCell::new(ScrollChart::default()),
        }
    }

    fn save_totals(&self) {
        if let Some(p) = totals_path() {
            if let Err(e) = std::fs::write(&p, format!("{} {}", self.total.0, self.total.1)) {
                crate::util::note_write_error("save", &p, &e);
            }
        }
    }
}

impl Gadget for NetG {
    fn name(&self) -> &'static str {
        "network"
    }

    fn height(&self) -> i32 {
        14 + 12 * 5 + 3 + 13 * 2 + 2 + 24 + 3 + 12 * 2
    }

    fn tick(&mut self, _now: &SYSTEMTIME, sec: u64) -> bool {
        let (d, u) = self.net.sample_speeds();
        self.sess = (self.sess.0 + d, self.sess.1 + u);
        self.total = (self.total.0 + d, self.total.1 + u);
        push_hist(&mut self.down_hist, self.net.down as f32, MAX_HISTORY);
        push_hist(&mut self.up_hist, self.net.up as f32, MAX_HISTORY);
        self.samples += 1;
        if sec % 10 == 1 {
            self.net.refresh_info();
            if self.net.info.lan_ip != self.last_lan {
                self.last_lan = self.net.info.lan_ip.clone();
                netinfo::request_ext_ip(); // network changed: the outside address may have too
            }
        }
        if sec % 30 == 2 {
            self.net.refresh_firewall();
        }
        if sec % 1800 == 0 {
            netinfo::request_ext_ip();
        }
        if sec % 60 == 0 {
            self.save_totals();
        }
        true
    }

    fn poll(&mut self) -> bool {
        let g = netinfo::EXT_IP_GEN.load(SeqCst);
        if g != self.seen_ip {
            self.seen_ip = g;
            return true;
        }
        false
    }

    fn draw(&self, g: &Gfx, r: RECT) {
        let (x0, x1) = (r.left, r.right);
        let mut y = r.top;
        let i = &self.net.info;
        let lh = g.s(12);
        let label_w = g.s(40);

        // Header: white title, status dot + connection type.
        g.text("NETWORK", rr(x0, y, x1, y + g.s(14)), F::Caps, TEXT, Align::Left);
        let kind = if !i.connected { "Offline" } else if i.wifi { "Wi-Fi" } else { "Ethernet" };
        let kw = g.text_w(kind, F::Small);
        g.text(kind, rr(x0, y, x1, y + g.s(14)), F::Small, OLD_BLUE, Align::Right);
        g.circle(
            (x1 - kw - g.s(7)) as f32,
            y as f32 + g.sf(7.0),
            g.sf(3.0),
            if i.connected { OLD_GREEN } else { FAINT },
        );
        y += g.s(14);

        // Adapter (green), like the old meter's interface line.
        let name = if i.wifi { i.ssid.clone().unwrap_or_else(|| i.adapter.clone()) } else { i.model.clone() };
        g.text(if name.is_empty() { "--" } else { &name }, rr(x0, y, x1, y + lh), F::Small, OLD_GREEN, Align::Left);
        y += lh;

        // Info rows in blue.
        if i.wifi {
            g.text("Signal", rr(x0, y, x0 + label_w, y + lh), F::Small, OLD_BLUE, Align::Left);
            match i.signal {
                Some(s) => {
                    g.text(&format!("{s}%"), rr(x0 + label_w, y, x0 + g.s(70), y + lh), F::NumSmall, OLD_BLUE, Align::Left);
                    g.bar(rr(x0 + g.s(72), y + lh / 2 - g.s(1), x1, y + lh / 2 + g.s(2)), s as f64 / 100.0, OLD_BLUE);
                }
                None => g.text("--", rr(x0 + label_w, y, x1, y + lh), F::NumSmall, OLD_BLUE, Align::Left),
            }
        } else {
            g.text("Link", rr(x0, y, x0 + label_w, y + lh), F::Small, OLD_BLUE, Align::Left);
            let link = match i.link_mbps {
                Some(m) if m >= 1000 && m % 1000 == 0 => format!("{} Gbps", m / 1000),
                Some(m) if m >= 1000 => format!("{:.1} Gbps", m as f64 / 1000.0),
                Some(m) if m > 0 => format!("{m} Mbps"),
                _ => "--".into(),
            };
            g.text(&link, rr(x0 + label_w, y, x1, y + lh), F::NumSmall, OLD_BLUE, Align::Right);
        }
        y += lh;

        *self.lan_zone.borrow_mut() = rr(x0, y, x1, y + lh);
        g.text("Int IP", rr(x0, y, x0 + label_w, y + lh), F::Small, OLD_BLUE, Align::Left);
        // "copied" for a moment after a click copies the address.
        if self.copied_at.is_some_and(|t| t.elapsed().as_millis() < 1500) {
            g.text("copied \u{2713}", rr(x0 + label_w, y, x1, y + lh), F::Small, OLD_GREEN, Align::Right);
        } else {
            g.text(i.lan_ip.as_deref().unwrap_or("--"), rr(x0 + label_w, y, x1, y + lh), F::NumSmall, OLD_BLUE, Align::Right);
        }
        y += lh;

        *self.wan_zone.borrow_mut() = rr(x0, y, x1, y + lh);
        g.text("Ext IP", rr(x0, y, x0 + label_w, y + lh), F::Small, OLD_BLUE, Align::Left);
        let ext = netinfo::EXT_IP.lock().unwrap().clone();
        let ext = if netinfo::ext_ip_busy() && ext.is_none() { "\u{2026}".to_string() } else { ext.unwrap_or_else(|| "--".into()) };
        g.text(&ext, rr(x0 + label_w, y, x1, y + lh), F::NumSmall, OLD_BLUE, Align::Right);
        y += lh;

        g.text("VPN", rr(x0, y, x0 + g.s(26), y + lh), F::Small, OLD_BLUE, Align::Left);
        g.text(if i.vpn { "On" } else { "Off" }, rr(x0 + g.s(26), y, x0 + g.s(56), y + lh), F::Small, OLD_BLUE, Align::Left);
        match i.firewall {
            Some((on, profile)) => {
                // Orange like the old meter; red if the firewall is actually off.
                let txt = format!("FW {} \u{00B7} {profile}", if on { "On" } else { "Off" });
                g.text(&txt, rr(x0 + g.s(56), y, x1, y + lh), F::Small, if on { OLD_ORANGE } else { RED }, Align::Right);
            }
            None => g.text("FW --", rr(x0 + g.s(56), y, x1, y + lh), F::Small, OLD_ORANGE, Align::Right),
        }
        y += lh + g.s(3);

        // Speeds (MB/s, Kurt's old "M units"): upload green, download yellow, old meter order.
        let sh = g.s(13);
        g.text("\u{2191} Up", rr(x0, y, x1, y + sh), F::Small, OLD_GREEN, Align::Left);
        g.text(&rate_m(self.net.up, false), rr(x0, y, x1, y + sh), F::NumSmall, OLD_GREEN, Align::Right);
        y += sh;
        g.text("\u{2193} Down", rr(x0, y, x1, y + sh), F::Small, OLD_YELLOW, Align::Left);
        g.text(&rate_m(self.net.down, false), rr(x0, y, x1, y + sh), F::NumSmall, OLD_YELLOW, Align::Right);
        y += sh + g.s(2);

        // Graph: two lines, upload green and download yellow, on one auto scale.
        let gr = rr(x0, y, x1, y + g.s(24));
        // Scale to the busiest visible second, rounded up to a 1-2-5 step (min 10 kB/s).
        let visible = (gr.right - gr.left).max(1) as usize;
        let tail_max = |v: &Vec<f32>| v[v.len().saturating_sub(visible)..].iter().cloned().fold(0.0f32, f32::max);
        let top = nice_top(tail_max(&self.down_hist).max(tail_max(&self.up_hist)), 10_000.0);
        let lw = g.sf(1.2);
        let series = [
            Series { vals: &self.down_hist, color: OLD_YELLOW, width: lw },
            Series { vals: &self.up_hist, color: OLD_GREEN, width: lw },
        ];
        self.chart.borrow_mut().draw(g, gr, self.samples, &series, top, ChartKind::Lines);
        y += g.s(24) + g.s(3);

        // Session and lifetime totals: label blue, upload green, download yellow.
        let tot = |label: &str, (d, u): (u64, u64), y: i32| {
            g.text(label, rr(x0, y, x0 + label_w, y + lh), F::Small, OLD_BLUE, Align::Left);
            let down = format!("\u{2193}{}", bytes_short(d as f64));
            let dw = g.text_w(&down, F::NumSmall);
            g.text(&down, rr(x0 + label_w, y, x1, y + lh), F::NumSmall, OLD_YELLOW, Align::Right);
            g.text(
                &format!("\u{2191}{}", bytes_short(u as f64)),
                rr(x0 + label_w, y, x1 - dw - g.s(5), y + lh),
                F::NumSmall,
                OLD_GREEN,
                Align::Right,
            );
        };
        tot("Session", self.sess, y);
        tot("Total", self.total, y + lh);
    }

    /// Ext IP row: refresh it. Int IP row: copy it. Double-click elsewhere: Windows'
    /// network settings (2026-11-21, v1.2; the old meter opened Network and Sharing Center).
    fn click(&mut self, x: i32, y: i32, dbl: bool) -> Action {
        let on_wan = hit(&self.wan_zone.borrow(), x, y);
        let on_lan = hit(&self.lan_zone.borrow(), x, y);
        if dbl {
            return if on_wan || on_lan { Action::None } else { Action::Open("ms-settings:network-status".into()) };
        }
        if on_wan {
            Action::RefreshExtIp
        } else if on_lan {
            match self.net.info.lan_ip.clone() {
                Some(ip) => {
                    self.copied_at = Some(std::time::Instant::now());
                    Action::Copy(ip)
                }
                None => Action::None,
            }
        } else {
            Action::None
        }
    }

    fn hover(&self, x: i32, y: i32) -> Option<String> {
        let i = &self.net.info;
        if hit(&self.lan_zone.borrow(), x, y) {
            return Some(format!("Internal IP {}\nClick to copy it", i.lan_ip.as_deref().unwrap_or("--")));
        }
        if hit(&self.wan_zone.borrow(), x, y) {
            let ext = netinfo::EXT_IP.lock().unwrap().clone().unwrap_or_else(|| "--".into());
            return Some(format!("External IP {ext}\nClick to look it up again"));
        }
        if !i.connected {
            return Some("Not connected\nDouble-click: network settings".into());
        }
        let mut s = String::new();
        s.push_str(if i.model.is_empty() { &i.adapter } else { &i.model });
        let kind = if i.wifi { "Wi-Fi" } else { "Ethernet" };
        let link = match i.link_mbps {
            Some(m) if m >= 1000 => format!("{:.1} Gbps", m as f64 / 1000.0),
            Some(m) if m > 0 => format!("{m} Mbps"),
            _ => "--".into(),
        };
        if i.adapter.is_empty() || i.adapter.eq_ignore_ascii_case(kind) {
            s.push_str(&format!("\n{kind} \u{00B7} link {link}"));
        } else {
            s.push_str(&format!("\n{} \u{00B7} {kind} \u{00B7} link {link}", i.adapter));
        }
        if i.wifi {
            s.push_str(&format!(
                "\nWi-Fi {} \u{00B7} signal {}",
                i.ssid.as_deref().unwrap_or("(name hidden by Windows)"),
                i.signal.map_or("--".into(), |v| format!("{v}%"))
            ));
        }
        if let Some(mac) = &i.mac {
            s.push_str(&format!("\nMAC {mac}"));
        }
        s.push_str(&format!(
            "\nIPv4 {} \u{00B7} gateway {}",
            i.lan_ip.as_deref().unwrap_or("--"),
            i.gateway.as_deref().unwrap_or("--")
        ));
        if !i.dns.is_empty() {
            s.push_str(&format!("\nDNS {}", i.dns.join(", ")));
        }
        s.push_str(&format!("\nVPN {}", if i.vpn { "on" } else { "off" }));
        s.push_str("\nDouble-click: network settings");
        Some(s)
    }

    fn on_exit(&mut self) {
        self.save_totals();
    }
}

// ---------------------------------------------------------------------------
// Top Five processes by CPU
// ---------------------------------------------------------------------------

/// What Top Five ranks by. Click the title to switch (2026-11-21, v1.2). Handles would
/// have caught the personal OneDrive leak (560K handles) that made the HP sluggish.
#[derive(Clone, Copy, PartialEq)]
enum TopMode {
    Cpu,
    Memory,
    Handles,
}

impl TopMode {
    fn load() -> Self {
        match settings::get("top_mode").as_deref() {
            Some("memory") => TopMode::Memory,
            Some("handles") => TopMode::Handles,
            _ => TopMode::Cpu,
        }
    }
    fn key(self) -> &'static str {
        match self {
            TopMode::Cpu => "cpu",
            TopMode::Memory => "memory",
            TopMode::Handles => "handles",
        }
    }
    fn title(self) -> &'static str {
        match self {
            TopMode::Cpu => "TOP 5 \u{00B7} CPU",
            TopMode::Memory => "TOP 5 \u{00B7} MEMORY",
            TopMode::Handles => "TOP 5 \u{00B7} HANDLES",
        }
    }
    fn next(self) -> Self {
        match self {
            TopMode::Cpu => TopMode::Memory,
            TopMode::Memory => TopMode::Handles,
            TopMode::Handles => TopMode::Cpu,
        }
    }
}

/// Handles: orange from 50K, red from 200K (normal heavy apps sit in the low thousands).
const HANDLES_WARN: f64 = 50_000.0;
const HANDLES_CRIT: f64 = 200_000.0;
/// Memory: share of the machine's RAM, orange from 10%, red from 25%.
const MEM_WARN: f64 = 0.10;
const MEM_CRIT: f64 = 0.25;

pub struct TopG {
    procs: Procs,
    all: Vec<ProcRow>,
    have_cpu: bool,
    rows: Vec<ProcRow>,
    mode: TopMode,
    total_mem: u64,
    title_zone: RefCell<RECT>,
    row_zones: RefCell<Vec<RECT>>,
}

impl TopG {
    pub fn new() -> Self {
        let mut procs = Procs::new();
        let (all, _) = procs.sample_all(); // baseline for CPU; memory and handles are ready now
        let mut t = TopG {
            procs,
            all,
            have_cpu: false,
            rows: Vec::new(),
            mode: TopMode::load(),
            total_mem: sys::memory().0,
            title_zone: RefCell::new(RECT::default()),
            row_zones: RefCell::new(Vec::new()),
        };
        t.rank();
        t
    }

    fn rank(&mut self) {
        let mut v = self.all.clone();
        match self.mode {
            TopMode::Cpu => v.sort_by(|a, b| b.cpu.partial_cmp(&a.cpu).unwrap_or(std::cmp::Ordering::Equal)),
            TopMode::Memory => v.sort_by(|a, b| b.mem.cmp(&a.mem)),
            TopMode::Handles => v.sort_by(|a, b| b.handles.cmp(&a.handles)),
        }
        v.truncate(5);
        self.rows = v;
    }
}

impl Gadget for TopG {
    fn name(&self) -> &'static str {
        "top"
    }

    fn height(&self) -> i32 {
        14 + 5 * 12
    }

    fn tick(&mut self, _now: &SYSTEMTIME, sec: u64) -> bool {
        if sec % 3 != 0 {
            return false;
        }
        let (all, have_cpu) = self.procs.sample_all();
        self.all = all;
        self.have_cpu = have_cpu;
        self.rank();
        true
    }

    fn draw(&self, g: &Gfx, r: RECT) {
        let (x0, x1) = (r.left, r.right);
        let mut y = r.top;
        *self.title_zone.borrow_mut() = rr(x0, y, x1, y + g.s(14));
        g.text(self.mode.title(), rr(x0, y, x1, y + g.s(14)), F::Caps, FAINT, Align::Left);
        y += g.s(14);
        let mut zones = self.row_zones.borrow_mut();
        zones.clear();
        if self.rows.is_empty() || (self.mode == TopMode::Cpu && !self.have_cpu) {
            g.text("measuring\u{2026}", rr(x0, y, x1, y + g.s(12)), F::Small, FAINT, Align::Left);
            return;
        }
        let rh = g.s(12);
        for p in &self.rows {
            zones.push(rr(x0, y, x1, y + rh));
            g.text(&p.name, rr(x0, y, x1 - g.s(42), y + rh), F::Small, DIM, Align::Left);
            let (txt, c) = match self.mode {
                TopMode::Cpu => (format!("{:.1}%", p.cpu), level(p.cpu as f64 / 100.0, PROC_WARN, PROC_CRIT)),
                TopMode::Memory => (mem_short(p.mem), level(frac(p.mem, self.total_mem), MEM_WARN, MEM_CRIT)),
                TopMode::Handles => (count_short(p.handles as u64), level(p.handles as f64, HANDLES_WARN, HANDLES_CRIT)),
            };
            g.text(&txt, rr(x1 - g.s(42), y, x1, y + rh), F::NumSmall, c, Align::Right);
            y += rh;
        }
    }

    /// Title: switch CPU -> Memory -> Handles (remembered). Double-click a row: Task Manager.
    fn click(&mut self, x: i32, y: i32, dbl: bool) -> Action {
        if hit(&self.title_zone.borrow(), x, y) {
            if dbl {
                return Action::None; // the first click already switched
            }
            self.mode = self.mode.next();
            settings::set("top_mode", self.mode.key());
            self.rank();
            return Action::Redraw;
        }
        if dbl { Action::Open("taskmgr.exe".into()) } else { Action::None }
    }

    fn hover(&self, x: i32, y: i32) -> Option<String> {
        if hit(&self.title_zone.borrow(), x, y) {
            return Some("Top 5 processes\nClick to switch: CPU \u{2192} Memory \u{2192} Handles\nDouble-click a row: Task Manager".into());
        }
        let i = self.row_zones.borrow().iter().position(|r| hit(r, x, y))?;
        let p = self.rows.get(i)?;
        Some(format!(
            "{} (process {})\nCPU {:.1}% of the machine\nMemory {} (private)\nHandles {}",
            p.name,
            p.pid,
            p.cpu,
            mem_short(p.mem),
            thousands(p.handles as u64)
        ))
    }
}

// ---------------------------------------------------------------------------
// Battery (2026-11-21, v1.2): laptops only; not offered on a machine without one.
// ---------------------------------------------------------------------------

pub struct BatteryG {
    b: Option<Battery>,
}

impl BatteryG {
    pub fn new() -> Self {
        BatteryG { b: sys::battery() }
    }

    fn status(b: &Battery) -> String {
        let mut s = if b.on_ac {
            if b.charging {
                "Plugged in \u{00B7} charging".to_string()
            } else if b.pct == Some(100) {
                "Plugged in \u{00B7} full".to_string()
            } else {
                "Plugged in".to_string()
            }
        } else {
            match b.secs_left {
                Some(s) => format!("On battery \u{00B7} {} left", duration_short(s as u64)),
                None => "On battery".to_string(),
            }
        };
        if b.saver {
            s.push_str(" \u{00B7} saver");
        }
        s
    }
}

/// Low charge is the problem: red at 20% or under, orange at 40% or under.
fn battery_color(pct: u8) -> u32 {
    if pct <= 20 {
        RED
    } else if pct <= 40 {
        ORANGE
    } else {
        GREEN
    }
}

impl Gadget for BatteryG {
    fn name(&self) -> &'static str {
        "battery"
    }

    fn height(&self) -> i32 {
        14 + 10 + 12
    }

    fn tick(&mut self, _now: &SYSTEMTIME, sec: u64) -> bool {
        if sec % 10 != 0 {
            return false;
        }
        let b = sys::battery();
        let changed = b != self.b;
        self.b = b;
        changed
    }

    fn draw(&self, g: &Gfx, r: RECT) {
        let (x0, x1) = (r.left, r.right);
        let mut y = r.top;
        g.text("BATTERY", rr(x0, y, x1, y + g.s(14)), F::Caps, TEXT, Align::Left);
        let Some(b) = &self.b else {
            g.text("no battery", rr(x0, y, x1, y + g.s(14)), F::Small, FAINT, Align::Right);
            return;
        };
        let pct = b.pct.unwrap_or(0);
        let c = battery_color(pct);
        g.text(&b.pct.map_or("--".into(), |p| format!("{p}%")), rr(x0, y, x1, y + g.s(14)), F::NumMid, c, Align::Right);
        y += g.s(14);
        g.bar(rr(x0, y + g.s(2), x1, y + g.s(7)), pct as f64 / 100.0, c);
        y += g.s(10);
        g.text(&Self::status(b), rr(x0, y, x1, y + g.s(12)), F::Small, DIM, Align::Left);
    }

    fn hover(&self, _x: i32, _y: i32) -> Option<String> {
        let b = self.b.as_ref()?;
        Some(format!(
            "Battery {}\n{}\nBattery saver {}",
            b.pct.map_or("--".into(), |p| format!("{p}%")),
            Self::status(b),
            if b.saver { "on" } else { "off" }
        ))
    }
}

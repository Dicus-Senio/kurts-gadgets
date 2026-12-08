//! Panels: layout, the panel list and its saved order, drag and drop, mouse-wheel
//! scrolling, and painting the strip (1.4: split out of main.rs).

use std::ffi::c_void;
use std::sync::atomic::Ordering::SeqCst;

use windows::Win32::Foundation::{
    HWND, RECT,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect,
    IDC_SIZENS, LoadCursorW, SetCursor,
};

use crate::{App, DEFAULT_ORDER, Drag, gadget_available, GAP, invalidate, MAIN_HWND, MARGIN, PAD_X, PAD_Y, settings, tip, ui_dpi, util, WHEEL_STEP, with_app, with_render};
use crate::gadgets::{BatteryG, Calendar, ClockG, CpuG, DrivesG, Gadget, NetG, TopG};
use crate::gfx::{BG, CYAN, FAINT, Fonts, Gfx, LINE, PANEL};
use crate::render::Frame;
use crate::util::log;
use crate::weather::WeatherG;

pub(crate) fn sc(v: i32, dpi: u32) -> i32 {
    (v * dpi as i32 + 48) / 96
}

/// Panel rectangles in window pixels, already shifted up by the scroll distance, so
/// painting, clicks and drag-and-drop all work on them unchanged.
pub(crate) fn layout(app: &mut App, w: i32, h: i32, dpi: u32) {
    let (margin, gap, pad) = (sc(MARGIN, dpi), sc(GAP, dpi), sc(PAD_Y, dpi));
    app.heights = app.gadgets.iter().map(|g| g.height()).collect();
    let panels: Vec<i32> = app.heights.iter().map(|&gh| sc(gh, dpi) + 2 * pad).collect();
    app.content_h = 2 * margin + panels.iter().sum::<i32>() + gap * (panels.len() as i32 - 1).max(0);
    // Taller than the strip = scrollable; otherwise always at the top.
    app.scroll = app.scroll.clamp(0, (app.content_h - h).max(0));
    let overflow = app.content_h > h;
    if overflow != app.overflow {
        app.overflow = overflow;
        log(&if overflow {
            format!("panels {} px > strip {} px: mouse-wheel scrolling on", app.content_h, h)
        } else {
            format!("panels {} px fit the strip ({} px): no scrolling", app.content_h, h)
        });
    }
    let mut y = margin - app.scroll;
    app.rects = panels
        .iter()
        .map(|&ph| {
            let r = RECT { left: margin, top: y, right: w - margin, bottom: y + ph };
            y += ph + gap;
            r
        })
        .collect();
    app.layout_for = (w, h, dpi);
}

/// Mouse wheel: scroll the panels when they don't fit. `delta` is +120 per notch up.
pub(crate) fn on_wheel(hwnd: HWND, delta: i32) {
    let changed = with_app(|app| {
        let (_, h, dpi) = app.layout_for;
        let max = (app.content_h - h).max(0);
        if dpi == 0 || max == 0 || app.drag.map_or(false, |d| d.active) {
            return false;
        }
        let new = (app.scroll - delta * sc(WHEEL_STEP, dpi) / 120).clamp(0, max);
        if new == app.scroll {
            return false;
        }
        app.scroll = new;
        app.layout_for = (0, 0, 0); // re-lay out at the new position on the next paint
        true
    })
    .unwrap_or(false);
    if changed {
        invalidate(hwnd, &[], true);
    }
}

pub(crate) fn content_rect(r: RECT, dpi: u32) -> RECT {
    RECT {
        left: r.left + sc(PAD_X, dpi),
        top: r.top + sc(PAD_Y, dpi),
        right: r.right - sc(PAD_X, dpi),
        bottom: r.bottom - sc(PAD_Y, dpi),
    }
}

pub(crate) fn intersects(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// The saved panel order (settings "order"), with any panel it doesn't mention
/// added in the default order.
pub(crate) fn saved_order() -> Vec<&'static str> {
    let saved = settings::get("order").unwrap_or_default();
    let mut names: Vec<&'static str> = saved
        .split(',')
        .filter_map(|s| DEFAULT_ORDER.iter().find(|d| **d == s.trim()).copied())
        .collect();
    for d in DEFAULT_ORDER {
        if !names.contains(&d) {
            names.push(d);
        }
    }
    names
}

/// Panels turned off from the right-click Gadgets list (settings "hidden").
/// Kurt, 2026-11-21: "need the ability to turn on/off the different gadgets."
pub(crate) fn hidden_gadgets() -> Vec<String> {
    settings::get("hidden")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn make_gadget(name: &str, now: &windows::Win32::Foundation::SYSTEMTIME) -> Box<dyn Gadget> {
    match name {
        "clock" => Box::new(ClockG::new(now)),
        "calendar" => Box::new(Calendar::new(now)),
        "weather" => Box::new(WeatherG::new()),
        "cpu" => Box::new(CpuG::new()),
        "drives" => Box::new(DrivesG::new()),
        "network" => Box::new(NetG::new()),
        "battery" => Box::new(BatteryG::new()),
        _ => Box::new(TopG::new()),
    }
}

pub(crate) fn build_gadgets(only: &Option<Vec<String>>) -> Vec<Box<dyn Gadget>> {
    let want = |name: &str| only.as_ref().map_or(true, |l| l.iter().any(|x| x == name));
    let hidden = hidden_gadgets();
    let now = util::now();
    let mut v: Vec<Box<dyn Gadget>> = Vec::new();
    for name in saved_order() {
        if !want(name) || hidden.iter().any(|h| h == name) || !gadget_available(name) {
            continue;
        }
        v.push(make_gadget(name, &now));
    }
    if v.is_empty() {
        // Never start blank (e.g. a hand-edited settings file hiding everything).
        v.push(make_gadget("clock", &now));
    }
    v
}

/// Add a panel back at its place in the saved order (it starts fresh).
pub(crate) fn insert_gadget(app: &mut App, name: &str, now: &windows::Win32::Foundation::SYSTEMTIME) {
    let order = saved_order();
    let rank = |n: &str| order.iter().position(|o| *o == n).unwrap_or(usize::MAX);
    let at = app.gadgets.iter().filter(|g| rank(g.name()) < rank(name)).count();
    app.gadgets.insert(at, make_gadget(name, now));
}

/// Turn one panel off or on from the right-click Gadgets list, and remember it.
/// A panel turned back on starts fresh (its graphs refill over the next minutes)
/// and goes back to its place in the saved order.
pub(crate) fn toggle_gadget(hwnd: HWND, name: &'static str) {
    let now = util::now();
    with_app(|app| {
        let mut hidden = hidden_gadgets();
        if let Some(i) = app.gadgets.iter().position(|g| g.name() == name) {
            if app.gadgets.len() <= 1 {
                return; // always keep at least one panel
            }
            let mut g = app.gadgets.remove(i);
            g.on_exit(); // e.g. Network saves its lifetime totals
            if !hidden.iter().any(|h| h == name) {
                hidden.push(name.to_string());
            }
            log(&format!("gadget turned off: {name}"));
        } else {
            hidden.retain(|h| h != name);
            insert_gadget(app, name, &now);
            log(&format!("gadget turned on: {name}"));
        }
        settings::set("hidden", &hidden.join(","));
        app.layout_for = (0, 0, 0);
    });
    invalidate(hwnd, &[], true);
}

/// Save the current order, keeping panels hidden by --gadgets in their saved places.
pub(crate) fn save_order(app: &App) {
    let mut names: Vec<&'static str> = app.gadgets.iter().map(|g| g.name()).collect();
    for n in saved_order() {
        if !names.contains(&n) {
            names.push(n);
        }
    }
    settings::set("order", &names.join(","));
    log(&format!("panel order saved: {}", names.join(",")));
}

/// Paint the strip with Direct2D (1.4). Only the panels inside the update region are
/// drawn again; the rest of the canvas keeps last frame's pixels.
pub(crate) fn paint(hwnd: HWND) {
    let rc_paint;
    let mut client = RECT::default();
    let dpi;
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let _ = BeginPaint(hwnd, &mut ps);
        rc_paint = ps.rcPaint;
        let _ = EndPaint(hwnd, &ps);
        let _ = GetClientRect(hwnd, &mut client);
        dpi = ui_dpi(GetDpiForWindow(hwnd).max(96));
    }
    let (w, h) = (client.right, client.bottom);
    if w <= 0 || h <= 0 {
        return;
    }
    let shown = with_render(|rd| {
        with_app(|app| {
            let mut full = false;
            if app.fonts.as_ref().map_or(true, |f| f.dpi != dpi) {
                app.fonts = Fonts::new(&rd.fx.dwrite, dpi, &app.mono);
                full = true;
            }
            if app.layout_for != (w, h, dpi) {
                layout(app, w, h, dpi);
                full = true;
            }
            let app = &*app;
            let Some(fonts) = app.fonts.as_ref() else { return Frame::Failed };
            rd.frame(hwnd, w, h, |c, fresh| {
                let area = if full || fresh { client } else { rc_paint };
                let g = Gfx::new(c, dpi, fonts);
                g.fill(area, BG);
                let mut dirty = vec![area];
                let dragging = app.drag.filter(|d| d.active);
                for (i, (gad, r)) in app.gadgets.iter().zip(&app.rects).enumerate() {
                    if !intersects(r, &area) {
                        continue;
                    }
                    g.fill(*r, BG); // clear the whole panel so smooth edges never build up
                    if dragging.map_or(false, |d| d.from == i) {
                        // The panel being dragged gets a cyan outline.
                        g.rrect(*r, g.sf(6.0), CYAN);
                        let b = g.s(2);
                        let inner = RECT { left: r.left + b, top: r.top + b, right: r.right - b, bottom: r.bottom - b };
                        g.rrect(inner, g.sf(5.0), PANEL);
                    } else {
                        g.rrect(*r, g.sf(6.0), PANEL);
                    }
                    gad.draw(&g, content_rect(*r, dpi));
                    dirty.push(*r);
                }
                if let Some(d) = dragging {
                    // Where it will land: a cyan line in the gap.
                    if let Some(y) = drop_line_y(&app.rects, d.to, sc(GAP, dpi)) {
                        let x0 = sc(MARGIN, dpi);
                        let line = RECT { left: x0, top: y - g.s(2), right: w - x0, bottom: y + g.s(2) };
                        g.rrect(line, g.sf(2.0), CYAN);
                        dirty.push(line);
                    }
                }
                if app.content_h > h {
                    // Scroll bar in the right margin: a faint track the strip's height and a
                    // light thumb sized to the visible share, placed at the scroll position.
                    let margin = sc(MARGIN, dpi);
                    let tw = (margin * 3 / 5).max(2);
                    let x0 = w - margin + (margin - tw) / 2;
                    let (top, track_h) = (margin, h - 2 * margin);
                    let thumb_h = (track_h * h / app.content_h).max(sc(24, dpi)).min(track_h);
                    let max = app.content_h - h;
                    let thumb_y = top + (track_h - thumb_h) * app.scroll / max.max(1);
                    let rad = tw as f32 / 2.0;
                    let track = RECT { left: x0, top, right: x0 + tw, bottom: top + track_h };
                    g.fill(RECT { left: w - margin, top: 0, right: w, bottom: h }, BG);
                    g.rrect(track, rad, LINE);
                    g.rrect(RECT { left: x0, top: thumb_y, right: x0 + tw, bottom: thumb_y + thumb_h }, rad, FAINT);
                    dirty.push(RECT { left: w - margin, top: 0, right: w, bottom: h });
                }
                dirty
            })
        })
    })
    .flatten();
    if matches!(shown, Some(Frame::Lost)) {
        repaint_all();
    }
}

/// Paint every window of ours again from scratch (after the drawing device was lost).
pub(crate) fn repaint_all() {
    let main = HWND(MAIN_HWND.load(SeqCst) as *mut c_void);
    with_app(|app| app.layout_for = (0, 0, 0));
    unsafe {
        if !main.0.is_null() {
            let _ = InvalidateRect(Some(main), None, false);
        }
        if tip::tip_visible() {
            let _ = InvalidateRect(Some(tip::tip_hwnd()), None, false);
        }
    }
}

// ---------------------------------------------------------------------------
// Panel order: drag and drop, reset
// ---------------------------------------------------------------------------

/// Y of the drop line for gap `to` (0 = above the first panel, n = below the last).
pub(crate) fn drop_line_y(rects: &[RECT], to: usize, gap: i32) -> Option<i32> {
    let n = rects.len();
    if n == 0 {
        return None;
    }
    Some(if to == 0 {
        rects[0].top - gap / 2
    } else if to >= n {
        rects[n - 1].bottom + gap / 2
    } else {
        (rects[to - 1].bottom + rects[to].top) / 2
    })
}

pub(crate) fn on_drag_move(hwnd: HWND, y: i32) {
    let dpi = ui_dpi(unsafe { GetDpiForWindow(hwnd) }.max(96));
    let redraw = with_app(|app| {
        let mut d = app.drag?;
        let mut changed = false;
        if !d.active && (y - d.start_y).abs() > sc(6, dpi) {
            d.active = true;
            changed = true;
        }
        if d.active {
            let to = app.rects.iter().filter(|r| (r.top + r.bottom) / 2 < y).count();
            changed |= to != d.to;
            d.to = to;
        }
        app.drag = Some(d);
        Some((changed, d.active))
    })
    .flatten();
    if let Some((changed, active)) = redraw {
        if active {
            unsafe {
                SetCursor(Some(LoadCursorW(None, IDC_SIZENS).unwrap_or_default()));
            }
        }
        if changed {
            invalidate(hwnd, &[], true);
        }
    }
}

pub(crate) fn drop_panel(hwnd: HWND, d: Drag) {
    with_app(|app| {
        let n = app.gadgets.len();
        if d.from >= n || d.to == d.from || d.to == d.from + 1 {
            return; // dropped where it already was
        }
        let g = app.gadgets.remove(d.from);
        let dest = if d.to > d.from { d.to - 1 } else { d.to };
        app.gadgets.insert(dest.min(app.gadgets.len()), g);
        save_order(app);
        app.layout_for = (0, 0, 0);
    });
    invalidate(hwnd, &[], true);
}

pub(crate) fn reset_order(hwnd: HWND) {
    with_app(|app| {
        app.gadgets
            .sort_by_key(|g| DEFAULT_ORDER.iter().position(|d| *d == g.name()).unwrap_or(usize::MAX));
        settings::set("order", &DEFAULT_ORDER.join(","));
        log("panel order reset to default");
        app.layout_for = (0, 0, 0);
    });
    invalidate(hwnd, &[], true);
}

//! Hover details (v1.2): rest the mouse on a panel and a small pop-up to the left of
//! the strip shows more (the old gadgets' flyouts). Our own window, in the strip's
//! colours; the mouse passes through it.
//! 1.4: moved out of main.rs and drawn with Direct2D/DirectWrite like the strip.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::SeqCst};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_NONE;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, IDWriteFactory, IDWriteTextFormat,
    IDWriteTextLayout,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, EndPaint, InvalidateRect, MONITOR_DEFAULTTONEAREST, MonitorFromWindow,
    PAINTSTRUCT, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_HOVER, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetClientRect, GetWindowRect, HWND_TOPMOST, IDC_ARROW,
    IsWindowVisible, LoadCursorW, RegisterClassExW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SetWindowPos, ShowWindow, WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WNDCLASSEXW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::appbar::monitor_info;
use crate::panels::repaint_all;
use crate::util::wide;

use crate::gfx::{DIM, Pt, TEXT, TRACK, metrics, text_layout};
use crate::render::{Ctx, Frame};

pub const WM_MOUSEHOVER_MSG: u32 = 0x02A1;
pub const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
/// How long the mouse rests before the pop-up shows, ms.
const HOVER_MS: u32 = 450;
const TIP_PAD: i32 = 8;
/// Narrowest the pop-up's wrap width ever gets (only matters on a tiny screen).
const TIP_MIN_W: i32 = 200;
const TIP_BG: u32 = 0x27316b;
static TIP_HWND: AtomicIsize = AtomicIsize::new(0);
thread_local! {
    static TIP_TEXT: RefCell<String> = const { RefCell::new(String::new()) };
    /// Where the mouse rests while the pop-up is up (the timer keeps its numbers live).
    pub static HOVER_POS: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
}

pub fn tip_hwnd() -> HWND {
    HWND(TIP_HWND.load(SeqCst) as *mut c_void)
}

pub fn tip_visible() -> bool {
    let h = tip_hwnd();
    !h.0.is_null() && unsafe { IsWindowVisible(h).as_bool() }
}

/// What the panel under (x, y) has to say, if anything.
fn hover_text_at(x: i32, y: i32) -> Option<String> {
    crate::with_app(|app| {
        if app.drag.is_some() {
            return None;
        }
        let i = app.rects.iter().position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)?;
        app.gadgets[i].hover(x, y)
    })
    .flatten()
}

pub fn arm_hover(hwnd: HWND) {
    let mut t = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_HOVER | TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: HOVER_MS,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut t);
    }
}

/// The pop-up's text, laid out: a bold first line and the rest in normal weight.
/// Lines wrap only past `wrap` px (all the room left of the strip), so in practice
/// never (Kurt, 2026-11-21: "Make this wide enough that none of the text ever wraps");
/// the pop-up is as wide as its longest line.
struct TipText {
    head: IDWriteTextLayout,
    body: Option<IDWriteTextLayout>,
    head_h: i32,
    gap: i32,
    /// Whole pop-up size, padding and border included.
    w: i32,
    h: i32,
}

fn tip_format(dw: &IDWriteFactory, weight: DWRITE_FONT_WEIGHT, size: f32) -> Option<IDWriteTextFormat> {
    let face = wide("Segoe UI");
    unsafe {
        dw.CreateTextFormat(PCWSTR(face.as_ptr()), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))
            .ok()
    }
}

fn tip_text(dw: &IDWriteFactory, dpi: u32, text: &str, wrap: i32) -> Option<TipText> {
    let s = |v: i32| (v * dpi as i32 + 48) / 96;
    let size = s(11) as f32;
    let (head, body) = text.split_once('\n').unwrap_or((text, ""));
    let wrap = wrap.max(s(TIP_MIN_W)) as f32;
    let bold = tip_format(dw, DWRITE_FONT_WEIGHT_SEMI_BOLD, size)?;
    let hw: Vec<u16> = head.encode_utf16().collect();
    let head = text_layout(dw, &hw, &bold, wrap, 100_000.0)?;
    let hm = metrics(&head);
    let mut width = hm.width;
    let mut body_h = 0.0;
    let body = if body.is_empty() {
        None
    } else {
        let normal = tip_format(dw, DWRITE_FONT_WEIGHT_NORMAL, size)?;
        let bw: Vec<u16> = body.encode_utf16().collect();
        let l = text_layout(dw, &bw, &normal, wrap, 100_000.0)?;
        let m = metrics(&l);
        width = width.max(m.width);
        body_h = m.height;
        Some(l)
    };
    let gap = if body.is_some() { s(4) } else { 0 };
    let head_h = hm.height.ceil() as i32;
    // +1: never let the pop-up be a hair narrower than the text, or the last word wraps.
    let w = width.ceil() as i32 + 1 + 2 * s(TIP_PAD);
    let h = head_h + gap + body_h.ceil() as i32 + 2 * s(TIP_PAD);
    Some(TipText { head, body, head_h, gap, w, h })
}

impl TipText {
    fn draw(&self, c: &Ctx, pad: i32) {
        let x = pad as f32;
        unsafe {
            c.dc.DrawTextLayout(Pt { x, y: pad as f32 }, &self.head, c.paint(TEXT, 1.0), D2D1_DRAW_TEXT_OPTIONS_NONE);
            if let Some(body) = &self.body {
                let y = (pad + self.head_h + self.gap) as f32;
                c.dc.DrawTextLayout(Pt { x, y }, body, c.paint(DIM, 1.0), D2D1_DRAW_TEXT_OPTIONS_NONE);
            }
        }
    }
}

fn tip_dpi() -> u32 {
    let main = HWND(crate::MAIN_HWND.load(SeqCst) as *mut c_void);
    crate::ui_dpi(unsafe { GetDpiForWindow(main) }.max(96))
}

/// Show (or update) the pop-up beside the strip, level with the mouse.
fn show_tip(main: HWND, text: &str, mouse_y: i32) {
    unsafe {
        let mut tip = tip_hwnd();
        if tip.0.is_null() {
            static CLASS_DONE: AtomicBool = AtomicBool::new(false);
            let Ok(hinst) = GetModuleHandleW(None) else { return };
            let class = w!("KurtsGadgetsTip");
            if !CLASS_DONE.swap(true, SeqCst) {
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(tip_proc),
                    hInstance: hinst.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    lpszClassName: class,
                    ..Default::default()
                };
                RegisterClassExW(&wc);
            }
            let Ok(h) = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst.into()),
                None,
            ) else {
                return;
            };
            tip = h;
            TIP_HWND.store(h.0 as isize, SeqCst);
        }
        TIP_TEXT.with(|t| *t.borrow_mut() = text.to_string());
        let dpi = tip_dpi();
        let mut strip = RECT::default();
        let _ = GetWindowRect(main, &mut strip);
        let work = monitor_info(MonitorFromWindow(main, MONITOR_DEFAULTTONEAREST)).rcWork;
        // All the room left of the strip (minus the gap and the pop-up's own padding).
        let room = (strip.left - work.left) - (6 + 2 * TIP_PAD + 8) * dpi as i32 / 96;
        let Some((w, h)) = crate::with_render(|rd| tip_text(&rd.fx.dwrite, dpi, text, room).map(|t| (t.w, t.h))).flatten()
        else {
            return;
        };
        let mut pt = POINT { x: 0, y: mouse_y };
        let _ = ClientToScreen(main, &mut pt);
        let x = strip.left - w - (6 * dpi as i32 / 96);
        let y = (pt.y - (14 * dpi as i32 / 96)).clamp(work.top, (work.bottom - h).max(work.top));
        let _ = SetWindowPos(tip, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = InvalidateRect(Some(tip), None, false);
        let _ = UpdateWindow(tip); // paint now (a brand-new pop-up showed blank for a moment)
    }
}

pub fn hide_tip() {
    let h = tip_hwnd();
    if !h.0.is_null() {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
    HOVER_POS.with(|p| p.set(None));
}

/// Re-check the hover text (mouse moved, or a tick changed the numbers) and update or hide.
pub fn refresh_tip(main: HWND, x: i32, y: i32) {
    match hover_text_at(x, y) {
        Some(t) => {
            let same = TIP_TEXT.with(|cur| *cur.borrow() == t);
            if !same || !tip_visible() {
                show_tip(main, &t, y);
            }
            HOVER_POS.with(|p| p.set(Some((x, y))));
        }
        None => hide_tip(),
    }
}

fn paint_tip(hwnd: HWND) {
    let mut rc = RECT::default();
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let _ = BeginPaint(hwnd, &mut ps);
        let _ = EndPaint(hwnd, &ps);
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let dpi = tip_dpi();
    let pad = (TIP_PAD * dpi as i32 + 48) / 96;
    let text = TIP_TEXT.with(|t| t.borrow().clone());
    let shown = crate::with_render(|rd| {
        let tt = tip_text(&rd.fx.dwrite, dpi, &text, rc.right - 2 * pad);
        rd.frame(hwnd, rc.right, rc.bottom, |c, _| {
            c.fill(rc, TRACK); // 1 px border
            c.fill(RECT { left: 1, top: 1, right: rc.right - 1, bottom: rc.bottom - 1 }, TIP_BG);
            if let Some(tt) = &tt {
                tt.draw(c, pad);
            }
            Vec::new() // the whole pop-up changed
        })
    });
    if matches!(shown, Some(Frame::Lost)) {
        repaint_all();
    }
}

unsafe extern "system" fn tip_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_NCHITTEST => LRESULT(-1), // HTTRANSPARENT: the mouse goes to whatever is below
            WM_PAINT => {
                paint_tip(hwnd);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

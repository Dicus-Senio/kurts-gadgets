//! Docking: the AppBar that reserves the screen edge, and which screen it docks on
//! (1.4: split out of main.rs).

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use windows::Win32::Foundation::{
    HWND, LPARAM, POINT, RECT,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
    MONITORINFO, MONITORINFOEXW, MonitorFromPoint, MonitorFromWindow, UpdateWindow,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{
    ABE_RIGHT, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS,
    ABN_FULLSCREENAPP, ABN_POSCHANGED, ABN_STATECHANGE, APPBARDATA, SHAppBarMessage,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, HWND_BOTTOM, HWND_TOPMOST,
    MoveWindow,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
};
use windows::core::BOOL;

use crate::{invalidate, settings, STRIP_WIDTH_DIP, ui_dpi, UI_SCALE, with_app, WM_APPBAR_CALLBACK};
use crate::panels::sc;
use crate::util::log;

pub(crate) static REGISTERED: AtomicBool = AtomicBool::new(false);
pub(crate) static DOCKING: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------------------
// Which screen the strip docks on (v1.2): right-click -> Screen. Saved as the
// monitor's device name; if that screen is gone, the main screen.
// ---------------------------------------------------------------------------

pub(crate) const ID_SCREEN_BASE: usize = 200;

pub(crate) struct Screen {
    pub(crate) h: HMONITOR,
    pub(crate) device: String,
    pub(crate) rc: RECT,
    pub(crate) primary: bool,
}

/// All screens, left to right (then top to bottom), so the numbering is stable.
pub(crate) fn screens() -> Vec<Screen> {
    unsafe extern "system" fn each(h: HMONITOR, _dc: HDC, _rc: *mut RECT, data: LPARAM) -> BOOL {
        unsafe { (*(data.0 as *mut Vec<HMONITOR>)).push(h) };
        BOOL(1)
    }
    let mut hs: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(Some(HDC::default()), None, Some(each), LPARAM(&mut hs as *mut _ as isize));
    }
    let mut v: Vec<Screen> = hs
        .into_iter()
        .map(|h| {
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            unsafe {
                let _ = GetMonitorInfoW(h, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO);
            }
            let n = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
            Screen {
                h,
                device: String::from_utf16_lossy(&mi.szDevice[..n]),
                rc: mi.monitorInfo.rcMonitor,
                primary: mi.monitorInfo.dwFlags & 1 != 0, // MONITORINFOF_PRIMARY
            }
        })
        .collect();
    v.sort_by_key(|s| (s.rc.left, s.rc.top));
    v
}

/// The screen to dock on: the saved one if it's still there, else the main screen.
pub(crate) fn target_monitor() -> HMONITOR {
    let want = settings::get("monitor").unwrap_or_default();
    if !want.is_empty() {
        if let Some(s) = screens().into_iter().find(|s| s.device.eq_ignore_ascii_case(&want)) {
            return s.h;
        }
    }
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
}

/// "Screen 2: 2560×1440, right of main"
pub(crate) fn screen_label(n: usize, s: &Screen, main: Option<&Screen>) -> String {
    let (w, h) = (s.rc.right - s.rc.left, s.rc.bottom - s.rc.top);
    let mut label = format!("Screen {n}: {w}\u{00D7}{h}");
    if s.primary {
        label.push_str(" (main)");
    } else if let Some(m) = main {
        let (cx, cy) = ((s.rc.left + s.rc.right) / 2, (s.rc.top + s.rc.bottom) / 2);
        let (mx, my) = ((m.rc.left + m.rc.right) / 2, (m.rc.top + m.rc.bottom) / 2);
        let (dx, dy) = (cx - mx, cy - my);
        let side = if dx.abs() >= dy.abs() {
            if dx > 0 { "right of main" } else { "left of main" }
        } else if dy > 0 {
            "below main"
        } else {
            "above main"
        };
        label.push_str(&format!(", {side}"));
    }
    label
}

pub(crate) fn choose_screen(hwnd: HWND, index: usize) {
    let list = screens();
    let Some(s) = list.get(index) else { return };
    settings::set("monitor", &s.device);
    log(&format!("screen chosen: {} ({})", s.device, if s.primary { "main" } else { "other" }));
    with_app(|app| app.layout_for = (0, 0, 0));
    dock(hwnd);
    invalidate(hwnd, &[], true);
}

// ---------------------------------------------------------------------------
// AppBar (docking)
// ---------------------------------------------------------------------------

pub(crate) fn appbar_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        hWnd: hwnd,
        uCallbackMessage: WM_APPBAR_CALLBACK,
        uEdge: ABE_RIGHT,
        ..Default::default()
    }
}

pub(crate) fn appbar_message(hwnd: HWND, message: u32) -> usize {
    let mut abd = appbar_data(hwnd);
    unsafe { SHAppBarMessage(message, &mut abd) }
}

pub(crate) fn register_appbar(hwnd: HWND) {
    let ok = appbar_message(hwnd, ABM_NEW) != 0;
    REGISTERED.store(ok, SeqCst);
    log(&format!("ABM_NEW (register) -> {ok}"));
}

pub(crate) fn unregister_appbar(hwnd: HWND) {
    if REGISTERED.swap(false, SeqCst) {
        appbar_message(hwnd, ABM_REMOVE);
        log("ABM_REMOVE (space given back)");
    }
}

/// Claim the strip on the right edge of the main screen and move the window there.
pub(crate) fn dock(hwnd: HWND) {
    if !REGISTERED.load(SeqCst) || DOCKING.swap(true, SeqCst) {
        return;
    }
    unsafe {
        let mon = target_monitor(); // the chosen screen (v1.2), else the main one
        let mi = monitor_info(mon);
        let dpi = monitor_dpi(mon);
        let width = sc(STRIP_WIDTH_DIP, ui_dpi(dpi));

        let mut abd = appbar_data(hwnd);
        abd.rc = RECT {
            left: mi.rcMonitor.right - width,
            top: mi.rcMonitor.top,
            right: mi.rcMonitor.right,
            bottom: mi.rcMonitor.bottom,
        };
        // Windows adjusts the rectangle for the taskbar and any other bars on this edge.
        SHAppBarMessage(ABM_QUERYPOS, &mut abd);
        // Keep our width, and stay clear of a top or bottom taskbar.
        abd.rc.left = abd.rc.right - width;
        abd.rc.top = abd.rc.top.max(mi.rcWork.top);
        abd.rc.bottom = abd.rc.bottom.min(mi.rcWork.bottom);
        SHAppBarMessage(ABM_SETPOS, &mut abd);

        let r = abd.rc;
        let _ = MoveWindow(hwnd, r.left, r.top, r.right - r.left, r.bottom - r.top, true);
        // Paint now: Explorer takes 1-3 s per ABM_SETPOS to re-arrange other windows and
        // sends ABN_POSCHANGED (another dock) right after, so waiting for the normal paint
        // left the old picture showing in the new frame for seconds (seen on Scale changes).
        let _ = UpdateWindow(hwnd);
        log(&format!(
            "docked: screen {}x{} at ({},{}), DPI {} ({}%), UI scale {}%, strip ({},{})-({},{}) = {}x{} px",
            mi.rcMonitor.right - mi.rcMonitor.left,
            mi.rcMonitor.bottom - mi.rcMonitor.top,
            mi.rcMonitor.left,
            mi.rcMonitor.top,
            dpi,
            dpi * 100 / 96,
            UI_SCALE.load(SeqCst),
            r.left,
            r.top,
            r.right,
            r.bottom,
            r.right - r.left,
            r.bottom - r.top
        ));
    }
    DOCKING.store(false, SeqCst);
}

pub(crate) fn on_appbar_notify(hwnd: HWND, code: u32, lparam: LPARAM) {
    unsafe {
        match code {
            ABN_POSCHANGED => {
                log("ABN_POSCHANGED: re-docking");
                dock(hwnd);
            }
            ABN_STATECHANGE => {
                log("ABN_STATECHANGE: re-docking");
                dock(hwnd);
            }
            ABN_FULLSCREENAPP => {
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                if lparam.0 != 0 {
                    if fullscreen_on_other_screen(hwnd) {
                        log("full-screen app on another screen: staying on top");
                    } else {
                        log("full-screen app: stepping aside");
                        let _ = SetWindowPos(hwnd, Some(HWND_BOTTOM), 0, 0, 0, 0, flags);
                    }
                } else {
                    log("full-screen app closed: back on top");
                    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
                }
            }
            _ => {}
        }
    }
}

/// True only when we can tell the full-screen window is on a different screen.
/// When unsure we step aside, which is the polite choice.
pub(crate) fn fullscreen_on_other_screen(hwnd: HWND) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() || fg == hwnd {
            return false;
        }
        MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
            != MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
    }
}

pub(crate) fn monitor_info(mon: HMONITOR) -> MONITORINFO {
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let _ = unsafe { GetMonitorInfoW(mon, &mut mi) };
    mi
}

pub(crate) fn monitor_dpi(mon: HMONITOR) -> u32 {
    let (mut x, mut y) = (96u32, 96u32);
    match unsafe { GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut x, &mut y) } {
        Ok(()) => x,
        Err(_) => 96,
    }
}

//! Kurts Gadgets: a tiny docked gauge strip that replaces 8GadgetPack.
//!
//! Step 3 (2026-11-20): the AppBar shell. It reserves a strip on the right edge
//! of the main screen the same way the taskbar reserves its space, so maximized
//! and snapped windows stop short of it and nothing covers it.
//! Step 4 (2026-11-20): the six gadgets (Calendar, Weather, CPU, Drives, Network,
//! Top Five), refreshed once a second; only panels whose numbers changed are redrawn.
//!
//! AppBar rules followed (Microsoft "Using Application Desktop Toolbars"):
//! - ABM_NEW to register, ABM_QUERYPOS + ABM_SETPOS to claim the space,
//!   ABM_REMOVE on exit so the space is always given back.
//! - Re-dock on ABN_POSCHANGED (taskbar moved, other bars), display changes
//!   and DPI changes; re-register when Explorer restarts ("TaskbarCreated").
//! - Step aside for full-screen apps on our screen (ABN_FULLSCREENAPP).
//!
//! Dev option: `--gadgets=clock,calendar,weather,cpu,drives,network,top` shows
//! only those (used to measure each gadget's cost). Default: all seven.
//! Dev option: `--scale=N` draws at N% instead of UI_SCALE_PCT (50-300), e.g. to
//! make the panels taller than the screen and test scrolling.
//!
//! Scrolling (2026-11-21, Kurt: "give it scroll if it goes off the screen (but no
//! scroll if it doesn't)"): when the panels are taller than the strip (a smaller
//! screen, such as a server's), the mouse wheel scrolls them and a thin bar
//! in the right margin shows where you are. When they fit, nothing changes.
//!
//! Files (1.4, 2026-12-05: main.rs was split up; it keeps start-up, the window's
//! message handler, the timer, clicks and the shared state):
//! - panels.rs: panel list and order, layout, drag and drop, scrolling, painting
//! - appbar.rs: docking (the AppBar) and which screen
//! - menu.rs: right-click menu, Start with Windows
//! - ask.rs: the ZIP code / scale boxes and message boxes
//! - power.rs: pause while the screen is off
//! - tip.rs: hover pop-ups
//! - render.rs: the Direct2D device and swap chains; gfx.rs: drawing calls, fonts, palette
//! - gadgets.rs, weather.rs: the panels themselves
//! - sys.rs, netinfo.rs: reading the machine; http.rs, settings.rs, util.rs: helpers

#![windows_subsystem = "windows"]

mod appbar;
mod ask;
mod gadgets;
mod gfx;
mod http;
mod menu;
mod netinfo;
mod panels;
mod power;
mod render;
mod settings;
mod sys;
mod tip;
mod util;
mod weather;

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering::SeqCst};

use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, RECT,
    WPARAM,
};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::Foundation::GlobalFree;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::Graphics::Gdi::{
    InvalidateRect, UpdateWindow,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::UI::Controls::{ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{
    ABM_ACTIVATE, ABM_WINDOWPOSCHANGED, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW,
    CreateWindowExW, DefWindowProcW,
    DispatchMessageW,
    GetMessageW, IDC_ARROW, KillTimer, LoadCursorW, MSG, PostMessageW,
    PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SWP_NOSIZE, HICON, LoadIconW,
    SetTimer, SetWindowTextW, ShowWindow, TranslateMessage,
    WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED, WM_COMMAND, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_ENDSESSION, WM_ERASEBKGND, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_POWERBROADCAST, WM_RBUTTONUP, WM_SIZE,
    WINDOWPOS, WM_TIMER, WM_WINDOWPOSCHANGED, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use appbar::{appbar_message, dock, on_appbar_notify, register_appbar, REGISTERED, screen_label, screens, unregister_appbar};
use ask::{change_scale, SCALE_MAX, SCALE_MIN, show_message};
use menu::context_menu;
use panels::{build_gadgets, drop_panel, on_drag_move, on_wheel, paint, repaint_all, toggle_gadget};
use power::{DISPLAY_ON, on_power};

use gadgets::{Action, Gadget};
use gfx::Fonts;
use render::Renderer;
use tip::{HOVER_POS, WM_MOUSEHOVER_MSG, WM_MOUSELEAVE_MSG, arm_hover, hide_tip, refresh_tip, tip_visible};
use util::{log, wide};

/// Strip width in 96-DPI pixels; scaled by the screen's DPI and UI_SCALE_PCT. The
/// old gadgets were 130 px wide at 96 DPI, plus margins.
const STRIP_WIDTH_DIP: i32 = 150;

/// Everything is drawn this much bigger than the old 8GadgetPack size, on top of the
/// screen's own scaling. Kurt, 2026-11-20: "make everything about 20% bigger ... so
/// small I can't really read." (8GadgetPack forced 96 DPI, i.e. 100%.)
const UI_SCALE_PCT: u32 = 120;
/// UI_SCALE_PCT unless the dev option `--scale=N` overrides it.
static UI_SCALE: AtomicU32 = AtomicU32::new(UI_SCALE_PCT);

/// The DPI we draw at: the screen's DPI times the UI scale.
fn ui_dpi(screen_dpi: u32) -> u32 {
    screen_dpi * UI_SCALE.load(SeqCst) / 100
}

/// How far one mouse-wheel notch scrolls, in 96-DPI pixels.
const WHEEL_STEP: i32 = 48;

/// The exe's own icon (resource 1, from res\kurtsgadgets.rc). A null icon if it's missing.
fn app_icon(hinst: HINSTANCE) -> HICON {
    unsafe { LoadIconW(Some(hinst), PCWSTR(1 as *const u16)).unwrap_or_default() }
}

/// Layout, in 96-DPI pixels. Tightened 2026-11-20 (Kurt: "tighten up the vertical
/// space"); was MARGIN 5, GAP 5, PAD_Y 6.
const MARGIN: i32 = 4;
const GAP: i32 = 4;
const PAD_X: i32 = 7;
const PAD_Y: i32 = 4;

/// Message Windows sends us for AppBar notifications (ABN_*).
const WM_APPBAR_CALLBACK: u32 = WM_APP + 1;
/// Posted by background threads (weather, external IP) when they have new data.
const WM_DATA: u32 = WM_APP + 2;
const TIMER_ID: usize = 1;

// Right-click menu.
const ID_EXIT: usize = 1;
const ID_STARTUP: usize = 2;
const ID_ZIP: usize = 3;
const ID_RESET_ORDER: usize = 4;
const ID_SCALE: usize = 5;
/// Posted-only test command: drop the drawing device so the rebuild path can be checked.
const ID_TEST_LOSE_DEVICE: usize = 900;

/// Panel names in the default order (Clock, Calendar, Weather, CPU, Drives, Network, Top
/// Five, then Battery: added in v1.2 at the end so saved orders aren't disturbed).
const DEFAULT_ORDER: [&str; 8] = ["clock", "calendar", "weather", "cpu", "drives", "network", "top", "battery"];
/// Menu names for the panels, matching DEFAULT_ORDER.
const GADGET_LABELS: [&str; 8] = ["Clock", "Calendar", "Weather", "CPU", "Drives", "Network", "Top Five", "Battery"];

/// Panels that only make sense on some machines: Battery needs a battery.
fn gadget_available(name: &str) -> bool {
    match name {
        "battery" => sys::battery().is_some(),
        _ => true,
    }
}

/// Every key this version keeps in settings.ini. On start, anything else (left there by
/// an older version) is dropped, and the panel lists keep only panels this version has.
const SETTINGS_KEYS: [&str; 10] = [
    "hidden", "monitor", "order", "scale", "top_mode",
    "weather_city", "weather_lat", "weather_lon", "weather_state", "weather_zip",
];

fn tidy_settings() {
    if settings::retain(|k| SETTINGS_KEYS.contains(&k)) {
        log("settings: dropped keys this version doesn't use");
    }
    for key in ["order", "hidden"] {
        if let Some(v) = settings::get(key) {
            let kept: Vec<&str> = v.split(',').map(str::trim).filter(|n| DEFAULT_ORDER.contains(n)).collect();
            if kept.join(",") != v {
                settings::set(key, &kept.join(","));
            }
        }
    }
}
/// Right-click menu ids for the Gadgets on/off list: ID_GADGET_BASE + index in DEFAULT_ORDER.
const ID_GADGET_BASE: usize = 100;

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

/// Wake the window from a background thread.
pub fn post_data() {
    let h = MAIN_HWND.load(SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut c_void)), WM_DATA, WPARAM(0), LPARAM(0));
        }
    }
}

// ---------------------------------------------------------------------------
// App state (UI thread only)
// ---------------------------------------------------------------------------

/// A panel being dragged to a new place (Kurt, 2026-11-20: "be able to drag and
/// drop them to re-arrange"). It only becomes a drag after a small move, so plain
/// clicks keep working.
#[derive(Clone, Copy)]
struct Drag {
    from: usize,
    start_y: i32,
    active: bool,
    /// Gap the panel would drop into: 0 = above the first panel, n = below the last.
    to: usize,
}

struct App {
    gadgets: Vec<Box<dyn Gadget>>,
    rects: Vec<RECT>,
    layout_for: (i32, i32, u32),
    heights: Vec<i32>,
    mono: Vec<u16>,
    fonts: Option<Fonts>,
    sec: u64,
    drag: Option<Drag>,
    /// Scrolled-down distance in pixels; 0 whenever the panels fit.
    scroll: i32,
    /// Height of all panels plus gaps and margins, in pixels.
    content_h: i32,
    /// Whether the panels were taller than the strip at the last layout (for the log).
    overflow: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// The Direct2D device and the windows' swap chains (render.rs). Kept apart from APP so
    /// the hover pop-up can paint while the strip's state is in use.
    static RENDER: RefCell<Option<Renderer>> = const { RefCell::new(None) };
}

/// Run `f` on the renderer; skipped (None) if it's already in use or missing.
fn with_render<R>(f: impl FnOnce(&mut Renderer) -> R) -> Option<R> {
    RENDER.with(|r| match r.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(f),
        Err(_) => None,
    })
}

/// Run `f` on the app state. Never re-enters: if the state is already in use
/// (a nested window message), the call is skipped instead of crashing.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| match a.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(f),
        Err(_) => None,
    })
}

fn main() {
    unsafe {
        // One strip per signed-in user. The handle is kept for the life of the process.
        let _single = CreateMutexW(None, true, w!("Local\\KurtsGadgets.SingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }
        // Per-monitor DPI awareness (we work in real pixels and scale ourselves) comes from the
        // manifest in res\kurtsgadgets.manifest since 1.4 (was a run-time call until 1.3).
        // Common Controls 6 (also from the manifest): modern buttons and text boxes in the ask box.
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);
        // COM (firewall status) on this UI thread.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

        util::log_reset();
        let only: Option<Vec<String>> = std::env::args()
            .find_map(|a| a.strip_prefix("--gadgets=").map(|s| s.to_string()))
            .map(|s| s.split(',').map(|x| x.trim().to_ascii_lowercase()).collect());
        // Size: the dev switch wins, then the saved right-click Scale, else UI_SCALE_PCT.
        if let Some(pct) = std::env::args().find_map(|a| a.strip_prefix("--scale=").and_then(|s| s.parse::<u32>().ok())) {
            UI_SCALE.store(pct.clamp(50, 300), SeqCst);
        } else if let Some(pct) = settings::get("scale").and_then(|s| s.trim().parse::<u32>().ok()) {
            UI_SCALE.store(pct.clamp(SCALE_MIN, SCALE_MAX), SeqCst);
        }
        log(&format!(
            "start v{} pid {} gadgets={} scale={}%",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            only.as_ref().map_or("all".to_string(), |l| l.join(",")),
            UI_SCALE.load(SeqCst)
        ));
        tidy_settings();

        // Drawing (1.4): Direct2D + DirectWrite on WARP (render.rs says why). Dev switches:
        // --render=hw draws on the GPU; --text=natural|gdi|classic picks the text measuring mode.
        let gpu = std::env::args().any(|a| a.eq_ignore_ascii_case("--render=hw"));
        if let Some(m) = std::env::args().find_map(|a| a.strip_prefix("--text=").map(|s| s.to_ascii_lowercase())) {
            gfx::TEXT_MODE.store(
                match m.as_str() {
                    "classic" => 1,
                    "gdi" => 2,
                    _ => 0,
                },
                SeqCst,
            );
        }
        let Some(renderer) = Renderer::new(gpu) else {
            show_message("Kurts Gadgets can't start: Direct2D isn't available on this PC.");
            return;
        };
        let mono = gfx::pick_mono(&renderer.fx.dwrite);
        RENDER.with(|r| *r.borrow_mut() = Some(renderer));
        log(&format!(
            "number font: {}",
            String::from_utf16_lossy(&mono[..mono.len().saturating_sub(1)])
        ));

        let hinstance: HINSTANCE = match GetModuleHandleW(None) {
            Ok(m) => m.into(),
            Err(e) => {
                log(&format!("GetModuleHandleW failed: {e}"));
                return;
            }
        };
        let class_name = w!("KurtsGadgetsStrip");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            hIcon: app_icon(hinstance),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            log("RegisterClassExW failed");
            return;
        }
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), SeqCst);

        // Tool window = no taskbar button. Topmost = never covered by other windows.
        let hwnd = match CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class_name,
            w!("Kurts Gadgets"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                log(&format!("CreateWindowExW failed: {e}"));
                return;
            }
        };
        MAIN_HWND.store(hwnd.0 as isize, SeqCst);
        refresh_title(hwnd);

        let gadgets = build_gadgets(&only);
        APP.with(|a| {
            *a.borrow_mut() = Some(App {
                gadgets,
                rects: Vec::new(),
                layout_for: (0, 0, 0),
                heights: Vec::new(),
                mono,
                fonts: None,
                sec: 0,
                drag: None,
                scroll: 0,
                content_h: 0,
                overflow: false,
            })
        });

        let list = screens();
        let main_s = list.iter().find(|s| s.primary);
        log(&format!(
            "screens: {}",
            list.iter().enumerate().map(|(i, s)| format!("{} = {}", screen_label(i + 1, s, main_s), s.device)).collect::<Vec<_>>().join("; ")
        ));
        register_appbar(hwnd);
        dock(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), TIMER_ID, 1000, None);
        power::register(hwnd);

        let mut msg = MSG::default();
        // GetMessageW returns -1 on error, 0 on WM_QUIT.
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        APP.with(|a| *a.borrow_mut() = None);
        RENDER.with(|r| *r.borrow_mut() = None);
        log("exit");
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_APPBAR_CALLBACK => {
                on_appbar_notify(hwnd, wparam.0 as u32, lparam);
                LRESULT(0)
            }
            WM_ACTIVATE => {
                appbar_message(hwnd, ABM_ACTIVATE);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_WINDOWPOSCHANGED => {
                // New size: paint it BEFORE telling Explorer. ABM_WINDOWPOSCHANGED makes
                // Explorer re-arrange other windows and blocks ~2-3 s; painting after it left
                // the old picture in the resized frame that long (Scale changes, 2026-11-21).
                let wp = &*(lparam.0 as *const WINDOWPOS);
                if (wp.flags & SWP_NOSIZE).0 == 0 {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    let _ = UpdateWindow(hwnd);
                }
                appbar_message(hwnd, ABM_WINDOWPOSCHANGED);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_DISPLAYCHANGE => {
                log("display change: re-docking");
                dock(hwnd);
                LRESULT(0)
            }
            WM_DPICHANGED => {
                log(&format!("DPI change to {}: re-docking", wparam.0 & 0xFFFF));
                dock(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_SIZE => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TIMER_ID => {
                on_timer(hwnd);
                LRESULT(0)
            }
            WM_DATA => {
                on_data(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1), // WM_PAINT fills everything; avoids flicker
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                hide_tip();
                let (_, y) = mouse_xy(lparam);
                let started = with_app(|app| {
                    let i = app.rects.iter().position(|r| y >= r.top && y < r.bottom)?;
                    app.drag = Some(Drag { from: i, start_y: y, active: false, to: i });
                    Some(())
                })
                .flatten()
                .is_some();
                if started {
                    SetCapture(hwnd);
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = mouse_xy(lparam);
                on_drag_move(hwnd, y);
                if with_app(|app| app.drag.is_none()).unwrap_or(false) {
                    arm_hover(hwnd);
                    if tip_visible() {
                        refresh_tip(hwnd, x, y); // follow the mouse to another row or panel
                    }
                }
                LRESULT(0)
            }
            WM_MOUSEHOVER_MSG => {
                let (x, y) = mouse_xy(lparam);
                refresh_tip(hwnd, x, y);
                LRESULT(0)
            }
            WM_MOUSELEAVE_MSG => {
                hide_tip();
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                hide_tip();
                // High word of wparam: signed wheel distance, +120 per notch away from you.
                on_wheel(hwnd, ((wparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = mouse_xy(lparam);
                let drag = with_app(|app| app.drag.take()).flatten();
                let _ = ReleaseCapture();
                match drag {
                    Some(d) if d.active => drop_panel(hwnd, d),
                    Some(_) => on_click(hwnd, x, y, false),
                    None => {}
                }
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = mouse_xy(lparam);
                on_click(hwnd, x, y, true);
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                // Lost the mouse mid-drag (Alt+Tab etc.): cancel the drag.
                let was_dragging = with_app(|app| app.drag.take().map_or(false, |d| d.active)).unwrap_or(false);
                if was_dragging {
                    invalidate(hwnd, &[], true);
                }
                LRESULT(0)
            }
            WM_POWERBROADCAST => {
                on_power(hwnd, wparam.0 as u32, lparam);
                LRESULT(1)
            }
            WM_RBUTTONUP => {
                hide_tip();
                context_menu(hwnd);
                LRESULT(0)
            }
            WM_COMMAND => {
                // The Gadgets list's and Scale's menu ids also work as posted commands (used for testing).
                let id = wparam.0 & 0xFFFF;
                if (ID_GADGET_BASE..ID_GADGET_BASE + DEFAULT_ORDER.len()).contains(&id) {
                    toggle_gadget(hwnd, DEFAULT_ORDER[id - ID_GADGET_BASE]);
                } else if id == ID_SCALE {
                    change_scale(hwnd);
                } else if id == ID_TEST_LOSE_DEVICE {
                    // Test only (never in the menu): behave as if the drawing device were lost.
                    with_render(|r| r.test_lose());
                    repaint_all();
                }
                LRESULT(0)
            }
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    with_app(|app| app.gadgets.iter_mut().for_each(|g| g.on_exit()));
                    unregister_appbar(hwnd); // signing out / shutting down
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), TIMER_ID);
                with_app(|app| app.gadgets.iter_mut().for_each(|g| g.on_exit()));
                unregister_appbar(hwnd);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ if msg != 0 && msg == TASKBAR_CREATED.load(SeqCst) => {
                // Explorer restarted and forgot every AppBar: register again.
                log("Explorer restarted: re-registering");
                REGISTERED.store(false, SeqCst);
                register_appbar(hwnd);
                dock(hwnd);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// ---------------------------------------------------------------------------
// Timer, data, clicks, painting
// ---------------------------------------------------------------------------

fn invalidate(hwnd: HWND, rects: &[RECT], all: bool) {
    unsafe {
        if all {
            let _ = InvalidateRect(Some(hwnd), None, false);
        } else {
            for r in rects {
                let _ = InvalidateRect(Some(hwnd), Some(r), false);
            }
        }
    }
}

fn mouse_xy(lparam: LPARAM) -> (i32, i32) {
    ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32)
}

/// The window title is never shown (no caption), so it's where the strip reports a
/// file it couldn't write: the log can't carry that message when the log itself fails.
fn refresh_title(hwnd: HWND) {
    let title = match util::write_error() {
        Some(e) => format!("Kurts Gadgets - cannot save: {e}"),
        None => "Kurts Gadgets".to_string(),
    };
    let t = wide(&title);
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(t.as_ptr()));
    }
}

fn on_timer(hwnd: HWND) {
    if util::now().wSecond % 30 == 0 {
        refresh_title(hwnd);
    }
    if !DISPLAY_ON.load(SeqCst) {
        // A tick queued just before the screen went off: don't re-arm.
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_ID);
        }
        return;
    }
    let now = util::now();
    let result = with_app(|app| {
        app.sec += 1;
        let sec = app.sec;
        let mut dirty = Vec::new();
        for (i, g) in app.gadgets.iter_mut().enumerate() {
            if g.tick(&now, sec) {
                if let Some(r) = app.rects.get(i) {
                    dirty.push(*r);
                }
            }
        }
        let heights_changed = app.gadgets.iter().map(|g| g.height()).collect::<Vec<_>>() != app.heights;
        if heights_changed {
            app.layout_for = (0, 0, 0); // force a new layout at the next paint
        }
        (dirty, heights_changed)
    });
    if let Some((dirty, all)) = result {
        invalidate(hwnd, &dirty, all);
    }
    // Keep an open hover pop-up's numbers live.
    if tip_visible() {
        if let Some((x, y)) = HOVER_POS.with(|p| p.get()) {
            refresh_tip(hwnd, x, y);
        }
    }
    // Land the next tick just after the next whole second, so the clock's seconds
    // hand steps in time instead of drifting (timer resolution is ~16 ms).
    let ms = util::now().wMilliseconds as u32;
    unsafe {
        SetTimer(Some(hwnd), TIMER_ID, 1000 - ms.min(999) + 15, None);
    }
}

fn on_data(hwnd: HWND) {
    let result = with_app(|app| {
        let mut dirty = Vec::new();
        for (i, g) in app.gadgets.iter_mut().enumerate() {
            if g.poll() {
                if let Some(r) = app.rects.get(i) {
                    dirty.push(*r);
                }
            }
        }
        // New data can change a panel's height.
        let heights_changed = app.gadgets.iter().map(|g| g.height()).collect::<Vec<_>>() != app.heights;
        if heights_changed {
            app.layout_for = (0, 0, 0);
        }
        (dirty, heights_changed)
    });
    if let Some((d, all)) = result {
        invalidate(hwnd, &d, all);
    }
}

fn on_click(hwnd: HWND, x: i32, y: i32, dbl: bool) {
    let hit = with_app(|app| {
        let i = app
            .rects
            .iter()
            .position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)?;
        Some((app.rects[i], app.gadgets[i].click(x, y, dbl)))
    })
    .flatten();
    let Some((rect, action)) = hit else { return };
    match action {
        Action::None => {}
        Action::Redraw => invalidate(hwnd, &[rect], false),
        Action::RefreshExtIp => {
            netinfo::request_ext_ip();
            invalidate(hwnd, &[rect], false);
        }
        Action::Copy(text) => {
            set_clipboard(hwnd, &text);
            invalidate(hwnd, &[rect], false);
        }
        Action::Open(target) => {
            log(&format!("opening {target}"));
            let t = wide(&target);
            unsafe {
                ShellExecuteW(Some(hwnd), w!("open"), PCWSTR(t.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        }
    }
}

/// Put `text` on the clipboard (Int IP click, v1.2).
fn set_clipboard(hwnd: HWND, text: &str) {
    const CF_UNICODETEXT: u32 = 13;
    let w = wide(text);
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            log("clipboard busy: not copied");
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) {
            let p = GlobalLock(h) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                let _ = GlobalUnlock(h);
                if SetClipboardData(CF_UNICODETEXT, Some(HANDLE(h.0))).is_err() {
                    let _ = GlobalFree(Some(h)); // not taken by the clipboard: free it ourselves
                }
            }
        }
        let _ = CloseClipboard();
    }
    log(&format!("copied to the clipboard: {text}"));
}


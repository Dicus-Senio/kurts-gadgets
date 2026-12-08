//! Small question boxes (weather ZIP code, scale) and message boxes (1.4: split out of main.rs).

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use windows::Win32::Foundation::{
    HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT,
    WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, DeleteObject,
    GetSysColorBrush,
};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    BS_DEFPUSHBUTTON,
    CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, ES_NUMBER, GetCursorPos, GetDlgItem,
    GetMessageW, GetWindowRect, GetWindowTextW, HMENU, IDC_ARROW, IsDialogMessageW, IsWindow, LoadCursorW, MB_ICONWARNING, MB_OK,
    MESSAGEBOX_STYLE, MSG,
    MessageBoxW,
    PostQuitMessage, RegisterClassExW, SW_SHOWNORMAL, SendMessageW, SetForegroundWindow, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_SETFONT, WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_EX_DLGMODALFRAME, WS_EX_TOPMOST, WS_POPUP, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::{app_icon, gfx, invalidate, settings, UI_SCALE, weather, with_app};
use crate::appbar::dock;
use crate::util::{log, wide};

// Edit-control messages (from Win32 Controls; defined here to keep the feature list small).
pub(crate) const EM_LIMITTEXT: u32 = 197;
pub(crate) const EM_SETSEL: u32 = 177;

// ---------------------------------------------------------------------------
// Weather ZIP code: a small box, then the lookup on a background thread.
// ---------------------------------------------------------------------------

pub(crate) const ID_ZIP_EDIT: i32 = 100;
pub(crate) const ID_OK: i32 = 1;
pub(crate) const ID_CANCEL: i32 = 2;

thread_local! {
    static ZIP_RESULT: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub(crate) fn show_message(text: &str) {
    let t = wide(text);
    unsafe {
        // MB_TOPMOST so it isn't hidden behind other windows; no owner (may run off the UI thread).
        MessageBoxW(None, PCWSTR(t.as_ptr()), w!("Kurts Gadgets"), MB_OK | MB_ICONWARNING | MESSAGEBOX_STYLE(0x0004_0000));
    }
}

/// Sizes the Scale box accepts, in percent.
pub(crate) const SCALE_MIN: u32 = 50;
pub(crate) const SCALE_MAX: u32 = 200;

/// Right-click → Scale (Kurt, 2026-11-21: "change the scale real time ... 90, 100,
/// 110, 120"). Applies at once and is remembered (settings "scale").
pub(crate) fn change_scale(hwnd: HWND) {
    let cur = UI_SCALE.load(SeqCst);
    let prompt = format!("Size in percent ({SCALE_MIN}-{SCALE_MAX}), e.g. 90, 100, 110, 120:");
    let Some(text) = ask_number(hwnd, "Scale", &prompt, &cur.to_string(), 3) else { return };
    let n = match text.trim().parse::<u32>() {
        Ok(n) if (SCALE_MIN..=SCALE_MAX).contains(&n) => n,
        _ => {
            show_message(&format!("Please enter a size from {SCALE_MIN} to {SCALE_MAX} percent."));
            return;
        }
    };
    if n == cur {
        return;
    }
    settings::set("scale", &n.to_string());
    apply_scale(hwnd, n);
}

/// New size: re-dock at the new width, then fonts, layout and graphs rebuild at the
/// next paint (they follow the DPI we draw at).
pub(crate) fn apply_scale(hwnd: HWND, pct: u32) {
    UI_SCALE.store(pct, SeqCst);
    log(&format!("scale changed to {pct}%"));
    with_app(|app| app.layout_for = (0, 0, 0));
    dock(hwnd);
    invalidate(hwnd, &[], true);
}

pub(crate) fn change_zip(hwnd: HWND) {
    let cur = weather::location();
    let Some(zip) = ask_number(hwnd, "Weather location", "US ZIP code for the weather:", &cur.zip, 5) else {
        return;
    };
    let zip = zip.trim().to_string();
    if zip.len() != 5 || !zip.chars().all(|c| c.is_ascii_digit()) {
        show_message("Please enter a 5-digit US ZIP code.");
        return;
    }
    if zip == cur.zip {
        return;
    }
    log(&format!("looking up ZIP {zip}"));
    std::thread::spawn(move || match weather::geocode_zip(&zip) {
        Ok(loc) => weather::set_location(loc),
        Err(e) => {
            log(&format!("ZIP lookup failed: {e}"));
            show_message(&format!("Couldn't change the weather location.\n\n{e}"));
        }
    });
}

/// A small modal box asking for a number (ZIP code, scale). Digits only, at most
/// `max_len` of them. Returns None on Cancel.
pub(crate) fn ask_number(owner: HWND, title: &str, prompt: &str, current: &str, max_len: usize) -> Option<String> {
    static CLASS_DONE: AtomicBool = AtomicBool::new(false);
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let class = w!("KurtsGadgetsZip");
        if !CLASS_DONE.swap(true, SeqCst) {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(zip_proc),
                hInstance: hinst,
                hIcon: app_icon(hinst),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }
        let dpi = GetDpiForWindow(owner).max(96);
        let s = |v: i32| (v * dpi as i32 + 48) / 96;
        let (w, h) = (s(290), s(150));
        let mut strip = RECT::default();
        let _ = GetWindowRect(owner, &mut strip);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let x = strip.left - w - s(12);
        let y = (pt.y - h / 2).max(strip.top + s(8));
        let title_w = wide(title);
        let prompt_w = wide(prompt);
        let dlg = CreateWindowExW(
            WS_EX_DLGMODALFRAME | WS_EX_TOPMOST,
            class,
            PCWSTR(title_w.as_ptr()),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            x,
            y,
            w,
            h,
            Some(owner),
            None,
            Some(hinst),
            None,
        )
        .ok()?;
        let font = gfx::ui_font(dpi);
        let cur = wide(current);
        let child = |cls: PCWSTR, text: PCWSTR, style: WINDOW_STYLE, x: i32, y: i32, cw: i32, ch: i32, id: i32| {
            let c = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                cls,
                text,
                WS_CHILD | WS_VISIBLE | style,
                s(x),
                s(y),
                s(cw),
                s(ch),
                Some(dlg),
                Some(HMENU(id as isize as *mut c_void)),
                Some(hinst),
                None,
            )
            .unwrap_or_default();
            SendMessageW(c, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            c
        };
        child(w!("STATIC"), PCWSTR(prompt_w.as_ptr()), WINDOW_STYLE(0), 14, 12, 262, 18, -1);
        // 0x0080 = ES_AUTOHSCROLL; ES_NUMBER = digits only.
        let style = WS_BORDER | WS_TABSTOP | WINDOW_STYLE(0x0080) | WINDOW_STYLE(ES_NUMBER as u32);
        let edit = child(w!("EDIT"), PCWSTR(cur.as_ptr()), style, 14, 36, 110, 24, ID_ZIP_EDIT);
        child(w!("BUTTON"), w!("OK"), WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32), 96, 72, 80, 28, ID_OK);
        child(w!("BUTTON"), w!("Cancel"), WS_TABSTOP, 186, 72, 80, 28, ID_CANCEL);
        SendMessageW(edit, EM_LIMITTEXT, Some(WPARAM(max_len)), Some(LPARAM(0)));
        SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
        let _ = ShowWindow(dlg, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(dlg);
        let _ = SetFocus(Some(edit));

        ZIP_RESULT.with(|r| *r.borrow_mut() = None);
        let mut msg = MSG::default();
        while IsWindow(Some(dlg)).as_bool() {
            if GetMessageW(&mut msg, None, 0, 0).0 <= 0 {
                PostQuitMessage(0); // the app is closing: let the main loop see it
                break;
            }
            // Enter = OK, Esc = Cancel, Tab moves between controls.
            if !IsDialogMessageW(dlg, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let _ = DeleteObject(font.into());
        ZIP_RESULT.with(|r| r.borrow_mut().take())
    }
}

unsafe extern "system" fn zip_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                if id == ID_OK {
                    if let Ok(edit) = GetDlgItem(Some(hwnd), ID_ZIP_EDIT) {
                        let mut buf = [0u16; 512];
                        let n = GetWindowTextW(edit, &mut buf).max(0) as usize;
                        let text = String::from_utf16_lossy(&buf[..n]);
                        ZIP_RESULT.with(|r| *r.borrow_mut() = Some(text));
                    }
                    let _ = DestroyWindow(hwnd);
                } else if id == ID_CANCEL {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

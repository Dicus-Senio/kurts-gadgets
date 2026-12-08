//! The right-click menu and Start with Windows (1.4: split out of main.rs).

use std::ffi::c_void;
use std::sync::atomic::Ordering::SeqCst;

use windows::Win32::Foundation::{
    HWND, LPARAM, POINT,
    WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    MONITOR_DEFAULTTONEAREST, MonitorFromWindow,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, DestroyWindow, GetCursorPos, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, PostMessageW, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, WM_NULL,
};
use windows::core::{PCWSTR, w};

use crate::{DEFAULT_ORDER, gadget_available, GADGET_LABELS, ID_EXIT, ID_GADGET_BASE, ID_RESET_ORDER, ID_SCALE, ID_STARTUP, ID_ZIP, UI_SCALE, weather, with_app};
use crate::appbar::{choose_screen, ID_SCREEN_BASE, screen_label, screens};
use crate::ask::{change_scale, change_zip};
use crate::panels::{reset_order, toggle_gadget};
use crate::util::{log, wide};

/// Sign-in start: the per-user Run entry (same one install_strip.ps1 writes).
pub(crate) const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
pub(crate) const RUN_NAME: PCWSTR = w!("KurtsGadgets");

pub(crate) fn context_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let startup = startup_is_this_exe();
        let loc = weather::location();
        let zip_label = wide(&format!("Weather location: {}, {} {}\u{2026}", loc.city, loc.state, loc.zip));
        // Version at the top, greyed out (Kurt, 2026-11-21: "let's start putting a version
        // number there"). From Cargo.toml's version, shown as major.minor: "1.1".
        let mut parts = env!("CARGO_PKG_VERSION").split('.');
        let ver = format!("{}.{}", parts.next().unwrap_or("0"), parts.next().unwrap_or("0"));
        let title = wide(&format!("Kurts Gadgets {ver}"));
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(title.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        // Gadgets submenu: a tick per panel that's on. The last one left can't be turned off.
        let shown: Vec<&'static str> = with_app(|app| app.gadgets.iter().map(|g| g.name()).collect()).unwrap_or_default();
        if let Ok(sub) = CreatePopupMenu() {
            for (i, (name, label)) in DEFAULT_ORDER.iter().zip(GADGET_LABELS).enumerate() {
                if !gadget_available(name) {
                    continue; // e.g. no Battery entry on the server
                }
                let on = shown.contains(name);
                let mut flags = MF_STRING | if on { MF_CHECKED } else { MF_UNCHECKED };
                if on && shown.len() == 1 {
                    flags |= MF_GRAYED;
                }
                let text = wide(label);
                let _ = AppendMenuW(sub, flags, ID_GADGET_BASE + i, PCWSTR(text.as_ptr()));
            }
            // The parent menu owns the submenu; DestroyMenu below frees both.
            let _ = AppendMenuW(menu, MF_STRING | MF_POPUP, sub.0 as usize, w!("Gadgets"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        let check = if startup { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(menu, MF_STRING | check, ID_STARTUP, w!("Start with Windows"));
        let _ = AppendMenuW(menu, MF_STRING, ID_ZIP, PCWSTR(zip_label.as_ptr()));
        let scale_label = wide(&format!("Scale: {}%\u{2026}", UI_SCALE.load(SeqCst)));
        let _ = AppendMenuW(menu, MF_STRING, ID_SCALE, PCWSTR(scale_label.as_ptr()));
        // Screen submenu (v1.2): tick = the screen the strip is on now.
        let list = screens();
        if let Ok(sub) = CreatePopupMenu() {
            let here = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let main = list.iter().find(|s| s.primary);
            for (i, s) in list.iter().enumerate() {
                let text = wide(&screen_label(i + 1, s, main));
                let check = if s.h == here { MF_CHECKED } else { MF_UNCHECKED };
                let _ = AppendMenuW(sub, MF_STRING | check, ID_SCREEN_BASE + i, PCWSTR(text.as_ptr()));
            }
            let _ = AppendMenuW(menu, MF_STRING | MF_POPUP, sub.0 as usize, w!("Screen"));
        }
        let _ = AppendMenuW(menu, MF_STRING, ID_RESET_ORDER, w!("Reset panel order"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, w!("Exit Kurts Gadgets"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Needed so the menu closes when you click elsewhere (documented TrackPopupMenu quirk).
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            ID_EXIT => {
                log("Exit chosen from menu");
                let _ = DestroyWindow(hwnd);
            }
            ID_STARTUP => set_startup(!startup),
            ID_ZIP => change_zip(hwnd),
            ID_SCALE => change_scale(hwnd),
            ID_RESET_ORDER => reset_order(hwnd),
            n if (ID_GADGET_BASE..ID_GADGET_BASE + DEFAULT_ORDER.len()).contains(&n) => {
                toggle_gadget(hwnd, DEFAULT_ORDER[n - ID_GADGET_BASE])
            }
            n if (ID_SCREEN_BASE..ID_SCREEN_BASE + list.len()).contains(&n) => choose_screen(hwnd, n - ID_SCREEN_BASE),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Start with Windows: the per-user Run entry, pointing at wherever this exe is now
// (so a copy run from Kurt's software folder on a new PC sets itself up).
// ---------------------------------------------------------------------------

/// The Run entry's command line, if there is one.
pub(crate) fn startup_target() -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_NAME,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        )
    };
    if r.0 != 0 {
        return None;
    }
    let n = (size as usize / 2).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').to_string())
}

/// Ticked only when sign-in starts THIS copy. (Before 2026-11-21 any Run entry
/// ticked it, so a new copy showed ticked while sign-in still started an old one,
/// and clicking the tick removed the entry instead of pointing it here.)
pub(crate) fn startup_is_this_exe() -> bool {
    let Some(cmd) = startup_target() else { return false };
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    !exe.is_empty() && cmd.trim().trim_matches('"').eq_ignore_ascii_case(&exe)
}

pub(crate) fn set_startup(on: bool) {
    unsafe {
        if on {
            let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
            let value = wide(&format!("\"{exe}\""));
            let r = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_NAME,
                REG_SZ.0,
                Some(value.as_ptr() as *const c_void),
                (value.len() * 2) as u32,
            );
            log(&format!("Start with Windows ON -> \"{exe}\" (result {})", r.0));
        } else {
            let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME);
            log(&format!("Start with Windows OFF (result {})", r.0));
        }
    }
}

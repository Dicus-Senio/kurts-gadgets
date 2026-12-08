//! Power: pause while the display is off; log sleep and wake (1.4: split out of main.rs).

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM};
use windows::Win32::System::Power::RegisterPowerSettingNotification;
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_WINDOW_HANDLE, KillTimer, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE,
    GetSystemMetrics, SM_REMOTESESSION,
    SetTimer,
};
use windows::core::GUID;

use crate::TIMER_ID;
use crate::util::log;

/// Display on/off notifications (GUID_CONSOLE_DISPLAY_STATE): the strip pauses while
/// the screen is off. Kurt, 2026-11-20 ("do all the tasks"), after mouse jumpiness on wake.
pub(crate) const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);
/// The display of OUR session (2026-11-21). The console signal above is the computer's
/// own screen: on a server used over Remote Desktop, that screen is off, so the
/// strip paused the moment it started and its charts never moved (server log: "start ...
/// display off: strip paused" in the same second, session RDP-Tcp#0). Registered first;
/// the console one is only a fallback.
pub(crate) const GUID_SESSION_DISPLAY_STATUS: GUID = GUID::from_u128(0x2b84c20e_ad23_4ddf_93db_05ffbd7efca5);
pub(crate) static DISPLAY_ON: AtomicBool = AtomicBool::new(true);

// ---------------------------------------------------------------------------
// Power: pause while the display is off; log sleep and wake.
// ---------------------------------------------------------------------------

pub(crate) fn on_power(hwnd: HWND, event: u32, lparam: LPARAM) {
    match event {
        PBT_POWERSETTINGCHANGE => unsafe {
            // POWERBROADCAST_SETTING: GUID PowerSetting (16 bytes), DWORD DataLength, DWORD Data.
            let p = lparam.0 as *const u8;
            if p.is_null() {
                return;
            }
            let guid = std::ptr::read_unaligned(p as *const GUID);
            if guid != GUID_SESSION_DISPLAY_STATUS && guid != GUID_CONSOLE_DISPLAY_STATE {
                return;
            }
            let state = std::ptr::read_unaligned(p.add(20) as *const u32); // 0 off, 1 on, 2 dimmed
            if state == 0 && GetSystemMetrics(SM_REMOTESESSION) != 0 {
                // Safety net: never freeze in a Remote Desktop session. If you're connected
                // you're looking at it; if you're not, it costs ~0.1% of the machine.
                log("display off ignored: Remote Desktop session");
                return;
            }
            if state == 0 {
                if DISPLAY_ON.swap(false, SeqCst) {
                    log("display off: strip paused");
                    let _ = KillTimer(Some(hwnd), TIMER_ID);
                }
            } else if !DISPLAY_ON.swap(true, SeqCst) {
                log("display on: strip resumed");
                SetTimer(Some(hwnd), TIMER_ID, 50, None);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        },
        PBT_APMSUSPEND => log("system going to sleep"),
        PBT_APMRESUMEAUTOMATIC => log("system woke up"),
        _ => {}
    }
}

/// Ask for display on/off notifications (WM_POWERBROADCAST / PBT_POWERSETTINGCHANGE):
/// our session's screen if Windows offers it, else the computer's own screen.
pub(crate) fn register(hwnd: HWND) {
    unsafe {
        match RegisterPowerSettingNotification(HANDLE(hwnd.0), &GUID_SESSION_DISPLAY_STATUS, DEVICE_NOTIFY_WINDOW_HANDLE) {
            Ok(_) => log("display on/off: following this session's screen"),
            Err(e) => {
                log(&format!("session display notifications unavailable ({e}); using the console screen"));
                if let Err(e) =
                    RegisterPowerSettingNotification(HANDLE(hwnd.0), &GUID_CONSOLE_DISPLAY_STATE, DEVICE_NOTIFY_WINDOW_HANDLE)
                {
                    log(&format!("display on/off notifications unavailable: {e}"));
                }
            }
        }
    }
}

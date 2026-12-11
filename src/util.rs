//! Small helpers: wide strings, local time, calendar maths, number formatting, the log file.

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime};

/// UTF-16 with a trailing NUL, for Win32 string parameters.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn now() -> SYSTEMTIME {
    unsafe { GetLocalTime() }
}

/// 0 = Sunday ... 6 = Saturday (Sakamoto's method).
pub fn day_of_week(y: i32, m: u32, d: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if m < 3 { y - 1 } else { y };
    (y + y / 4 - y / 100 + y / 400 + T[(m - 1) as usize] + d as i32).rem_euclid(7) as u32
}

pub fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// An ISO 8601 time from a web service ("2026-12-11T19:05:00+00:00", "...Z", fractions
/// allowed) as local time on this PC, daylight saving handled by Windows. None if unreadable.
pub fn iso_to_local(s: &str) -> Option<SYSTEMTIME> {
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<u16>().ok();
    let wall = SYSTEMTIME {
        wYear: num(0, 4)?,
        wMonth: num(5, 7)?,
        wDay: num(8, 10)?,
        wHour: num(11, 13)?,
        wMinute: num(14, 16)?,
        wSecond: num(17, 19)?,
        ..Default::default()
    };
    // The offset follows the seconds (and any fraction): "Z", "+00:00" or "-08:00".
    let rest = s.get(19..)?.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let off_min: i64 = match rest.chars().next()? {
        'Z' => 0,
        sign @ ('+' | '-') => {
            let v = rest.get(1..3)?.parse::<i64>().ok()? * 60 + rest.get(4..6)?.parse::<i64>().ok()?;
            if sign == '-' { -v } else { v }
        }
        _ => return None,
    };
    unsafe {
        let mut ft = FILETIME::default();
        SystemTimeToFileTime(&wall, &mut ft).ok()?;
        // FILETIME counts 100 ns steps; take the offset off to get UTC.
        let t = (((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64) as i64 - off_min * 60 * 10_000_000;
        let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
        let mut utc = SYSTEMTIME::default();
        FileTimeToSystemTime(&ft, &mut utc).ok()?;
        let mut local = SYSTEMTIME::default();
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
        Some(local)
    }
}

/// "2:41 PM"
pub fn time_12h(t: &SYSTEMTIME) -> String {
    let h = match t.wHour % 12 {
        0 => 12,
        h => h,
    };
    format!(
        "{}:{:02} {}",
        h,
        t.wMinute,
        if t.wHour < 12 { "AM" } else { "PM" }
    )
}

/// Compact decimal size (1 K = 1000 B, the way network totals are counted) for tight rows: 193K, 98.4K, 1.23M, 45.6G, 1.95T.
pub fn bytes_short(b: f64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = b.max(0.0);
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    match i {
        0 => format!("{v:.0}{}", U[i]),
        _ if v < 10.0 => format!("{v:.2}{}", U[i]),
        _ if v < 100.0 => format!("{v:.1}{}", U[i]),
        _ => format!("{v:.0}{}", U[i]),
    }
}

/// Compact binary size for the CPU panel's memory table: 0.6G, 18.4G, 64G, 1.1T.
pub fn gb_short(b: u64) -> String {
    let v = b as f64 / 1_073_741_824.0;
    if v >= 1000.0 {
        format!("{:.1}T", v / 1024.0)
    } else if v < 10.0 {
        format!("{v:.1}G")
    } else {
        format!("{v:.0}G")
    }
}

/// "3d 4h", "5h 12m", "42m": a short duration (uptime, battery time left).
pub fn duration_short(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, (secs / 3600) % 24, (secs / 60) % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

/// ISO 8601 week number (weeks start Monday; week 1 holds the year's first Thursday).
pub fn iso_week(y: i32, m: u32, d: u32) -> u32 {
    let doy = (1..m).map(|mm| days_in_month(y, mm)).sum::<u32>() + d; // 1-based
    let dow = (day_of_week(y, m, d) + 6) % 7 + 1; // 1 = Monday ... 7 = Sunday
    let w = (doy as i32 - dow as i32 + 10) / 7;
    if w < 1 {
        weeks_in_year(y - 1)
    } else if w as u32 > weeks_in_year(y) {
        1
    } else {
        w as u32
    }
}

/// 53 if 1 January is a Thursday, or a Wednesday in a leap year; else 52.
fn weeks_in_year(y: i32) -> u32 {
    let jan1 = (day_of_week(y, 1, 1) + 6) % 7 + 1; // 1 = Monday ... 7 = Sunday
    let leap = days_in_month(y, 2) == 29;
    if jan1 == 4 || (leap && jan1 == 3) { 53 } else { 52 }
}

/// "561K", "12.3K", "845": a short count (handles).
pub fn count_short(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 100_000 {
        format!("{:.0}K", n as f64 / 1e3)
    } else if n >= 10_000 {
        format!("{:.1}K", n as f64 / 1e3)
    } else {
        format!("{n}")
    }
}

/// Memory like Task Manager (binary units): "1.23G", "845M".
pub fn mem_short(b: u64) -> String {
    let mib = b as f64 / 1_048_576.0;
    if mib >= 1024.0 { format!("{:.2}G", mib / 1024.0) } else { format!("{mib:.0}M") }
}

/// "1,234,567" with thousands separators.
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Speed always in "M" units (Kurt's old Network Meter setting): 0.004 MB/s, 1.234 MB/s.
pub fn rate_m(bytes_per_s: f64, bits: bool) -> String {
    let v = if bits { bytes_per_s * 8.0 } else { bytes_per_s } / 1_000_000.0;
    let unit = if bits { "Mb/s" } else { "MB/s" };
    if v < 10.0 {
        format!("{v:.3} {unit}")
    } else if v < 100.0 {
        format!("{v:.2} {unit}")
    } else {
        format!("{v:.1} {unit}")
    }
}

// ---------------------------------------------------------------------------
// Log: %LOCALAPPDATA%\KurtsGadgets\kurtsgadgets.log, cleared at each start.
// ---------------------------------------------------------------------------

// The first failure to write a file (log, settings, network totals), with the path and
// Windows' reason. A strip that can't write its log can't report this there, so main
// puts it in the window title, where another program can read it (2026-11-21: copies
// started by double-click or at sign-in weren't saving anything on the HP).
static WRITE_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn note_write_error(what: &str, path: &std::path::Path, e: &std::io::Error) {
    let mut w = WRITE_ERROR.lock().unwrap();
    if w.is_none() {
        *w = Some(format!("{what} {}: {e}", path.display()));
    }
}

pub fn write_error() -> Option<String> {
    WRITE_ERROR.lock().unwrap().clone()
}

pub fn data_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    let dir = std::path::Path::new(&base).join("KurtsGadgets");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        note_write_error("create", &dir, &e);
        return None;
    }
    Some(dir)
}

pub fn log_reset() {
    if let Some(d) = data_dir() {
        let f = d.join("kurtsgadgets.log");
        if let Err(e) = std::fs::write(&f, "") {
            note_write_error("reset", &f, &e);
        }
    }
}

pub fn log(msg: &str) {
    use std::io::Write;
    let Some(d) = data_dir() else { return };
    let t = now();
    let p = d.join("kurtsgadgets.log");
    match std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        Ok(mut f) => {
            if let Err(e) = writeln!(
                f,
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}  {msg}",
                t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
            ) {
                note_write_error("append", &p, &e);
            }
        }
        Err(e) => note_write_error("open", &p, &e),
    }
}

//! Weather from the US National Weather Service (api.weather.gov): free, no key,
//! public-domain data. Fetched on a background thread every 20 min. The place is a
//! setting (default Stanwood, WA 98292), changed from the right-click menu by ZIP
//! code; the ZIP is turned into city + coordinates by api.zippopotam.us (free, no key).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock, mpsc};

use windows::Win32::Foundation::{RECT, SYSTEMTIME};
use crate::gfx::Pt;

use crate::gadgets::{Action, Gadget};
use crate::gfx::{Align, CYAN, DIM, F, FAINT, GOLD, GREEN, Gfx, LINE, PANEL, TEXT, rr};
use crate::util::{day_of_week, iso_to_local, log, now, time_12h};

// ---------------------------------------------------------------------------
// Location (a setting): ZIP, city, state, coordinates.
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Location {
    pub zip: String,
    pub city: String,
    pub state: String,
    pub lat: f64,
    pub lon: f64,
}

impl Location {
    fn stanwood() -> Self {
        Location { zip: "98292".into(), city: "Stanwood".into(), state: "WA".into(), lat: 48.2412, lon: -122.3707 }
    }

    /// The page opened when the Weather panel is clicked (Kurt's pick, 2026-11-20:
    /// MSN). Spaces as %20 give MSN's cleanest page ("Mount Vernon, WA").
    pub fn msn_url(&self) -> String {
        format!(
            "https://www.msn.com/en-us/weather/forecast/in-{},{}",
            self.city.replace(' ', "%20"),
            self.state
        )
    }
}

static LOCATION: Mutex<Option<Location>> = Mutex::new(None);
/// Bumped when the place changes, so the clock face label can follow it.
pub static LOCATION_GEN: AtomicU64 = AtomicU64::new(0);

pub fn location() -> Location {
    let mut l = LOCATION.lock().unwrap();
    if l.is_none() {
        let s = |k: &str| crate::settings::get(k);
        let saved = (|| {
            Some(Location {
                zip: s("weather_zip")?,
                city: s("weather_city")?,
                state: s("weather_state")?,
                lat: s("weather_lat")?.parse().ok()?,
                lon: s("weather_lon")?.parse().ok()?,
            })
        })();
        *l = Some(saved.unwrap_or_else(Location::stanwood));
    }
    l.clone().unwrap()
}

/// Look up a US ZIP code: city, state and coordinates.
pub fn geocode_zip(zip: &str) -> Result<Location, String> {
    let body = crate::http::get("api.zippopotam.us", &format!("/us/{zip}"), "application/json")
        .map_err(|e| if e.contains("HTTP 404") { format!("ZIP code {zip} wasn't found.") } else { e })?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| format!("bad reply for ZIP {zip}: {e}"))?;
    let p = &v["places"][0];
    let num = |k: &str| p[k].as_str().and_then(|s| s.parse::<f64>().ok());
    Ok(Location {
        zip: zip.to_string(),
        city: p["place name"].as_str().ok_or("no city in reply")?.to_string(),
        state: p["state abbreviation"].as_str().ok_or("no state in reply")?.to_string(),
        lat: num("latitude").ok_or("no latitude in reply")?,
        lon: num("longitude").ok_or("no longitude in reply")?,
    })
}

/// Switch to a new place: save it, drop the old forecast, fetch the new one now.
pub fn set_location(loc: Location) {
    crate::settings::set("weather_zip", &loc.zip);
    crate::settings::set("weather_city", &loc.city);
    crate::settings::set("weather_state", &loc.state);
    crate::settings::set("weather_lat", &format!("{:.4}", loc.lat));
    crate::settings::set("weather_lon", &format!("{:.4}", loc.lon));
    log(&format!("weather location set to {}, {} {} ({:.4},{:.4})", loc.city, loc.state, loc.zip, loc.lat, loc.lon));
    *LOCATION.lock().unwrap() = Some(loc);
    *ENDPOINTS.lock().unwrap() = None;
    *DATA.lock().unwrap() = None;
    LOCATION_GEN.fetch_add(1, SeqCst);
    DATA_GEN.fetch_add(1, SeqCst);
    refresh_now();
    crate::post_data();
}

#[derive(Clone, Copy, PartialEq)]
pub enum Icon {
    Sun,
    Moon,
    PartSun,
    PartMoon,
    Cloud,
    Rain,
    Snow,
    Storm,
    Fog,
}

#[derive(Clone)]
pub struct Day {
    pub label: String,
    pub hi: Option<i64>,
    pub lo: Option<i64>,
    pub icon: Icon,
    /// Chance of rain for the daytime period, in % (NWS `probabilityOfPrecipitation`).
    /// Shown under each day (2026-12-11, Kurt: "Add the rain % under each day").
    pub rain: Option<i64>,
}

#[derive(Clone)]
pub struct Weather {
    pub temp_f: Option<f64>,
    pub text: String,
    pub icon: Icon,
    pub days: Vec<Day>,
    /// When the shown temperature was measured at the station (local time), or when the
    /// strip fetched if the forecast's temperature had to stand in (2026-12-11).
    pub updated: String,
    /// The next forecast periods as written by NWS: (name, short forecast, temperature).
    /// Shown when hovering the Weather panel (2026-11-21).
    pub periods: Vec<(String, String, Option<i64>)>,
}

pub static DATA: Mutex<Option<Result<Weather, String>>> = Mutex::new(None);
pub static DATA_GEN: AtomicU64 = AtomicU64::new(0);
static ENDPOINTS: Mutex<Option<(String, String)>> = Mutex::new(None);
static REFRESH: OnceLock<Mutex<mpsc::Sender<()>>> = OnceLock::new();

/// Wake the weather thread to fetch straight away (e.g. after a ZIP change).
pub fn refresh_now() {
    if let Some(tx) = REFRESH.get() {
        let _ = tx.lock().unwrap().send(());
    }
}

/// Background loop: fetch, publish, then wait 20 min (5 min after a failure) or
/// until refresh_now() wakes it.
pub fn start_thread() {
    // Only ever one weather thread, even when the Weather gadget is turned off and on
    // again (a second thread would lose its wake-up channel and fetch nonstop).
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, SeqCst) {
        return;
    }
    let (tx, rx) = mpsc::channel::<()>();
    let _ = REFRESH.set(Mutex::new(tx));
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        loop {
            let r = fetch();
            let wait = match &r {
                Ok(w) => {
                    log(&format!(
                        "weather ok: {:?} F, '{}', reading {}, {} days",
                        w.temp_f.map(|t| t.round()),
                        w.text,
                        w.updated,
                        w.days.len()
                    ));
                    20 * 60
                }
                Err(e) => {
                    log(&format!("weather failed: {e}"));
                    5 * 60
                }
            };
            // Keep showing the last good forecast if a refresh fails.
            {
                let mut d = DATA.lock().unwrap();
                if r.is_ok() || !matches!(*d, Some(Ok(_))) {
                    *d = Some(r);
                }
            }
            DATA_GEN.fetch_add(1, SeqCst);
            crate::post_data();
            let _ = rx.recv_timeout(std::time::Duration::from_secs(wait));
            while rx.try_recv().is_ok() {} // several wake-ups in a row = one fetch
        }
    });
}

fn api(path: &str) -> Result<serde_json::Value, String> {
    let body = crate::http::get("api.weather.gov", path, "application/geo+json")?;
    serde_json::from_str(&body).map_err(|e| format!("bad JSON from {path}: {e}"))
}

fn path_of(url: &str) -> Option<String> {
    url.strip_prefix("https://api.weather.gov").map(|s| s.to_string())
}

/// Forecast path and nearest observation station; looked up once, then cached.
fn endpoints() -> Result<(String, String), String> {
    if let Some(e) = ENDPOINTS.lock().unwrap().clone() {
        return Ok(e);
    }
    let loc = location();
    let p = api(&format!("/points/{:.4},{:.4}", loc.lat, loc.lon))?;
    let props = &p["properties"];
    let forecast = props["forecast"].as_str().and_then(path_of).ok_or("no forecast URL")?;
    let stations = props["observationStations"].as_str().and_then(path_of).ok_or("no stations URL")?;
    let st = api(&stations)?;
    let station = st["features"][0]["properties"]["stationIdentifier"]
        .as_str()
        .ok_or("no observation station")?
        .to_string();
    log(&format!("weather endpoints: forecast {forecast}, station {station}"));
    let e = (forecast, station);
    *ENDPOINTS.lock().unwrap() = Some(e.clone());
    Ok(e)
}

pub fn fetch() -> Result<Weather, String> {
    let (forecast_path, station) = endpoints()?;
    let fc = api(&forecast_path)?;
    let periods = fc["properties"]["periods"].as_array().ok_or("no forecast periods")?;
    let first = periods.first().ok_or("empty forecast")?;
    let is_day = first["isDaytime"].as_bool().unwrap_or(true);

    // Current conditions from the nearest station (it can lag or omit the temperature).
    // `read_at` = when the station measured it (2026-12-11, Kurt: show "the real latest
    // update"; the header used to show when the strip fetched, which hid readings ~1 h old).
    let (mut temp_f, mut text, mut read_at) = (None, String::new(), None);
    if let Ok(obs) = api(&format!("/stations/{station}/observations/latest")) {
        let p = &obs["properties"];
        temp_f = p["temperature"]["value"].as_f64().map(|c| c * 9.0 / 5.0 + 32.0);
        text = p["textDescription"].as_str().unwrap_or("").to_string();
        read_at = p["timestamp"].as_str().and_then(iso_to_local);
    }
    if temp_f.is_none() {
        temp_f = first["temperature"].as_f64(); // forecast periods are already in F
        read_at = None; // a forecast figure has no reading time: show the fetch time
    }
    if text.is_empty() {
        text = first["shortForecast"].as_str().unwrap_or("").to_string();
    }
    // The picture follows the forecast's first period, not the station's words, so it
    // always matches the Today column (2026-12-11, Kurt: "these two icons should always
    // match"; he picked the forecast). After ~6 PM the first period is tonight's.
    let icon = classify(first["shortForecast"].as_str().unwrap_or(""), is_day);

    // Next three days: each daytime period's high, with the night after it as the low.
    let today = now();
    let mut days = Vec::new();
    for (i, p) in periods.iter().enumerate() {
        if days.len() == 3 {
            break;
        }
        if !p["isDaytime"].as_bool().unwrap_or(false) {
            continue;
        }
        let lo = periods
            .get(i + 1)
            .filter(|n| !n["isDaytime"].as_bool().unwrap_or(true))
            .and_then(|n| n["temperature"].as_i64());
        days.push(Day {
            label: day_label(p["startTime"].as_str().unwrap_or(""), &today),
            hi: p["temperature"].as_i64(),
            lo,
            icon: classify(p["shortForecast"].as_str().unwrap_or(""), true),
            rain: p["probabilityOfPrecipitation"]["value"].as_f64().map(|v| v.round() as i64),
        });
    }
    let written = periods
        .iter()
        .take(10)
        .map(|p| {
            (
                p["name"].as_str().unwrap_or("").to_string(),
                p["shortForecast"].as_str().unwrap_or("").to_string(),
                p["temperature"].as_i64(),
            )
        })
        .collect();
    let updated = time_12h(&read_at.unwrap_or_else(now));
    Ok(Weather { temp_f, text, icon, days, updated, periods: written })
}

/// "Today", or "Sat" from an ISO start time like 2026-11-21T06:00:00-08:00.
fn day_label(start: &str, today: &SYSTEMTIME) -> String {
    let y = start.get(0..4).and_then(|s| s.parse::<i32>().ok());
    let m = start.get(5..7).and_then(|s| s.parse::<u32>().ok());
    let d = start.get(8..10).and_then(|s| s.parse::<u32>().ok());
    match (y, m, d) {
        (Some(y), Some(m), Some(d)) if (1..=12).contains(&m) && (1..=31).contains(&d) => {
            if y == today.wYear as i32 && m == today.wMonth as u32 && d == today.wDay as u32 {
                "Today".into()
            } else {
                ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][day_of_week(y, m, d) as usize].into()
            }
        }
        _ => "?".into(),
    }
}

pub fn classify(t: &str, day: bool) -> Icon {
    let t = t.to_ascii_lowercase();
    let has = |keys: &[&str]| keys.iter().any(|k| t.contains(k));
    if has(&["thunder", "t-storm"]) {
        Icon::Storm
    } else if has(&["snow", "flurr", "sleet", "ice", "wintry"]) {
        Icon::Snow
    } else if has(&["rain", "shower", "drizzle"]) {
        // "Slight Chance Light Rain" (~20%) shows a plain cloud, not rain (2026-12-11,
        // Kurt: "if you see slight with rain then only show cloud"). The rain % under
        // each day still tells the odds.
        if has(&["slight"]) { Icon::Cloud } else { Icon::Rain }
    } else if has(&["fog", "haze", "smoke", "mist"]) {
        Icon::Fog
    } else if has(&["partly", "mostly sunny", "mostly clear", "few clouds"]) {
        if day { Icon::PartSun } else { Icon::PartMoon }
    } else if has(&["cloud", "overcast"]) {
        Icon::Cloud
    } else if day {
        Icon::Sun
    } else {
        Icon::Moon
    }
}

// ---------------------------------------------------------------------------
// Icons: drawn with simple shapes (our own art). Colours carry meaning:
// gold sun, grey cloud, cyan rain, white snow.
// ---------------------------------------------------------------------------

fn sun(g: &Gfx, cx: f32, cy: f32, u: f32) {
    g.circle(cx, cy, u * 0.20, GOLD);
    for k in 0..8 {
        let a = k as f32 * std::f32::consts::FRAC_PI_4;
        let (s, c) = a.sin_cos();
        g.line(cx + c * u * 0.30, cy + s * u * 0.30, cx + c * u * 0.42, cy + s * u * 0.42, u * 0.07, GOLD);
    }
}

fn moon(g: &Gfx, cx: f32, cy: f32, u: f32) {
    g.circle(cx, cy, u * 0.28, DIM);
    g.circle(cx + u * 0.14, cy - u * 0.10, u * 0.25, PANEL);
}

fn cloud(g: &Gfx, cx: f32, cy: f32, u: f32) {
    g.circle(cx - u * 0.17, cy + u * 0.04, u * 0.16, DIM);
    g.circle(cx + u * 0.03, cy - u * 0.07, u * 0.21, DIM);
    g.circle(cx + u * 0.22, cy + u * 0.06, u * 0.14, DIM);
    g.rrect_f(cx - u * 0.34, cy + u * 0.02, u * 0.70, u * 0.19, u * 0.09, DIM);
}

/// A small raindrop centred on (cx, mid): round bottom of radius r, pointed top.
fn rain_drop(g: &Gfx, cx: f32, mid: f32, r: f32) {
    let (top, cy) = (mid - r * 1.7, mid + r * 0.7); // tip, and the circle's centre
    g.circle(cx, cy, r, CYAN);
    let pts = [
        Pt { x: cx, y: top },
        Pt { x: cx - r * 0.92, y: cy - r * 0.40 },
        Pt { x: cx + r * 0.92, y: cy - r * 0.40 },
    ];
    g.polygon(&pts, CYAN, 255);
}

pub fn draw_icon(g: &Gfx, icon: Icon, x: f32, y: f32, size: f32) {
    let (cx, cy, u) = (x + size / 2.0, y + size / 2.0, size);
    match icon {
        Icon::Sun => sun(g, cx, cy, u),
        Icon::Moon => moon(g, cx, cy, u),
        Icon::PartSun => {
            sun(g, cx - u * 0.14, cy - u * 0.14, u * 0.75);
            cloud(g, cx + u * 0.06, cy + u * 0.10, u * 0.80);
        }
        Icon::PartMoon => {
            moon(g, cx - u * 0.12, cy - u * 0.12, u * 0.75);
            cloud(g, cx + u * 0.06, cy + u * 0.10, u * 0.80);
        }
        Icon::Cloud => cloud(g, cx, cy, u),
        Icon::Rain => {
            cloud(g, cx, cy - u * 0.12, u);
            for k in 0..3 {
                let x0 = cx - u * 0.18 + k as f32 * u * 0.18;
                g.line(x0, cy + u * 0.20, x0 - u * 0.06, cy + u * 0.38, u * 0.06, CYAN);
            }
        }
        Icon::Snow => {
            cloud(g, cx, cy - u * 0.12, u);
            for k in 0..3 {
                let x0 = cx - u * 0.18 + k as f32 * u * 0.18;
                g.circle(x0, cy + u * 0.29 + if k == 1 { u * 0.06 } else { 0.0 }, u * 0.045, TEXT);
            }
        }
        Icon::Storm => {
            cloud(g, cx, cy - u * 0.12, u);
            let pts = [
                Pt { x: cx + u * 0.04, y: cy + u * 0.12 },
                Pt { x: cx - u * 0.10, y: cy + u * 0.30 },
                Pt { x: cx + u * 0.01, y: cy + u * 0.30 },
                Pt { x: cx - u * 0.06, y: cy + u * 0.46 },
                Pt { x: cx + u * 0.12, y: cy + u * 0.24 },
                Pt { x: cx + u * 0.01, y: cy + u * 0.24 },
            ];
            g.polygon(&pts, GOLD, 255);
        }
        Icon::Fog => {
            for (k, dx) in [(0, 0.0), (1, 0.06), (2, -0.04)] {
                let yy = cy - u * 0.16 + k as f32 * u * 0.16;
                g.line(cx - u * 0.34 + dx * u, yy, cx + u * 0.34 + dx * u, yy, u * 0.07, DIM);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The gadget
// ---------------------------------------------------------------------------

/// Forecast row sizes, 96-DPI pixels (2026-11-21, Kurt: "get things as big as we can
/// without completely crunching them together"). Were: label 11 (10 px font), icon 20,
/// numbers 10 (10 px font), columns inside the text area.
const FC_LABEL: i32 = 12; // day name, 11 px font
const FC_ICON: i32 = 26;
const FC_NUMS: i32 = 12; // high/low, 11 px font
const FC_RAIN: i32 = 12; // rain chance, 10 px font + drop (2026-12-11)
/// How far the three day columns reach into the panel's side padding, each side.
const FC_SPREAD: i32 = 4;

/// Dev option `--conditions=TEXT`: show TEXT as the current conditions (to check how
/// long descriptions wrap without waiting for that weather).
fn conditions_override() -> Option<&'static str> {
    static O: OnceLock<Option<String>> = OnceLock::new();
    O.get_or_init(|| std::env::args().find_map(|a| a.strip_prefix("--conditions=").map(|s| s.to_string())))
        .as_deref()
}

/// Split `s` into at most two lines that fit `width` (the second may still be too long;
/// the text drawer cuts it with "...").
fn wrap_two(g: &Gfx, s: &str, f: F, width: i32) -> (String, String) {
    let words: Vec<&str> = s.split_whitespace().collect();
    let mut first = String::new();
    let mut i = 0;
    while i < words.len() {
        let candidate = if first.is_empty() { words[i].to_string() } else { format!("{first} {}", words[i]) };
        if !first.is_empty() && g.text_w(&candidate, f) > width {
            break;
        }
        first = candidate;
        i += 1;
    }
    (first, words[i..].join(" "))
}

pub struct WeatherG {
    data: Option<Result<Weather, String>>,
    seen: u64,
    zone: RefCell<RECT>,
}

impl WeatherG {
    pub fn new() -> Self {
        start_thread();
        WeatherG { data: None, seen: 0, zone: RefCell::new(RECT::default()) }
    }
}

impl Gadget for WeatherG {
    fn height(&self) -> i32 {
        // Header, temperature row (conditions beside it), separator gap, forecast.
        // 2026-11-21: the conditions line moved up beside the temperature (Kurt) and its
        // 12 px went into a bigger forecast; the panel is 3 px shorter than before (99).
        // 2026-12-11: + the rain % row under each day.
        14 + 28 + 4 + FC_LABEL + FC_ICON + FC_NUMS + FC_RAIN
    }

    fn tick(&mut self, _now: &SYSTEMTIME, _sec: u64) -> bool {
        false
    }

    fn poll(&mut self) -> bool {
        let g = DATA_GEN.load(SeqCst);
        if g == self.seen {
            return false;
        }
        self.seen = g;
        self.data = DATA.lock().unwrap().clone();
        true
    }

    fn draw(&self, g: &Gfx, r: RECT) {
        *self.zone.borrow_mut() = r;
        let (x0, x1) = (r.left, r.right);
        let mut y = r.top;
        let loc = location();
        let place = format!("{}, {}", loc.city.to_uppercase(), loc.state);
        // The place name comes first; the "updated" time shows only if there's room for both.
        let time_w = match &self.data {
            Some(Ok(w)) => g.text_w(&w.updated, F::Small) + g.s(6),
            _ => 0,
        };
        let show_time = g.text_w(&place, F::Caps) + time_w <= x1 - x0;
        let place_right = if show_time { x1 - time_w } else { x1 };
        g.text(&place, rr(x0, y, place_right, y + g.s(14)), F::Caps, FAINT, Align::Left);
        let w = match &self.data {
            None => {
                g.text("Loading\u{2026}", rr(x0, y + g.s(20), x1, y + g.s(40)), F::Small, FAINT, Align::Left);
                return;
            }
            Some(Err(_)) => {
                g.text("Weather unavailable", rr(x0, y + g.s(20), x1, y + g.s(36)), F::Small, FAINT, Align::Left);
                g.text("retrying every 5 min", rr(x0, y + g.s(36), x1, y + g.s(50)), F::Small, FAINT, Align::Left);
                return;
            }
            Some(Ok(w)) => w,
        };
        if show_time {
            g.text(&w.updated, rr(x0, y, x1, y + g.s(14)), F::Small, FAINT, Align::Right);
        }
        y += g.s(14);

        // Current temperature, then the conditions ("Clear"), then the picture, all on one
        // row. Kurt, 2026-11-21: move "Clear" up next to the sun to free vertical space.
        let temp = w.temp_f.map(|t| format!("{:.0}\u{00B0}", t)).unwrap_or_else(|| "--".into());
        let row = rr(x0, y, x1, y + g.s(28));
        g.text(&temp, rr(x0, y, x1 - g.s(32), row.bottom), F::NumBig, GREEN, Align::Left);
        let icon_x = x1 - g.s(30);
        draw_icon(g, w.icon, icon_x as f32, y as f32, g.sf(28.0));
        // The gap between the temperature and the picture: one line at 11 px if it fits,
        // otherwise two lines at 10 px ("Mostly / Cloudy"), cut with "..." if still too long.
        let gx0 = x0 + g.text_w(&temp, F::NumBig) + g.s(3);
        let gx1 = icon_x - g.s(2);
        let cond = conditions_override().unwrap_or(&w.text);
        if gx1 > gx0 {
            let gw = gx1 - gx0;
            if g.text_w(cond, F::Body) <= gw {
                g.text(cond, rr(gx0, row.top, gx1, row.bottom), F::Body, DIM, Align::Center);
            } else {
                let (l1, l2) = wrap_two(g, cond, F::Small, gw);
                let mid = row.top + g.s(14);
                if l2.is_empty() {
                    g.text(&l1, rr(gx0, row.top, gx1, row.bottom), F::Small, DIM, Align::Center);
                } else {
                    g.text(&l1, rr(gx0, mid - g.s(12), gx1, mid), F::Small, DIM, Align::Center);
                    g.text(&l2, rr(gx0, mid, gx1, mid + g.s(12)), F::Small, DIM, Align::Center);
                }
            }
        }
        y += g.s(28) + g.s(4);
        g.fill(rr(x0, y - g.s(2), x1, y - g.s(2) + 1), LINE);

        // Next three days, spread a little wider than the text area (into the panel's side
        // padding) so each column has room for bigger text and icons (Kurt, 2026-11-21).
        let (fx0, fx1) = (x0 - g.s(FC_SPREAD), x1 + g.s(FC_SPREAD));
        let cols = w.days.len().max(1) as i32;
        let cw = (fx1 - fx0) / cols;
        let isz = g.sf(FC_ICON as f32);
        for (i, d) in w.days.iter().enumerate() {
            let cx0 = fx0 + i as i32 * cw;
            let cx1 = if i as i32 == cols - 1 { fx1 } else { cx0 + cw };
            g.text(&d.label, rr(cx0, y, cx1, y + g.s(FC_LABEL)), F::Body, FAINT, Align::Center);
            draw_icon(g, d.icon, (cx0 + cx1) as f32 / 2.0 - isz / 2.0, (y + g.s(FC_LABEL)) as f32, isz);
            let hl = match (d.hi, d.lo) {
                (Some(h), Some(l)) => format!("{h}/{l}"),
                (Some(h), None) => format!("{h}"),
                _ => "--".into(),
            };
            let ny = y + g.s(FC_LABEL + FC_ICON);
            g.text(&hl, rr(cx0, ny, cx1, ny + g.s(FC_NUMS)), F::Num, TEXT, Align::Center);
            // Rain chance: a small cyan drop + "20%", centred as one group.
            if let Some(p) = d.rain {
                let pct = format!("{p}%");
                let ry = ny + g.s(FC_NUMS);
                let r = g.sf(2.6); // drop's round bottom
                let drop_w = (r * 2.0).ceil() as i32;
                let gap = g.s(2);
                let tw = g.text_w(&pct, F::NumSmall);
                let gx = (cx0 + cx1 - (drop_w + gap + tw)) / 2;
                let mid = ry as f32 + g.sf(FC_RAIN as f32) / 2.0;
                rain_drop(g, gx as f32 + r, mid, r);
                g.text(&pct, rr(gx + drop_w + gap, ry, cx1, ry + g.s(FC_RAIN)), F::NumSmall, CYAN, Align::Left);
            }
        }
    }

    fn click(&mut self, _x: i32, _y: i32, _dbl: bool) -> Action {
        Action::Open(location().msn_url())
    }

    /// The written forecast, period by period, as NWS words it (2026-11-21, v1.2).
    fn hover(&self, _x: i32, _y: i32) -> Option<String> {
        let loc = location();
        let mut s = format!("{}, {}", loc.city, loc.state);
        match &self.data {
            Some(Ok(w)) => {
                let now = w.temp_f.map(|t| format!("{t:.0}\u{00B0}")).unwrap_or_else(|| "--".into());
                s.push_str(&format!(" \u{00B7} now {now}, {} (updated {})", w.text, w.updated));
                for (name, short, t) in w.periods.iter().take(7) {
                    let temp = t.map(|t| format!(", {t}\u{00B0}")).unwrap_or_default();
                    s.push_str(&format!("\n{name}: {short}{temp}"));
                }
            }
            Some(Err(e)) => s.push_str(&format!("\nWeather unavailable: {e}")),
            None => s.push_str("\nLoading\u{2026}"),
        }
        s.push_str("\nClick: full forecast on MSN");
        Some(s)
    }

    fn name(&self) -> &'static str {
        "weather"
    }
}

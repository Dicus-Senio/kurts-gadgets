//! Settings: %LOCALAPPDATA%\KurtsGadgets\settings.ini, plain `key=value` lines.
//! Holds the weather location and the panel order. Missing file or keys = defaults.
//! (Start with Windows is not stored here: the registry Run entry is the truth.)

use std::collections::BTreeMap;
use std::sync::Mutex;

use crate::util::{data_dir, log};

static CACHE: Mutex<Option<BTreeMap<String, String>>> = Mutex::new(None);

fn path() -> Option<std::path::PathBuf> {
    data_dir().map(|d| d.join("settings.ini"))
}

fn load() -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let text = path().and_then(|p| match std::fs::read_to_string(&p) {
        Ok(t) => Some(t),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                crate::util::note_write_error("read", &p, &e);
            }
            None
        }
    });
    if let Some(text) = text {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                map.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }
    map
}

pub fn get(key: &str) -> Option<String> {
    let mut cache = CACHE.lock().unwrap();
    if cache.is_none() {
        *cache = Some(load());
    }
    cache.as_ref().unwrap().get(key).cloned()
}

pub fn set(key: &str, value: &str) {
    let mut cache = CACHE.lock().unwrap();
    if cache.is_none() {
        *cache = Some(load());
    }
    let map = cache.as_mut().unwrap();
    map.insert(key.to_string(), value.to_string());
    save(map);
}

/// Drop every key `keep` turns down and save the file if anything went. Returns true
/// when something was dropped. A missing file stays missing.
pub fn retain(keep: impl Fn(&str) -> bool) -> bool {
    let mut cache = CACHE.lock().unwrap();
    if cache.is_none() {
        *cache = Some(load());
    }
    let map = cache.as_mut().unwrap();
    let before = map.len();
    map.retain(|k, _| keep(k));
    let dropped = map.len() != before;
    if dropped {
        save(map);
    }
    dropped
}

fn save(map: &BTreeMap<String, String>) {
    let mut text = String::from("# Kurts Gadgets settings (written by the app; safe to edit while it's closed)\n");
    for (k, v) in map.iter() {
        text.push_str(&format!("{k}={v}\n"));
    }
    if let Some(p) = path() {
        if let Err(e) = std::fs::write(&p, text) {
            crate::util::note_write_error("save", &p, &e);
            log(&format!("could not save settings: {e}"));
        }
    }
}

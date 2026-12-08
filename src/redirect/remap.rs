//! Named mapping profiles.
//!
//! One file per keyboard, because the same key can sit somewhere else on the
//! next machine. The files live in `profiles\` next to the program, and the
//! selection is kept in `profile.txt`; an empty selection means "no mapping at
//! all", which is the default.
//!
//! ```text
//! # keymap: virtual key = hid usage (hex)
//! 5B=E0
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::SystemTime;

/// Name of the selection file. Its content is a profile name, or `none`.
/// The old single-file layout, migrated into a profile on first run.
const LEGACY: &str = "keymap.ini";
/// Where the profiles live.
const FOLDER: &str = "profiles";

/// What an empty selection means.
pub const NONE: &str = "无";

fn base() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.to_path_buf())
}

fn profiles_dir() -> Option<PathBuf> {
    Some(base()?.join(FOLDER))
}

fn profile_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name == NONE {
        return None;
    }
    // A name is a file name: refuse anything that would leave the folder.
    if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
        return None;
    }
    Some(profiles_dir()?.join(format!("{name}.ini")))
}


/// Every profile on disk, sorted by name.
#[must_use]
pub fn list() -> Vec<String> {
    let Some(dir) = profiles_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "ini" {
                return None;
            }
            Some(path.file_stem()?.to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    names
}

/// The selected profile, or `无` when nothing is selected.
#[must_use]
pub fn active() -> String {
    ACTIVE
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .unwrap_or_else(|| NONE.to_owned())
}

/// Remembers which profile is in use.
pub fn set_active(name: &str) {
    if let Ok(mut slot) = ACTIVE.lock() {
        *slot = Some(name.to_owned());
    }
}

/// Which profile this run is using. Deliberately not saved: every start begins
/// with no mapping at all, and the window decides from there.
static ACTIVE: Mutex<Option<String>> = Mutex::new(None);

/// Reads one profile.
#[must_use]
pub fn load(name: &str) -> HashMap<u16, u8> {
    let Some(path) = profile_path(name) else {
        return HashMap::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    parse(&text)
}

fn parse(text: &str) -> HashMap<u16, u8> {
    let mut table = HashMap::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((source, target)) = line.split_once('=') else {
            continue;
        };
        if let (Ok(source), Ok(target)) = (
            u16::from_str_radix(source.trim(), 16),
            u8::from_str_radix(target.trim(), 16),
        ) {
            table.insert(source, target);
        }
    }
    table
}

/// Writes a profile, replacing what was there.
pub fn save(name: &str, rows: &[(u16, u8)]) -> std::io::Result<()> {
    let Some(path) = profile_path(name) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "profile name is not usable",
        ));
    };
    if let Some(dir) = profiles_dir() {
        std::fs::create_dir_all(dir)?;
    }
    let mut text = String::from("# keymap: virtual key = hid usage (hex)\n");
    for (vk, usage) in rows {
        text.push_str(&format!("{vk:02X}={usage:02X}\n"));
    }
    std::fs::write(path, text)
}

/// Removes a profile. Selecting it afterwards means "no mapping".
pub fn delete(name: &str) -> std::io::Result<()> {
    let Some(path) = profile_path(name) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "profile name is not usable",
        ));
    };
    std::fs::remove_file(path)
}

/// Moves the old single mapping file into a profile the first time this runs.
pub fn migrate_legacy() {
    let Some(dir) = base() else {
        return;
    };
    let legacy = dir.join(LEGACY);
    if !legacy.exists() {
        return;
    }
    let Ok(text) = std::fs::read_to_string(&legacy) else {
        return;
    };
    if parse(&text).is_empty() {
        let _ = std::fs::remove_file(&legacy);
        return;
    }
    if let Some(target) = profile_path("默认") {
        let _ = std::fs::create_dir_all(profiles_dir().unwrap_or_default());
        let _ = std::fs::write(target, text);
        set_active("默认");
    }
    let _ = std::fs::remove_file(&legacy);
}

/// The target for `vk` in the selected profile, if it maps it.
#[must_use]
pub fn lookup(vk: u16) -> Option<u8> {
    let name = active();
    if name == NONE {
        return None;
    }
    let path = profile_path(&name)?;
    let stamp = std::fs::metadata(&path).and_then(|meta| meta.modified()).ok();

    let mut guard = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let stale = match guard.as_ref() {
        None => true,
        Some((cached_name, cached_stamp, _)) => *cached_name != name || *cached_stamp != stamp,
    };
    if stale {
        let table = load(&name);
        *guard = Some((name.clone(), stamp, table));
    }
    guard
        .as_ref()
        .and_then(|(_, _, table)| table.get(&vk).copied())
}

type Entry = (String, Option<SystemTime>, HashMap<u16, u8>);

static CACHE: Mutex<Option<Entry>> = Mutex::new(None);

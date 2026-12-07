//! A table that turns one key into another before it is sent.
//!
//! Remote-desktop clients map Mac modifiers onto Windows ones, and the mapping
//! is not always the one the user wants: Command arrives as the Windows key,
//! Option as Alt. The table lets the user say "this key should be Ctrl".
//!
//! The file sits next to the program and is re-read whenever it changes, so the
//! window can save it and the running engine picks it up without a restart:
//!
//! ```text
//! # virtual key = hid usage, both hexadecimal
//! 5B = E0   # left Windows -> left Ctrl
//! ```

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::SystemTime;

const FILE: &str = "keymap.ini";

static CACHE: Mutex<Option<(Option<SystemTime>, HashMap<u16, u8>)>> = Mutex::new(None);

fn path() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join(FILE))
}

fn parse(path: &std::path::Path) -> HashMap<u16, u8> {
    let mut table = HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return table;
    };

    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((source, target)) = line.split_once('=') else {
            continue;
        };
        let source = u16::from_str_radix(source.trim(), 16);
        let target = u8::from_str_radix(target.trim(), 16);
        if let (Ok(source), Ok(target)) = (source, target) {
            table.insert(source, target);
        }
    }
    table
}

/// The target for `vk`, if the table maps it.
///
/// The file is checked on every call: a metadata read costs far less than the
/// work a single keystroke already does, and it means a saved mapping applies
/// immediately.
#[must_use]
pub fn lookup(vk: u16) -> Option<u8> {
    let path = path()?;
    let stamp = std::fs::metadata(&path).and_then(|meta| meta.modified()).ok();

    let mut guard = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let stale = match guard.as_ref() {
        None => true,
        Some((cached, _)) => *cached != stamp,
    };
    if stale {
        let table = parse(&path);
        *guard = Some((stamp, table));
    }

    guard.as_ref().and_then(|(_, table)| table.get(&vk).copied())
}

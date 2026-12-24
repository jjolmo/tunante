//! Names in the local mirror.
//!
//! A mirror name equals the remote name wherever possible, because the cores
//! open companions by the raw name they read from file contents (`_lib` tags,
//! TXTH targets, `<stem>.m3u`). Only characters illegal on this OS are
//! replaced, and names that would collide on a case-insensitive or
//! normalising file system get a ` (2)` suffix. Names are never decoded back:
//! the remote path is stored next to the mirror path.

use std::collections::{HashMap, HashSet};

use unicode_normalization::UnicodeNormalization;

/// Whether this OS's usual file systems fold case (and, on macOS, Unicode).
pub fn folds_names() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

/// The remote name made legal on this OS.
pub fn legal_name(remote: &str) -> String {
    let mut out: String = remote
        .chars()
        .map(|c| match c {
            '\0' | '/' => '_',
            '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\' if cfg!(windows) => '_',
            c if cfg!(windows) && (c as u32) < 32 => '_',
            c => c,
        })
        .collect();
    if cfg!(windows) {
        while out.ends_with('.') || out.ends_with(' ') {
            out.pop();
            out.push('_');
            break;
        }
        let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
        const RESERVED: &[&str] = &[
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ];
        if RESERVED.contains(&stem.as_str()) {
            out.insert(0, '_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// The key two names collide on, on this OS.
pub fn collision_key(name: &str) -> String {
    if folds_names() {
        name.nfc().collect::<String>().to_lowercase()
    } else {
        name.to_string()
    }
}

fn with_suffix(name: &str, n: usize) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{} ({n}){}", &name[..i], &name[i..]),
        _ => format!("{name} ({n})"),
    }
}

/// Mirror names for one directory's entries. `known` holds the mirror names
/// already recorded for remote names seen before, which are kept so a refresh
/// that lists in another order cannot swap two files' paths. New names are
/// assigned in byte order.
pub fn assign_names(
    remote_names: &[String],
    known: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut taken: HashSet<String> = HashSet::new();
    let mut out = HashMap::new();
    for r in remote_names {
        if let Some(m) = known.get(r) {
            if taken.insert(collision_key(m)) {
                out.insert(r.clone(), m.clone());
            }
        }
    }
    let mut fresh: Vec<&String> = remote_names
        .iter()
        .filter(|r| !out.contains_key(*r))
        .collect();
    fresh.sort();
    for r in fresh {
        let base = legal_name(r);
        let mut name = base.clone();
        let mut n = 2;
        while !taken.insert(collision_key(&name)) {
            name = with_suffix(&base, n);
            n += 1;
        }
        out.insert(r.clone(), name);
    }
    out
}

/// Whether the mirror name differs from the remote one.
pub fn is_renamed(remote: &str, mirror: &str) -> bool {
    remote != mirror
}

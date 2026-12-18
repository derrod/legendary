//! Wine registry / WINE prefix helpers.
//!
//! Port of `legendary/lfs/wine_helpers.py`.
//!
//! This module compiles on Windows, Linux and macOS (no platform gate). The WINE-specific
//! helpers gracefully degrade on non-WINE systems, mirroring the Python behaviour.
//!
//! Deviations:
//! - `configparser` usage is ported to the `ini` crate (which re-exports `configparser`).
//!   The `ini`/`configparser` crate lowercases all section and key names, whereas the Python
//!   `ConfigParser(optionxform=str)` preserves case; lookups therefore use lowercased names.
//! - Comment symbols are `;`, `#` and `/`; the Python `WINE` prefix (a multi-character
//!   prefix) cannot be represented because `configparser` only supports single-character
//!   comment symbols. This is a documented limitation.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use log::warn;
use ini::configparser::ini::Ini;

/// Read a WINE `user.reg` file into a case-sensitive config (see module doc for the
/// case-folding deviation).
pub fn read_registry(wine_pfx: &str) -> Ini {
    let mut reg = Ini::new();
    reg.set_comment_symbols(&[';', '#', '/']);
    let user_reg = Path::new(wine_pfx).join("user.reg");
    let input = fs::read_to_string(&user_reg).unwrap_or_default();
    if let Err(e) = reg.read(input) {
        warn!("Failed to read wine registry {user_reg:?}: {e}");
    }
    reg
}

/// Return the WINE "Shell Folders" mapping, resolving each value relative to
/// `<wine_pfx>/drive_c`.
pub fn get_shell_folders(registry: &Ini, wine_pfx: &str) -> HashMap<String, String> {
    let mut folders = HashMap::new();
    let section = "software\\microsoft\\windows\\currentversion\\explorer\\shell folders";
    let secmap = match registry.get_map_ref().get(section) {
        Some(m) => m,
        None => return folders,
    };
    let drive_c = Path::new(wine_pfx).join("drive_c");
    for (k, v) in secmap {
        let key = k.trim_matches('"').trim().to_string();
        let path = v.as_deref().unwrap_or("");
        let path_cleaned = path.trim_matches('"').trim().replace('\\', "/").replace("C:/", "");
        folders.insert(key, drive_c.join(&path_cleaned).to_string_lossy().to_string());
    }
    folders
}

/// Find a file case-insensitively. A no-op on Windows.
pub fn case_insensitive_file_search(path: &str) -> String {
    if cfg!(windows) {
        return path.to_string();
    }
    let p = Path::new(path);
    if p.try_exists().unwrap_or(false) {
        return path.to_string();
    }
    let norm = p.to_string_lossy().replace('\\', "/");
    let mut parts: Vec<&str> = norm.split('/').collect();
    if let Some(first) = parts.first_mut() {
        if first.is_empty() {
            *first = "/";
        }
    }
    let mut computed = parts.first().copied().unwrap_or("").to_string();
    for part in parts.iter().skip(1) {
        if part.is_empty() {
            continue;
        }
        let cp = Path::new(&computed);
        if !cp.try_exists().unwrap_or(false) {
            computed = cp.join(part).to_string_lossy().to_string();
            continue;
        }
        let exact = cp.join(part);
        if exact.try_exists().unwrap_or(false) {
            computed = exact.to_string_lossy().to_string();
            continue;
        }
        let mut found = part.to_string();
        let lower = part.to_lowercase();
        if let Ok(rd) = fs::read_dir(cp) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.to_lowercase() == lower {
                    found = name;
                    break;
                }
            }
        }
        computed = cp.join(&found).to_string_lossy().to_string();
    }
    let final_path = Path::new(&computed);
    fs::canonicalize(final_path)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| computed)
}

/// Attempt to find a path case-insensitively.
pub fn case_insensitive_path_search(path: &str) -> String {
    let mut parts: Vec<String> = Path::new(path)
        .to_string_lossy()
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    parts.insert(0, "/".to_string());

    let mut longest_path: Vec<String> = Vec::new();
    let mut remaining: Vec<String> = Vec::new();
    for i in (1..=parts.len()).rev() {
        let mut cand = PathBuf::new();
        for s in &parts[..i] {
            cand.push(s);
        }
        if cand.try_exists().unwrap_or(false) {
            longest_path = parts[..i].to_vec();
            remaining = parts[i..].to_vec();
            break;
        }
    }

    let mut base = PathBuf::new();
    for s in &longest_path {
        base.push(s);
    }
    let mut still_remaining: Vec<String> = Vec::new();
    for (idx, part) in remaining.iter().enumerate() {
        let mut matched = false;
        if let Ok(rd) = fs::read_dir(&base) {
            let lower = part.to_lowercase();
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.to_lowercase() == lower && entry.path().is_dir() {
                    base.push(&name);
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            still_remaining = remaining[idx..].to_vec();
            break;
        }
    }
    for r in &still_remaining {
        base.push(r);
    }
    fs::canonicalize(&base)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| base.to_string_lossy().to_string())
}

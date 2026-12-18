//! CrossOver.app prefix helpers (macOS), importable on all platforms.
//!
//! Port of `legendary/lfs/crossover.py`.
//!
//! The functions are named `mac_*` to match the Python module and only do something useful
//! on macOS; on other platforms `mdfind`/`launchctl` simply fail and are logged, and bottle
//! lookups return an empty/default result.
//!
//! Deviations:
//! - `std::process::Command` replaces `subprocess`.
//! - Plist files are read with the `plist` crate (`Value::from_file`) instead of `plistlib`.
//! - `mac_get_crossover_version` reads `CFBundleShortVersionString` from `Info.plist`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use log::{debug, warn};
use plist::Value;

fn bottles_dir() -> PathBuf {
    let home = std::env::var("HOME").ok().map(PathBuf::from).unwrap_or_default();
    home.join("Library").join("Application Support").join("CrossOver").join("Bottles")
}

/// Read `CFBundleShortVersionString` from a CrossOver app bundle's `Info.plist`.
pub fn mac_get_crossover_version(app_path: &str) -> Option<String> {
    let plist_path = Path::new(app_path).join("Contents").join("Info.plist");
    let value = Value::from_file(&plist_path).ok()?;
    let dict = value.as_dictionary()?;
    dict.get("CFBundleShortVersionString")
        .and_then(|v| v.as_string())
        .map(|s| s.to_string())
}

/// Find installed CrossOver apps, sorted by version descending.
pub fn mac_find_crossover_apps() -> Vec<(String, String)> {
    let mut paths = vec!["/Applications/CrossOver.app".to_string()];
    match std::process::Command::new("mdfind")
        .arg(r#"kMDItemCFBundleIdentifier="com.codeweavers.CrossOver""#)
        .output()
    {
        Ok(out) => {
            let s = String::from_utf8_lossy(&out.stdout);
            for line in s.trim().lines() {
                let line = line.trim();
                if !line.is_empty() {
                    paths.push(line.to_string());
                }
            }
        }
        Err(e) => warn!("Trying to find CrossOver installs via mdfind failed: {e}"),
    }
    let valid: Vec<String> = paths
        .into_iter()
        .filter(|p| Path::new(p).join("Contents").join("Info.plist").exists())
        .collect();
    let mut found_tuples: HashSet<(String, String)> = HashSet::new();
    for path in valid {
        let Some(version) = mac_get_crossover_version(&path) else { continue };
        debug!("Found Crossover {} at {}", version, path);
        found_tuples.insert((version, path));
    }
    let mut v: Vec<(String, String)> = found_tuples.into_iter().collect();
    v.sort_by(|a, b| b.cmp(a));
    v
}

/// List valid CrossOver bottle names.
pub fn mac_get_crossover_bottles() -> Vec<String> {
    let bottles_path = bottles_dir();
    if !bottles_path.exists() {
        return Vec::new();
    }
    let mut bottles: Vec<String> = fs::read_dir(&bottles_path)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| mac_is_valid_bottle(name))
        .collect();
    bottles.sort();
    bottles
}

/// Return `true` if `bottle_name` is a valid CrossOver bottle.
pub fn mac_is_valid_bottle(bottle_name: &str) -> bool {
    let bottles_path = bottles_dir();
    bottles_path.join(bottle_name).join("cxbottle.conf").exists()
}

/// Return the path to a CrossOver bottle.
pub fn mac_get_bottle_path(bottle_name: &str) -> String {
    let bottles_path = bottles_dir();
    bottles_path.join(bottle_name).to_string_lossy().to_string()
}

/// Return `true` if CrossOver appears to be running (`true` on error, "assume the worst").
pub fn mac_is_crossover_running() -> bool {
    match std::process::Command::new("launchctl").arg("list").output() {
        Ok(out) => String::from_utf8_lossy(&out.stdout).contains("com.codeweavers.CrossOver."),
        Err(e) => {
            warn!("Getting list of running application bundles failed: {e}");
            true
        }
    }
}

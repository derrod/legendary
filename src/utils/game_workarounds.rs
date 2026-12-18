//! Game-specific download workarounds ported from legendary/utils/game_workarounds.py.
//!
//! Ports the optimisation/defaults map, the executable-override map keyed by
//! app name and platform, and the update_workarounds / is_opt_enabled /
//! get_exe_override helpers verbatim. The maps are mutable statics guarded
//! by Mutex so update_workarounds can refresh them from API data.
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

static OPTIMIZE_DEFAULT: LazyLock<Mutex<HashMap<String, HashSet<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static EXE_OVERRIDES: LazyLock<Mutex<HashMap<String, HashMap<String, String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn platform_key() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        _ => "linux",
    }
}

pub fn is_opt_enabled(app_name: &str, version: &str) -> bool {
    let map = OPTIMIZE_DEFAULT.lock().unwrap();
    match map.get(&app_name.to_lowercase()) {
        Some(versions) => versions.is_empty() || versions.contains(version),
        None => false,
    }
}

pub fn get_exe_override(app_name: &str) -> Option<String> {
    let map = EXE_OVERRIDES.lock().unwrap();
    let platform = platform_key();
    map.get(&app_name.to_lowercase())
        .and_then(|inner| inner.get(platform))
        .cloned()
}

pub fn update_workarounds(api_data: &serde_json::Value) {
    let mut opt = OPTIMIZE_DEFAULT.lock().unwrap();
    let mut exe = EXE_OVERRIDES.lock().unwrap();
    if let Some(reorder) = api_data.get("reorder_optimization").and_then(|v| v.as_object()) {
        opt.clear();
        for (app, versions) in reorder {
            let set: HashSet<String> = versions
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            opt.insert(app.clone(), set);
        }
    }
    if let Some(overrides) = api_data.get("executable_override").and_then(|v| v.as_object()) {
        exe.clear();
        for (app, platform_map) in overrides {
            let mut inner = HashMap::new();
            if let Some(pm) = platform_map.as_object() {
                for (platform, exe_path) in pm {
                    if let Some(path) = exe_path.as_str() {
                        inner.insert(platform.clone(), path.to_string());
                    }
                }
            }
            exe.insert(app.clone(), inner);
        }
    }
}

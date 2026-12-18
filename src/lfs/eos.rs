//! EOS overlay helpers and registry queries for the LFS layer.
//
//! Port of legendary/lfs/eos.py.
//
//! Deviations from the Python original:
//! - On Windows the winreg crate is used via src/lfs/windows_helpers.rs instead of
//!   Python's winreg module. Missing keys/values yield None (query) or an empty vec
//!   (list), mirroring that module's behaviour.
//! - On non-Windows platforms a WINE prefix is required; user.reg is parsed with the
//!   ini crate (same as wine_helpers.rs). configparser lowercases keys, matching
//!   Python's default ConfigParser behaviour.
//! - EOSOverlayApp and EOSHApp are static Game values built once (the Python module
//!   builds them at import time).

use std::collections::HashMap;
use std::path::PathBuf;

#[cfg(windows)]
use winreg::HKEY;

use log::debug;
#[cfg(not(windows))]
use log::error;
use serde_json::json;

use crate::models::game::Game;

/// Registry key holding the EOS overlay path.
pub const EOS_OVERLAY_KEY: &str = r#"SOFTWARE\Epic Games\EOS"#;
/// WINE-escaped variant of EOS_OVERLAY_KEY (each backslash doubled).
pub const WINE_EOS_OVERLAY_KEY: &str = r#"SOFTWARE\\Epic Games\\EOS"#;
/// Registry value name holding the EOS overlay path.
pub const EOS_OVERLAY_VALUE: &str = "OverlayPath";
/// Registry key for Vulkan implicit layers.
pub const VULKAN_OVERLAY_KEY: &str = r#"SOFTWARE\Khronos\Vulkan\ImplicitLayers"#;

/// Dummy Game object used with Core methods that expect them — the EOS overlay.
/// Python has this as a module-level constant; Rust statics cannot run
/// non-const initializers, so it is a constructor function instead.
pub fn eos_overlay_app() -> Game {
    Game {
    app_name: "98bc04bc842e4906993fd6d6644ffb8d".to_string(),
    app_title: "Epic Online Services Overlay".to_string(),
    asset_infos: HashMap::new(),
    base_urls: Vec::new(),
    metadata: json!({
        "namespace": "302e5ede476149b1bc3e4fe6ae45e50e",
        "id": "cc15684f44d849e89e9bf4cec0508b68",
    }),
    sidecar: None,
    achievements: None,
    }
}

/// Dummy Game object — the EOS Windows service (EOSH).
/// Constructor function; see eos_overlay_app for the deviation note.
pub fn eos_happ() -> Game {
    Game {
    app_name: "c9e2eb9993a1496c99dc529b49a07339".to_string(),
    app_title: "Epic Online Services Helper (EOSH)".to_string(),
    asset_infos: HashMap::new(),
    base_urls: Vec::new(),
    metadata: json!({
        "namespace": "302e5ede476149b1bc3e4fe6ae45e50e",
        "id": "1108a9c0af47438da91331753b22ea21",
    }),
    sidecar: None,
    achievements: None,
    }
}

#[cfg(windows)]
mod win {
    pub use crate::lfs::windows_helpers::{
        query_registry_value, list_registry_values, remove_registry_value, set_registry_value,
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, TYPE_DWORD, TYPE_STRING,
    };
    pub use winreg::enums::RegType;
    pub use winreg::types::ToRegValue;
}

/// Query the registry for EOS overlay/Vulkan layer entries.
///
/// On Windows reads HKCU/HKLM directly. On other platforms requires a WINE prefix
/// (prefix) and parses prefix/user.reg. Returns a map with keys
/// overlay_path, vulkan_hkcu and vulkan_hklm.
pub fn query_registry_entries(prefix: Option<&str>) -> HashMap<String, Vec<String>> {
    let mut result: HashMap<String, Vec<String>> = HashMap::new();
    result.insert("overlay_path".to_string(), Vec::new());
    result.insert("vulkan_hkcu".to_string(), Vec::new());
    result.insert("vulkan_hklm".to_string(), Vec::new());

    #[cfg(windows)]
    {
        // Overlay location for the EOS SDK to load
        if let Some(overlay_path) =
            win::query_registry_value::<String>(win::HKEY_CURRENT_USER, EOS_OVERLAY_KEY, EOS_OVERLAY_VALUE)
        {
            result.get_mut("overlay_path").unwrap().push(overlay_path);
        }

        // Vulkan layers: HKCU
        result.insert(
            "vulkan_hkcu".to_string(),
            list_filtered(win::HKEY_CURRENT_USER, VULKAN_OVERLAY_KEY, false),
        );

        // Vulkan layers: HKLM 64-bit + 32-bit
        let mut vulkan_hklm = list_filtered(win::HKEY_LOCAL_MACHINE, VULKAN_OVERLAY_KEY, false);
        vulkan_hklm.extend(list_filtered(win::HKEY_LOCAL_MACHINE, VULKAN_OVERLAY_KEY, true));
        result.insert("vulkan_hklm".to_string(), vulkan_hklm);
    }

    #[cfg(not(windows))]
    {
        let prefix = match prefix {
            Some(p) => p.to_string(),
            None => {
                error!("No prefix specified on non-Windows platform");
                return result;
            }
        };
        let use_reg_file = PathBuf::from(&prefix).join("user.reg");
        if !use_reg_file.exists() {
            error!("No user.reg file, invalid path");
            return result;
        }

        use crate::lfs::wine_helpers::read_registry;
        let reg = read_registry(&prefix);
        let section = "software\\\\epic games\\\\eos";
        let overlay_path = if let Some(map) = reg.get_map_ref().get(section) {
            map.get(EOS_OVERLAY_VALUE)
                .and_then(|v| v.as_deref())
                .map(|s| {
                    let mut p = s.trim_matches('"').trim().to_string();
                    if p.starts_with("C:") {
                        PathBuf::from(&prefix)
                            .join("drive_c")
                            .join(&p[3..])
                            .to_string_lossy()
                            .to_string()
                    } else if p.starts_with("Z:") {
                        p[2..].to_string()
                    } else {
                        p
                    }
                })
        } else {
            None
        };
        if let Some(p) = overlay_path {
            result.get_mut("overlay_path").unwrap().push(p);
        }
    }

    result
}

#[cfg(windows)]
fn list_filtered(
    hive: HKEY,
    key: &str,
    use_32bit_view: bool,
) -> Vec<String> {
    win::list_registry_values(hive, key, use_32bit_view)
        .into_iter()
        .filter(|(name, _)| name.contains("EOS"))
        .map(|(name, _)| name)
        .collect()
}

/// Add EOS registry entries for an overlay path.
///
/// On Windows writes HKCU (overlay path + Vulkan layers). On non-Windows platforms
/// requires a WINE prefix and patches prefix/user.reg.
pub fn add_registry_entries(overlay_path: &str, prefix: Option<&str>) {
    #[cfg(windows)]
    {
        debug!("Setting HKCU EOS Overlay Path: {overlay_path}");
        win::set_registry_value(
            win::HKEY_CURRENT_USER,
            EOS_OVERLAY_KEY,
            EOS_OVERLAY_VALUE,
            &overlay_path.replace('\\', "/"),
            win::TYPE_STRING,
            false,
        );

        let vk_path = |suffix: &str| -> String {
            format!("{}\\{}", overlay_path.replace('/', "\\"), suffix)
        };
        let vk_32 = vk_path("EOSOverlayVkLayer-Win32.json");
        let vk_64 = vk_path("EOSOverlayVkLayer-Win64.json");
        debug!("Setting HKCU 32-bit Vulkan Layer: {vk_32}");
        win::set_registry_value(
            win::HKEY_CURRENT_USER,
            VULKAN_OVERLAY_KEY,
            &vk_32,
            &0u32,
            win::TYPE_DWORD,
            false,
        );
        debug!("Setting HKCU 64-bit Vulkan Layer: {vk_64}");
        win::set_registry_value(
            win::HKEY_CURRENT_USER,
            VULKAN_OVERLAY_KEY,
            &vk_64,
            &0u32,
            win::TYPE_DWORD,
            false,
        );
    }

    #[cfg(not(windows))]
    {
        let prefix = match prefix {
            Some(p) => p,
            None => {
                error!("No prefix specified on non-Windows platform");
                return;
            }
        };
        let use_reg_file = PathBuf::from(prefix).join("user.reg");
        if !use_reg_file.exists() {
            error!("No user.reg file, invalid path");
            return;
        }

        let overlay_path = overlay_path.replace('\\', "/");
        let overlay_path = if overlay_path.starts_with('/') {
            format!("Z:{overlay_path}")
        } else {
            overlay_path
        };
        let overlay_line = format!("\"{EOS_OVERLAY_VALUE}\"=\"{overlay_path}\"\n");

        let input = std::fs::read_to_string(&use_reg_file).unwrap_or_default();
        let mut reg_lines: Vec<String> = input.lines().map(|l| l.to_string()).collect();

        let mut section_idx: Option<usize> = None;
        let mut replaced = false;
        for (idx, line) in reg_lines.iter_mut().enumerate() {
            if line.contains(EOS_OVERLAY_VALUE) {
                *line = overlay_line.clone();
                replaced = true;
                break;
            } else if line.contains(WINE_EOS_OVERLAY_KEY) {
                section_idx = Some(idx);
            }
        }
        if !replaced {
            match section_idx {
                Some(idx) => reg_lines.insert(idx + 1, overlay_line),
                None => {
                    reg_lines.push(format!("[{WINE_EOS_OVERLAY_KEY}]\n"));
                    reg_lines.push(overlay_line);
                }
            }
        }

        let out = reg_lines.join("\n");
        if let Err(e) = std::fs::write(&use_reg_file, out) {
            error!("Failed writing wine registry {use_reg_file:?}: {e}");
        }
    }
}

/// Remove EOS registry entries.
///
/// On Windows removes HKCU/HKLM overlay path and Vulkan layer values. On non-Windows
/// platforms filters EOSOverlayValue lines out of prefix/user.reg.
pub fn remove_registry_entries(prefix: Option<&str>) {
    let entries = query_registry_entries(prefix);

    #[cfg(windows)]
    {
        if let Some(path) = entries.get("overlay_path").and_then(|v| v.first()) {
            if !path.is_empty() {
                debug!("Removing HKCU EOS OverlayPath");
                win::remove_registry_value(
                    win::HKEY_CURRENT_USER,
                    EOS_OVERLAY_KEY,
                    EOS_OVERLAY_VALUE,
                    false,
                );
            }
        }
        for value in entries.get("vulkan_hkcu").cloned().unwrap_or_default() {
            debug!("Removing HKCU Vulkan Layer: {value}");
            win::remove_registry_value(
                win::HKEY_CURRENT_USER,
                VULKAN_OVERLAY_KEY,
                &value,
                false,
            );
        }
        for value in entries.get("vulkan_hklm").cloned().unwrap_or_default() {
            debug!("Removing HKLM Vulkan Layer: {value}");
            win::remove_registry_value(
                win::HKEY_LOCAL_MACHINE,
                VULKAN_OVERLAY_KEY,
                &value,
                false,
            );
            win::remove_registry_value(
                win::HKEY_LOCAL_MACHINE,
                VULKAN_OVERLAY_KEY,
                &value,
                true,
            );
        }
    }

    #[cfg(not(windows))]
    {
        let prefix = match prefix {
            Some(p) => p,
            None => {
                error!("No prefix specified on non-Windows platform");
                return;
            }
        };
        let use_reg_file = PathBuf::from(prefix).join("user.reg");
        if !use_reg_file.exists() {
            error!("No user.reg file, invalid path");
            return;
        }

        if entries.get("overlay_path").and_then(|v| v.first()).map_or(false, |p| !p.is_empty()) {
            let input = std::fs::read_to_string(&use_reg_file).unwrap_or_default();
            let filtered: Vec<String> = input
                .lines()
                .filter(|line| !line.contains(EOS_OVERLAY_VALUE))
                .map(|l| l.to_string())
                .collect();
            if let Err(e) = std::fs::write(&use_reg_file, filtered.join("\n")) {
                error!("Failed writing wine registry {use_reg_file:?}: {e}");
            }
        }
    }
}

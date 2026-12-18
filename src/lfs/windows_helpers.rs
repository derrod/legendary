//! Windows registry helpers for the LFS layer.
//!
//! Port of `legendary/lfs/windows_helpers.py`.
//!
//! This module is `#[cfg(windows)]`-gated (declared in `src/lfs/mod.rs`).
//!
//! Deviations from the Python original:
//! - Missing keys/values yield `None` (query) or an empty vec (list) with a `debug!` log,
//!   instead of propagating Python `FileNotFoundError`/`OSError`.
//! - `set_registry_value` is generic over `winreg::types::ToRegValue`; the registry value type
//!   is taken from the explicit `reg_type` argument while the value bytes come from `data`.
//! - `double_clicked` uses an inline `extern "system"` FFI declaration for `GetConsoleProcessList`
//!   from `kernel32` (the former `ctypes` usage). No extra crate is needed because `kernel32` is
//!   linked by default on Windows targets.

use log::debug;
use winreg::enums::{KEY_ALL_ACCESS, KEY_READ, KEY_WOW64_32KEY, RegType};
use winreg::{HKEY, RegKey, RegValue};
use winreg::types::{FromRegValue, ToRegValue};

pub use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
pub const TYPE_STRING: RegType = winreg::enums::REG_SZ;
pub const TYPE_DWORD: RegType = winreg::enums::REG_DWORD;

/// Query a single registry value, returning `None` if the key or value is missing.
pub fn query_registry_value<T: FromRegValue>(hive: HKEY, key: &str, value: &str) -> Option<T> {
    let key = match RegKey::predef(hive).open_subkey(key) {
        Ok(k) => k,
        Err(_) => {
            debug!("Registry key {key:?} not found");
            return None;
        }
    };
    match key.get_value::<T, _>(value) {
        Ok(v) => Some(v),
        Err(_) => {
            debug!("Registry value {key:?}:{value:?} not found");
            None
        }
    }
}

/// Enumerate all values of a registry key, returning an empty vec if the key is missing.
pub fn list_registry_values(
    hive: HKEY,
    key: &str,
    use_32bit_view: bool,
) -> Vec<(String, RegValue)> {
    let access = if use_32bit_view {
        KEY_READ | KEY_WOW64_32KEY
    } else {
        KEY_READ
    };
    let key = match RegKey::predef(hive).open_subkey_with_flags(key, access) {
        Ok(k) => k,
        Err(_) => {
            debug!("Registry key {key:?} not found");
            return Vec::new();
        }
    };
    key.enum_values().filter_map(Result::ok).collect()
}

/// Remove a single registry value. Errors are logged at `debug!` level.
pub fn remove_registry_value(hive: HKEY, key: &str, value: &str, use_32bit_view: bool) {
    let access = if use_32bit_view {
        KEY_ALL_ACCESS | KEY_WOW64_32KEY
    } else {
        KEY_ALL_ACCESS
    };
    match RegKey::predef(hive).open_subkey_with_flags(key, access) {
        Ok(k) => {
            if let Err(e) = k.delete_value(value) {
                debug!("Deleting {key:?}:{value:?} failed with {e:?}");
            }
        }
        Err(_) => {
            debug!("Registry key {key:?} not found");
        }
    }
}

/// Set a registry value, creating the key if needed.
///
/// `reg_type` selects the stored registry value type while the value bytes are derived from
/// `data` via `ToRegValue`. This mirrors the Python `SetValueEx(..., reg_type, data)` call.
pub fn set_registry_value<T: ToRegValue + std::fmt::Debug>(
    hive: HKEY,
    key: &str,
    value: &str,
    data: &T,
    reg_type: RegType,
    use_32bit_view: bool,
) {
    let access = if use_32bit_view {
        KEY_ALL_ACCESS | KEY_WOW64_32KEY
    } else {
        KEY_ALL_ACCESS
    };
    let (k, _) = match RegKey::predef(hive).create_subkey_with_flags(key, access) {
        Ok(k) => k,
        Err(e) => {
            debug!("Failed creating/opening registry key {key:?} with {e:?}");
            return;
        }
    };
    let reg = RegValue {
        bytes: data.to_reg_value().bytes,
        vtype: reg_type,
    };
    if let Err(e) = k.set_raw_value(value, &reg) {
        debug!("Setting {key:?}:{value:?} to {data:?} failed with {e:?}");
    }
}

/// Returns `true` when the process was launched from a console with fewer than 3 console
/// processes (i.e. it was likely double-clicked rather than launched from an existing console).
pub fn double_clicked() -> bool {
    unsafe {
        let mut process_array: [u32; 1] = [0];
        let num_processes = GetConsoleProcessList(process_array.as_mut_ptr(), 1);
        num_processes < 3
    }
}

unsafe extern "system" {
    fn GetConsoleProcessList(lpdw_process_list: *mut u32, n_max: u32) -> u32;
}

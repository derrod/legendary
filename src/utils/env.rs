//! Platform checks ported from `legendary/utils/env.py`.
//!
//! `std::env::consts::OS` supplies `"windows"`, `"linux"`, `"macos"`, etc.,
//! which map to Python's `os.name == 'nt'` / `sys.platform == 'darwin'`.
//! The PyInstaller condition (`sys.frozen` + `_MEIPASS`) has no Rust equivalent
//! because Rust binaries are not bundled by PyInstaller; `is_pyinstaller` is
// therefore a documented stub that always returns `false`.
use std::env::consts::OS;

/// `getattr(sys, 'frozen', False) and hasattr(sys, '_MEIPASS')`.
///
/// No Rust equivalent — Rust binaries are not PyInstaller bundles. Kept as a
/// stub so call sites and the function name are preserved.
pub fn is_pyinstaller() -> bool {
    false
}

/// `is_pyinstaller() or os.name == 'nt'`.
pub fn is_windows_or_pyi() -> bool {
    is_pyinstaller() || OS == "windows"
}

/// `is_pyinstaller() or os.name == 'nt' or sys.platform == 'darwin'`.
pub fn is_windows_mac_or_pyi() -> bool {
    is_pyinstaller() || OS == "windows" || OS == "macos"
}

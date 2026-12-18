//! Build script: embed the Windows application icon into the release binary.
//!
//! The Python build (PyInstaller) passed assets/windows_icon.ico via --icon;
//! the Rust equivalent is a Windows resource embedded here. Non-Windows hosts
//! and targets skip this (the icon is a Windows-shell-only feature).

fn main() {
    #[cfg(windows)]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/windows_icon.ico");
        if let Err(e) = res.compile() {
            // Never fail the build over the icon; warn loudly instead.
            println!("cargo:warning=icon embedding failed: {e}");
        }
    }
}

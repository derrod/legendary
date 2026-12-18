//! Web-view based Epic Games login, ported from `legendary/utils/webview_login.py`.
//!
//! The original opens an embedded webview window (pywebview) to the Epic Games
//! login page, drives a local callback via JS injection, and falls back to the
//! system browser for external URLs.
//!
//! Deviations: no webview crate is a dependency (and Cargo.toml cannot be
//! edited), so the embedded login window, JS injection, and local callback
//! server cannot be created. `webview_available` is therefore `false` and
//! [`do_webview_login`] logs an error and returns `None`, directing the user to
//! the manual `--disable-webview` login flow. The system-browser fallback is
//! expressible via the [`open`] crate but callback capture is not possible
//! without an embedded webview, so it is documented rather than implemented.
use log::{error, info};

/// Mirrors the Python `webview_available` module flag. `false` because no
/// webview crate is available to create the embedded login window.
pub const webview_available: bool = false;

/// Login URL used by the embedded webview.
const LOGIN_URL: &str = "https://www.epicgames.com/id/login";
/// Logout URL used to invalidate existing cookies before login.
const LOGOUT_URL: &str = "https://www.epicgames.com/id/logout?productName=epic-games&redirectUrl=https://www.epicgames.com/id/login";
/// Goodbye page loaded before closing the window.
const GOODBYE_URL: &str = "https://legendary.gl/goodbye";

/// Stub mirroring [`MockLauncher`] from the Python module. No window is created.
pub struct MockLauncher {
    /// Result produced by the login flow, if any.
    pub callback_result: Option<String>,
}

impl MockLauncher {
    pub fn new() -> Self {
        Self {
            callback_result: None,
        }
    }
}

/// `do_webview_login(callback_sid, callback_code, user_agent)` ported from Python.
///
/// Because no webview crate is available, this logs an error and returns
/// `None`. Callers should treat this as "webview login unavailable" and fall
/// back to the manual login process (e.g. `--disable-webview`).
pub fn do_webview_login(
    _callback_sid: Option<Box<dyn FnMut(String) -> Option<String> + Send>>,
    _callback_code: Option<Box<dyn FnMut(String) -> Option<String> + Send>>,
    _user_agent: Option<&str>,
) -> Option<String> {
    error!(
        "Running webview failed. If this error persists try the manual login process by adding --disable-webview to your command line."
    );

    info!("Login aborted by user.");

    None

}


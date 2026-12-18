//! Rust port of legendary/core.py — `LegendaryCore`, the integration hub.
//!
//! Install/update/launch/verify/cloud-saves/auth flows over the api, downloader,
//! lfs, and models layers. Ported section-by-section from core.py (2317 lines);
//! each section appends an `impl LegendaryCore { .. }` block below the struct.
//!
//! Deviations are documented per-method or in the module doc as encountered.

use crate::api::egs::{EPCAPI, Error as EgsError};
use crate::api::lgd::LGDAPI;
use crate::lfs::egl::EPCLFS;
use crate::lfs::lgndry::LGDLFS;
use crate::lfs::utils::LockedJSONData;
use crate::models::config::LGDConf;
use crate::utils::egl_crypt::decrypt_epic_data;
use crate::utils::env::is_windows_mac_or_pyi;
use crate::utils::game_workarounds::update_workarounds;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose, Engine as _};
use log::{debug, error, info, warn};
use reqwest::blocking::Client;
use reqwest::cookie::CookieStore;
use reqwest::header::HeaderValue;
use reqwest::StatusCode;
use serde_json::Value;

/// The core orchestrator, port of Python `LegendaryCore`.
///
/// Field contract (from Python `__init__`, core.py:85-122): service handles
/// plus locale and state flags. Section-1 port owns `new()` and may refine
/// field types (report changes to the lead).
pub struct LegendaryCore {
    /// Epic Games Launcher API client (EPCAPI).
    pub egs: EPCAPI,
    /// Legendary Games Downloader LFS (local state store).
    pub lgd: LGDLFS,
    /// Epic Games Launcher local state (EPCLFS).
    pub egl: EPCLFS,
    /// LGNDry API client.
    pub lgdapi: LGDAPI,
    /// EGL version string used in API user agents; Python _egl_version is an
    /// instance attribute (class default EGL_VERSION) that apply_lgd_config
    /// can override.
    pub egl_version: String,
    /// System local timezone (Python self.local_timezone, a tzinfo object).
    /// chrono::Local is the unit type representing the system timezone.
    pub local_timezone: chrono::Local,
    /// Two-letter language code (locale, default "en").
    pub language_code: String,
    /// Two-letter country code (locale, default "US").
    pub country_code: String,
    /// Whether an LGD update is available.
    pub update_available: bool,
    /// Force-show the update notice.
    pub force_show_update: bool,
    /// Webview kill switch (disables webview flows).
    pub webview_killswitch: bool,
    /// Whether an overlay update is available.
    pub overlay_update_available: bool,
    /// Whether the user is logged in.
    pub logged_in: bool,
}

/// Port of the Python getdefaultlocale fallback (core.py:105-106), which asks
/// for the environment variables LANG, LANGUAGE, LC_ALL, LC_CTYPE in that order.
///
/// Deviations: Rust std has no locale database, so this reads the environment
/// variables in the given order and returns the first non-empty value with the
/// encoding suffix (after a dot) and any LANGUAGE-style colon-list suffix (after
/// a colon) stripped. Returns None when no variable is set, matching Python
/// getting (None, None) whose [0] element is falsy.
fn detect_default_locale() -> Option<String> {
    for var in ["LANG", "LANGUAGE", "LC_ALL", "LC_CTYPE"] {
        if let Ok(value) = std::env::var(var) {
            if value.is_empty() {
                continue;
            }
            let base = value.split('.').next().unwrap_or_default();
            let base = base.split(':').next().unwrap_or_default();
            if !base.is_empty() {
                return Some(base.to_string());
            }
        }
    }
    None
}

impl LegendaryCore {
    /// EGL version string; port of the Python class attribute _egl_version
    /// (core.py:83).
    pub const EGL_VERSION: &'static str = "11.0.1-14907503+++Portal+Release-Live";

    /// Port of Python LegendaryCore.__init__ (core.py:85-122).
    ///
    /// Python signature: __init__(self, override_config=None, timeout=10.0).
    ///
    /// Deviations:
    /// - Python constructs EPCAPI first and assigns the parsed locale to its
    ///   attributes afterwards (core.py:110-112); the Rust EPCAPI locale fields
    ///   are private, so the locale is detected first and handed to EPCAPI::new
    ///   instead. No side effects occur in between, so the end state is
    ///   equivalent.
    /// - self.log (logging.getLogger) is replaced by the log crate macros.
    /// - self.local_timezone (a tzinfo object) is stored as chrono::Local.
    /// - The non-Windows programdata block uses a runtime cfg!(not(windows))
    ///   check mirroring the Python os.name != nt gate, matching the crate
    ///   style already used in EPCLFS::new.
    pub fn new(override_config: Option<&str>, timeout: Option<f64>) -> Result<Self> {
        let mut lgd = LGDLFS::new(override_config)?;

        // core.py:103-110: locale parsing with the getdefaultlocale fallback.
        let mut language_code = "en".to_string();
        let mut country_code = "US".to_string();
        let locale = lgd
            .config
            .get("Legendary", "locale")
            .or_else(detect_default_locale)
            // Python walrus truthiness: an empty configured locale is skipped.
            .filter(|value| !value.is_empty());
        if let Some(locale) = locale {
            // Python: locale.split("-" if "-" in locale else "_"); unpacking a
            // non-two-element result raises ValueError, caught by the match arm.
            let parts: Vec<&str> = if locale.contains('-') {
                locale.split('-').collect()
            } else {
                locale.split('_').collect()
            };
            match parts.as_slice() {
                [language, country] => {
                    language_code = (*language).to_string();
                    country_code = (*country).to_string();
                    debug!("Set locale to {}-{}", language_code, country_code);
                    // core.py:111 also assigns the parsed codes to the EPCAPI
                    // instance; handled by passing them to EPCAPI::new above.
                }
                // core.py:112-113: except Exception warns and falls back to
                // en-US. Rust split cannot fail, so the unpack arity mismatch
                // that raises ValueError in Python is the only failure mode;
                // emulate the Python exception message.
                _ => {
                    let detail = if parts.len() < 2 {
                        format!("not enough values to unpack (expected 2, got {})", parts.len())
                    } else {
                        "too many values to unpack (expected 2)".to_string()
                    };
                    warn!(
                        "Getting locale failed: ValueError('{}'), falling back to using en-US.",
                        detail
                    );
                }
            }
        } else if cfg!(not(target_os = "macos")) {
            // core.py:114-115: macOS doesn't have a default locale we can query.
            warn!("Could not determine locale, falling back to en-US");
        }

        let egs = EPCAPI::new(Some(&language_code), Some(&country_code), timeout)?;
        let mut egl = EPCLFS::new();
        let lgdapi = LGDAPI::new()?;

        // core.py:92-100: on non-Windows load the programdata path from config.
        if cfg!(not(windows)) {
            egl.programdata_path = lgd
                .config
                .get("Legendary", "egl_programdata")
                .map(PathBuf::from);
            if let Some(path) = egl.programdata_path.clone() {
                if !path.exists() {
                    error!("Config EGL path ({:?}) is invalid! Disabling sync...", path);
                    egl.programdata_path = None;
                    lgd.config.remove_option("Legendary", "egl_programdata");
                    lgd.config.remove_option("Legendary", "egl_sync");
                    lgd.save_config()?;
                }
            }
        }

        // core.py:102: local timezone; chrono::Local is the unit type for the
        // system timezone, equivalent at the tzinfo use sites in this port.
        let local_timezone = chrono::Local;

        // core.py:117-121: state flags start off.
        Ok(Self {
            egs,
            lgd,
            egl,
            lgdapi,
            egl_version: Self::EGL_VERSION.to_string(),
            local_timezone,
            language_code,
            country_code,
            update_available: false,
            force_show_update: false,
            webview_killswitch: false,
            overlay_update_available: false,
            logged_in: false,
        })
    }

    /// Port of Python auth_sid (core.py:123-155): handles getting an exchange
    /// code from a session id.
    ///
    /// Deviations:
    /// - Python uses requests.Session; the crate convention is reqwest::blocking,
    ///   so a blocking client with a cookie jar provider is used instead. The
    ///   EPIC_COUNTRY cookie is injected into the jar (Python assigns it to
    ///   s.cookies), bound to the epicgames.com origin used by all requests.
    /// - Python reads the XSRF token from the cookie jar by name; the Rust port
    ///   reads the jar's Cookie header value for the origin and picks the
    ///   XSRF-TOKEN pair (equivalent data).
    /// - Python r.json() errors and a missing code key propagate; mirrored via
    ///   anyhow errors. Non-200 responses log the body and return an empty
    ///   string, as Python does.
    pub fn auth_sid(&self, sid: &str) -> Result<String> {
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let origin = url::Url::parse("https://www.epicgames.com")
            .map_err(|e| anyhow!("invalid epicgames.com URL: {e}"))?;
        jar.add_cookie_str(
            &format!("EPIC_COUNTRY={}; Path=/", self.country_code.to_uppercase()),
            &origin,
        );

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "X-Epic-Event-Action",
            HeaderValue::from_static("login"),
        );
        headers.insert(
            "X-Epic-Event-Category",
            HeaderValue::from_static("login"),
        );
        headers.insert("X-Epic-Strategy-Flags", HeaderValue::from_static(""));
        headers.insert(
            "X-Requested-With",
            HeaderValue::from_static("XMLHttpRequest"),
        );

        let client = Client::builder()
            .cookie_provider(Arc::clone(&jar))
            .default_headers(headers)
            .user_agent(format!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) EpicGamesLauncher/{} UnrealEngine/4.23.0-14907503+++Portal+Release-Live Chrome/84.0.4147.38 Safari/537.36",
                self.egl_version
            ))
            .build()
            .map_err(|e| anyhow!("failed to build HTTP client: {e}"))?;

        // get first set of cookies (EPIC_BEARER_TOKEN etc.) (core.py:143-144)
        let _ = client
            .get("https://www.epicgames.com/id/api/set-sid")
            .query(&[("sid", sid)])
            .send()?;
        // get XSRF-TOKEN and EPIC_SESSION_AP cookie (core.py:145-146)
        let _ = client
            .get("https://www.epicgames.com/id/api/csrf")
            .send()?;

        // finally, get the exchange code (core.py:147-149); Python reads the
        // token from the session cookie jar and lets a missing cookie raise.
        let xsrf = jar
            .cookies(&origin)
            .and_then(|value| value.to_str().ok().map(|text| text.to_owned()))
            .and_then(|header| {
                header.split(';').find_map(|pair| {
                    let mut kv = pair.splitn(2, '=');
                    match (kv.next(), kv.next()) {
                        (Some(name), Some(value)) if name.trim() == "XSRF-TOKEN" => {
                            Some(value.trim().to_string())
                        }
                        _ => None,
                    }
                })
            })
            .ok_or_else(|| anyhow!("XSRF-TOKEN cookie not set"))?;

        let resp = client
            .post("https://www.epicgames.com/id/api/exchange/generate")
            .header("X-XSRF-TOKEN", xsrf)
            .send()?;
        let status = resp.status();
        let body: Value = resp.json()?;
        if status == StatusCode::OK {
            body.get("code")
                .and_then(Value::as_str)
                .map(|code| code.to_owned())
                .ok_or_else(|| anyhow!("exchange code response has no code"))
        } else {
            // core.py:154-155: log the response and return an empty string
            error!("Getting exchange code failed: {:?}", body);
            Ok(String::new())
        }
    }

    /// Port of Python auth_code (core.py:157-167): handles authentication via
    /// authorization code (either retrieved manually or automatically).
    ///
    /// Python catches all exceptions, logs, and returns False; mirrored with an
    /// inner closure whose anyhow error is logged. The userdata lock is held
    /// across the start_session call, as in Python.
    pub fn auth_code(&mut self, code: &str) -> bool {
        let result: anyhow::Result<()> = (|| {
            let mut lock = self.lgd.userdata_lock()?;
            let data = self.egs.start_session(None, None, Some(code), false)?;
            lock.set_data(data);
            Ok(())
        })();
        match result {
            Ok(()) => true,
            Err(e) => {
                error!("Logging in failed with {:?}, please try again.", e);
                false
            }
        }
    }

    /// Port of Python auth_ex_token (core.py:169-179): handles authentication
    /// via exchange token (either retrieved manually or automatically).
    ///
    /// Same structure and error handling as auth_code.
    pub fn auth_ex_token(&mut self, code: &str) -> bool {
        let result: anyhow::Result<()> = (|| {
            let mut lock = self.lgd.userdata_lock()?;
            let data = self.egs.start_session(None, Some(code), None, false)?;
            lock.set_data(data);
            Ok(())
        })();
        match result {
            Ok(()) => true,
            Err(e) => {
                error!("Logging in failed with {:?}, please try again.", e);
                false
            }
        }
    }

    /// Port of Python auth_import (core.py:181-209): import refresh token from
    /// EGL installation and use it for logging in.
    ///
    /// Deviations:
    /// - Python b64decode ignores non-alphabet characters by default; the base64
    ///   crate STANDARD decoder is strict, so malformed RememberMe data errors
    ///   instead of being decoded leniently.
    /// - Python raw_data[0] on empty data raises IndexError; the Rust port runs
    ///   the decryption path, which fails with the Python ValueError message.
    /// - Python raises ValueError for the two fatal cases; mirrored as anyhow
    ///   errors (Python callers see exceptions either way).
    pub fn auth_import(&mut self) -> Result<bool> {
        self.egl.read_config()?;
        let remember_me_data = self
            .egl
            .config
            .get("RememberMe", "Data")
            .ok_or_else(|| anyhow!("No RememberMe Data in EGL config"))?;
        let raw_data = general_purpose::STANDARD
            .decode(remember_me_data.as_str())
            .map_err(|e| anyhow!("invalid base64 in RememberMe Data: {e}"))?;

        // data is encrypted (core.py:186-196)
        let re_data: Value = if raw_data.first() != Some(&b'{') {
            let mut result: Option<Value> = None;
            for data_key in &self.egl.data_keys {
                let parsed = decrypt_epic_data(data_key, &raw_data)
                    .map_err(|e| anyhow!("{e}"))
                    .and_then(|text| {
                        serde_json::from_str::<Value>(&text).map_err(anyhow::Error::new)
                    })
                    .and_then(|value| {
                        value
                            .get(0)
                            .cloned()
                            .ok_or_else(|| anyhow!("decrypted data is not an array"))
                    });
                match parsed {
                    Ok(value) => {
                        result = Some(value);
                        break;
                    }
                    Err(e) => debug!("Decryption with key {} failed with {:?}", data_key, e),
                }
            }
            match result {
                Some(value) => value,
                None => {
                    return Err(anyhow!("Decryption of EPIC launcher user information failed."));
                }
            }
        } else {
            serde_json::from_slice::<Value>(&raw_data)
                .map_err(|e| anyhow!("EGL user data is not valid JSON: {e}"))?
                .get(0)
                .cloned()
                .ok_or_else(|| anyhow!("EGL user data is not an array"))?
        };

        let token_value = re_data
            .get("Token")
            .ok_or_else(|| anyhow!("No login session in config"))?;
        let token = token_value
            .as_str()
            .ok_or_else(|| anyhow!("Token field is not a string"))?;

        let result: anyhow::Result<()> = (|| {
            let mut lock = self.lgd.userdata_lock()?;
            let data = self.egs.start_session(Some(token), None, None, false)?;
            lock.set_data(data);
            Ok(())
        })();
        match result {
            Ok(()) => Ok(true),
            Err(e) => {
                error!("Logging in failed with {:?}, please try again.", e);
                Ok(false)
            }
        }
    }

    /// Port of Python _login (core.py:211-278): attempts logging in with
    /// existing credentials. Python raises ValueError if there are no saved
    /// credentials (mirrored as an anyhow error); InvalidCredentialsError and
    /// HTTP errors during the final start_session are logged and return false.
    ///
    /// Deviations:
    /// - Python datetime.utcnow() comparisons become chrono naive UTC values;
    ///   parse_expires_at mirrors fromisoformat(value[:-1]).
    /// - The 10-minute reuse window is compared in milliseconds (Python
    ///   compares float seconds); sub-millisecond boundary differences are
    ///   irrelevant for session expiry.
    /// - is_overlay_installed and check_for_overlay_updates are section-5
    ///   methods (core.py:2159, 2142); they are called here but defined in
    ///   another section, so check_for_overlay_updates is assumed to return a
    ///   Result (the crate convention for fallible methods).
    fn _login(&mut self, mut lock: LockedJSONData, force_refresh: bool) -> Result<bool> {
        // core.py:217-218: no saved credentials
        if lock.data().map_or(true, is_falsy_json) {
            return Err(anyhow!("No saved credentials"));
        }

        // core.py:219/246 access lock.data['expires_at']; a missing key raises
        // KeyError in Python, so extract once up front and propagate.
        let expires_at = lock
            .data()
            .and_then(|data| data.get("expires_at"))
            .ok_or_else(|| anyhow!("userdata has no expires_at"))?;

        // core.py:219-228: re-use an already-logged-in session when it is
        // still valid for at least 10 minutes.
        if self.logged_in {
            if let Some(expires_str) = expires_at.as_str().filter(|value| !value.is_empty()) {
                let dt_exp = parse_expires_at(expires_str)
                    .ok_or_else(|| anyhow!("invalid expires_at timestamp"))?;
                let dt_now = chrono::Utc::now().naive_utc();
                let td = dt_now.signed_duration_since(dt_exp);
                // if session still has at least 10 minutes left we can re-use it.
                if dt_exp > dt_now && td.num_milliseconds().abs() > 600_000 {
                    return Ok(true);
                } else {
                    self.logged_in = false;
                }
            }
        }

        // core.py:230-237: run update check
        if self.update_check_enabled() {
            if let Err(e) = self.check_for_updates(false) {
                warn!("Checking for Legendary updates failed: {:?}", e);
            }
        } else {
            self.apply_lgd_config(None)?;
        }

        // core.py:239-244: check for overlay updates
        if self.is_overlay_installed() {
            if let Err(e) = self.check_for_overlay_updates() {
                warn!("Checking for EOS Overlay updates failed: {:?}", e);
            }
        }

        // core.py:246-263: re-use an existing session when it is still valid
        if let Some(expires_str) = expires_at.as_str().filter(|value| !value.is_empty()) {
            if !force_refresh {
                let dt_exp = parse_expires_at(expires_str)
                    .ok_or_else(|| anyhow!("invalid expires_at timestamp"))?;
                let dt_now = chrono::Utc::now().naive_utc();
                let td = dt_now.signed_duration_since(dt_exp);
                // if session still has at least 10 minutes left we can re-use it.
                if dt_exp > dt_now && td.num_milliseconds().abs() > 600_000 {
                    info!("Trying to re-use existing login session...");
                    if let Some(data) = lock.data() {
                        match self.egs.resume_session(data) {
                            Ok(_) => {
                                self.logged_in = true;
                                return Ok(true);
                            }
                            Err(e) => {
                                if matches!(e, EgsError::InvalidCredentials(_)) {
                                    warn!("Resuming failed due to invalid credentials: {:?}", e);
                                } else {
                                    warn!("Resuming failed for unknown reason: {:?}", e);
                                }
                            }
                        }
                    }
                    // If verify fails just continue the normal authentication process
                    info!("Falling back to using refresh token...");
                }
            }
        }

        // core.py:265-278: normal authentication with the refresh token
        info!("Logging in...");
        let refresh_token = lock
            .data()
            .and_then(|data| data.get("refresh_token"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("userdata has no refresh_token"))?;
        let userdata = match self.egs.start_session(Some(refresh_token), None, None, false) {
            Ok(userdata) => userdata,
            Err(EgsError::InvalidCredentials(_)) => {
                error!("Stored credentials are no longer valid! Please login again.");
                lock.clear();
                return Ok(false);
            }
            // Python: except (HTTPError, ConnectionError)
            Err(EgsError::Reqwest(e)) => {
                error!("HTTP request for login failed: {:?}, please try again later.", e);
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        };
        lock.set_data(userdata);
        self.logged_in = true;
        Ok(true)
    }

    /// Port of Python login (core.py:280-282): acquires the userdata lock and
    /// delegates to _login. Lock-acquisition failures and _login errors
    /// (ValueError in Python) propagate.
    pub fn login(&mut self, force_refresh: bool) -> Result<bool> {
        let lock = self.lgd.userdata_lock()?;
        self._login(lock, force_refresh)
    }

    /// Port of Python update_check_enabled (core.py:284-285).
    ///
    /// Deviation: Python configparser getboolean raises ValueError on
    /// unparseable values; the crate convention (config_bool in lgndry.rs)
    /// treats them as false instead.
    pub fn update_check_enabled(&self) -> bool {
        !config_getbool(&self.lgd.config, "Legendary", "disable_update_check", false)
    }

    /// Port of Python update_notice_enabled (core.py:287-291).
    pub fn update_notice_enabled(&self) -> bool {
        if self.force_show_update {
            return true;
        }
        let fallback = !is_windows_mac_or_pyi();
        !config_getbool(&self.lgd.config, "Legendary", "disable_update_notice", fallback)
    }

    /// Port of Python check_for_updates (core.py:293-305).
    ///
    /// Deviations:
    /// - Python __version__ is crate::version::VERSION.
    /// - Python int() accepts signed and whitespace-padded components; this
    ///   port parses plain u32 components and surfaces failures as errors
    ///   (Python raises ValueError, which propagates from _login likewise).
    pub fn check_for_updates(&mut self, force: bool) -> Result<()> {
        let cached = self.lgd.get_cached_version();
        let cached_data = cached.get("data").cloned().unwrap_or(Value::Null);
        let last_update = cached.get("last_update").and_then(Value::as_i64).unwrap_or(0);
        // core.py:299: force, missing data, or a cache older than 24 hours
        let stale = chrono::Utc::now().timestamp() - last_update > 24 * 3600;
        let needs_refresh = force || is_falsy_json(&cached_data) || stale;

        let mut version_info = cached_data;
        if needs_refresh {
            version_info = self.lgdapi.get_version_information()?;
            self.lgd.set_cached_version(version_info.clone())?;
        }

        // core.py:303-304
        let web_version = version_info
            .get("release_info")
            .and_then(|release_info| release_info.get("version"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("version info has no release_info.version"))?;
        self.update_available =
            version_tuple(web_version)? > version_tuple(crate::version::VERSION)?;
        self.apply_lgd_config(Some(&version_info))
    }

    /// Port of Python apply_lgd_config (core.py:307-330): applies
    /// configuration options returned by the update API.
    ///
    /// Deviations:
    /// - Python truthiness for the optional JSON objects (walrus and if
    ///   patterns) is mirrored with is_falsy_json (null or empty containers).
    /// - core.py:325-328 inserts placeholder entries into the selective_dl
    ///   games table; the Rust module exposes only a private static table with
    ///   no insertion API, so the insertion is a documented no-op.
    pub fn apply_lgd_config(&mut self, version_info: Option<&Value>) -> Result<()> {
        // core.py:309-310: fall back to the cached update info
        let version_info: Value = match version_info {
            Some(value) if !is_falsy_json(value) => value.clone(),
            _ => self
                .lgd
                .get_cached_version()
                .get("data")
                .cloned()
                .unwrap_or(Value::Null),
        };
        // core.py:311-314: if cached data is invalid
        if is_falsy_json(&version_info) {
            debug!("No cached legendary config to apply.");
            return Ok(());
        }

        // core.py:316-321
        if let Some(egl_config) = version_info.get("egl_config") {
            self.egs.update_egs_params(egl_config);
            // core.py:318: override the instance EGL version when provided
            if let Some(version) = egl_config.get("version").and_then(Value::as_str) {
                self.egl_version = version.to_string();
            }
            if let Some(data_keys) = egl_config.get("data_keys").and_then(Value::as_array) {
                for data_key in data_keys {
                    if let Some(data_key) = data_key.as_str() {
                        if !self.egl.data_keys.iter().any(|key| key.as_str() == data_key) {
                            self.egl.data_keys.push(data_key.to_string());
                        }
                    }
                }
            }
        }

        // core.py:322-328
        if let Some(game_overrides) = version_info
            .get("game_overrides")
            .filter(|value| !is_falsy_json(value))
        {
            update_workarounds(game_overrides);
            if let Some(_sdl_config) = game_overrides
                .get("sdl_config")
                .filter(|value| !is_falsy_json(value))
            {
                // core.py:325-328: Python adds placeholder entries for games
                // that are fetched from the API but not hardcoded; the Rust
                // selective_dl table is private and immutable, so this step is
                // a no-op (documented deviation).
            }
        }

        // core.py:329-330
        if let Some(lgd_config) = version_info
            .get("legendary_config")
            .filter(|value| !is_falsy_json(value))
        {
            self.webview_killswitch = lgd_config
                .get("webview_killswitch")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        }

        Ok(())
    }
}

/// Python truthiness for JSON values (used for the walrus/if patterns in
/// apply_lgd_config and the not version_info checks in check_for_updates):
/// null, empty containers, empty strings, zero numbers, and false are falsy.
fn is_falsy_json(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(object) => object.is_empty(),
        Value::Array(array) => array.is_empty(),
        Value::String(text) => text.is_empty(),
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::Bool(flag) => !*flag,
    }
}

/// Port of the nested version_tuple helper in check_for_updates
/// (core.py:294-295): splits a dotted version string into integer components
/// for lexicographic comparison. Python int() accepts signs and surrounding
/// whitespace and raises ValueError on bad components; this port accepts
/// plain unsigned integers and surfaces parse failures as errors.
fn version_tuple(version: &str) -> Result<Vec<u32>> {
    version
        .split('.')
        .map(|component| {
            component
                .parse::<u32>()
                .map_err(|e| anyhow!("invalid version component in {}: {e}", version))
        })
        .collect()
}

/// Parse an Epic expires_at timestamp. Python uses
/// datetime.fromisoformat(value[:-1]) (stripping the trailing Z) compared
/// against datetime.utcnow(); this returns a naive UTC datetime for the same
/// comparison against chrono::Utc::now().naive_utc(). RFC 3339 values (with
/// Z or an offset) are tried first, then naive ISO forms with and without
/// fractional seconds. Python ValueError on bad input becomes None here.
fn parse_expires_at(value: &str) -> Option<chrono::NaiveDateTime> {
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(value) {
        return Some(parsed.naive_utc());
    }
    // Python strips the trailing character before parsing.
    let stripped = value.get(..value.len().saturating_sub(1)).unwrap_or(value);
    for pattern in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
    ] {
        if let Ok(parsed) = chrono::NaiveDateTime::parse_from_str(stripped, pattern) {
            return Some(parsed);
        }
    }
    None
}

/// Mirror configparser getboolean with an explicit fallback, following the
/// same convention as the private config_bool helper in lgndry.rs (LGDConf
/// has no getboolean): true/1/yes/on (case-insensitive) are true, everything
/// else is false, and missing options fall back to the given default.
/// Deviation from Python: configparser raises ValueError on unparseable
/// values; the crate convention treats them as false.
fn config_getbool(config: &LGDConf, section: &str, option: &str, fallback: bool) -> bool {
    match config.get(section, option) {
        Some(value) => matches!(&*value.to_ascii_lowercase(), "true" | "1" | "yes" | "on"),
        None => fallback,
    }
}

// ===================================================================
// TEMPORARY STUBS — replaced by task-10 section 5 (core-s5)
// ===================================================================

impl LegendaryCore {
    /// TEMPORARY STUB for core.py:2159 `is_overlay_installed` (section 5).
    /// Real body: `self.lgd.get_overlay_install_info().is_some()`.
    fn is_overlay_installed(&self) -> bool {
        false
    }

    /// TEMPORARY STUB for core.py:2142 `check_for_overlay_updates` (section 5).
    /// Python returns None and may raise; callers wrap in try/except, ported
    /// as Result. Real body sets overlay_update_available + refreshes cache.
    fn check_for_overlay_updates(&mut self) -> Result<()> {
        Ok(())
    }
}

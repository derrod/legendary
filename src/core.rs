//! Rust port of legendary/core.py — `LegendaryCore`, the integration hub.
//!
//! Install/update/launch/verify/cloud-saves/auth flows over the api, downloader,
//! lfs, and models layers. Ported section-by-section from core.py (2317 lines);
//! each section appends an `impl LegendaryCore { .. }` block below the struct.
//!
//! Deviations are documented per-method or in the module doc as encountered.

use crate::api::egs::{EPCAPI, Error as EgsError};
use crate::api::lgd::LGDAPI;
use crate::lfs::crossover::{mac_find_crossover_apps, mac_get_bottle_path, mac_get_crossover_version, mac_is_valid_bottle};
use crate::lfs::egl::EPCLFS;
use crate::lfs::lgndry::LGDLFS;
use crate::lfs::utils::{LockedJSONData, delete_filelist};
use crate::lfs::wine_helpers::{case_insensitive_path_search, get_shell_folders, read_registry};
use crate::models::chunk::Chunk;
use crate::models::config::LGDConf;
use crate::models::game::{Achievements, Game, GameAsset, InstalledGame, LaunchParameters, SaveGameFile, SaveGameStatus, Sidecar};
use crate::models::manifest::Manifest;
use crate::utils::egl_crypt::decrypt_epic_data;
use crate::utils::env::is_windows_mac_or_pyi;
use crate::utils::game_workarounds::update_workarounds;
use crate::utils::savegame_helper::SaveGameHelper;
use crate::utils::selective_dl::get_sdl_appname;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose, Engine as _};
use log::{debug, error, info, warn};
use reqwest::blocking::Client;
use reqwest::cookie::CookieStore;
use reqwest::header::HeaderValue;
use reqwest::StatusCode;
use serde_json::{json, Map, Value};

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

    /// TEMPORARY STUB for core.py:1374 `is_installed` (section 5).
    /// Real body: `self._is_installed(app_name)`.
    fn is_installed(&self, _app_name: &str) -> bool {
        false
    }

    /// TEMPORARY STUB for core.py:2139 `egl_sync_enabled` (section 6).
    /// Real body reads the lgd config egl_sync flag.
    fn egl_sync_enabled(&self) -> bool {
        false
    }

    /// TEMPORARY STUB for core.py:2088 `egl_sync` (section 6).
    /// Python returns None; call sites ignore the result.
    fn egl_sync(&mut self, _app_name: Option<&str>) {}

    /// TEMPORARY STUB for core.py:1386 `load_manifest` (section 5 ports it).
    /// Python dispatches on a leading '{': JSONManifest.read_all vs
    /// Manifest.read_all. The JSON branch is deferred to S5: JSONManifest is
    /// not a Manifest subtype in Rust, so S5 must decide enum/conversion and
    /// adapt the S4 call sites if the return type differs.
    fn load_manifest(data: &[u8]) -> Result<Manifest> {
        if data.first() == Some(&b'{') {
            return Err(anyhow!("JSON save manifests pending section 5 (core.py:1386)"));
        }
        Manifest::read_all(data)
    }

    /// TEMPORARY STUB for core.py:1818 `get_default_install_dir` (section 5).
    /// Real body: config Legendary install_dir/mac_install_dir with
    /// expanduser fallbacks ('~/Applications' Mac, '~/Games' otherwise).
    fn get_default_install_dir(&self, _platform: &str) -> PathBuf {
        PathBuf::new()
    }
}

// ===================================================================
// Section 2 (task-10): core.py:331-735 — version/tip info, achievements,
// SDL data, aliases, assets, game lists, and installed-game queries.
// Appended below the section-1 content; the temporary section-5 stubs
// above remain untouched.
// ===================================================================

impl LegendaryCore {
    /// Port of Python get_egl_version (core.py:332-333). Python's class
    /// attribute _egl_version is the instance field egl_version (section 1).
    pub fn get_egl_version(&self) -> &str {
        &self.egl_version
    }

    /// Port of Python get_update_info (core.py:335-336).
    ///
    /// Deviation: Python's direct subscript on the cache raises KeyError when
    /// the data key is missing; mirrored as an anyhow error.
    pub fn get_update_info(&mut self) -> Result<Option<Value>> {
        let cached = self.lgd.get_cached_version();
        let data = cached
            .get("data")
            .ok_or_else(|| anyhow!("cached version data has no data key"))?;
        Ok(data.get("release_info").cloned())
    }

    /// Port of Python get_game_tip (core.py:338-343): the game wiki tip for
    /// the current platform from the cached update info.
    ///
    /// Deviation: Python looks up sys.platform (core.py:16); see the
    /// sys_platform helper for the std::env::consts::OS mapping.
    pub fn get_game_tip(&mut self, app_name: &str) -> Result<Option<Value>> {
        let cached = self.lgd.get_cached_version();
        let update_info = cached
            .get("data")
            .ok_or_else(|| anyhow!("cached version data has no data key"))?;
        // core.py:340-341: a falsy (null/empty) cache means no tip
        if is_falsy_json(update_info) {
            return Ok(None);
        }
        // core.py:343: chained .get calls with {} defaults; any missing link
        // yields None
        Ok(update_info
            .get("game_wiki")
            .and_then(|wiki| wiki.get(app_name))
            .and_then(|tips| tips.get(sys_platform()))
            .cloned())
    }

    /// Port of Python get_user_achievements (core.py:345-357): fetch and
    /// cache the player's achievement records for a namespace.
    ///
    /// Deviations:
    /// - The JSON null stored for a namespace without records is mapped to
    ///   None (Python returns the None object).
    /// - Python's chained dict subscripts raise KeyError on malformed
    ///   responses; mirrored as anyhow errors.
    /// - A non-object cache (AttributeError/TypeError in Python) is reset to
    ///   an empty object.
    /// - A cached namespace value that is falsy (including the null written
    ///   for record-less namespaces) always triggers a refetch, as in Python.
    pub fn get_user_achievements(&mut self, namespace: &str, update: bool) -> Result<Option<Value>> {
        // core.py:346-347: a falsy (None or empty) cache becomes an empty
        // object
        let mut achievements: Value = match self.lgd.achievements() {
            Some(value) if !is_falsy_json(value) => value.clone(),
            _ => Value::Object(Map::new()),
        };
        // core.py:349: refetch when the cache is falsy, lacks a truthy value
        // for the namespace, or update is set
        let needs_fetch = is_falsy_json(&achievements)
            || achievements.get(namespace).map_or(true, is_falsy_json)
            || update;
        if needs_fetch {
            let response = self.egs.get_game_achievements_user(namespace)?;
            // core.py:351: required chain of response keys
            let records = response
                .get("data")
                .and_then(|data| data.get("PlayerAchievement"))
                .and_then(|achievement| achievement.get("playerAchievementGameRecordsBySandbox"))
                .and_then(|sandbox| sandbox.get("records"))
                .ok_or_else(|| anyhow!("achievement response has no records"))?;
            // core.py:352-354: store the first record, or null
            let record = records
                .as_array()
                .and_then(|records| records.first())
                .cloned()
                .unwrap_or(Value::Null);
            if !achievements.is_object() {
                achievements = Value::Object(Map::new());
            }
            if let Some(object) = achievements.as_object_mut() {
                object.insert(namespace.to_string(), record);
            }
            // core.py:355: persist the updated cache
            self.lgd.set_achievements(achievements.clone())?;
        }
        // core.py:357: return the record (always present after the branch
        // above); JSON null becomes None
        let value = achievements
            .get(namespace)
            .cloned()
            .ok_or_else(|| anyhow!("no achievement record for namespace in cache"))?;
        Ok(if value.is_null() { None } else { Some(value) })
    }

    /// Port of Python get_achievements (core.py:359-432): merge game
    /// achievement definitions with the player's records and classify the
    /// result.
    ///
    /// Deviations:
    /// - Python's game.achievements is always present; the Rust model stores
    ///   Option<Achievements> and None is treated like an empty list (returns
    ///   None). Python game.namespace is a plain attribute; Game::namespace()
    ///   returns Option and None becomes an error.
    /// - unlock_date is a datetime in Python but cannot be stored in a JSON
    ///   Value; it is stored as an RFC 3339 UTC string (null when absent)
    ///   and the completed list is sorted by the re-parsed value. Python's
    ///   sort raises TypeError when null unlock dates are mixed with real
    ///   ones; the Rust sort places nulls last (Option ordering).
    /// - Required dict subscripts (KeyError in Python) are mirrored as
    ///   anyhow errors; float(progress) accepting numeric strings becomes a
    ///   JSON-number requirement.
    pub fn get_achievements(&mut self, game: &Game, update: bool) -> Result<Option<Value>> {
        // core.py:360-361: no achievement definitions
        let definitions = match game.achievements.as_ref() {
            Some(achievements) if !achievements.achievements.is_empty() => achievements,
            _ => return Ok(None),
        };

        let namespace = game
            .namespace()
            .ok_or_else(|| anyhow!("game has no namespace"))?;
        let user_achievements = self.get_user_achievements(&namespace, update)?;
        // core.py:365: if user_achievements — an empty object is falsy
        let user_achievements = user_achievements
            .as_ref()
            .filter(|value| !is_falsy_json(value));

        // core.py:364-369: index the player records by achievement name
        let mut user_unlocked: HashMap<String, Value> = HashMap::new();
        if let Some(user_achievements) = user_achievements {
            let records = user_achievements
                .get("playerAchievements")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("user achievements have no playerAchievements list"))?;
            for record in records {
                let achievement = json_key(record, "playerAchievement")?;
                let name = json_key(achievement, "achievementName")?
                    .as_str()
                    .ok_or_else(|| anyhow!("achievementName is not a string"))?;
                user_unlocked.insert(name.to_string(), achievement.clone());
            }
        }

        // core.py:371-380: the result skeleton
        let mut achievements = json!({
            "total_achievements": definitions.total_achievements,
            "total_product_xp": definitions.total_product_xp,
            "achievement_sets": Value::Array(definitions.achievement_sets.clone()),
            "platinum_rarity": definitions.platinum_rarity.clone(),
            "completed": [],
            "in_progress": [],
            "uninitiated": [],
            "hidden": [],
        });
        // core.py:381-385: player totals from the user records
        let (user_unlocked_count, user_xp, user_awards) = match user_achievements {
            Some(user_achievements) => (
                json_key(user_achievements, "totalUnlocked")?.clone(),
                json_key(user_achievements, "totalXP")?.clone(),
                json_key(user_achievements, "playerAwards")?.clone(),
            ),
            None => (json!(0), json!(0), json!([])),
        };
        if let Some(object) = achievements.as_object_mut() {
            object.insert("user_unlocked".to_string(), user_unlocked_count);
            object.insert("user_xp".to_string(), user_xp);
            object.insert("user_awards".to_string(), user_awards);
        }

        // core.py:387-425: classify each achievement definition
        let mut completed: Vec<Value> = Vec::new();
        let mut in_progress: Vec<Value> = Vec::new();
        let mut uninitiated: Vec<Value> = Vec::new();
        let mut hidden: Vec<Value> = Vec::new();
        for item in &definitions.achievements {
            let game_ach = json_key(item, "achievement")?;
            let name = json_key(game_ach, "name")?
                .as_str()
                .ok_or_else(|| anyhow!("achievement name is not a string"))?;
            let is_unlocked = user_unlocked.contains_key(name);

            // core.py:391-400: player progress for unlocked achievements
            let mut unlocked = Value::Bool(false);
            let mut progress = 0.0f64;
            let mut unlock_date: Option<Value> = None;
            if is_unlocked {
                let user_ach = &user_unlocked[name];
                unlocked = json_key(user_ach, "unlocked")?.clone();
                progress = json_key(user_ach, "progress")?
                    .as_f64()
                    .ok_or_else(|| anyhow!("achievement progress is not a number"))?;
                let unlock_raw = json_key(user_ach, "unlockDate")?
                    .as_str()
                    .ok_or_else(|| anyhow!("achievement unlockDate is not a string"))?;
                if unlock_raw != "N/A" {
                    // core.py:399-400: fromisoformat(value[:-1]) with UTC
                    // tzinfo; parse_expires_at strips the trailing character
                    let parsed = parse_expires_at(unlock_raw).ok_or_else(|| {
                        anyhow!("invalid achievement unlock date: {:?}", unlock_raw)
                    })?;
                    unlock_date = Some(Value::String(parsed.and_utc().to_rfc3339()));
                }
            }

            // core.py:402-416: the achievement data record
            let hidden_value = if is_unlocked {
                Value::Bool(false)
            } else {
                json_key(game_ach, "hidden")?.clone()
            };
            let is_base = json_key(game_ach, "isBase")?.clone();
            let xp = json_key(game_ach, "XP")?.clone();
            let display_name = json_key(
                game_ach,
                if is_unlocked { "unlockedDisplayName" } else { "lockedDisplayName" }
            )?
                .clone();
            let description = json_key(
                game_ach,
                if is_unlocked { "unlockedDescription" } else { "lockedDescription" }
            )?
                .clone();
            let icon_id = json_key(
                game_ach,
                if is_unlocked { "unlockedIconId" } else { "lockedIconId" }
            )?
                .clone();
            let icon_link = json_key(
                game_ach,
                if is_unlocked { "unlockedIconLink" } else { "lockedIconLink" }
            )?
                .clone();
            let tier = json_key(game_ach, "tier")?.clone();
            let rarity = json_key(game_ach, "rarity")?.clone();
            let data = json!({
                "name": name,
                "is_base": is_base,
                "hidden": hidden_value,
                "xp": xp,
                "unlocked": unlocked,
                "progress": progress,
                "unlock_date": unlock_date.unwrap_or(Value::Null),
                "display_name": display_name,
                "description": description,
                "icon_id": icon_id,
                "icon_link": icon_link,
                "tier": tier,
                "rarity": rarity,
            });

            // core.py:418-425: bucket the record
            let hidden_truthy = !is_falsy_json(&hidden_value);
            if !is_falsy_json(&unlocked) {
                completed.push(data);
            } else if progress > 0.0 && progress < 1.0 {
                in_progress.push(data);
            } else if !hidden_truthy && progress == 0.0 {
                uninitiated.push(data);
            } else if hidden_truthy {
                hidden.push(data);
            }
        }

        // core.py:427-430: sort the buckets. Python sorts by the keys held in
        // the data dicts; the JSON port re-extracts them (see the sort-key
        // helpers below). Sorting is stable, like Python's sorted.
        completed.sort_by(|a, b| unlock_sort_key(b).cmp(&unlock_sort_key(a)));
        in_progress.sort_by(|a, b| {
            progress_sort_key(b)
                .partial_cmp(&progress_sort_key(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        uninitiated.sort_by(|a, b| {
            xp_sort_key(a)
                .partial_cmp(&xp_sort_key(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hidden.sort_by(|a, b| {
            xp_sort_key(a)
                .partial_cmp(&xp_sort_key(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // core.py:432: return the merged, sorted result
        if let Some(object) = achievements.as_object_mut() {
            object.insert("completed".to_string(), Value::Array(completed));
            object.insert("in_progress".to_string(), Value::Array(in_progress));
            object.insert("uninitiated".to_string(), Value::Array(uninitiated));
            object.insert("hidden".to_string(), Value::Array(hidden));
        }
        Ok(Some(achievements))
    }

    /// Port of Python get_sdl_data (core.py:434-457): selective-download
    /// definitions for a game, preferring newer API data over the cache and
    /// the hardcoded table.
    ///
    /// Deviations:
    /// - Python gates on membership in the selective_dl games table (imported
    ///   at core.py:71). The Rust table is private in utils::selective_dl with
    ///   no public value accessor inside this crate, so the gate uses the
    ///   public get_sdl_appname: it returns the matching table key when
    ///   app_name starts with a key, and for the current table (keys Fortnite
    ///   and Ginger, no _Mac keys) equality with app_name holds exactly for
    ///   table keys. A future _Mac-suffixed key would make this gate stricter
    ///   than Python there, and a key that is a proper prefix of another key
    ///   would diverge as well.
    /// - The hardcoded fallback value (sdl_games[app_name]) IS reachable: lead
    ///   exposed `selective_dl::games()` as pub and the port does an exact-key
    ///   lookup mirroring Python's dict.get (parity restored).
    /// - Python's required dict subscripts (cached['version'], cached['data'],
    ///   version_info['data']) raise KeyError; mirrored as anyhow errors.
    pub fn get_sdl_data(&mut self, app_name: &str, platform: Option<&str>) -> Result<Option<Value>> {
        let platform = platform.unwrap_or("Windows");
        // core.py:435-436: non-Windows platforms use a suffixed app name
        let app_name = if platform != "Win32" && platform != "Windows" {
            format!("{}_{}", app_name, platform)
        } else {
            app_name.to_string()
        };

        // core.py:438-439: gate on the selective_dl table (see deviations)
        if get_sdl_appname(&app_name) != Some(app_name.as_str()) {
            return Ok(None);
        }

        // core.py:441: hardcoded table value fallback — parity restored via
        // the pub selective_dl::games accessor (exact-key dict.get equivalent).
        let mut sdl_data = crate::utils::selective_dl::games()
            .iter()
            .find(|(key, _)| *key == app_name.as_str())
            .map(|(_, v)| v.clone())
            .unwrap_or(Value::Null);
        // core.py:443: cached SDL data
        let cached = self.lgd.get_cached_sdl_data(&app_name);
        // core.py:445-446: the latest version advertised by the update API
        let latest: Value = {
            let cached_version = self.lgd.get_cached_version();
            let version_info = cached_version
                .get("data")
                .ok_or_else(|| anyhow!("cached version data has no data key"))?;
            version_info
                .get("game_overrides")
                .and_then(|overrides| overrides.get("sdl_config"))
                .and_then(|config| config.get(app_name.as_str()))
                .cloned()
                .unwrap_or(Value::Null)
        };

        // core.py:447: (not cached and latest) or (cached and latest and
        // latest > cached['version'])
        let cached_truthy = cached.as_ref().map_or(false, |value| !is_falsy_json(value));
        let latest_truthy = !is_falsy_json(&latest);
        let needs_download = if !cached_truthy {
            latest_truthy
        } else if latest_truthy {
            let cached_version = cached
                .as_ref()
                .and_then(|value| value.get("version"))
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("cached SDL data has no version"))?;
            latest
                .as_str()
                .ok_or_else(|| anyhow!("SDL version from the API is not a string"))?
                > cached_version
        } else {
            false
        };

        // core.py:448-453: download and cache newer data, warn on failure
        if needs_download {
            let latest_str = latest.as_str().unwrap_or_default();
            match self.lgdapi.get_sdl_config(&app_name) {
                Ok(data) => {
                    // Python assigns sdl_data before the cache write, so a cache
                    // failure still returns the downloaded data
                    sdl_data = data.clone();
                    debug!("Downloaded SDL data for {:?}, version: {}", app_name, latest_str);
                    if let Err(e) = self.lgd.set_cached_sdl_data(&app_name, latest_str, data) {
                        warn!("Downloading SDL data failed with {:?}", e);
                    }
                }
                Err(e) => warn!("Downloading SDL data failed with {:?}", e),
            }
        } else if cached_truthy {
            // core.py:454-455: fall back to the cached data
            sdl_data = cached
                .as_ref()
                .and_then(|value| value.get("data"))
                .ok_or_else(|| anyhow!("cached SDL data has no data key"))?
                .clone();
        }

        // core.py:457: return data if available
        Ok(if sdl_data.is_null() { None } else { Some(sdl_data) })
    }

    /// Port of Python update_aliases (core.py:459-462): regenerate the alias
    /// table when auto-aliasing is enabled and no aliases exist (or force is
    /// set). Python's not self.lgd.aliases is the empty-table check.
    pub fn update_aliases(&mut self, force: bool) {
        let aliases_enabled =
            !config_getbool(&self.lgd.config, "Legendary", "disable_auto_aliasing", false);
        if aliases_enabled && (force || self.lgd.aliases.is_empty()) {
            self.lgd.generate_aliases();
        }
    }

    /// Port of Python get_assets (core.py:464-489): fetch and cache the
    /// asset list for a platform, refreshing entitlements when assets change.
    ///
    /// Deviations:
    /// - Python's not-logged-in guard checks self.egs.user (the session JSON
    ///   set by start_session/resume_session); EPCAPI.user is private with no
    ///   public accessor in this crate, so the guard uses the persisted
    ///   userdata truthiness instead (set by every Python path that sets
    ///   EPCAPI.user). A fresh process with saved credentials but no login
    ///   call proceeds to the API here, where Python returns an empty list.
    /// - Python's get_game_assets(platform=platform) defaults label to Live;
    ///   the Rust API requires both arguments, so Live is passed explicitly.
    /// - GameAsset has no PartialEq; the Python dict comparisons compare
    ///   serialized JSON instead.
    /// - Python returns the cached list by reference; the port returns an
    ///   owned clone and errors where Python would raise KeyError (which the
    ///   Python flow cannot reach).
    pub fn get_assets(&mut self, update_assets: bool, platform: Option<&str>) -> Result<Vec<GameAsset>> {
        let platform = platform.unwrap_or("Windows");
        // core.py:465-466: do not save and always fetch when the platform is
        // overridden or missing from the cache
        let cached_assets = self.lgd.assets().cloned();
        let needs_fetch = match &cached_assets {
            None => true,
            Some(map) => update_assets || map.is_empty() || !map.contains_key(platform),
        };

        if needs_fetch {
            // core.py:467-469: if not logged in, return an empty list
            let has_user = self
                .lgd
                .userdata()
                .map(|data| !is_falsy_json(data))
                .unwrap_or(false);
            if !has_user {
                return Ok(Vec::new());
            }

            // core.py:471: copy the cache or start empty (cloned so the original
            // stays available for the change comparison below)
            let mut assets = cached_assets.clone().unwrap_or_default();

            // core.py:473-478: fetch the platform's asset list
            let fetched = self.egs.get_game_assets(platform, "Live")?;
            let asset_list: Vec<GameAsset> = fetched
                .as_array()
                .map(|elements| elements.iter().map(GameAsset::from_egs_json).collect())
                .unwrap_or_default();
            assets.insert(platform.to_string(), asset_list);

            // core.py:480-483: only get entitlements if there was an update
            let assets_changed = match &cached_assets {
                Some(old) => serde_json::to_value(old)? != serde_json::to_value(&assets)?,
                None => true,
            };
            let no_entitlements = self.lgd.entitlements().map_or(true, is_falsy_json);
            if assets_changed || no_entitlements {
                info!("Updating entitlements.");
                let entitlements = self.egs.get_user_entitlements_full()?;
                self.lgd.set_entitlements(Value::Array(entitlements))?;
            }

            // core.py:485-487: only save (and write to disk) if there were
            // changes
            if assets_changed {
                self.lgd.set_assets(assets)?;
            }
        }

        // core.py:489: the platform's asset list
        self.lgd
            .assets()
            .and_then(|map| map.get(platform))
            .cloned()
            .ok_or_else(|| anyhow!("no cached assets for platform {}", platform))
    }

    /// Port of Python get_asset (core.py:491-498): the asset for an app on a
    /// platform, refreshing the cache when needed.
    ///
    /// Deviations: Python's platform-not-in-cache check raises TypeError when
    /// the cache is missing entirely; the port treats a missing cache as needing
    /// a fetch. A missing asset raises ValueError in Python; mirrored as an
    /// anyhow error.
    pub fn get_asset(
        &mut self,
        app_name: &str,
        platform: Option<&str>,
        update: bool,
    ) -> Result<GameAsset> {
        let platform = platform.unwrap_or("Windows");
        // core.py:492-493
        let needs_fetch = match self.lgd.assets() {
            None => true,
            Some(map) => update || !map.contains_key(platform),
        };
        if needs_fetch {
            self.get_assets(true, Some(platform))?;
        }
        // core.py:495-498: the first matching asset, ValueError when none
        self.lgd
            .assets()
            .and_then(|map| map.get(platform))
            .and_then(|list| list.iter().find(|asset| asset.app_name == app_name))
            .cloned()
            .ok_or_else(|| anyhow!("no asset for app {:?} on platform {:?}", app_name, platform))
    }

    /// Port of Python asset_valid (core.py:500-502).
    ///
    /// Deviation: Python's self.lgd.assets['Windows'] raises TypeError or
    /// KeyError when the cache or the Windows entry is missing; the port
    /// returns false. (&mut self because LGDLFS::assets loads lazily.)
    pub fn asset_valid(&mut self, app_name: &str) -> bool {
        // EGL sync is only supported for Windows titles so this is fine
        self.lgd
            .assets()
            .and_then(|map| map.get("Windows"))
            .map_or(false, |list| list.iter().any(|asset| asset.app_name == app_name))
    }

    /// Port of Python asset_available (core.py:504-513).
    ///
    /// Deviation: Python catches only ValueError (missing asset) and lets other
    /// exceptions (e.g. HTTP errors from the asset refresh) propagate; anyhow
    /// errors carry no matchable variants, so every get_asset failure yields
    /// false here.
    pub fn asset_available(&mut self, game: &Game, platform: Option<&str>) -> bool {
        // Just say yes for Origin titles
        if game
            .third_party_store()
            .map_or(false, |store| !store.is_empty())
        {
            return true;
        }
        match self.get_asset(&game.app_name, platform, false) {
            Ok(_) => true,
            Err(_) => false,
        }
    }

    /// Port of Python get_game (core.py:515-518).
    pub fn get_game(
        &mut self,
        app_name: &str,
        update_meta: bool,
        platform: Option<&str>,
    ) -> Result<Option<Game>> {
        // core.py:516-517
        if update_meta {
            self.get_game_list(true, platform)?;
        }
        Ok(self.lgd.get_game_meta(app_name))
    }

    /// Port of Python get_game_list (core.py:520-521).
    pub fn get_game_list(
        &mut self,
        update_assets: bool,
        platform: Option<&str>,
    ) -> Result<Vec<Game>> {
        // core.py:521: the first element of get_game_and_dlc_list
        Ok(self
            .get_game_and_dlc_list(update_assets, platform, false, true)?
            .0)
    }
}

/// Python sys.platform for the current OS (core.py:16 imports sys.platform as
/// sys_platform; core.py:343 uses it as the game_wiki key). The values are
/// win32/linux/darwin; std::env::consts::OS spells Windows and macOS
/// differently, so they are mapped here (game_workarounds.rs uses the same
/// mapping); other const values already match sys.platform.
fn sys_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

/// Mirror a Python dict[key] access on JSON values: a missing key raises
/// KeyError in Python and surfaces here as an anyhow error.
fn json_key<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    value
        .get(key)
        .ok_or_else(|| anyhow!("missing key in JSON object: {}", key))
}

/// Sort key for the completed achievements list: the re-parsed unlock_date
/// string (None when absent or unparseable).
fn unlock_sort_key(value: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    value
        .get("unlock_date")
        .and_then(Value::as_str)
        .and_then(parse_expires_at)
        .map(|naive| naive.and_utc())
}

/// Sort key for the in_progress list: the progress fraction.
fn progress_sort_key(value: &Value) -> f64 {
    value.get("progress").and_then(Value::as_f64).unwrap_or(0.0)
}

/// Sort key for the uninitiated and hidden lists: the achievement XP.
fn xp_sort_key(value: &Value) -> f64 {
    value.get("xp").and_then(Value::as_f64).unwrap_or(0.0)
}

// --- section 2 continued: game lists, metadata refresh, and the
// --- installed-game queries (core.py:523-735) ---

impl LegendaryCore {
    /// Port of Python get_game_and_dlc_list (core.py:523-631): the core
    /// game list query. Fetches assets for the relevant platforms, refreshes
    /// metadata for stale or missing entries, and splits the result into
    /// regular games and DLC keyed by main-game item id.
    ///
    /// Deviations:
    /// - Python threads the metadata batch with ThreadPoolExecutor(16) when
    ///   more than 5 apps need updating, and the pool is torn down without
    ///   consuming the result iterator, so batch errors are lost. The Rust
    ///   port runs the batch sequentially on the calling thread (the EPCAPI
    ///   and LGDLFS handles are not shareable across threads), swallowing
    ///   batch errors the same way; the retry loop below re-fetches failures
    ///   sequentially, propagating their errors as Python does.
    /// - Python dicts have insertion order and the sorted() calls give
    ///   deterministic iteration, mirrored here by sorting app names. Where
    ///   Python takes the first entry of an unsorted dict (the
    ///   next(iter(...)) asset picks), the port takes an arbitrary entry;
    ///   namespace/catalog_item_id are the same for all platforms (per the
    ///   Python comment).
    /// - Python's direct app_assets['Windows'] subscript raises KeyError
    ///   when the entry is missing; mirrored as an anyhow error.
    /// - defaultdict(list) is a HashMap with the entry API; the main game
    ///   id is required to be a string here (KeyError on a missing id as in
    ///   Python, plus a type check the Python dict key would tolerate).
    pub fn get_game_and_dlc_list(
        &mut self,
        update_assets: bool,
        platform: Option<&str>,
        force_refresh: bool,
        skip_ue: bool,
    ) -> Result<(Vec<Game>, HashMap<String, Vec<Game>>)> {
        let platform = platform.unwrap_or("Windows");
        let mut ret: Vec<Game> = Vec::new();
        let mut dlc: HashMap<String, Vec<Game>> = HashMap::new();
        let mut meta_updated = false;

        // core.py:529-535: fetch asset information for Windows, all
        // installed platforms, and the specified one
        let mut platforms: HashSet<String> = HashSet::new();
        platforms.insert("Windows".to_string());
        platforms.insert(platform.to_string());
        platforms.extend(self.get_installed_platforms());
        for fetch_platform in platforms {
            self.get_assets(update_assets, Some(fetch_platform.as_str()))?;
        }

        // core.py:537-538: no asset data at all
        let lgd_assets = match self.lgd.assets().cloned() {
            Some(map) if !map.is_empty() => map,
            _ => return Ok((ret, dlc)),
        };

        // core.py:540-546: index the assets by app name and platform
        let mut assets: HashMap<String, HashMap<String, GameAsset>> = HashMap::new();
        for (platform_key, asset_list) in &lgd_assets {
            for asset in asset_list {
                assets
                    .entry(asset.app_name.clone())
                    .or_default()
                    .insert(platform_key.clone(), asset.clone());
            }
        }

        // core.py:548-570: schedule metadata updates for stale or missing
        // games
        let mut fetch_list: Vec<(String, String, String, bool)> = Vec::new();
        let mut games: HashMap<String, Game> = HashMap::new();
        let mut app_names: Vec<String> = assets.keys().cloned().collect();
        app_names.sort();
        for app_name in &app_names {
            let app_assets = &assets[app_name];
            if skip_ue && app_assets.values().any(|asset| asset.namespace == "ue") {
                continue;
            }

            let game = self.lgd.get_game_meta(app_name);
            let mut asset_updated = false;
            let mut sidecar_updated = false;
            let mut achievements_updated = false;
            if let Some(game) = game.as_ref() {
                asset_updated = app_assets.iter().any(|(platform_key, asset)| {
                    game.app_version(platform_key) != Some(asset.build_version.as_str())
                });
                // assuming sidecar data is the same for all platforms, just
                // check the baseline (Windows) for updates.
                let windows_asset = app_assets
                    .get("Windows")
                    .ok_or_else(|| anyhow!("app assets have no Windows entry"))?;
                sidecar_updated = windows_asset.sidecar_rev > 0
                    && game
                        .sidecar
                        .as_ref()
                        .map_or(true, |sidecar| sidecar.rev != windows_asset.sidecar_rev);
                achievements_updated = game.achievements.is_none() || asset_updated;
                games.insert(app_name.clone(), game.clone());
            }

            // core.py:565: refresh when metadata is missing, forced, or stale
            let should_fetch = update_assets
                && (game.is_none()
                    || force_refresh
                    || asset_updated
                    || sidecar_updated
                    || achievements_updated);
            if should_fetch {
                debug!("Scheduling metadata update for {}", app_name);
                // namespace/catalog item are the same for all platforms, so we
                // can just use the first one
                if let Some(game_asset) = app_assets.values().next() {
                    fetch_list.push((
                        app_name.clone(),
                        game_asset.namespace.clone(),
                        game_asset.catalog_item_id.clone(),
                        sidecar_updated,
                    ));
                    meta_updated = true;
                }
            }
        }

        // core.py:600-607: Python only threads the batch above a threshold
        // because thread pool setup and teardown takes time; see the
        // deviations above for the sequential port.
        let mut still_needs_update: HashSet<String> =
            fetch_list.iter().map(|(app_name, ..)| app_name.clone()).collect();
        let use_threads = fetch_list.len() > 5;
        if !fetch_list.is_empty() {
            info!("Fetching metadata for {} app(s).", fetch_list.len());
            if use_threads {
                for (app_name, namespace, catalog_item_id, update_sidecar) in &fetch_list {
                    // Python's executor.map result is never consumed, so batch
                    // errors are lost; mirror by swallowing (and logging) them
                    let result = self.fetch_game_meta(
                        app_name,
                        namespace,
                        catalog_item_id,
                        *update_sidecar,
                        &assets,
                        &mut games,
                        &mut still_needs_update,
                    );
                    if let Err(e) = result {
                        debug!("Metadata update for {} failed with {:?}", app_name, e);
                    }
                }
            }
        }

        // core.py:609-625: collect the final lists, retrying missing metadata
        for app_name in &app_names {
            let app_assets = &assets[app_name];
            if skip_ue && app_assets.values().any(|asset| asset.namespace == "ue") {
                continue;
            }

            let mut game = games.get(app_name).cloned();
            // retry if metadata is still missing or threaded loading wasn't used
            if game.is_none() || still_needs_update.contains(app_name) {
                if use_threads {
                    warn!("Fetching metadata for {} failed, retrying", app_name);
                }
                if let Some(game_asset) = app_assets.values().next() {
                    self.fetch_game_meta(
                        app_name,
                        &game_asset.namespace,
                        &game_asset.catalog_item_id,
                        true,
                        &assets,
                        &mut games,
                        &mut still_needs_update,
                    )?;
                }
                game = games.get(app_name).cloned();
            }
            let game = match game {
                Some(game) => game,
                None => {
                    return Err(anyhow!(
                        "metadata update did not yield a game for {}", app_name
                    ));
                }
            };

            if game.is_dlc() && app_assets.contains_key(platform) {
                // core.py:622-623: group DLC under the main game's item id
                let main_id = json_key(json_key(&game.metadata, "mainGameItem")?, "id")?;
                let main_id = main_id
                    .as_str()
                    .ok_or_else(|| anyhow!("mainGameItem id is not a string"))?;
                dlc.entry(main_id.to_string()).or_default().push(game);
            } else {
                // core.py:624-625: skip mods-only entries
                let mut has_mods = false;
                if let Some(categories) =
                    game.metadata.get("categories").and_then(Value::as_array)
                {
                    for item in categories {
                        if json_key(item, "path")?.as_str() == Some("mods") {
                            has_mods = true;
                            break;
                        }
                    }
                }
                if !has_mods && app_assets.contains_key(platform) {
                    ret.push(game);
                }
            }
        }

        // core.py:627-631
        self.update_aliases(meta_updated);
        if meta_updated {
            self._prune_metadata()?;
        }
        Ok((ret, dlc))
    }

    /// Port of the nested Python fetch_game_meta (core.py:572-598): fetch
    /// catalog metadata, an optional sidecar, and achievement definitions
    /// for one app, then persist the merged Game.
    ///
    /// Deviations:
    /// - Python's get_game_manifest call relies on the platform='Windows'
    ///   and label='Live' defaults; the Rust API takes both, so they are
    ///   passed explicitly.
    /// - Python constructs Game with model defaults for the fields it does
    ///   not pass; the Rust struct requires them, so base_urls starts empty
    ///   and sidecar is None until fetched.
    /// - The sidecar config string is parsed with serde_json instead of
    ///   json.loads; parse failures become errors (ValueError in Python).
    #[allow(clippy::too_many_arguments)]
    fn fetch_game_meta(
        &mut self,
        app_name: &str,
        namespace: &str,
        catalog_item_id: &str,
        update_sidecar: bool,
        assets: &HashMap<String, HashMap<String, GameAsset>>,
        games: &mut HashMap<String, Game>,
        still_needs_update: &mut HashSet<String>,
    ) -> Result<()> {
        // core.py:574-577: missing metadata falls back to a placeholder
        let eg_meta_value = self.egs.get_game_info(namespace, catalog_item_id, Some(10.0))?;
        let eg_meta = match eg_meta_value {
            Some(value) if !is_falsy_json(&value) => value,
            _ => {
                warn!("App {} does not have any metadata!", app_name);
                json!({ "title": "Unknown" })
            }
        };

        // core.py:579-587: sidecar data is a JSON object encoded as a
        // string for some reason
        let mut sidecar: Option<Sidecar> = None;
        if update_sidecar {
            debug!("Updating sidecar information for {}...", app_name);
            let manifest_response = self.egs.get_game_manifest(
                namespace,
                catalog_item_id,
                app_name,
                "Windows",
                "Live",
            )?;
            let manifest_info = manifest_response
                .get("elements")
                .and_then(Value::as_array)
                .and_then(|elements| elements.first())
                .ok_or_else(|| anyhow!("manifest response has no elements"))?;
            if let Some(sidecar_value) = manifest_info.get("sidecar") {
                let config_text = json_key(sidecar_value, "config")?
                    .as_str()
                    .ok_or_else(|| anyhow!("sidecar config is not a string"))?;
                let config: Value = serde_json::from_str(config_text)
                    .map_err(|e| anyhow!("sidecar config is not valid JSON: {e}"))?;
                let rev = json_key(sidecar_value, "rvn")?
                    .as_i64()
                    .ok_or_else(|| anyhow!("sidecar rvn is not an integer"))?;
                sidecar = Some(Sidecar { config, rev });
            }
        }

        // core.py:589-591: achievement definitions
        debug!("Updating achievement information for {}...", app_name);
        let achievements_response = self.egs.get_game_achievements(namespace)?;
        let achievements = Achievements::from_egs_json(&achievements_response);

        // core.py:593-594: build the game record
        let title = json_key(&eg_meta, "title")?
            .as_str()
            .ok_or_else(|| anyhow!("game metadata title is not a string"))?;
        let asset_infos = assets
            .get(app_name)
            .ok_or_else(|| anyhow!("no assets for app {}", app_name))?
            .clone();
        let game = Game {
            app_name: app_name.to_string(),
            app_title: title.to_string(),
            asset_infos,
            base_urls: Vec::new(),
            metadata: eg_meta,
            sidecar,
            achievements: Some(achievements),
        };

        // core.py:595-598: persist, register, and mark as updated (the
        // suppress(KeyError) removal is a no-op on a HashSet::remove)
        self.lgd.set_game_meta(&game.app_name, &game)?;
        games.insert(app_name.to_string(), game);
        still_needs_update.remove(app_name);
        Ok(())
    }

    /// Port of Python _prune_metadata (core.py:633-650): delete metadata for
    /// apps without assets that are not installed and not third-party
    /// titles.
    ///
    /// Deviation: Python raises AttributeError when a listed app name has no
    /// metadata at all (game.third_party_store on None); the port holds off
    /// deleting in that case. is_installed is defined in a later section of
    /// core.py (core.py:1374).
    fn _prune_metadata(&mut self) -> Result<()> {
        // compile list of games without assets, then delete their metadata
        let mut platform_set: HashSet<String> = self.get_installed_platforms();
        platform_set.insert("Windows".to_string());
        let mut available_assets: HashSet<String> = HashSet::new();
        for platform in &platform_set {
            let assets = self.get_assets(false, Some(platform.as_str()))?;
            available_assets.extend(assets.iter().map(|asset| asset.app_name.clone()));
        }

        for app_name in self.lgd.get_game_app_names() {
            if available_assets.contains(&app_name) {
                continue;
            }
            // if metadata is still used by an install hold-off on deleting it
            if self.is_installed(&app_name) {
                continue;
            }
            let game = self.get_game(&app_name, false, None)?;
            let Some(game) = game else {
                // Python would raise AttributeError here; hold off deleting
                continue;
            };
            // Origin games etc.
            if game
                .third_party_store()
                .map_or(false, |store| !store.is_empty())
            {
                continue;
            }
            debug!("Removing old/unused metadata for {:?}", app_name);
            self.lgd.delete_game_meta(&app_name)?;
        }
        Ok(())
    }

    /// Port of Python get_non_asset_library_items (core.py:652-692): games
    /// without assets for installation, for instance games delivered via
    /// third-party stores that do not have assets for installation.
    ///
    /// Deviations:
    /// - Python's get_library_items() relies on the include_metadata=True
    ///   default; the Rust API takes the flag, so it is passed explicitly.
    /// - Python subscripts the get_game_info result directly (TypeError on
    ///   None); the port errors when the item is missing or has no title.
    /// - The Game construction uses the Python model defaults for the
    ///   fields that are not passed (empty asset_infos and base_urls, no
    ///   sidecar, no achievements).
    pub fn get_non_asset_library_items(
        &mut self,
        force_refresh: bool,
        skip_ue: bool,
    ) -> Result<(Vec<Game>, HashMap<String, Vec<Game>>)> {
        let mut ret: Vec<Game> = Vec::new();
        let mut dlc: HashMap<String, Vec<Game>> = HashMap::new();
        // core.py:664-667: get all the app names to ignore, plus the broken
        // old app name that should always be ignored
        let mut ignore: HashSet<String> = self
            .get_assets(false, None)?
            .iter()
            .map(|asset| asset.app_name.clone())
            .collect();
        ignore.insert("1".to_string());

        // core.py:669: iterate the library items
        let library_items = self.egs.get_library_items(true)?;
        for libitem in &library_items {
            // core.py:670-671: skip Unreal Marketplace entries
            let namespace = json_key(libitem, "namespace")?
                .as_str()
                .ok_or_else(|| anyhow!("library item namespace is not a string"))?;
            if skip_ue && namespace == "ue" {
                continue;
            }
            // core.py:672-677: skip entries without an app name, ignored app
            // names, and private sandboxes
            let app_name = match libitem.get("appName").and_then(Value::as_str) {
                Some(app_name) => app_name,
                None => continue,
            };
            if ignore.contains(app_name) {
                continue;
            }
            if json_key(libitem, "sandboxType")?.as_str() == Some("PRIVATE") {
                continue;
            }

            // core.py:679-683: fetch and store metadata when missing or forced
            let mut game = self.lgd.get_game_meta(app_name);
            if game.is_none() || force_refresh {
                let catalog_item_id = json_key(libitem, "catalogItemId")?
                    .as_str()
                    .ok_or_else(|| anyhow!("library item catalogItemId is not a string"))?;
                let eg_meta = self
                    .egs
                    .get_game_info(namespace, catalog_item_id, None)?
                    .ok_or_else(|| anyhow!("library item has no metadata: {}", app_name))?;
                let title = json_key(&eg_meta, "title")?
                    .as_str()
                    .ok_or_else(|| anyhow!("game metadata title is not a string"))?;
                game = Some(Game {
                    app_name: app_name.to_string(),
                    app_title: title.to_string(),
                    asset_infos: HashMap::new(),
                    base_urls: Vec::new(),
                    metadata: eg_meta,
                    sidecar: None,
                    achievements: None,
                });
                if let Some(game) = game.as_ref() {
                    self.lgd.set_game_meta(&game.app_name, game)?;
                }
            }
            // the branch above always produces a game; defensive fallback
            let Some(game) = game else {
                continue;
            };

            // core.py:685-688: split into DLC and regular games
            if game.is_dlc() {
                let main_id = json_key(json_key(&game.metadata, "mainGameItem")?, "id")?;
                let main_id = main_id
                    .as_str()
                    .ok_or_else(|| anyhow!("mainGameItem id is not a string"))?;
                dlc.entry(main_id.to_string()).or_default().push(game);
            } else {
                let mut has_mods = false;
                if let Some(categories) =
                    game.metadata.get("categories").and_then(Value::as_array)
                {
                    for item in categories {
                        if json_key(item, "path")?.as_str() == Some("mods") {
                            has_mods = true;
                            break;
                        }
                    }
                }
                if !has_mods {
                    ret.push(game);
                }
            }
        }

        // core.py:690-692: force refresh to make sure these titles are
        // included in aliasing
        self.update_aliases(true);
        Ok((ret, dlc))
    }

    /// Port of Python get_dlc_for_game (core.py:694-704): the DLC entries
    /// belonging to a game.
    ///
    /// Deviation: Python's defaultdict returns an empty list for unknown
    /// keys (inserting it as a side effect); the port reads with get and
    /// defaults to an empty list, which is observably equivalent. A missing
    /// catalog_item_id yields an empty list, matching Python's dlcs[None].
    pub fn get_dlc_for_game(
        &mut self,
        app_name: &str,
        platform: Option<&str>,
    ) -> Result<Vec<Game>> {
        // core.py:695-698
        let game = self.get_game(app_name, false, None)?;
        let Some(game) = game else {
            warn!("Metadata for {} is missing!", app_name);
            return Ok(Vec::new());
        };

        // core.py:700-701: dlc shouldn't have DLC
        if game.is_dlc() {
            return Ok(Vec::new());
        }

        // core.py:703-704
        let (_, dlcs) = self.get_game_and_dlc_list(false, platform, false, true)?;
        let key = game.catalog_item_id();
        Ok(key
            .and_then(|key| dlcs.get(&key))
            .cloned()
            .unwrap_or_default())
    }

    /// Port of Python get_installed_platforms (core.py:706-707).
    pub fn get_installed_platforms(&mut self) -> HashSet<String> {
        self._get_installed_list(false)
            .into_iter()
            .map(|game| game.platform)
            .collect()
    }

    /// Port of Python get_installed_list (core.py:709-714): the installed
    /// games, running the EGL sync first when enabled.
    ///
    /// Deviation: egl_sync and egl_sync_enabled are defined in a later
    /// section of core.py (core.py:2088, 2139); the forward calls assume
    /// they are ported as methods with the signatures used here.
    pub fn get_installed_list(&mut self, include_dlc: bool) -> Vec<InstalledGame> {
        if self.egl_sync_enabled() {
            debug!("Running EGL sync...");
            self.egl_sync(None);
        }
        self._get_installed_list(include_dlc)
    }

    /// Port of Python _get_installed_list (core.py:716-720).
    fn _get_installed_list(&mut self, include_dlc: bool) -> Vec<InstalledGame> {
        let games = self.lgd.get_installed_list();
        if include_dlc {
            games
        } else {
            games.into_iter().filter(|game| !game.is_dlc).collect()
        }
    }

    /// Port of Python get_installed_dlc_list (core.py:722-723).
    pub fn get_installed_dlc_list(&mut self) -> Vec<InstalledGame> {
        self.lgd
            .get_installed_list()
            .into_iter()
            .filter(|game| game.is_dlc)
            .collect()
    }

    /// Port of Python get_installed_game (core.py:725-731): the installed
    /// game entry for an app, syncing with EGL first when applicable.
    ///
    /// Deviations:
    /// - Python's return annotation says InstalledGame but None is
    ///   possible (no entry in the installed list); the port returns Option.
    /// - egl_sync/egl_sync_enabled are defined in a later section of
    ///   core.py (core.py:2088, 2139); Python's egl_sync(app_name='')
    ///   default becomes Option<&str>, with None meaning all apps.
    pub fn get_installed_game(
        &mut self,
        app_name: &str,
        skip_sync: bool,
    ) -> Option<InstalledGame> {
        let mut igame = self._get_installed_game(app_name);
        let needs_sync = !skip_sync
            && igame.is_some()
            && self.egl_sync_enabled()
            && igame
                .as_ref()
                .map_or(false, |game| !game.egl_guid.is_empty())
            && igame.as_ref().map_or(false, |game| !game.is_dlc);
        if needs_sync {
            self.egl_sync(Some(app_name));
            igame = self._get_installed_game(app_name);
        }
        igame
    }

    /// Port of Python _get_installed_game (core.py:733-734).
    fn _get_installed_game(&mut self, app_name: &str) -> Option<InstalledGame> {
        self.lgd.get_installed_game(app_name)
    }
}

// --- section 3: launch environment, launch command, launch parameters,
// --- and third-party store URIs (core.py:736-978) ---

/// Port of Python shlex.split with posix=True (used at core.py:785 and
/// core.py:934).
///
/// Deviation: the shlex crate pinned by Cargo.toml (version 1) only
/// implements POSIX-mode splitting; it returns None for unbalanced quotes
/// or invalid escapes, which corresponds to the Python ValueError that
/// propagates out of shlex.split.
fn shlex_split_posix(input: &str) -> Result<Vec<String>> {
    shlex::split(input)
        .ok_or_else(|| anyhow!("Failed to parse launch arguments: unbalanced quotes or invalid escape"))
}

/// Port of Python shlex.split with posix=False (used at core.py:877 and
/// core.py:884).
///
/// Deviation: the shlex crate pinned by Cargo.toml (version 1) has no
/// non-POSIX mode, so this is a hand-rolled splitter. It splits on
/// whitespace, keeps the quote characters in the tokens, and does not
/// treat the backslash as an escape character, matching Python
/// non-POSIX behavior for the common cases. An unterminated quote is an
/// error, matching the Python ValueError for a missing closing quotation.
fn shlex_split_nonposix(input: &str) -> Result<Vec<String>> {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in input.chars() {
        if let Some(q) = quote {
            current.push(c);
            if c == q {
                quote = None;
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
            current.push(c);
            in_word = true;
        } else if c.is_whitespace() {
            if in_word {
                words.push(std::mem::take(&mut current));
                in_word = false;
            }
        } else {
            current.push(c);
            in_word = true;
        }
    }
    if quote.is_some() {
        anyhow::bail!("No closing quotation");
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

/// Port of Python urllib.parse.quote_plus: percent-encode everything
/// outside the unreserved set (letters, digits, underscore, dot, hyphen,
/// tilde), with the space character as a plus sign.
fn url_quote_plus(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Port of Python urllib.parse.urlencode for a list of string key-value
/// pairs: quote_plus each key and value and join the pairs with
/// ampersands.
fn urlencode(parameters: &[(String, String)]) -> String {
    parameters
        .iter()
        .map(|(key, value)| format!("{}={}", url_quote_plus(key), url_quote_plus(value)))
        .collect::<Vec<String>>()
        .join("&")
}

/// Port of Python urllib.parse.unquote_plus: plus decodes to space and
/// percent escapes decode to bytes.
///
/// Deviation: invalid percent escapes are kept verbatim (Python leaves
/// them alone too) and the decoded bytes become a String with UTF-8
/// lossy decoding (Python unquote defaults to errors=replace).
fn url_unquote_plus(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Port of Python urllib.parse.parse_qsl with the default ampersand
/// separator: splits a query string into key-value pairs, unquote_plus
/// decoding each part; a segment without an equals sign yields an empty
/// value.
///
/// Deviation: recent Python versions split on ampersands only; older
/// versions also split on semicolons, which this port does not do.
fn parse_qsl(input: &str) -> Vec<(String, String)> {
    input
        .split('&')
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let mut parts = segment.splitn(2, '=');
            let key = parts.next().unwrap_or("");
            let value = parts.next().unwrap_or("");
            (url_unquote_plus(key), url_unquote_plus(value))
        })
        .collect()
}

/// os.path.join for executable paths: a child component that is absolute
/// (or starts with a slash) replaces the base path, mirroring Python
/// os.path.join. Used at core.py:853 and core.py:858.
fn join_os_path(base: &str, child: &str) -> PathBuf {
    let child_path = Path::new(child);
    if child_path.is_absolute() || child.starts_with('/') {
        child_path.to_path_buf()
    } else {
        Path::new(base).join(child_path)
    }
}

impl LegendaryCore {
    /// Port of Python get_app_environment (core.py:736-777): builds the
    /// environment override map used when launching a game.
    ///
    /// Python signature: get_app_environment(self, app_name,
    /// wine_pfx=None, cx_bottle=None, disable_wine=False) returning
    /// a dict.
    ///
    /// Deviations:
    /// - The returned dict is a serde_json object of string values,
    ///   since LaunchParameters.environment is a JSON value in the
    ///   Rust models.
    /// - LGDConf lowercases section and key names (existing
    ///   configparser deviation), so environment keys taken from the
    ///   config may be lowercased.
    pub fn get_app_environment(
        &self,
        app_name: &str,
        wine_pfx: Option<&str>,
        cx_bottle: Option<&str>,
        disable_wine: bool,
    ) -> Value {
        let mut env: Map<String, Value> = Map::new();

        // core.py:739-750: merge the default.env and per-app env sections,
        // skipping falsy values and keys commented out with a leading
        // semicolon.
        let app_env_section = format!("{}.env", app_name);
        for section in ["default.env", app_env_section.as_str()] {
            if let Some(options) = self.lgd.config.ini.get_map_ref().get(section) {
                for (key, value) in options {
                    let keep = value
                        .as_deref()
                        .map_or(false, |v| !v.is_empty())
                        && !key.starts_with(';');
                    if keep {
                        env.insert(
                            key.clone(),
                            Value::String(value.clone().unwrap_or_default()),
                        );
                    }
                }
            }
        }

        // core.py:752-753: nothing else applies with wine disabled.
        if disable_wine {
            return Value::Object(env);
        }

        // core.py:756-768: CrossOver bottle selection on macOS.
        if sys_platform() == "darwin" {
            let mut bottle: Option<String> = None;
            if let Some(param) = cx_bottle.filter(|b| !b.is_empty()) {
                env.insert("CX_BOTTLE".to_string(), Value::String(param.to_string()));
                bottle = Some(param.to_string());
            } else if std::env::var_os("CX_BOTTLE").is_none() {
                // only fall back to config if not already set in env
                let mut from_config = self
                    .lgd
                    .config
                    .get("default", "crossover_bottle")
                    .unwrap_or_else(|| "Legendary".to_string());
                if let Some(app_value) = self.lgd.config.get(app_name, "crossover_bottle") {
                    from_config = app_value;
                }
                if !from_config.is_empty() {
                    env.insert("CX_BOTTLE".to_string(), Value::String(from_config.clone()));
                    bottle = Some(from_config);
                }
            } else {
                // core.py:765: already set in the environment
                bottle = std::env::var("CX_BOTTLE").ok();
            }

            if let Some(bottle) = bottle.filter(|b| !b.is_empty()) {
                debug!("Using CrossOver Bottle {:?}", bottle);
            }
        }

        // core.py:770-775: wine prefix override.
        if let Some(prefix) = wine_pfx.filter(|p| !p.is_empty()) {
            env.insert("WINEPREFIX".to_string(), Value::String(prefix.to_string()));
        } else if std::env::var_os("WINEPREFIX").is_none() {
            // only use the config variable if not already set in the
            // environment
            if let Some(prefix) = self
                .lgd
                .config
                .get(app_name, "wine_prefix")
                .filter(|p| !p.is_empty())
            {
                env.insert("WINEPREFIX".to_string(), Value::String(prefix));
            }
        }

        Value::Object(env)
    }

    /// Port of Python get_app_launch_command (core.py:779-815): builds
    /// the command prefix used to launch a game (wrapper arguments plus
    /// the wine binary).
    ///
    /// Python signature: get_app_launch_command(self, app_name,
    /// wrapper=None, wine_binary=None, crossover_app=None,
    /// disable_wine=False).
    ///
    /// Deviations:
    /// - Python raises IndexError from cx_apps[0] when CrossOver
    ///   auto-detection finds nothing; this port leaves the crossover
    ///   app unset in that case and falls through to the wine executable
    ///   config below.
    /// - A CrossOver version that cannot be read is logged as None,
    ///   matching Python formatting of a missing version.
    pub fn get_app_launch_command(
        &self,
        app_name: &str,
        wrapper: Option<&str>,
        wine_binary: Option<&str>,
        crossover_app: Option<&str>,
        disable_wine: bool,
    ) -> Result<Vec<String>> {
        let mut cmd: Vec<String> = Vec::new();

        // core.py:782-785: wrapper from the argument, the per-app config
        // section, or the default config section.
        let wrapper = wrapper
            .filter(|w| !w.is_empty())
            .map(String::from)
            .or_else(|| self.lgd.config.get(app_name, "wrapper"))
            .or_else(|| self.lgd.config.get("default", "wrapper"))
            .filter(|w| !w.is_empty());
        if let Some(wrapper) = wrapper {
            cmd.extend(shlex_split_posix(&wrapper)?);
        }

        // core.py:787: the wine handling only applies outside Windows.
        if std::env::consts::OS != "windows" && !disable_wine {
            let mut crossover_app = crossover_app
                .filter(|a| !a.is_empty())
                .map(String::from)
                .unwrap_or_default();
            let mut wine_binary = wine_binary
                .filter(|w| !w.is_empty())
                .map(String::from);

            // core.py:788-796: CrossOver auto-detection on macOS.
            if sys_platform() == "darwin" && crossover_app.is_empty() && wine_binary.is_none() {
                crossover_app = self
                    .lgd
                    .config
                    .get("default", "crossover_app")
                    .unwrap_or_default();
                if let Some(app_value) = self.lgd.config.get(app_name, "crossover_app") {
                    crossover_app = app_value;
                }
                if crossover_app.is_empty()
                    && !config_getbool(
                        &self.lgd.config,
                        "Legendary",
                        "disable_auto_crossover",
                        false,
                    )
                {
                    let cx_apps = mac_find_crossover_apps();
                    // Python cx_apps[0] would raise IndexError on an empty
                    // list; skipping keeps the wine fallback working.
                    if let Some((cx_version, cx_app)) = cx_apps.first() {
                        debug!("Default CrossOver found: {} ({})", cx_app, cx_version);
                        crossover_app = cx_app.clone();
                    }
                }
            }

            // core.py:798-805: wine binary from the CrossOver app bundle.
            if sys_platform() == "darwin" && !crossover_app.is_empty() {
                let wine_path = Path::new(&crossover_app)
                    .join("Contents")
                    .join("SharedSupport")
                    .join("CrossOver")
                    .join("bin")
                    .join("wine");
                if wine_path.exists() {
                    wine_binary = Some(wine_path.to_string_lossy().into_owned());
                    let cx_version =
                        mac_get_crossover_version(&crossover_app).unwrap_or("None".to_string());
                    info!("Using CrossOver {} ({})", cx_version, crossover_app);
                } else {
                    warn!(
                        "Specified CrossOver app not valid (no wine binary): {}",
                        crossover_app
                    );
                }
            }

            // core.py:807-811: wine executable from the config.
            if wine_binary.is_none() {
                let mut wine_executable = self
                    .lgd
                    .config
                    .get("default", "wine_executable")
                    .unwrap_or_else(|| "wine".to_string());
                if let Some(app_value) = self.lgd.config.get(app_name, "wine_executable") {
                    wine_executable = app_value;
                }
                wine_binary = Some(wine_executable);
            }

            // core.py:813
            if let Some(wine_binary) = wine_binary {
                cmd.push(wine_binary);
            }
        }

        Ok(cmd)
    }

    /// Port of Python get_pre_launch_command (core.py:817-828): resolves
    /// the pre-launch command and wait flag from the per-app config
    /// section, falling back to the default section.
    ///
    /// Python signature: get_pre_launch_command(self, app_name=""). An
    /// empty app name behaves like the Python default: the per-app
    /// section is skipped.
    pub fn get_pre_launch_command(&self, app_name: &str) -> (Option<String>, bool) {
        if !app_name.is_empty() {
            let command = self
                .lgd
                .config
                .get(app_name, "pre_launch_command")
                .filter(|c| !c.is_empty());
            let wait = config_getbool(&self.lgd.config, app_name, "pre_launch_wait", false);
            if let Some(command) = command {
                return (Some(command), wait);
            }
        }

        // try default if no per-game override exists
        let command = self
            .lgd
            .config
            .get("default", "pre_launch_command")
            .filter(|c| !c.is_empty());
        let wait = config_getbool(&self.lgd.config, "default", "pre_launch_wait", false);
        (command, wait)
    }

    /// Port of Python get_launch_parameters (core.py:830-936): assembles
    /// the full launch parameter set for a game.
    ///
    /// Python signature: get_launch_parameters(self, app_name,
    /// offline=False, user=None, extra_args=None, wine_bin=None,
    /// wine_pfx=None, language=None, wrapper=None,
    /// disable_wine=False, executable_override=None, crossover_app=None,
    /// crossover_bottle=None, addon_app_name=None).
    ///
    /// Deviations:
    /// - Missing installed-game info or metadata is an anyhow
    ///   error; Python raises its own exception types.
    /// - The metadata-arguments parse warning logs
    ///   install.launch_parameters as its input even when the failure
    ///   came from the metadata arguments; this mirrors the Python
    ///   bug at core.py:887 verbatim.
    /// - A missing game namespace formats as an empty string in the
    ///   egl parameters; Python formats None as the literal string None.
    /// - A missing game namespace or catalog item id aborts the
    ///   ownership token path with an error; Python would send the
    ///   literal string None to the ownership token API and fail there.
    #[allow(clippy::too_many_arguments)]
    pub fn get_launch_parameters(
        &mut self,
        app_name: &str,
        offline: bool,
        user: Option<&str>,
        extra_args: Option<Vec<String>>,
        wine_bin: Option<&str>,
        wine_pfx: Option<&str>,
        language: Option<&str>,
        wrapper: Option<&str>,
        disable_wine: bool,
        executable_override: Option<&str>,
        crossover_app: Option<&str>,
        crossover_bottle: Option<&str>,
        addon_app_name: Option<&str>,
    ) -> Result<LaunchParameters> {
        // core.py:839-840
        let install = self
            .lgd
            .get_installed_game(app_name)
            .ok_or_else(|| anyhow!("game is not installed: {}", app_name))?;
        let meta_app_name = addon_app_name
            .filter(|a| !a.is_empty())
            .unwrap_or(app_name);
        let game = self
            .lgd
            .get_game_meta(meta_app_name)
            .ok_or_else(|| anyhow!("no metadata for game: {}", meta_app_name))?;

        // core.py:842-845: disable wine for non-Windows executables.
        let mut disable_wine = disable_wine;
        let mut wine_pfx = wine_pfx;
        let mut wine_bin = wine_bin;
        if !install.platform.starts_with("Win") {
            disable_wine = true;
            wine_pfx = None;
            wine_bin = None;
        }

        // core.py:847-849: per-app and default no_wine config.
        let default_no_wine = config_getbool(&self.lgd.config, "default", "no_wine", false);
        disable_wine =
            disable_wine || config_getbool(&self.lgd.config, app_name, "no_wine", default_no_wine);

        // core.py:851-858: game executable and path.
        let override_exe = executable_override
            .filter(|e| !e.is_empty())
            .map(String::from)
            .or_else(|| self.lgd.config.get(app_name, "override_exe"));
        let (game_exe, exe_path) = if let Some(override_exe) = override_exe {
            let game_exe = override_exe.replace('\\', "/");
            let exe_path = join_os_path(&install.install_path, &game_exe);
            if !exe_path.exists() {
                anyhow::bail!("Executable path is invalid: {}", exe_path.display());
            }
            (game_exe, exe_path)
        } else {
            let game_exe = install
                .executable
                .replace('\\', "/")
                .trim_start_matches('/')
                .to_string();
            let exe_path = join_os_path(&install.install_path, &game_exe);
            (game_exe, exe_path)
        };

        // core.py:860: working directory is the executable parent.
        let working_dir = exe_path
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
            .unwrap_or_default();

        // core.py:862-868
        let mut params = LaunchParameters {
            game_parameters: Vec::new(),
            game_executable: game_exe,
            game_directory: install.install_path.clone(),
            launch_command: self
                .get_app_launch_command(
                    app_name, wrapper, wine_bin, crossover_app, disable_wine
                )?
                .into_iter()
                .map(Value::String)
                .collect(),
            environment: self
                .get_app_environment(app_name, wine_pfx, crossover_bottle, disable_wine),
            working_directory: working_dir,
            user_parameters: Vec::new(),
            egl_parameters: Vec::new(),
            pre_launch_command: String::new(),
            pre_launch_wait: false,
        };

        // core.py:870-873: pre-launch command.
        let (pre_launch_command, pre_launch_wait) = self.get_pre_launch_command(app_name);
        if let Some(command) = pre_launch_command {
            params.pre_launch_command = command;
            params.pre_launch_wait = pre_launch_wait;
        }

        // core.py:875-880: predefined launch parameters from the install.
        if !install.launch_parameters.is_empty() {
            match shlex_split_nonposix(&install.launch_parameters) {
                Ok(parts) => params
                    .game_parameters
                    .extend(parts.into_iter().map(Value::String)),
                Err(e) => warn!(
                    "Parsing predefined launch parameters failed with: {:?}, input: {}",
                    e,
                    install.launch_parameters
                ),
            }
        }

        // core.py:882-887: metadata additional command line.
        if let Some(meta_args) = game.additional_command_line().filter(|a| !a.is_empty()) {
            match shlex_split_nonposix(meta_args.trim()) {
                Ok(parts) => params
                    .game_parameters
                    .extend(parts.into_iter().map(Value::String)),
                // The Python bug at core.py:887 logs the predefined
                // parameters as the input here; kept verbatim.
                Err(e) => warn!(
                    "Parsing metadata launch parameters failed with: {:?}, input: {}",
                    e,
                    install.launch_parameters
                ),
            }
        }

        // core.py:889-894: game token, offline branch.
        let mut game_token = String::new();
        if !offline {
            info!("Getting authentication token...");
            let token_data = self.egs.get_game_token()?;
            game_token = json_key(&token_data, "code")?
                .as_str()
                .ok_or_else(|| anyhow!("game token response has no code"))?
                .to_string();
        } else if !install.can_run_offline {
            warn!("Game is not approved for offline use and may not work correctly.");
        }

        // game.namespace feeds the ownership token path and -epicsandboxid.
        let namespace = game.namespace().unwrap_or_default();

        // core.py:896-897: account id and display name.
        let account_id = {
            let userdata = self
                .lgd
                .userdata()
                .ok_or_else(|| anyhow!("userdata is not available"))?;
            json_key(userdata, "account_id")?
                .as_str()
                .ok_or_else(|| anyhow!("userdata has no account_id"))?
                .to_string()
        };
        let user_name = match user.filter(|u| !u.is_empty()) {
            Some(name) => name.to_string(),
            None => {
                let userdata = self
                    .lgd
                    .userdata()
                    .ok_or_else(|| anyhow!("userdata is not available"))?;
                json_key(userdata, "displayName")?
                    .as_str()
                    .ok_or_else(|| anyhow!("userdata has no displayName"))?
                    .to_string()
            }
        };

        // core.py:899-904: EGL authentication parameters.
        params.egl_parameters.extend([
            Value::String("-AUTH_LOGIN=unused".to_string()),
            Value::String(format!("-AUTH_PASSWORD={}", game_token)),
            Value::String("-AUTH_TYPE=exchangecode".to_string()),
            Value::String(format!("-epicapp={}", app_name)),
            Value::String("-epicenv=Prod".to_string()),
        ]);

        // core.py:906-912: ownership token for games that require it.
        if install.requires_ot && !offline {
            info!("Getting ownership token.");
            let catalog_item_id = game
                .catalog_item_id()
                .ok_or_else(|| anyhow!("game metadata has no catalog item id"))?;
            let ovt = self.egs.get_ownership_token(&namespace, &catalog_item_id)?;
            let ovt_path = self
                .lgd
                .get_tmp_path()
                .join(format!("{}{}.ovt", namespace, catalog_item_id));
            std::fs::write(&ovt_path, &ovt)?;
            params
                .egl_parameters
                .push(Value::String(format!("-epicovt={}", ovt_path.display())));
        }

        // core.py:914-916: language code, config then parameter then system.
        let language_code = self
            .lgd
            .config
            .get(app_name, "language")
            .or_else(|| language.map(String::from))
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| self.language_code.clone());

        // core.py:918-924: EGL portal parameters.
        params.egl_parameters.extend([
            Value::String("-EpicPortal".to_string()),
            Value::String(format!("-epicusername={}", user_name)),
            Value::String(format!("-epicuserid={}", account_id)),
            Value::String(format!("-epiclocale={}", language_code)),
            Value::String(format!("-epicsandboxid={}", namespace)),
        ]);

        // core.py:926-928: sidecar deployment id.
        if let Some(sidecar) = game.sidecar.as_ref() {
            if let Some(deployment_id) = sidecar
                .config
                .get("deploymentId")
                .and_then(|v| v.as_str())
                .filter(|d| !d.is_empty())
            {
                params
                    .egl_parameters
                    .push(Value::String(format!("-epicdeploymentid={}", deployment_id)));
            }
        }

        // core.py:930-931: user supplied extra arguments.
        if let Some(extra_args) = extra_args {
            params
                .user_parameters
                .extend(extra_args.into_iter().map(Value::String));
        }

        // core.py:933-934: start_params config section.
        if let Some(config_args) = self
            .lgd
            .config
            .get(app_name, "start_params")
            .filter(|a| !a.is_empty())
        {
            let parsed = shlex_split_posix(config_args.trim())?;
            params.user_parameters.extend(parsed.into_iter().map(Value::String));
        }

        Ok(params)
    }

    /// Port of Python get_origin_uri (core.py:938-956): builds the
    /// link2ea launch URI for an Origin / EA App title.
    ///
    /// Python signature: get_origin_uri(self, app_name, offline=False).
    ///
    /// Deviations:
    /// - The metadata key is the literal AdditionalCommandline spelled at
    ///   core.py:952, which differs in case from the AdditionalCommandLine
    ///   key used by Game::additional_command_line at core.py:882; both
    ///   spellings are kept verbatim.
    /// - A non-string AdditionalCommandline value is treated as absent;
    ///   Python would fail inside parse_qsl.
    pub fn get_origin_uri(&mut self, app_name: &str, offline: bool) -> Result<String> {
        // core.py:939
        let token = if offline {
            "0".to_string()
        } else {
            let token_data = self.egs.get_game_token()?;
            json_key(&token_data, "code")?
                .as_str()
                .ok_or_else(|| anyhow!("game token response has no code"))?
                .to_string()
        };

        // core.py:941-942
        let (user_name, account_id) = {
            let userdata = self
                .lgd
                .userdata()
                .ok_or_else(|| anyhow!("userdata is not available"))?;
            (
                json_key(userdata, "displayName")?
                    .as_str()
                    .ok_or_else(|| anyhow!("userdata has no displayName"))?
                    .to_string(),
                json_key(userdata, "account_id")?
                    .as_str()
                    .ok_or_else(|| anyhow!("userdata has no account_id"))?
                    .to_string(),
            )
        };

        // core.py:943-949
        let mut parameters: Vec<(String, String)> = vec![
            ("AUTH_PASSWORD".to_string(), token),
            ("AUTH_TYPE".to_string(), "exchangecode".to_string()),
            ("epicusername".to_string(), user_name),
            ("epicuserid".to_string(), account_id),
            ("epiclocale".to_string(), self.language_code.clone()),
        ];

        // core.py:951-954
        let game = self
            .get_game(app_name, false, Some("Windows"))?
            .ok_or_else(|| anyhow!("no metadata for game: {}", app_name))?;
        let extra_args = game
            .metadata
            .get("customAttributes")
            .and_then(|v| v.get("AdditionalCommandline"))
            .and_then(|v| v.get("value"))
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty());
        if let Some(extra_args) = extra_args {
            parameters.extend(parse_qsl(extra_args));
        }

        // core.py:956
        Ok(format!("link2ea://launchgame/{}?{}", app_name, urlencode(&parameters)))
    }

    /// Port of Python get_ubisoft_uri (core.py:958-977): builds the
    /// uplay launch URI for a Ubisoft title.
    ///
    /// Python signature: get_ubisoft_uri(self, app_name, offline=False).
    ///
    /// Deviations:
    /// - Same AdditionalCommandline case note as get_origin_uri.
    /// - A non-string GameID value falls back to the app name; Python
    ///   would interpolate the non-string value into the URI.
    pub fn get_ubisoft_uri(&mut self, app_name: &str, offline: bool) -> Result<String> {
        // core.py:959
        let token = if offline {
            "0".to_string()
        } else {
            let token_data = self.egs.get_game_token()?;
            json_key(&token_data, "code")?
                .as_str()
                .ok_or_else(|| anyhow!("game token response has no code"))?
                .to_string()
        };

        // core.py:961-962
        let (user_name, account_id) = {
            let userdata = self
                .lgd
                .userdata()
                .ok_or_else(|| anyhow!("userdata is not available"))?;
            (
                json_key(userdata, "displayName")?
                    .as_str()
                    .ok_or_else(|| anyhow!("userdata has no displayName"))?
                    .to_string(),
                json_key(userdata, "account_id")?
                    .as_str()
                    .ok_or_else(|| anyhow!("userdata has no account_id"))?
                    .to_string(),
            )
        };

        // core.py:963-969
        let mut parameters: Vec<(String, String)> = vec![
            ("AUTH_PASSWORD".to_string(), token),
            ("AUTH_TYPE".to_string(), "exchangecode".to_string()),
            ("epicusername".to_string(), user_name),
            ("epicuserid".to_string(), account_id),
            ("epiclocale".to_string(), self.language_code.clone()),
        ];

        let game = self
            .get_game(app_name, false, Some("Windows"))?
            .ok_or_else(|| anyhow!("no metadata for game: {}", app_name))?;

        // core.py:972: the GameID custom attribute overrides the app name.
        let game_id = game
            .metadata
            .get("customAttributes")
            .and_then(|v| v.get("GameID"))
            .and_then(|v| v.get("value"))
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .unwrap_or(app_name);

        // core.py:973-975
        let extra_args = game
            .metadata
            .get("customAttributes")
            .and_then(|v| v.get("AdditionalCommandline"))
            .and_then(|v| v.get("value"))
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty());
        if let Some(extra_args) = extra_args {
            parameters.extend(parse_qsl(extra_args));
        }

        // core.py:977
        Ok(format!("uplay://launch/{}?{}", game_id, urlencode(&parameters)))
    }
}

// =====================================================================
// Section 4: cloud-save management (core.py:979-1358)
//
// get_save_games, get_save_path, check_savegame_state, upload_save,
// download_saves, clean_saves. Forward references to later-section
// methods (load_manifest, get_default_install_dir) and to EPCAPI
// unauthenticated file-transfer helpers are flagged in the section
// report for central stubbing by the lead.
// =====================================================================

impl LegendaryCore {
    /// core.py:979-989: list cloud-save manifests.
    ///
    /// With an empty app_name, lists the cloud saves of every game.
    /// Deviations:
    /// - The EGS call can fail, so this returns Result (Python lets the
    ///   exception propagate).
    /// - Python parses lastModified with datetime.fromisoformat(value[:-1])
    ///   (naive); chrono parses RFC 3339 directly (it accepts a trailing Z),
    ///   and the ported SaveGameFile stores Option<DateTime<Utc>>, so the
    ///   parsed instant is stored as UTC.
    pub fn get_save_games(&self, app_name: &str) -> Result<Vec<SaveGameFile>> {
        let savegames = self
            .egs
            .get_user_cloud_saves(app_name, !app_name.is_empty(), None)?;
        let files = savegames
            .get("files")
            .and_then(Value::as_object)
            .ok_or_else(|| anyhow!("cloud save listing response has no files"))?;

        let mut saves: Vec<SaveGameFile> = Vec::new();
        for (fname, f) in files {
            if !fname.contains(".manifest") {
                continue;
            }
            // core.py:985-986: fname is user/namespace/app_name/.../manifest.
            let parts: Vec<&str> = fname.split('/').collect();
            let app_seg = parts
                .get(2)
                .copied()
                .ok_or_else(|| anyhow!("cloud save path {fname:?} has no app segment"))?;
            let manifest_name = parts
                .get(4)
                .copied()
                .ok_or_else(|| anyhow!("cloud save path {fname:?} has no manifest segment"))?;
            let last_modified = json_key(f, "lastModified")?
                .as_str()
                .ok_or_else(|| anyhow!("cloud file {fname:?} has no lastModified"))?;

            saves.push(SaveGameFile {
                app_name: app_seg.to_string(),
                filename: fname.clone(),
                manifest_name: manifest_name.to_string(),
                datetime: Some(parse_cloud_save_datetime(last_modified)?),
            });
        }

        Ok(saves)
    }

    /// core.py:991-1113: resolve the local cloud-save folder of a game.
    ///
    /// platform selects the metadata attribute (Mac uses
    /// CloudSaveFolder_MAC) and the placeholder set. Deviations:
    /// - Python raises ValueError; this returns Err.
    /// - A missing customAttributes yields the same not-supported error
    ///   (Python would raise KeyError on the dict access first).
    /// - The Python runtime check os.name != 'nt' is the compile-time
    ///   cfg!(windows).
    /// - os.path.realpath never fails in Python; std::fs::canonicalize does,
    ///   so the unresolved join is used as a fallback, and the Windows
    ///   verbatim prefix added by canonicalize is stripped.
    /// - WINE shell-folder lookups that would raise KeyError in Python
    ///   surface as Err.
    pub fn get_save_path(&mut self, app_name: &str, platform: &str) -> Result<String> {
        let game = self
            .lgd
            .get_game_meta(app_name)
            .ok_or_else(|| anyhow!("Game unknown!"))?;

        // core.py:994-997: platform-specific save folder attribute.
        let save_path_attr = if platform == "Mac" {
            "CloudSaveFolder_MAC"
        } else {
            "CloudSaveFolder"
        };
        let save_path = game
            .metadata
            .get("customAttributes")
            .and_then(|v| v.get(save_path_attr))
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .map(String::from);

        // core.py:999-1000
        let save_path = match save_path {
            Some(p) if !p.is_empty() => p,
            _ => return Err(anyhow!("Game does not support cloud saves")),
        };

        // core.py:1002-1003: replace backslashes
        let mut save_path = save_path.replace('\\', "/");

        // core.py:1005-1007
        let igame = self
            .lgd
            .get_installed_game(app_name)
            .ok_or_else(|| anyhow!("Game is not installed!"))?;

        // core.py:1009-1013: known path placeholders.
        let mut path_vars: HashMap<String, String> = HashMap::new();
        path_vars.insert("{installdir}".to_string(), igame.install_path);
        let account_id = {
            let userdata = self
                .lgd
                .userdata()
                .ok_or_else(|| anyhow!("userdata is not available"))?;
            json_key(userdata, "account_id")?
                .as_str()
                .ok_or_else(|| anyhow!("userdata has no account_id"))?
                .to_string()
        };
        path_vars.insert("{epicid}".to_string(), account_id);
        // core.py:1015-1029: platform-specific placeholder sets.
        if sys_platform() == "win32" {
            // os.path.expandvars keeps the literal when a variable is unset.
            let env_var = |name: &str, fallback: &str| -> String {
                std::env::var(name).unwrap_or_else(|_| fallback.to_string())
            };
            let userprofile = env_var("USERPROFILE", "%userprofile%");
            path_vars.insert(
                "{appdata}".to_string(),
                env_var("LOCALAPPDATA", "%LOCALAPPDATA%"),
            );
            path_vars.insert("{userdir}".to_string(), format!("{userprofile}/documents"));
            path_vars.insert("{userprofile}".to_string(), userprofile.clone());
            path_vars.insert(
                "{usersavedgames}".to_string(),
                format!("{userprofile}/Saved Games"),
            );
        } else if sys_platform() == "darwin" && platform == "Mac" {
            // core.py:1022-1029: note that EGL resolves this to
            // ~/Library/Application Support/Epic, but Loop Hero expects
            // ~/Library/Application Support.
            let home = std::env::var("HOME").unwrap_or_else(|_| "~".to_string());
            path_vars.insert(
                "{appdata}".to_string(),
                format!("{home}/Library/Application Support"),
            );
            path_vars.insert("{userdir}".to_string(), format!("{home}/Documents"));
            path_vars.insert("{userlibrary}".to_string(), format!("{home}/Library"));
        } else {
            // core.py:1030-1079: locate a WINE prefix (CrossOver bottle on
            // mac, per-app and default config values, Proton paths, process
            // environment, then the ~/.wine default).
            let mut wine_pfx: Option<String> = None;

            // core.py:1031-1037: on mac, CrossOver takes precedence.
            if sys_platform() == "darwin" {
                let cx_bottle = self
                    .lgd
                    .config
                    .get(&format!("{app_name}.env"), "CX_BOTTLE")
                    .or_else(|| self.lgd.config.get(app_name, "crossover_bottle"));
                if let Some(bottle) = cx_bottle {
                    if mac_is_valid_bottle(&bottle) {
                        wine_pfx = Some(mac_get_bottle_path(&bottle));
                    }
                }
            }

            // core.py:1039-1042: WINEPREFIX from per-app config.
            if wine_pfx.is_none() {
                wine_pfx = self
                    .lgd
                    .config
                    .get(&format!("{app_name}.env"), "WINEPREFIX")
                    .or_else(|| self.lgd.config.get(app_name, "wine_prefix"));
            }

            // core.py:1043-1047: Proton is not officially supported, but
            // people still use it, so look for it.
            if wine_pfx.is_none() {
                if let Some(pfx) = self
                    .lgd
                    .config
                    .get(&format!("{app_name}.env"), "STEAM_COMPAT_DATA_PATH")
                {
                    wine_pfx = Some(format!("{pfx}/pfx"));
                }
            }

            // core.py:1049-1054: default CrossOver bottle.
            if wine_pfx.is_none() && sys_platform() == "darwin" {
                let cx_bottle = self
                    .lgd
                    .config
                    .get("default.env", "CX_BOTTLE")
                    .or_else(|| self.lgd.config.get("default", "crossover_bottle"));
                if let Some(bottle) = cx_bottle {
                    if mac_is_valid_bottle(&bottle) {
                        wine_pfx = Some(mac_get_bottle_path(&bottle));
                    }
                }
            }

            // core.py:1056-1058: default WINEPREFIX.
            if wine_pfx.is_none() {
                wine_pfx = self
                    .lgd
                    .config
                    .get("default.env", "WINEPREFIX")
                    .or_else(|| self.lgd.config.get("default", "wine_prefix"));
            }

            // core.py:1059-1063: default Proton path.
            if wine_pfx.is_none() {
                if let Some(pfx) = self
                    .lgd
                    .config
                    .get("default.env", "STEAM_COMPAT_DATA_PATH")
                {
                    wine_pfx = Some(format!("{pfx}/pfx"));
                }
            }

            // core.py:1065-1069: process environment (mac bottle first).
            if wine_pfx.is_none() && sys_platform() == "darwin" {
                if let Ok(bottle) = std::env::var("CX_BOTTLE") {
                    if mac_is_valid_bottle(&bottle) {
                        wine_pfx = Some(mac_get_bottle_path(&bottle));
                    }
                }
            }

            // core.py:1071-1075: Proton / WINEPREFIX from the environment.
            // An empty value counts as unset (Python falsy semantics).
            if wine_pfx.is_none() {
                match std::env::var("STEAM_COMPAT_DATA_PATH") {
                    Ok(pfx) if !pfx.is_empty() => wine_pfx = Some(format!("{pfx}/pfx")),
                    _ => {
                        wine_pfx = std::env::var("WINEPREFIX").ok().filter(|p| !p.is_empty())
                    }
                }
            }

            // core.py:1077-1079: fall back to the WINE default.
            if wine_pfx.is_none() {
                let home = std::env::var("HOME").unwrap_or_else(|_| "~".to_string());
                wine_pfx = Some(format!("{home}/.wine"));
            }

            // core.py:1081-1104: resolve shell folders from the prefix.
            if let Some(prefix) = &wine_pfx {
                if Path::new(prefix).is_dir() {
                    let wine_reg = read_registry(prefix);
                    let wine_folders = get_shell_folders(&wine_reg, prefix);
                    let folder = |key: &str| -> Result<String> {
                        wine_folders.get(key).cloned().ok_or_else(|| {
                            anyhow!("WINE shell folder {key:?} not found in WINE prefix")
                        })
                    };
                    path_vars.insert("{appdata}".to_string(), folder("Local AppData")?);
                    // core.py:1087-1088: maps to ~/Documents, but the name
                    // is locale-dependent, so resolve the WINE symlink.
                    let personal = folder("Personal")?;
                    let personal_real = std::fs::canonicalize(&personal)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| personal);
                    path_vars.insert("{userdir}".to_string(), personal_real);
                    path_vars.insert(
                        "{usersavedgames}".to_string(),
                        folder("{4C5C32FF-BB9D-43B0-B5B4-2D72E54EAAA4}")?,
                    );

                    // core.py:1091-1104: WINE prefixes using legacy appdata
                    // paths do not resolve the relative Epic %LOCALAPPDATA%
                    // paths correctly, so adjust the save path and set the
                    // necessary variables.
                    let appdata = folder("AppData")?;
                    if !appdata.to_lowercase().contains("roaming") {
                        path_vars.insert(
                            "{locallow}".to_string(),
                            folder("{A520A1A4-1780-4FF6-BD18-167343C5AF16}")?,
                        );
                        path_vars.insert("{roaming}".to_string(), appdata.clone());

                        let save_path_lower = save_path.to_lowercase();
                        if let Some(idx) = save_path_lower.find("locallow/") {
                            save_path =
                                format!("{{locallow/}}{}", &save_path[idx + 9..]);
                        } else if let Some(idx) = save_path_lower.find("roaming/") {
                            save_path =
                                format!("{{roaming/}}{}", &save_path[idx + 8..]);
                        }

                        debug!(
                            "Legacy AppData paths detected, adjusted save game folder to {save_path:?}"
                        );
                    }
                }
            }
        }

        // core.py:1106-1108: substitute placeholders and join the parts.
        let new_save_path: Vec<String> = save_path
            .split('/')
            .map(|p| {
                path_vars
                    .get(&p.to_lowercase())
                    .cloned()
                    .unwrap_or_else(|| p.to_string())
            })
            .collect();
        let joined = join_path_parts(&new_save_path);

        // core.py:1108: realpath (canonicalize, falling back to the
        // unresolved join when the path does not exist).
        let mut absolute_path = match std::fs::canonicalize(&joined) {
            Ok(p) => strip_verbatim_prefix(&p.to_string_lossy()),
            Err(_) => joined.clone(),
        };

        // core.py:1109-1111: resolve case-insensitively where possible.
        if !cfg!(windows) && platform != "Mac" {
            absolute_path = case_insensitive_path_search(&absolute_path);
        }

        Ok(absolute_path)
    }

    /// core.py:1115-1143: compare the newest local save file against the
    /// cloud manifest timestamp.
    ///
    /// save is None when no cloud save is known for this game. Deviations:
    /// - Python round-trips the local timestamp through the local timezone
    ///   and back to UTC, which is instant-preserving; this converts the
    ///   SystemTime straight to UTC (identical result).
    /// - strptime failures raise in Python; this returns Err.
    pub fn check_savegame_state(
        &self,
        path: &str,
        save: Option<&SaveGameFile>,
    ) -> Result<(
        SaveGameStatus,
        (
            Option<chrono::DateTime<chrono::Utc>>,
            Option<chrono::DateTime<chrono::Utc>>,
        ),
    )> {
        // core.py:1116-1120: newest mtime under path (a missing path yields
        // nothing, like os.walk).
        let mut latest: Option<std::time::SystemTime> = None;
        for entry in walkdir::WalkDir::new(path).into_iter().filter_map(|e| e.ok()) {
            if !entry.file_type().is_file() {
                continue;
            }
            // os.stat follows symlinks; std::fs::metadata does too.
            if let Ok(meta) = std::fs::metadata(entry.path()) {
                if let Ok(modified) = meta.modified() {
                    latest = Some(match latest {
                        Some(prev) if prev >= modified => prev,
                        _ => modified,
                    });
                }
            }
        }

        // core.py:1122-1123
        if latest.is_none() && save.is_none() {
            return Ok((SaveGameStatus::NoSave, (None, None)));
        }

        // core.py:1125-1126: local file time as a UTC instant.
        let dt_local = latest.map(|st| chrono::DateTime::<chrono::Utc>::from(st));

        // core.py:1127-1128
        let save = match save {
            Some(s) => s,
            None => return Ok((SaveGameStatus::LocalNewer, (dt_local, None))),
        };

        // core.py:1130: the manifest name encodes the UTC creation time.
        let dt_remote =
            chrono::NaiveDateTime::parse_from_str(
                &save.manifest_name,
                "%Y.%m.%d-%H.%M.%S.manifest",
            )
            .map(|naive| naive.and_utc())
            .map_err(|e| {
                anyhow!(
                    "failed to parse save manifest timestamp {:?}: {e}",
                    save.manifest_name,
                )
            })?;

        // core.py:1131-1132
        if dt_local.is_none() {
            return Ok((SaveGameStatus::RemoteNewer, (None, Some(dt_remote))));
        }
        let dt_local = dt_local.unwrap();

        debug!("Local save date: {dt_local}, Remote save date: {dt_remote}");

        // core.py:1136-1143: ideally the files themselves would be checked
        // against the manifest; this is mostly a guess but accurate enough.
        if (dt_local - dt_remote).abs().num_seconds() < 60 {
            return Ok((SaveGameStatus::SameAge, (Some(dt_local), Some(dt_remote))));
        }
        if dt_local > dt_remote {
            return Ok((SaveGameStatus::LocalNewer, (Some(dt_local), Some(dt_remote))));
        }
        Ok((SaveGameStatus::RemoteNewer, (Some(dt_local), Some(dt_remote))))
    }

    /// core.py:1145-1180: package and upload a local save folder.
    ///
    /// Deviations:
    /// - local_dt is epoch seconds (the ported SaveGameHelper signature)
    ///   rather than a Python datetime; None means now.
    /// - The account id comes from lgd userdata: EPCAPI::user is private and
    ///   holds the same value (established userdata pattern in this file).
    /// - A created cloud file without a packed local file warns and skips
    ///   (Python would raise AttributeError on None.read()).
    /// - The writeLink PUT does not check the response status (matching
    ///   Python unauth_session.put); transport errors still propagate.
    pub fn upload_save(
        &mut self,
        app_name: &str,
        save_dir: &str,
        local_dt: Option<i64>,
        disable_filtering: bool,
    ) -> Result<()> {
        let game = self
            .lgd
            .get_game_meta(app_name)
            .ok_or_else(|| anyhow!("Game unknown!"))?;

        // core.py:1148-1150: cloud folder attributes.
        let custom_attr = game.metadata.get("customAttributes");
        let attr_value = |value: &Value| {
            value
                .get("value")
                .and_then(Value::as_str)
                .map(String::from)
        };
        let save_path = custom_attr
            .and_then(|v| v.get("CloudSaveFolder"))
            .and_then(attr_value)
            .filter(|s| !s.is_empty());
        let save_path_mac = custom_attr
            .and_then(|v| v.get("CloudSaveFolder_MAC"))
            .and_then(attr_value)
            .filter(|s| !s.is_empty());

        // core.py:1152-1158: file inclusion/exclusion filters.
        let mut include_f: Option<Vec<String>> = None;
        let mut exclude_f: Option<Vec<String>> = None;
        if !disable_filtering {
            if let Some(v) = custom_attr
                .and_then(|ca| ca.get("CloudIncludeList"))
                .and_then(attr_value)
            {
                include_f = Some(v.split(',').map(String::from).collect());
            }
            if let Some(v) = custom_attr
                .and_then(|ca| ca.get("CloudExcludeList"))
                .and_then(attr_value)
            {
                exclude_f = Some(v.split(',').map(String::from).collect());
            }
        }

        // core.py:1160-1161
        if save_path.is_none() && save_path_mac.is_none() {
            return Err(anyhow!("Game does not support cloud saves"));
        }

        // core.py:1163-1165
        let account_id = {
            let userdata = self
                .lgd
                .userdata()
                .ok_or_else(|| anyhow!("userdata is not available"))?;
            json_key(userdata, "account_id")?
                .as_str()
                .ok_or_else(|| anyhow!("userdata has no account_id"))?
                .to_string()
        };

        let mut sgh = SaveGameHelper::new();
        let files = sgh.package_savegame(
            save_dir,
            app_name,
            &account_id,
            save_path.as_deref().unwrap_or(""),
            save_path_mac.as_deref().unwrap_or(""),
            include_f.as_deref(),
            exclude_f.as_deref(),
            local_dt,
        )?;

        // core.py:1167-1169
        if files.is_empty() {
            info!(
                "No files to upload. If you believe this is incorrect run command with --disable-filters"
            );
            return Ok(());
        }

        // core.py:1171-1172
        let filenames: Vec<String> = files.keys().cloned().collect();
        debug!("Packed files: {filenames:?}, creating cloud files...");
        let resp = self.egs.create_game_cloud_saves(app_name, filenames)?;

        // core.py:1174-1178
        let resp_files = resp
            .get("files")
            .and_then(Value::as_object)
            .ok_or_else(|| anyhow!("cloud save creation response has no files"))?;
        info!("Starting upload...");
        for (remote_path, file_info) in resp_files {
            let write_link = json_key(file_info, "writeLink")?
                .as_str()
                .ok_or_else(|| anyhow!("cloud file {remote_path:?} has no writeLink"))?;
            let Some(local_file) = files.get(remote_path) else {
                warn!("No packed file for {remote_path:?}, skipping upload");
                continue;
            };
            debug!("Uploading {remote_path:?}");
            let data = std::fs::read(local_file.path())?;
            self.egs.unauth_put(write_link, data)?;
        }

        info!("Finished uploading savegame.");
        Ok(())
    }

    /// core.py:1182-1280: download cloud saves.
    ///
    /// Empty app_name/manifest_name/save_dir mean all games / all manifests /
    /// the per-game subfolder under the install dir .saves. With clean_dir
    /// set and app_name non-empty, files excluded by the game include/exclude
    /// filters are deleted from the save dir first. Deviations:
    /// - get_default_install_dir (core.py:1818, later section) is assumed to
    ///   be fn get_default_install_dir(&self, platform: &str) -> PathBuf.
    /// - load_manifest (core.py:1386, later section) is assumed to be
    ///   fn load_manifest(data: &[u8]) -> Result<Manifest>.
    /// - Cloud file transfers go through EPCAPI::unauth_get/unauth_put
    ///   (assumed helpers over the unauthenticated client); Python uses
    ///   egs.unauth_session directly.
    /// - Python reads chunks with no decryption secrets; an empty secret map
    ///   is passed to Chunk::read_buffer.
    /// - log.fatal has no equivalent in the log crate; fatal paths log at
    ///   error level.
    /// - os.utime is handled by the private set_file_mtime helper; the
    ///   local-timezone round-trip is skipped because the timestamp passed
    ///   to utime is absolute.
    pub fn download_saves(
        &self,
        app_name: &str,
        manifest_name: &str,
        save_dir: &str,
        clean_dir: bool,
    ) -> Result<()> {
        // core.py:1183-1185
        let saves_root = self.get_default_install_dir("Windows").join(".saves");
        if !saves_root.exists() {
            std::fs::create_dir_all(&saves_root)?;
        }

        let savegames = self.egs.get_user_cloud_saves(app_name, false, None)?;
        let files = savegames
            .get("files")
            .and_then(Value::as_object)
            .ok_or_else(|| anyhow!("cloud save listing response has no files"))?;

        for (fname, f) in files {
            if !fname.contains(".manifest") {
                continue;
            }
            let parts: Vec<&str> = fname.split('/').collect();
            let app_seg = parts
                .get(2)
                .copied()
                .ok_or_else(|| anyhow!("cloud save path {fname:?} has no app segment"))?;
            let cloud_manifest = parts
                .get(4)
                .copied()
                .ok_or_else(|| anyhow!("cloud save path {fname:?} has no manifest segment"))?;

            // core.py:1195-1196
            if !manifest_name.is_empty() && cloud_manifest != manifest_name {
                continue;
            }

            // core.py:1197-1200
            let mut current_dir = save_dir.to_string();
            if save_dir.is_empty() {
                let stem = cloud_manifest
                    .rsplit_once('.')
                    .map(|(before, _)| before)
                    .unwrap_or(cloud_manifest);
                current_dir = saves_root
                    .join(app_seg)
                    .join(stem)
                    .to_string_lossy()
                    .to_string();
                if !Path::new(&current_dir).exists() {
                    std::fs::create_dir_all(&current_dir)?;
                }
            }

            // core.py:1202-1217: delete files excluded by the filters.
            if !app_name.is_empty() && clean_dir {
                let game = self
                    .lgd
                    .get_game_meta(app_name)
                    .ok_or_else(|| anyhow!("Game unknown!"))?;
                let custom_attr = game.metadata.get("customAttributes");
                let attr_value = |value: &Value| {
                    value
                        .get("value")
                        .and_then(Value::as_str)
                        .map(String::from)
                };
                let split_list = |v: Option<String>| {
                    v.map(|s| s.split(',').map(String::from).collect::<Vec<String>>())
                };
                // Only delete files matching the include/exclude filters;
                // this matters for games storing saves in the install dir.
                let include_f = split_list(
                    custom_attr
                        .and_then(|ca| ca.get("CloudIncludeList"))
                        .and_then(attr_value),
                );
                let exclude_f = split_list(
                    custom_attr
                        .and_then(|ca| ca.get("CloudExcludeList"))
                        .and_then(attr_value),
                );

                let sgh = SaveGameHelper::new();
                let save_files = sgh.get_deletion_list(
                    &current_dir,
                    include_f.as_deref(),
                    exclude_f.as_deref(),
                );
                info!("Deleting old save files...");
                delete_filelist(&current_dir, &save_files, false, true, true);
            }

            // core.py:1219-1228: download the manifest.
            let display_name = fname.splitn(3, '/').nth(2).unwrap_or_default();
            info!("Downloading {display_name:?}...");
            let manifest_link = json_key(f, "readLink")?
                .as_str()
                .ok_or_else(|| anyhow!("cloud file {fname:?} has no readLink"))?;
            let (status, content) = self.egs.unauth_get(manifest_link)?;
            if status != 200 {
                error!("Download failed, status code: {status}");
                continue;
            }
            if content.is_empty() {
                error!("Manifest is empty! Skipping...");
                continue;
            }

            // core.py:1230
            let m = Self::load_manifest(&content)?;

            // core.py:1232-1248: download chunks required for extraction.
            let base_parts: Vec<&str> = fname.splitn(4, '/').take(3).collect();
            let mut chunks: HashMap<u128, Vec<u8>> = HashMap::new();
            for chunk in &m.chunk_data_list.elements {
                let chunk_path = chunk.path();
                let cpath = cloud_chunk_path(&base_parts, &chunk_path);
                let Some(chunk_file) = files.get(&cpath) else {
                    warn!("Chunk {cpath:?} not in file list, save data may be incomplete!");
                    continue;
                };
                debug!("Downloading chunk {cpath:?}");
                let chunk_link = json_key(chunk_file, "readLink")?
                    .as_str()
                    .ok_or_else(|| anyhow!("cloud file {cpath:?} has no readLink"))?;
                let (status, content) = self.egs.unauth_get(chunk_link)?;
                if status != 200 {
                    error!("Download failed, status code: {status}");
                    break;
                }
                let mut c = Chunk::read_buffer(&content, &HashMap::new())?;
                let data = c.data()?;
                chunks.insert(c.guid_num(), data);
            }

            // core.py:1250-1258
            if chunks.is_empty() {
                if !manifest_name.is_empty() {
                    error!(
                        "No chunks were available, aborting. Try running legendary clean-saves {app_name} and try again."
                    );
                    return Ok(());
                }
                error!(
                    "No chunks were available, skipping. You can run legendary clean-saves to remove this broken save from your account."
                );
                continue;
            }

            // core.py:1260-1278: write the extracted files.
            for fm in &m.file_manifest_list.elements {
                let (dirs, file_name) = match fm.filename.rsplit_once('/') {
                    Some((d, n)) => (d, n),
                    None => ("", fm.filename.as_str()),
                };
                let fdir = if dirs.is_empty() {
                    current_dir.clone()
                } else {
                    Path::new(&current_dir)
                        .join(dirs)
                        .to_string_lossy()
                        .to_string()
                };
                if !Path::new(&fdir).exists() {
                    std::fs::create_dir_all(&fdir)?;
                }
                let fpath = Path::new(&fdir).join(file_name);
                debug!("Writing {:?}...", fpath);

                let mut buf: Vec<u8> = Vec::new();
                for cp in &fm.chunk_parts {
                    match chunks.get(&cp.guid_num()) {
                        Some(data) => {
                            let start = cp.offset as usize;
                            let end = start + cp.size as usize;
                            buf.extend_from_slice(
                                data.get(start..end.min(data.len())).unwrap_or(&[])
                            );
                        }
                        None => {
                            error!("Chunk part for {file_name} is missing, file may be corrupted!");
                        }
                    }
                }
                std::fs::write(&fpath, &buf)?;

                // core.py:1275-1278: set mtime to the savegame creation
                // timestamp (f_parts[4] is the cloud manifest name; note the
                // Python loop rebinds fname to the local file name).
                let m_date = chrono::NaiveDateTime::parse_from_str(
                    cloud_manifest,
                    "%Y.%m.%d-%H.%M.%S.manifest",
                )
                .map(|naive| naive.and_utc())
                .map_err(|e| {
                    anyhow!("failed to parse save manifest timestamp {cloud_manifest:?}: {e}")
                })?;
                let fpath_str = fpath.to_string_lossy().to_string();
                set_file_mtime(&fpath_str, m_date.timestamp());
            }
        }

        info!("Successfully completed savegame download.");
        Ok(())
    }

    /// core.py:1282-1357: delete broken/orphaned files from the cloud-save
    /// service.
    ///
    /// Manifests whose chunks are all missing are always deleted; with
    /// delete_incomplete, manifests missing some chunks are deleted too,
    /// otherwise they are only reported. Chunks not referenced by any
    /// manifest (whose app status could be determined) are deleted as well.
    /// Deviations: forward references (load_manifest, unauth_get) as in
    /// download_saves; Python rebinds app_name inside the loop (shadowing),
    /// which is file_app here with identical semantics; malformed paths use
    /// an empty app segment where Python would raise IndexError.
    pub fn clean_saves(&self, app_name: &str, delete_incomplete: bool) -> Result<()> {
        let savegames = self.egs.get_user_cloud_saves(app_name, false, None)?;
        let files = savegames
            .get("files")
            .and_then(Value::as_object)
            .ok_or_else(|| anyhow!("cloud save listing response has no files"))?;

        let mut deletion_list: Vec<String> = Vec::new();
        let mut used_chunks: HashSet<String> = HashSet::new();
        let mut do_not_delete: HashSet<String> = HashSet::new();

        // core.py:1289-1336: check that all chunks for manifests are there.
        for (fname, f) in files {
            if !fname.contains(".manifest") {
                continue;
            }

            let file_app = fname.splitn(4, '/').nth(2).unwrap_or_default();
            let display_name = fname.splitn(3, '/').nth(2).unwrap_or_default();
            info!("Checking {file_app} {display_name:?}...");

            // core.py:1297-1312: download the manifest.
            let manifest_link = json_key(f, "readLink")?
                .as_str()
                .ok_or_else(|| anyhow!("cloud file {fname:?} has no readLink"))?;
            let (status, content) = self.egs.unauth_get(manifest_link)?;

            if status == 404 {
                error!("Manifest is missing! Marking for deletion.");
                deletion_list.push(fname.clone());
                continue;
            }
            if status != 200 {
                warn!("Download failed, status code: {status}. Skipping...");
                do_not_delete.insert(file_app.to_string());
                continue;
            }
            if content.is_empty() {
                error!("Manifest is empty! Marking for deletion.");
                deletion_list.push(fname.clone());
                continue;
            }

            // core.py:1314-1325: check that all required chunks are present.
            let m = Self::load_manifest(&content)?;
            let total_chunks = m.chunk_data_list.count;
            let base_parts: Vec<&str> = fname.splitn(4, '/').take(3).collect();
            let mut chunk_fnames: HashSet<String> = HashSet::new();
            let mut missing_chunks: u32 = 0;
            for chunk in &m.chunk_data_list.elements {
                let chunk_path = chunk.path();
                let cpath = cloud_chunk_path(&base_parts, &chunk_path);
                chunk_fnames.insert(cpath.clone());
                if !files.contains_key(&cpath) {
                    missing_chunks += 1;
                }
            }

            // core.py:1327-1334
            if (missing_chunks > 0 && missing_chunks < total_chunks && delete_incomplete)
                || missing_chunks == total_chunks
            {
                error!("Chunk(s) missing, marking manifest for deletion.");
                deletion_list.push(fname.clone());
                continue;
            }
            if missing_chunks > 0 && missing_chunks < total_chunks {
                error!(
                    "Some chunk(s) missing, optionally run legendary download-saves to obtain a backup of the corrupted save, then re-run this command with --delete-incomplete to remove it from the cloud save service."
                );
            }

            used_chunks.extend(chunk_fnames);
        }

        // core.py:1338-1346: orphaned chunks (not used in any manifest).
        for fname in files.keys() {
            if used_chunks.contains(fname) || fname.contains(".manifest") {
                continue;
            }
            // Skip chunks where orphan status could not be reliably determined.
            let app_seg = fname.splitn(4, '/').nth(2).unwrap_or_default();
            if do_not_delete.contains(app_seg) {
                continue;
            }
            debug!("Marking orphaned chunk {fname:?} for deletion.");
            deletion_list.push(fname.clone());
        }

        // core.py:1348-1355
        if !deletion_list.is_empty() {
            info!("Deleting unused/broken files...");
            for fname in &deletion_list {
                debug!("Deleting {fname:?}");
                self.egs.delete_game_cloud_save_file(fname)?;
            }
            info!("Deleted {} files.", deletion_list.len());
        } else {
            info!("Nothing to delete.");
        }

        info!("Successfully completed savegame cleanup.");
        Ok(())
    }
}

// ---- Section 4 private helpers (free functions, S1 convention) -------

    /// Parse an Epic cloud-save lastModified timestamp.
    ///
    /// Python uses datetime.fromisoformat(value[:-1]) because pre-3.11
    /// fromisoformat rejects the trailing Z; chrono parses RFC 3339 directly,
    /// so a plain parse is tried first and a Z-stripped retry with an
    /// explicit +00:00 offset is the fallback.
    fn parse_cloud_save_datetime(value: &str) -> Result<chrono::DateTime<chrono::Utc>> {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(value) {
            return Ok(dt.with_timezone(&chrono::Utc));
        }
        let stripped = value.strip_suffix('Z').unwrap_or(value);
        chrono::DateTime::parse_from_rfc3339(&format!("{stripped}+00:00"))
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .map_err(|e| anyhow!("failed to parse cloud save timestamp {value:?}: {e}"))
    }

    /// Build a cloud chunk path: the first three path segments of the
    /// manifest entry plus the chunk relative path (Python:
    /// fname.split("/", 3)[:3] + [chunk.path]).
    fn cloud_chunk_path(base_parts: &[&str], chunk_path: &str) -> String {
        if base_parts.is_empty() {
            chunk_path.to_string()
        } else {
            format!("{}/{}", base_parts.join("/"), chunk_path)
        }
    }

    /// Join path parts with forward slashes, resetting on absolute parts
    /// (Python os.path.join(*parts) semantics).
    fn join_path_parts(parts: &[String]) -> String {
        let mut out = String::new();
        for part in parts {
            let absolute = part.starts_with('/')
                || (part.len() >= 2 && part.as_bytes()[1] == b':');
            if absolute {
                out.clear();
                out.push_str(part);
            } else if out.is_empty() {
                out.push_str(part);
            } else {
                out.push('/');
                out.push_str(part);
            }
        }
        out
    }

    /// Strip the Windows verbatim prefix that std::fs::canonicalize adds;
    /// Python os.path.realpath never adds it.
    fn strip_verbatim_prefix(path: &str) -> String {
        match path.strip_prefix(r"\\?\") {
            Some(stripped) => stripped.to_string(),
            None => path.to_string(),
        }
    }

    /// Set a file access/modification time to secs seconds since the UNIX
    /// epoch (Python os.utime(fpath, (ts, ts))).
    ///
    /// The standard library has no mtime setter and no filetime crate is in
    /// the dependency list, so this is a small FFI shim (utimensat on unix,
    /// CreateFileW/SetFileTime on Windows; the codebase already uses raw FFI
    /// in lfs/windows_helpers.rs). Failures warn but are not fatal: a wrong
    /// save timestamp must not abort a download.
    #[cfg(unix)]
    fn set_file_mtime(path: &str, secs: i64) {
        #[repr(C)]
        struct Timespec {
            tv_sec: i64,
            tv_nsec: i64,
        }

        unsafe extern "C" {
            fn utimensat(
                dirfd: i32,
                path: *const std::ffi::c_char,
                times: *const Timespec,
                flags: i32,
            ) -> i32;
        }

        let times = [
            Timespec { tv_sec: secs, tv_nsec: 0 },
            Timespec { tv_sec: secs, tv_nsec: 0 },
        ];
        let c_path = match std::ffi::CString::new(path) {
            Ok(p) => p,
            Err(e) => {
                warn!("Failed to set mtime for {path:?}: {e}");
                return;
            }
        };
        // AT_FDCWD = -100; flags 0 follows symlinks, like os.utime on a path.
        let rc = unsafe { utimensat(-100, c_path.as_ptr(), times.as_ptr(), 0) };
        if rc != 0 {
            warn!("Failed to set mtime for {path:?}: utimensat returned {rc}");
        }
    }

    #[cfg(windows)]
    fn set_file_mtime(path: &str, secs: i64) {
        use std::ffi::c_void;

        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }

        unsafe extern "system" {
            fn CreateFileW(
                name: *const u16,
                access: u32,
                share: u32,
                sd: *const c_void,
                creation: u32,
                flags: u32,
                template: *const c_void,
            ) -> *mut c_void;
            fn SetFileTime(
                handle: *mut c_void,
                creation: *const FileTime,
                access: *const FileTime,
                write: *const FileTime,
            ) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }

        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        const FILE_SHARE_ALL: u32 = 0x7;
        const OPEN_EXISTING: u32 = 3;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_WRITE_ATTRIBUTES,
                FILE_SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null(),
            )
        };
        if handle.is_null() || handle as isize == -1 {
            warn!("Failed to open {path:?} for mtime update");
            return;
        }
        // FILETIME counts 100ns intervals since 1601-01-01, which is the
        // UNIX epoch plus 11644473600 seconds.
        let intervals = (((secs as i64) + 11_644_473_600) * 10_000_000).max(0) as u64;
        let ft = FileTime {
            low: intervals as u32,
            high: (intervals >> 32) as u32,
        };
        let ok = unsafe { SetFileTime(handle, std::ptr::null(), std::ptr::null(), &ft) };
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            warn!("Failed to set mtime for {path:?}");
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn set_file_mtime(_path: &str, _secs: i64) {
        warn!("Setting file modification time is not supported on this platform");
    }
